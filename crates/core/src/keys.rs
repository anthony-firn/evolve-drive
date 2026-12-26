//! Account keys, device keys, the sealed keyring, device certificates and signed requests.

use crate::crypto::{base32, blake3_hex, ct_eq, derive, group, is_zero, open, random, seal, unbase32};
use crate::error::{err, Error, Result};
use argon2::{Algorithm, Argon2, Params, Version};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use x25519_dalek::{PublicKey as BoxPublic, StaticSecret};
use zeroize::{Zeroize, ZeroizeOnDrop};

/// Hex (de)serialization for fixed-size secrets. The text and bytes made on the way are wiped.
pub(crate) mod hex_bytes {
    use serde::{Deserialize, Deserializer, Serializer};
    use zeroize::Zeroizing;
    pub fn serialize<S: Serializer, const N: usize>(v: &[u8; N], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&Zeroizing::new(hex::encode(v)))
    }
    pub fn deserialize<'de, D: Deserializer<'de>, const N: usize>(d: D) -> Result<[u8; N], D::Error> {
        let s = Zeroizing::new(String::deserialize(d)?);
        let v = Zeroizing::new(hex::decode(s.as_str()).map_err(|_| serde::de::Error::custom("bad key"))?);
        <[u8; N]>::try_from(v.as_slice()).map_err(|_| serde::de::Error::custom("bad key"))
    }
}

/// Shared by every device of one account.
#[derive(Clone, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct Keyring {
    /// Ed25519 seed: certifies devices.
    #[serde(with = "hex_bytes")]
    pub sign_seed: [u8; 32],
    /// X25519 secret reserved for sharing with other accounts (not used in phase 1).
    #[serde(with = "hex_bytes")]
    pub box_secret: [u8; 32],
    /// Root symmetric key. Every file, manifest and update key derives from it.
    #[serde(with = "hex_bytes")]
    pub drive_key: [u8; 32],
}

/// One per device. Never leaves the device.
#[derive(Clone, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct DeviceKeys {
    #[serde(with = "hex_bytes")]
    pub sign_seed: [u8; 32],
    #[serde(with = "hex_bytes")]
    pub box_secret: [u8; 32],
}

impl Keyring {
    pub fn generate() -> Self {
        Keyring { sign_seed: random(), box_secret: random(), drive_key: random() }
    }
    /// A keyring for a derived account (Evolve account spec 2 and 3.2): the signing seed is given, so the account
    /// id follows from it; the box secret and the drive key are random, as in `generate`. An all-zero seed is
    /// refused (a wiped buffer, never a real seed).
    pub fn from_sign_seed(sign_seed: &[u8; 32]) -> Result<Self> {
        if is_zero(sign_seed) {
            return err("the account signing seed is empty");
        }
        Ok(Keyring { sign_seed: *sign_seed, box_secret: random(), drive_key: random() })
    }
    pub fn sign_pub(&self) -> [u8; 32] {
        SigningKey::from_bytes(&self.sign_seed).verifying_key().to_bytes()
    }
    pub fn account_id(&self) -> String {
        account_id_for(&self.sign_pub())
    }
    /// Whether both hold the same three secrets, compared in constant time.
    pub(crate) fn same_secrets(&self, other: &Keyring) -> bool {
        // `&`, not `&&`: all three are always compared.
        ct_eq(&self.sign_seed, &other.sign_seed) & ct_eq(&self.box_secret, &other.box_secret) & ct_eq(&self.drive_key, &other.drive_key)
    }
    /// Subkey for one purpose, e.g. "manifest" or "update".
    pub fn subkey(&self, purpose: &str) -> [u8; 32] {
        derive(&format!("evolve-drive v1 {purpose}"), &self.drive_key)
    }
}

impl DeviceKeys {
    pub fn generate() -> Self {
        DeviceKeys { sign_seed: random(), box_secret: random() }
    }
    pub fn sign_pub(&self) -> [u8; 32] {
        SigningKey::from_bytes(&self.sign_seed).verifying_key().to_bytes()
    }
    pub fn box_pub(&self) -> [u8; 32] {
        BoxPublic::from(&StaticSecret::from(self.box_secret)).to_bytes()
    }
    pub fn box_secret(&self) -> StaticSecret {
        StaticSecret::from(self.box_secret)
    }
}

pub fn account_id_for(sign_pub: &[u8; 32]) -> String {
    blake3_hex(sign_pub)
}

// ---- Secret Key (Emergency Kit) ----

/// Random 128-bit value printed on the Emergency Kit. A node never receives it. Serialized (as hex) only inside
/// device seal v2 (`Drive::seal_device`).
#[derive(Clone, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct SecretKey(#[serde(with = "hex_bytes")] pub [u8; 16]);

impl SecretKey {
    pub fn generate() -> Self {
        SecretKey(random())
    }
    /// 26 characters in dashed groups of five, e.g. `ABCDE-FGHIJ-...`.
    pub fn display(&self) -> String {
        group(&base32(&self.0), 5)
    }
    pub fn parse(s: &str) -> Result<Self> {
        let v = unbase32(s)?;
        if v.len() < 16 {
            return err("secret key too short");
        }
        Ok(SecretKey(v[..16].try_into().unwrap()))
    }
    /// What a node checks before handing out the sealed keyring. Derived, so the node cannot
    /// get the Secret Key from it.
    pub fn recovery_token(&self) -> String {
        hex::encode(derive("evolve-drive v1 node recovery token", &self.0))
    }
}

// ---- Passphrase sealing ----

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct KdfParams {
    pub m_kib: u32,
    pub t: u32,
    pub p: u32,
}

impl KdfParams {
    /// Argon2id, 64 MiB, 3 passes (the same as Evolve Health). New seals should use this.
    pub const DEFAULT: KdfParams = KdfParams { m_kib: 64 * 1024, t: 3, p: 1 };
    /// For tests only.
    pub const FAST: KdfParams = KdfParams { m_kib: 64, t: 1, p: 1 };

    /// The one range check for both seal and open: 8 KiB to 256 MiB, 1 to 10 passes, 1 to 4 lanes. Settings read
    /// from the node or from storage must not exhaust memory or time, and a seal must never be made that the open
    /// side refuses. This bounds cost only and does not judge strength: callers should seal with `DEFAULT`. The node
    /// also applies it to a keyring sent to replace the stored one, so it never stores one that no client opens.
    pub fn check(self) -> Result<()> {
        if !(8..=256 * 1024).contains(&self.m_kib) || !(1..=10).contains(&self.t) || !(1..=4).contains(&self.p) {
            return err("key derivation settings are out of range");
        }
        Ok(())
    }
}

pub fn argon2id(password: &[u8], salt: &[u8], p: KdfParams, out_len: usize) -> Result<Vec<u8>> {
    let params = Params::new(p.m_kib, p.t, p.p, Some(out_len)).map_err(|e| Error(format!("kdf params: {e}")))?;
    let mut out = vec![0u8; out_len];
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password, salt, &mut out)
        .map_err(|e| Error(format!("kdf: {e}")))?;
    Ok(out)
}

/// A blob sealed under passphrase plus Secret Key.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Sealed {
    pub v: u32,
    pub kdf: KdfParams,
    pub salt: String,
    pub ct: String,
}

/// Drive's passphrase rule for `Sealed` v1, kept forever for v1 (Evolve account spec 7, vector H8): Rust
/// `str::trim` (Unicode White_Space), no normalization.
pub fn legacy_passphrase(passphrase: &str) -> &str {
    passphrase.trim()
}

fn passphrase_key(passphrase: &str, sk: &SecretKey, kdf: KdfParams, salt: &[u8]) -> Result<[u8; 32]> {
    let mut stretched = argon2id(legacy_passphrase(passphrase).as_bytes(), salt, kdf, 32)?;
    let mut material = stretched.clone();
    material.extend_from_slice(&sk.0);
    let key = derive("evolve-drive v1 passphrase key", &material);
    stretched.zeroize();
    material.zeroize();
    Ok(key)
}

/// Refuses `kdf` outside `KdfParams::check` before any work, so nothing is sealed that `open_with_passphrase` would
/// refuse. Callers should pass `KdfParams::DEFAULT`.
pub fn seal_with_passphrase(passphrase: &str, sk: &SecretKey, kdf: KdfParams, aad: &str, plaintext: &[u8]) -> Result<Sealed> {
    kdf.check()?;
    let salt: [u8; 16] = random();
    let key = passphrase_key(passphrase, sk, kdf, &salt)?;
    let ct = seal(&key, aad.as_bytes(), plaintext);
    Ok(Sealed { v: 1, kdf, salt: hex::encode(salt), ct: hex::encode(ct) })
}

pub fn open_with_passphrase(passphrase: &str, sk: &SecretKey, aad: &str, sealed: &Sealed) -> Result<Vec<u8>> {
    if sealed.v != 1 {
        return err("unknown sealed format");
    }
    // The parameters come from the node or from storage: a hostile value must not exhaust memory or time.
    sealed.kdf.check()?;
    let salt = hex::decode(&sealed.salt).map_err(|_| Error("bad salt".into()))?;
    let ct = hex::decode(&sealed.ct).map_err(|_| Error("bad ciphertext".into()))?;
    let key = passphrase_key(passphrase, sk, sealed.kdf, &salt)?;
    open(&key, aad.as_bytes(), &ct).map_err(|_| Error("wrong passphrase or Secret Key".into()))
}

// ---- Device certificates and signed requests ----

fn cert_message(account_id: &str, device_sign_pub: &str) -> Vec<u8> {
    format!("evolve-drive/v1/device-cert\n{account_id}\n{device_sign_pub}").into_bytes()
}

/// The account key vouches for a device's signing key. The node stores certs and checks them.
pub fn make_cert(keyring: &Keyring, device_sign_pub: &[u8; 32]) -> String {
    let msg = cert_message(&keyring.account_id(), &hex::encode(device_sign_pub));
    hex::encode(SigningKey::from_bytes(&keyring.sign_seed).sign(&msg).to_bytes())
}

pub fn verify_cert(account_pub: &[u8; 32], device_sign_pub: &[u8; 32], cert: &str) -> Result<()> {
    let msg = cert_message(&account_id_for(account_pub), &hex::encode(device_sign_pub));
    verify(account_pub, &msg, cert)
}

pub fn verify(pubkey: &[u8; 32], msg: &[u8], sig_hex: &str) -> Result<()> {
    let vk = VerifyingKey::from_bytes(pubkey).map_err(|_| Error("bad public key".into()))?;
    let sig: [u8; 64] = hex::decode(sig_hex).ok().and_then(|v| v.try_into().ok()).ok_or_else(|| Error("bad signature".into()))?;
    vk.verify(msg, &Signature::from_bytes(&sig)).map_err(|_| Error("signature check failed".into()))
}

fn request_message(account: &str, method: &str, path: &str, time: u64, body: &[u8]) -> Vec<u8> {
    format!("evolve-drive/v1/request\n{account}\n{method}\n{path}\n{time}\n{}", blake3_hex(body)).into_bytes()
}

/// Header values a device sends with every node request.
#[derive(Clone, Debug)]
pub struct RequestAuth {
    pub account: String,
    pub device: String,
    pub time: u64,
    pub sig: String,
}

impl RequestAuth {
    pub fn headers(&self) -> [(&'static str, String); 4] {
        [
            ("x-evd-account", self.account.clone()),
            ("x-evd-device", self.device.clone()),
            ("x-evd-time", self.time.to_string()),
            ("x-evd-sig", self.sig.clone()),
        ]
    }
}

/// `path` includes the query string exactly as sent.
pub fn sign_request(dev: &DeviceKeys, account: &str, method: &str, path: &str, body: &[u8], time: u64) -> RequestAuth {
    let msg = request_message(account, method, path, time, body);
    RequestAuth {
        account: account.to_string(),
        device: hex::encode(dev.sign_pub()),
        time,
        sig: hex::encode(SigningKey::from_bytes(&dev.sign_seed).sign(&msg).to_bytes()),
    }
}

pub fn verify_request(auth: &RequestAuth, method: &str, path: &str, body: &[u8]) -> Result<()> {
    let dev: [u8; 32] = hex::decode(&auth.device).ok().and_then(|v| v.try_into().ok()).ok_or_else(|| Error("bad device key".into()))?;
    verify(&dev, &request_message(&auth.account, method, path, auth.time, body), &auth.sig)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealed_keyring_needs_both_passphrase_and_secret_key() {
        let kr = Keyring::generate();
        let sk = SecretKey::generate();
        let json = serde_json::to_vec(&kr).unwrap();
        let sealed = seal_with_passphrase("correct horse", &sk, KdfParams::FAST, "k", &json).unwrap();
        let back: Keyring = serde_json::from_slice(&open_with_passphrase("correct horse", &sk, "k", &sealed).unwrap()).unwrap();
        assert_eq!(back.drive_key, kr.drive_key);
        assert_eq!(back.account_id(), kr.account_id());
        assert!(open_with_passphrase("wrong", &sk, "k", &sealed).is_err());
        assert!(open_with_passphrase("correct horse", &SecretKey::generate(), "k", &sealed).is_err());
        assert!(open_with_passphrase("correct horse", &sk, "other", &sealed).is_err());
        let mut tampered = sealed.clone();
        let mut ct = hex::decode(&tampered.ct).unwrap();
        ct[30] ^= 1;
        tampered.ct = hex::encode(ct);
        assert!(open_with_passphrase("correct horse", &sk, "k", &tampered).is_err());
        // Settings read from a hostile node are clamped before any work is done.
        for kdf in [KdfParams { m_kib: 4 * 1024 * 1024, ..sealed.kdf }, KdfParams { t: 11, ..sealed.kdf }, KdfParams { p: 5, ..sealed.kdf }, KdfParams { t: 0, ..sealed.kdf }] {
            let hostile = Sealed { kdf, ..sealed.clone() };
            assert!(open_with_passphrase("correct horse", &sk, "k", &hostile).unwrap_err().0.contains("out of range"));
        }
        let kit = sk.display();
        assert_eq!(SecretKey::parse(&kit.to_lowercase()).unwrap().0, sk.0);
    }

    #[test]
    fn kdf_range_ends_are_exact() {
        // Seal and open share this check; the top end is tested here, not by running Argon2 at 256 MiB.
        let ok = |m_kib, t, p| KdfParams { m_kib, t, p }.check().is_ok();
        assert!(ok(8, 1, 1) && ok(256 * 1024, 10, 4) && ok(256 * 1024, 1, 1) && ok(8, 10, 1) && ok(8, 1, 4));
        assert!(KdfParams::DEFAULT.check().is_ok() && KdfParams::FAST.check().is_ok());
        for (m_kib, t, p) in [(7, 1, 1), (256 * 1024 + 1, 1, 1), (8, 0, 1), (8, 11, 1), (8, 1, 0), (8, 1, 5), (0, 0, 0), (u32::MAX, u32::MAX, u32::MAX)] {
            assert_eq!(KdfParams { m_kib, t, p }.check().unwrap_err().0, "key derivation settings are out of range");
        }
    }

    #[test]
    fn certs_and_requests() {
        let kr = Keyring::generate();
        let dev = DeviceKeys::generate();
        let cert = make_cert(&kr, &dev.sign_pub());
        assert!(verify_cert(&kr.sign_pub(), &dev.sign_pub(), &cert).is_ok());
        assert!(verify_cert(&kr.sign_pub(), &DeviceKeys::generate().sign_pub(), &cert).is_err());
        let a = sign_request(&dev, &kr.account_id(), "PUT", "/v1/x?a=1", b"body", 1000);
        assert!(verify_request(&a, "PUT", "/v1/x?a=1", b"body").is_ok());
        assert!(verify_request(&a, "PUT", "/v1/x?a=2", b"body").is_err());
        assert!(verify_request(&a, "GET", "/v1/x?a=1", b"body").is_err());
        assert!(verify_request(&a, "PUT", "/v1/x?a=1", b"bodz").is_err());
        let mut late = a.clone();
        late.time = 1001;
        assert!(verify_request(&late, "PUT", "/v1/x?a=1", b"body").is_err());
    }
}
