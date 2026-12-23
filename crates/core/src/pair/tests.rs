use super::*;

/// A v3 code (it carries the mark), and one without it as an older app makes (or this app for an older approver).
const CODE: &str = "3BCD-EFGH-JKLM";
const OLD_CODE: &str = "ABCD-EFGH-JKLM";
/// 15 January 2027, before the v2 sunset.
const NOW: u64 = 1_800_000_000_000;

fn account() -> Drive {
    Drive::create_account("a long passphrase", KdfParams::FAST).unwrap().0
}

/// The same bytes with one hex digit changed.
fn flip(hex: &str, at: usize) -> String {
    let mut s = hex.to_string();
    let c = if &s[at..at + 1] == "0" { "1" } else { "0" };
    s.replace_range(at..at + 1, c);
    s
}

/// A fresh, honest v3 attempt up to the grant: (new device, approval, its grant).
fn granted(a: &Drive) -> (NewDevice, Approval, PairGrant) {
    let mut n = NewDevice::with_code(CODE).unwrap();
    let ap = a.begin_pairing(CODE, &n.request()).unwrap();
    let m = n.confirm(ap.response()).unwrap();
    let g = a.complete_pairing(&ap, &m).unwrap();
    (n, ap, g)
}

#[test]
fn honest_pairing_works() {
    let a = account();
    let mut n = NewDevice::begin();
    assert_eq!(n.code().len(), 14);
    assert_eq!(nameplate(&n.code().to_lowercase()).unwrap(), n.nameplate());
    let req = n.request();
    assert_eq!((req.v, req.version()), (Some(3), Ok(3)));
    assert_eq!(hex::decode(req.kem_pub.as_ref().unwrap()).unwrap().len(), KEM_PUBLIC_LEN);
    let ap = a.begin_pairing(&n.code(), &req).unwrap();
    assert_eq!(ap.response().v, Some(3));
    let m = n.confirm(ap.response()).unwrap();
    let g = a.complete_pairing(&ap, &m).unwrap();
    assert_eq!(g.v, Some(3));
    assert_eq!(hex::decode(g.kem_ct.as_ref().unwrap()).unwrap().len(), KEM_CIPHERTEXT_LEN);
    let b = n.accept(&g).unwrap();
    assert_eq!(b.account_id(), a.account_id());
    assert_ne!(b.device_pub(), a.device_pub());
    assert_eq!(b.keyring.drive_key, a.keyring.drive_key);
    assert_eq!(b.secret_key.0, a.secret_key.0);
    // The wire format: v3 fields are present, and a grant fits the node's 8 KiB pairing limit with room to spare.
    let json = serde_json::to_string(&g).unwrap();
    assert!(json.contains("\"v\":3") && json.contains("\"kem_ct\":") && json.len() < 6 * 1024, "{}", json.len());
    assert!(serde_json::to_string(&req).unwrap().len() < 4 * 1024);
}

#[test]
fn each_attempt_has_its_own_ml_kem_key() {
    let (x, y) = (NewDevice::with_code(CODE).unwrap(), NewDevice::with_code(CODE).unwrap());
    assert_ne!(x.request().kem_pub, y.request().kem_pub);
}

#[test]
fn wrong_code_fails_on_both_sides() {
    let a = account();
    // Approver typed a different password: the new device rejects the confirmation.
    let mut n = NewDevice::begin();
    let wrong = format!("{}AAAAAAAA", n.nameplate());
    let ap = a.begin_pairing(&wrong, &n.request()).unwrap();
    assert!(n.confirm(ap.response()).is_err());
    let g = PairGrant { account_id: a.account_id(), approver_device_pub: a.device_pub(), eph_pub: "00".repeat(32), sealed: "00".into(), cert: "00".into(), v: Some(3), kem_ct: Some("00".repeat(KEM_CIPHERTEXT_LEN)) };
    assert!(n.accept(&g).is_err());
    assert!(n.confirm(ap.response()).is_err(), "an attempt can be used once");
    // The other way round: the new device's code differs from what the approver typed; the approver refuses its MAC.
    let mut n = NewDevice::with_code(&format!("{}BBBBBBBB", n.nameplate())).unwrap();
    let ap = a.begin_pairing(&wrong, &n.request()).unwrap();
    assert!(n.confirm(ap.response()).is_err());
    assert!(a.complete_pairing(&ap, &"00".repeat(32)).is_err());
    assert!(nameplate("short").is_err());
    assert!(nameplate("ABCD-EFGH-JK1M").is_err());
}

#[test]
fn malicious_node_gets_nothing_it_can_open() {
    let a = account();
    let n = NewDevice::begin();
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
    // The node swaps only the box key, or only the ML-KEM key (so a grant would be sealed to it): the new device notices.
    for swap in 0..2 {
        let mut n = NewDevice::with_code(CODE).unwrap();
        let mut req = n.request();
        if swap == 0 {
            req.box_pub = hex::encode(DeviceKeys::generate().box_pub());
        } else {
            req.kem_pub = NewDevice::begin().request().kem_pub;
        }
        let ap = a.begin_pairing(CODE, &req).unwrap();
        assert!(n.confirm(ap.response()).is_err(), "swap {swap}");
        assert!(a.complete_pairing(&ap, &"00".repeat(32)).is_err());
    }
}

#[test]
fn replayed_response_from_an_earlier_session_fails() {
    let a = account();
    let first = NewDevice::with_code(CODE).unwrap();
    let old = a.begin_pairing(CODE, &first.request()).unwrap();
    // Same code, fresh attempt: the old response belongs to another transcript.
    let mut second = NewDevice::with_code(CODE).unwrap();
    assert!(second.confirm(old.response()).is_err());
}

#[test]
fn tampering_with_any_request_field_fails() {
    let a = account();
    for edit in 0..5 {
        let mut n = NewDevice::with_code(CODE).unwrap();
        let mut req = n.request();
        match edit {
            0 => req.msg = flip(&req.msg, 3),
            1 => req.sign_pub = hex::encode(DeviceKeys::generate().sign_pub()),
            2 => req.box_pub = hex::encode(DeviceKeys::generate().box_pub()),
            3 => req.kem_pub = Some(flip(req.kem_pub.as_ref().unwrap(), 9)),
            _ => req.kem_pub = Some(flip(req.kem_pub.as_ref().unwrap(), 2 * KEM_PUBLIC_LEN - 1)), // in the seed rho
        }
        // The approver may answer (it cannot tell), but the new device refuses the answer, so nothing is sealed.
        if let Ok(ap) = a.begin_pairing(CODE, &req) {
            assert!(n.confirm(ap.response()).is_err(), "edit {edit}");
            assert!(a.complete_pairing(&ap, &"00".repeat(32)).is_err());
        }
    }
    // Malformed keys are refused before answering: a short or overlong ML-KEM key, one that fails the FIPS 203 check
    // (a coefficient of q = 3329), a bad box or signing key.
    let n = NewDevice::with_code(CODE).unwrap();
    let kem = n.request().kem_pub.unwrap();
    let mut over_q = hex::decode(&kem).unwrap();
    over_q[0] = 0x01;
    over_q[1] = (over_q[1] & 0xf0) | 0x0d;
    for bad in [kem[..kem.len() - 2].to_string(), format!("{kem}00"), hex::encode(over_q), "zz".repeat(KEM_PUBLIC_LEN)] {
        let mut req = n.request();
        req.kem_pub = Some(bad);
        assert!(a.begin_pairing(CODE, &req).is_err());
    }
    let mut req = n.request();
    req.box_pub = "00".repeat(31);
    assert!(a.begin_pairing(CODE, &req).is_err());
    let mut req = n.request();
    req.sign_pub = "x".into();
    assert!(a.begin_pairing(CODE, &req).is_err());
}

#[test]
fn tampering_with_any_response_field_fails() {
    let a = account();
    let other = account();
    for edit in 0..5 {
        let mut n = NewDevice::with_code(CODE).unwrap();
        let ap = a.begin_pairing(CODE, &n.request()).unwrap();
        let mut r = ap.response().clone();
        match edit {
            0 => r.account_id = other.account_id(),
            1 => r.approver_device_pub = other.device_pub(),
            2 => r.mac = flip(&r.mac, 0),
            3 => r.msg = flip(&r.msg, 3),
            _ => r.v = Some(2),
        }
        assert!(n.confirm(&r).is_err(), "edit {edit}");
        assert!(a.complete_pairing(&ap, &"00".repeat(32)).is_err());
    }
    // The new device's confirmation, changed on the way: the approver seals nothing.
    let mut n = NewDevice::with_code(CODE).unwrap();
    let ap = a.begin_pairing(CODE, &n.request()).unwrap();
    let m = n.confirm(ap.response()).unwrap();
    for bad in [flip(&m, 0), flip(&m, 63), m[..62].to_string(), String::new()] {
        assert!(a.complete_pairing(&ap, &bad).is_err());
    }
    assert!(a.complete_pairing(&ap, &m).is_ok());
}

#[test]
fn tampering_with_any_grant_field_fails() {
    let a = account();
    let other = account();
    let (n, ap, grant) = granted(&a);
    let kem_ct = grant.kem_ct.clone().unwrap();
    // Another honest encapsulation to the same (public) ML-KEM key, as anyone on the path could make.
    let kem_pub = kem_public(ap.request.kem_pub.as_deref()).unwrap();
    let (other_ct, _) = mlkem1024::encapsulate(&kem_pub, random::<32>());
    let edits: Vec<(&str, Box<dyn Fn(&mut PairGrant) + '_>)> = vec![
        ("account", Box::new(|g| g.account_id = other.account_id())),
        ("approver", Box::new(|g| g.approver_device_pub = other.device_pub())),
        ("eph_pub", Box::new(|g| g.eph_pub = hex::encode(BoxPublic::from(&StaticSecret::from(random::<32>())).to_bytes()))),
        ("eph_pub low order", Box::new(|g| g.eph_pub = "00".repeat(32))),
        ("sealed nonce", Box::new(|g| g.sealed = flip(&g.sealed, 0))),
        ("sealed body", Box::new(|g| g.sealed = flip(&g.sealed, 60))),
        ("sealed tag", Box::new(|g| g.sealed = flip(&g.sealed, g.sealed.len() - 1))),
        ("sealed cut", Box::new(|g| g.sealed.truncate(g.sealed.len() - 2))),
        ("cert", Box::new(|g| g.cert = flip(&g.cert, 5))),
        ("kem_ct first byte", Box::new(|g| g.kem_ct = Some(flip(g.kem_ct.as_ref().unwrap(), 0)))),
        ("kem_ct last byte", Box::new(|g| g.kem_ct = Some(flip(g.kem_ct.as_ref().unwrap(), 2 * KEM_CIPHERTEXT_LEN - 1)))),
        ("kem_ct other encapsulation", Box::new(move |g| g.kem_ct = Some(hex::encode(other_ct.as_slice())))),
        ("kem_ct short", Box::new(|g| g.kem_ct = Some(g.kem_ct.as_ref().unwrap()[2..].to_string()))),
        ("kem_ct removed", Box::new(|g| g.kem_ct = None)),
        ("v removed", Box::new(|g| g.v = None)),
        ("v and kem_ct removed (a v2 grant)", Box::new(|g| (g.v, g.kem_ct) = (None, None))),
        ("v changed", Box::new(|g| g.v = Some(4))),
    ];
    for (name, edit) in &edits {
        let mut g = grant.clone();
        edit(&mut g);
        assert!(n.accept(&g).is_err(), "{name}");
    }
    assert_eq!(grant.kem_ct.as_deref(), Some(kem_ct.as_str()));
    assert!(n.accept(&grant).is_ok());
    // A grant cannot be opened by a device that was not confirmed, nor by another confirmed attempt.
    assert!(NewDevice::begin().accept(&grant).is_err());
    let (n2, _, _) = granted(&a);
    assert!(n2.accept(&grant).is_err());
    // The grant reveals no secrets.
    for secret in [hex::encode(a.keyring.drive_key), hex::encode(a.keyring.sign_seed), hex::encode(a.keyring.box_secret)] {
        assert!(!serde_json::to_string(&grant).unwrap().contains(&secret));
    }
}

#[test]
fn a_marked_code_never_falls_back_to_v2_and_v2_needs_a_choice() {
    let a = account();
    // Every code this app makes carries the v3 mark; the rest of the nameplate is random.
    let codes: Vec<String> = (0..64).map(|_| NewDevice::begin().code()).collect();
    assert!(codes.iter().all(|c| c.starts_with(V3_MARK) && marked(c)));
    assert!(codes.iter().any(|c| c[1..4] != codes[0][1..4]));

    // The node strips the v3 fields from the request: the approver refuses outright, even with older apps allowed.
    let n = NewDevice::with_code(CODE).unwrap();
    let mut stripped = n.request();
    (stripped.v, stripped.kem_pub) = (None, None);
    assert_eq!(stripped.version(), Ok(2));
    assert_eq!(a.begin_pairing(CODE, &stripped).err(), Some(Error(DOWNGRADED.into())));
    assert_eq!(a.begin_pairing_allowing_older(CODE, &stripped, NOW).err(), Some(Error(DOWNGRADED.into())));
    assert_eq!(a.begin_pairing_allowing_older(&CODE.to_lowercase(), &stripped, NOW).err(), Some(Error(DOWNGRADED.into())));

    // The approver's answer loses its version on the way: the new device refuses outright and the attempt is over.
    let mut n = NewDevice::with_code(CODE).unwrap();
    let ap = a.begin_pairing(CODE, &n.request()).unwrap();
    let mut r = ap.response().clone();
    r.v = None;
    assert_eq!(n.confirm(&r).err(), Some(Error(DOWNGRADED.into())));
    assert!(n.confirm(ap.response()).is_err(), "the attempt is over");

    // Inconsistent or unknown versions are refused outright.
    let mut req = n.request();
    req.v = Some(2);
    assert!(a.begin_pairing_allowing_older(OLD_CODE, &req, NOW).is_err(), "v2 with an ML-KEM key");
    let mut req = n.request();
    req.kem_pub = None;
    assert!(a.begin_pairing_allowing_older(OLD_CODE, &req, NOW).is_err(), "v3 without an ML-KEM key");
    let mut req = n.request();
    req.v = Some(4);
    assert_eq!(a.begin_pairing(CODE, &req).err(), Some(Error(NEWER_APP.into())));
    let mut n = NewDevice::with_code(CODE).unwrap();
    let ap = a.begin_pairing(CODE, &n.request()).unwrap();
    let mut r = ap.response().clone();
    r.v = Some(4);
    assert_eq!(n.confirm(&r).err(), Some(Error(NEWER_APP.into())));
    assert!(n.confirm(ap.response()).is_err(), "a malformed version ends the attempt");

    // An unmarked code (the person chose an older app) does not lower a v3 exchange: both sides still speak v3.
    let mut n = NewDevice::with_code(OLD_CODE).unwrap();
    let ap = a.begin_pairing(OLD_CODE, &n.request()).unwrap();
    assert_eq!(ap.response().v, Some(3));
    let m = n.confirm(ap.response()).unwrap();
    let g = a.complete_pairing(&ap, &m).unwrap();
    assert!(g.v == Some(3) && g.kem_ct.is_some());
    assert!(n.accept(&g).is_ok());

    // With an unmarked code the approver answers a v2 request only after the person chose it.
    let mut n = NewDevice::with_code(OLD_CODE).unwrap();
    let mut req = n.request();
    (req.v, req.kem_pub) = (None, None);
    assert_eq!(a.begin_pairing(OLD_CODE, &req).err(), Some(Error(OLDER_APP.into())));
    let ap = a.begin_pairing_allowing_older(OLD_CODE, &req, NOW).unwrap();
    assert_eq!(ap.response().v, None);
    // A v2 answer with "v": 3 added fails (the labels and the transcript differ)...
    let mut r = ap.response().clone();
    r.v = Some(3);
    assert!(NewDevice::with_code(OLD_CODE).unwrap().confirm(&r).is_err());
    // ...and as sent it gives a v2 grant; a v3-looking grant is then refused.
    let m = n.confirm(ap.response()).unwrap();
    let g = a.complete_pairing(&ap, &m).unwrap();
    assert!(g.v.is_none() && g.kem_ct.is_none());
    let mut fake = g.clone();
    (fake.v, fake.kem_ct) = (Some(3), Some("00".repeat(KEM_CIPHERTEXT_LEN)));
    assert!(n.accept(&fake).is_err());
    assert_eq!(n.accept(&g).unwrap().keyring.drive_key, a.keyring.drive_key);

    // After 30 June 2027 v2 is refused everywhere; codes for older apps are unmarked.
    assert!(v2_allowed(V2_SUNSET_MS - 1) && !v2_allowed(V2_SUNSET_MS));
    assert_eq!(NewDevice::begin_allowing_older(V2_SUNSET_MS).err(), Some(Error(V2_ENDED.into())));
    assert!((0..64).all(|_| !marked(&NewDevice::begin_allowing_older(NOW).unwrap().code())));
    assert_eq!(a.begin_pairing_allowing_older(OLD_CODE, &req, V2_SUNSET_MS).err(), Some(Error(V2_ENDED.into())));
    assert!(a.begin_pairing_allowing_older(OLD_CODE, &NewDevice::with_code(OLD_CODE).unwrap().request(), V2_SUNSET_MS).is_ok(), "v3 is not affected");
}

/// v2 as an app from before v3 speaks it: the code of `pair.rs` at aa4d17c, cut to the wire messages, kept here
/// unchanged so "pair with an older app" is checked against the real older protocol, not against itself.
mod v2_app {
    use crate::crypto::{derive, normalize_code, open, random, seal};
    use crate::drive::Drive;
    use crate::keys::*;
    use serde::{Deserialize, Serialize};
    use spake2::{Ed25519Group, Identity, Password, Spake2};
    use x25519_dalek::{PublicKey as BoxPublic, StaticSecret};

    const PROTOCOL: &str = "evolve-drive/pair/v2";
    const LABEL_APPROVER: &str = "evolve-drive v2 pairing confirm: existing device";
    const LABEL_NEW: &str = "evolve-drive v2 pairing confirm: new device";

    #[derive(Clone, Serialize, Deserialize)]
    pub struct PairRequest {
        pub msg: String,
        pub sign_pub: String,
        pub box_pub: String,
    }
    #[derive(Clone, Serialize, Deserialize)]
    pub struct PairResponse {
        pub msg: String,
        pub account_id: String,
        pub approver_device_pub: String,
        pub mac: String,
    }
    #[derive(Clone, Serialize, Deserialize)]
    pub struct PairGrant {
        pub account_id: String,
        pub approver_device_pub: String,
        pub eph_pub: String,
        pub sealed: String,
        pub cert: String,
    }
    #[derive(Serialize, Deserialize)]
    struct Package {
        keyring: Keyring,
        secret_key: String,
    }

    fn hex32(s: &str) -> [u8; 32] {
        hex::decode(s).unwrap().try_into().unwrap()
    }
    fn start(code: &str, side_a: bool) -> (Spake2<Ed25519Group>, Vec<u8>) {
        let pw = Password::new(normalize_code(code).into_bytes());
        let (a, b) = (Identity::new(b"evolve-drive new device"), Identity::new(b"evolve-drive existing device"));
        if side_a { Spake2::<Ed25519Group>::start_a(&pw, &a, &b) } else { Spake2::<Ed25519Group>::start_b(&pw, &a, &b) }
    }
    fn field(out: &mut Vec<u8>, b: &[u8]) {
        out.extend_from_slice(&(b.len() as u32).to_le_bytes());
        out.extend_from_slice(b);
    }
    fn transcript(nameplate: &str, req: &PairRequest, msg_b: &str, account_id: &str, approver: &str) -> Vec<u8> {
        let mut t = Vec::new();
        for f in [PROTOCOL, nameplate, &req.msg, &req.sign_pub, &req.box_pub, msg_b, account_id, approver] {
            field(&mut t, f.as_bytes());
        }
        t
    }
    fn mac(key: &[u8; 32], label: &str, transcript: &[u8]) -> String {
        hex::encode(blake3::keyed_hash(&derive(label, key), transcript).as_bytes())
    }
    fn shared_key(k: &[u8; 32], dh: &[u8], eph_pub: &[u8], new_box_pub: &[u8], transcript: &[u8]) -> [u8; 32] {
        let mut m = k.to_vec();
        m.extend_from_slice(dh);
        m.extend_from_slice(eph_pub);
        m.extend_from_slice(new_box_pub);
        m.extend_from_slice(blake3::hash(transcript).as_bytes());
        derive("evolve-drive v2 pairing seal", &m)
    }
    fn spake_key(state: Spake2<Ed25519Group>, msg: &str) -> [u8; 32] {
        derive("evolve-drive v2 pairing key", &state.finish(&hex::decode(msg).unwrap()).unwrap())
    }

    /// An older app approving: reads the request JSON as it would (unknown fields ignored).
    pub struct Approver {
        key: [u8; 32],
        transcript: Vec<u8>,
        request: PairRequest,
    }
    pub fn approve(d: &Drive, code: &str, request_json: &str) -> (Approver, String) {
        let req: PairRequest = serde_json::from_str(request_json).unwrap();
        let (state, msg_b) = start(code, false);
        let msg_b = hex::encode(msg_b);
        let key = spake_key(state, &req.msg);
        let t = transcript(&normalize_code(code)[..4], &req, &msg_b, &d.account_id(), &d.device_pub());
        let r = PairResponse { msg: msg_b, account_id: d.account_id(), approver_device_pub: d.device_pub(), mac: mac(&key, LABEL_APPROVER, &t) };
        (Approver { key, transcript: t, request: req }, serde_json::to_string(&r).unwrap())
    }
    pub fn grant(d: &Drive, ap: &Approver, new_device_mac: &str) -> Option<String> {
        if mac(&ap.key, LABEL_NEW, &ap.transcript) != new_device_mac {
            return None;
        }
        let new_box = hex32(&ap.request.box_pub);
        let eph = StaticSecret::from(random::<32>());
        let eph_pub = BoxPublic::from(&eph).to_bytes();
        let dh = eph.diffie_hellman(&BoxPublic::from(new_box));
        let key = shared_key(&ap.key, dh.as_bytes(), &eph_pub, &new_box, &ap.transcript);
        let pkg = Package { keyring: d.keyring.clone(), secret_key: d.secret_key.display() };
        let g = PairGrant {
            account_id: d.account_id(),
            approver_device_pub: d.device_pub(),
            eph_pub: hex::encode(eph_pub),
            sealed: hex::encode(seal(&key, d.account_id().as_bytes(), &serde_json::to_vec(&pkg).unwrap())),
            cert: make_cert(&d.keyring, &hex32(&ap.request.sign_pub)),
        };
        Some(serde_json::to_string(&g).unwrap())
    }

    /// An older app as the new device.
    pub struct NewDevice {
        code: String,
        device: DeviceKeys,
        state: Option<Spake2<Ed25519Group>>,
        req: PairRequest,
        confirmed: Option<([u8; 32], Vec<u8>)>,
    }
    pub fn new_device(code: &str) -> NewDevice {
        let (state, msg) = start(code, true);
        let device = DeviceKeys::generate();
        let req = PairRequest { msg: hex::encode(msg), sign_pub: hex::encode(device.sign_pub()), box_pub: hex::encode(device.box_pub()) };
        NewDevice { code: normalize_code(code), device, state: Some(state), req, confirmed: None }
    }
    impl NewDevice {
        pub fn request_json(&self) -> String {
            serde_json::to_string(&self.req).unwrap()
        }
        pub fn confirm(&mut self, response_json: &str) -> Option<String> {
            let r: PairResponse = serde_json::from_str(response_json).unwrap();
            let key = spake_key(self.state.take().unwrap(), &r.msg);
            let t = transcript(&self.code[..4], &self.req, &r.msg, &r.account_id, &r.approver_device_pub);
            if mac(&key, LABEL_APPROVER, &t) != r.mac {
                return None;
            }
            let mine = mac(&key, LABEL_NEW, &t);
            self.confirmed = Some((key, t));
            Some(mine)
        }
        pub fn accept(&self, grant_json: &str) -> Option<[u8; 32]> {
            let g: PairGrant = serde_json::from_str(grant_json).ok()?;
            let (k, t) = self.confirmed.as_ref()?;
            let eph = hex32(&g.eph_pub);
            let dh = self.device.box_secret().diffie_hellman(&BoxPublic::from(eph));
            let key = shared_key(k, dh.as_bytes(), &eph, &self.device.box_pub(), t);
            let pkg: Package = serde_json::from_slice(&open(&key, g.account_id.as_bytes(), &hex::decode(&g.sealed).ok()?).ok()?).ok()?;
            Some(pkg.keyring.drive_key)
        }
    }
}

#[test]
fn pairs_with_an_older_app_only_when_allowed() {
    let a = account();
    // This app as the new device, an older app approving: only with a code made for it (no mark). The older app
    // reads our v3 request and answers in v2.
    let mut n = NewDevice::begin_allowing_older(NOW).unwrap();
    let code = n.code();
    let (old_ap, resp_json) = v2_app::approve(&a, &code, &serde_json::to_string(&n.request()).unwrap());
    let resp: PairResponse = serde_json::from_str(&resp_json).unwrap();
    assert_eq!((resp.v, resp.version()), (None, Ok(2)));
    let m = n.confirm(&resp).unwrap();
    let grant_json = v2_app::grant(&a, &old_ap, &m).expect("the older app accepts our v2 confirmation");
    let b = n.accept(&serde_json::from_str(&grant_json).unwrap()).unwrap();
    assert_eq!(b.keyring.drive_key, a.keyring.drive_key);
    // With an ordinary (marked) code the older app's answer is refused outright.
    let mut n = NewDevice::begin();
    let (_, resp_json) = v2_app::approve(&a, &n.code(), &serde_json::to_string(&n.request()).unwrap());
    assert_eq!(n.confirm(&serde_json::from_str(&resp_json).unwrap()).err(), Some(Error(DOWNGRADED.into())));

    // An older app as the new device, this app approving: refused unless chosen.
    let mut old = v2_app::new_device(OLD_CODE);
    let req: PairRequest = serde_json::from_str(&old.request_json()).unwrap();
    assert_eq!(a.begin_pairing(OLD_CODE, &req).err(), Some(Error(OLDER_APP.into())), "refused unless chosen");
    let ap = a.begin_pairing_allowing_older(OLD_CODE, &req, NOW).unwrap();
    let m = old.confirm(&serde_json::to_string(ap.response()).unwrap()).expect("the older app accepts our v2 answer");
    let g = a.complete_pairing(&ap, &m).unwrap();
    let json = serde_json::to_string(&g).unwrap();
    assert!(!json.contains("\"v\"") && !json.contains("kem_ct"), "a v2 grant is exactly what an older app expects");
    assert_eq!(old.accept(&json), Some(a.keyring.drive_key));
    // An older app whose random code happens to start with the mark (1 in 32) is refused outright; its next code
    // most likely works.
    let old = v2_app::new_device(CODE);
    let req: PairRequest = serde_json::from_str(&old.request_json()).unwrap();
    assert_eq!(a.begin_pairing_allowing_older(CODE, &req, NOW).err(), Some(Error(DOWNGRADED.into())));

    // A wrong code against an older app fails as before.
    let mut n = NewDevice::begin_allowing_older(NOW).unwrap();
    let wrong = format!("{}AAAAAAAA", n.nameplate());
    let (_, resp_json) = v2_app::approve(&a, &wrong, &serde_json::to_string(&n.request()).unwrap());
    assert!(n.confirm(&serde_json::from_str(&resp_json).unwrap()).is_err());
}

/// The v3 grant key, worked out independently: the expected value is HKDF-SHA-256 (RFC 5869) computed with Python's
/// hmac and hashlib from the same inputs (crates/core/tests/vectors/pair-v3.json says how).
#[test]
fn grant_key_matches_the_written_combiner() {
    let k = [0x11u8; 32];
    let ss_x = [0x22u8; 32];
    let ss_m = [0x33u8; 32];
    let transcript = b"transcript";
    let box_pub = [0x44u8; 32];
    let eph_pub = [0x55u8; 32];
    let kem_pub = vec![0x66u8; KEM_PUBLIC_LEN];
    let kem_ct = vec![0x77u8; KEM_CIPHERTEXT_LEN];
    let t = grant_hash(transcript, &box_pub, &eph_pub, &kem_pub, &kem_ct);
    let v: serde_json::Value = serde_json::from_str(include_str!("../../tests/vectors/pair-v3.json")).unwrap();
    assert_eq!(hex::encode(t), v["grant_hash"].as_str().unwrap());
    assert_eq!(hex::encode(*grant_key_v3(&k, &ss_x, &ss_m, &t)), v["grant_key"].as_str().unwrap());
    assert_eq!(hex::encode(grant_aad(&t)), v["grant_aad"].as_str().unwrap());
    // Every input changes the key.
    let base = *grant_key_v3(&k, &ss_x, &ss_m, &t);
    assert_ne!(*grant_key_v3(&[0x12; 32], &ss_x, &ss_m, &t), base);
    assert_ne!(*grant_key_v3(&k, &[0x23; 32], &ss_m, &t), base);
    assert_ne!(*grant_key_v3(&k, &ss_x, &[0x34; 32], &t), base);
    assert_ne!(*grant_key_v3(&k, &ss_x, &ss_m, &[0; 32]), base);
    for t2 in [
        grant_hash(b"transcripT", &box_pub, &eph_pub, &kem_pub, &kem_ct),
        grant_hash(transcript, &[0x45; 32], &eph_pub, &kem_pub, &kem_ct),
        grant_hash(transcript, &box_pub, &[0x56; 32], &kem_pub, &kem_ct),
        grant_hash(transcript, &box_pub, &eph_pub, &kem_pub[1..], &kem_ct),
        grant_hash(transcript, &box_pub, &eph_pub, &kem_pub, &kem_ct[1..]),
    ] {
        assert_ne!(t2, t);
    }
}

#[test]
fn the_v2_transcript_is_unchanged() {
    // An older app computes this transcript; the v2 path must produce the same bytes from a v3 request.
    let n = NewDevice::with_code(CODE).unwrap();
    let req = n.request();
    let t = transcript(Version::V2, "ABCD", &req, "bb", "acct", "appr");
    let mut expected = Vec::new();
    for f in ["evolve-drive/pair/v2", "ABCD", &req.msg, &req.sign_pub, &req.box_pub, "bb", "acct", "appr"] {
        field(&mut expected, f.as_bytes());
    }
    assert_eq!(t, expected);
    let t3 = transcript(Version::V3, "ABCD", &req, "bb", "acct", "appr");
    assert!(t3.starts_with(&[20, 0, 0, 0]) && t3[4..24] == *b"evolve-drive/pair/v3");
    assert!(t3.windows(64).any(|w| w == req.kem_pub.as_ref().unwrap()[..64].as_bytes()));
}
