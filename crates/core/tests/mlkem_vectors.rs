//! ML-KEM-1024, the KEM of pairing v3 (vendored libcrux-ml-kem), against NIST ACVP known answers.

include!("common/mlkem_acvp.rs");

#[test]
fn ml_kem_1024_matches_the_nist_acvp_vectors() {
    check_acvp!(include_str!("vectors/mlkem-acvp.json"), mlkem1024, "ML-KEM-1024", 1568, 3168, 1568);
}

#[test]
fn the_vectors_file_is_the_picked_copy() {
    // The picked vectors record the SHA-256 of the two ACVP-Server files they came from.
    let v: serde_json::Value = serde_json::from_str(include_str!("vectors/mlkem-acvp.json")).unwrap();
    assert_eq!(v["source"]["keyGen"]["sha256"], "1708c2d54d17a53577cd56694c002ef7a6687baaf05d567a077fee770a56d713");
    assert_eq!(v["source"]["encapDecap"]["sha256"], "42d4cf0816c9998fd43259ffd28773944be096a94dff2140346fa3f6de75f055");
}
