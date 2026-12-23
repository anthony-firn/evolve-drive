//! Pairing a new device with a password-authenticated key exchange (SPAKE2), magic-wormhole style, and a hybrid
//! (X25519 + ML-KEM-1024) key for the grant. Protocol v3; docs/DESIGN.md "Pairing a new device" has the full write-up.
//!
//! The new device shows a code `NNNN-PPPP-PPPP`: a 4-character public nameplate that selects a slot
//! on the node, and an 8-character secret password. The node only ever sees the nameplate and
//! SPAKE2 messages, so it can neither compute the key nor test guesses offline.
//!
//! 1. New device: posts `{msg_a, sign_pub, box_pub, v: 3, kem_pub}` to the slot; `kem_pub` is a fresh ML-KEM-1024
//!    encapsulation key made for this attempt only.
//! 2. Approver (types the code): computes `msg_b` and the key `K`, posts `{msg_b, account, device, v: 3, mac_b}`
//!    where `mac_b` covers the whole transcript: the version, both SPAKE2 messages and all of the new device's
//!    public keys, ML-KEM included.
//! 3. New device: checks `mac_b` (fails closed if the code is wrong or anything was altered), then
//!    posts `mac_new`, the same MAC under a different label.
//! 4. Approver: checks `mac_new`. Only now does it encapsulate to the confirmed ML-KEM key, agree an X25519 secret
//!    with the confirmed box key, and seal the keyring and Secret Key under
//!    `HKDF-SHA-256(K || X25519 secret || ML-KEM secret, transcript hash)`. The node registers the new device only
//!    when the grant arrives.
//!
//! A failed confirmation burns the slot, so one attempt at the code costs one online try.
//!
//! The version is also in the code: every v3 code starts with `V3_MARK`, and a device holding such a code refuses v2
//! outright, so a node that strips the v3 fields gets an error, not a downgrade. v2 (no ML-KEM: the grant key comes
//! from `K` and X25519 only) is still spoken until `V2_SUNSET_MS`, only with an unmarked code and only after the
//! person chose "pair with an older app": on the new device before the code is made (`begin_allowing_older`), on
//! the approver after a warning (`begin_pairing_allowing_older`). The version is in every transcript and label.

use crate::crypto::{base32, derive, group, normalize_code, open, random, seal};
use crate::drive::Drive;
use crate::error::{err, Error, Result};
use crate::keys::*;
use hkdf::Hkdf;
use libcrux_ml_kem::mlkem1024::{self, MlKem1024Ciphertext, MlKem1024KeyPair, MlKem1024PublicKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use x25519_dalek::{PublicKey as BoxPublic, StaticSecret};
use zeroize::Zeroizing;

/// Bumped from v2 (SPAKE2 + X25519 only), which was bumped from v1 (comparison-code pairing).
pub const PROTOCOL: &str = "evolve-drive/pair/v3";
/// Spoken only when the person chose "pair with an older app".
pub const PROTOCOL_V2: &str = "evolve-drive/pair/v2";
pub const VERSION: u32 = 3;
pub const NAMEPLATE_LEN: usize = 4;
pub const PASSWORD_LEN: usize = 8;
/// ML-KEM-1024 (FIPS 203) encapsulation key and ciphertext sizes in bytes.
pub const KEM_PUBLIC_LEN: usize = 1568;
pub const KEM_CIPHERTEXT_LEN: usize = 1568;

/// The first character of every v3 code. The version is in the code the person types, so a node cannot hide it: a
/// device holding a code that starts with it refuses v2 outright. The nameplate is public, so no password entropy is
/// lost; an older app's random code starts with it once in 32 (see `DOWNGRADED`).
pub const V3_MARK: char = '3';
/// Pairing with older apps (v2) ends after 30 June 2027: refused from 1 July 2027 00:00 UTC (Unix milliseconds).
pub const V2_SUNSET_MS: u64 = 1_814_400_000_000;

/// A v2 request with a code that has no v3 mark (an app from before v3). The approving app may warn and offer
/// `begin_pairing_allowing_older`.
pub const OLDER_APP: &str = "the other device uses an older Evolve Drive app (pairing v2). Pairing with it hands over your keys under encryption that a future quantum computer could break, so anyone who records it, the node included, might open your whole drive later. Update that app and start again; pair with the older app only if you cannot";
/// A v2 message although the code carries the v3 mark: something on the way removed the v3 fields. Never offered as
/// a choice. (An older app's code starts with the mark once in 32; it then gets "cancelled" and a new code works.)
pub const DOWNGRADED: &str = "this code was made for post-quantum pairing (v3), but the other side's message arrived without it: most likely the node in between removed it, or the node is older. Nothing was shared. Update the node, or use one you trust, and start again";
pub const V2_ENDED: &str = "pairing with older Evolve Drive apps (v2) ended on 30 June 2027; update the other app";
pub const NEWER_APP: &str = "the other device uses a newer Evolve Drive app; update this one";

/// Whether a code (or its nameplate) carries the v3 mark.
pub fn marked(code: &str) -> bool {
    normalize_code(code).starts_with(V3_MARK)
}

/// Whether v2 may still be spoken at `now_ms` (Unix milliseconds).
pub fn v2_allowed(now_ms: u64) -> bool {
    now_ms < V2_SUNSET_MS
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PairRequest {
    /// SPAKE2 message of the new device (hex).
    pub msg: String,
    pub sign_pub: String,
    pub box_pub: String,
    /// Protocol version: 3. Absent in a request from an app before v3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v: Option<u32>,
    /// v3: the new device's ML-KEM-1024 encapsulation key for this attempt (hex).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kem_pub: Option<String>,
}

/// The approver's answer: its SPAKE2 message and the key confirmation.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PairResponse {
    pub msg: String,
    pub account_id: String,
    pub approver_device_pub: String,
    pub mac: String,
    /// Protocol version: 3. Absent in an answer from an app before v3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PairGrant {
    pub account_id: String,
    pub approver_device_pub: String,
    pub eph_pub: String,
    pub sealed: String,
    /// Certificate (by the account key) for the new device's signing key.
    pub cert: String,
    /// Protocol version: 3. Absent in a v2 grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v: Option<u32>,
    /// v3: the ML-KEM-1024 ciphertext to the new device's `kem_pub` (hex).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kem_ct: Option<String>,
}

impl PairRequest {
    /// 3, or 2 for a request from an app before v3. Errors for a newer or a malformed version.
    pub fn version(&self) -> Result<u32> {
        match (self.v, self.kem_pub.is_some()) {
            (None, false) => Ok(2),
            (Some(3), true) => Ok(3),
            (Some(v), _) if v > VERSION => err(NEWER_APP),
            _ => err("bad pairing request"),
        }
    }
}

impl PairResponse {
    /// 3, or 2 for an answer from an app before v3. Errors for a newer or a malformed version.
    pub fn version(&self) -> Result<u32> {
        match self.v {
            None => Ok(2),
            Some(3) => Ok(3),
            Some(v) if v > VERSION => err(NEWER_APP),
            Some(_) => err("bad pairing response"),
        }
    }
}

/// What differs between the two spoken versions: the transcript's first field and every label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Version {
    V2,
    V3,
}

impl Version {
    fn of(n: u32) -> Version {
        if n == 3 { Version::V3 } else { Version::V2 }
    }
    fn protocol(self) -> &'static str {
        match self {
            Version::V2 => PROTOCOL_V2,
            Version::V3 => PROTOCOL,
        }
    }
    fn key_label(self) -> &'static str {
        match self {
            Version::V2 => "evolve-drive v2 pairing key",
            Version::V3 => "evolve-drive v3 pairing key",
        }
    }
    fn approver_label(self) -> &'static str {
        match self {
            Version::V2 => "evolve-drive v2 pairing confirm: existing device",
            Version::V3 => "evolve-drive v3 pairing confirm: existing device",
        }
    }
    fn new_label(self) -> &'static str {
        match self {
            Version::V2 => "evolve-drive v2 pairing confirm: new device",
            Version::V3 => "evolve-drive v3 pairing confirm: new device",
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Package {
    keyring: Keyring,
    secret_key: String,
}

fn hex32(s: &str) -> Result<[u8; 32]> {
    hex::decode(s).ok().and_then(|v| v.try_into().ok()).ok_or_else(|| Error("bad key".into()))
}

/// An ML-KEM-1024 encapsulation key from hex that passes the FIPS 203 encapsulation key check.
fn kem_public(s: Option<&str>) -> Result<MlKem1024PublicKey> {
    let bytes: [u8; KEM_PUBLIC_LEN] = s.and_then(|s| hex::decode(s).ok()).and_then(|v| v.try_into().ok()).ok_or_else(|| Error("bad key".into()))?;
    let key = MlKem1024PublicKey::from(&bytes);
    if mlkem1024::validate_public_key(&key) { Ok(key) } else { err("bad key") }
}

/// The slot name on the node: the first 4 characters of the code.
pub fn nameplate(code: &str) -> Result<String> {
    let c = normalize_code(code);
    if c.len() != NAMEPLATE_LEN + PASSWORD_LEN || !c.bytes().all(|b| b.is_ascii_uppercase() || (b'2'..=b'7').contains(&b)) {
        return err("the code has 12 letters and digits, like ABCD-EFGH-JKLM");
    }
    Ok(c[..NAMEPLATE_LEN].to_string())
}

fn password_input(code: &str) -> Result<Vec<u8>> {
    nameplate(code)?;
    Ok(normalize_code(code).into_bytes())
}

/// SPAKE2 is the same in v2 and v3 (the version goes into the labels and the transcript), so the new device can
/// send one message and still answer an older approver when the person allowed it.
fn start(code: &str, side_a: bool) -> Result<(Spake2<Ed25519Group>, Vec<u8>)> {
    let pw = Password::new(password_input(code)?);
    let (a, b) = (Identity::new(b"evolve-drive new device"), Identity::new(b"evolve-drive existing device"));
    Ok(if side_a { Spake2::<Ed25519Group>::start_a(&pw, &a, &b) } else { Spake2::<Ed25519Group>::start_b(&pw, &a, &b) })
}

fn field(out: &mut Vec<u8>, b: &[u8]) {
    out.extend_from_slice(&(b.len() as u32).to_le_bytes());
    out.extend_from_slice(b);
}

/// Everything either side must agree on, length-prefixed. v3 starts with its protocol name and covers the ML-KEM
/// key; v2 is exactly the transcript of an app before v3 (which ignores the v3 fields).
fn transcript(v: Version, nameplate: &str, req: &PairRequest, msg_b: &str, account_id: &str, approver: &str) -> Vec<u8> {
    let kem = req.kem_pub.as_deref().unwrap_or("");
    let fields: &[&str] = match v {
        Version::V3 => &[v.protocol(), nameplate, &req.msg, &req.sign_pub, &req.box_pub, kem, msg_b, account_id, approver],
        Version::V2 => &[v.protocol(), nameplate, &req.msg, &req.sign_pub, &req.box_pub, msg_b, account_id, approver],
    };
    let mut t = Vec::new();
    for f in fields {
        field(&mut t, f.as_bytes());
    }
    t
}

fn mac(key: &[u8; 32], label: &str, transcript: &[u8]) -> blake3::Hash {
    blake3::keyed_hash(&derive(label, key), transcript)
}

fn check_mac(expected: blake3::Hash, got: &str) -> Result<()> {
    let got = blake3::Hash::from_bytes(hex32(got).map_err(|_| Error("bad confirmation".into()))?);
    // blake3::Hash comparison is constant time.
    if expected == got { Ok(()) } else { err("the code did not match, or the messages were changed on the way") }
}

/// v2 grant key (kept for "pair with an older app"): BLAKE3 over K, the X25519 secret, both box keys and the transcript.
fn shared_key_v2(k: &[u8; 32], dh: &[u8], eph_pub: &[u8], new_box_pub: &[u8], transcript: &[u8]) -> [u8; 32] {
    let mut m = k.to_vec();
    m.extend_from_slice(dh);
    m.extend_from_slice(eph_pub);
    m.extend_from_slice(new_box_pub);
    m.extend_from_slice(blake3::hash(transcript).as_bytes());
    derive("evolve-drive v2 pairing seal", &m)
}

const GRANT_HASH_LABEL: &str = "evolve-drive/pair/v3 grant";
const GRANT_KEY_LABEL: &[u8] = b"evolve-drive/pair/v3 grant key";
const GRANT_AAD_LABEL: &[u8] = b"evolve-drive/pair/v3 grant|";

/// `T = SHA-256(lp(label) || lp(transcript) || lp(box_pub) || lp(eph_pub) || lp(kem_pub) || lp(kem_ct))`: the confirmed
/// transcript and both halves' public keys and ciphertexts (the X25519 "ciphertext" is `eph_pub`), as in X-Wing.
fn grant_hash(transcript: &[u8], box_pub: &[u8; 32], eph_pub: &[u8; 32], kem_pub: &[u8], kem_ct: &[u8]) -> [u8; 32] {
    let mut m = Vec::with_capacity(transcript.len() + KEM_PUBLIC_LEN + KEM_CIPHERTEXT_LEN + 128);
    for f in [GRANT_HASH_LABEL.as_bytes(), transcript, box_pub, eph_pub, kem_pub, kem_ct] {
        field(&mut m, f);
    }
    Sha256::digest(&m).into()
}

/// `HKDF-SHA-256(salt = 32 zero bytes, IKM = K || ss_x || ss_m, info = "evolve-drive/pair/v3 grant key" || T, L = 32)`.
/// All three secrets are 32 bytes, so the concatenation is unambiguous.
fn grant_key_v3(k: &[u8; 32], ss_x: &[u8; 32], ss_m: &[u8; 32], t: &[u8; 32]) -> Zeroizing<[u8; 32]> {
    let mut ikm = Zeroizing::new([0u8; 96]);
    ikm[..32].copy_from_slice(k);
    ikm[32..64].copy_from_slice(ss_x);
    ikm[64..].copy_from_slice(ss_m);
    let mut info = GRANT_KEY_LABEL.to_vec();
    info.extend_from_slice(t);
    let mut out = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha256>::new(Some(&[0u8; 32]), &ikm[..]).expand(&info, &mut out[..]).expect("32 bytes is a valid HKDF-SHA-256 length");
    out
}

fn grant_aad(t: &[u8; 32]) -> Vec<u8> {
    let mut aad = GRANT_AAD_LABEL.to_vec();
    aad.extend_from_slice(t);
    aad
}

/// SPAKE2's output, before the version's label turns it into `K`.
fn spake_raw(state: Spake2<Ed25519Group>, msg: &str) -> Result<Zeroizing<Vec<u8>>> {
    let raw = hex::decode(msg).map_err(|_| Error("bad pairing message".into()))?;
    Ok(Zeroizing::new(state.finish(&raw).map_err(|_| Error("bad pairing message".into()))?))
}

pub struct NewDevice {
    code: String,
    device: DeviceKeys,
    /// For this attempt only; the private half is wiped when the attempt is dropped.
    kem: MlKem1024KeyPair,
    msg: String,
    owner: String,
    state: Option<Spake2<Ed25519Group>>,
    confirmed: Option<Confirmed>,
}

struct Confirmed {
    version: Version,
    key: Zeroizing<[u8; 32]>,
    transcript: Vec<u8>,
    account_id: String,
    approver: String,
}

impl Default for NewDevice {
    fn default() -> Self {
        Self::begin()
    }
}

fn password() -> String {
    base32(&random::<5>())[..PASSWORD_LEN].to_string()
}

impl NewDevice {
    /// A v3 code: `V3_MARK` and 15 random bits of nameplate, then the 40-bit password. Only v3 is accepted.
    pub fn begin() -> NewDevice {
        let code = format!("{V3_MARK}{}{}", &base32(&random::<2>())[..NAMEPLATE_LEN - 1], password());
        Self::with_code(&code).expect("generated code is valid")
    }
    /// For an approving device with an older app: a code without the v3 mark, so a v2 answer is accepted (a v3 one
    /// still gets v3). Only after the person was warned and chose it; refused after `V2_SUNSET_MS`.
    pub fn begin_allowing_older(now_ms: u64) -> Result<NewDevice> {
        if !v2_allowed(now_ms) {
            return err(V2_ENDED);
        }
        loop {
            let np = base32(&random::<3>())[..NAMEPLATE_LEN].to_string();
            if !marked(&np) {
                return Self::with_code(&format!("{np}{}", password()));
            }
        }
    }
    /// A known code. A marked code accepts only v3; an unmarked one also v2 (as `begin_allowing_older`).
    #[doc(hidden)]
    pub fn with_code(code: &str) -> Result<NewDevice> {
        let (state, msg) = start(code, true)?;
        let seed = Zeroizing::new(random::<64>());
        Ok(NewDevice {
            code: normalize_code(code),
            device: DeviceKeys::generate(),
            kem: mlkem1024::generate_key_pair(*seed),
            msg: hex::encode(msg),
            owner: hex::encode(random::<16>()),
            state: Some(state),
            confirmed: None,
        })
    }
    /// "ABCD-EFGH-JKLM"
    pub fn code(&self) -> String {
        group(&self.code, 4)
    }
    pub fn nameplate(&self) -> String {
        self.code[..NAMEPLATE_LEN].to_string()
    }
    /// Random, never part of the code: lets this device (and nobody else) confirm or cancel its slot.
    pub fn owner_token(&self) -> String {
        self.owner.clone()
    }
    /// Always v3. An app before v3 ignores `v` and `kem_pub` and answers in v2.
    pub fn request(&self) -> PairRequest {
        PairRequest {
            msg: self.msg.clone(),
            sign_pub: hex::encode(self.device.sign_pub()),
            box_pub: hex::encode(self.device.box_pub()),
            v: Some(VERSION),
            kem_pub: Some(hex::encode(self.kem.pk())),
        }
    }

    /// Checks the approver's confirmation and returns our own (hex) to post. Fails if the code was
    /// wrong or anything was altered; after a failure this attempt is over (start again). With a marked code (from
    /// `begin`) a v2 answer fails with `DOWNGRADED`; with an unmarked one (`begin_allowing_older`) it is accepted.
    pub fn confirm(&mut self, r: &PairResponse) -> Result<String> {
        if self.state.is_none() {
            return err("this pairing attempt is over; start again");
        }
        let version = match r.version() {
            Ok(2) if marked(&self.code) => Err(Error(DOWNGRADED.into())),
            Ok(n) => Ok(Version::of(n)),
            Err(e) => Err(e),
        };
        let version = version.inspect_err(|_| self.state = None)?;
        let state = self.state.take().ok_or_else(|| Error("this pairing attempt is over; start again".into()))?;
        let key = Zeroizing::new(derive(version.key_label(), &spake_raw(state, &r.msg)?));
        let t = transcript(version, &self.nameplate(), &self.request(), &r.msg, &r.account_id, &r.approver_device_pub);
        check_mac(mac(&key, version.approver_label(), &t), &r.mac)?;
        let mine = hex::encode(mac(&key, version.new_label(), &t).as_bytes());
        self.confirmed = Some(Confirmed { version, key, transcript: t, account_id: r.account_id.clone(), approver: r.approver_device_pub.clone() });
        Ok(mine)
    }

    /// Opens the grant (only after `confirm` succeeded). The grant must be in the version that was confirmed.
    pub fn accept(&self, g: &PairGrant) -> Result<Drive> {
        let c = self.confirmed.as_ref().ok_or_else(|| Error("not confirmed".into()))?;
        if g.account_id != c.account_id || g.approver_device_pub != c.approver {
            return err("grant is not from the confirmed device");
        }
        let eph = hex32(&g.eph_pub)?;
        let ss_x = self.device.box_secret().diffie_hellman(&BoxPublic::from(eph));
        let sealed = hex::decode(&g.sealed).map_err(|_| Error("bad grant".into()))?;
        let plain = Zeroizing::new(match (c.version, g.v, g.kem_ct.as_deref()) {
            (Version::V3, Some(3), Some(ct_hex)) => {
                if !ss_x.was_contributory() {
                    return err("bad grant");
                }
                let ct: [u8; KEM_CIPHERTEXT_LEN] = hex::decode(ct_hex).ok().and_then(|v| v.try_into().ok()).ok_or_else(|| Error("bad grant".into()))?;
                let ct = MlKem1024Ciphertext::from(&ct);
                // A changed ciphertext is not an error here: it gives an unrelated secret (implicit rejection) and
                // the seal below fails.
                let ss_m = Zeroizing::new(mlkem1024::decapsulate(self.kem.private_key(), &ct));
                let t = grant_hash(&c.transcript, &self.device.box_pub(), &eph, self.kem.pk(), ct.as_slice());
                open(&grant_key_v3(&c.key, ss_x.as_bytes(), &ss_m, &t), &grant_aad(&t), &sealed)?
            }
            (Version::V2, None, None) => {
                let key = Zeroizing::new(shared_key_v2(&c.key, ss_x.as_bytes(), &eph, &self.device.box_pub(), &c.transcript));
                open(&key, g.account_id.as_bytes(), &sealed)?
            }
            _ => return err("the grant is not in the pairing version that was confirmed"),
        });
        let pkg: Package = serde_json::from_slice(&plain)?;
        if pkg.keyring.account_id() != g.account_id {
            return err("grant is for a different account");
        }
        verify_cert(&pkg.keyring.sign_pub(), &self.device.sign_pub(), &g.cert)?;
        let sk = SecretKey::parse(&pkg.secret_key)?;
        Ok(Drive::from_parts(pkg.keyring.clone(), self.device.clone(), sk))
    }
}

/// The approver's state between its answer and the new device's confirmation.
pub struct Approval {
    version: Version,
    key: Zeroizing<[u8; 32]>,
    transcript: Vec<u8>,
    request: PairRequest,
    response: PairResponse,
}

impl Approval {
    pub fn response(&self) -> &PairResponse {
        &self.response
    }
}

impl Drive {
    /// Existing device: types the code, answers the new device's request. Nothing secret is sealed yet. A v2
    /// request fails with `DOWNGRADED` if the code carries the v3 mark (never offer a choice then), otherwise with
    /// `OLDER_APP`: the app can then warn and offer `begin_pairing_allowing_older`.
    pub fn begin_pairing(&self, code: &str, req: &PairRequest) -> Result<Approval> {
        self.begin_pairing_as(code, req, None)
    }

    /// As `begin_pairing`, but also answers a v2 request with an unmarked code before `V2_SUNSET_MS` (no protection
    /// against future quantum computers). Only when the person chose "pair with an older app" after being warned.
    /// A v3 request is still answered in v3.
    pub fn begin_pairing_allowing_older(&self, code: &str, req: &PairRequest, now_ms: u64) -> Result<Approval> {
        self.begin_pairing_as(code, req, Some(now_ms))
    }

    fn begin_pairing_as(&self, code: &str, req: &PairRequest, older_at: Option<u64>) -> Result<Approval> {
        let version = match (req.version()?, older_at) {
            (3, _) => Version::V3,
            _ if marked(code) => return err(DOWNGRADED),
            (_, None) => return err(OLDER_APP),
            (_, Some(now)) if !v2_allowed(now) => return err(V2_ENDED),
            _ => Version::V2,
        };
        hex32(&req.box_pub)?;
        hex32(&req.sign_pub)?;
        if version == Version::V3 {
            kem_public(req.kem_pub.as_deref())?;
        }
        let (state, msg_b) = start(code, false)?;
        let msg_b = hex::encode(msg_b);
        let key = Zeroizing::new(derive(version.key_label(), &spake_raw(state, &req.msg)?));
        let (account_id, approver) = (self.account_id(), self.device_pub());
        let t = transcript(version, &nameplate(code)?, req, &msg_b, &account_id, &approver);
        let v = (version == Version::V3).then_some(VERSION);
        let response = PairResponse { msg: msg_b, account_id, approver_device_pub: approver, mac: hex::encode(mac(&key, version.approver_label(), &t).as_bytes()), v };
        Ok(Approval { version, key, transcript: t, request: req.clone(), response })
    }

    /// Checks the new device's confirmation, then seals the keyring and Secret Key to it.
    pub fn complete_pairing(&self, ap: &Approval, new_device_mac: &str) -> Result<PairGrant> {
        check_mac(mac(&ap.key, ap.version.new_label(), &ap.transcript), new_device_mac)?;
        let new_box = hex32(&ap.request.box_pub)?;
        let new_sign = hex32(&ap.request.sign_pub)?;
        let eph = StaticSecret::from(random::<32>());
        let eph_pub = BoxPublic::from(&eph).to_bytes();
        let ss_x = eph.diffie_hellman(&BoxPublic::from(new_box));
        let account_id = self.account_id();
        let pkg = Package { keyring: self.keyring.clone(), secret_key: self.secret_key.display() };
        let plain = Zeroizing::new(serde_json::to_vec(&pkg)?);
        let (sealed, v, kem_ct) = match ap.version {
            Version::V3 => {
                if !ss_x.was_contributory() {
                    return err("bad key");
                }
                let kem_pub = kem_public(ap.request.kem_pub.as_deref())?;
                let m = Zeroizing::new(random::<32>());
                let (ct, ss_m) = mlkem1024::encapsulate(&kem_pub, *m);
                let ss_m = Zeroizing::new(ss_m);
                let t = grant_hash(&ap.transcript, &new_box, &eph_pub, kem_pub.as_slice(), ct.as_slice());
                let key = grant_key_v3(&ap.key, ss_x.as_bytes(), &ss_m, &t);
                (seal(&key, &grant_aad(&t), &plain), Some(VERSION), Some(hex::encode(ct.as_slice())))
            }
            Version::V2 => {
                let key = Zeroizing::new(shared_key_v2(&ap.key, ss_x.as_bytes(), &eph_pub, &new_box, &ap.transcript));
                (seal(&key, account_id.as_bytes(), &plain), None, None)
            }
        };
        Ok(PairGrant { account_id, approver_device_pub: self.device_pub(), eph_pub: hex::encode(eph_pub), sealed: hex::encode(sealed), cert: make_cert(&self.keyring, &new_sign), v, kem_ct })
    }
}

#[cfg(test)]
mod tests;
