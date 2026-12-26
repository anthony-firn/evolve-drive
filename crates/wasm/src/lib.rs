//! wasm-bindgen bindings for the web app. Thin: JSON strings and byte arrays in and out.
//! All network calls stay in JavaScript (web/app.js); this module never touches the network.

use evolve_drive_core as core;
use evolve_drive_core::keys::{KdfParams, Sealed};
use evolve_drive_core::{DeviceKey, DeviceSeal, PassShare, SlotShare};
use wasm_bindgen::prelude::*;

fn js<T>(r: core::Result<T>) -> Result<T, JsError> {
    r.map_err(|e| JsError::new(&e.0))
}
fn json<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_string(v).expect("serializable")
}
fn opt(s: Option<String>) -> Option<String> {
    s.filter(|s| !s.is_empty())
}
/// 2^53 - 1: the largest whole number a JavaScript number holds exactly.
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
/// A stored keyring version `changePassphrase` takes: a whole number from 0 to 2^53 - 2, so one more is still exact.
fn keyring_version_ok(v: f64) -> bool {
    v >= 0.0 && v.fract() == 0.0 && v < MAX_SAFE_INTEGER
}

/// Tokens of a formula for syntax highlighting (JSON, see core::formula). Never throws.
#[wasm_bindgen(js_name = formulaTokens)]
pub fn formula_tokens(text: &str) -> String {
    core::formula::tokens_json(text)
}

/// Every function name the formula engine supports (JSON array, upper case, sorted).
#[wasm_bindgen(js_name = formulaFunctions)]
pub fn formula_functions() -> String {
    core::formula::function_names_json()
}

#[wasm_bindgen]
pub struct Engine {
    d: core::Drive,
    registration: Option<core::Registration>,
    recovered: Option<(String, String)>,
}

#[wasm_bindgen]
pub struct Pairing {
    n: core::NewDevice,
}

/// The existing device's side of a pairing between its answer and the new device's confirmation.
#[wasm_bindgen]
pub struct Approval {
    a: core::Approval,
}

/// B, from one tap of a passkey (`Tap.open`), kept here so a mistyped passphrase needs no second tap. Wiped when freed.
#[wasm_bindgen]
pub struct Tap {
    b: SlotShare,
}

fn seal_of(json: &str) -> Result<DeviceSeal, JsError> {
    serde_json::from_str(json).map_err(|_| JsError::new("unreadable device keys"))
}
/// The seal stored now, for the move from v1 to seal over it: none if there is none or it is unreadable (it is sealed
/// over as before, unless this device has a passkey: the core refuses).
fn stored(current: Option<String>) -> Option<DeviceSeal> {
    opt(current).and_then(|c| serde_json::from_str(&c).ok())
}
/// The 32-byte PRF output from the page, zeroed there and here whatever happens.
fn prf_of(prf: &mut [u8]) -> Result<core::zeroize::Zeroizing<[u8; 32]>, JsError> {
    let k = js(DeviceKey::take(prf))?;
    Ok(core::zeroize::Zeroizing::new(k.0))
}

#[wasm_bindgen]
impl Tap {
    /// Opens the slot of `credential_id` in device seal v3 with the PRF output the authenticator gave for its salt.
    /// `prf` (32 bytes) is zeroed first thing, in this module's memory and in the caller's array.
    pub fn open(seal_json: &str, credential_id: &[u8], prf: &mut [u8]) -> Result<Tap, JsError> {
        let prf = prf_of(prf)?;
        Ok(Tap { b: js(seal_of(seal_json)?.open_slot(credential_id, &prf))? })
    }
}

#[wasm_bindgen]
pub struct Upload {
    enc: Option<core::FileEncryptor>,
    size: f64,
}

#[wasm_bindgen]
pub struct Download {
    r: core::FileReader,
}

/// What the node wants to see before it hands out the sealed keyring.
#[wasm_bindgen(js_name = recoveryTokenFor)]
pub fn recovery_token_for(secret_key: &str) -> Result<String, JsError> {
    Ok(js(core::keys::SecretKey::parse(secret_key))?.recovery_token())
}

/// totp_key (hex) for a typed Secret Key: sent with an authenticator code, so the node can open the sealed secret. For
/// an Emergency Kit sign-in, before the keyring is open (an open drive has `Engine.totpKey`). Handed to the page as a JS
/// string from memory that is wiped here; the page's copy is a JS string, which nothing can wipe.
#[wasm_bindgen(js_name = totpKeyFor)]
pub fn totp_key_for(secret_key: &str) -> Result<JsValue, JsError> {
    Ok(JsValue::from_str(&js(core::totp::key_hex_for(secret_key))?))
}

/// A new authenticator setup, JSON: `secret` (hex, for the node, which seals it), `text` (the secret to type by hand),
/// `uri` (the otpauth URI the QR code holds, labelled with the node's `host`), `recovery` (10 recovery codes to show
/// once) and `hashes` (what the node keeps of them). Written straight into memory that is wiped here (every part is hex,
/// base32, dashes or a percent-encoded URI, so nothing needs escaping) and copied once into a JS string; the page's copy
/// cannot be wiped (a JS string), and it drops it after the setup screens.
#[wasm_bindgen(js_name = totpSetup)]
pub fn totp_setup(host: &str) -> JsValue {
    use std::fmt::Write;
    let s = core::totp::new_secret();
    let (shown, hashes) = core::totp::recovery_codes();
    let mut out = core::zeroize::Zeroizing::new(String::with_capacity(2048 + 3 * host.len())); // sized once: no regrowth
    let list = |out: &mut String, items: &mut dyn Iterator<Item = &str>| {
        for (i, x) in items.enumerate() {
            out.push_str(if i == 0 { "\"" } else { ",\"" });
            out.push_str(x);
            out.push('"');
        }
    };
    out.push_str("{\"secret\":\"");
    for b in s.iter() {
        let _ = write!(out, "{b:02x}");
    }
    out.push_str("\",\"text\":\"");
    out.push_str(&core::totp::secret_text(&*s));
    out.push_str("\",\"uri\":\"");
    out.push_str(&core::totp::otpauth_uri(&*s, host));
    out.push_str("\",\"recovery\":[");
    list(&mut out, &mut shown.iter().map(|c| c.as_str()));
    out.push_str("],\"hashes\":[");
    list(&mut out, &mut hashes.iter().map(|c| c.as_str()));
    out.push_str("]}");
    JsValue::from_str(&out)
}

/// The public slot name inside a pairing code (also validates the code's shape).
#[wasm_bindgen(js_name = pairNameplate)]
pub fn pair_nameplate(code: &str) -> Result<String, JsError> {
    js(core::pair::nameplate(code))
}

#[wasm_bindgen]
impl Engine {
    /// New account and first device. Argon2id with the default (64 MiB, 3 passes) cost.
    #[wasm_bindgen(js_name = createAccount)]
    pub fn create_account(passphrase: &str) -> Result<Engine, JsError> {
        let (d, reg) = js(core::Drive::create_account(passphrase, KdfParams::DEFAULT))?;
        Ok(Engine { d, registration: Some(reg), recovered: None })
    }

    /// Opens a device state v1 (`sealState`) with the Secret Key that an earlier version kept beside it. The page uses it
    /// only to move such a device to v2 (`sealDevice`).
    #[wasm_bindgen(js_name = unlock)]
    pub fn unlock(sealed_json: &str, passphrase: &str, secret_key: &str) -> Result<Engine, JsError> {
        let sealed: Sealed = serde_json::from_str(sealed_json)?;
        Ok(Engine { d: js(core::Drive::unlock(&sealed, passphrase, secret_key))?, registration: None, recovered: None })
    }

    /// Opens device seal v2 (`localStorage` `evd.device`) with the passphrase alone (v3 also needs a tap: `unlockWithTap`).
    #[wasm_bindgen(js_name = unlockV2)]
    pub fn unlock_v2(seal_json: &str, passphrase: &str) -> Result<Engine, JsError> {
        Ok(Engine { d: js(core::Drive::unlock_v2(&seal_of(seal_json)?, passphrase))?, registration: None, recovered: None })
    }

    /// Opens device seal v2 or v3 with its device key D (a remembered sign-in) instead of the passphrase. `device_key`
    /// (32 bytes) is zeroed first thing, in this module's memory and in the caller's array.
    pub fn resume(seal_json: &str, device_key: &mut [u8]) -> Result<Engine, JsError> {
        let key = js(DeviceKey::take(device_key))?;
        Ok(Engine { d: js(core::Drive::resume(&seal_of(seal_json)?, key))?, registration: None, recovered: None })
    }

    /// Opens device seal v3 (a passkey is enrolled) with the passphrase and one tap.
    #[wasm_bindgen(js_name = unlockWithTap)]
    pub fn unlock_with_tap(seal_json: &str, passphrase: &str, tap: &Tap) -> Result<Engine, JsError> {
        Ok(Engine { d: js(core::Drive::unlock_with_tap(&seal_of(seal_json)?, passphrase, &tap.b))?, registration: None, recovered: None })
    }

    /// Opens device seal v3 with the passphrase share P from a tap record and one tap ("Open with a tap instead of the
    /// passphrase"). `pass_share` (32 bytes) is zeroed first thing, here and in the caller's array.
    #[wasm_bindgen(js_name = resumeWithTap)]
    pub fn resume_with_tap(seal_json: &str, pass_share: &mut [u8], tap: &Tap) -> Result<Engine, JsError> {
        let p = js(PassShare::take(pass_share))?;
        Ok(Engine { d: js(core::Drive::resume_with_tap(&seal_of(seal_json)?, p, &tap.b))?, registration: None, recovered: None })
    }

    /// Sign in with the Emergency Kit: the sealed keyring comes from the node.
    pub fn recover(account_id: &str, sealed_keyring_json: &str, passphrase: &str, secret_key: &str) -> Result<Engine, JsError> {
        let sealed: Sealed = serde_json::from_str(sealed_keyring_json)?;
        let (d, dev, cert) = js(core::Drive::recover(account_id, &sealed, passphrase, secret_key))?;
        Ok(Engine { d, registration: None, recovered: Some((dev, cert)) })
    }

    #[wasm_bindgen(js_name = registrationJson)]
    pub fn registration_json(&self) -> Option<String> {
        self.registration.as_ref().map(json)
    }
    /// `{device_pub, cert}` after `recover`.
    #[wasm_bindgen(js_name = recoveredDeviceJson)]
    pub fn recovered_device_json(&self) -> Option<String> {
        self.recovered.as_ref().map(|(d, c)| json(&serde_json::json!({ "device_pub": d, "cert": c })))
    }
    /// Device state v1, which opens only with the Secret Key as well. The page no longer stores it (it kept the Secret
    /// Key in plain text beside it); kept so tests can make a device as an earlier version did.
    #[wasm_bindgen(js_name = sealState)]
    pub fn seal_state(&self, passphrase: &str) -> Result<String, JsError> {
        Ok(json(&js(self.d.seal_state(passphrase, KdfParams::DEFAULT))?))
    }
    /// Device seal v2 for `localStorage` `evd.device`: this device's keys and the Secret Key, under `passphrase`
    /// (Argon2id, 64 MiB, 3 passes). Also keeps its device key D for `deviceKey`, at once. `current`, the seal stored
    /// now, is given when a v1 device moves to v2: the core refuses to seal v2 over a seal with a passkey (a drive opened
    /// from v1 does not hold its keys), and seals over a v2 seal (the v1 state comes first). A passphrase change uses
    /// `resealDevice`, which seals over no seal it does not hold.
    #[wasm_bindgen(js_name = sealDevice)]
    pub fn seal_device(&mut self, passphrase: &str, current: Option<String>) -> Result<String, JsError> {
        let seal = match stored(current) {
            Some(c) if c.v == 3 => {
                let s = js(self.d.reseal_device(Some(&c), passphrase, KdfParams::DEFAULT))?;
                js(self.d.adopt_seal(&s))?; // kept at once, as seal_device does
                s
            }
            _ => js(self.d.seal_device(passphrase, KdfParams::DEFAULT))?,
        };
        Ok(json(&seal))
    }
    /// A passphrase change: seals this device again under `passphrase` over `current`, the seal stored now; a device with
    /// a passkey keeps its passkeys (v3; core `reseal_device`). Returns the seal to store; `adoptSeal` once it is stored,
    /// so a seal the browser did not keep leaves this engine on the stored one. A stored seal it cannot read is refused
    /// as one it does not hold (another version of the app may have written it); none stored is sealed over.
    #[wasm_bindgen(js_name = resealDevice)]
    pub fn reseal_device(&mut self, passphrase: &str, current: Option<String>) -> Result<String, JsError> {
        let current = match opt(current) {
            Some(c) => Some(serde_json::from_str::<DeviceSeal>(&c).map_err(|_| JsError::new(core::drive::NOT_OWN_SEAL))?),
            None => None,
        };
        Ok(json(&js(self.d.reseal_device(current.as_ref(), passphrase, KdfParams::DEFAULT))?))
    }
    /// P (32 bytes), the passphrase share, once known in this session: for a tap record. Copied from its own memory
    /// straight into a JS array; the page zeroes it right after.
    #[wasm_bindgen(js_name = passShare)]
    pub fn pass_share(&self) -> Option<js_sys::Uint8Array> {
        self.d.pass_share().map(|p| js_sys::Uint8Array::from(&p.0[..]))
    }
    /// Checks `passphrase` against this device and keeps P (a device with a passkey opened with D alone, before "Open with
    /// a tap" is turned on).
    #[wasm_bindgen(js_name = learnPassShare)]
    pub fn learn_pass_share(&mut self, seal_json: &str, passphrase: &str) -> Result<(), JsError> {
        js(self.d.learn_pass_share(&seal_of(seal_json)?, passphrase))
    }
    /// Before the first passkey is added or the last one removed: checks `passphrase` against the stored seal and
    /// stretches it again under a new salt for the seal that follows (core `prepare_reseal`).
    #[wasm_bindgen(js_name = prepareReseal)]
    pub fn prepare_reseal(&mut self, seal_json: &str, passphrase: &str) -> Result<(), JsError> {
        js(self.d.prepare_reseal(&seal_of(seal_json)?, passphrase))
    }
    /// Adds a passkey to the stored seal `seal_json`: its relying party id, credential id, PRF input `salt` (32 bytes)
    /// and the PRF output `prf` both taps agreed on (zeroed first thing). The first one needs `prepareReseal` before
    /// ("passphrase needed"). Returns the seal to store (v3); `adoptSeal` once it is stored.
    #[wasm_bindgen(js_name = addPasskeySlot)]
    pub fn add_passkey_slot(&mut self, seal_json: &str, rp_id: &str, credential_id: &[u8], salt: &[u8], prf: &mut [u8], added: f64) -> Result<String, JsError> {
        let prf = prf_of(prf)?;
        let salt: [u8; 32] = salt.try_into().map_err(|_| JsError::new("a passkey salt is 32 bytes"))?;
        let added = if added.is_finite() && added >= 0.0 && added <= MAX_SAFE_INTEGER { added as u64 } else { 0 };
        Ok(json(&js(self.d.add_passkey(&seal_of(seal_json)?, rp_id, credential_id, &salt, &prf, added))?))
    }
    /// Removes a passkey from the stored seal. Fails with "passphrase needed" for the last one unless `prepareReseal` came
    /// first. Returns the seal to store (v2 after the last one); `adoptSeal` once it is stored.
    #[wasm_bindgen(js_name = removePasskeySlot)]
    pub fn remove_passkey_slot(&mut self, seal_json: &str, credential_id: &[u8]) -> Result<String, JsError> {
        Ok(json(&js(self.d.remove_passkey(&seal_of(seal_json)?, credential_id))?))
    }
    /// The seal `addPasskeySlot`, `removePasskeySlot` or `resealDevice` returned is stored: this engine takes on its keys
    /// now, not before.
    #[wasm_bindgen(js_name = adoptSeal)]
    pub fn adopt_seal(&mut self, seal_json: &str) -> Result<(), JsError> {
        js(self.d.adopt_seal(&seal_of(seal_json)?))
    }
    /// D (32 bytes), once this engine was opened or sealed with device seal v2, for the page to wrap under its
    /// non-extractable key. The page zeroes the array right after. Copied from the key's own memory (zeroed when the
    /// engine is freed) straight into a JS array: no Rust copy is made, so none is left in freed memory.
    #[wasm_bindgen(js_name = deviceKey)]
    pub fn device_key(&self) -> Option<js_sys::Uint8Array> {
        self.d.device_key().map(|k| js_sys::Uint8Array::from(&k.0[..]))
    }
    #[wasm_bindgen(js_name = accountId)]
    pub fn account_id(&self) -> String {
        self.d.account_id()
    }
    #[wasm_bindgen(js_name = devicePub)]
    pub fn device_pub(&self) -> String {
        self.d.device_pub()
    }
    #[wasm_bindgen(js_name = secretKey)]
    pub fn secret_key(&self) -> String {
        self.d.secret_key_display()
    }
    #[wasm_bindgen(js_name = recoveryToken)]
    pub fn recovery_token(&self) -> String {
        self.d.recovery_token()
    }
    /// totp_key (hex), sent with each authenticator code (core `totp`): a JS string made from memory that is wiped here.
    #[wasm_bindgen(js_name = totpKey)]
    pub fn totp_key(&self) -> JsValue {
        JsValue::from_str(&self.d.totp_key())
    }

    /// Passphrase change (Evolve account spec 4.6): seals the keyring the node holds again under `new_passphrase`.
    /// `sealed_keyring_json` and `current_version` are what `GET /v1/accounts/:aid/keyring` sent (body and
    /// `x-evd-keyring-version`). Fails unless `old_passphrase` opens it and it is this device's keyring. Returns the
    /// body for `PUT /v1/accounts/:aid/keyring`: `{version, sealed_keyring}` with `current_version + 1`.
    /// `current_version` must be a whole number from 0 to 2^53 - 2, so the result is exact in JavaScript.
    #[wasm_bindgen(js_name = changePassphrase)]
    pub fn change_passphrase(&self, sealed_keyring_json: &str, current_version: f64, old_passphrase: &str, new_passphrase: &str) -> Result<String, JsError> {
        let sealed: Sealed = serde_json::from_str(sealed_keyring_json).map_err(|_| JsError::new("unreadable keyring"))?;
        if !keyring_version_ok(current_version) {
            return Err(JsError::new("keyring version out of range"));
        }
        Ok(json(&js(self.d.change_passphrase(&sealed, current_version as u64, old_passphrase, new_passphrase, KdfParams::DEFAULT))?))
    }

    /// Whether `passphrase` opens the keyring the node holds and it is this device's keyring, as `changePassphrase`
    /// checks: true when an earlier change reached the node but its answer was lost. The cheap seal it also makes is
    /// dropped. A passphrase under 8 characters gives false even if it opens (the core refuses to seal under one);
    /// the page checks the length before it gets here.
    #[wasm_bindgen(js_name = keyringOpensWith)]
    pub fn keyring_opens_with(&self, sealed_keyring_json: &str, passphrase: &str) -> bool {
        let Ok(sealed) = serde_json::from_str::<Sealed>(sealed_keyring_json) else { return false };
        self.d.change_passphrase(&sealed, 0, passphrase, passphrase, KdfParams::FAST).is_ok()
    }

    /// Request signature headers as JSON: `{account, device, time, sig}`.
    pub fn sign(&self, method: &str, path: &str, body: &[u8], time_secs: f64) -> String {
        let a = self.d.sign(method, path, body, time_secs as u64);
        json(&serde_json::json!({ "account": a.account, "device": a.device, "time": a.time.to_string(), "sig": a.sig }))
    }

    // ---- device labels (inside the encrypted drive; the node never sees them) ----
    #[wasm_bindgen(js_name = setDeviceLabel)]
    pub fn set_device_label(&self, label: &str) -> Result<(), JsError> {
        js(self.d.set_device_label(label))
    }
    #[wasm_bindgen(js_name = forgetDeviceLabel)]
    pub fn forget_device_label(&self, device_pub: &str) -> Result<(), JsError> {
        js(self.d.forget_device_label(device_pub))
    }
    /// JSON object: device key -> label.
    #[wasm_bindgen(js_name = deviceLabels)]
    pub fn device_labels(&self) -> String {
        json(&self.d.device_labels())
    }

    // ---- tree ----
    pub fn list(&self, parent: Option<String>) -> Result<String, JsError> {
        Ok(json(&js(self.d.list(opt(parent).as_deref()))?))
    }
    pub fn get(&self, id: &str) -> Result<String, JsError> {
        Ok(json(&js(self.d.get(id))?))
    }
    pub fn mkdir(&self, parent: Option<String>, name: &str) -> Result<String, JsError> {
        js(self.d.mkdir(opt(parent).as_deref(), name))
    }
    pub fn rename(&self, id: &str, name: &str) -> Result<(), JsError> {
        js(self.d.rename(id, name))
    }
    #[wasm_bindgen(js_name = move)]
    pub fn mv(&self, id: &str, parent: Option<String>) -> Result<(), JsError> {
        js(self.d.mv(id, opt(parent).as_deref()))
    }
    pub fn remove(&self, id: &str) -> Result<(), JsError> {
        js(self.d.delete(id))
    }

    // ---- files ----
    #[wasm_bindgen(js_name = openFile)]
    pub fn open_file(&self, manifest_id: &str, manifest_ct: &[u8]) -> Result<Download, JsError> {
        Ok(Download { r: js(core::FileReader::open(self.d.read_key(), manifest_id, manifest_ct))? })
    }

    // ---- sync ----
    #[wasm_bindgen(js_name = pendingBlobIds)]
    pub fn pending_blob_ids(&self) -> Vec<String> {
        self.d.pending_blob_ids()
    }
    #[wasm_bindgen(js_name = pendingBlob)]
    pub fn pending_blob(&self, id: &str) -> Option<Vec<u8>> {
        self.d.pending_blob(id).cloned()
    }
    #[wasm_bindgen(js_name = ackBlob)]
    pub fn ack_blob(&mut self, id: &str) {
        self.d.ack_blob(id)
    }
    #[wasm_bindgen(js_name = prepareUpdate)]
    pub fn prepare_update(&mut self) -> Result<Option<Vec<u8>>, JsError> {
        js(self.d.prepare_update())
    }
    #[wasm_bindgen(js_name = ackUpdate)]
    pub fn ack_update(&mut self) {
        self.d.ack_update()
    }
    #[wasm_bindgen(js_name = applyUpdate)]
    pub fn apply_update(&mut self, ct: &[u8]) -> Result<(), JsError> {
        js(self.d.apply_update(ct))
    }
    pub fn cursor(&self) -> f64 {
        self.d.cursor as f64
    }
    /// True while something made here has not reached the node (or this browser's store) yet.
    #[wasm_bindgen(js_name = hasUnsent)]
    pub fn has_unsent(&mut self) -> bool {
        self.d.has_unsent()
    }
    /// The working state with what is not yet sent, sealed under a subkey of the drive key (see core `export_cache`):
    /// kept in IndexedDB `evd-pending` when Drive locks with "stay signed in" on.
    #[wasm_bindgen(js_name = exportCache)]
    pub fn export_cache(&self) -> Result<Vec<u8>, JsError> {
        js(self.d.export_cache())
    }
    /// Loads what `exportCache` made into an engine that was just opened, before its first sync.
    #[wasm_bindgen(js_name = restoreCache)]
    pub fn restore_cache(&mut self, data: &[u8]) -> Result<(), JsError> {
        js(self.d.restore_cache(data))
    }
    #[wasm_bindgen(js_name = setCursor)]
    pub fn set_cursor(&mut self, c: f64) {
        self.d.cursor = c as u64;
    }

    // ---- spreadsheets (see core/src/sheet.rs). Cell positions are zero based. ----
    #[wasm_bindgen(js_name = newSheet)]
    pub fn new_sheet(&mut self, parent: Option<String>, name: &str) -> Result<String, JsError> {
        js(self.d.new_sheet(opt(parent).as_deref(), name))
    }
    #[wasm_bindgen(js_name = prepareSheetUpdate)]
    pub fn prepare_sheet_update(&mut self) -> Result<Option<Vec<u8>>, JsError> {
        js(self.d.prepare_sheet_update())
    }
    #[wasm_bindgen(js_name = ackSheetUpdate)]
    pub fn ack_sheet_update(&mut self) {
        self.d.ack_sheet_update()
    }
    /// True once if the sheet changed through an update from another device.
    #[wasm_bindgen(js_name = sheetChanged)]
    pub fn sheet_changed(&mut self, id: &str) -> bool {
        self.d.sheet(id).map(|s| s.take_changed()).unwrap_or(false)
    }
    #[wasm_bindgen(js_name = sheetTabs)]
    pub fn sheet_tabs(&mut self, id: &str) -> Result<String, JsError> {
        Ok(json(&js(self.d.sheet(id))?.tabs()))
    }
    #[wasm_bindgen(js_name = sheetTabSize)]
    pub fn sheet_tab_size(&mut self, id: &str, tab: &str) -> Result<String, JsError> {
        Ok(json(&js(js(self.d.sheet(id))?.tab_size(tab))?))
    }
    /// Cells of a window as JSON rows of `{d, i, f, k}`: shown text, input, format, kind.
    #[wasm_bindgen(js_name = sheetView)]
    pub fn sheet_view(&mut self, id: &str, tab: &str, r0: u32, r1: u32, c0: u32, c1: u32) -> Result<String, JsError> {
        Ok(json(&js(js(self.d.sheet(id))?.view(tab, r0 as usize, r1 as usize, c0 as usize, c1 as usize))?))
    }
    #[wasm_bindgen(js_name = sheetSet)]
    pub fn sheet_set(&mut self, id: &str, tab: &str, row: u32, col: u32, text: &str) -> Result<(), JsError> {
        js(js(self.d.sheet(id))?.set_cell(tab, row as usize, col as usize, text))
    }
    /// Pastes a block at (row, col): JSON from `sheetCopyBlock` (plus `"f": true`), from the page's HTML parser, or
    /// `{"tsv": text}`. `mode`: all, values or formats. Returns `{rows, cols}` pasted. One undo step.
    #[wasm_bindgen(js_name = sheetPasteBlock)]
    #[allow(clippy::too_many_arguments)]
    pub fn sheet_paste_block(&mut self, id: &str, tab: &str, row: u32, col: u32, block: &str, mode: &str, transpose: bool) -> Result<String, JsError> {
        let (rows, cols) = js(js(self.d.sheet(id))?.paste_block(tab, row as usize, col as usize, block, mode, transpose))?;
        Ok(json(&serde_json::json!({ "rows": rows, "cols": cols })))
    }
    /// A range with inputs, values and formats as JSON, for the clipboard.
    #[wasm_bindgen(js_name = sheetCopyBlock)]
    pub fn sheet_copy_block(&mut self, id: &str, tab: &str, r0: u32, c0: u32, r1: u32, c1: u32) -> Result<String, JsError> {
        js(js(self.d.sheet(id))?.copy_block(tab, r0 as usize, c0 as usize, r1 as usize, c1 as usize))
    }
    /// Moves a range so its top left is (row, col), as cut and paste does.
    #[wasm_bindgen(js_name = sheetMoveBlock)]
    #[allow(clippy::too_many_arguments)]
    pub fn sheet_move_block(&mut self, id: &str, tab: &str, r0: u32, c0: u32, r1: u32, c1: u32, row: u32, col: u32) -> Result<(), JsError> {
        js(js(self.d.sheet(id))?.move_block(tab, r0 as usize, c0 as usize, r1 as usize, c1 as usize, row as usize, col as usize))
    }
    /// The fill handle: extends r0..=r1 x c0..=c1 to t_r0..=t_r1 x t_c0..=t_c1.
    #[wasm_bindgen(js_name = sheetFillTo)]
    #[allow(clippy::too_many_arguments)]
    pub fn sheet_fill_to(&mut self, id: &str, tab: &str, r0: u32, c0: u32, r1: u32, c1: u32, t_r0: u32, t_c0: u32, t_r1: u32, t_c1: u32) -> Result<(), JsError> {
        let u = |x: u32| x as usize;
        js(js(self.d.sheet(id))?.fill_to(tab, [u(r0), u(c0), u(r1), u(c1)], [u(t_r0), u(t_c0), u(t_r1), u(t_c1)]))
    }
    /// Moves `n` rows or columns (`axis` "row" or "col") from `at` so they start at `to`.
    #[wasm_bindgen(js_name = sheetMoveLines)]
    pub fn sheet_move_lines(&mut self, id: &str, tab: &str, axis: &str, at: u32, n: u32, to: u32) -> Result<(), JsError> {
        let axis = js(core::sheet::Axis::parse(axis))?;
        js(js(self.d.sheet(id))?.move_lines(tab, axis, at as usize, n as usize, to as usize))
    }
    /// The conditional formatting rules of a tab as JSON, in order.
    #[wasm_bindgen(js_name = sheetCondRules)]
    pub fn sheet_cond_rules(&mut self, id: &str, tab: &str) -> Result<String, JsError> {
        Ok(json(&js(js(self.d.sheet(id))?.cond_rules(tab))?))
    }
    /// Adds (empty `id`) or replaces a conditional formatting rule. Returns its id.
    #[wasm_bindgen(js_name = sheetCondSet)]
    pub fn sheet_cond_set(&mut self, id: &str, tab: &str, rule: &str) -> Result<String, JsError> {
        js(js(self.d.sheet(id))?.cond_set(tab, rule))
    }
    #[wasm_bindgen(js_name = sheetCondDelete)]
    pub fn sheet_cond_delete(&mut self, id: &str, tab: &str, rule: &str) -> Result<(), JsError> {
        js(js(self.d.sheet(id))?.cond_delete(tab, rule))
    }
    /// Leaves conditional formatting out (`true`, the page's safe mode for a sheet that did not finish opening) or
    /// puts it back.
    #[wasm_bindgen(js_name = sheetRulesOff)]
    pub fn sheet_rules_off(&mut self, id: &str, off: bool) -> Result<(), JsError> {
        js(self.d.sheet(id)).map(|s| s.set_rules_off(off))
    }
    #[wasm_bindgen(js_name = sheetCondMove)]
    pub fn sheet_cond_move(&mut self, id: &str, tab: &str, rule: &str, up: bool) -> Result<(), JsError> {
        js(js(self.d.sheet(id))?.cond_move(tab, rule, up))
    }
    #[wasm_bindgen(js_name = sheetCopy)]
    pub fn sheet_copy(&mut self, id: &str, tab: &str, r0: u32, c0: u32, r1: u32, c1: u32) -> Result<String, JsError> {
        js(js(self.d.sheet(id))?.copy_text(tab, r0 as usize, c0 as usize, r1 as usize, c1 as usize))
    }
    #[wasm_bindgen(js_name = sheetClear)]
    pub fn sheet_clear(&mut self, id: &str, tab: &str, r0: u32, c0: u32, r1: u32, c1: u32) -> Result<(), JsError> {
        js(js(self.d.sheet(id))?.clear_range(tab, r0 as usize, c0 as usize, r1 as usize, c1 as usize))
    }
    #[wasm_bindgen(js_name = sheetFormat)]
    pub fn sheet_format(&mut self, id: &str, tab: &str, r0: u32, c0: u32, r1: u32, c1: u32, op: &str) -> Result<(), JsError> {
        js(js(self.d.sheet(id))?.format_range(tab, r0 as usize, c0 as usize, r1 as usize, c1 as usize, op))
    }
    #[wasm_bindgen(js_name = sheetFill)]
    pub fn sheet_fill(&mut self, id: &str, tab: &str, r0: u32, c0: u32, r1: u32, c1: u32, down: bool) -> Result<(), JsError> {
        js(js(self.d.sheet(id))?.fill(tab, r0 as usize, c0 as usize, r1 as usize, c1 as usize, down))
    }
    /// `axis` is "row" or "col".
    #[wasm_bindgen(js_name = sheetInsert)]
    pub fn sheet_insert(&mut self, id: &str, tab: &str, axis: &str, at: u32, n: u32) -> Result<(), JsError> {
        let axis = js(core::sheet::Axis::parse(axis))?;
        js(js(self.d.sheet(id))?.insert_lines(tab, axis, at as usize, n as usize))
    }
    #[wasm_bindgen(js_name = sheetDelete)]
    pub fn sheet_delete(&mut self, id: &str, tab: &str, axis: &str, at: u32, n: u32) -> Result<(), JsError> {
        let axis = js(core::sheet::Axis::parse(axis))?;
        js(js(self.d.sheet(id))?.delete_lines(tab, axis, at as usize, n as usize))
    }
    #[wasm_bindgen(js_name = sheetEnsureSize)]
    pub fn sheet_ensure_size(&mut self, id: &str, tab: &str, rows: u32, cols: u32) -> Result<(), JsError> {
        js(js(self.d.sheet(id))?.ensure_size(tab, rows as usize, cols as usize))
    }
    #[wasm_bindgen(js_name = sheetColWidth)]
    pub fn sheet_col_width(&mut self, id: &str, tab: &str, col: u32, width: f64) -> Result<(), JsError> {
        js(js(self.d.sheet(id))?.set_col_width(tab, col as usize, width))
    }
    /// `mode`: all, h, v or unmerge.
    #[wasm_bindgen(js_name = sheetMerge)]
    pub fn sheet_merge(&mut self, id: &str, tab: &str, r0: u32, c0: u32, r1: u32, c1: u32, mode: &str) -> Result<(), JsError> {
        js(js(self.d.sheet(id))?.merge(tab, r0 as usize, c0 as usize, r1 as usize, c1 as usize, mode))
    }
    #[wasm_bindgen(js_name = sheetHide)]
    pub fn sheet_hide(&mut self, id: &str, tab: &str, axis: &str, at: u32, n: u32, hidden: bool) -> Result<(), JsError> {
        let axis = js(core::sheet::Axis::parse(axis))?;
        js(js(self.d.sheet(id))?.set_hidden(tab, axis, at as usize, n as usize, hidden))
    }
    /// Zero or less goes back to the standard height.
    #[wasm_bindgen(js_name = sheetRowHeight)]
    pub fn sheet_row_height(&mut self, id: &str, tab: &str, row: u32, height: f64) -> Result<(), JsError> {
        js(js(self.d.sheet(id))?.set_row_height(tab, row as usize, height))
    }
    #[wasm_bindgen(js_name = sheetFreeze)]
    pub fn sheet_freeze(&mut self, id: &str, tab: &str, rows: u32, cols: u32) -> Result<(), JsError> {
        js(js(self.d.sheet(id))?.set_freeze(tab, rows as usize, cols as usize))
    }
    #[wasm_bindgen(js_name = sheetGridlines)]
    pub fn sheet_gridlines(&mut self, id: &str, tab: &str, show: bool) -> Result<(), JsError> {
        js(js(self.d.sheet(id))?.set_gridlines(tab, show))
    }
    /// The formats of a range as JSON, for the paint format brush.
    #[wasm_bindgen(js_name = sheetCopyFormat)]
    pub fn sheet_copy_format(&mut self, id: &str, tab: &str, r0: u32, c0: u32, r1: u32, c1: u32) -> Result<String, JsError> {
        js(js(self.d.sheet(id))?.copy_format(tab, r0 as usize, c0 as usize, r1 as usize, c1 as usize))
    }
    #[wasm_bindgen(js_name = sheetPasteFormat)]
    pub fn sheet_paste_format(&mut self, id: &str, tab: &str, r0: u32, c0: u32, r1: u32, c1: u32, json: &str) -> Result<(), JsError> {
        js(js(self.d.sheet(id))?.paste_format(tab, r0 as usize, c0 as usize, r1 as usize, c1 as usize, json))
    }
    #[wasm_bindgen(js_name = sheetAddTab)]
    pub fn sheet_add_tab(&mut self, id: &str, name: &str) -> Result<String, JsError> {
        js(js(self.d.sheet(id))?.add_tab(name))
    }
    #[wasm_bindgen(js_name = sheetRenameTab)]
    pub fn sheet_rename_tab(&mut self, id: &str, tab: &str, name: &str) -> Result<(), JsError> {
        js(js(self.d.sheet(id))?.rename_tab(tab, name))
    }
    #[wasm_bindgen(js_name = sheetDeleteTab)]
    pub fn sheet_delete_tab(&mut self, id: &str, tab: &str) -> Result<(), JsError> {
        js(js(self.d.sheet(id))?.delete_tab(tab))
    }
    #[wasm_bindgen(js_name = sheetUndo)]
    pub fn sheet_undo(&mut self, id: &str) -> Result<bool, JsError> {
        js(js(self.d.sheet(id))?.undo())
    }
    #[wasm_bindgen(js_name = sheetRedo)]
    pub fn sheet_redo(&mut self, id: &str) -> Result<bool, JsError> {
        js(js(self.d.sheet(id))?.redo())
    }
    /// `[canUndo, canRedo]`
    #[wasm_bindgen(js_name = sheetUndoState)]
    pub fn sheet_undo_state(&mut self, id: &str) -> Result<String, JsError> {
        let s = js(self.d.sheet(id))?;
        Ok(json(&[s.can_undo(), s.can_redo()]))
    }
    // ---- data tools: sort, filter, find and replace (core/src/sheet/data.rs) ----
    #[wasm_bindgen(js_name = sheetSort)]
    pub fn sheet_sort(&mut self, id: &str, tab: &str, r0: u32, c0: u32, r1: u32, c1: u32, key: u32, asc: bool, header: bool) -> Result<u32, JsError> {
        let n = js(js(self.d.sheet(id))?.sort_range(tab, r0 as usize, c0 as usize, r1 as usize, c1 as usize, key as usize, asc, header))?;
        Ok(n as u32)
    }
    /// `[first row, first column, last row, last column]` of the block of data around a cell.
    #[wasm_bindgen(js_name = sheetRegion)]
    pub fn sheet_region(&mut self, id: &str, tab: &str, row: u32, col: u32) -> Result<String, JsError> {
        let (a, b, c, d) = js(js(self.d.sheet(id))?.data_region(tab, row as usize, col as usize))?;
        Ok(json(&[a, b, c, d]))
    }
    #[wasm_bindgen(js_name = sheetFilterSet)]
    pub fn sheet_filter_set(&mut self, id: &str, tab: &str, header: u32, c0: u32, c1: u32) -> Result<(), JsError> {
        js(js(self.d.sheet(id))?.set_filter(tab, header as usize, c0 as usize, c1 as usize))
    }
    #[wasm_bindgen(js_name = sheetFilterClear)]
    pub fn sheet_filter_clear(&mut self, id: &str, tab: &str) -> Result<(), JsError> {
        js(js(self.d.sheet(id))?.clear_filter(tab))
    }
    #[wasm_bindgen(js_name = sheetFilterCondition)]
    pub fn sheet_filter_condition(&mut self, id: &str, tab: &str, col: u32, cond: &str) -> Result<(), JsError> {
        js(js(self.d.sheet(id))?.set_filter_condition(tab, col as usize, cond))
    }
    /// The filter `{range: [header, first col, last col], conds: [[col, condition]]}` or `null`.
    #[wasm_bindgen(js_name = sheetFilterInfo)]
    pub fn sheet_filter_info(&mut self, id: &str, tab: &str) -> Result<String, JsError> {
        Ok(json(&js(js(self.d.sheet(id))?.filter_info(tab))?))
    }
    /// `[[value, count], ...]` and whether there were more distinct values than are listed.
    #[wasm_bindgen(js_name = sheetFilterValues)]
    pub fn sheet_filter_values(&mut self, id: &str, tab: &str, col: u32) -> Result<String, JsError> {
        Ok(json(&js(js(self.d.sheet(id))?.filter_values(tab, col as usize))?))
    }
    /// Matches as `{hits: [{tab, r, c}], more}`. `tab` empty: every tab. `opts` is JSON `{case, whole, formulas}`.
    #[wasm_bindgen(js_name = sheetFind)]
    pub fn sheet_find(&mut self, id: &str, tab: &str, query: &str, opts: &str) -> Result<String, JsError> {
        let o: core::sheet::FindOpts = serde_json::from_str(opts).map_err(|_| JsError::new("bad search options"))?;
        Ok(json(&js(js(self.d.sheet(id))?.find(opt(Some(tab.to_string())).as_deref(), query, &o))?))
    }
    /// Replaces in every match, or (`at_tab` not empty) only in the cell `at_tab`, `at_row`, `at_col`.
    #[wasm_bindgen(js_name = sheetReplace)]
    pub fn sheet_replace(&mut self, id: &str, tab: &str, query: &str, with: &str, opts: &str, at_tab: &str, at_row: u32, at_col: u32) -> Result<String, JsError> {
        let o: core::sheet::FindOpts = serde_json::from_str(opts).map_err(|_| JsError::new("bad search options"))?;
        let only = (!at_tab.is_empty()).then_some((at_tab, at_row as usize, at_col as usize));
        Ok(json(&js(js(self.d.sheet(id))?.replace(opt(Some(tab.to_string())).as_deref(), query, with, &o, only))?))
    }

    /// `[rows, columns]` of the used area: one past the last cell with content.
    #[wasm_bindgen(js_name = sheetUsed)]
    pub fn sheet_used(&mut self, id: &str, tab: &str) -> Result<String, JsError> {
        let (r, c) = js(js(self.d.sheet(id))?.used(tab))?;
        Ok(json(&[r, c]))
    }

    // ---- scripts bound to a sheet (see core/src/sheet/scripts.rs; the engine itself is the separate script wasm) ----
    /// JSON `[{name, source}]`: the valid script files, by name.
    #[wasm_bindgen(js_name = sheetScripts)]
    pub fn sheet_scripts(&mut self, id: &str) -> Result<String, JsError> {
        Ok(json(&js(self.d.sheet(id))?.scripts()))
    }
    #[wasm_bindgen(js_name = sheetScriptSet)]
    pub fn sheet_script_set(&mut self, id: &str, name: &str, source: &str) -> Result<(), JsError> {
        js(js(self.d.sheet(id))?.script_set(name, source))
    }
    #[wasm_bindgen(js_name = sheetScriptDelete)]
    pub fn sheet_script_delete(&mut self, id: &str, name: &str) -> Result<(), JsError> {
        js(js(self.d.sheet(id))?.script_delete(name))
    }
    #[wasm_bindgen(js_name = sheetScriptRename)]
    pub fn sheet_script_rename(&mut self, id: &str, old: &str, new: &str) -> Result<(), JsError> {
        js(js(self.d.sheet(id))?.script_rename(old, new))
    }
    /// What a script may read: JSON of every tab's used cells (capped). `active_tab` is the tab id on screen.
    #[wasm_bindgen(js_name = sheetScriptSnapshot)]
    pub fn sheet_script_snapshot(&mut self, id: &str, active_tab: &str) -> Result<String, JsError> {
        js(js(self.d.sheet(id))?.script_snapshot(active_tab))
    }
    /// Applies a finished script run's operations as one undo step. Returns `{cells, tabs}`.
    #[wasm_bindgen(js_name = sheetApplyScript)]
    pub fn sheet_apply_script(&mut self, id: &str, ops_json: &str) -> Result<String, JsError> {
        js(js(self.d.sheet(id))?.apply_script_ops(ops_json))
    }
    #[wasm_bindgen(js_name = sheetExportCsv)]
    pub fn sheet_export_csv(&mut self, id: &str, tab: &str) -> Result<String, JsError> {
        js(js(self.d.sheet(id))?.export_csv(tab))
    }
    /// Imports CSV text into a new tab. Returns the tab id.
    #[wasm_bindgen(js_name = sheetImportCsv)]
    pub fn sheet_import_csv(&mut self, id: &str, name: &str, text: &str) -> Result<String, JsError> {
        js(js(self.d.sheet(id))?.import_csv(name, text))
    }

    /// Whether this build can read and write .xlsx files.
    #[wasm_bindgen(js_name = hasXlsx)]
    pub fn has_xlsx(&self) -> bool {
        cfg!(feature = "xlsx")
    }
    /// Imports an .xlsx file as new tabs. Returns the tab ids as JSON.
    #[cfg(feature = "xlsx")]
    #[wasm_bindgen(js_name = sheetImportXlsx)]
    pub fn sheet_import_xlsx(&mut self, id: &str, name: &str, bytes: &[u8]) -> Result<String, JsError> {
        Ok(json(&js(js(self.d.sheet(id))?.import_xlsx(bytes, name))?))
    }
    #[cfg(feature = "xlsx")]
    #[wasm_bindgen(js_name = sheetExportXlsx)]
    pub fn sheet_export_xlsx(&mut self, id: &str) -> Result<Vec<u8>, JsError> {
        js(js(self.d.sheet(id))?.export_xlsx())
    }

    /// What the last xlsx import or export left out, as a JSON array of texts (taken: the next call is empty).
    #[wasm_bindgen(js_name = sheetTakeWarnings)]
    pub fn sheet_take_warnings(&mut self, id: &str) -> Result<String, JsError> {
        Ok(json(&js(self.d.sheet(id))?.take_warnings()))
    }

    // ---- pairing, approving side ----
    /// Answers the new device's request. Seals nothing yet; call `completePairing` with its confirmation. Throws for
    /// a v2 request (`v` absent): with a code that starts with "3" because something removed the v3 fields (no
    /// choice to offer), otherwise because it is an older app (see `beginPairingOlder`).
    #[wasm_bindgen(js_name = beginPairing)]
    pub fn begin_pairing(&self, code: &str, request_json: &str) -> Result<Approval, JsError> {
        let req: core::PairRequest = serde_json::from_str(request_json)?;
        Ok(Approval { a: js(self.d.begin_pairing(code, &req))? })
    }
    /// As `beginPairing`, but also answers an older app in pairing v2 (code without the "3" mark, before 1 July
    /// 2027), without protection against future quantum computers. Only after the person was warned and chose
    /// "pair with an older app". `now_ms` is `Date.now()`.
    #[wasm_bindgen(js_name = beginPairingOlder)]
    pub fn begin_pairing_older(&self, code: &str, request_json: &str, now_ms: f64) -> Result<Approval, JsError> {
        let req: core::PairRequest = serde_json::from_str(request_json)?;
        Ok(Approval { a: js(self.d.begin_pairing_allowing_older(code, &req, now_ms as u64))? })
    }
    /// Checks the new device's confirmation and returns the grant JSON to post.
    #[wasm_bindgen(js_name = completePairing)]
    pub fn complete_pairing(&self, approval: &Approval, confirmation: &str) -> Result<String, JsError> {
        Ok(json(&js(self.d.complete_pairing(&approval.a, confirmation))?))
    }
}

#[wasm_bindgen]
impl Approval {
    #[wasm_bindgen(js_name = responseJson)]
    pub fn response_json(&self) -> String {
        json(self.a.response())
    }
}

#[wasm_bindgen]
impl Pairing {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Pairing {
        Pairing { n: core::NewDevice::begin() }
    }
    /// For an approving device with an older app: a code without the "3" mark, which also accepts a v2 answer.
    /// Only after the person was warned and chose it; throws from 1 July 2027. `now_ms` is `Date.now()`.
    #[wasm_bindgen(js_name = forOlderApp)]
    pub fn for_older_app(now_ms: f64) -> Result<Pairing, JsError> {
        Ok(Pairing { n: js(core::NewDevice::begin_allowing_older(now_ms as u64))? })
    }
    pub fn code(&self) -> String {
        self.n.code()
    }
    pub fn nameplate(&self) -> String {
        self.n.nameplate()
    }
    #[wasm_bindgen(js_name = ownerToken)]
    pub fn owner_token(&self) -> String {
        self.n.owner_token()
    }
    #[wasm_bindgen(js_name = requestJson)]
    pub fn request_json(&self) -> String {
        json(&self.n.request())
    }
    /// Checks the approver's answer. Throws if the code was wrong or anything was changed; otherwise
    /// returns the confirmation to post. A v2 answer is accepted only with a code from `forOlderApp`.
    pub fn confirm(&mut self, response_json: &str) -> Result<String, JsError> {
        let r: core::PairResponse = serde_json::from_str(response_json)?;
        js(self.n.confirm(&r))
    }
    /// Opens the grant (after `confirm`).
    pub fn accept(&mut self, grant_json: &str) -> Result<Engine, JsError> {
        let g: core::PairGrant = serde_json::from_str(grant_json)?;
        Ok(Engine { d: js(self.n.accept(&g))?, registration: None, recovered: None })
    }
}

impl Default for Pairing {
    fn default() -> Self {
        Self::new()
    }
}

#[wasm_bindgen]
impl Upload {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Upload {
        Upload { enc: Some(core::FileEncryptor::new()), size: 0.0 }
    }
    /// Encrypts one chunk (256 KiB, the last may be smaller) and queues it for upload.
    pub fn push(&mut self, engine: &mut Engine, chunk: &[u8]) -> Result<(), JsError> {
        let blob = js(self.enc.as_mut().ok_or_else(|| core::Error("upload finished".into())).and_then(|e| e.push(chunk)))?;
        self.size += chunk.len() as f64;
        engine.d.queue_blobs(vec![blob]);
        Ok(())
    }
    /// Queues the manifest and adds the file to the tree. Returns the new node id.
    pub fn finish(&mut self, engine: &mut Engine, parent: Option<String>, name: &str, mtime_ms: f64) -> Result<String, JsError> {
        let enc = self.enc.take().ok_or_else(|| JsError::new("upload finished"))?;
        let (mb, _) = js(enc.finish(engine.d.read_key()))?;
        let mid = mb.id.clone();
        engine.d.queue_blobs(vec![mb]);
        js(engine.d.add_file(opt(parent).as_deref(), name, self.size as u64, mtime_ms as i64, &mid))
    }
}

impl Default for Upload {
    fn default() -> Self {
        Self::new()
    }
}

#[wasm_bindgen]
impl Download {
    pub fn size(&self) -> f64 {
        self.r.manifest.size as f64
    }
    #[wasm_bindgen(js_name = chunkIds)]
    pub fn chunk_ids(&self) -> Vec<String> {
        self.r.manifest.chunks.clone()
    }
    #[wasm_bindgen(js_name = decryptChunk)]
    pub fn decrypt_chunk(&self, index: u32, ct: &[u8]) -> Result<Vec<u8>, JsError> {
        js(self.r.decrypt_chunk(index as usize, ct))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyring_versions_from_javascript_are_whole_and_exact() {
        for v in [0.0, -0.0, 1.0, 4096.0, MAX_SAFE_INTEGER - 1.0] {
            assert!(keyring_version_ok(v), "{v}");
        }
        for v in [-1.0, 0.5, 1.0 + f64::EPSILON * 4.0, MAX_SAFE_INTEGER, MAX_SAFE_INTEGER + 1.0, 1e300, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(!keyring_version_ok(v), "{v}");
        }
    }
}
