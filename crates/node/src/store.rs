//! On-disk layout:
//!
//! ```text
//! <dir>/accounts/<account id>/account.json     public key, sealed keyring, recovery hash, keyring version
//!                            /devices/<pub>    certificate (hex signature); its mtime is when the device was added
//!                            /seen/<pub>       empty; its mtime is when the device last made a request (updated at most every 10 min)
//!                            /blobs/<id>       ciphertext
//!                            /updates/<seq>    ciphertext, seq zero-padded to 12 digits
//!                            /totp.json        authenticator codes (`TotpFile`), only with `--totp`
//!                            /totp.lock        taken around every write of totp.json, also by `totp off`
//!                            /verified/<pub>   a device that typed a code (`Mark`, JSON)
//! <dir>/roots/<rid>                            one root slot (`RootSlot`, JSON), only with `--roots`
//!            /.lock                            taken around every root slot write, also by `roots remove`
//! ```
//! All ids are validated as 64 hex characters (a root record id: 32) before touching the file system.
//! On unix every folder is created 0700 and every file 0600 (only the node's own user), and data left open to other
//! users (by an older version) is made private when the store opens.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Serialize, Deserialize, Clone)]
pub struct AccountFile {
    pub account_pub: String,
    pub sealed_keyring: evolve_drive_core::Sealed,
    pub recovery_hash: String,
    /// One more with each keyring replace (`PUT /v1/accounts/:aid/keyring`). Files written before that route existed
    /// have no such field and read as 0.
    #[serde(default)]
    pub keyring_version: u64,
}

/// The highest keyring version the node accepts: 2^53 - 1, the largest whole number a JavaScript client holds exactly.
pub const MAX_KEYRING_VERSION: u64 = (1 << 53) - 1;

pub fn valid_id(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A root record id (`rid`, Evolve account spec 2): 32 lowercase hex characters.
pub fn valid_rid(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Root slots each owner (one account, or the setup code) may hold at once.
pub const ROOT_SLOTS_PER_OWNER: usize = 4;
/// A slot that has received no PUT is freed this many seconds after its claim.
pub const ROOT_SLOT_TTL: u64 = 3600;
/// The highest envelope version the node stores: 2^31 - 1, the highest the account page accepts (a node that stored a
/// higher one would hold a copy the page cannot read or replace).
pub const MAX_ROOT_VERSION: u64 = (1 << 31) - 1;
/// `RootSlot::owner` of a slot claimed with the setup code (an account id is 64 hex characters, so never this).
pub const SETUP_OWNER: &str = "setup";

/// One root slot (Evolve account spec 4.4), the whole of `<dir>/roots/<rid>`: written in one piece (temporary file,
/// fsync, rename), so a crash leaves either the old slot or the new one.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct RootSlot {
    /// Lowercase hex of SHA-256 over the 32 token bytes, as claimed. The token itself is never stored.
    pub token_sha256: String,
    /// `setup` when claimed with the setup code, otherwise the id of the account whose device signed the claim.
    pub owner: String,
    /// When it was claimed, in seconds since 1970.
    pub claimed: u64,
    /// The stored envelope's `version`; 0 while none is stored.
    pub version: u64,
    /// The envelope exactly as PUT (the HTTP body); none until the first PUT.
    pub envelope: Option<String>,
}

impl RootSlot {
    /// No PUT yet and `ROOT_SLOT_TTL` seconds or more since the claim: the slot is gone for every route and limit.
    pub fn freed(&self, now: u64) -> bool {
        self.envelope.is_none() && now.saturating_sub(self.claimed) >= ROOT_SLOT_TTL
    }

    /// Whether `hash` (SHA-256 of a token's 32 bytes) is this slot's, compared in constant time.
    fn token_is(&self, hash: &[u8; 32]) -> bool {
        let Some(stored) = hex::decode(&self.token_sha256).ok().and_then(|v| <[u8; 32]>::try_from(v).ok()) else { return false };
        stored.iter().zip(hash).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
    }
}

/// A slot file as read.
#[derive(Debug)]
pub enum SlotFile {
    Slot(RootSlot),
    /// Read, but not a slot (damaged, or written by something else): kept for the operator.
    Damaged,
    /// Could not be read (permissions, too many open files, ...): neither a slot nor the absence of one.
    Unreadable(std::io::Error),
}

/// What a claim did.
#[derive(Debug, PartialEq, Eq)]
pub enum Claimed {
    Ok,
    /// A slot for this rid exists (not freed, or a file that cannot be read as a slot, which is kept for the operator).
    Exists,
    /// The owner already holds `ROOT_SLOTS_PER_OWNER` slots.
    Limit,
}

/// What a PUT did.
#[derive(Debug, PartialEq, Eq)]
pub enum RootPut {
    Ok,
    /// No slot for this rid (or freed, or unreadable), or the token is not its token.
    NotFound,
    /// The version is not greater than the stored one.
    NotHigher,
}

/// The root slots of one data folder. Every write happens under a lock (one per process, then the folder's lock file,
/// which the operator's `roots remove` takes too), so a count and the claim it allows, or a version check and its
/// write, are one step. Reads take no lock: a slot file is only ever replaced whole.
pub struct Roots {
    dir: PathBuf,
    lock: Mutex<()>,
}

impl Roots {
    /// The slots of the node data folder `data_dir` (nothing is created until the first claim).
    pub fn new(data_dir: &Path) -> Roots {
        Roots { dir: data_dir.join("roots"), lock: Mutex::new(()) }
    }

    fn file(&self, rid: &str) -> Option<PathBuf> {
        valid_rid(rid).then(|| self.dir.join(rid))
    }

    fn locked(&self) -> Res<(std::sync::MutexGuard<'_, ()>, fs::File)> {
        let g = self.lock.lock().unwrap();
        private_dir(&self.dir)?;
        let mut o = fs::OpenOptions::new();
        o.write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        let f = o.open(self.dir.join(".lock"))?;
        f.lock()?;
        Ok((g, f))
    }

    fn sync_dir(&self) {
        if let Ok(f) = fs::File::open(&self.dir) {
            let _ = f.sync_all();
        }
    }

    /// The file at `path`; `None` only when there is no such file.
    fn read(path: &Path) -> Option<SlotFile> {
        match fs::read(path) {
            Ok(b) => Some(serde_json::from_slice(&b).map_or(SlotFile::Damaged, SlotFile::Slot)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => Some(SlotFile::Unreadable(e)),
        }
    }

    /// The slot for `rid`, unless there is none, its file is not a slot, or it was freed. A file that cannot be read is
    /// an error, not an absent slot.
    pub fn live(&self, rid: &str, now: u64) -> Res<Option<RootSlot>> {
        let Some(path) = self.file(rid) else { return Ok(None) };
        match Self::read(&path) {
            None | Some(SlotFile::Damaged) => Ok(None),
            Some(SlotFile::Unreadable(e)) => Err(e),
            Some(SlotFile::Slot(s)) => Ok((!s.freed(now)).then_some(s)),
        }
    }

    /// Every slot file in rid order, as read. Only a folder that cannot be listed is an error.
    pub fn list(&self) -> Res<Vec<(String, SlotFile)>> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(e),
        };
        let mut v = vec![];
        for e in entries {
            let Ok(name) = e?.file_name().into_string() else { continue };
            if !valid_rid(&name) {
                continue;
            }
            // `None`: erased since the folder was listed
            if let Some(f) = Self::read(&self.dir.join(&name)) {
                v.push((name, f));
            }
        }
        v.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(v)
    }

    /// Creates an empty slot for `rid` holding `token_sha256`, unless a slot for `rid` exists or `owner` already holds
    /// `per_owner` slots. Freed slots are removed first and count for nothing. A slot file that cannot be read may be
    /// one of the owner's, so it fails the claim (an error) rather than count as a free place.
    pub fn claim(&self, rid: &str, owner: &str, token_sha256: &str, now: u64, per_owner: usize) -> Res<Claimed> {
        let Some(path) = self.file(rid) else { return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput)) };
        let _l = self.locked()?;
        let (mut taken, mut held) = (false, 0usize);
        for (r, f) in self.list()? {
            match f {
                SlotFile::Slot(s) if s.freed(now) => {
                    let _ = fs::remove_file(self.dir.join(&r));
                }
                SlotFile::Slot(s) => {
                    taken |= r == rid;
                    held += usize::from(s.owner == owner);
                }
                SlotFile::Damaged => taken |= r == rid,
                SlotFile::Unreadable(e) => return Err(e),
            }
        }
        if taken {
            return Ok(Claimed::Exists);
        }
        if held >= per_owner {
            return Ok(Claimed::Limit);
        }
        let slot = RootSlot { token_sha256: token_sha256.to_string(), owner: owner.to_string(), claimed: now, version: 0, envelope: None };
        Store::write_atomic(&path, &serde_json::to_vec(&slot)?)?;
        self.sync_dir();
        Ok(Claimed::Ok)
    }

    /// Stores `envelope` (its `version` given) in the slot for `rid` when `token` (SHA-256 of the token bytes) is the
    /// slot's and `version` is greater than the stored one.
    pub fn put(&self, rid: &str, token: &[u8; 32], version: u64, envelope: &str, now: u64) -> Res<RootPut> {
        let Some(path) = self.file(rid) else { return Ok(RootPut::NotFound) };
        let _l = self.locked()?;
        let Some(mut s) = self.live(rid, now)?.filter(|s| s.token_is(token)) else { return Ok(RootPut::NotFound) };
        if version <= s.version {
            return Ok(RootPut::NotHigher);
        }
        s.version = version;
        s.envelope = Some(envelope.to_string());
        Store::write_atomic(&path, &serde_json::to_vec(&s)?)?;
        self.sync_dir();
        Ok(RootPut::Ok)
    }

    /// Whether a live slot for `rid` holds `token` (SHA-256 of the token bytes).
    pub fn holds(&self, rid: &str, token: &[u8; 32], now: u64) -> Res<bool> {
        Ok(self.live(rid, now)?.is_some_and(|s| s.token_is(token)))
    }

    /// The stored envelope when `token` is the slot's; `None` for no slot, no envelope yet, or another token.
    pub fn envelope(&self, rid: &str, token: &[u8; 32], now: u64) -> Res<Option<String>> {
        Ok(self.live(rid, now)?.filter(|s| s.token_is(token)).and_then(|s| s.envelope))
    }

    /// Erases the slot and its envelope when `token` is the slot's. `Ok(false)`: nothing erased.
    pub fn delete(&self, rid: &str, token: &[u8; 32], now: u64) -> Res<bool> {
        let Some(path) = self.file(rid) else { return Ok(false) };
        let _l = self.locked()?;
        if !self.holds(rid, token, now)? {
            return Ok(false);
        }
        fs::remove_file(path)?;
        self.sync_dir();
        Ok(true)
    }

    /// The operator's `roots remove`: erases the slot file for `rid` whatever it holds. `Ok(false)`: there is none.
    /// It takes the lock file the node made but never makes one: run as another user (with sudo, say), it would make a
    /// file the node cannot open, and every later write would fail. Without one it removes nothing (an error).
    pub fn remove(&self, rid: &str) -> Res<bool> {
        let Some(path) = self.file(rid) else { return Ok(false) };
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
            Ok(_) => {}
        }
        let _g = self.lock.lock().unwrap();
        let lock = match fs::OpenOptions::new().write(true).open(self.dir.join(".lock")) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(std::io::Error::new(e.kind(), "no lock file in the slot folder (the node makes it at the first claim); nothing removed"));
            }
            Err(e) => return Err(e),
        };
        lock.lock()?;
        match fs::remove_file(path) {
            Ok(()) => {
                self.sync_dir();
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
}

/// `<account>/totp.json` (`--totp`): the account's authenticator codes, written in one piece under the account lock and
/// `totp.lock`. Nothing in it opens without totp_key, which only devices hold (core `totp`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TotpFile {
    pub v: u32,
    /// The secret, sealed under totp_key (core `totp::seal_secret`), hex.
    pub secret: String,
    /// The last step accepted: a code for it or an earlier one is refused.
    pub step: u64,
    /// The wrong codes of each device that signed its tries, by device id: they block that device only, so a stolen
    /// device that logged out cannot lock the owner's other devices out.
    pub tries: BTreeMap<String, Tries>,
    /// The wrong codes sent with the recovery token (Emergency Kit sign-in), counted apart from every device's.
    pub kit: Tries,
    /// Recovery codes not used yet, each as hex of derive("evolve-drive v2 recovery code", code).
    pub codes: Vec<String>,
    /// How often a device needs a new code: "once", "30d" or "1d".
    pub ask: String,
    /// The device that turned codes on, and when (seconds since 1970): the other devices' code prompts say so.
    pub by: String,
    pub on: u64,
}

/// Wrong codes in a row from one device or from the Emergency Kit, and the block they set.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Tries {
    /// Wrong codes since the last right one (the lockout, and "N failed code attempts").
    pub fails: u32,
    /// No code is tried before this time (seconds since 1970); 0 for none.
    pub until: u64,
}

/// `<account>/verified/<device>`: the device typed a code (or a marked device typed one for it, or it signed in with
/// the Emergency Kit and a code). Times in seconds since 1970.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Mark {
    pub at: u64,
    /// Ends at this time; 0: until Log out, a revoke or "Sign out other devices".
    pub until: u64,
    /// This device typed the code itself.
    pub own: bool,
    /// Hex of BLAKE3 of the device's logout token: whoever holds the token can end this mark, and nothing else (the
    /// lock screen's Log out, where the keys are not open to sign).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out: Option<String>,
}

/// Opens `path` (0600) and takes its lock. `create`: the node makes it; `totp off` only opens one the node made.
fn lock_file(path: &Path, create: bool) -> Res<fs::File> {
    let mut o = fs::OpenOptions::new();
    o.write(true).create(create).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let f = o.open(path)?;
    f.lock()?;
    Ok(f)
}

/// The operator's `totp off`: removes the account's codes and every device mark, whatever they hold. `Ok(false)`: codes
/// are not on. Takes the lock file the node made but never makes one (run as another user it would make a file the node
/// cannot open); without one there are no codes to remove, or it is an error.
pub fn totp_off(data_dir: &Path, aid: &str) -> Res<bool> {
    if !valid_id(aid) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not an account id (64 hex characters)"));
    }
    let d = data_dir.join("accounts").join(aid);
    let _lock = match lock_file(&d.join("totp.lock"), false) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !d.join("totp.json").exists() => return Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(std::io::Error::new(e.kind(), "totp.json has no lock file beside it (the node makes one); nothing removed")),
        Err(e) => return Err(e),
    };
    let on = match fs::remove_file(d.join("totp.json")) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e),
    };
    match fs::remove_dir_all(d.join("verified")) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    if let Ok(f) = fs::File::open(&d) {
        let _ = f.sync_all();
    }
    Ok(on)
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

/// What a keyring replace did.
#[derive(Debug, PartialEq, Eq)]
pub enum Replaced {
    Ok,
    /// The version given is not the stored version plus one (or is above `MAX_KEYRING_VERSION`); holds the stored one.
    Conflict(u64),
    /// The signing device is not registered (any more).
    UnknownDevice,
    /// No readable `account.json`.
    NoAccount,
}

pub struct Store {
    root: PathBuf,
    /// One write lock per account (fsync of one account never stalls another). Bounded by the accounts.
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Makes "count the accounts, then create one" a single step.
    create_lock: Mutex<()>,
    usage: Mutex<HashMap<String, Usage>>,
    next_seq: Mutex<HashMap<String, u64>>,
    /// Root slots (`--roots`).
    pub roots: Roots,
}

type Res<T> = std::io::Result<T>;

/// Creates a folder and any missing parents, each with mode 0700 from the start (unix).
pub fn private_dir(p: &Path) -> Res<()> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(p)
}

/// What [`private_one`] did with one folder or file.
#[cfg(unix)]
#[derive(Debug, PartialEq)]
enum Private {
    /// Already private (0700 or 0600 or tighter).
    Already,
    /// Made private.
    Fixed,
    /// The change was refused (owned by this user but not changeable): not looked inside.
    Failed,
    /// Not touched and not looked inside: owned by another user, a file with more than one name (a hard link may be
    /// a file outside the data folder), or not the kind expected (a link, a pipe: the path was swapped).
    LeftAlone,
}

/// Makes one folder or file private (0700 or 0600) through an open handle: the path is opened without following a
/// link and without waiting on a pipe, and the checks and the change are made on that handle (fstat, fchmod), so a
/// path swapped for a link after it was listed changes nothing outside.
#[cfg(unix)]
fn private_one(p: &Path, dir: bool, owner: u32) -> Private {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let mut o = fs::OpenOptions::new();
    o.read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC | if dir { libc::O_DIRECTORY } else { 0 });
    let Ok(f) = o.open(p) else { return Private::LeftAlone };
    let Ok(m) = f.metadata() else { return Private::LeftAlone };
    let kind_ok = if dir { m.is_dir() } else { m.is_file() && m.nlink() == 1 };
    if !kind_ok || m.uid() != owner {
        return Private::LeftAlone;
    }
    if m.mode() & 0o077 == 0 {
        return Private::Already;
    }
    match f.set_permissions(fs::Permissions::from_mode(if dir { 0o700 } else { 0o600 })) {
        Ok(()) => Private::Fixed,
        Err(_) => Private::Failed,
    }
}

/// Makes the data folder, `setup-code` and everything under `accounts/` private to this user (folders 0700, files
/// 0600) where other users had any access, for data written by an older version. Folders are made private before
/// they are looked inside, and only folders owned by the data folder's owner and now private are looked inside, so
/// nobody else can swap what is in them meanwhile. Links are not followed. Unix only; problems are reported, not fatal.
fn make_private(root: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
        let (mut fixed, mut failed, mut left) = (0u64, 0u64, 0u64);
        let mut count = |r: Private| -> bool {
            match r {
                Private::Already => true,
                Private::Fixed => {
                    fixed += 1;
                    true
                }
                Private::Failed => {
                    failed += 1;
                    false
                }
                Private::LeftAlone => {
                    left += 1;
                    false
                }
            }
        };
        // the data folder is the one given to the node (followed if it is a link); its owner is the owner of the data
        let Ok(f) = fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC).open(root) else { return };
        let Ok(m) = f.metadata() else { return };
        let owner = m.uid();
        let root_ok = m.mode() & 0o077 == 0 || count(match f.set_permissions(fs::Permissions::from_mode(0o700)) {
            Ok(()) => Private::Fixed,
            Err(_) => Private::Failed,
        });
        if root_ok {
            let code = root.join("setup-code");
            if fs::symlink_metadata(&code).is_ok_and(|m| m.is_file()) {
                count(private_one(&code, false, owner));
            }
            let mut todo = vec![root.join("accounts")];
            while let Some(d) = todo.pop() {
                if !count(private_one(&d, true, owner)) {
                    continue;
                }
                for e in fs::read_dir(&d).into_iter().flatten().flatten() {
                    let Ok(t) = e.file_type() else { continue }; // of the entry itself: a link is neither
                    if t.is_dir() {
                        todo.push(e.path());
                    } else if t.is_file() {
                        count(private_one(&e.path(), false, owner));
                    }
                }
            }
        }
        if fixed > 0 {
            eprintln!("evolve-drive-node: made {fixed} folder(s) and file(s) in {} private to this user (0700 and 0600)", root.display());
        }
        if failed > 0 {
            eprintln!("evolve-drive-node: warning: could not make {failed} folder(s) or file(s) in {} private; what is inside them was not changed", root.display());
        }
        if left > 0 {
            eprintln!(
                "evolve-drive-node: warning: left {left} folder(s) or file(s) in {} as they are: owned by another user, a file with more than one name (hard link), or changed while being checked",
                root.display()
            );
        }
    }
    #[cfg(not(unix))]
    let _ = root;
}

impl Store {
    pub fn open(root: &Path) -> Res<Store> {
        private_dir(&root.join("accounts"))?;
        make_private(root);
        Ok(Store { root: root.to_path_buf(), locks: Default::default(), create_lock: Mutex::new(()), usage: Default::default(), next_seq: Default::default(), roots: Roots::new(root) })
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
        if self.device_cert(aid, dev).is_none() || private_dir(&d).is_err() {
            return;
        }
        let mut o = fs::OpenOptions::new();
        o.write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        if let Ok(f) = o.open(d.join(dev)) {
            let _ = f.set_modified(std::time::SystemTime::now());
        }
    }

    /// Writes a temporary file (mode 0600) and renames it over `path`.
    fn write_atomic(path: &Path, data: &[u8]) -> Res<()> {
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        let mut o = fs::OpenOptions::new();
        o.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        let mut f = o.open(&tmp)?;
        #[cfg(unix)]
        f.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?; // a leftover from a crash keeps its mode on open
        f.write_all(data)?;
        f.sync_all()?;
        fs::rename(tmp, path)
    }

    /// Replaces the sealed keyring when `version` is exactly the stored version plus one and at most
    /// `MAX_KEYRING_VERSION`, and only while device `dev` is registered. The check and the write happen under the
    /// account lock, which a revoke also takes, so of two racing replaces with the same version exactly one is stored
    /// and a device revoked meanwhile stores nothing. `account.json` is written like every other file (temporary
    /// file, fsync, rename), then its folder is synced (best effort) so the rename itself is on disk.
    pub fn replace_keyring(&self, aid: &str, dev: &str, version: u64, sealed: &evolve_drive_core::Sealed) -> Res<Replaced> {
        let l = self.lock_of(aid);
        let _g = l.lock().unwrap();
        if self.device_cert(aid, dev).is_none() {
            return Ok(Replaced::UnknownDevice);
        }
        let Some(mut acct) = self.account(aid) else { return Ok(Replaced::NoAccount) };
        if version > MAX_KEYRING_VERSION || acct.keyring_version.checked_add(1) != Some(version) {
            return Ok(Replaced::Conflict(acct.keyring_version));
        }
        acct.sealed_keyring = sealed.clone();
        acct.keyring_version = version;
        let d = self.dir(aid);
        Self::write_atomic(&d.join("account.json"), &serde_json::to_vec(&acct)?)?;
        if let Ok(f) = fs::File::open(&d) {
            let _ = f.sync_all();
        }
        Ok(Replaced::Ok)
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
                private_dir(&d.join(s))?;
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
        let _ = fs::remove_file(self.dir(aid).join("verified").join(dev));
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

    // ---- authenticator codes (`--totp`) ----

    /// The account's codes; `None` when they are off. A file that cannot be read or is not a `TotpFile` is an error, so
    /// every caller fails closed.
    pub fn totp(&self, aid: &str) -> Res<Option<TotpFile>> {
        match fs::read(self.dir(aid).join("totp.json")) {
            Ok(b) => serde_json::from_slice(&b).map(Some).map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "totp.json is damaged")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Runs `f` on the account's codes under the account lock and `totp.lock`, then stores what it left if that changed:
    /// written in one piece, or (`None`) removed with every device mark. The lock file is made only when codes are on or
    /// turned on, so an account without codes gets no new file.
    pub fn totp_update<T>(&self, aid: &str, f: impl FnOnce(&mut Option<TotpFile>) -> T) -> Res<T> {
        let l = self.lock_of(aid);
        let _g = l.lock().unwrap();
        let d = self.dir(aid);
        if !d.join("account.json").exists() {
            return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        }
        // only the node makes totp.json, under the account lock: while it is absent `totp off` has nothing to race with
        let mut lock = if d.join("totp.json").exists() { Some(lock_file(&d.join("totp.lock"), true)?) } else { None };
        let before = self.totp(aid)?;
        let mut t = before.clone();
        let r = f(&mut t);
        if t != before {
            if lock.is_none() {
                lock = Some(lock_file(&d.join("totp.lock"), true)?);
            }
            let _lock = lock;
            match &t {
                Some(t) => Self::write_atomic(&d.join("totp.json"), &serde_json::to_vec(t)?)?,
                None => {
                    fs::remove_file(d.join("totp.json"))?;
                    self.unmark_locked(aid, None)?;
                }
            }
            if let Ok(f) = fs::File::open(&d) {
                let _ = f.sync_all();
            }
        }
        Ok(r)
    }

    /// Marks device `dev` (it typed a code). Under the account lock, which a revoke takes too, and only while the device
    /// is registered: `Ok(false)` if it is not (any more). A logout token of the mark it replaces stays (the same page
    /// still holds it).
    pub fn mark(&self, aid: &str, dev: &str, mut m: Mark) -> Res<bool> {
        let l = self.lock_of(aid);
        let _g = l.lock().unwrap();
        if self.device_cert(aid, dev).is_none() {
            return Ok(false);
        }
        if m.out.is_none() {
            m.out = self.mark_of(aid, dev).and_then(|old| old.out);
        }
        let d = self.dir(aid).join("verified");
        private_dir(&d)?;
        Self::write_atomic(&d.join(dev), &serde_json::to_vec(&m)?)?;
        Ok(true)
    }

    /// Device `dev`'s mark, if it has one that reads.
    pub fn mark_of(&self, aid: &str, dev: &str) -> Option<Mark> {
        if !valid_id(dev) {
            return None;
        }
        serde_json::from_slice(&fs::read(self.dir(aid).join("verified").join(dev)).ok()?).ok()
    }

    /// Removes the marks of every device but `keep` ("Sign out other devices"; codes turned on or off: every device).
    pub fn unmark_all_but(&self, aid: &str, keep: Option<&str>) -> Res<()> {
        let l = self.lock_of(aid);
        let _g = l.lock().unwrap();
        self.unmark_locked(aid, keep)
    }

    fn unmark_locked(&self, aid: &str, keep: Option<&str>) -> Res<()> {
        let d = self.dir(aid).join("verified");
        let names = match fs::read_dir(&d) {
            Ok(r) => r.filter_map(|e| e.ok()?.file_name().into_string().ok()).collect::<Vec<_>>(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        for n in names.iter().filter(|n| Some(n.as_str()) != keep) {
            match fs::remove_file(d.join(n)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        if keep.is_none() {
            match fs::remove_dir(&d) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        Ok(())
    }

    /// Runs `f` on device `dev`'s mark under the account lock, then stores what it left if that changed (`None` removes
    /// it). A mark never comes back for a device that was revoked meanwhile: a revoke removes it under the same lock.
    pub fn mark_update<T>(&self, aid: &str, dev: &str, f: impl FnOnce(&mut Option<Mark>) -> T) -> Res<T> {
        let l = self.lock_of(aid);
        let _g = l.lock().unwrap();
        let before = self.mark_of(aid, dev);
        let mut m = before.clone();
        let r = f(&mut m);
        if m != before {
            let p = self.dir(aid).join("verified").join(dev);
            match &m {
                Some(m) => Self::write_atomic(&p, &serde_json::to_vec(m)?)?,
                None => match fs::remove_file(p) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
                    _ => {}
                },
            }
        }
        Ok(r)
    }

    /// Removes device `dev`'s mark (Log out).
    pub fn unmark(&self, aid: &str, dev: &str) -> Res<()> {
        let l = self.lock_of(aid);
        let _g = l.lock().unwrap();
        match fs::remove_file(self.dir(aid).join("verified").join(dev)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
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
        let acct = AccountFile { account_pub: "00".repeat(32), sealed_keyring: serde_json::from_str(r#"{"v":1,"kdf":{"m_kib":64,"t":1,"p":1},"salt":"00","ct":"00"}"#).unwrap(), recovery_hash: "b".repeat(64), keyring_version: 0 };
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
        let acct = AccountFile { account_pub: "00".repeat(32), sealed_keyring: serde_json::from_str(r#"{"v":1,"kdf":{"m_kib":64,"t":1,"p":1},"salt":"00","ct":"00"}"#).unwrap(), recovery_hash: "b".repeat(64), keyring_version: 0 };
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
        AccountFile { account_pub: "00".repeat(32), sealed_keyring: serde_json::from_str(r#"{"v":1,"kdf":{"m_kib":64,"t":1,"p":1},"salt":"00","ct":"00"}"#).unwrap(), recovery_hash: "b".repeat(64), keyring_version: 0 }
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

    /// Folders 0700 and files 0600 from the start, and data left open to other users (by an older version) is made
    /// private when the node starts. A symbolic link is never followed.
    #[cfg(unix)]
    #[test]
    fn data_is_private_to_the_node_user_and_older_data_is_tightened_at_start() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777;
        let set = |p: &Path, m: u32| fs::set_permissions(p, fs::Permissions::from_mode(m)).unwrap();
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("node-data");
        let s = Store::open(&root).unwrap();
        let (aid, dev, blob) = ("a".repeat(64), format!("{:064x}", 0), "b".repeat(64));
        assert_eq!(s.create_account(&aid, &acct(), &dev, "cert", 1).unwrap(), Created::Ok);
        assert!(s.put_blob(&aid, &blob, &[1; 10], u64::MAX, 100).unwrap());
        assert_eq!(s.append_update(&aid, &[2; 300], u64::MAX, 100).unwrap(), Some(1));
        s.touch_seen(&aid, &dev);
        drop(s);
        let a = root.join("accounts").join(&aid);
        let dirs = [root.clone(), root.join("accounts"), a.clone(), a.join("devices"), a.join("blobs"), a.join("updates"), a.join("seen")];
        let files = [a.join("account.json"), a.join("devices").join(&dev), a.join("blobs").join(&blob), a.join("updates").join(format!("{:012}", 1)), a.join("seen").join(&dev)];
        for d in &dirs {
            assert_eq!(mode(d), 0o700, "{}", d.display());
        }
        for f in &files {
            assert_eq!(mode(f), 0o600, "{}", f.display());
        }
        // as an older version left them (the owner's node had 775 and 664), plus a link to a file outside
        for d in &dirs {
            set(d, 0o775);
        }
        for f in &files {
            set(f, 0o664);
        }
        fs::write(root.join("setup-code"), "CODE").unwrap();
        set(&root.join("setup-code"), 0o644);
        let outside = t.path().join("outside.txt");
        fs::write(&outside, "not the node's").unwrap();
        set(&outside, 0o644);
        std::os::unix::fs::symlink(&outside, a.join("blobs").join("c".repeat(64))).unwrap();
        // and a hard link to a file outside: one file with two names, so changing it would change the outside one
        let linked = t.path().join("linked.txt");
        fs::write(&linked, "not the node's either").unwrap();
        set(&linked, 0o644);
        fs::hard_link(&linked, a.join("updates").join(format!("{:012}", 2))).unwrap();
        Store::open(&root).unwrap();
        for d in &dirs {
            assert_eq!(mode(d), 0o700, "{}", d.display());
        }
        for f in files.iter().chain([&root.join("setup-code")]) {
            assert_eq!(mode(f), 0o600, "{}", f.display());
        }
        assert_eq!(mode(&outside), 0o644, "a link is not followed");
        assert_eq!(mode(&linked), 0o644, "a file with more than one name is left alone");
    }

    /// The step that makes one path private works on what it opened: a path swapped for a link to a file or folder
    /// outside is not followed; a file with a second name and anything another user owns are left alone.
    #[cfg(unix)]
    #[test]
    fn making_one_path_private_never_follows_a_link_or_touches_what_is_not_the_nodes() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mode = |p: &Path| fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777;
        let set = |p: &Path, m: u32| fs::set_permissions(p, fs::Permissions::from_mode(m)).unwrap();
        let t = tempfile::tempdir().unwrap();
        let me = fs::metadata(t.path()).unwrap().uid();
        let (out_file, out_dir) = (t.path().join("outside.txt"), t.path().join("outside"));
        fs::write(&out_file, "x").unwrap();
        set(&out_file, 0o644);
        fs::create_dir(&out_dir).unwrap();
        set(&out_dir, 0o755);
        // stand-ins for a file and a folder swapped for a link after they were listed as a plain file and folder
        let (l_file, l_dir) = (t.path().join("was-a-file"), t.path().join("was-a-folder"));
        std::os::unix::fs::symlink(&out_file, &l_file).unwrap();
        std::os::unix::fs::symlink(&out_dir, &l_dir).unwrap();
        assert_eq!(private_one(&l_file, false, me), Private::LeftAlone);
        assert_eq!(private_one(&l_dir, true, me), Private::LeftAlone);
        assert_eq!((mode(&out_file), mode(&out_dir)), (0o644, 0o755), "the links were not followed");
        // a second name for a file outside
        let second = t.path().join("second-name");
        fs::hard_link(&out_file, &second).unwrap();
        assert_eq!(private_one(&second, false, me), Private::LeftAlone);
        assert_eq!(mode(&out_file), 0o644, "a file with two names is left alone");
        // owned by another user (stand-in: the owner given is another uid)
        let mine = t.path().join("mine.txt");
        fs::write(&mine, "m").unwrap();
        set(&mine, 0o644);
        assert_eq!(private_one(&mine, false, me.wrapping_add(1)), Private::LeftAlone);
        assert_eq!(private_one(&out_dir, true, me.wrapping_add(1)), Private::LeftAlone);
        assert_eq!((mode(&mine), mode(&out_dir)), (0o644, 0o755));
        // not the kind expected
        assert_eq!(private_one(&out_dir, false, me), Private::LeftAlone);
        assert_eq!(private_one(&mine, true, me), Private::LeftAlone);
        // this user's, the kind expected, one name: made private, then already private
        assert_eq!(private_one(&mine, false, me), Private::Fixed);
        assert_eq!(private_one(&mine, false, me), Private::Already);
        assert_eq!(private_one(&out_dir, true, me), Private::Fixed);
        assert_eq!((mode(&mine), mode(&out_dir)), (0o600, 0o700));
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
