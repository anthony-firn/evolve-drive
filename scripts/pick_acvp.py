"""Picks the ML-KEM-768 and ML-KEM-1024 known-answer tests in crates/core/tests/vectors/mlkem-acvp.json from NIST
ACVP-Server (FIPS 203 internal functions). To check that file against NIST, download the two internalProjection.json
files named in its "source" (raw.githubusercontent.com/usnistgov/ACVP-Server/master/gen-val/json-files/...), check
their SHA-256 against "source", and compare:

    python3 -I scripts/pick_acvp.py keyGen.json encapDecap.json | cmp - crates/core/tests/vectors/mlkem-acvp.json

("retrieved" is the date the copy was made; change it in the output if you pick again.) The core test
mlkem_vectors.rs pins the SHA-256 of the picked file."""
import hashlib, json, sys

KEYGEN, ENCDEC = sys.argv[1], sys.argv[2]
def sha(h): return hashlib.sha256(bytes.fromhex(h)).hexdigest()
def file_sha(p): return hashlib.sha256(open(p, 'rb').read()).hexdigest()

kg, ed = json.load(open(KEYGEN)), json.load(open(ENCDEC))
assert kg['vsId'] == 42 and ed['vsId'] == 42
out = {
    "about": "ML-KEM-768 and ML-KEM-1024 known-answer tests picked from NIST ACVP-Server (FIPS 203 internal functions, vsId 42): per parameter set the first 10 keyGen AFT cases, the first 5 encapsulation AFT cases, all 10 decapsulation VAL cases (valid and modified ciphertexts; k is the implicit-rejection secret for the latter) and all 10 encapsulationKeyCheck VAL cases. Cases keep their ACVP tcId; hex as in the source. Outputs fully determined by small inputs are kept as SHA-256 (ekSha256, dkSha256, cSha256). ML-KEM-1024 is the pairing KEM, ML-KEM-768 the one in the X25519MLKEM768 TLS group.",
    "source": {
        "keyGen": {"url": "https://github.com/usnistgov/ACVP-Server/blob/master/gen-val/json-files/ML-KEM-keyGen-FIPS203/internalProjection.json", "sha256": file_sha(KEYGEN)},
        "encapDecap": {"url": "https://github.com/usnistgov/ACVP-Server/blob/master/gen-val/json-files/ML-KEM-encapDecap-FIPS203/internalProjection.json", "sha256": file_sha(ENCDEC)},
    },
    "retrieved": "2026-12-23",
}
for ps in ["ML-KEM-768", "ML-KEM-1024"]:
    sets = {}
    for g in kg['testGroups']:
        if g['parameterSet'] == ps:
            sets['keyGen'] = [{"tcId": t['tcId'], "d": t['d'], "z": t['z'], "ekSha256": sha(t['ek']), "dkSha256": sha(t['dk'])} for t in g['tests'][:10]]
    for g in ed['testGroups']:
        if g['parameterSet'] != ps:
            continue
        f, ts = g['function'], g['tests']
        if f == 'encapsulation':
            sets['encapsulation'] = [{"tcId": t['tcId'], "ek": t['ek'], "m": t['m'], "cSha256": sha(t['c']), "k": t['k']} for t in ts[:5]]
        elif f == 'decapsulation':
            sets['decapsulation'] = [{"tcId": t['tcId'], "dk": t['dk'], "c": t['c'], "k": t['k'], "reason": t['reason']} for t in ts]
        elif f == 'encapsulationKeyCheck':
            sets['encapsulationKeyCheck'] = [{"tcId": t['tcId'], "ek": t['ek'], "testPassed": t['testPassed'], "reason": t['reason']} for t in ts]
    assert len(sets) == 4, (ps, sets.keys())
    out[ps] = sets
json.dump(out, sys.stdout, indent=1)
print()
