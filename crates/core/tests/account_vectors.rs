//! Evolve account spec v2.5, the Drive leaf: vectors D1 to D4 and H8 (spec section 8), derived accounts and the
//! passphrase change. `vectors/evolve-account-v1.json` is a byte-for-byte copy of the published vectors file; its
//! values are frozen, so a mismatch is a bug in the code, not in the file. D3 and the D4 account id were published
//! from one BLAKE3 implementation (the reference C code); this run of the Rust `blake3` crate is the second.

use evolve_drive_core::crypto::blake3_hex;
use evolve_drive_core::keys::{legacy_passphrase, open_with_passphrase, seal_with_passphrase, verify_cert, DeviceKeys, Keyring, SecretKey};
use evolve_drive_core::{DeviceKey, Drive, KdfParams, KeyringUpdate, Registration, Sealed};
use hkdf::Hkdf;
use sha2::{Digest, Sha256};
use std::marker::PhantomData;
use zeroize::ZeroizeOnDrop;

const VECTORS: &str = include_str!("vectors/evolve-account-v1.json");
/// SHA-256 of the published file: an edit to the copy fails `vectors_file_is_the_published_copy`.
const VECTORS_SHA256: &str = "12113224fe87e160ca8a7fb4ae5c7a993ba219a31c5b863e6f99821e436f0728";

// Spec section 8 values that the published JSON does not carry.
/// D3: the recovery token of D1 n=0, and `blake3_hex` of its hex text as registered.
const D3_TOKEN: &str = "f121bd306d1cbb063209b2e934f3b26525d70585c42c1b1170b64f2dd8fe83d6";
const D3_RECOVERY_HASH: &str = "99c849f806f6fc22583850a154a63f1ca83aad5a53fe11e5a1a29dcd5baf394b";
/// D4: `account_id`, `blake3_hex` of the D4 public key.
const D4_ACCOUNT_ID: &str = "ad3301a0987c513339cf9e4027d19d4c5f816e74dc113e377f4253c709d676f8";
/// H8: Drive's legacy rule on the H2, H3 and H4 inputs, as UTF-8 hex.
const H8: [(&str, &str); 3] = [("\u{a0}pass", "70617373"), ("\u{feff}pass", "efbbbf70617373"), ("pass\u{85}", "70617373")];

const PASS: &str = "correct horse battery staple";
const NEW_PASS: &str = "a different long passphrase";

/// An account made by `create_account` and `seal_state` before derived accounts existed (commit 6edcecb), with
/// KdfParams::FAST. Throwaway test keys.
const MADE_BY_6EDCECB: &str = r#"{
 "device_pub": "ff7df43492aa2d3c1a73913d540dc257798e17e14cf4c35bc53f404f8d9d0421",
 "device_state": {
  "ct": "4ca30612aafd3c0ed2f97a6ead61eb2707149e9069d90874e0d0f27af924cef683af13acfd54f363b12f1f4d42cc1b72e7cf17c41ae83aceb5849cbd3360aec31d35539b4cfe0ab5070c9d675fcb83886504a10d2d50ae4fd243a60d5f269d6ebffc2f7417e654278f90605e78660cd198cc55eb508bf8f21ea1dd34609013f7b00d82d4f69c8a9ce15341555a835e80530a769908458919fd45e9c9f68c209febb2bb7c11482657b38aa0db5eb6489cd5237f523962f556b3d52fe03f1106a7ec205540d4e9e1270bda898264c1658ad6f248aa6139fd4e0ae85e529db94686782d62104df47fdfb62bb235356708165f37a0183dc2d427674022e0baba4c0060032671031199023b5464db586d6f97ad58c7c9c5434fb16adb1c04a3e10ec653bd7cda46f984dbfd8cf18bd3144e57745564b47f1be73d763f47d4362facd2575126c5f2b9189e32b9055fbe4d6070432469d5604db30767b947c550ee1a51426ef20cb174481892f4931136aed842ada3d5a968fc43c84db916c150b43892213b55fe2656e303b3e650334d15b044cf0b2cba8c546ef13c0266ac522201e8b73d6b244970be23321d32d74d53b3fc50a81d5dad909fc333b85d0b46a8767014f06074d7700a8d5dab1c3df1",
  "kdf": { "m_kib": 64, "p": 1, "t": 1 },
  "salt": "8350baf5ab95a3d074babed6103b5967",
  "v": 1
 },
 "keyring": {
  "box_secret": "33b844784ac7da84d1ddee20dd054732f9c4a18ccb3d2df95d08fcebce84df0c",
  "drive_key": "267d8380f822d4400bad67e9170b18b3c9afda0c807eca3c41c67db2cbaa9a74",
  "sign_seed": "0d8f08d89023f630ff1185b65451a71c056fe7ff110624ee4132ea8c72e14111"
 },
 "local_passphrase": "local pass phrase",
 "passphrase": "a long passphrase",
 "registration": {
  "account_id": "44175ce0e2aa21f29e08c6161b3b7625be69b26a0a9ade330f8d17445141bcb6",
  "account_pub": "851614222058f378eb01a1cfc0ddac9c74c400c260388adf7c1901273e03eec7",
  "cert": "57386695be7bf6a06a13bc20488e0167fbffe5037bccaa726407e33af92af325d3cee03260549f279d48f55632e8dd6982e128fc971dfc6fad623a7f85205107",
  "device_pub": "ff7df43492aa2d3c1a73913d540dc257798e17e14cf4c35bc53f404f8d9d0421",
  "recovery_hash": "91d1eda311b40dd54a09891df728a8197f04b7e75ceb115f21b7fe6c1de39bd7",
  "sealed_keyring": {
   "ct": "1471242a118009e5ec4d1e885ba5c67573383a96fc8249c56e55da1e23806504c2a1b14a7dbb035ea9e3a4bd590e8e3709ebd103265d51a683581bd7bcd236f136c3608d4f8b8bbcdbbf5185b4e925e03aeaab214aafe3eb36d90a60348d4ec54b9bc33c61e21527f73a8ccf92002c9c29ca86a366cc9c9bac658c89cabd67a27763337db17b6e854da4888cc38a096a2c4e022187ab8107dea21f03f7914df58b40a05bf4ee01baa37b1b601e296676502022786d0486a547257e29535b080d1e5f5bde1322ff8916563e719b76b58e302e792611dca5186e501403d5f71bdcdf39314ba5130d75b4556507cac2c524e104cad67dc4a2771b5d8ef40978291460db813966872a203220edf2c7eb3d898bc989c6d54943",
   "kdf": { "m_kib": 64, "p": 1, "t": 1 },
   "salt": "e7bc48937960d7bc6677aca79fe1d1b3",
   "v": 1
  }
 },
 "secret_key": "PBNCK-7RBUM-VB4GN-F6DXB-OI72K-M"
}"#;

fn vector(name: &str) -> String {
    let all: serde_json::Value = serde_json::from_str(VECTORS).unwrap();
    all[name].as_str().unwrap_or_else(|| panic!("vector {name} missing")).to_string()
}

fn hkdf(ikm: &[u8], info: &str, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    Hkdf::<Sha256>::new(None, ikm).expand(info.as_bytes(), &mut out).unwrap();
    out
}

fn r0() -> [u8; 32] {
    std::array::from_fn(|i| i as u8)
}

fn s_drive() -> Vec<u8> {
    hkdf(&r0(), "evolve/v1/drive/seed", 32)
}

fn h32(s: &str) -> [u8; 32] {
    hex::decode(s).unwrap().try_into().unwrap()
}

/// D1 n=0 as a Drive Secret Key.
fn d1_key() -> SecretKey {
    SecretKey(hex::decode(vector("D1 drive sk n0")).unwrap().try_into().unwrap())
}

/// The D4 account signing seed.
fn d4_seed() -> [u8; 32] {
    h32(&vector("D4 drive sign seed n0"))
}

/// An error message must not carry any of `secrets`, in its text or its Debug form.
fn assert_no_secret(e: &evolve_drive_core::Error, secrets: &[&str]) {
    for text in [e.to_string(), format!("{e:?}")] {
        for s in secrets.iter().filter(|s| !s.is_empty()) {
            assert!(!text.contains(s), "error {text:?} carries a secret");
        }
    }
}

/// Whether `T` implements `Debug`, decided at compile time: the inherent const exists only when the bound holds, and
/// otherwise the blanket trait's const answers.
macro_rules! implements_debug {
    ($t:ty) => {{
        #[allow(dead_code)]
        trait NoDebug {
            const DEBUG: bool = false;
        }
        impl<T: ?Sized> NoDebug for T {}
        struct Probe<T: ?Sized>(PhantomData<T>);
        #[allow(dead_code)]
        impl<T: ?Sized + std::fmt::Debug> Probe<T> {
            const DEBUG: bool = true;
        }
        <Probe<$t>>::DEBUG
    }};
}

fn zeroized_on_drop<T: ZeroizeOnDrop>() {}

#[test]
fn vectors_file_is_the_published_copy() {
    assert_eq!(hex::encode(Sha256::digest(VECTORS.as_bytes())), VECTORS_SHA256);
}

#[test]
fn d1_drive_kit_secret_keys() {
    // The IKM is S_drive(R0) (B2, equal to A1; A2: a salt of 32 zero bytes gives the same key).
    let sd = s_drive();
    assert_eq!(hex::encode(&sd), vector("B drive R0"));
    assert_eq!(hex::encode(&sd), vector("A1"));
    let mut a2 = [0u8; 32];
    Hkdf::<Sha256>::new(Some(&[0u8; 32]), &r0()).expand(b"evolve/v1/drive/seed", &mut a2).unwrap();
    assert_eq!(hex::encode(a2), vector("A2"));
    for n in [0, 1] {
        assert_eq!(hex::encode(hkdf(&sd, &format!("evolve/v1/drive/{n}/kit-secret-key"), 16)), vector(&format!("D1 drive sk n{n}")));
    }
}

#[test]
fn d2_display_form() {
    let sk = d1_key();
    let shown = vector("D2 drive display n0");
    assert_eq!(sk.display(), shown);
    for typed in [shown.clone(), shown.to_lowercase(), shown.replace('-', " ")] {
        assert_eq!(SecretKey::parse(&typed).unwrap().0, sk.0);
    }
}

#[test]
fn d3_recovery_token_and_registered_hash() {
    let token = d1_key().recovery_token();
    assert_eq!(token, D3_TOKEN);
    assert_eq!(blake3_hex(token.as_bytes()), D3_RECOVERY_HASH);
}

#[test]
fn d4_signing_seed_public_key_and_account_id() {
    let seed = hkdf(&s_drive(), "evolve/v1/drive/0/account-sign-seed", 32);
    assert_eq!(hex::encode(&seed), vector("D4 drive sign seed n0"));
    let kr = Keyring::from_sign_seed(&seed.try_into().unwrap()).unwrap();
    assert_eq!(hex::encode(kr.sign_pub()), vector("D4 drive account pub n0"));
    assert_eq!(blake3_hex(&kr.sign_pub()), D4_ACCOUNT_ID);
    assert_eq!(kr.account_id(), D4_ACCOUNT_ID);
}

#[test]
fn derived_account_registers_the_vector_ids_and_reopens() {
    let display = vector("D2 drive display n0");
    let (d, reg) = Drive::create_derived_account(PASS, KdfParams::FAST, d1_key(), &d4_seed()).unwrap();
    assert_eq!((reg.account_id.as_str(), d.account_id().as_str()), (D4_ACCOUNT_ID, D4_ACCOUNT_ID));
    assert_eq!(reg.account_pub, vector("D4 drive account pub n0"));
    assert_eq!(reg.recovery_hash, D3_RECOVERY_HASH);
    assert_eq!(d.recovery_token(), D3_TOKEN);
    assert_eq!(d.secret_key_display(), display);
    assert_eq!(reg.device_pub, d.device_pub());
    verify_cert(&h32(&reg.account_pub), &h32(&reg.device_pub), &reg.cert).unwrap();
    assert_eq!((reg.sealed_keyring.v, reg.sealed_keyring.kdf), (1, KdfParams::FAST));
    // The existing Kit recovery opens it (Drive `ensure` after a 409, spec 3.2).
    let (r, _, _) = Drive::recover(D4_ACCOUNT_ID, &reg.sealed_keyring, PASS, &display).unwrap();
    let (k, rk) = (d.read_key(), r.read_key());
    assert_eq!(rk.sign_seed, d4_seed());
    assert_eq!((rk.box_secret, rk.drive_key), (k.box_secret, k.drive_key));
    assert!(k.box_secret != [0; 32] && k.drive_key != [0; 32] && k.box_secret != k.drive_key && k.drive_key != k.sign_seed);
    // A retried `ensure` reaches the same account id; the content and device keys are new random ones.
    let (d2, reg2) = Drive::create_derived_account(PASS, KdfParams::FAST, d1_key(), &d4_seed()).unwrap();
    assert_eq!((reg2.account_id.as_str(), reg2.recovery_hash.as_str()), (D4_ACCOUNT_ID, D3_RECOVERY_HASH));
    assert_eq!(reg2.account_pub, reg.account_pub);
    assert_ne!(d2.read_key().box_secret, k.box_secret);
    assert_ne!(d2.read_key().drive_key, k.drive_key);
    assert_ne!(reg2.device_pub, reg.device_pub);
    assert_ne!(reg2.sealed_keyring.salt, reg.sealed_keyring.salt);
    // The n=1 Secret Key with its own seed is another account.
    let seed1: [u8; 32] = hkdf(&s_drive(), "evolve/v1/drive/1/account-sign-seed", 32).try_into().unwrap();
    let sk1 = SecretKey(hex::decode(vector("D1 drive sk n1")).unwrap().try_into().unwrap());
    let (_, reg1) = Drive::create_derived_account(PASS, KdfParams::FAST, sk1, &seed1).unwrap();
    assert_ne!(reg1.account_id, D4_ACCOUNT_ID);
    assert_ne!(reg1.recovery_hash, D3_RECOVERY_HASH);
}

#[test]
fn derived_account_refuses_empty_inputs_and_short_passphrases() {
    assert!(Keyring::from_sign_seed(&[0; 32]).is_err());
    let errors = [
        Drive::create_derived_account(PASS, KdfParams::FAST, d1_key(), &[0; 32]).err().unwrap(),
        Drive::create_derived_account(PASS, KdfParams::FAST, SecretKey([0; 16]), &d4_seed()).err().unwrap(),
        Drive::create_derived_account("short", KdfParams::FAST, d1_key(), &d4_seed()).err().unwrap(),
        Drive::create_derived_account("   seven   ", KdfParams::FAST, d1_key(), &d4_seed()).err().unwrap(),
    ];
    let (seed, sk, display) = (hex::encode(d4_seed()), vector("D1 drive sk n0"), vector("D2 drive display n0"));
    for e in &errors {
        assert_no_secret(e, &[PASS, seed.as_str(), sk.as_str(), display.as_str(), D3_TOKEN]);
    }
}

#[test]
fn random_account_path_is_unchanged() {
    let (a, ra) = Drive::create_account(PASS, KdfParams::FAST).unwrap();
    let (b, rb) = Drive::create_account(PASS, KdfParams::FAST).unwrap();
    for (d, r) in [(&a, &ra), (&b, &rb)] {
        assert_eq!(r.account_id, blake3_hex(&h32(&r.account_pub)));
        assert_eq!((r.account_id.clone(), r.account_pub.clone()), (d.account_id(), hex::encode(d.read_key().sign_pub())));
        assert_eq!(r.recovery_hash, blake3_hex(d.recovery_token().as_bytes()));
        assert_eq!(d.recovery_token(), SecretKey::parse(&d.secret_key_display()).unwrap().recovery_token());
        assert_eq!((r.sealed_keyring.v, r.sealed_keyring.kdf), (1, KdfParams::FAST));
        verify_cert(&h32(&r.account_pub), &h32(&r.device_pub), &r.cert).unwrap();
        let (back, _, _) = Drive::recover(&r.account_id, &r.sealed_keyring, PASS, &d.secret_key_display()).unwrap();
        let (k, bk) = (d.read_key(), back.read_key());
        assert_eq!((bk.sign_seed, bk.box_secret, bk.drive_key), (k.sign_seed, k.box_secret, k.drive_key));
        assert!(Drive::recover(&r.account_id, &r.sealed_keyring, NEW_PASS, &d.secret_key_display()).is_err());
    }
    // Every secret is fresh randomness: nothing repeats between two accounts or matches the derived vector.
    let (ka, kb) = (a.read_key(), b.read_key());
    assert!(ka.sign_seed != kb.sign_seed && ka.box_secret != kb.box_secret && ka.drive_key != kb.drive_key);
    assert!(ka.sign_seed != d4_seed() && kb.sign_seed != d4_seed());
    assert_ne!(a.secret_key_display(), b.secret_key_display());
    assert_ne!(ra.account_id, rb.account_id);
    assert!(Drive::create_account("short", KdfParams::FAST).is_err());
    assert!(Drive::create_account("   seven   ", KdfParams::FAST).is_err());
}

#[test]
fn keyrings_sealed_before_this_change_still_open() {
    let f: serde_json::Value = serde_json::from_str(MADE_BY_6EDCECB).unwrap();
    let s = |p: &str| f.pointer(p).unwrap().as_str().unwrap().to_string();
    let reg: Registration = serde_json::from_value(f["registration"].clone()).unwrap();
    let state: Sealed = serde_json::from_value(f["device_state"].clone()).unwrap();
    let (passphrase, sk) = (s("/passphrase"), s("/secret_key"));
    // Kit recovery from the node's sealed keyring.
    let (r, devpub, cert) = Drive::recover(&reg.account_id, &reg.sealed_keyring, &passphrase, &sk).unwrap();
    assert_eq!(r.account_id(), reg.account_id);
    let k = r.read_key();
    assert_eq!(hex::encode(k.sign_seed), s("/keyring/sign_seed"));
    assert_eq!(hex::encode(k.box_secret), s("/keyring/box_secret"));
    assert_eq!(hex::encode(k.drive_key), s("/keyring/drive_key"));
    verify_cert(&h32(&reg.account_pub), &h32(&devpub), &cert).unwrap();
    assert!(Drive::recover(&reg.account_id, &reg.sealed_keyring, NEW_PASS, &sk).is_err());
    // The local device state.
    let u = Drive::unlock(&state, &s("/local_passphrase"), &sk).unwrap();
    assert_eq!((u.device_pub(), u.account_id()), (s("/device_pub"), reg.account_id.clone()));
    assert_eq!(hex::encode(u.read_key().drive_key), s("/keyring/drive_key"));
    // The registration still checks out: certificate and recovery hash.
    verify_cert(&h32(&reg.account_pub), &h32(&reg.device_pub), &reg.cert).unwrap();
    assert_eq!(reg.recovery_hash, blake3_hex(SecretKey::parse(&sk).unwrap().recovery_token().as_bytes()));
    // And an old keyring takes a new passphrase: version 0 (absent on the node) becomes 1.
    let up = u.change_passphrase(&reg.sealed_keyring, 0, &passphrase, NEW_PASS, KdfParams::FAST).unwrap();
    assert_eq!(up.version, 1);
    let (n, _, _) = Drive::recover(&reg.account_id, &up.sealed_keyring, NEW_PASS, &sk).unwrap();
    assert_eq!(hex::encode(n.read_key().drive_key), s("/keyring/drive_key"));
}

#[test]
fn v1_to_v2_migration_keeps_keys() {
    // The device state an earlier web app stored (v1: opened with the local passphrase plus the Secret Key, which it kept
    // in plain text beside it), migrated as the page does at the next unlock: open v1, seal v2, store, read it back and
    // open it with the passphrase alone.
    let f: serde_json::Value = serde_json::from_str(MADE_BY_6EDCECB).unwrap();
    let s = |p: &str| f.pointer(p).unwrap().as_str().unwrap().to_string();
    let reg: Registration = serde_json::from_value(f["registration"].clone()).unwrap();
    let state: Sealed = serde_json::from_value(f["device_state"].clone()).unwrap();
    let (local, sk) = (s("/local_passphrase"), s("/secret_key"));
    let mut old = Drive::unlock(&state, &local, &sk).unwrap();
    let json = serde_json::to_string(&old.seal_device(&local, KdfParams::FAST).unwrap()).unwrap();
    let n = Drive::unlock_v2(&serde_json::from_str(&json).unwrap(), &local).unwrap();
    // The same account, device keys, Secret Key and drive key: the node and the Emergency Kit see no change.
    assert_eq!((n.account_id(), n.device_pub()), (reg.account_id.clone(), s("/device_pub")));
    assert_eq!((n.secret_key_display(), n.recovery_token()), (sk.clone(), old.recovery_token()));
    let k = n.read_key();
    assert_eq!(hex::encode(k.sign_seed), s("/keyring/sign_seed"));
    assert_eq!(hex::encode(k.box_secret), s("/keyring/box_secret"));
    assert_eq!(hex::encode(k.drive_key), s("/keyring/drive_key"));
    assert_eq!(n.device_key().unwrap().0, old.device_key().unwrap().0);
    // The device signs exactly as before (Ed25519 signatures are deterministic), so the node knows it.
    assert_eq!(n.sign("PUT", "/v1/accounts/x/updates", b"body", 7).sig, old.sign("PUT", "/v1/accounts/x/updates", b"body", 7).sig);
    let (r, _, _) = Drive::recover(&reg.account_id, &reg.sealed_keyring, &s("/passphrase"), &n.secret_key_display()).unwrap();
    assert_eq!(hex::encode(r.read_key().drive_key), s("/keyring/drive_key"));
    // The Secret Key is inside the seal and cannot be read there in any form.
    for needle in [sk.clone(), sk.replace('-', ""), sk.to_lowercase(), hex::encode(SecretKey::parse(&sk).unwrap().0)] {
        assert!(!json.contains(&needle), "the Secret Key is readable in the v2 seal");
    }
    assert!(Drive::unlock_v2(&serde_json::from_str(&json).unwrap(), "not the local passphrase").is_err());
    // The v1 copy still opens (kept for one release), and v1 states, old and new, carry no Secret Key.
    assert!(Drive::unlock(&state, &local, &sk).is_ok());
    let fields = |st: &Sealed| -> Vec<String> {
        let v: serde_json::Value = serde_json::from_slice(&open_with_passphrase(&local, &SecretKey::parse(&sk).unwrap(), "evolve-drive/v1/device-state", st).unwrap()).unwrap();
        v.as_object().unwrap().keys().cloned().collect()
    };
    assert_eq!(fields(&state), ["device", "keyring"]);
    assert_eq!(fields(&n.seal_state(&local, KdfParams::FAST).unwrap()), ["device", "keyring"]);
}

#[test]
fn change_passphrase_reseals_the_same_keys_and_bumps_the_version() {
    let display = vector("D2 drive display n0");
    let (d, reg) = Drive::create_derived_account(PASS, KdfParams::FAST, d1_key(), &d4_seed()).unwrap();
    let k = d.read_key();
    let up: KeyringUpdate = d.change_passphrase(&reg.sealed_keyring, 0, PASS, NEW_PASS, KdfParams::FAST).unwrap();
    assert_eq!(up.version, 1);
    assert_eq!((up.sealed_keyring.v, up.sealed_keyring.kdf), (1, KdfParams::FAST));
    assert_ne!(up.sealed_keyring.salt, reg.sealed_keyring.salt);
    // The new seal opens with the new passphrase and the same Secret Key, to the same keys and account id.
    let (r, _, _) = Drive::recover(D4_ACCOUNT_ID, &up.sealed_keyring, NEW_PASS, &display).unwrap();
    let rk = r.read_key();
    assert_eq!((rk.sign_seed, rk.box_secret, rk.drive_key), (k.sign_seed, k.box_secret, k.drive_key));
    assert_eq!(r.account_id(), D4_ACCOUNT_ID);
    // Same Secret Key, so the same recovery token and the node's recovery hash still matches.
    assert_eq!((d.secret_key_display(), r.secret_key_display()), (display.clone(), display.clone()));
    assert_eq!(blake3_hex(r.recovery_token().as_bytes()), reg.recovery_hash);
    // The keyring bytes are the same; only the old passphrase stopped opening them.
    let sk = d1_key();
    let before = open_with_passphrase(PASS, &sk, D4_ACCOUNT_ID, &reg.sealed_keyring).unwrap();
    assert_eq!(open_with_passphrase(NEW_PASS, &sk, D4_ACCOUNT_ID, &up.sealed_keyring).unwrap(), before);
    assert!(Drive::recover(D4_ACCOUNT_ID, &up.sealed_keyring, PASS, &display).is_err());
    // Each change is one above the version the node holds.
    let up2 = r.change_passphrase(&up.sealed_keyring, up.version, NEW_PASS, "a third long passphrase", KdfParams::FAST).unwrap();
    assert_eq!(up2.version, 2);
    assert_eq!(d.change_passphrase(&reg.sealed_keyring, 41, PASS, NEW_PASS, KdfParams::FAST).unwrap().version, 42);
    assert!(d.change_passphrase(&reg.sealed_keyring, u64::MAX, PASS, NEW_PASS, KdfParams::FAST).is_err());
}

#[test]
fn change_passphrase_fails_closed() {
    let (d, reg) = Drive::create_account(PASS, KdfParams::FAST).unwrap();
    let display = d.secret_key_display();
    let sk = SecretKey::parse(&display).unwrap();
    let aid = d.account_id();
    let plain: serde_json::Value = serde_json::from_slice(&open_with_passphrase(PASS, &sk, &aid, &reg.sealed_keyring).unwrap()).unwrap();
    let seal = |bytes: &[u8]| seal_with_passphrase(PASS, &sk, KdfParams::FAST, &aid, bytes).unwrap();
    let change = |current: &Sealed, old: &str, new: &str| d.change_passphrase(current, 0, old, new, KdfParams::FAST).unwrap_err();
    let mut errors = vec![];
    // A wrong old passphrase.
    let wrong = change(&reg.sealed_keyring, "not the passphrase", NEW_PASS);
    assert_eq!(wrong.0, "wrong passphrase or Secret Key");
    errors.push(wrong);
    // Another account's sealed keyring (its own account id is the AAD).
    let (_, other) = Drive::create_account(PASS, KdfParams::FAST).unwrap();
    errors.push(change(&other.sealed_keyring, PASS, NEW_PASS));
    // A keyring this passphrase and Secret Key open under this account id, but not this device's: all of it, or
    // only the signing seed, or only the drive key, or only the box secret, differs.
    let mut swapped = vec![serde_json::to_vec(&Keyring::generate()).unwrap()];
    for field in ["sign_seed", "drive_key", "box_secret"] {
        let mut v = plain.clone();
        v[field] = hex::encode([7u8; 32]).into();
        swapped.push(serde_json::to_vec(&v).unwrap());
    }
    for bytes in &swapped {
        let e = change(&seal(bytes), PASS, NEW_PASS);
        assert_eq!(e.0, "the stored keyring is not this device's keyring");
        errors.push(e);
    }
    // Plaintext that opens but is not a keyring: the message must not quote it.
    let unreadable = change(&seal(b"\"0123abcd-not-a-keyring\""), PASS, NEW_PASS);
    assert!(!unreadable.0.contains("0123abcd"));
    errors.push(unreadable);
    // A new passphrase under the floor; settings a hostile node could send; a damaged ciphertext.
    errors.push(change(&reg.sealed_keyring, PASS, "short"));
    let hostile = Sealed { kdf: KdfParams { m_kib: 4 * 1024 * 1024, t: 1, p: 1 }, ..reg.sealed_keyring.clone() };
    errors.push(change(&hostile, PASS, NEW_PASS));
    // A seal format this code does not know (v 2), and a salt that is not hex.
    let v2 = change(&Sealed { v: 2, ..reg.sealed_keyring.clone() }, PASS, NEW_PASS);
    assert_eq!(v2.0, "unknown sealed format");
    errors.push(v2);
    let bad_salt = change(&Sealed { salt: "zz".repeat(16), ..reg.sealed_keyring.clone() }, PASS, NEW_PASS);
    assert_eq!(bad_salt.0, "bad salt");
    errors.push(bad_salt);
    let mut ct = hex::decode(&reg.sealed_keyring.ct).unwrap();
    ct[40] ^= 1;
    errors.push(change(&Sealed { ct: hex::encode(ct), ..reg.sealed_keyring.clone() }, PASS, NEW_PASS));
    let k = d.read_key();
    let held = [display.replace('-', ""), hex::encode(sk.0), d.recovery_token(), hex::encode(k.sign_seed), hex::encode(k.box_secret), hex::encode(k.drive_key)];
    let mut secrets = vec![PASS, NEW_PASS, "not the passphrase", display.as_str()];
    secrets.extend(held.iter().map(String::as_str));
    for e in &errors {
        assert_no_secret(e, &secrets);
    }
    // Nothing changed: the old seal still opens with the old passphrase.
    assert!(Drive::recover(&aid, &reg.sealed_keyring, PASS, &display).is_ok());
}

/// Settings `open_with_passphrase` refuses: one past each end of each range. Were a seal not to check them, none
/// would cost more than one 256 MiB Argon2 pass.
const OUT_OF_RANGE: [KdfParams; 6] = [
    KdfParams { m_kib: 7, t: 1, p: 1 },
    KdfParams { m_kib: 256 * 1024 + 1, t: 1, p: 1 },
    KdfParams { m_kib: 64, t: 0, p: 1 },
    KdfParams { m_kib: 64, t: 11, p: 1 },
    KdfParams { m_kib: 64, t: 1, p: 0 },
    KdfParams { m_kib: 64, t: 1, p: 5 },
];

#[test]
fn out_of_range_kdf_settings_are_refused_on_every_seal() {
    let (d, reg) = Drive::create_account(PASS, KdfParams::FAST).unwrap();
    let display = d.secret_key_display();
    let sk = SecretKey::parse(&display).unwrap();
    let aid = d.account_id();
    let k = d.read_key();
    let held = [hex::encode(sk.0), hex::encode(k.sign_seed), hex::encode(k.box_secret), hex::encode(k.drive_key)];
    let mut secrets = vec![PASS, NEW_PASS, "local pass phrase", display.as_str()];
    secrets.extend(held.iter().map(String::as_str));
    for kdf in OUT_OF_RANGE {
        // Each entry point that seals returns an error, so there is no Registration, KeyringUpdate or Sealed for the
        // caller to send to the node or write to storage.
        let errors = [
            Drive::create_account(PASS, kdf).err().unwrap(),
            Drive::create_derived_account(PASS, kdf, d1_key(), &d4_seed()).err().unwrap(),
            d.change_passphrase(&reg.sealed_keyring, 0, PASS, NEW_PASS, kdf).unwrap_err(),
            d.seal_state("local pass phrase", kdf).unwrap_err(),
            seal_with_passphrase(PASS, &sk, kdf, &aid, b"x").unwrap_err(),
        ];
        for e in &errors {
            assert_eq!(e.0, "key derivation settings are out of range", "{kdf:?}");
            assert_no_secret(e, &secrets);
        }
    }
    // The keyring the node holds is untouched: the old passphrase still opens it and an in-range change still works.
    assert!(Drive::recover(&aid, &reg.sealed_keyring, PASS, &display).is_ok());
    assert_eq!(d.change_passphrase(&reg.sealed_keyring, 0, PASS, NEW_PASS, KdfParams::FAST).unwrap().version, 1);
}

#[test]
fn kdf_settings_at_the_range_ends_still_seal_and_open() {
    // The low end of each range and the top of passes and lanes (Argon2 itself needs 8 KiB per lane). The 256 MiB
    // top is checked in keys.rs on the shared check, without running Argon2 at that size.
    let derived_display = vector("D2 drive display n0");
    for kdf in [KdfParams { m_kib: 8, t: 1, p: 1 }, KdfParams { m_kib: 8, t: 10, p: 1 }, KdfParams { m_kib: 32, t: 1, p: 4 }] {
        let (d, reg) = Drive::create_account(PASS, kdf).unwrap();
        let display = d.secret_key_display();
        assert_eq!(reg.sealed_keyring.kdf, kdf);
        assert_eq!(Drive::recover(&reg.account_id, &reg.sealed_keyring, PASS, &display).unwrap().0.account_id(), reg.account_id);
        let (_, dreg) = Drive::create_derived_account(PASS, kdf, d1_key(), &d4_seed()).unwrap();
        assert!(Drive::recover(D4_ACCOUNT_ID, &dreg.sealed_keyring, PASS, &derived_display).is_ok());
        let up = d.change_passphrase(&reg.sealed_keyring, 0, PASS, NEW_PASS, kdf).unwrap();
        assert!(Drive::recover(&reg.account_id, &up.sealed_keyring, NEW_PASS, &display).is_ok());
        let st = d.seal_state("local pass phrase", kdf).unwrap();
        assert_eq!(Drive::unlock(&st, "local pass phrase", &display).unwrap().device_pub(), d.device_pub());
    }
}

#[test]
fn change_passphrase_keeps_fields_it_does_not_know() {
    let (d, reg) = Drive::create_account(PASS, KdfParams::FAST).unwrap();
    let sk = SecretKey::parse(&d.secret_key_display()).unwrap();
    let aid = d.account_id();
    let mut v: serde_json::Value = serde_json::from_slice(&open_with_passphrase(PASS, &sk, &aid, &reg.sealed_keyring).unwrap()).unwrap();
    v["added_by_a_newer_client"] = serde_json::json!({ "x": [1, 2, 3] });
    let plain = serde_json::to_vec(&v).unwrap();
    let newer = seal_with_passphrase(PASS, &sk, KdfParams::FAST, &aid, &plain).unwrap();
    let up = d.change_passphrase(&newer, 3, PASS, NEW_PASS, KdfParams::FAST).unwrap();
    assert_eq!(up.version, 4);
    assert_eq!(open_with_passphrase(NEW_PASS, &sk, &aid, &up.sealed_keyring).unwrap(), plain);
}

#[test]
fn h8_drive_legacy_passphrase_rule() {
    let sk = d1_key();
    for (input, want) in H8 {
        assert_eq!(hex::encode(legacy_passphrase(input).as_bytes()), want, "{input:?}");
        // The seal applies exactly this rule: sealed with the raw input, it opens with the rule's output.
        let sealed = seal_with_passphrase(input, &sk, KdfParams::FAST, "h8", b"x").unwrap();
        let normalized = String::from_utf8(hex::decode(want).unwrap()).unwrap();
        assert_eq!(open_with_passphrase(&normalized, &sk, "h8", &sealed).unwrap(), b"x");
    }
    // U+FEFF is not White_Space in Rust, so it stays: "pass" alone does not open that seal (spec 7: the rules differ).
    let sealed = seal_with_passphrase("\u{feff}pass", &sk, KdfParams::FAST, "h8", b"x").unwrap();
    assert!(open_with_passphrase("pass", &sk, "h8", &sealed).is_err());
}

#[test]
fn secret_holders_have_no_debug_output_and_are_wiped_on_drop() {
    assert!(!implements_debug!(Keyring));
    assert!(!implements_debug!(SecretKey));
    assert!(!implements_debug!(DeviceKeys));
    assert!(!implements_debug!(Drive));
    assert!(!implements_debug!(DeviceKey));
    // The probe does see Debug where it exists.
    assert!(implements_debug!(KeyringUpdate));
    assert!(implements_debug!(Sealed));
    zeroized_on_drop::<Keyring>();
    zeroized_on_drop::<SecretKey>();
    zeroized_on_drop::<DeviceKeys>();
    zeroized_on_drop::<DeviceKey>();
}
