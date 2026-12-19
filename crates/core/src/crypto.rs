//! Small crypto helpers: random bytes, XChaCha20-Poly1305, key derivation, padding, base32.

use crate::error::{err, Error, Result};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};

pub const NONCE_LEN: usize = 24;
pub const TAG_LEN: usize = 16;

pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::getrandom(&mut b).expect("system random number generator");
    b
}

/// Returns `nonce || ciphertext || tag`. `aad` is authenticated but not stored.
pub fn seal(key: &[u8; 32], aad: &[u8], plaintext: &[u8]) -> Vec<u8> {
    let nonce: [u8; NONCE_LEN] = random();
    let ct = XChaCha20Poly1305::new(key.into())
        .encrypt(XNonce::from_slice(&nonce), Payload { msg: plaintext, aad })
        .expect("encryption cannot fail for in-memory buffers");
    let mut out = Vec::with_capacity(NONCE_LEN + ct.len());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    out
}

pub fn open(key: &[u8; 32], aad: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    if data.len() < NONCE_LEN + TAG_LEN {
        return err("ciphertext too short");
    }
    let (nonce, ct) = data.split_at(NONCE_LEN);
    XChaCha20Poly1305::new(key.into())
        .decrypt(XNonce::from_slice(nonce), Payload { msg: ct, aad })
        .map_err(|_| Error("decryption failed: wrong key or tampered data".into()))
}

/// Domain-separated subkey (BLAKE3 key derivation).
pub fn derive(context: &str, material: &[u8]) -> [u8; 32] {
    blake3::derive_key(context, material)
}

pub fn blake3_hex(data: &[u8]) -> String {
    hex::encode(blake3::hash(data).as_bytes())
}

/// Equality for secrets: the time taken depends on the lengths only, not on where the bytes differ.
pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| std::hint::black_box(d | (x ^ y))) == 0
}

/// Whether every byte is zero (a wiped buffer, never a real key), in time that depends on the length only.
pub(crate) fn is_zero(a: &[u8]) -> bool {
    a.iter().fold(0u8, |d, x| std::hint::black_box(d | x)) == 0
}

/// Size bucket for padding. Small items snap to powers of two from 256 bytes to 1 MiB;
/// bigger ones to multiples of 1 MiB. The node learns only the bucket.
pub fn bucket(n: usize) -> usize {
    const MIB: usize = 1 << 20;
    if n > MIB {
        return n.div_ceil(MIB) * MIB;
    }
    n.max(256).next_power_of_two()
}

/// `u32 length || data || zeros`, padded to a bucket. Used for updates and manifests.
pub fn pad_prefixed(data: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(bucket(data.len() + 4));
    v.extend_from_slice(&(data.len() as u32).to_le_bytes());
    v.extend_from_slice(data);
    v.resize(bucket(data.len() + 4), 0);
    v
}

pub fn unpad_prefixed(padded: &[u8]) -> Result<Vec<u8>> {
    if padded.len() < 4 {
        return err("bad padding");
    }
    let n = u32::from_le_bytes(padded[..4].try_into().unwrap()) as usize;
    if 4 + n > padded.len() || padded[4 + n..].iter().any(|b| *b != 0) {
        return err("bad padding");
    }
    Ok(padded[4..4 + n].to_vec())
}

const B32: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

pub fn base32(data: &[u8]) -> String {
    let mut out = String::new();
    let (mut acc, mut bits) = (0u32, 0u32);
    for &b in data {
        acc = (acc << 8) | b as u32;
        bits += 8;
        while bits >= 5 {
            out.push(B32[((acc >> (bits - 5)) & 31) as usize] as char);
            bits -= 5;
        }
    }
    if bits > 0 {
        out.push(B32[((acc << (5 - bits)) & 31) as usize] as char);
    }
    out
}

/// Accepts lower case, spaces and dashes.
pub fn unbase32(s: &str) -> Result<Vec<u8>> {
    let (mut acc, mut bits) = (0u32, 0u32);
    let mut out = Vec::new();
    for c in s.chars().filter(|c| !c.is_whitespace() && *c != '-') {
        let c = c.to_ascii_uppercase() as u8;
        let v = B32.iter().position(|x| *x == c).ok_or_else(|| Error("bad code character".into()))? as u32;
        acc = (acc << 5) | v;
        bits += 5;
        if bits >= 8 {
            out.push((acc >> (bits - 8)) as u8);
            bits -= 8;
        }
    }
    Ok(out)
}

/// Groups of `n` characters separated by dashes.
pub fn group(s: &str, n: usize) -> String {
    s.as_bytes().chunks(n).map(|c| std::str::from_utf8(c).unwrap()).collect::<Vec<_>>().join("-")
}

pub fn normalize_code(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace() && *c != '-').map(|c| c.to_ascii_uppercase()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_roundtrip_and_tamper() {
        let k = random::<32>();
        let ct = seal(&k, b"ctx", b"hello");
        assert_eq!(open(&k, b"ctx", &ct).unwrap(), b"hello");
        assert!(open(&k, b"other", &ct).is_err(), "aad is bound");
        assert!(open(&random::<32>(), b"ctx", &ct).is_err(), "wrong key");
        for i in 0..ct.len() {
            let mut bad = ct.clone();
            bad[i] ^= 1;
            assert!(open(&k, b"ctx", &bad).is_err(), "flip at {i}");
        }
        assert!(open(&k, b"ctx", &ct[..10]).is_err());
    }

    #[test]
    fn padding_roundtrip() {
        for n in [0usize, 1, 100, 252, 253, 5000, (1 << 20) - 5, 1 << 20, (1 << 20) + 1] {
            let data = vec![7u8; n];
            let p = pad_prefixed(&data);
            assert_eq!(p.len(), bucket(n + 4));
            assert_eq!(unpad_prefixed(&p).unwrap(), data);
        }
        assert_eq!(pad_prefixed(b"a").len(), pad_prefixed(b"abcdefghij").len());
    }

    #[test]
    fn constant_time_helpers() {
        assert!(ct_eq(b"", b"") && ct_eq(&[1, 2, 3], &[1, 2, 3]));
        assert!(!ct_eq(&[1, 2, 3], &[1, 2, 4]) && !ct_eq(&[0, 2, 3], &[1, 2, 3]) && !ct_eq(&[1, 2], &[1, 2, 3]));
        assert!(is_zero(&[0; 32]) && is_zero(&[]));
        assert!(!is_zero(&[0, 0, 0, 1]) && !is_zero(&[0x80, 0, 0, 0]));
    }

    #[test]
    fn base32_roundtrip() {
        let k: [u8; 16] = random();
        let s = base32(&k);
        assert_eq!(s.len(), 26);
        assert_eq!(unbase32(&group(&s.to_lowercase(), 5)).unwrap()[..16], k);
    }
}
