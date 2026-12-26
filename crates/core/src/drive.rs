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

use crate::crypto::{blake3_hex, ct_eq, derive, is_zero, open, pad_prefixed, random, seal, unpad_prefixed};
use crate::error::{err, Error, Result};
use crate::files::{encrypt_file, Blob};
use crate::keys::*;
use crate::sheet::SheetDoc;
use loro::{CounterSpan, ExportMode, IdSpan, LoroDoc, LoroValue, TreeID, TreeParentId, ValueOrContainer};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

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

/// Secrets of one signed-in device, sealed for local storage: by `seal_state` (v1, opened with the passphrase and the
/// Secret Key, which the caller keeps somewhere else) or by `seal_device` (v2, the Secret Key inside; v3 also B).
#[derive(Serialize, Deserialize)]
struct DeviceState {
    keyring: Keyring,
    device: DeviceKeys,
    /// v2 only: a v1 state reads as `None` and is written without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    secret_key: Option<SecretKey>,
    /// v3 only (a passkey is enrolled): B, so a passphrase change needs no tap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    b: Option<SlotShare>,
}

/// Device seal v2 (the web app's `localStorage` `evd.device`): this device's keys and the Secret Key, sealed with
/// XChaCha20-Poly1305 under the device key D = BLAKE3 derive("evolve-drive v2 device key", A), where
/// A = Argon2id(passphrase, `salt`, `kdf`) with v1's passphrase rule (trim only) and range check. The passphrase alone
/// opens it, so nothing (no Secret Key) is stored beside it; D alone opens it too (`Drive::resume`), which is what a
/// remembered sign-in keeps, wrapped. The additional data is "evolve-drive/v2/device-state\n<account>".
///
/// `v: 3` is the same seal while a passkey is enrolled: the passphrase share P = derive("evolve-drive v3 passphrase
/// share", A), never v2's D (its own context, and its own salt: the first passkey and the last one's removal each seal
/// under a new salt), and the passkey share B (32 random bytes) together give D = derive("evolve-drive v3 device key:
/// passphrase and passkey", P || B); the state also holds B, and each of `slots` keeps B sealed under a key from one
/// passkey's PRF output. Opening needs the passphrase and one tap. The additional data is
/// "evolve-drive/v3/device-state\n<account>". A v2 seal has no slots (and none is written), so a device without a passkey
/// stores exactly what it stored before.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeviceSeal {
    pub v: u32,
    pub account: String,
    pub kdf: KdfParams,
    pub salt: String,
    pub ct: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub slots: Vec<PasskeySlot>,
}

/// One passkey that opens a v3 seal (with the passphrase): `wrapped` is B sealed (XChaCha20-Poly1305) under
/// derive("evolve-drive v3 passkey slot", PRF output || credential id), with the account, `rp_id`, `id` and `salt` in the
/// additional data. Not secret: the PRF output never leaves the authenticator except to this page, and is not stored.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PasskeySlot {
    /// WebAuthn credential id, hex.
    pub id: String,
    /// The relying party id the credential belongs to: the page's own host.
    pub rp_id: String,
    /// The PRF input (32 bytes, hex).
    pub salt: String,
    /// B, sealed (hex).
    pub wrapped: String,
    /// When it was added (ms since 1970), for the list.
    pub added: u64,
}

/// P, the passphrase share of a v3 seal: what "Open with a tap" keeps. It opens no v2 seal. Wiped when dropped.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct PassShare(pub [u8; 32]);

/// B, the passkey share of a v3 seal. Wiped when dropped.
#[derive(Clone, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct SlotShare(#[serde(with = "crate::keys::hex_bytes")] pub [u8; 32]);

impl PassShare {
    /// Copies P out of `bytes`, which are zeroed whatever happens (they come from the page).
    pub fn take(bytes: &mut [u8]) -> Result<PassShare> {
        DeviceKey::take(bytes).map(|k| PassShare(k.0))
    }
}

const PASSKEY_D: &str = "evolve-drive v3 device key: passphrase and passkey";
const PASS_SHARE: &str = "evolve-drive v3 passphrase share";
const SLOT_KEY: &str = "evolve-drive v3 passkey slot";
/// Most passkeys one device keeps.
pub const MAX_SLOTS: usize = 16;
/// Asked of the page before the first passkey is added or the last one removed: the seal then made is under a new salt,
/// so the passphrase is stretched again (`prepare_reseal`).
pub const PASSPHRASE_NEEDED: &str = "passphrase needed";
const WRONG_PASSKEY: &str = "that passkey does not open this device";

/// The error for a seal that is not this drive's own (another tab changed this device's keys; the page says so).
pub const NOT_OWN_SEAL: &str = "this device's keys were changed in another tab: reload the page and try again";

fn seal_aad(v: u32, account: &str) -> Vec<u8> {
    if v == 3 { format!("evolve-drive/v3/device-state\n{account}").into_bytes() } else { device_aad(account) }
}

/// D of a v3 seal from its two shares.
fn both_shares(p: &PassShare, b: &SlotShare) -> DeviceKey {
    let mut m = Zeroizing::new([0u8; 64]);
    m[..32].copy_from_slice(&p.0);
    m[32..].copy_from_slice(&b.0);
    DeviceKey(derive(PASSKEY_D, &*m))
}

fn slot_key(prf: &[u8; 32], id: &[u8]) -> Zeroizing<[u8; 32]> {
    let mut m = Zeroizing::new(Vec::with_capacity(32 + id.len()));
    m.extend_from_slice(prf);
    m.extend_from_slice(id);
    Zeroizing::new(derive(SLOT_KEY, &m))
}

fn slot_aad(account: &str, s: &PasskeySlot) -> Vec<u8> {
    format!("evolve-drive/v3/passkey-slot\n{account}\n{}\n{}\n{}", s.rp_id, s.id, s.salt).into_bytes()
}

impl DeviceSeal {
    /// Whether opening needs a passkey too (v3).
    pub fn has_passkey(&self) -> bool {
        self.v == 3
    }

    /// v2 without slots, or v3 with 1 to `MAX_SLOTS`.
    fn check_format(&self) -> Result<()> {
        let ok = match self.v {
            2 => self.slots.is_empty(),
            3 => !self.slots.is_empty() && self.slots.len() <= MAX_SLOTS,
            _ => false,
        };
        if !ok {
            return err("unknown device seal format");
        }
        Ok(())
    }

    /// The format, the settings and the salt, checked before any work (they come from storage).
    fn checked_salt(&self) -> Result<[u8; 16]> {
        self.check_format()?;
        self.kdf.check()?;
        hex::decode(&self.salt).ok().and_then(|v| v.try_into().ok()).ok_or_else(|| Error("bad salt".into()))
    }

    /// P of a v3 seal from the passphrase: Argon2id with this seal's settings and salt, then BLAKE3 derive with P's own
    /// context.
    pub fn pass_share(&self, passphrase: &str) -> Result<PassShare> {
        let salt = self.checked_salt()?;
        if self.v != 3 {
            return err(NO_PASSKEY);
        }
        Ok(pass_share_of(&stretch(passphrase, self.kdf, &salt)?))
    }

    /// D of a v2 seal from the passphrase.
    fn v2_key(&self, passphrase: &str) -> Result<DeviceKey> {
        let salt = self.checked_salt()?;
        Ok(v2_key_of(&stretch(passphrase, self.kdf, &salt)?))
    }

    /// B, from the PRF output an authenticator gave for the slot of `credential_id` (both from the page).
    pub fn open_slot(&self, credential_id: &[u8], prf: &[u8; 32]) -> Result<SlotShare> {
        self.checked_salt()?;
        let id = hex::encode(credential_id);
        let Some(s) = self.slots.iter().find(|s| s.id == id) else { return err(WRONG_PASSKEY) };
        let ct = hex::decode(&s.wrapped).map_err(|_| Error(WRONG_PASSKEY.into()))?;
        let b = Zeroizing::new(open(&slot_key(prf, credential_id), &slot_aad(&self.account, s), &ct).map_err(|_| Error(WRONG_PASSKEY.into()))?);
        <[u8; 32]>::try_from(b.as_slice()).map(SlotShare).map_err(|_| Error(WRONG_PASSKEY.into()))
    }
}

/// D, the key that opens a `DeviceSeal`. Wiped when dropped.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct DeviceKey(pub [u8; 32]);

impl DeviceKey {
    /// Copies a device key out of `bytes`, which are zeroed whatever happens (they come from the page).
    pub fn take(bytes: &mut [u8]) -> Result<DeviceKey> {
        let key = <[u8; 32]>::try_from(&*bytes).map(DeviceKey).map_err(|_| Error("a device key is 32 bytes".into()));
        bytes.zeroize();
        key
    }
}

const DEVICE_V2: &str = "evolve-drive v2 device key";
const WRONG_DEVICE_PASS: &str = "wrong passphrase";
const NO_PASSKEY: &str = "this device has no passkey";
const RESUMED_WRONG: &str = "the remembered sign-in does not open this device's keys";

fn device_aad(account: &str) -> Vec<u8> {
    format!("evolve-drive/v2/device-state\n{account}").into_bytes()
}

/// A, the passphrase stretched for one seal: Argon2id with its settings and salt (v1's passphrase rule). Callers check
/// `kdf` first.
fn stretch(passphrase: &str, kdf: KdfParams, salt: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    Ok(Zeroizing::new(argon2id(legacy_passphrase(passphrase).as_bytes(), salt, kdf, 32)?))
}
/// v2's D from A.
fn v2_key_of(a: &[u8]) -> DeviceKey {
    DeviceKey(derive(DEVICE_V2, a))
}
/// v3's P from A: another context than v2's D, so P never opens a v2 seal, even one under the same salt.
fn pass_share_of(a: &[u8]) -> PassShare {
    PassShare(derive(PASS_SHARE, a))
}

/// The passphrase stretched again under a new salt (`prepare_reseal`), for the next seal the first passkey or the last
/// one's removal writes. Wiped when dropped.
struct Fresh {
    kdf: KdfParams,
    salt: [u8; 16],
    a: Zeroizing<Vec<u8>>,
}

/// The keys of a seal `add_passkey`, `remove_passkey` or `reseal_device` returned, taken on by `adopt_seal` once the page
/// stored it.
struct Staged {
    seal: String,
    key: DeviceKey,
    b: Option<SlotShare>,
    p: Option<PassShare>,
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
    /// Set once this drive was opened or sealed with device seal v2 or v3.
    device_key: Option<DeviceKey>,
    /// B, while this device's seal is v3 (read from the state).
    slot_share: Option<SlotShare>,
    /// P, once known in this session (v3 only): the passphrase was typed, or a tap record gave it.
    pass_share: Option<PassShare>,
    /// From `prepare_reseal`, until the next seal is written.
    fresh: Option<Fresh>,
    /// From `add_passkey`, `remove_passkey` or `reseal_device`, until `adopt_seal`.
    staged: Option<Staged>,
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
            device_key: None,
            slot_share: None,
            pass_share: None,
            fresh: None,
            staged: None,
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
    /// totp_key as hex (`totp::key_for`): sent with each authenticator code, so the node can open the sealed secret.
    pub fn totp_key(&self) -> Zeroizing<String> {
        Zeroizing::new(hex::encode(*crate::totp::key_for(&self.secret_key)))
    }

    /// Seals this device's keys for local storage (a file), v1: opening it needs the passphrase and the Secret Key, so
    /// the caller keeps the Secret Key somewhere else. The web app no longer writes it (see `seal_device`).
    pub fn seal_state(&self, passphrase: &str, kdf: KdfParams) -> Result<Sealed> {
        let st = DeviceState { keyring: self.keyring.clone(), device: self.device.clone(), secret_key: None, b: None };
        seal_with_passphrase(passphrase, &self.secret_key, kdf, "evolve-drive/v1/device-state", &serde_json::to_vec(&st)?)
    }

    /// Opens a v1 state (`seal_state`).
    pub fn unlock(sealed: &Sealed, passphrase: &str, secret_key: &str) -> Result<Drive> {
        let sk = SecretKey::parse(secret_key)?;
        let st: DeviceState = serde_json::from_slice(&open_with_passphrase(passphrase, &sk, "evolve-drive/v1/device-state", sealed)?)?;
        Ok(Drive::from_parts(st.keyring, st.device, sk))
    }

    /// Device seal v2 of this device's keys and the Secret Key under `passphrase` (see `DeviceSeal`), with a new salt.
    /// Keeps the new D (`device_key`). Settings `KdfParams::check` refuses are refused before any work; there is no
    /// length rule, as for v1, so every passphrase that opens a v1 state can seal its v2 replacement. `kdf` should be
    /// `KdfParams::DEFAULT`. A device with a passkey is sealed again by `reseal_device`, which keeps its passkeys.
    pub fn seal_device(&mut self, passphrase: &str, kdf: KdfParams) -> Result<DeviceSeal> {
        if self.slot_share.is_some() {
            return err("this device has a passkey: seal it again with its current seal");
        }
        kdf.check()?;
        let salt: [u8; 16] = random();
        let a = stretch(passphrase, kdf, &salt)?;
        self.write_seal(kdf, salt, &a, None, vec![])
    }

    /// Seals this device again under a new passphrase (a passphrase change), with a new salt. `current` is the seal stored
    /// now (none if there is none, or it is unreadable). It must open with this drive's D and hold its keys, v2 as v3: so
    /// no passkey another tab removed comes back, none it added is lost, and a tab whose keys are out of date does not
    /// seal them over newer ones (another tab's Emergency Kit sign-in gives this device new keys, still v2). A passkey's
    /// slots and B stay, so no tap is needed; without one the seal is v2, as from `seal_device`. With no seal (a device
    /// whose move from v1 did not finish) a drive without a passkey seals v2. Returns the seal to store; this drive takes
    /// on its keys only at `adopt_seal`, so a seal the page could not store leaves it on the stored seal's D and P (a
    /// change can be made again over it, and a tap record written meanwhile still opens it).
    pub fn reseal_device(&mut self, current: Option<&DeviceSeal>, passphrase: &str, kdf: KdfParams) -> Result<DeviceSeal> {
        let slots = match current {
            Some(c) => {
                self.check_own(c)?;
                c.slots.clone()
            }
            None if self.slot_share.is_some() => return err("this device has a passkey: seal it again with its current seal"),
            None => vec![],
        };
        kdf.check()?;
        let salt: [u8; 16] = random();
        let a = stretch(passphrase, kdf, &salt)?;
        let (out, st) = self.seal_from(kdf, salt, &a, self.slot_share.clone(), slots)?;
        self.staged = Some(st);
        Ok(out)
    }

    /// Seals this drive's state from A (as `seal_from`) and keeps the new D, B and P at once.
    fn write_seal(&mut self, kdf: KdfParams, salt: [u8; 16], a: &[u8], b: Option<SlotShare>, slots: Vec<PasskeySlot>) -> Result<DeviceSeal> {
        let (seal, st) = self.seal_from(kdf, salt, a, b, slots)?;
        self.take_on(st);
        Ok(seal)
    }

    fn take_on(&mut self, st: Staged) {
        self.device_key = Some(st.key);
        self.slot_share = st.b;
        self.pass_share = st.p;
        self.fresh = None;
        self.staged = None;
    }

    /// The keys a seal stands for as they are now, with `seal` (staged for `adopt_seal`): a change of slots only.
    fn stage(&mut self, seal: DeviceSeal) -> Result<DeviceSeal> {
        let key = self.device_key.clone().ok_or_else(|| Error("this device is not open".into()))?;
        self.staged = Some(Staged { seal: serde_json::to_string(&seal)?, key, b: self.slot_share.clone(), p: self.pass_share.clone() });
        Ok(seal)
    }

    /// Seals this drive's state from A (the passphrase stretched under `salt`): v2 under v2's D, or with B v3 under both
    /// shares (P from A, B in the state, and `slots`). Returns the seal and its D, B and P (none for v2); changes nothing.
    fn seal_from(&self, kdf: KdfParams, salt: [u8; 16], a: &[u8], b: Option<SlotShare>, slots: Vec<PasskeySlot>) -> Result<(DeviceSeal, Staged)> {
        let v = if b.is_some() { 3 } else { 2 };
        let (key, p) = match &b {
            Some(b) => {
                let p = pass_share_of(a);
                (both_shares(&p, b), Some(p))
            }
            None => (v2_key_of(a), None),
        };
        let account = self.account_id();
        let st = DeviceState { keyring: self.keyring.clone(), device: self.device.clone(), secret_key: Some(self.secret_key.clone()), b: b.clone() };
        let plain = Zeroizing::new(serde_json::to_vec(&st)?);
        let ct = seal(&key.0, &seal_aad(v, &account), &plain);
        let out = DeviceSeal { v, account, kdf, salt: hex::encode(salt), ct: hex::encode(ct), slots };
        Ok((out.clone(), Staged { seal: serde_json::to_string(&out)?, key, b, p }))
    }

    /// Takes on the keys of the seal the last `add_passkey`, `remove_passkey` or `reseal_device` returned, once the page
    /// has stored it: `seal` must be that seal. Until then this drive keeps the keys of the seal stored before, so a seal
    /// that could not be stored leaves it as it was (it can try again, and keeps no key that opens nothing stored).
    pub fn adopt_seal(&mut self, seal: &DeviceSeal) -> Result<()> {
        let json = serde_json::to_string(seal)?;
        match self.staged.take() {
            Some(st) if st.seal == json => {
                self.take_on(st);
                Ok(())
            }
            other => {
                self.staged = other;
                err("this is not the seal this device just made")
            }
        }
    }

    /// Opens device seal v2 with the passphrase. The settings and the salt are checked before any work (they come from
    /// storage). A v3 seal needs a passkey as well (`unlock_with_tap`).
    pub fn unlock_v2(seal: &DeviceSeal, passphrase: &str) -> Result<Drive> {
        if seal.v == 3 {
            return err("this device also needs its passkey");
        }
        Drive::open_device(seal, seal.v2_key(passphrase)?, WRONG_DEVICE_PASS)
    }

    /// Opens a v3 seal with the passphrase and B, which one tap gave (`DeviceSeal::open_slot`).
    pub fn unlock_with_tap(seal: &DeviceSeal, passphrase: &str, b: &SlotShare) -> Result<Drive> {
        if seal.v != 3 {
            return err("unknown device seal format");
        }
        let p = seal.pass_share(passphrase)?;
        Drive::open_both(seal, p, b, WRONG_DEVICE_PASS)
    }

    /// Opens a v3 seal with P from a tap record ("Open with a tap instead of the passphrase") and B from a tap.
    pub fn resume_with_tap(seal: &DeviceSeal, p: PassShare, b: &SlotShare) -> Result<Drive> {
        if seal.v != 3 {
            return err("unknown device seal format");
        }
        seal.check_format()?;
        Drive::open_both(seal, p, b, RESUMED_WRONG)
    }

    fn open_both(seal: &DeviceSeal, p: PassShare, b: &SlotShare, wrong: &str) -> Result<Drive> {
        let mut d = Drive::open_device(seal, both_shares(&p, b), wrong)?;
        d.pass_share = Some(p);
        Ok(d)
    }

    /// Opens device seal v2 or v3 with D instead of the passphrase (a remembered sign-in).
    pub fn resume(seal: &DeviceSeal, key: DeviceKey) -> Result<Drive> {
        seal.check_format()?;
        Drive::open_device(seal, key, RESUMED_WRONG)
    }

    fn open_device(seal: &DeviceSeal, key: DeviceKey, wrong: &str) -> Result<Drive> {
        let ct = hex::decode(&seal.ct).map_err(|_| Error("bad ciphertext".into()))?;
        let plain = Zeroizing::new(open(&key.0, &seal_aad(seal.v, &seal.account), &ct).map_err(|_| Error(wrong.into()))?);
        // Fixed messages: a serde error could quote part of the plaintext.
        let st: DeviceState = serde_json::from_slice(&plain).map_err(|_| Error("unreadable device keys".into()))?;
        let Some(sk) = st.secret_key else { return err("the device keys have no Secret Key") };
        if st.keyring.account_id() != seal.account {
            return err("the device keys belong to another account");
        }
        if st.b.is_some() != seal.has_passkey() {
            return err("unreadable device keys");
        }
        let mut d = Drive::from_parts(st.keyring, st.device, sk);
        d.device_key = Some(key);
        d.slot_share = st.b;
        Ok(d)
    }

    /// Whether `seal` is this device's seal as this drive knows it: it opens with this drive's D and holds these keys
    /// (and B, or none). A seal another tab changed since (a new passphrase, a first or a last passkey) does not.
    fn check_own(&self, seal: &DeviceSeal) -> Result<()> {
        let stale = || Error(NOT_OWN_SEAL.into());
        seal.check_format()?;
        let key = self.device_key.as_ref().ok_or_else(stale)?;
        let ct = hex::decode(&seal.ct).map_err(|_| stale())?;
        let plain = Zeroizing::new(open(&key.0, &seal_aad(seal.v, &seal.account), &ct).map_err(|_| stale())?);
        let st: DeviceState = serde_json::from_slice(&plain).map_err(|_| stale())?;
        let same_b = match (&st.b, &self.slot_share) {
            (Some(a), Some(b)) => ct_eq(&a.0, &b.0),
            (None, None) => true,
            _ => false,
        };
        if seal.account != self.account_id() || !st.keyring.same_secrets(&self.keyring) || !ct_eq(&st.device.sign_seed, &self.device.sign_seed) || !same_b {
            return Err(stale());
        }
        Ok(())
    }

    /// P, once known in this session (v3 only; for a tap record).
    pub fn pass_share(&self) -> Option<&PassShare> {
        self.pass_share.as_ref()
    }

    /// Checks `passphrase` against `seal` (the one stored, which must be this drive's) and this drive's D; P on a v3 seal.
    fn check_passphrase(&self, seal: &DeviceSeal, passphrase: &str) -> Result<Option<PassShare>> {
        self.check_own(seal)?;
        let (d, p) = match &self.slot_share {
            Some(b) => {
                let p = seal.pass_share(passphrase)?;
                (both_shares(&p, b), Some(p))
            }
            None => (seal.v2_key(passphrase)?, None),
        };
        if !self.device_key.as_ref().is_some_and(|k| ct_eq(&k.0, &d.0)) {
            return err(WRONG_DEVICE_PASS);
        }
        Ok(p)
    }

    /// Checks `passphrase` against this drive's D and keeps P, for a v3 drive opened with D alone ("Open with a tap" then
    /// needs P). `seal` is the one stored.
    pub fn learn_pass_share(&mut self, seal: &DeviceSeal, passphrase: &str) -> Result<()> {
        if self.slot_share.is_none() {
            return err(NO_PASSKEY);
        }
        self.pass_share = self.check_passphrase(seal, passphrase)?;
        Ok(())
    }

    /// Before the first passkey is added or the last one removed: checks `passphrase` against `current`, the seal stored
    /// now (it must open with this drive's D), and stretches it again under a new salt for the seal `add_passkey` or
    /// `remove_passkey` then writes. That seal so shares no salt, and no key, with any earlier one: P kept for "Open with
    /// a tap" opens no v2 copy of this device, and nothing from the v3 seal opens the v2 seal after it. On a v3 seal it
    /// also keeps P. Two Argon2id runs.
    pub fn prepare_reseal(&mut self, current: &DeviceSeal, passphrase: &str) -> Result<()> {
        let p = self.check_passphrase(current, passphrase)?;
        if p.is_some() {
            self.pass_share = p;
        }
        let salt: [u8; 16] = random();
        let a = stretch(passphrase, current.kdf, &salt)?;
        self.fresh = Some(Fresh { kdf: current.kdf, salt, a });
        Ok(())
    }

    /// Adds a passkey to `current`, the seal stored now (it must open with this drive's D): the credential id, the relying
    /// party id, the PRF input `salt` and the PRF output `prf` the authenticator gave for it (both taps agreed on it). The
    /// first passkey makes B and seals the state again as v3 under both shares, with the same settings and the new salt of
    /// `prepare_reseal` (`PASSPHRASE_NEEDED` without it); later ones add a slot holding the same B and leave the rest as
    /// it was. Returns the seal to store; this drive takes on its keys only at `adopt_seal`.
    pub fn add_passkey(&mut self, current: &DeviceSeal, rp_id: &str, credential_id: &[u8], salt: &[u8; 32], prf: &[u8; 32], added: u64) -> Result<DeviceSeal> {
        self.check_own(current)?;
        if rp_id.is_empty() || rp_id.len() > 253 || !rp_id.bytes().all(|c| c.is_ascii_graphic()) {
            return err("bad relying party id");
        }
        if credential_id.is_empty() || credential_id.len() > 1023 {
            return err("bad credential id");
        }
        let id = hex::encode(credential_id);
        if current.slots.iter().any(|s| s.id == id) {
            return err("this passkey already opens this device");
        }
        if current.slots.len() >= MAX_SLOTS {
            return err("this device has as many passkeys as it can keep");
        }
        let (mut out, keys) = match &self.slot_share {
            Some(_) => (current.clone(), None),
            None => {
                // a v2 seal: v3 from the passphrase stretched again under a new salt
                let Some(f) = self.fresh.take() else { return err(PASSPHRASE_NEEDED) };
                let (s, st) = self.seal_from(f.kdf, f.salt, &f.a, Some(SlotShare(random())), vec![])?;
                (s, Some(st))
            }
        };
        let b = keys.as_ref().map_or(self.slot_share.as_ref(), |st| st.b.as_ref()).ok_or_else(|| Error("no passkey share".into()))?;
        let mut slot = PasskeySlot { id, rp_id: rp_id.into(), salt: hex::encode(salt), wrapped: String::new(), added };
        slot.wrapped = hex::encode(seal(&*slot_key(prf, credential_id), &slot_aad(&out.account, &slot), &b.0));
        out.slots.push(slot);
        match keys {
            Some(st) => {
                self.staged = Some(Staged { seal: serde_json::to_string(&out)?, ..st });
                Ok(out)
            }
            None => self.stage(out),
        }
    }

    /// Removes the passkey `credential_id` from `current`, the seal stored now (it must open with this drive's D). The
    /// others stay and B does not change (an older copy of the seal already opens with that passkey and the
    /// passphrase). The last one seals the state again as v2 from the passphrase under a new salt (`prepare_reseal`
    /// first, else `PASSPHRASE_NEEDED`). Returns the seal to store; this drive takes on its keys only at `adopt_seal`.
    pub fn remove_passkey(&mut self, current: &DeviceSeal, credential_id: &[u8]) -> Result<DeviceSeal> {
        self.check_own(current)?;
        let id = hex::encode(credential_id);
        if !current.slots.iter().any(|s| s.id == id) {
            return err("no such passkey on this device");
        }
        if current.slots.len() > 1 {
            let mut out = current.clone();
            out.slots.retain(|s| s.id != id);
            return self.stage(out);
        }
        let Some(f) = self.fresh.take() else { return err(PASSPHRASE_NEEDED) };
        let (out, st) = self.seal_from(f.kdf, f.salt, &f.a, None, vec![])?;
        self.staged = Some(st);
        Ok(out)
    }

    /// D, once this drive was opened or sealed with device seal v2 or v3 (the web app wraps it for a remembered sign-in).
    pub fn device_key(&self) -> Option<&DeviceKey> {
        self.device_key.as_ref()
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

    // ---- device seal v2 ----

    #[test]
    fn device_seal_v2_round_trip() {
        let mut d = drive();
        assert!(d.device_key().is_none(), "no D before a v2 seal");
        let seal = d.seal_device("  local pass phrase \n", KdfParams::FAST).unwrap();
        assert_eq!((seal.v, seal.account.as_str(), seal.kdf), (2, d.account_id().as_str(), KdfParams::FAST));
        assert_eq!(hex::decode(&seal.salt).unwrap().len(), 16);
        let k = d.device_key().unwrap().clone();
        // The passphrase alone opens it (v1's rule: trimmed), with the same keys and Secret Key, and gives the same D.
        let a = Drive::unlock_v2(&seal, "local pass phrase").unwrap();
        assert!(a.keyring.same_secrets(&d.keyring));
        assert_eq!((a.device.sign_seed, a.device.box_secret), (d.device.sign_seed, d.device.box_secret));
        assert_eq!((a.device_pub(), a.secret_key_display(), a.recovery_token()), (d.device_pub(), d.secret_key_display(), d.recovery_token()));
        assert_eq!(a.device_key().unwrap().0, k.0);
        // D alone opens it too: a remembered sign-in.
        let mut r = Drive::resume(&seal, k.clone()).unwrap();
        assert!(r.keyring.same_secrets(&d.keyring));
        assert_eq!((r.device_pub(), r.secret_key_display()), (d.device_pub(), d.secret_key_display()));
        assert_eq!(r.device_key().unwrap().0, k.0);
        // It survives storage as JSON, and nothing secret can be read in it.
        let json = serde_json::to_string(&seal).unwrap();
        assert!(Drive::unlock_v2(&serde_json::from_str(&json).unwrap(), "local pass phrase").is_ok());
        for needle in [d.secret_key_display(), d.secret_key_display().replace('-', ""), hex::encode(d.secret_key.0), hex::encode(d.keyring.drive_key), hex::encode(d.device.sign_seed), hex::encode(k.0)] {
            assert!(!json.to_lowercase().contains(&needle.to_lowercase()), "a secret is readable in the seal");
        }
        // The resumed drive reads what this device writes.
        let f = d.mkdir(None, "Kept").unwrap();
        r.apply_update(&d.prepare_update().unwrap().unwrap()).unwrap();
        assert_eq!(r.get(&f).unwrap().name, "Kept");
        // Sealing again (a passphrase change) makes a new salt and a new D; the old D does not open the new seal.
        let seal2 = d.seal_device("another pass phrase", KdfParams::FAST).unwrap();
        assert_ne!(seal2.salt, seal.salt);
        assert_ne!(d.device_key().unwrap().0, k.0);
        assert!(Drive::resume(&seal2, k.clone()).is_err());
        assert!(Drive::unlock_v2(&seal2, "local pass phrase").is_err());
        assert!(Drive::unlock_v2(&seal2, "another pass phrase").is_ok());
        // A device key taken from the page is zeroed there, also when it has the wrong length.
        let mut page = k.0;
        assert_eq!(DeviceKey::take(&mut page).unwrap().0, k.0);
        assert_eq!(page, [0; 32]);
        let mut short = [7u8; 31];
        assert!(DeviceKey::take(&mut short).is_err());
        assert_eq!(short, [0; 31]);
    }

    #[test]
    fn v2_refuses_wrong_passphrase_and_tampering() {
        let mut d = drive();
        let sd = d.seal_device("local pass phrase", KdfParams::FAST).unwrap();
        let k = d.device_key().unwrap().clone();
        let msg = |r: Result<Drive>| r.err().map(|e| e.0).unwrap_or_default();
        assert_eq!(msg(Drive::unlock_v2(&sd, "local pass phrasf")), "wrong passphrase");
        assert_eq!(msg(Drive::unlock_v2(&sd, "")), "wrong passphrase");
        assert!(Drive::resume(&sd, DeviceKey([9; 32])).is_err());
        // Any changed byte of the ciphertext, or of the salt, is refused.
        let ct = hex::decode(&sd.ct).unwrap();
        for i in (0..ct.len()).step_by(7).chain([ct.len() - 1]) {
            let mut bad = ct.clone();
            bad[i] ^= 1;
            let t = DeviceSeal { ct: hex::encode(bad), ..sd.clone() };
            assert!(Drive::resume(&t, k.clone()).is_err(), "flip at {i}");
        }
        let mut salt = hex::decode(&sd.salt).unwrap();
        salt[0] ^= 1;
        assert_eq!(msg(Drive::unlock_v2(&DeviceSeal { salt: hex::encode(salt), ..sd.clone() }, "local pass phrase")), "wrong passphrase");
        // The account is bound: the same ciphertext under another account's name does not open.
        let other = DeviceSeal { account: drive().account_id(), ..sd.clone() };
        assert!(Drive::unlock_v2(&other, "local pass phrase").is_err());
        assert!(Drive::resume(&other, k.clone()).is_err());
        // Other formats, a short or missing salt, cut or non-hex ciphertext.
        for t in [
            DeviceSeal { v: 1, ..sd.clone() },
            DeviceSeal { v: 3, ..sd.clone() },
            DeviceSeal { salt: sd.salt[..30].into(), ..sd.clone() },
            DeviceSeal { salt: String::new(), ..sd.clone() },
            DeviceSeal { ct: sd.ct[..40].into(), ..sd.clone() },
            DeviceSeal { ct: "zz".into(), ..sd.clone() },
        ] {
            assert!(Drive::unlock_v2(&t, "local pass phrase").is_err());
        }
        assert!(Drive::resume(&DeviceSeal { v: 1, ..sd.clone() }, k.clone()).is_err());
        // A state sealed under the right key and account name but holding another account's keys is refused, and so is
        // one without a Secret Key (a v1 state put under a v2 sd).
        let stranger = drive();
        for st in [
            DeviceState { keyring: stranger.keyring.clone(), device: stranger.device.clone(), secret_key: Some(stranger.secret_key.clone()), b: None },
            DeviceState { keyring: d.keyring.clone(), device: d.device.clone(), secret_key: None, b: None },
        ] {
            let ct = seal(&k.0, &device_aad(&sd.account), &serde_json::to_vec(&st).unwrap());
            assert!(Drive::resume(&DeviceSeal { ct: hex::encode(ct), ..sd.clone() }, k.clone()).is_err());
        }
        // No error carries the passphrase or a key.
        for e in [msg(Drive::unlock_v2(&sd, "local pass phrasf")), msg(Drive::resume(&sd, DeviceKey([9; 32])))] {
            assert!(!e.contains("pass phras") && !e.contains(&hex::encode(k.0)) && !e.contains(&d.secret_key_display()), "{e}");
        }
    }

    #[test]
    fn v2_kdf_clamped() {
        let mut d = drive();
        let seal = d.seal_device("local pass phrase", KdfParams::FAST).unwrap();
        // Settings read from storage are refused before any work (a hostile value must not exhaust memory or time),
        // and a seal is never made that the open side would refuse.
        for kdf in [KdfParams { m_kib: 4 * 1024 * 1024, ..seal.kdf }, KdfParams { m_kib: 7, ..seal.kdf }, KdfParams { t: 11, ..seal.kdf }, KdfParams { t: 0, ..seal.kdf }, KdfParams { p: 5, ..seal.kdf }, KdfParams { p: 0, ..seal.kdf }] {
            let hostile = DeviceSeal { kdf, ..seal.clone() };
            assert!(Drive::unlock_v2(&hostile, "local pass phrase").err().unwrap().0.contains("out of range"));
            assert!(d.seal_device("local pass phrase", kdf).unwrap_err().0.contains("out of range"));
        }
        // The key derivation settings are part of the key: a seal opened with other settings fails.
        let changed = DeviceSeal { kdf: KdfParams { t: 2, ..seal.kdf }, ..seal.clone() };
        assert_eq!(Drive::unlock_v2(&changed, "local pass phrase").err().unwrap().0, "wrong passphrase");
        // The web app seals with the default settings, which are in range.
        assert!(KdfParams::DEFAULT.check().is_ok());
    }

    // ---- passkeys (device seal v3) ----

    const PASS: &str = "local pass phrase";
    /// A v2 device and its seal, as slice (a) stores it.
    fn v2_device() -> (Drive, DeviceSeal) {
        let mut d = drive();
        let s = d.seal_device(PASS, KdfParams::FAST).unwrap();
        (d, s)
    }
    /// What an authenticator holds for one credential: its id and a PRF output for a salt.
    fn passkey(n: u8) -> (Vec<u8>, [u8; 32], [u8; 32]) {
        (vec![n; 20 + n as usize], [n.wrapping_add(100); 32], random())
    }
    /// Adds a passkey as the page does: the first one after the passphrase was typed again (`prepare_reseal`).
    fn add(d: &mut Drive, s: &DeviceSeal, k: &(Vec<u8>, [u8; 32], [u8; 32])) -> DeviceSeal {
        if s.v == 2 {
            d.prepare_reseal(s, PASS).unwrap();
        }
        let out = d.add_passkey(s, "localhost", &k.0, &k.1, &k.2, 1_766_000_000_000).unwrap();
        d.adopt_seal(&out).unwrap(); // stored
        out
    }
    fn msg<T>(r: Result<T>) -> String {
        r.err().map(|e| e.0).unwrap_or_default()
    }

    #[test]
    fn slot_wrap_unwrap() {
        let (mut d, s2) = v2_device();
        let k = passkey(1);
        // The first passkey needs the passphrase stretched again (prepare_reseal), and a wrong one is refused.
        assert_eq!(msg(d.add_passkey(&s2, "localhost", &k.0, &k.1, &k.2, 0)), PASSPHRASE_NEEDED);
        assert_eq!(msg(d.prepare_reseal(&s2, "local pass phrasf")), "wrong passphrase");
        assert_eq!(msg(d.add_passkey(&s2, "localhost", &k.0, &k.1, &k.2, 0)), PASSPHRASE_NEEDED);
        let s3 = add(&mut d, &s2, &k);
        // v3 with one slot, the same settings and account, and a new salt.
        assert_eq!((s3.v, s3.slots.len(), s3.kdf, s3.account.as_str()), (3, 1, s2.kdf, s2.account.as_str()));
        assert_ne!(s3.salt, s2.salt);
        let slot = &s3.slots[0];
        assert_eq!((slot.id.as_str(), slot.rp_id.as_str(), slot.salt.as_str(), slot.added), (hex::encode(&k.0).as_str(), "localhost", hex::encode(k.1).as_str(), 1_766_000_000_000));
        // The right PRF output for that credential opens the slot and gives the B the state holds.
        let b = s3.open_slot(&k.0, &k.2).unwrap();
        assert!(ct_eq(&b.0, &d.slot_share.as_ref().unwrap().0));
        // Another PRF output, another credential id, or any changed byte of the slot is refused, with one message.
        let mut prf = k.2;
        prf[0] ^= 1;
        assert_eq!(msg(s3.open_slot(&k.0, &prf)), WRONG_PASSKEY);
        assert_eq!(msg(s3.open_slot(&passkey(2).0, &k.2)), WRONG_PASSKEY);
        let mut wrapped = hex::decode(&slot.wrapped).unwrap();
        for i in 0..wrapped.len() {
            wrapped[i] ^= 1;
            let t = DeviceSeal { slots: vec![PasskeySlot { wrapped: hex::encode(&wrapped), ..slot.clone() }], ..s3.clone() };
            assert_eq!(msg(t.open_slot(&k.0, &k.2)), WRONG_PASSKEY, "flip at {i}");
            wrapped[i] ^= 1;
        }
        // The account, the relying party and the salt are bound (the additional data); so is the credential id (the key).
        for t in [
            DeviceSeal { account: drive().account_id(), ..s3.clone() },
            DeviceSeal { slots: vec![PasskeySlot { rp_id: "evil.example".into(), ..slot.clone() }], ..s3.clone() },
            DeviceSeal { slots: vec![PasskeySlot { salt: hex::encode([9u8; 32]), ..slot.clone() }], ..s3.clone() },
        ] {
            assert_eq!(msg(t.open_slot(&k.0, &k.2)), WRONG_PASSKEY);
        }
        let mut other_id = k.0.clone();
        other_id[0] ^= 1;
        let t = DeviceSeal { slots: vec![PasskeySlot { id: hex::encode(&other_id), ..slot.clone() }], ..s3.clone() };
        assert_eq!(msg(t.open_slot(&other_id, &k.2)), WRONG_PASSKEY);
        // Nothing secret can be read in the stored seal: not B, the PRF output, D, P or the keys.
        let json = serde_json::to_string(&s3).unwrap();
        for needle in [hex::encode(b.0), hex::encode(k.2), hex::encode(d.device_key().unwrap().0), hex::encode(d.pass_share().unwrap().0), hex::encode(d.keyring.drive_key), hex::encode(d.secret_key.0)] {
            assert!(!json.contains(&needle), "a secret is readable in the seal");
        }
        // It survives storage as JSON; a v2 seal is written exactly as before (no "slots" key).
        let back: DeviceSeal = serde_json::from_str(&json).unwrap();
        assert_eq!(back.slots, s3.slots);
        assert!(!serde_json::to_string(&s2).unwrap().contains("slots"));
        // Hostile inputs are refused before anything changes.
        assert_eq!(msg(d.add_passkey(&s3, "", &passkey(3).0, &k.1, &k.2, 0)), "bad relying party id");
        assert_eq!(msg(d.add_passkey(&s3, "a b", &passkey(3).0, &k.1, &k.2, 0)), "bad relying party id");
        assert_eq!(msg(d.add_passkey(&s3, "a\nb", &passkey(3).0, &k.1, &k.2, 0)), "bad relying party id");
        assert_eq!(msg(d.add_passkey(&s3, "localhost", &[], &k.1, &k.2, 0)), "bad credential id");
        assert_eq!(msg(d.add_passkey(&s3, "localhost", &[1; 1024], &k.1, &k.2, 0)), "bad credential id");
        assert_eq!(msg(d.add_passkey(&s3, "localhost", &k.0, &k.1, &k.2, 0)), "this passkey already opens this device");
        // A v2 seal with slots, a v3 seal without, or more than MAX_SLOTS, is not a format this reads.
        assert_eq!(msg(DeviceSeal { slots: s3.slots.clone(), ..s2.clone() }.open_slot(&k.0, &k.2)), "unknown device seal format");
        assert_eq!(msg(DeviceSeal { slots: vec![], ..s3.clone() }.pass_share(PASS)), "unknown device seal format");
        assert_eq!(msg(DeviceSeal { slots: vec![slot.clone(); MAX_SLOTS + 1], ..s3.clone() }.pass_share(PASS)), "unknown device seal format");
    }

    #[test]
    fn both_shares_required() {
        let (mut d, s2) = v2_device();
        let k = passkey(1);
        let s3 = add(&mut d, &s2, &k);
        let b = s3.open_slot(&k.0, &k.2).unwrap();
        // The passphrase alone no longer opens it (and says why), nor does the old D (P), nor P with another B.
        assert_eq!(msg(Drive::unlock_v2(&s3, PASS)), "this device also needs its passkey");
        let p = s3.pass_share(PASS).unwrap();
        assert!(Drive::resume(&s3, DeviceKey(p.0)).is_err());
        assert!(Drive::resume_with_tap(&s3, p.clone(), &SlotShare(random())).is_err());
        assert!(Drive::unlock_with_tap(&s3, PASS, &SlotShare(random())).is_err());
        // B with a wrong passphrase is refused as a wrong passphrase (B came from the slot, so the passkey was right).
        assert_eq!(msg(Drive::unlock_with_tap(&s3, "local pass phrasf", &b)), "wrong passphrase");
        // B alone as D does not open it either.
        assert!(Drive::resume(&s3, DeviceKey(b.0)).is_err());
        // Both open it, with the same keys, and the drive learns P, B and the combined D.
        let o = Drive::unlock_with_tap(&s3, PASS, &b).unwrap();
        assert!(o.keyring.same_secrets(&d.keyring));
        assert_eq!((o.device_pub(), o.secret_key_display(), o.recovery_token()), (d.device_pub(), d.secret_key_display(), d.recovery_token()));
        assert_eq!(o.device_key().unwrap().0, both_shares(&p, &b).0);
        assert_eq!(o.device_key().unwrap().0, d.device_key().unwrap().0);
        assert_eq!(o.pass_share().unwrap().0, p.0);
        assert!(ct_eq(&o.slot_share.as_ref().unwrap().0, &b.0));
        // D alone (a remembered sign-in without "open with a tap") opens it, as for v2.
        let r = Drive::resume(&s3, o.device_key().unwrap().clone()).unwrap();
        assert!(r.pass_share().is_none() && r.slot_share.is_some());
        // The state is bound to v3: the same ciphertext called v2, or sealed with v2's additional data, does not open.
        let st = DeviceState { keyring: d.keyring.clone(), device: d.device.clone(), secret_key: Some(d.secret_key.clone()), b: Some(b.clone()) };
        let v2aad = DeviceSeal { ct: hex::encode(seal(&o.device_key().unwrap().0, &device_aad(&s3.account), &serde_json::to_vec(&st).unwrap())), ..s3.clone() };
        assert!(Drive::resume(&v2aad, o.device_key().unwrap().clone()).is_err());
        // A v3 state without B, or a v2 state with one, is refused.
        let nob = DeviceState { keyring: d.keyring.clone(), device: d.device.clone(), secret_key: Some(d.secret_key.clone()), b: None };
        let t = DeviceSeal { ct: hex::encode(seal(&o.device_key().unwrap().0, &seal_aad(3, &s3.account), &serde_json::to_vec(&nob).unwrap())), ..s3.clone() };
        assert_eq!(msg(Drive::resume(&t, o.device_key().unwrap().clone())), "unreadable device keys");
        let withb = DeviceSeal { ct: hex::encode(seal(&s2.v2_key(PASS).unwrap().0, &device_aad(&s2.account), &serde_json::to_vec(&st).unwrap())), ..s2.clone() };
        assert_eq!(msg(Drive::unlock_v2(&withb, PASS)), "unreadable device keys");
        // No error carries the passphrase, B or a key.
        for e in [msg(Drive::unlock_with_tap(&s3, "local pass phrasf", &b)), msg(Drive::unlock_v2(&s3, PASS)), msg(s3.open_slot(&k.0, &[0; 32]))] {
            assert!(!e.contains("pass phras") && !e.contains(&hex::encode(b.0)) && !e.contains(&hex::encode(p.0)), "{e}");
        }
        // A passphrase change keeps the passkey and needs no tap: B is in the state, the slots stay.
        let mut o = o;
        let s3b = o.reseal_device(Some(&s3), "another pass phrase", KdfParams::FAST).unwrap();
        assert_eq!((s3b.v, &s3b.slots), (3, &s3.slots));
        assert_ne!(s3b.salt, s3.salt);
        let b2 = s3b.open_slot(&k.0, &k.2).unwrap();
        assert!(ct_eq(&b2.0, &b.0));
        assert!(Drive::unlock_with_tap(&s3b, "another pass phrase", &b2).is_ok());
        assert_eq!(msg(Drive::unlock_with_tap(&s3b, PASS, &b2)), "wrong passphrase");
        // seal_device would drop the passkey: it is refused once one is enrolled.
        assert!(o.seal_device("third pass phrase", KdfParams::FAST).is_err());
    }

    #[test]
    fn add_and_remove_slot() {
        let (mut d, s2) = v2_device();
        let (k1, k2, k3) = (passkey(1), passkey(2), passkey(3));
        let s3 = add(&mut d, &s2, &k1);
        // A second passkey adds a slot with the same B; the sealed state does not change.
        let s3b = add(&mut d, &s3, &k2);
        assert_eq!((s3b.slots.len(), &s3b.ct, &s3b.salt), (2, &s3.ct, &s3.salt));
        for k in [&k1, &k2] {
            let b = s3b.open_slot(&k.0, &k.2).unwrap();
            assert!(Drive::unlock_with_tap(&s3b, PASS, &b).is_ok(), "each passkey opens it");
        }
        // A seal this drive cannot open (stale: another tab changed it since, or another device's) is not edited.
        let (mut other, os2) = v2_device();
        let os3 = add(&mut other, &os2, &k3);
        assert!(msg(d.add_passkey(&os3, "localhost", &k3.0, &k3.1, &k3.2, 0)).contains("changed in another tab"));
        assert!(msg(d.remove_passkey(&os3, &k3.0)).contains("changed in another tab"));
        assert!(msg(d.add_passkey(&s2, "localhost", &k3.0, &k3.1, &k3.2, 0)).contains("changed in another tab"), "the v2 seal from before the first passkey");
        // A drive still holding the v2 D (another tab added the first passkey) cannot edit the v3 seal or change the
        // passphrase over it: it would drop that passkey.
        let mut stale = Drive::unlock_v2(&s2, PASS).unwrap();
        assert!(msg(stale.add_passkey(&s3b, "localhost", &k3.0, &k3.1, &k3.2, 0)).contains("changed in another tab"));
        assert!(msg(stale.reseal_device(Some(&s3b), "new pass phrase", KdfParams::FAST)).contains("changed in another tab"));
        // Removing one keeps the other: the removed one finds no slot, the other still opens.
        let s3c = d.remove_passkey(&s3b, &k1.0).unwrap();
        assert_eq!((s3c.v, s3c.slots.len(), &s3c.slots[0].id, &s3c.ct), (3, 1, &hex::encode(&k2.0), &s3.ct));
        assert_eq!(msg(s3c.open_slot(&k1.0, &k1.2)), WRONG_PASSKEY);
        assert!(Drive::unlock_with_tap(&s3c, PASS, &s3c.open_slot(&k2.0, &k2.2).unwrap()).is_ok());
        assert_eq!(msg(d.remove_passkey(&s3c, &k1.0)), "no such passkey on this device");
        // A drive opened in another tab with D alone (remembered) edits the same seal too.
        let mut r = Drive::resume(&s3c, d.device_key().unwrap().clone()).unwrap();
        let s3d = add(&mut r, &s3c, &k1);
        assert_eq!(s3d.slots.len(), 2);
        assert!(Drive::unlock_with_tap(&s3d, PASS, &s3d.open_slot(&k1.0, &k1.2).unwrap()).is_ok());
        // At most MAX_SLOTS.
        let mut s = s3d;
        for n in 10..(10 + MAX_SLOTS as u8 - 2) {
            s = add(&mut d, &s, &passkey(n));
        }
        assert_eq!(s.slots.len(), MAX_SLOTS);
        assert_eq!(msg(d.add_passkey(&s, "localhost", &passkey(99).0, &k1.1, &k1.2, 0)), "this device has as many passkeys as it can keep");
    }

    #[test]
    fn last_slot_removal_reseals() {
        let (mut d, s2) = v2_device();
        let d2 = d.device_key().unwrap().clone();
        let k = passkey(1);
        let s3 = add(&mut d, &s2, &k);
        let b = s3.open_slot(&k.0, &k.2).unwrap();
        // The last passkey goes only after the passphrase was typed again (prepare_reseal), also for a drive that knows P.
        let mut o = Drive::unlock_with_tap(&s3, PASS, &b).unwrap();
        assert!(o.pass_share().is_some());
        assert_eq!(msg(o.remove_passkey(&s3, &k.0)), PASSPHRASE_NEEDED);
        // A drive opened with D alone: a wrong passphrase is refused and nothing is kept.
        let mut r = Drive::resume(&s3, d.device_key().unwrap().clone()).unwrap();
        assert_eq!(msg(r.prepare_reseal(&s3, "local pass phrasf")), "wrong passphrase");
        assert!(r.pass_share().is_none());
        assert_eq!(msg(r.remove_passkey(&s3, &k.0)), PASSPHRASE_NEEDED);
        r.prepare_reseal(&s3, PASS).unwrap();
        assert_eq!(r.pass_share().unwrap().0, s3.pass_share(PASS).unwrap().0, "it learns P on the way");
        let back = r.remove_passkey(&s3, &k.0).unwrap();
        r.adopt_seal(&back).unwrap();
        // Sealed again as v2 from the passphrase: the same settings, no slots, no B, no P, and a new salt (neither the v3
        // seal's nor the first v2 seal's); the passphrase alone opens it.
        assert_eq!((back.v, back.slots.len(), back.kdf), (2, 0, s3.kdf));
        assert!(back.salt != s3.salt && back.salt != s2.salt);
        assert!(!serde_json::to_string(&back).unwrap().contains("slots"));
        let o2 = Drive::unlock_v2(&back, PASS).unwrap();
        assert!(o2.slot_share.is_none() && o2.keyring.same_secrets(&d.keyring));
        assert_eq!(o2.device_key().unwrap().0, r.device_key().unwrap().0);
        assert!(r.slot_share.is_none() && r.pass_share().is_none());
        assert_ne!(r.device_key().unwrap().0, d2.0, "not the first v2 seal's key again");
        // The old v3 seal's slot no longer matters: the passkey's B does not open the new seal.
        assert!(Drive::unlock_with_tap(&back, PASS, &b).is_err());
        // A drive opened with the passphrase and a tap removes the last one the same way.
        o.prepare_reseal(&s3, PASS).unwrap();
        let again = o.remove_passkey(&s3, &k.0).unwrap();
        o.adopt_seal(&again).unwrap();
        assert!(again.v == 2 && again.salt != back.salt && Drive::unlock_v2(&again, PASS).is_ok());
        // Then a passkey can be added again from there: the passphrase again, a new salt again.
        assert_eq!(msg(o.add_passkey(&again, "localhost", &passkey(2).0, &k.1, &k.2, 0)), PASSPHRASE_NEEDED);
        let s3e = add(&mut o, &again, &passkey(2));
        assert!(s3e.v == 3 && s3e.salt != again.salt && s3e.salt != s3.salt);
        // What prepare_reseal kept goes with the next seal: after a passphrase change it cannot seal under the old one.
        let (mut e, e2) = v2_device();
        let e3 = add(&mut e, &e2, &k);
        e.prepare_reseal(&e3, PASS).unwrap();
        let e3b = e.reseal_device(Some(&e3), "another pass phrase", KdfParams::FAST).unwrap();
        e.adopt_seal(&e3b).unwrap(); // stored
        assert_eq!(msg(e.remove_passkey(&e3b, &k.0)), PASSPHRASE_NEEDED);
        // A stale seal (another tab changed it) cannot be prepared from.
        assert!(msg(e.prepare_reseal(&e3, PASS)).contains("changed in another tab"));
        // learn_pass_share is for a v3 seal only (a v2 seal has no P).
        let mut r2 = Drive::resume(&s2, d2).unwrap();
        assert_eq!(msg(r2.learn_pass_share(&s2, PASS)), NO_PASSKEY);
        assert!(r2.pass_share().is_none());
    }

    #[test]
    fn seal_kept_only_once_stored() {
        // add_passkey and remove_passkey return a seal and change nothing in the drive until the page has stored it
        // (adopt_seal): a seal the browser did not keep leaves the drive holding the stored seal's keys.
        let (mut d, s2) = v2_device();
        let d2 = d.device_key().unwrap().clone();
        let k = passkey(1);
        d.prepare_reseal(&s2, PASS).unwrap();
        let lost = d.add_passkey(&s2, "localhost", &k.0, &k.1, &k.2, 0).unwrap();
        assert_eq!(d.device_key().unwrap().0, d2.0, "the drive took on the keys of a seal that was not stored");
        assert!(d.pass_share().is_none() && d.slot_share.is_none());
        assert!(Drive::resume(&s2, d.device_key().unwrap().clone()).is_ok());
        // so it edits the stored seal again; the stretched passphrase went with the seal not kept
        assert_eq!(msg(d.add_passkey(&s2, "localhost", &k.0, &k.1, &k.2, 0)), PASSPHRASE_NEEDED);
        d.prepare_reseal(&s2, PASS).unwrap();
        let s3 = d.add_passkey(&s2, "localhost", &k.0, &k.1, &k.2, 0).unwrap();
        // only the seal it made last, once
        assert!(d.adopt_seal(&lost).is_err() && d.adopt_seal(&s2).is_err());
        d.adopt_seal(&s3).unwrap();
        assert!(d.adopt_seal(&s3).is_err(), "once");
        let b = s3.open_slot(&k.0, &k.2).unwrap();
        assert_eq!(d.device_key().unwrap().0, Drive::unlock_with_tap(&s3, PASS, &b).unwrap().device_key().unwrap().0);
        assert!(d.pass_share().is_some() && d.slot_share.is_some());
        // a second passkey and its removal: only slots change, adopted the same way
        let k2 = passkey(2);
        let s3b = d.add_passkey(&s3, "localhost", &k2.0, &k2.1, &k2.2, 0).unwrap();
        d.adopt_seal(&s3b).unwrap();
        let s3c = d.remove_passkey(&s3b, &k2.0).unwrap();
        d.adopt_seal(&s3c).unwrap();
        // the last passkey's removal: the v3 keys stay until the v2 seal is stored
        d.prepare_reseal(&s3c, PASS).unwrap();
        let v2 = d.remove_passkey(&s3c, &k.0).unwrap();
        assert!(d.slot_share.is_some() && Drive::resume(&s3c, d.device_key().unwrap().clone()).is_ok(), "not yet");
        d.adopt_seal(&v2).unwrap();
        assert!(d.slot_share.is_none() && d.pass_share().is_none() && Drive::resume(&v2, d.device_key().unwrap().clone()).is_ok());
    }

    #[test]
    fn passphrase_change_kept_only_once_stored() {
        // reseal_device (Change passphrase) returns a seal and changes nothing in the drive until the page has stored it
        // (adopt_seal). A seal the browser did not keep leaves the drive on the stored seal's D and P: Change passphrase
        // again finishes over the stored seal, and a tap record written meanwhile (at Lock) holds a P that opens it.
        const NEW: &str = "another pass phrase";
        let (mut d, s2) = v2_device();
        let k = passkey(1);
        let s3 = add(&mut d, &s2, &k);
        let b = s3.open_slot(&k.0, &k.2).unwrap();
        let (d3, p3) = (d.device_key().unwrap().clone(), d.pass_share().unwrap().clone());
        let lost = d.reseal_device(Some(&s3), NEW, KdfParams::FAST).unwrap();
        assert_eq!(d.device_key().unwrap().0, d3.0, "the drive took on the keys of a seal that was not stored");
        assert_eq!(d.pass_share().unwrap().0, p3.0, "a tap record would hold the P of a seal that was not stored");
        assert!(Drive::resume(&s3, d.device_key().unwrap().clone()).is_ok());
        assert!(Drive::resume_with_tap(&s3, d.pass_share().unwrap().clone(), &b).is_ok());
        // so the same change can be made again over the stored seal; only the seal made last is adopted, once
        let s3b = d.reseal_device(Some(&s3), NEW, KdfParams::FAST).unwrap();
        assert!(d.adopt_seal(&lost).is_err() && d.adopt_seal(&s3).is_err());
        d.adopt_seal(&s3b).unwrap();
        assert!(d.adopt_seal(&s3b).is_err(), "once");
        assert_eq!(d.device_key().unwrap().0, Drive::unlock_with_tap(&s3b, NEW, &b).unwrap().device_key().unwrap().0);
        assert!(Drive::resume_with_tap(&s3b, d.pass_share().unwrap().clone(), &b).is_ok());
        assert!(Drive::resume_with_tap(&s3b, p3, &b).is_err(), "the old P opens the new seal no more");
        // With no readable seal stored there is nothing to keep the passkey in: refused, as seal_device refuses.
        assert_eq!(msg(d.reseal_device(None, NEW, KdfParams::FAST)), "this device has a passkey: seal it again with its current seal");
        // A v2 device the same way: no tap, the D of the stored v2 seal until the new one is stored.
        let (mut e, e2) = v2_device();
        let d2 = e.device_key().unwrap().clone();
        let lost = e.reseal_device(Some(&e2), NEW, KdfParams::FAST).unwrap();
        assert_eq!((lost.v, e.device_key().unwrap().0), (2, d2.0), "the drive took on the keys of a seal that was not stored");
        assert!(Drive::resume(&e2, e.device_key().unwrap().clone()).is_ok());
        let e2b = e.reseal_device(Some(&e2), NEW, KdfParams::FAST).unwrap();
        e.adopt_seal(&e2b).unwrap();
        assert_eq!(e.device_key().unwrap().0, Drive::unlock_v2(&e2b, NEW).unwrap().device_key().unwrap().0);
        assert!(Drive::resume(&e2b, e.device_key().unwrap().clone()).is_ok() && e.pass_share().is_none());
        // No readable seal stored (a v1 device whose move to v2 did not finish): v2, also taken on only once stored.
        let e2c = e.reseal_device(None, "third pass phrase", KdfParams::FAST).unwrap();
        assert!(e2c.v == 2 && Drive::resume(&e2b, e.device_key().unwrap().clone()).is_ok(), "not yet");
        e.adopt_seal(&e2c).unwrap();
        assert!(Drive::resume(&e2c, e.device_key().unwrap().clone()).is_ok());
    }

    #[test]
    fn passphrase_change_only_over_own_seal() {
        // A drive without a passkey whose keys are out of date (another tab signed in with the Emergency Kit: the same
        // keyring, new device keys, sealed v2) must not seal its old keys over the newer seal; nor over another drive's.
        let (mut d, s2) = v2_device();
        let mut kit = Drive::from_parts(d.keyring.clone(), DeviceKeys::generate(), SecretKey(d.secret_key.0));
        let k2 = kit.seal_device(PASS, KdfParams::FAST).unwrap();
        assert!(msg(d.reseal_device(Some(&k2), "another pass phrase", KdfParams::FAST)).contains("changed in another tab"));
        let (o, other) = v2_device();
        assert!(msg(d.reseal_device(Some(&other), "another pass phrase", KdfParams::FAST)).contains("changed in another tab"));
        // its own seal, and the Kit drive over its own, still change
        let s2b = d.reseal_device(Some(&s2), "another pass phrase", KdfParams::FAST).unwrap();
        d.adopt_seal(&s2b).unwrap();
        // a seal under this drive's own D (so it opens) that holds another keyring, or other device keys, is not its own
        // either; the same keys sealed the same way are
        let dk = d.device_key().unwrap().clone();
        let under_d = |st: DeviceState| DeviceSeal { ct: hex::encode(seal(&dk.0, &seal_aad(s2b.v, &s2b.account), &serde_json::to_vec(&st).unwrap())), ..s2b.clone() };
        let own = under_d(DeviceState { keyring: d.keyring.clone(), device: d.device.clone(), secret_key: Some(d.secret_key.clone()), b: None });
        assert!(d.reseal_device(Some(&own), "third pass phrase", KdfParams::FAST).is_ok(), "the same keys under D");
        let keyring = under_d(DeviceState { keyring: o.keyring.clone(), device: d.device.clone(), secret_key: Some(d.secret_key.clone()), b: None });
        assert!(msg(d.reseal_device(Some(&keyring), "third pass phrase", KdfParams::FAST)).contains("changed in another tab"), "another keyring under D");
        let device = under_d(DeviceState { keyring: d.keyring.clone(), device: DeviceKeys::generate(), secret_key: Some(d.secret_key.clone()), b: None });
        assert!(msg(d.reseal_device(Some(&device), "third pass phrase", KdfParams::FAST)).contains("changed in another tab"), "other device keys under D");
        let with_b = under_d(DeviceState { keyring: d.keyring.clone(), device: d.device.clone(), secret_key: Some(d.secret_key.clone()), b: Some(SlotShare(random())) });
        assert!(msg(d.reseal_device(Some(&with_b), "third pass phrase", KdfParams::FAST)).contains("changed in another tab"), "a B under D, this drive having none");
        // with a passkey: under this drive's D, another B or none is not its own; the same B is
        let (mut p, ps2) = v2_device();
        let ps3 = add(&mut p, &ps2, &passkey(7));
        let forge = |p: &Drive, b: Option<SlotShare>| {
            let st = DeviceState { keyring: p.keyring.clone(), device: p.device.clone(), secret_key: Some(p.secret_key.clone()), b };
            DeviceSeal { ct: hex::encode(seal(&p.device_key().unwrap().0, &seal_aad(3, &ps3.account), &serde_json::to_vec(&st).unwrap())), ..ps3.clone() }
        };
        let (same_b, other_b, no_b) = (forge(&p, p.slot_share.clone()), forge(&p, Some(SlotShare(random()))), forge(&p, None));
        assert!(p.reseal_device(Some(&same_b), "third pass phrase", KdfParams::FAST).is_ok(), "the same B under D");
        assert!(msg(p.reseal_device(Some(&other_b), "third pass phrase", KdfParams::FAST)).contains("changed in another tab"), "another B under D");
        assert!(msg(p.reseal_device(Some(&no_b), "third pass phrase", KdfParams::FAST)).contains("changed in another tab"), "no B under D, this drive having one");
        let k2b = kit.reseal_device(Some(&k2), "another pass phrase", KdfParams::FAST).unwrap();
        kit.adopt_seal(&k2b).unwrap();
        // a drive opened from v1 holds no D: it changes nothing over a v2 seal (it seals v2 with no seal stored)
        let mut old = Drive::unlock(&d.seal_state(PASS, KdfParams::FAST).unwrap(), PASS, &d.secret_key_display()).unwrap();
        assert!(msg(old.reseal_device(Some(&s2b), "third pass phrase", KdfParams::FAST)).contains("changed in another tab"));
        assert_eq!(old.reseal_device(None, "third pass phrase", KdfParams::FAST).unwrap().v, 2);
    }

    #[test]
    fn tap_share_opens_no_v2_seal() {
        // A copy of the browser profile gives P (the "Open with a tap" record holds it) and may hold older copies of this
        // device's seal, or a sign-in kept from before the first passkey (v2's D). None of them may open anything
        // without a tap: P opens no v2 seal (the one from before the first passkey, the one after the last passkey went,
        // nor one under the v3 seal's own salt), and v2's D taken as P does not open the v3 seal, even with the tap.
        let (mut d, s2) = v2_device();
        let d2 = d.device_key().unwrap().clone();
        let k = passkey(1);
        let s3 = add(&mut d, &s2, &k);
        let p = d.pass_share().unwrap().clone();
        let b = s3.open_slot(&k.0, &k.2).unwrap();
        assert!(Drive::resume(&s2, DeviceKey(p.0)).is_err(), "P opens the v2 seal from before the first passkey");
        assert!(Drive::resume_with_tap(&s3, PassShare(d2.0), &b).is_err(), "v2's D with a tap opens the v3 seal");
        // Even under the same salt: P and v2's D come from A under different contexts.
        let salt: [u8; 16] = hex::decode(&s3.salt).unwrap().try_into().unwrap();
        let st = DeviceState { keyring: d.keyring.clone(), device: d.device.clone(), secret_key: Some(d.secret_key.clone()), b: None };
        let k2 = v2_key_of(&stretch(PASS, s3.kdf, &salt).unwrap());
        let same_salt = DeviceSeal { v: 2, slots: vec![], ct: hex::encode(seal(&k2.0, &device_aad(&s3.account), &serde_json::to_vec(&st).unwrap())), ..s3.clone() };
        assert!(Drive::unlock_v2(&same_salt, PASS).is_ok(), "the passphrase opens it");
        assert!(Drive::resume(&same_salt, DeviceKey(p.0)).is_err(), "P opens a v2 seal under the v3 seal's salt");
        assert!(!ct_eq(&p.0, &k2.0));
        // The last passkey goes, with "Open with a tap" on: the record's P opens neither the v2 seal made then nor, with
        // the tap, the v3 seal's successor.
        d.prepare_reseal(&s3, PASS).unwrap();
        let back = d.remove_passkey(&s3, &k.0).unwrap();
        assert!(Drive::resume(&back, DeviceKey(p.0)).is_err(), "P opens the v2 seal made after the last passkey");
        assert!(Drive::resume_with_tap(&back, p.clone(), &b).is_err());
        // With the tap P opens the v3 seal it belongs to, and nothing else does.
        assert!(Drive::resume_with_tap(&s3, p, &b).is_ok());
    }

    #[test]
    fn tap_record_holds_only_p() {
        // "Open with a tap": the record keeps only the passphrase share P (a function of the passphrase and the v3 seal's
        // salt alone), never D or B. P alone opens nothing; with one tap (B) it opens the seal, and no passphrase is asked.
        let (mut d, s2) = v2_device();
        let k = passkey(1);
        let s3 = add(&mut d, &s2, &k);
        let p = d.pass_share().unwrap().clone();
        assert_eq!(p.0, s3.pass_share(PASS).unwrap().0, "P depends on the passphrase and the salt only");
        assert_eq!(msg(s2.pass_share(PASS)), NO_PASSKEY, "a v2 seal has no P");
        assert!(Drive::unlock_v2(&s2, PASS).unwrap().pass_share().is_none());
        assert_ne!(p.0, d.device_key().unwrap().0, "P is not D");
        let b = s3.open_slot(&k.0, &k.2).unwrap();
        assert_ne!(p.0, b.0);
        assert!(Drive::resume(&s3, DeviceKey(p.0)).is_err(), "P alone does not open the seal");
        let o = Drive::resume_with_tap(&s3, p.clone(), &b).unwrap();
        assert!(o.keyring.same_secrets(&d.keyring));
        assert_eq!(o.pass_share().unwrap().0, p.0);
        // Taken from the page, P is zeroed there, also when it has the wrong length.
        let mut page = p.0;
        assert_eq!(PassShare::take(&mut page).unwrap().0, p.0);
        assert_eq!(page, [0; 32]);
        let mut short = [7u8; 31];
        assert!(PassShare::take(&mut short).is_err());
        assert_eq!(short, [0; 31]);
        // After a passphrase change P is new: the old record's P no longer opens the seal, with or without the tap.
        let mut o = o;
        let s3b = o.reseal_device(Some(&s3), "another pass phrase", KdfParams::FAST).unwrap();
        o.adopt_seal(&s3b).unwrap(); // stored
        assert!(Drive::resume_with_tap(&s3b, p.clone(), &b).is_err());
        assert!(Drive::resume_with_tap(&s3b, o.pass_share().unwrap().clone(), &b).is_ok());
        // On a v2 seal there is nothing to tap: resume_with_tap refuses it.
        assert!(Drive::resume_with_tap(&s2, p, &b).is_err());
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
