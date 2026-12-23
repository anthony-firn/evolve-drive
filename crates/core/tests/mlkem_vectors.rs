//! ML-KEM-1024, the KEM of pairing v3 (vendored libcrux-ml-kem), against NIST ACVP known answers.

include!("common/mlkem_acvp.rs");

#[test]
fn ml_kem_1024_matches_the_nist_acvp_vectors() {
    check_acvp!(include_str!("vectors/mlkem-acvp.json"), mlkem1024, "ML-KEM-1024", 1568, 3168, 1568);
}

#[test]
fn the_vectors_file_is_the_picked_copy() {
    // The file as scripts/pick_acvp.py writes it from the two NIST ACVP-Server files whose SHA-256 it records
    // (rerun the script to check the picks against NIST).
    use sha2::{Digest, Sha256};
    let file = include_bytes!("vectors/mlkem-acvp.json");
    assert_eq!(hex::encode(Sha256::digest(file)), "24b2237fc91f4a6886a56f8d15e7a4b39bf2a32a21e617009f9755fb98e90608");
}
