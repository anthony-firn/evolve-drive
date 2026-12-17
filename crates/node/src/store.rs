//! On-disk layout:
//!
//! ```text
//! <dir>/accounts/<account id>/account.json     public key, sealed keyring, recovery hash
//!                            /devices/<pub>    certificate (hex signature); its mtime is when the device was added
//!                            /seen/<pub>       empty; its mtime is when the device last made a request (updated at most every 10 min)
//!                            /blobs/<id>       ciphertext
//!                            /updates/<seq>    ciphertext, seq zero-padded to 12 digits
//! ```
//! All ids are validated as 64 hex characters before touching the file system.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Serialize, Deserialize, Clone)]
pub struct AccountFile {
    pub account_pub: String,
    pub sealed_keyring: evolve_drive_core::Sealed,
    pub recovery_hash: String,
}

pub fn valid_id(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Every stored object costs at least this much quota (a file system block), so many tiny objects
/// cannot exhaust inodes or disk while staying under the byte quota.
pub const MIN_CHARGE: u64 = 4096;

fn charge_of(len: u64) -> u64 {
    len.max(MIN_CHARGE)
}

#[derive(Clone, Copy, Default)]
struct Usage {
    bytes: u64,
    objects: u64,
}

/// Most devices one account may have (each is a file, and counts in the quota like any object).
pub const MAX_DEVICES: usize = 64;

#[derive(Debug, PartialEq, Eq)]
pub enum Added {
    Ok,
    /// The account has `MAX_DEVICES` already.
    TooMany,
    /// Over the byte quota or the object cap.
    Quota,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Created {
    Ok,
    Exists,
    Full,
}

pub struct Store {
    root: PathBuf,
    /// One write lock per account (fsync of one account never stalls another). Bounded by the accounts.
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Makes "count the accounts, then create one" a single step.
    create_lock: Mutex<()>,
    usage: Mutex<HashMap<String, Usage>>,
    next_seq: Mutex<HashMap<String, u64>>,
}

type Res<T> = std::io::Result<T>;

impl Store {
    pub fn open(root: &Path) -> Res<Store> {
        fs::create_dir_all(root.join("accounts"))?;
        Ok(Store { root: root.to_path_buf(), locks: Default::default(), create_lock: Mutex::new(()), usage: Default::default(), next_seq: Default::default() })
    }

    fn dir(&self, aid: &str) -> PathBuf {
        self.root.join("accounts").join(aid)
    }

    fn lock_of(&self, aid: &str) -> Arc<Mutex<()>> {
        self.locks.lock().unwrap().entry(aid.to_string()).or_default().clone()
    }

    /// Accounts that were fully created (a half-made directory without account.json is not one).
    pub fn account_count(&self) -> usize {
        fs::read_dir(self.root.join("accounts")).map(|d| d.filter_map(|e| e.ok()).filter(|e| e.path().join("account.json").exists()).count()).unwrap_or(0)
    }

    pub fn account(&self, aid: &str) -> Option<AccountFile> {
        serde_json::from_slice(&fs::read(self.dir(aid).join("account.json")).ok()?).ok()
    }

    pub fn device_cert(&self, aid: &str, dev: &str) -> Option<String> {
        if !valid_id(dev) {
            return None;
        }
        fs::read_to_string(self.dir(aid).join("devices").join(dev)).ok()
    }

    pub fn devices(&self, aid: &str) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(self.dir(aid).join("devices"))
            .map(|d| d.filter_map(|e| e.ok()?.file_name().into_string().ok()).filter(|n| valid_id(n)).collect())
            .unwrap_or_default();
        v.sort();
        v
    }

    /// Seconds since the epoch of when the device was added (the certificate file's time) and when it last made a
    /// signed request (`None` if never recorded). Times only: the node holds no names for devices.
    pub fn device_times(&self, aid: &str, dev: &str) -> (Option<u64>, Option<u64>) {
        let secs = |p: PathBuf| fs::metadata(p).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs());
        (secs(self.dir(aid).join("devices").join(dev)), secs(self.dir(aid).join("seen").join(dev)))
    }

    /// Records that a registered device just made a request. Best effort: a failure only loses a timestamp.
    /// Takes the account lock `remove_device` holds and checks the certificate under it, so a revoke cannot leave
    /// a `seen` file behind. Blocking file I/O: call it off the async workers.
    pub fn touch_seen(&self, aid: &str, dev: &str) {
        let l = self.lock_of(aid);
        let _g = l.lock().unwrap();
        let d = self.dir(aid).join("seen");
        if self.device_cert(aid, dev).is_none() || fs::create_dir_all(&d).is_err() {
            return;
        }
        if let Ok(f) = fs::OpenOptions::new().write(true).create(true).truncate(false).open(d.join(dev)) {
            let _ = f.set_modified(std::time::SystemTime::now());
        }
    }

    fn write_atomic(path: &Path, data: &[u8]) -> Res<()> {
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        let mut f = fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        fs::rename(tmp, path)
    }

    /// Creates the account unless it exists or the node already holds `max_accounts`. The count and the
    /// creation happen under one lock, and a failed creation leaves nothing behind.
    pub fn create_account(&self, aid: &str, acct: &AccountFile, first_device: &str, cert: &str, max_accounts: usize) -> Res<Created> {
        let _c = self.create_lock.lock().unwrap();
        let d = self.dir(aid);
        if d.join("account.json").exists() {
            return Ok(Created::Exists);
        }
        if self.account_count() >= max_accounts {
            return Ok(Created::Full);
        }
        let made = (|| {
            for s in ["devices", "blobs", "updates"] {
                fs::create_dir_all(d.join(s))?;
            }
            Self::write_atomic(&d.join("devices").join(first_device), cert.as_bytes())?;
            Self::write_atomic(&d.join("account.json"), &serde_json::to_vec(acct).unwrap())
        })();
        if let Err(e) = made {
            let _ = fs::remove_dir_all(&d);
            self.usage.lock().unwrap().remove(aid);
            return Err(e);
        }
        Ok(Created::Ok)
    }

    /// Adds (or refreshes) a device. A new device costs one object like any other file.
    pub fn add_device(&self, aid: &str, dev: &str, cert: &str, quota: u64, max_objects: u64) -> Res<Added> {
        let l = self.lock_of(aid);
        let _g = l.lock().unwrap();
        let p = self.dir(aid).join("devices").join(dev);
        let fresh = !p.exists();
        if fresh {
            if self.devices(aid).len() >= MAX_DEVICES {
                return Ok(Added::TooMany);
            }
            if !self.fits(aid, cert.len(), quota, max_objects) {
                return Ok(Added::Quota);
            }
        }
        Self::write_atomic(&p, cert.as_bytes())?;
        if fresh {
            self.charge(aid, cert.len() as u64);
        }
        Ok(Added::Ok)
    }

    pub fn remove_device(&self, aid: &str, dev: &str) -> Res<()> {
        let l = self.lock_of(aid);
        let _g = l.lock().unwrap();
        let p = self.dir(aid).join("devices").join(dev);
        let len = fs::metadata(&p)?.len();
        fs::remove_file(p)?;
        let _ = fs::remove_file(self.dir(aid).join("seen").join(dev));
        let mut u = self.usage.lock().unwrap();
        if let Some(e) = u.get_mut(aid) {
            e.bytes = e.bytes.saturating_sub(charge_of(len));
            e.objects = e.objects.saturating_sub(1);
        }
        Ok(())
    }

    fn usage(&self, aid: &str) -> Usage {
        let mut u = self.usage.lock().unwrap();
        *u.entry(aid.to_string()).or_insert_with(|| {
            let mut t = Usage::default();
            for s in ["blobs", "updates", "devices"] {
                for m in fs::read_dir(self.dir(aid).join(s)).into_iter().flatten().filter_map(|e| e.ok()?.metadata().ok()) {
                    t.bytes += charge_of(m.len());
                    t.objects += 1;
                }
            }
            t
        })
    }

    fn charge(&self, aid: &str, len: u64) {
        let mut u = self.usage.lock().unwrap();
        let e = u.entry(aid.to_string()).or_default();
        e.bytes += charge_of(len);
        e.objects += 1;
    }

    fn fits(&self, aid: &str, len: usize, quota: u64, max_objects: u64) -> bool {
        let u = self.usage(aid);
        u.bytes + charge_of(len as u64) <= quota && u.objects < max_objects
    }

    /// Returns `Ok(false)` over quota or over the object cap.
    pub fn put_blob(&self, aid: &str, id: &str, data: &[u8], quota: u64, max_objects: u64) -> Res<bool> {
        let l = self.lock_of(aid);
        let _g = l.lock().unwrap();
        let p = self.dir(aid).join("blobs").join(id);
        if p.exists() {
            return Ok(true);
        }
        if !self.fits(aid, data.len(), quota, max_objects) {
            return Ok(false);
        }
        Self::write_atomic(&p, data)?;
        self.charge(aid, data.len() as u64);
        Ok(true)
    }

    pub fn get_blob(&self, aid: &str, id: &str) -> Option<Vec<u8>> {
        fs::read(self.dir(aid).join("blobs").join(id)).ok()
    }

    fn last_seq_locked(&self, aid: &str, seqs: &mut HashMap<String, u64>) -> u64 {
        *seqs.entry(aid.to_string()).or_insert_with(|| {
            fs::read_dir(self.dir(aid).join("updates"))
                .map(|d| d.filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u64>().ok()).max().unwrap_or(0))
                .unwrap_or(0)
        })
    }

    /// The number of the newest update (0 when there is none).
    pub fn head_seq(&self, aid: &str) -> u64 {
        let l = self.lock_of(aid);
        let _g = l.lock().unwrap();
        let mut seqs = self.next_seq.lock().unwrap();
        self.last_seq_locked(aid, &mut seqs)
    }

    /// The sequence number is consumed only after the file is on disk, so a failed write leaves no gap.
    pub fn append_update(&self, aid: &str, data: &[u8], quota: u64, max_objects: u64) -> Res<Option<u64>> {
        let l = self.lock_of(aid);
        let _g = l.lock().unwrap();
        if !self.fits(aid, data.len(), quota, max_objects) {
            return Ok(None);
        }
        let mut seqs = self.next_seq.lock().unwrap();
        let seq = self.last_seq_locked(aid, &mut seqs) + 1;
        Self::write_atomic(&self.dir(aid).join("updates").join(format!("{seq:012}")), data)?;
        seqs.insert(aid.to_string(), seq);
        self.charge(aid, data.len() as u64);
        Ok(Some(seq))
    }

    pub fn get_update(&self, aid: &str, seq: u64) -> Option<Vec<u8>> {
        fs::read(self.dir(aid).join("updates").join(format!("{seq:012}"))).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_write_does_not_burn_a_sequence_number() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        let aid = "a".repeat(64);
        let acct = AccountFile { account_pub: "00".repeat(32), sealed_keyring: serde_json::from_str(r#"{"v":1,"kdf":{"m_kib":64,"t":1,"p":1},"salt":"00","ct":"00"}"#).unwrap(), recovery_hash: "b".repeat(64) };
        assert_eq!(s.create_account(&aid, &acct, &"c".repeat(64), "cert", 1).unwrap(), Created::Ok);
        assert_eq!(s.append_update(&aid, &[1; 300], 1 << 20, 100).unwrap(), Some(1));
        let (up, off) = (s.dir(&aid).join("updates"), s.dir(&aid).join("updates.off"));
        fs::rename(&up, &off).unwrap(); // the disk "fails"
        assert!(s.append_update(&aid, &[2; 300], 1 << 20, 100).is_err());
        fs::rename(&off, &up).unwrap();
        assert_eq!(s.append_update(&aid, &[3; 300], 1 << 20, 100).unwrap(), Some(2), "no gap after the failure");
        assert!(s.get_update(&aid, 2).is_some());
    }

    #[test]
    fn small_objects_are_charged_a_block_and_counted() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        let aid = "a".repeat(64);
        let acct = AccountFile { account_pub: "00".repeat(32), sealed_keyring: serde_json::from_str(r#"{"v":1,"kdf":{"m_kib":64,"t":1,"p":1},"salt":"00","ct":"00"}"#).unwrap(), recovery_hash: "b".repeat(64) };
        assert_eq!(s.create_account(&aid, &acct, &"c".repeat(64), "cert", 1).unwrap(), Created::Ok);
        // Quota of 4 blocks, one taken by the first device: the fourth one-byte blob is refused although only a few bytes are stored.
        for i in 0..3u8 {
            assert!(s.put_blob(&aid, &format!("{i:064x}"), &[i], 4 * MIN_CHARGE, 100).unwrap());
        }
        assert!(!s.put_blob(&aid, &format!("{:064x}", 9), &[9], 4 * MIN_CHARGE, 100).unwrap());
        // Object count cap, independent of bytes.
        assert!(!s.put_blob(&aid, &format!("{:064x}", 10), &[9], u64::MAX, 3).unwrap());
    }

    #[test]
    fn touch_seen_waits_for_a_revoke_and_leaves_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let s = Arc::new(Store::open(dir.path()).unwrap());
        let aid = "a".repeat(64);
        let dev = format!("{:064x}", 0);
        assert_eq!(s.create_account(&aid, &acct(), &dev, "cert", 1).unwrap(), Created::Ok);
        let l = s.lock_of(&aid);
        let g = l.lock().unwrap(); // a revoke is in progress
        let s2 = s.clone();
        let (a2, d2) = (aid.clone(), dev.clone());
        let t = std::thread::spawn(move || s2.touch_seen(&a2, &d2));
        std::thread::sleep(std::time::Duration::from_millis(200));
        fs::remove_file(s.dir(&aid).join("devices").join(&dev)).unwrap(); // the revoke removes the certificate
        drop(g);
        t.join().unwrap();
        assert!(!s.dir(&aid).join("seen").join(&dev).exists(), "no orphan seen file");
        // A device that is still registered is recorded.
        assert_eq!(s.add_device(&aid, &dev, "cert", u64::MAX, 1000).unwrap(), Added::Ok);
        s.touch_seen(&aid, &dev);
        assert!(s.device_times(&aid, &dev).1.is_some());
        s.remove_device(&aid, &dev).unwrap();
        assert!(!s.dir(&aid).join("seen").join(&dev).exists());
    }

    fn acct() -> AccountFile {
        AccountFile { account_pub: "00".repeat(32), sealed_keyring: serde_json::from_str(r#"{"v":1,"kdf":{"m_kib":64,"t":1,"p":1},"salt":"00","ct":"00"}"#).unwrap(), recovery_hash: "b".repeat(64) }
    }

    #[test]
    fn devices_are_capped_and_metered() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        let aid = "a".repeat(64);
        assert_eq!(s.create_account(&aid, &acct(), &format!("{:064x}", 0), "cert", 1).unwrap(), Created::Ok);
        for i in 1..MAX_DEVICES {
            assert_eq!(s.add_device(&aid, &format!("{i:064x}"), "cert", u64::MAX, 1000).unwrap(), Added::Ok);
        }
        assert_eq!(s.add_device(&aid, &format!("{:064x}", 999), "cert", u64::MAX, 1000).unwrap(), Added::TooMany);
        // refreshing a known device is free, and every device counts as an object
        assert_eq!(s.add_device(&aid, &format!("{:064x}", 1), "cert2", u64::MAX, 1000).unwrap(), Added::Ok);
        assert_eq!(s.usage(&aid).objects, MAX_DEVICES as u64);
        s.remove_device(&aid, &format!("{:064x}", 1)).unwrap();
        assert_eq!(s.usage(&aid).objects, MAX_DEVICES as u64 - 1);
        // the object cap covers devices too
        let aid2 = "d".repeat(64);
        assert_eq!(s.create_account(&aid2, &acct(), &format!("{:064x}", 0), "cert", 2).unwrap(), Created::Ok);
        assert_eq!(s.add_device(&aid2, &format!("{:064x}", 5), "cert", u64::MAX, 1).unwrap(), Added::Quota);
    }

    #[test]
    fn account_creation_counts_under_one_lock() {
        let dir = tempfile::tempdir().unwrap();
        let s = Arc::new(Store::open(dir.path()).unwrap());
        let results: Vec<Created> = (0..8u8)
            .map(|i| {
                let s = s.clone();
                std::thread::spawn(move || s.create_account(&format!("{i:064x}"), &acct(), &"c".repeat(64), "cert", 1).unwrap())
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect();
        assert_eq!(results.iter().filter(|r| **r == Created::Ok).count(), 1);
        assert_eq!(s.account_count(), 1);
        // a half-made directory is not an account, and a repeat is "exists"
        fs::create_dir_all(dir.path().join("accounts").join("e".repeat(64))).unwrap();
        assert_eq!(s.account_count(), 1);
        let winner = (0..8u8).map(|i| format!("{i:064x}")).find(|id| s.account(id).is_some()).unwrap();
        assert_eq!(s.create_account(&winner, &acct(), &"c".repeat(64), "cert", 1).unwrap(), Created::Exists);
    }
}
