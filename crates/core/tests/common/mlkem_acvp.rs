// Checks one ML-KEM parameter set of the vendored libcrux-ml-kem against the NIST ACVP known answers in
// crates/core/tests/vectors/mlkem-acvp.json, which the caller passes (include_str! paths are relative to the calling
// file). Included (`include!`) by the core and node tests, which use ML-KEM-1024 (pairing) and ML-KEM-768 (TLS).
macro_rules! check_acvp {
    ($json:expr, $kem:ident, $set:literal, $ek:literal, $dk:literal, $ct:literal) => {{
        use libcrux_ml_kem::$kem as kem;
        use sha2::{Digest, Sha256};
        fn bytes<const N: usize>(s: &serde_json::Value) -> [u8; N] {
            hex::decode(s.as_str().unwrap()).unwrap().try_into().unwrap()
        }
        fn sha(b: &[u8]) -> String {
            hex::encode(Sha256::digest(b))
        }
        fn lower(s: &serde_json::Value) -> String {
            s.as_str().unwrap().to_lowercase()
        }
        let all: serde_json::Value = serde_json::from_str($json).unwrap();
        let v = &all[$set];
        let mut n = 0;
        for t in v["keyGen"].as_array().unwrap() {
            let (d, z) = (bytes::<32>(&t["d"]), bytes::<32>(&t["z"]));
            let mut seed = [0u8; 64];
            seed[..32].copy_from_slice(&d);
            seed[32..].copy_from_slice(&z);
            let pair = kem::generate_key_pair(seed);
            assert_eq!(sha(pair.pk()), t["ekSha256"].as_str().unwrap(), "keyGen {}: ek", t["tcId"]);
            assert_eq!(sha(pair.sk()), t["dkSha256"].as_str().unwrap(), "keyGen {}: dk", t["tcId"]);
            n += 1;
        }
        for t in v["encapsulation"].as_array().unwrap() {
            let ek = libcrux_ml_kem::MlKemPublicKey::<$ek>::from(&bytes::<$ek>(&t["ek"]));
            assert!(kem::validate_public_key(&ek));
            let (c, k) = kem::encapsulate(&ek, bytes::<32>(&t["m"]));
            assert_eq!(sha(c.as_slice()), t["cSha256"].as_str().unwrap(), "encapsulation {}: c", t["tcId"]);
            assert_eq!(hex::encode(k), lower(&t["k"]), "encapsulation {}: k", t["tcId"]);
            n += 1;
        }
        // Valid ciphertexts, and modified ones that must give the implicit-rejection secret.
        for t in v["decapsulation"].as_array().unwrap() {
            let dk = libcrux_ml_kem::MlKemPrivateKey::<$dk>::from(&bytes::<$dk>(&t["dk"]));
            let c = libcrux_ml_kem::MlKemCiphertext::<$ct>::from(&bytes::<$ct>(&t["c"]));
            assert_eq!(hex::encode(kem::decapsulate(&dk, &c)), lower(&t["k"]), "decapsulation {} ({})", t["tcId"], t["reason"]);
            n += 1;
        }
        // The FIPS 203 encapsulation key check, which is run on every key received from another device or server.
        for t in v["encapsulationKeyCheck"].as_array().unwrap() {
            let ek = libcrux_ml_kem::MlKemPublicKey::<$ek>::from(&bytes::<$ek>(&t["ek"]));
            assert_eq!(kem::validate_public_key(&ek), t["testPassed"].as_bool().unwrap(), "encapsulationKeyCheck {} ({})", t["tcId"], t["reason"]);
            n += 1;
        }
        assert_eq!(n, 35, "every picked case ran");
    }};
}
