//! Pairing a new device with a password-authenticated key exchange (SPAKE2), magic-wormhole style.
//!
//! The new device shows a code `NNNN-PPPP-PPPP`: a 4-character public nameplate that selects a slot
//! on the node, and an 8-character secret password. The node only ever sees the nameplate and
//! SPAKE2 messages, so it can neither compute the key nor test guesses offline.
//!
//! 1. New device: posts `{msg_a, sign_pub, box_pub}` to the slot.
//! 2. Approver (types the code): computes `msg_b` and the key `K`, posts `{msg_b, account, device,
//!    mac_b}` where `mac_b` covers the whole transcript, including the new device's public keys.
//! 3. New device: checks `mac_b` (fails closed if the code is wrong or anything was altered), then
//!    posts `mac_new`, the same MAC under a different label.
//! 4. Approver: checks `mac_new`. Only now does it seal the keyring and Secret Key, under a key from
//!    `K` and an X25519 agreement with the confirmed box key, and post the grant with a certificate.
//!    The node registers the new device only when the grant arrives.
//!
//! A failed confirmation burns the slot, so one attempt at the code costs one online try.

use crate::crypto::{base32, derive, group, normalize_code, open, random, seal};
use crate::drive::Drive;
use crate::error::{err, Error, Result};
use crate::keys::*;
use serde::{Deserialize, Serialize};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use x25519_dalek::{PublicKey as BoxPublic, StaticSecret};

/// Bumped from v1 (comparison-code pairing).
pub const PROTOCOL: &str = "evolve-drive/pair/v2";
pub const NAMEPLATE_LEN: usize = 4;
pub const PASSWORD_LEN: usize = 8;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PairRequest {
    /// SPAKE2 message of the new device (hex).
    pub msg: String,
    pub sign_pub: String,
    pub box_pub: String,
}

/// The approver's answer: its SPAKE2 message and the key confirmation.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PairResponse {
    pub msg: String,
    pub account_id: String,
    pub approver_device_pub: String,
    pub mac: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PairGrant {
    pub account_id: String,
    pub approver_device_pub: String,
    pub eph_pub: String,
    pub sealed: String,
    /// Certificate (by the account key) for the new device's signing key.
    pub cert: String,
}

#[derive(Serialize, Deserialize)]
struct Package {
    keyring: Keyring,
    secret_key: String,
}

fn hex32(s: &str) -> Result<[u8; 32]> {
    hex::decode(s).ok().and_then(|v| v.try_into().ok()).ok_or_else(|| Error("bad key".into()))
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

fn start(code: &str, side_a: bool) -> Result<(Spake2<Ed25519Group>, Vec<u8>)> {
    let pw = Password::new(password_input(code)?);
    let (a, b) = (Identity::new(b"evolve-drive new device"), Identity::new(b"evolve-drive existing device"));
    Ok(if side_a { Spake2::<Ed25519Group>::start_a(&pw, &a, &b) } else { Spake2::<Ed25519Group>::start_b(&pw, &a, &b) })
}

fn field(out: &mut Vec<u8>, b: &[u8]) {
    out.extend_from_slice(&(b.len() as u32).to_le_bytes());
    out.extend_from_slice(b);
}

/// Everything either side must agree on, length-prefixed.
fn transcript(nameplate: &str, req: &PairRequest, msg_b: &str, account_id: &str, approver: &str) -> Vec<u8> {
    let mut t = Vec::new();
    for f in [PROTOCOL, nameplate, &req.msg, &req.sign_pub, &req.box_pub, msg_b, account_id, approver] {
        field(&mut t, f.as_bytes());
    }
    t
}

fn mac(key: &[u8; 32], label: &str, transcript: &[u8]) -> blake3::Hash {
    blake3::keyed_hash(&derive(label, key), transcript)
}
const LABEL_APPROVER: &str = "evolve-drive v2 pairing confirm: existing device";
const LABEL_NEW: &str = "evolve-drive v2 pairing confirm: new device";

fn check_mac(expected: blake3::Hash, got: &str) -> Result<()> {
    let got = blake3::Hash::from_bytes(hex32(got).map_err(|_| Error("bad confirmation".into()))?);
    // blake3::Hash comparison is constant time.
    if expected == got { Ok(()) } else { err("the code did not match, or the messages were changed on the way") }
}

fn shared_key(k: &[u8; 32], dh: &[u8], eph_pub: &[u8], new_box_pub: &[u8], transcript: &[u8]) -> [u8; 32] {
    let mut m = k.to_vec();
    m.extend_from_slice(dh);
    m.extend_from_slice(eph_pub);
    m.extend_from_slice(new_box_pub);
    m.extend_from_slice(blake3::hash(transcript).as_bytes());
    derive("evolve-drive v2 pairing seal", &m)
}

fn spake_key(state: Spake2<Ed25519Group>, msg: &str) -> Result<[u8; 32]> {
    let raw = hex::decode(msg).map_err(|_| Error("bad pairing message".into()))?;
    let k = state.finish(&raw).map_err(|_| Error("bad pairing message".into()))?;
    Ok(derive("evolve-drive v2 pairing key", &k))
}

pub struct NewDevice {
    code: String,
    device: DeviceKeys,
    msg: String,
    owner: String,
    state: Option<Spake2<Ed25519Group>>,
    confirmed: Option<Confirmed>,
}

struct Confirmed {
    key: [u8; 32],
    transcript: Vec<u8>,
    account_id: String,
    approver: String,
}

impl Default for NewDevice {
    fn default() -> Self {
        Self::begin()
    }
}

impl NewDevice {
    pub fn begin() -> NewDevice {
        let code = format!("{}{}", &base32(&random::<3>())[..NAMEPLATE_LEN], &base32(&random::<5>())[..PASSWORD_LEN]);
        Self::with_code(&code).expect("generated code is valid")
    }
    #[doc(hidden)]
    pub fn with_code(code: &str) -> Result<NewDevice> {
        let (state, msg) = start(code, true)?;
        Ok(NewDevice { code: normalize_code(code), device: DeviceKeys::generate(), msg: hex::encode(msg), owner: hex::encode(random::<16>()), state: Some(state), confirmed: None })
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
    pub fn request(&self) -> PairRequest {
        PairRequest { msg: self.msg.clone(), sign_pub: hex::encode(self.device.sign_pub()), box_pub: hex::encode(self.device.box_pub()) }
    }

    /// Checks the approver's confirmation and returns our own (hex) to post. Fails if the code was
    /// wrong or anything was altered; after a failure this attempt is over (start again).
    pub fn confirm(&mut self, r: &PairResponse) -> Result<String> {
        let state = self.state.take().ok_or_else(|| Error("this pairing attempt is over; start again".into()))?;
        let key = spake_key(state, &r.msg)?;
        let t = transcript(&self.nameplate(), &self.request(), &r.msg, &r.account_id, &r.approver_device_pub);
        check_mac(mac(&key, LABEL_APPROVER, &t), &r.mac)?;
        let mine = hex::encode(mac(&key, LABEL_NEW, &t).as_bytes());
        self.confirmed = Some(Confirmed { key, transcript: t, account_id: r.account_id.clone(), approver: r.approver_device_pub.clone() });
        Ok(mine)
    }

    /// Opens the grant (only after `confirm` succeeded).
    pub fn accept(&self, g: &PairGrant) -> Result<Drive> {
        let c = self.confirmed.as_ref().ok_or_else(|| Error("not confirmed".into()))?;
        if g.account_id != c.account_id || g.approver_device_pub != c.approver {
            return err("grant is not from the confirmed device");
        }
        let eph = hex32(&g.eph_pub)?;
        let dh = self.device.box_secret().diffie_hellman(&BoxPublic::from(eph));
        let key = shared_key(&c.key, dh.as_bytes(), &eph, &self.device.box_pub(), &c.transcript);
        let sealed = hex::decode(&g.sealed).map_err(|_| Error("bad grant".into()))?;
        let pkg: Package = serde_json::from_slice(&open(&key, g.account_id.as_bytes(), &sealed)?)?;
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
    key: [u8; 32],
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
    /// Existing device: types the code, answers the new device's request. Nothing secret is sealed yet.
    pub fn begin_pairing(&self, code: &str, req: &PairRequest) -> Result<Approval> {
        hex32(&req.box_pub)?;
        hex32(&req.sign_pub)?;
        let (state, msg_b) = start(code, false)?;
        let msg_b = hex::encode(msg_b);
        let key = spake_key(state, &req.msg)?;
        let (account_id, approver) = (self.account_id(), self.device_pub());
        let t = transcript(&nameplate(code)?, req, &msg_b, &account_id, &approver);
        let response = PairResponse { msg: msg_b, account_id, approver_device_pub: approver, mac: hex::encode(mac(&key, LABEL_APPROVER, &t).as_bytes()) };
        Ok(Approval { key, transcript: t, request: req.clone(), response })
    }

    /// Checks the new device's confirmation, then seals the keyring and Secret Key to it.
    pub fn complete_pairing(&self, ap: &Approval, new_device_mac: &str) -> Result<PairGrant> {
        check_mac(mac(&ap.key, LABEL_NEW, &ap.transcript), new_device_mac)?;
        let new_box = hex32(&ap.request.box_pub)?;
        let new_sign = hex32(&ap.request.sign_pub)?;
        let eph = StaticSecret::from(random::<32>());
        let eph_pub = BoxPublic::from(&eph).to_bytes();
        let dh = eph.diffie_hellman(&BoxPublic::from(new_box));
        let key = shared_key(&ap.key, dh.as_bytes(), &eph_pub, &new_box, &ap.transcript);
        let account_id = self.account_id();
        let pkg = Package { keyring: self.keyring.clone(), secret_key: self.secret_key.display() };
        Ok(PairGrant {
            account_id: account_id.clone(),
            approver_device_pub: self.device_pub(),
            eph_pub: hex::encode(eph_pub),
            sealed: hex::encode(seal(&key, account_id.as_bytes(), &serde_json::to_vec(&pkg)?)),
            cert: make_cert(&self.keyring, &new_sign),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account() -> Drive {
        Drive::create_account("a long passphrase", KdfParams::FAST).unwrap().0
    }

    /// Runs the whole exchange honestly, returns the new device's drive.
    fn pair(a: &Drive, n: &mut NewDevice) -> Result<Drive> {
        let ap = a.begin_pairing(&n.code(), &n.request())?;
        let mac_new = n.confirm(ap.response())?;
        let grant = a.complete_pairing(&ap, &mac_new)?;
        n.accept(&grant)
    }

    #[test]
    fn honest_pairing_works() {
        let a = account();
        let mut n = NewDevice::begin();
        assert_eq!(n.code().len(), 14);
        assert_eq!(nameplate(&n.code().to_lowercase()).unwrap(), n.nameplate());
        let b = pair(&a, &mut n).unwrap();
        assert_eq!(b.account_id(), a.account_id());
        assert_ne!(b.device_pub(), a.device_pub());
        assert_eq!(b.keyring.drive_key, a.keyring.drive_key);
    }

    #[test]
    fn wrong_code_fails_on_both_sides() {
        let a = account();
        // Approver typed a different password: the new device rejects the confirmation.
        let mut n = NewDevice::begin();
        let wrong = format!("{}AAAAAAAA", n.nameplate());
        let ap = a.begin_pairing(&wrong, &n.request()).unwrap();
        assert!(n.confirm(ap.response()).is_err());
        assert!(n.accept(&PairGrant { account_id: a.account_id(), approver_device_pub: a.device_pub(), eph_pub: "00".repeat(32), sealed: "00".into(), cert: "00".into() }).is_err());
        assert!(n.confirm(ap.response()).is_err(), "an attempt can be used once");
        assert!(nameplate("short").is_err());
        assert!(nameplate("ABCD-EFGH-JK1M").is_err());
    }

    #[test]
    fn malicious_node_gets_nothing_it_can_open() {
        let a = account();
        let mut n = NewDevice::begin();
        // The node replaces the new device with its own keys and a guessed code.
        let mut mallory = NewDevice::with_code(&format!("{}AAAAAAAA", n.nameplate())).unwrap();
        let ap = a.begin_pairing(&n.code(), &mallory.request()).unwrap();
        // It cannot confirm for the new device, so the approver refuses to seal anything.
        assert!(a.complete_pairing(&ap, &"00".repeat(32)).is_err());
        assert!(mallory.confirm(ap.response()).is_err());
        // Even with the right password guessed later, a confirmation from another session is useless.
        let mut mallory2 = NewDevice::with_code(&n.code()).unwrap();
        let ap2 = a.begin_pairing(&n.code(), &mallory2.request()).unwrap();
        let old_mac = mallory2.confirm(ap2.response()).unwrap();
        let ap3 = a.begin_pairing(&n.code(), &n.request()).unwrap();
        assert!(a.complete_pairing(&ap3, &old_mac).is_err(), "replayed confirmation");
        // The node swaps only the box key (so a grant would be sealed to it): the new device notices.
        let mut req = n.request();
        req.box_pub = hex::encode(DeviceKeys::generate().box_pub());
        let ap4 = a.begin_pairing(&n.code(), &req).unwrap();
        assert!(n.confirm(ap4.response()).is_err());
    }

    #[test]
    fn replayed_response_from_an_earlier_session_fails() {
        let a = account();
        let first = NewDevice::with_code("ABCD-EFGH-JKLM").unwrap();
        let old = a.begin_pairing("ABCD-EFGH-JKLM", &first.request()).unwrap();
        // Same code, fresh attempt: the old response belongs to another transcript.
        let mut second = NewDevice::with_code("ABCD-EFGH-JKLM").unwrap();
        assert!(second.confirm(old.response()).is_err());
    }

    #[test]
    fn tampering_fails() {
        let a = account();
        let other = account();
        // Any changed field of the response breaks the confirmation.
        for edit in 0..4 {
            let mut n = NewDevice::with_code("ABCD-EFGH-JKLM").unwrap();
            let ap = a.begin_pairing("ABCD-EFGH-JKLM", &n.request()).unwrap();
            let mut r = ap.response().clone();
            match edit {
                0 => r.account_id = other.account_id(),
                1 => r.approver_device_pub = other.device_pub(),
                2 => r.mac.replace_range(..2, if &r.mac[..2] == "00" { "01" } else { "00" }),
                _ => r.msg.replace_range(2..4, if &r.msg[2..4] == "00" { "01" } else { "00" }),
            }
            assert!(n.confirm(&r).is_err(), "edit {edit}");
        }
        // Tampered grant: flipped ciphertext, other ephemeral key, other approver.
        let mut n = NewDevice::with_code("ABCD-EFGH-JKLM").unwrap();
        let ap = a.begin_pairing("ABCD-EFGH-JKLM", &n.request()).unwrap();
        let m = n.confirm(ap.response()).unwrap();
        let grant = a.complete_pairing(&ap, &m).unwrap();
        let mut g = grant.clone();
        g.sealed.replace_range(40..42, if &g.sealed[40..42] == "00" { "01" } else { "00" });
        assert!(n.accept(&g).is_err());
        let mut g = grant.clone();
        g.eph_pub = hex::encode(BoxPublic::from(&StaticSecret::from(random::<32>())).to_bytes());
        assert!(n.accept(&g).is_err());
        let mut g = grant.clone();
        g.approver_device_pub = other.device_pub();
        assert!(n.accept(&g).is_err());
        assert!(n.accept(&grant).is_ok());
        // A grant cannot be opened by a device that was not confirmed.
        assert!(NewDevice::begin().accept(&grant).is_err());
        // The grant reveals no secrets.
        assert!(!grant.sealed.contains(&hex::encode(a.keyring.drive_key)));
    }
}
