//! The drive: folder tree CRDT plus the queue of things to upload.
//!
//! The tree is one Loro movable tree. Each node's metadata map holds `kind` ("file" or "folder"),
//! `name`, and for files `size`, `mtime` and `manifest` (the manifest blob id). Renames set `name`
//! (last writer wins per field), moves are tree moves (Loro resolves concurrent moves and refuses
//! cycles), deletes move the node to Loro's deleted root.
//!
//! A spreadsheet is a tree node of kind "sheet" (its name lives in the tree) whose content is a separate Loro
//! document (`sheet.rs`), kept by node id. Its updates travel in the same encrypted log: the sealed plaintext is
//! `EVSH`, one length byte, the sheet id, then the Loro bytes. The tree's updates are plain Loro bytes.
//!
//! Local changes leave as encrypted updates: the ops this device created since the last
//! acknowledged upload, padded to a size bucket and sealed with a subkey of the drive key.

use crate::crypto::{blake3_hex, is_zero, open, pad_prefixed, seal, unpad_prefixed};
use crate::error::{err, Error, Result};
use crate::files::{encrypt_file, Blob};
use crate::keys::*;
use crate::sheet::SheetDoc;
use loro::{CounterSpan, ExportMode, IdSpan, LoroDoc, LoroValue, TreeID, TreeParentId, ValueOrContainer};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use zeroize::Zeroizing;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Entry {
    pub id: String,
    pub parent: String,
    pub name: String,
    /// "file" or "folder"
    pub kind: String,
    pub size: u64,
    pub mtime: i64,
    pub manifest: String,
}

/// What a node needs to register an account.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Registration {
    pub account_id: String,
    pub account_pub: String,
    pub device_pub: String,
    pub cert: String,
    pub sealed_keyring: Sealed,
    /// BLAKE3 of the recovery token (see `SecretKey::recovery_token`).
    pub recovery_hash: String,
}

/// What the keyring replace route takes (`PUT /v1/accounts/:aid/keyring`, Evolve account spec 4.6): the keyring
/// sealed under a new passphrase, and a version one higher than the one the node holds.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KeyringUpdate {
    pub version: u64,
    pub sealed_keyring: Sealed,
}

/// Secrets of one signed-in device, sealed for local storage.
#[derive(Serialize, Deserialize)]
struct DeviceState {
    keyring: Keyring,
    device: DeviceKeys,
}

const SHEET_MAGIC: &[u8] = b"EVSH";

/// What `export_cache` saves: the tree, the sheets, the upload queue and the sync cursor.
#[derive(Serialize, Deserialize)]
struct Cache {
    v: u32,
    account: String,
    cursor: u64,
    peer: u64,
    acked: i32,
    doc: String,
    pending: BTreeMap<String, String>,
    sheets: BTreeMap<String, CacheSheet>,
}

#[derive(Serialize, Deserialize)]
struct CacheSheet {
    peer: u64,
    acked: i32,
    doc: String,
}

pub struct Drive {
    pub(crate) keyring: Keyring,
    pub(crate) device: DeviceKeys,
    pub(crate) secret_key: SecretKey,
    doc: LoroDoc,
    acked_counter: i32,
    inflight_counter: i32,
    pending: BTreeMap<String, Vec<u8>>,
    pub cursor: u64,
    sheets: BTreeMap<String, SheetDoc>,
    sheet_inflight: Option<String>,
}

fn parse_id(s: &str) -> Result<TreeID> {
    TreeID::try_from(s).map_err(|_| Error("bad node id".into()))
}

/// Most device labels read back from the drive.
const MAX_LABELS: usize = 256;

impl Drive {
    pub(crate) fn from_parts(keyring: Keyring, device: DeviceKeys, secret_key: SecretKey) -> Drive {
        Drive {
            keyring,
            device,
            secret_key,
            doc: LoroDoc::new(),
            acked_counter: 0,
            inflight_counter: 0,
            pending: BTreeMap::new(),
            cursor: 0,
            sheets: BTreeMap::new(),
            sheet_inflight: None,
        }
    }

    // ---- accounts and devices ----

    /// Creates keys for a new account and its first device.
    pub fn create_account(passphrase: &str, kdf: KdfParams) -> Result<(Drive, Registration)> {
        if passphrase.trim().chars().count() < 8 {
            return err("passphrase must have at least 8 characters");
        }
        Drive::register_new(passphrase, kdf, Keyring::generate(), SecretKey::generate())
    }

    /// Creates a derived account (Evolve account spec 3.2, Drive `ensure`): as `create_account`, except that the
    /// Secret Key and the account signing seed are given, so a retry with the same two reaches the same account id.
    /// The box secret, the drive key and the device keys are random, as in `create_account`. Not reachable from the
    /// web app or the node yet. All-zero inputs are refused.
    pub fn create_derived_account(passphrase: &str, kdf: KdfParams, secret_key: SecretKey, sign_seed: &[u8; 32]) -> Result<(Drive, Registration)> {
        if passphrase.trim().chars().count() < 8 {
            return err("passphrase must have at least 8 characters");
        }
        if is_zero(&secret_key.0) {
            return err("the Secret Key is empty");
        }
        Drive::register_new(passphrase, kdf, Keyring::from_sign_seed(sign_seed)?, secret_key)
    }

    fn register_new(passphrase: &str, kdf: KdfParams, keyring: Keyring, sk: SecretKey) -> Result<(Drive, Registration)> {
        let device = DeviceKeys::generate();
        let account_id = keyring.account_id();
        let plaintext = Zeroizing::new(serde_json::to_vec(&keyring)?);
        let sealed = seal_with_passphrase(passphrase, &sk, kdf, &account_id, &plaintext)?;
        let reg = Registration {
            account_id,
            account_pub: hex::encode(keyring.sign_pub()),
            device_pub: hex::encode(device.sign_pub()),
            cert: make_cert(&keyring, &device.sign_pub()),
            sealed_keyring: sealed,
            recovery_hash: blake3_hex(sk.recovery_token().as_bytes()),
        };
        Ok((Drive::from_parts(keyring, device, sk), reg))
    }

    /// Signs in on a new device with the Emergency Kit (sealed keyring from the node, passphrase,
    /// Secret Key). Returns the drive and a certificate for the new device for the node to store.
    pub fn recover(account_id: &str, sealed_keyring: &Sealed, passphrase: &str, secret_key: &str) -> Result<(Drive, String, String)> {
        let sk = SecretKey::parse(secret_key)?;
        let keyring: Keyring = serde_json::from_slice(&open_with_passphrase(passphrase, &sk, account_id, sealed_keyring)?)?;
        if keyring.account_id() != account_id {
            return err("keyring belongs to a different account");
        }
        let device = DeviceKeys::generate();
        let (pubhex, cert) = (hex::encode(device.sign_pub()), make_cert(&keyring, &device.sign_pub()));
        Ok((Drive::from_parts(keyring, device, sk), pubhex, cert))
    }

    /// Re-seals the account keyring under a new passphrase with the same Secret Key, for the keyring replace route
    /// (Evolve account spec 4.6 and 5.1). `current` is the sealed keyring the node holds and `current_version` its
    /// `keyring_version` (0 when it has none); the result carries `current_version + 1`. Fails closed: unless the
    /// old passphrase opens `current` and what it opens is this device's keyring, nothing is sealed. The opened
    /// bytes are sealed again unchanged, so the Secret Key, signing seed, box secret, drive key (and the recovery
    /// hash) stay the same and fields a newer client added are kept. The seal stays `Sealed` v1 (spec 7). `kdf`
    /// should be `KdfParams::DEFAULT`; settings the open side would refuse are refused here and nothing is sealed.
    /// This device's local state (`seal_state`) is separate: the caller re-seals it if it uses the same passphrase.
    pub fn change_passphrase(&self, current: &Sealed, current_version: u64, old_passphrase: &str, new_passphrase: &str, kdf: KdfParams) -> Result<KeyringUpdate> {
        if new_passphrase.trim().chars().count() < 8 {
            return err("passphrase must have at least 8 characters");
        }
        let version = current_version.checked_add(1).ok_or_else(|| Error("keyring version out of range".into()))?;
        let account_id = self.account_id();
        let plaintext = Zeroizing::new(open_with_passphrase(old_passphrase, &self.secret_key, &account_id, current)?);
        // A fixed message: a serde error could quote part of the plaintext.
        let opened: Keyring = serde_json::from_slice(&plaintext).map_err(|_| Error("unreadable keyring".into()))?;
        if !opened.same_secrets(&self.keyring) {
            return err("the stored keyring is not this device's keyring");
        }
        let sealed_keyring = seal_with_passphrase(new_passphrase, &self.secret_key, kdf, &account_id, &plaintext)?;
        Ok(KeyringUpdate { version, sealed_keyring })
    }

    pub fn account_id(&self) -> String {
        self.keyring.account_id()
    }
    pub fn device_pub(&self) -> String {
        hex::encode(self.device.sign_pub())
    }
    pub fn secret_key_display(&self) -> String {
        self.secret_key.display()
    }
    pub fn recovery_token(&self) -> String {
        self.secret_key.recovery_token()
    }

    /// Seals this device's keys for local storage (browser storage, a file).
    pub fn seal_state(&self, passphrase: &str, kdf: KdfParams) -> Result<Sealed> {
        let st = DeviceState { keyring: self.keyring.clone(), device: self.device.clone() };
        seal_with_passphrase(passphrase, &self.secret_key, kdf, "evolve-drive/v1/device-state", &serde_json::to_vec(&st)?)
    }

    pub fn unlock(sealed: &Sealed, passphrase: &str, secret_key: &str) -> Result<Drive> {
        let sk = SecretKey::parse(secret_key)?;
        let st: DeviceState = serde_json::from_slice(&open_with_passphrase(passphrase, &sk, "evolve-drive/v1/device-state", sealed)?)?;
        Ok(Drive::from_parts(st.keyring, st.device, sk))
    }

    pub fn sign(&self, method: &str, path: &str, body: &[u8], time: u64) -> RequestAuth {
        sign_request(&self.device, &self.account_id(), method, path, body, time)
    }

    // ---- tree ----

    fn tree(&self) -> loro::LoroTree {
        self.doc.get_tree("tree")
    }

    fn parent_of(&self, parent: Option<&str>) -> Result<TreeParentId> {
        match parent {
            None | Some("") => Ok(TreeParentId::Root),
            Some(p) => {
                let id = parse_id(p)?;
                if !self.tree().contains(id) || self.tree().is_node_deleted(&id).unwrap_or(true) {
                    return err("parent folder not found");
                }
                if self.meta_str(id, "kind").as_deref() != Some("folder") {
                    return err("parent is not a folder");
                }
                Ok(TreeParentId::Node(id))
            }
        }
    }

    fn meta_val(&self, id: TreeID, key: &str) -> Option<LoroValue> {
        match self.tree().get_meta(id).ok()?.get(key)? {
            ValueOrContainer::Value(v) => Some(v),
            _ => None,
        }
    }
    fn meta_str(&self, id: TreeID, key: &str) -> Option<String> {
        match self.meta_val(id, key)? {
            LoroValue::String(s) => Some(s.to_string()),
            _ => None,
        }
    }
    fn meta_i64(&self, id: TreeID, key: &str) -> i64 {
        match self.meta_val(id, key) {
            Some(LoroValue::I64(n)) => n,
            _ => 0,
        }
    }

    fn entry(&self, id: TreeID) -> Entry {
        let parent = match self.tree().parent(id) {
            Some(TreeParentId::Node(p)) => p.to_string(),
            _ => String::new(),
        };
        Entry {
            id: id.to_string(),
            parent,
            name: self.meta_str(id, "name").unwrap_or_default(),
            kind: self.meta_str(id, "kind").unwrap_or_else(|| "file".into()),
            size: self.meta_i64(id, "size") as u64,
            mtime: self.meta_i64(id, "mtime"),
            manifest: self.meta_str(id, "manifest").unwrap_or_default(),
        }
    }

    // ---- device labels ----
    // A human name for each paired device ("Anna's phone", "AI assistant (laptop)"), kept inside the encrypted
    // drive (a Loro map "devices": device key -> label), so the node, which lists devices by key only, never
    // learns it. By convention a device writes only its own entry; any paired device holds the keys and could
    // write another's (a label is a hint for the person, not proof of who a device is).

    /// Control (Cc) and format (Cf) characters: bidi overrides and isolates, zero-width characters, BOM, and so on.
    /// A label with these could imitate another device's name, so they never survive.
    fn is_hidden_char(c: char) -> bool {
        c.is_control()
            || matches!(c as u32,
                0x00AD | 0x0600..=0x0605 | 0x061C | 0x06DD | 0x070F | 0x0890..=0x0891 | 0x08E2 | 0x180E
                | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2064 | 0x2066..=0x206F | 0xFEFF | 0xFFF9..=0xFFFB
                | 0x110BD | 0x110CD | 0x13430..=0x1343F | 0x1BCA0..=0x1BCA3 | 0x1D173..=0x1D17A | 0xE0001 | 0xE0020..=0xE007F)
    }

    /// A label cleaned for storage: control and format characters dropped, whitespace trimmed, at most 60
    /// characters. Lazy: it stops reading after 60 kept characters, however long the input is.
    pub fn clean_label(label: &str) -> String {
        let s: String = label.chars().filter(|c| !Self::is_hidden_char(*c)).take(60).collect();
        s.trim().to_string()
    }

    /// Sets this device's own label (an empty label removes it).
    pub fn set_device_label(&self, label: &str) -> Result<()> {
        let l = Self::clean_label(label);
        let m = self.doc.get_map("devices");
        if l.is_empty() {
            m.delete(&self.device_pub())?;
        } else {
            m.insert(&self.device_pub(), l)?;
        }
        self.doc.commit();
        Ok(())
    }

    /// Drops the label of a device that was revoked.
    pub fn forget_device_label(&self, device_pub: &str) -> Result<()> {
        self.doc.get_map("devices").delete(device_pub)?;
        self.doc.commit();
        Ok(())
    }

    /// Drops the labels of every device whose key is not in `paired` (call it with the node's current device
    /// list; `set_device_label` itself does not know that list, so it does not prune).
    pub fn prune_device_labels(&self, paired: &[String]) -> Result<()> {
        let m = self.doc.get_map("devices");
        let stale: Vec<String> = m.keys().map(|k| k.to_string()).filter(|k| !paired.contains(k)).collect();
        for k in &stale {
            m.delete(k)?;
        }
        if !stale.is_empty() {
            self.doc.commit();
        }
        Ok(())
    }

    /// Every known label, by device key. Keys that are not 64 lowercase hex characters are skipped (a peer can
    /// write any key), and at most `MAX_LABELS` entries are returned.
    pub fn device_labels(&self) -> BTreeMap<String, String> {
        let m = self.doc.get_map("devices");
        let mut out = BTreeMap::new();
        for k in m.keys() {
            if out.len() >= MAX_LABELS {
                break;
            }
            if !(k.len() == 64 && k.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))) {
                continue;
            }
            if let Some(ValueOrContainer::Value(LoroValue::String(s))) = m.get(&k) {
                out.insert(k.to_string(), Self::clean_label(&s));
            }
        }
        out
    }

    /// Whether `name` is acceptable for a file, folder or sheet (checked again by every call that takes a name).
    pub fn check_name(name: &str) -> Result<()> {
        let n = name.trim();
        if n.is_empty() || n.len() > 255 || n.contains('/') || n.contains('\0') {
            return err("invalid name");
        }
        Ok(())
    }

    /// Children of a folder (`None` is the top level), folders first, then by name.
    pub fn list(&self, parent: Option<&str>) -> Result<Vec<Entry>> {
        let p = self.parent_of(parent)?;
        let mut v: Vec<Entry> = self.tree().children(p).unwrap_or_default().into_iter().map(|id| self.entry(id)).collect();
        v.sort_by(|a, b| (a.kind != "folder", a.name.to_lowercase(), &a.id).cmp(&(b.kind != "folder", b.name.to_lowercase(), &b.id)));
        Ok(v)
    }

    pub fn get(&self, id: &str) -> Result<Entry> {
        let id = parse_id(id)?;
        if !self.tree().contains(id) || self.tree().is_node_deleted(&id).unwrap_or(true) {
            return err("not found");
        }
        Ok(self.entry(id))
    }

    pub fn mkdir(&self, parent: Option<&str>, name: &str) -> Result<String> {
        Self::check_name(name)?;
        let id = self.tree().create(self.parent_of(parent)?)?;
        let m = self.tree().get_meta(id)?;
        m.insert("kind", "folder")?;
        m.insert("name", name.trim())?;
        self.doc.commit();
        Ok(id.to_string())
    }

    /// Adds a file whose blobs are already queued with [`Drive::queue_blobs`].
    pub fn add_file(&self, parent: Option<&str>, name: &str, size: u64, mtime: i64, manifest: &str) -> Result<String> {
        Self::check_name(name)?;
        let id = self.tree().create(self.parent_of(parent)?)?;
        let m = self.tree().get_meta(id)?;
        m.insert("kind", "file")?;
        m.insert("name", name.trim())?;
        m.insert("size", size as i64)?;
        m.insert("mtime", mtime)?;
        m.insert("manifest", manifest)?;
        self.doc.commit();
        Ok(id.to_string())
    }

    /// Encrypts `bytes` and adds the file. Convenience for tests and native use.
    pub fn put_file(&mut self, parent: Option<&str>, name: &str, bytes: &[u8], mtime: i64) -> Result<String> {
        let (mut blobs, manifest, _) = encrypt_file(&self.keyring, bytes)?;
        let mid = manifest.id.clone();
        blobs.push(manifest);
        self.queue_blobs(blobs);
        self.add_file(parent, name, bytes.len() as u64, mtime, &mid)
    }

    /// Replaces the content of an existing file in place (same node id, so moves and renames made elsewhere
    /// still apply). Encrypts `bytes` and queues the blobs; the old blobs stay on the node.
    pub fn replace_file(&mut self, id: &str, bytes: &[u8], mtime: i64) -> Result<()> {
        let tid = self.live(id)?;
        if self.meta_str(tid, "kind").as_deref() != Some("file") {
            return err("not a file");
        }
        let (mut blobs, manifest, _) = encrypt_file(&self.keyring, bytes)?;
        let mid = manifest.id.clone();
        blobs.push(manifest);
        self.queue_blobs(blobs);
        let m = self.tree().get_meta(tid)?;
        m.insert("size", bytes.len() as i64)?;
        m.insert("mtime", mtime)?;
        m.insert("manifest", mid.as_str())?;
        self.doc.commit();
        Ok(())
    }

    pub fn rename(&self, id: &str, name: &str) -> Result<()> {
        Self::check_name(name)?;
        let id = self.live(id)?;
        self.tree().get_meta(id)?.insert("name", name.trim())?;
        self.doc.commit();
        Ok(())
    }

    pub fn mv(&self, id: &str, new_parent: Option<&str>) -> Result<()> {
        let id = self.live(id)?;
        let p = self.parent_of(new_parent)?;
        self.tree().mov(id, p)?;
        self.doc.commit();
        Ok(())
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        let id = self.live(id)?;
        self.tree().delete(id)?;
        self.doc.commit();
        Ok(())
    }

    fn live(&self, id: &str) -> Result<TreeID> {
        let id = parse_id(id)?;
        if !self.tree().contains(id) || self.tree().is_node_deleted(&id).unwrap_or(true) {
            return err("not found");
        }
        Ok(id)
    }

    // ---- local cache ----

    /// The whole working state of this device (tree, sheets, blobs and updates not yet uploaded, sync cursor),
    /// sealed under a subkey of the drive key, for a local file. Only a device that holds the keys can open it.
    pub fn export_cache(&self) -> Result<Vec<u8>> {
        self.doc.commit();
        let snap = self.doc.export(ExportMode::Snapshot).map_err(|e| Error(format!("export: {e}")))?;
        let mut sheets = BTreeMap::new();
        for (id, s) in &self.sheets {
            let (peer, acked, doc) = s.export_cache()?;
            sheets.insert(id.clone(), CacheSheet { peer, acked, doc: hex::encode(doc) });
        }
        let c = Cache {
            v: 1,
            account: self.account_id(),
            cursor: self.cursor,
            peer: self.doc.peer_id(),
            acked: self.acked_counter,
            doc: hex::encode(snap),
            pending: self.pending.iter().map(|(k, v)| (k.clone(), hex::encode(v))).collect(),
            sheets,
        };
        Ok(seal(&self.keyring.subkey("cache"), &self.cache_aad(), &serde_json::to_vec(&c)?))
    }

    /// Loads what `export_cache` saved into a freshly unlocked drive (one that has not synced or changed yet).
    /// Anything that was not uploaded is uploaded by the next sync.
    pub fn restore_cache(&mut self, data: &[u8]) -> Result<()> {
        if self.cursor != 0 || !self.pending.is_empty() || !self.sheets.is_empty() {
            return err("the cache can only be loaded into a new drive");
        }
        let c: Cache = serde_json::from_slice(&open(&self.keyring.subkey("cache"), &self.cache_aad(), data)?)?;
        if c.v != 1 || c.account != self.account_id() {
            return err("the cache is from another version or account");
        }
        let unhex = |s: &str| hex::decode(s).map_err(|_| Error("the cache is damaged".into()));
        let doc = LoroDoc::new();
        doc.import(&unhex(&c.doc)?)?;
        doc.set_peer_id(c.peer)?;
        let mut sheets = BTreeMap::new();
        for (id, s) in &c.sheets {
            sheets.insert(id.clone(), SheetDoc::from_cache(s.peer, s.acked, &unhex(&s.doc)?)?);
        }
        let mut pending = BTreeMap::new();
        for (id, b) in &c.pending {
            pending.insert(id.clone(), unhex(b)?);
        }
        self.doc = doc;
        self.acked_counter = c.acked;
        self.inflight_counter = c.acked;
        self.cursor = c.cursor;
        self.pending = pending;
        self.sheets = sheets;
        self.sheet_inflight = None;
        Ok(())
    }

    fn cache_aad(&self) -> Vec<u8> {
        format!("evolve-drive/v1/cache\n{}", self.account_id()).into_bytes()
    }

    /// True while something made here has not been uploaded yet.
    pub fn has_unsent(&mut self) -> bool {
        self.doc.commit();
        let peer = self.doc.peer_id();
        self.doc.oplog_vv().get(&peer).copied().unwrap_or(0) > self.acked_counter || !self.pending.is_empty() || self.sheets.values().any(|s| s.has_unsent())
    }

    // ---- upload queue ----

    pub fn queue_blobs(&mut self, blobs: Vec<Blob>) {
        for b in blobs {
            self.pending.insert(b.id, b.data);
        }
    }
    pub fn pending_blob_ids(&self) -> Vec<String> {
        self.pending.keys().cloned().collect()
    }
    pub fn pending_blob(&self, id: &str) -> Option<&Vec<u8>> {
        self.pending.get(id)
    }
    pub fn ack_blob(&mut self, id: &str) {
        self.pending.remove(id);
    }

    // ---- encrypted updates ----

    fn update_aad(&self) -> Vec<u8> {
        format!("evolve-drive/v1/update\n{}", self.account_id()).into_bytes()
    }

    /// Ciphertext of the ops this device made since the last `ack_update`, or `None`.
    /// Safe to call again after a failed upload: it is rebuilt from the same range.
    pub fn prepare_update(&mut self) -> Result<Option<Vec<u8>>> {
        self.doc.commit();
        let peer = self.doc.peer_id();
        let end = self.doc.oplog_vv().get(&peer).copied().unwrap_or(0);
        if end <= self.acked_counter {
            return Ok(None);
        }
        let span = IdSpan { peer, counter: CounterSpan { start: self.acked_counter, end } };
        let bytes = self.doc.export(ExportMode::updates_in_range(vec![span])).map_err(|e| Error(format!("export: {e}")))?;
        self.inflight_counter = end;
        Ok(Some(seal(&self.keyring.subkey("update"), &self.update_aad(), &pad_prefixed(&bytes))))
    }

    pub fn ack_update(&mut self) {
        self.acked_counter = self.inflight_counter;
    }

    pub fn apply_update(&mut self, ciphertext: &[u8]) -> Result<()> {
        let plain = unpad_prefixed(&open(&self.keyring.subkey("update"), &self.update_aad(), ciphertext)?)?;
        if let Some(rest) = plain.strip_prefix(SHEET_MAGIC) {
            let n = *rest.first().ok_or_else(|| Error("bad sheet update".into()))? as usize;
            if rest.len() < 1 + n {
                return err("bad sheet update");
            }
            let id = std::str::from_utf8(&rest[1..1 + n]).map_err(|_| Error("bad sheet update".into()))?.to_string();
            self.sheets.entry(id).or_insert_with(SheetDoc::empty).import(&rest[1 + n..])?;
            return Ok(());
        }
        self.doc.import(&plain)?;
        Ok(())
    }

    // ---- spreadsheets ----

    /// A new spreadsheet with one tab, as a node of the folder tree. Returns its id.
    pub fn new_sheet(&mut self, parent: Option<&str>, name: &str) -> Result<String> {
        Self::check_name(name)?;
        let id = self.tree().create(self.parent_of(parent)?)?;
        let m = self.tree().get_meta(id)?;
        m.insert("kind", "sheet")?;
        m.insert("name", name.trim())?;
        self.doc.commit();
        let sid = id.to_string();
        self.sheets.insert(sid.clone(), SheetDoc::create("Sheet1")?);
        Ok(sid)
    }

    /// The content document of a spreadsheet node. It may still be empty if its updates have not arrived.
    pub fn sheet(&mut self, id: &str) -> Result<&mut SheetDoc> {
        let tid = self.live(id)?;
        if self.meta_str(tid, "kind").as_deref() != Some("sheet") {
            return err("not a spreadsheet");
        }
        Ok(self.sheets.entry(id.to_string()).or_insert_with(SheetDoc::empty))
    }

    /// Ciphertext of the next unsent spreadsheet update (any sheet), or `None`. Call `ack_sheet_update`
    /// after the node stored it, then call this again until it returns `None`.
    pub fn prepare_sheet_update(&mut self) -> Result<Option<Vec<u8>>> {
        let aad = self.update_aad();
        let key = self.keyring.subkey("update");
        for (id, s) in self.sheets.iter_mut() {
            if let Some(bytes) = s.prepare_update()? {
                if id.len() > 255 {
                    return err("sheet id too long");
                }
                let mut plain = Vec::with_capacity(bytes.len() + id.len() + 8);
                plain.extend_from_slice(SHEET_MAGIC);
                plain.push(id.len() as u8);
                plain.extend_from_slice(id.as_bytes());
                plain.extend_from_slice(&bytes);
                self.sheet_inflight = Some(id.clone());
                return Ok(Some(seal(&key, &aad, &pad_prefixed(&plain))));
            }
        }
        Ok(None)
    }

    pub fn ack_sheet_update(&mut self) {
        if let Some(id) = self.sheet_inflight.take() {
            if let Some(s) = self.sheets.get_mut(&id) {
                s.ack();
            }
        }
    }

    pub fn read_key(&self) -> &Keyring {
        &self.keyring
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drive() -> Drive {
        Drive::create_account("a long passphrase", KdfParams::FAST).unwrap().0
    }

    #[test]
    fn tree_basics() {
        let mut d = drive();
        let docs = d.mkdir(None, "Documents").unwrap();
        let f = d.put_file(Some(&docs), "notes.txt", b"hello", 5).unwrap();
        assert_eq!(d.list(None).unwrap().len(), 1);
        let l = d.list(Some(&docs)).unwrap();
        assert_eq!((l[0].name.as_str(), l[0].size, l[0].parent.as_str()), ("notes.txt", 5, docs.as_str()));
        d.rename(&f, "renamed.txt").unwrap();
        d.mv(&f, None).unwrap();
        assert_eq!(d.list(None).unwrap().iter().map(|e| e.name.clone()).collect::<Vec<_>>(), ["Documents", "renamed.txt"]);
        assert!(d.mv(&docs, Some(&f)).is_err(), "files are not folders");
        let sub = d.mkdir(Some(&docs), "Sub").unwrap();
        assert!(d.mv(&docs, Some(&sub)).is_err(), "no cycles");
        assert!(d.mkdir(None, "a/b").is_err());
        let m0 = d.get(&f).unwrap().manifest;
        d.replace_file(&f, b"hello again", 9).unwrap();
        let e = d.get(&f).unwrap();
        assert_eq!((e.size, e.mtime, e.name.as_str()), (11, 9, "renamed.txt"));
        assert_ne!(e.manifest, m0);
        assert!(d.replace_file(&docs, b"x", 1).is_err(), "folders have no content");
        d.delete(&f).unwrap();
        assert_eq!(d.list(None).unwrap().len(), 1);
        assert!(d.get(&f).is_err());
    }

    #[test]
    fn updates_are_encrypted_and_converge() {
        let mut a = drive();
        let mut b = Drive::from_parts(a.keyring.clone(), DeviceKeys::generate(), SecretKey(a.secret_key.0));
        let d = a.mkdir(None, "Reports").unwrap();
        let u1 = a.prepare_update().unwrap().unwrap();
        assert!(!u1.windows(7).any(|w| w == b"Reports"));
        b.apply_update(&u1).unwrap();
        a.ack_update();
        assert!(a.prepare_update().unwrap().is_none());
        // Concurrent: A renames, B moves into a new folder.
        let f = a.add_file(Some(&d), "x.bin", 1, 0, "m").unwrap();
        let u2 = a.prepare_update().unwrap().unwrap();
        a.ack_update();
        b.apply_update(&u2).unwrap();
        a.rename(&f, "from-a").unwrap();
        let other = b.mkdir(None, "Archive").unwrap();
        b.mv(&f, Some(&other)).unwrap();
        let (ua, ub) = (a.prepare_update().unwrap().unwrap(), b.prepare_update().unwrap().unwrap());
        a.apply_update(&ub).unwrap();
        b.apply_update(&ua).unwrap();
        for dr in [&a, &b] {
            let e = dr.get(&f).unwrap();
            assert_eq!((e.name.as_str(), e.parent.as_str()), ("from-a", other.as_str()));
        }
        // Tampering and wrong key are rejected.
        let mut bad = ua.clone();
        bad[40] ^= 1;
        assert!(b.apply_update(&bad).is_err());
        assert!(drive().apply_update(&ua).is_err());
    }

    #[test]
    fn entry_ids_are_stable_for_links_and_hostile_ids_are_refused() {
        let mut a = drive();
        let mut b = Drive::from_parts(a.keyring.clone(), DeviceKeys::generate(), SecretKey(a.secret_key.0));
        let folder = a.mkdir(None, "Plans").unwrap();
        let sid = a.new_sheet(Some(&folder), "Budget").unwrap();
        let u = a.prepare_update().unwrap().unwrap();
        a.ack_update();
        b.apply_update(&u).unwrap();
        // the id of a sheet and of a folder is the same on a second device, and after rename and move
        assert_eq!(b.get(&sid).unwrap().name, "Budget");
        a.rename(&sid, "Budget 2027").unwrap();
        a.mv(&sid, None).unwrap();
        a.rename(&folder, "Old plans").unwrap();
        let u = a.prepare_update().unwrap().unwrap();
        b.apply_update(&u).unwrap();
        for d in [&a, &b] {
            let e = d.get(&sid).unwrap();
            assert_eq!((e.id.as_str(), e.name.as_str(), e.parent.as_str(), e.kind.as_str()), (sid.as_str(), "Budget 2027", "", "sheet"));
            assert_eq!(d.get(&folder).unwrap().name, "Old plans");
        }
        // an id is only the tree id: no names in it
        assert!(sid.chars().all(|c| c.is_ascii_digit() || c == '@'), "{sid}");
        // deleted, unknown and malformed ids are errors, never a panic
        a.delete(&sid).unwrap();
        assert!(a.get(&sid).is_err());
        for bad in ["", "x", "12@", "@5", "99999@99999", "1@2@3", "-1@2", "0@18446744073709551616", &"9".repeat(10_000), "../../etc", "12@123456\0"] {
            assert!(a.get(bad).is_err(), "{bad:.20}");
        }
    }

    #[test]
    fn cache_keeps_unsent_work_and_continues_the_same_peer() {
        let mut a = drive();
        let mut b = Drive::from_parts(a.keyring.clone(), DeviceKeys::generate(), SecretKey(a.secret_key.0));
        let docs = a.mkdir(None, "Docs").unwrap();
        let f = a.put_file(Some(&docs), "n.txt", b"hello", 1).unwrap();
        let sid = a.new_sheet(None, "Budget").unwrap();
        {
            let s = a.sheet(&sid).unwrap();
            let tab = s.tabs()[0].id.clone();
            s.set_cell(&tab, 0, 0, "42").unwrap();
        }
        a.cursor = 7;
        let sealed = a.export_cache().unwrap();
        assert!(!sealed.windows(4).any(|w| w == b"Docs"), "the cache is sealed");
        // A new process: same keys, then the cache.
        let st = a.seal_state("pw", KdfParams::FAST).unwrap();
        let mut r = Drive::unlock(&st, "pw", &a.secret_key_display()).unwrap();
        r.restore_cache(&sealed).unwrap();
        assert_eq!((r.cursor, r.list(None).unwrap().len()), (7, 2));
        assert_eq!(r.pending_blob_ids(), a.pending_blob_ids());
        assert!(r.has_unsent());
        // The not yet uploaded tree ops and sheet ops are still sent, and new ops continue after them.
        let u1 = r.prepare_update().unwrap().unwrap();
        r.ack_update();
        r.mkdir(None, "After").unwrap();
        let u2 = r.prepare_update().unwrap().unwrap();
        b.apply_update(&u1).unwrap();
        b.apply_update(&u2).unwrap();
        let names: Vec<String> = b.list(None).unwrap().iter().map(|e| e.name.clone()).collect();
        assert_eq!(names, ["After", "Docs", "Budget"]);
        assert_eq!(b.get(&f).unwrap().size, 5);
        while let Some(u) = r.prepare_sheet_update().unwrap() {
            b.apply_update(&u).unwrap();
            r.ack_sheet_update();
        }
        let s = b.sheet(&sid).unwrap();
        let tab = s.tabs()[0].id.clone();
        assert_eq!(s.input(&tab, 0, 0).unwrap(), "42");
        // Wrong account, damaged data and a drive that already has state are refused.
        assert!(drive().restore_cache(&sealed).is_err());
        let mut bad = sealed.clone();
        bad[30] ^= 1;
        let mut r2 = Drive::unlock(&st, "pw", &a.secret_key_display()).unwrap();
        assert!(r2.restore_cache(&bad).is_err());
        assert!(r.restore_cache(&sealed).is_err());
    }

    #[test]
    fn labels_lose_format_characters_and_are_cut_lazily() {
        let nasty = format!("\u{202E}AI\u{200B} assistant\u{2066}\u{FEFF}\u{2060}\u{200F}{}", "\u{200B}x".repeat(5_000_000));
        assert!(nasty.len() > 10_000_000);
        let c = Drive::clean_label(&nasty);
        assert_eq!(c.chars().count(), 60);
        assert!(c.starts_with("AI assistantxxx"));
        assert!(c.chars().all(|ch| !Drive::is_hidden_char(ch)));
        assert_eq!(Drive::clean_label("\u{202E}\u{200B} \u{FEFF}"), "");
        assert_eq!(Drive::clean_label("  Anna's laptop\n"), "Anna's laptop");
        // set_device_label stores the clean form
        let d = drive();
        d.set_device_label(&nasty).unwrap();
        assert_eq!(d.device_labels()[&d.device_pub()], c);
    }

    #[test]
    fn hostile_label_map_is_bounded_and_prunable() {
        let d = drive();
        let m = d.doc.get_map("devices");
        for i in 0..10_000 {
            m.insert(&format!("junk{i}"), "spoof").unwrap();
        }
        for i in 0..10_000 {
            m.insert(&format!("{i:064X}"), "uppercase").unwrap(); // not lowercase hex
        }
        for i in 0..1_000 {
            m.insert(&format!("{i:064x}"), format!("peer {i}")).unwrap();
        }
        d.doc.commit();
        let l = d.device_labels();
        assert_eq!(l.len(), 256);
        assert!(l.keys().all(|k| k.len() == 64 && k.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))));
        // Pruning to the paired list leaves only those (and only the valid ones are readable anyway).
        let keep = vec![format!("{:064x}", 3), format!("{:064x}", 7)];
        d.prune_device_labels(&keep).unwrap();
        let l = d.device_labels();
        assert_eq!(l.keys().cloned().collect::<Vec<_>>(), keep);
        assert_eq!(d.doc.get_map("devices").len(), 2);
    }

    #[test]
    fn device_labels_live_in_the_drive_and_travel_with_updates() {
        let mut a = drive();
        let mut b = Drive::from_parts(a.keyring.clone(), DeviceKeys::generate(), SecretKey(a.secret_key.0));
        a.set_device_label("  Anna's laptop\n").unwrap();
        b.set_device_label(&"x".repeat(100)).unwrap();
        let u = a.prepare_update().unwrap().unwrap();
        b.apply_update(&u).unwrap();
        let u = b.prepare_update().unwrap().unwrap();
        a.apply_update(&u).unwrap();
        for d in [&a, &b] {
            let l = d.device_labels();
            assert_eq!(l.get(&a.device_pub()).map(String::as_str), Some("Anna's laptop"));
            assert_eq!(l[&b.device_pub()].len(), 60);
        }
        a.forget_device_label(&b.device_pub()).unwrap();
        assert!(!a.device_labels().contains_key(&b.device_pub()));
        a.set_device_label("").unwrap();
        assert!(a.device_labels().is_empty());
    }

    #[test]
    fn device_state_and_recovery() {
        let (d, reg) = Drive::create_account("a long passphrase", KdfParams::FAST).unwrap();
        let sealed = d.seal_state("local pass phrase", KdfParams::FAST).unwrap();
        let sk = d.secret_key_display();
        assert!(Drive::unlock(&sealed, "nope nope nope", &sk).is_err());
        let again = Drive::unlock(&sealed, "local pass phrase", &sk).unwrap();
        assert_eq!(again.account_id(), d.account_id());
        let (r, devpub, cert) = Drive::recover(&reg.account_id, &reg.sealed_keyring, "a long passphrase", &sk).unwrap();
        assert_eq!(r.account_id(), d.account_id());
        assert_ne!(devpub, reg.device_pub);
        let devpub: [u8; 32] = hex::decode(devpub).unwrap().try_into().unwrap();
        assert!(verify_cert(&d.keyring.sign_pub(), &devpub, &cert).is_ok());
        assert!(Drive::recover(&reg.account_id, &reg.sealed_keyring, "wrong wrong", &sk).is_err());
        assert!(Drive::create_account("short", KdfParams::FAST).is_err());
    }
}
