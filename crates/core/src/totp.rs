//! Authenticator codes (TOTP, RFC 6238) that a node checks when a device signs in, and recovery codes.
//!
//! A code is HMAC-SHA-1 of the 30-second step under a 32-byte secret, cut to 6 digits: the only settings every
//! authenticator app accepts. SHA-1 is here for that compatibility alone. It is the keyed function of an online check
//! (the node compares a code within one minute either way) and encrypts nothing; it is written below in a few lines
//! and checked against the FIPS 180 and RFC 2202, 4226 and 6238 vectors, so no crate is added for it.
//!
//! The node keeps the secret sealed (XChaCha20-Poly1305) under `key_for(Secret Key)`, which devices send with each code:
//! a copy of the node's disk alone cannot read it, while the running node learns the key when a code arrives (it could
//! skip the check anyway). The Secret Key opens it, so whoever has the Emergency Kit and a copy of the node's disk (a
//! backup) can make codes; setting up a new phone makes a new secret but does not change `key_for`, so a later copy of
//! the disk opens with the same Kit. Recovery codes are 128 random bits each, written like the Secret Key; the node
//! stores only a BLAKE3 derivation of each (random codes need no slow hash).

use crate::crypto::{base32, ct_eq, derive, group, normalize_code, open, random, seal, unbase32};
use crate::error::Result;
use crate::keys::SecretKey;
use zeroize::{Zeroize, Zeroizing};

/// Bytes of a secret.
pub const SECRET_LEN: usize = 32;
/// Seconds per step.
pub const PERIOD: u64 = 30;
/// Recovery codes made at each setup.
pub const RECOVERY_CODES: usize = 10;

const SEAL_CONTEXT: &str = "evolve-drive v2 totp seal";
const RECOVERY_CONTEXT: &str = "evolve-drive v2 recovery code";

fn aad(account: &str) -> Vec<u8> {
    format!("evolve-drive/v2/totp-secret\n{account}").into_bytes()
}

// ---- SHA-1 (FIPS 180-4) and HMAC (RFC 2104), only for codes ----

/// No branch or table lookup depends on the data. Every buffer that held the input is wiped.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476, 0xC3D2_E1F0];
    let mut msg = Zeroizing::new(Vec::with_capacity(data.len() + 72));
    msg.extend_from_slice(data);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64).wrapping_mul(8)).to_be_bytes());
    let mut w = [0u32; 80];
    for block in msg.chunks_exact(64) {
        for (i, word) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i / 20 {
                0 => ((b & c) | (!b & d), 0x5A82_7999),
                1 => (b ^ c ^ d, 0x6ED9_EBA1),
                2 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let t = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(*wi);
            (e, d, c, b, a) = (d, c, b.rotate_left(30), a, t);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e]) {
            *x = x.wrapping_add(y);
        }
    }
    w.zeroize();
    let mut out = [0u8; 20];
    for (o, x) in out.chunks_exact_mut(4).zip(h) {
        o.copy_from_slice(&x.to_be_bytes());
    }
    h.zeroize();
    out
}

fn hmac_sha1(key: &[u8], msg: &[u8]) -> [u8; 20] {
    let mut k = Zeroizing::new([0u8; 64]);
    if key.len() > 64 {
        k[..20].copy_from_slice(&sha1(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    // sized once, so no growth leaves an unwiped copy of the keyed pad behind
    let pad = |x: u8, tail: &[u8]| {
        let mut v = Zeroizing::new(Vec::with_capacity(64 + tail.len()));
        v.extend(k.iter().map(|b| b ^ x));
        v.extend_from_slice(tail);
        v
    };
    let inner = Zeroizing::new(sha1(&pad(0x36, msg)));
    sha1(&pad(0x5c, &*inner))
}

/// RFC 4226 dynamic truncation: 31 bits of HMAC-SHA-1(secret, counter).
fn hotp(secret: &[u8], counter: u64) -> u32 {
    let mut h = hmac_sha1(secret, &counter.to_be_bytes());
    let o = (h[19] & 0x0f) as usize;
    let v = u32::from_be_bytes([h[o] & 0x7f, h[o + 1], h[o + 2], h[o + 3]]);
    h.zeroize();
    v
}

/// The 6-digit code of `step` (seconds since 1970 divided by `PERIOD`).
pub fn code_at(secret: &[u8], step: u64) -> Zeroizing<String> {
    Zeroizing::new(format!("{:06}", hotp(secret, step) % 1_000_000))
}

/// The six digits of a typed code (spaces and dashes ignored), or None if it is not six digits.
fn six_digits(typed: &str) -> Option<Zeroizing<String>> {
    let d = Zeroizing::new(typed.chars().filter(|c| !c.is_whitespace() && *c != '-').collect::<String>());
    (d.len() == 6 && d.bytes().all(|b| b.is_ascii_digit())).then_some(d)
}

/// Whether `typed` has the shape of a 6-digit code (spaces and dashes ignored).
pub fn is_code(typed: &str) -> bool {
    six_digits(typed).is_some()
}

/// A typed recovery code as 26 base32 letters: case, spaces and dashes ignored, and the digits people read for the
/// letters they look like taken as those letters (0 as O, 1 as I, 8 as B; base32 has none of those digits).
fn recovery_letters(typed: &str) -> Option<Zeroizing<String>> {
    let n = Zeroizing::new(normalize_code(typed));
    let n = Zeroizing::new(n.chars().map(|c| match c { '0' => 'O', '1' => 'I', '8' => 'B', c => c }).collect::<String>());
    (n.len() == 26 && n.bytes().all(|b| b.is_ascii_uppercase() || (b'2'..=b'7').contains(&b))).then_some(n)
}

/// Whether `typed` has the shape of a recovery code.
pub fn is_recovery(typed: &str) -> bool {
    recovery_letters(typed).is_some()
}

/// Whether `typed` is a code or a recovery code by its shape. Anything else is a typing slip: a node answers it without
/// trying it, so it costs no try.
pub fn well_formed(typed: &str) -> bool {
    is_code(typed) || is_recovery(typed)
}

/// The step a 6-digit code was made for, when it is the code of step T-1, T or T+1 at `now` (seconds since 1970) and
/// that step is above `last` (the last step accepted with this secret, 0 for none): a code is accepted once, and a
/// second device in the same 30 seconds waits for the next one. All three codes are computed and compared, in time
/// that does not depend on which (if any) matched; of two that match, the later step counts.
pub fn check(secret: &[u8], typed: &str, now: u64, last: u64) -> Option<u64> {
    let typed = six_digits(typed)?;
    let t = now / PERIOD;
    let (mut hit, mut step) = (0u64, 0u64);
    for s in [t.saturating_sub(1), t, t.saturating_add(1)] {
        let m = 0u64.wrapping_sub(u64::from(ct_eq(code_at(secret, s).as_bytes(), typed.as_bytes())));
        step = (step & !m) | (s & m);
        hit |= m;
    }
    (hit != 0 && step > last).then_some(step)
}

// ---- the secret ----

/// A new secret.
pub fn new_secret() -> Zeroizing<[u8; SECRET_LEN]> {
    Zeroizing::new(random())
}

/// The secret as an authenticator app takes it typed in: base32 (RFC 4648 letters), no padding.
pub fn secret_text(secret: &[u8]) -> Zeroizing<String> {
    Zeroizing::new(base32(secret))
}

/// `otpauth://totp/Evolve%20Drive:<node host>?secret=<base32>&issuer=Evolve%20Drive&algorithm=SHA1&digits=6&period=30`.
/// Everything in the host but letters, digits and `-._~` is percent-encoded (a port's `:` becomes `%3A`, so the first
/// `:` stays the one after the issuer).
pub fn otpauth_uri(secret: &[u8], host: &str) -> Zeroizing<String> {
    let host: String = host.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
    Zeroizing::new(format!("otpauth://totp/Evolve%20Drive:{host}?secret={}&issuer=Evolve%20Drive&algorithm=SHA1&digits=6&period=30", *secret_text(secret)))
}

/// totp_key = BLAKE3 derive("evolve-drive v2 totp seal", Secret Key): the key the node seals the secret under. Every
/// device of the account and the Emergency Kit have it; a copy of the node's disk does not.
pub fn key_for(sk: &SecretKey) -> Zeroizing<[u8; 32]> {
    Zeroizing::new(derive(SEAL_CONTEXT, &sk.0))
}

/// `key_for` as hex, from the Secret Key as written on the Emergency Kit (signing in with the Kit, before any key is open).
pub fn key_hex_for(secret_key: &str) -> Result<Zeroizing<String>> {
    Ok(Zeroizing::new(hex::encode(*key_for(&SecretKey::parse(secret_key)?))))
}

/// The secret sealed for the node's disk (hex of nonce, ciphertext and tag), bound to the account.
pub fn seal_secret(key: &[u8; 32], account: &str, secret: &[u8; SECRET_LEN]) -> String {
    hex::encode(seal(key, &aad(account), secret))
}

/// The secret `seal_secret` sealed, or None for any other key, account or text.
pub fn open_secret(key: &[u8; 32], account: &str, sealed: &str) -> Option<Zeroizing<[u8; SECRET_LEN]>> {
    let plain = Zeroizing::new(open(key, &aad(account), &hex::decode(sealed).ok()?).ok()?);
    let mut out = Zeroizing::new([0u8; SECRET_LEN]);
    (plain.len() == SECRET_LEN).then(|| out.copy_from_slice(&plain))?;
    Some(out)
}

// ---- recovery codes ----

/// `RECOVERY_CODES` new recovery codes as shown (26 base32 characters in dashed groups of five, like the Secret Key),
/// and what the node stores for each, in the same order.
pub fn recovery_codes() -> (Vec<Zeroizing<String>>, Vec<String>) {
    (0..RECOVERY_CODES)
        .map(|_| {
            let c = Zeroizing::new(random::<16>());
            (Zeroizing::new(group(&base32(&*c), 5)), hex::encode(derive(RECOVERY_CONTEXT, &*c)))
        })
        .unzip()
}

/// What the node stores for a recovery code as typed (as `is_recovery` reads it): hex of BLAKE3
/// derive("evolve-drive v2 recovery code", its 16 bytes). None if it cannot be one.
pub fn recovery_hash(typed: &str) -> Option<String> {
    let n = recovery_letters(typed)?;
    let bytes = Zeroizing::new(unbase32(&n).ok()?);
    (bytes.len() == 16).then(|| hex::encode(derive(RECOVERY_CONTEXT, &bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_and_hmac_vectors() {
        // FIPS 180-2 Appendix A, and the empty message
        assert_eq!(hex::encode(sha1(b"abc")), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(hex::encode(sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(hex::encode(sha1(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")), "84983e441c3bd26ebaae4aa1f95129e5e54670f1");
        assert_eq!(hex::encode(sha1(&vec![b'a'; 1_000_000])), "34aa973cd4c4daa4f61eeb2bdbad27316534016f");
        // lengths around the padding boundary all differ from each other (each block count is reached)
        let all: std::collections::HashSet<_> = (50..70).map(|n| sha1(&vec![7u8; n])).collect();
        assert_eq!(all.len(), 20);
        // RFC 2202 test cases 1, 2 and 6 (a key longer than a block is hashed first)
        assert_eq!(hex::encode(hmac_sha1(&[0x0b; 20], b"Hi There")), "b617318655057264e28bc0b6fb378c8ef146be00");
        assert_eq!(hex::encode(hmac_sha1(b"Jefe", b"what do ya want for nothing?")), "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79");
        assert_eq!(hex::encode(hmac_sha1(&[0xaa; 80], b"Test Using Larger Than Block-Size Key - Hash Key First")), "aa4ae5e15272d00e95705637ce8a3b55ed402112");
    }

    #[test]
    fn totp_rfc6238_vectors() {
        // RFC 6238 Appendix B (SHA-1 rows), the 8-digit values and the 6 digits an app shows
        let secret = b"12345678901234567890";
        let rows: [(u64, u32); 6] = [(59, 94287082), (1111111109, 7081804), (1111111111, 14050471), (1234567890, 89005924), (2000000000, 69279037), (20000000000, 65353130)];
        for (t, eight) in rows {
            assert_eq!(hotp(secret, t / PERIOD) % 100_000_000, eight, "t={t}");
            assert_eq!(*code_at(secret, t / PERIOD), format!("{:06}", eight % 1_000_000), "t={t}");
        }
        // RFC 4226 Appendix D (HOTP, counters 0 to 9)
        let hotps = ["755224", "287082", "359152", "969429", "338314", "254676", "287922", "162583", "399871", "520489"];
        for (c, want) in hotps.iter().enumerate() {
            assert_eq!(*code_at(secret, c as u64), *want);
        }
    }

    #[test]
    fn totp_32_byte_secret() {
        // A 32-byte secret, as Drive makes; values from Python's hmac and hashlib (an independent implementation)
        let secret = b"12345678901234567890123456789012";
        for (t, want) in [(59u64, "599872"), (1111111109, "138967"), (1111111111, "201283"), (1234567890, "012961"), (2000000000, "931087"), (20000000000, "573920")] {
            assert_eq!(*code_at(secret, t / PERIOD), want, "t={t}");
        }
        let s = new_secret();
        assert_eq!(secret_text(&*s).len(), 52, "256 bits in base32 without padding");
        assert_ne!(*new_secret(), *s);
        // T-1, T and T+1 are accepted, T-2 and T+2 are not; a step at or below the last accepted one is refused
        let now = 1_766_000_000u64;
        let t = now / PERIOD;
        for (s2, ok) in [(t - 2, false), (t - 1, true), (t, true), (t + 1, true), (t + 2, false)] {
            assert_eq!(check(&*s, &code_at(&*s, s2), now, 0), ok.then_some(s2), "step {s2}");
        }
        assert_eq!(check(&*s, &code_at(&*s, t), now, t), None, "the same step again");
        assert_eq!(check(&*s, &code_at(&*s, t), now, t + 1), None, "a later step was already used");
        assert_eq!(check(&*s, &code_at(&*s, t + 1), now, t), Some(t + 1), "the next step after it");
        // spaces and a dash are allowed; anything but six digits is not a code
        let c = code_at(&*s, t);
        assert_eq!(check(&*s, &format!(" {} {} ", &c[..3], &c[3..]), now, 0), Some(t));
        assert_eq!(check(&*s, &format!("{}-{}", &c[..3], &c[3..]), now, 0), Some(t));
        for bad in [c[..5].to_string(), format!("{}0", *c), String::new(), "abcdef".into(), "12345６".into(), "１２３４５６".into()] {
            assert_eq!(check(&*s, &bad, now, 0), None, "{bad:?}");
        }
        assert!(is_code("123 456") && !is_code("ABCDE-FGHIJ") && !is_code("1234567"));
    }

    #[test]
    fn otpauth_uri() {
        let secret: Vec<u8> = (0..32).collect();
        assert_eq!(
            *super::otpauth_uri(&secret, "drive.example.org"),
            "otpauth://totp/Evolve%20Drive:drive.example.org?secret=AAAQEAYEAUDAOCAJBIFQYDIOB4IBCEQTCQKRMFYYDENBWHA5DYPQ&issuer=Evolve%20Drive&algorithm=SHA1&digits=6&period=30"
        );
        assert!(super::otpauth_uri(&secret, "localhost:8787").starts_with("otpauth://totp/Evolve%20Drive:localhost%3A8787?secret="));
        assert!(super::otpauth_uri(&secret, "a b&c?d#e").contains(":a%20b%26c%3Fd%23e?secret="), "nothing in the host can end the label or start a parameter");
    }

    #[test]
    fn recovery_code_format_and_hash() {
        let (shown, hashes) = recovery_codes();
        assert_eq!((shown.len(), hashes.len()), (RECOVERY_CODES, RECOVERY_CODES));
        let distinct: std::collections::HashSet<&String> = hashes.iter().collect();
        assert_eq!(distinct.len(), RECOVERY_CODES);
        for (c, h) in shown.iter().zip(&hashes) {
            let groups: Vec<&str> = c.split('-').collect();
            assert_eq!(groups.iter().map(|g| g.len()).collect::<Vec<_>>(), [5, 5, 5, 5, 5, 1], "{}", **c);
            assert!(c.bytes().all(|b| b == b'-' || b.is_ascii_uppercase() || (b'2'..=b'7').contains(&b)));
            assert_eq!(h.len(), 64);
            assert_eq!(recovery_hash(c).as_ref(), Some(h));
            assert_eq!(recovery_hash(&c.to_lowercase().replace('-', " ")).as_ref(), Some(h), "case, spaces and dashes do not matter");
            // the stored value is a keyed derivation of the 16 bytes, not a plain hash of them or of the text
            let bytes = unbase32(c).unwrap();
            assert_ne!(*h, crate::crypto::blake3_hex(&bytes));
            assert_ne!(*h, crate::crypto::blake3_hex(c.as_bytes()));
            assert!(!is_code(c) && is_recovery(c) && well_formed(c));
            // read as the letters they look like: 0 as O, 1 as I, 8 as B
            let misread = c.replace('O', "0").replace('I', "1").replace('B', "8");
            assert_eq!(recovery_hash(&misread).as_ref(), Some(h), "{misread}");
        }
        for bad in ["", "123456", "ABCDE-FGHIJ-KLMNO-PQRST-UVWXY", "ABCDE-FGHIJ-KLMNO-PQRST-UVWXY-ZZ", "ABCDE-FGHIJ-KLMNO-PQRST-UVWXY-9", "ABCDE-FGHIJ-KLMNO-PQRST-UVWXY-?"] {
            assert_eq!(recovery_hash(bad), None, "{bad:?}");
            assert!(!is_recovery(bad), "{bad:?}");
        }
        // anything else is a slip, not a try
        for slip in ["", "12345", "1234567", "12a456", "hello", "ABCDE-FGHIJ", &"A".repeat(27)] {
            assert!(!well_formed(slip), "{slip:?}");
        }
        assert!(well_formed("123 456") && well_formed("123-456"));
    }

    #[test]
    fn sealed_secret_and_totp_key() {
        let sk = SecretKey::generate();
        let key = key_for(&sk);
        assert_eq!(*key, *key_for(&SecretKey(sk.0)), "the same Secret Key gives the same key on every device");
        assert_eq!(*key_hex_for(&sk.display()).unwrap(), hex::encode(*key));
        assert_ne!(hex::encode(*key), sk.recovery_token(), "not the recovery token the node already sees");
        assert_ne!(*key, *key_for(&SecretKey::generate()));
        let s = new_secret();
        let sealed = seal_secret(&key, "acct", &s);
        assert!(!sealed.contains(&hex::encode(*s)) && !sealed.contains(&*secret_text(&*s)));
        assert_eq!(*open_secret(&key, "acct", &sealed).unwrap(), *s);
        assert!(open_secret(&key, "other", &sealed).is_none(), "bound to the account");
        assert!(open_secret(&key_for(&SecretKey::generate()), "acct", &sealed).is_none(), "another key");
        assert!(open_secret(&key, "acct", "zz").is_none() && open_secret(&key, "acct", "").is_none());
        let short = hex::encode(seal(&key, &aad("acct"), &[1u8; 31]));
        assert!(open_secret(&key, "acct", &short).is_none(), "only 32 bytes are a secret");
    }
}
