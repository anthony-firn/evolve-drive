//! Root slots, `/v1/roots/...` (Evolve account spec 4.4), on a real node over HTTP: each row of the spec's wire-format
//! table and its order of checks, the slot limits, expiry, rotation, the token's encoding (vector F2), the routes
//! switched off, and the operator command.

use base64::Engine as _;
use evolve_drive_core::keys::KdfParams;
use evolve_drive_core::Drive;
use evolve_drive_node::client::Client;
use evolve_drive_node::store::{Claimed, RootPut, Roots, MAX_ROOT_VERSION};
use evolve_drive_node::{spawn, Config, NodeHandle};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const CODE: &str = "TEST-SETUP-CODE-0001";
/// The node's slot clock starts here in every test (2025-12-19 00:00 UTC); tests move it, nothing sleeps.
const T0: u64 = 1_766_102_400;
const OK: &str = r#"{"ok":true}"#;
const NOT_FOUND: &str = r#"{"error":"not found"}"#;
const BAD_CLAIM: &str = r#"{"error":"bad claim"}"#;
const BAD_ENVELOPE: &str = r#"{"error":"bad envelope"}"#;
const WRONG_CODE: &str = r#"{"error":"wrong setup code"}"#;
const SLOT_EXISTS: &str = r#"{"error":"slot exists"}"#;
const SLOT_LIMIT: &str = r#"{"error":"slot limit"}"#;
const NOT_HIGHER: &str = r#"{"error":"version must increase"}"#;
const TOO_LARGE: &str = r#"{"error":"too large"}"#;

/// A value of the Evolve account vectors (spec 8), as frozen in the core crate.
fn vector(name: &str) -> String {
    let v: Value = serde_json::from_str(include_str!("../../core/tests/vectors/evolve-account-v1.json")).unwrap();
    v[name].as_str().unwrap().to_string()
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

/// A client address no other request used, so the per-client limits stay out of the way unless a test means them.
fn fresh_ip() -> String {
    static N: AtomicU32 = AtomicU32::new(1);
    let n = N.fetch_add(1, Ordering::SeqCst);
    format!("10.{}.{}.{}", 100 + (n >> 16) % 100, (n >> 8) & 255, n & 255)
}

/// Rid `n` (each byte `0xa0 + n`, so its hex text has letters: an upper-case copy differs).
fn rid(n: u8) -> String {
    hex::encode([n.wrapping_add(0xa0); 16])
}

/// Token `n` (each byte `0xb0 + n`, letters in its hex text too).
fn token(n: u8) -> String {
    hex::encode([n.wrapping_add(0xb0); 32])
}

/// What a claim carries: lowercase hex of SHA-256 over the token's 32 bytes.
fn hash(token: &str) -> String {
    hex::encode(Sha256::digest(hex::decode(token).unwrap()))
}

fn claim_body(hash: &str) -> String {
    format!(r#"{{"token_sha256":"{hash}"}}"#)
}

fn b64(b: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

/// A valid envelope (spec 4.2) for `rid` at `version`: the G3 vector's salt, nonce and ciphertext.
fn envelope(rid: &str, version: u64) -> Value {
    json!({
        "format": "evolve-root", "v": 1, "rid": rid, "version": version,
        "kdf": { "alg": "argon2id", "m": 65536, "t": 3, "p": 1, "salt": b64(&(0x10..0x20).collect::<Vec<u8>>()) },
        "norm": "EVN1", "aead": "A256GCM", "nonce": b64(&(0x20..0x2c).collect::<Vec<u8>>()), "ct": vector("G1-G3 ct"),
    })
}

fn env_bytes(rid: &str, version: u64) -> Vec<u8> {
    envelope(rid, version).to_string().into_bytes()
}

struct Reply {
    status: u16,
    body: String,
    headers: Vec<(String, String)>,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    fn sb(&self) -> (u16, &str) {
        (self.status, self.body.as_str())
    }
}

/// One HTTP request, no redirect followed.
fn raw(url: &str, method: &str, path: &str, headers: &[(&str, String)], body: &[u8]) -> Reply {
    let agent = ureq::AgentBuilder::new().redirects(0).build();
    let mut r = agent.request(method, &format!("{url}{path}"));
    for (k, v) in headers {
        r = r.set(k, v);
    }
    let resp = match r.send_bytes(body) {
        Ok(resp) => resp,
        Err(ureq::Error::Status(_, resp)) => resp,
        Err(e) => panic!("{method} {path}: {e}"),
    };
    let headers = resp.headers_names().into_iter().map(|n| (n.clone(), resp.header(&n).unwrap_or_default().to_string())).collect();
    Reply { status: resp.status(), headers, body: resp.into_string().unwrap_or_default() }
}

/// One request written byte for byte (a repeated header), answered with `connection: close`: (status, body).
fn tcp(url: &str, head: &str) -> (u16, String) {
    let host = url.trim_start_matches("http://");
    let mut s = std::net::TcpStream::connect(host).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s.write_all(head.as_bytes()).unwrap();
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    let text = String::from_utf8_lossy(&out).into_owned();
    let status = text.get(9..12).and_then(|c| c.parse().ok()).unwrap_or(0);
    let body = text.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default();
    (status, body)
}

struct Node {
    dir: tempfile::TempDir,
    url: String,
    clock: Arc<AtomicU64>,
    _node: NodeHandle,
}

/// A node with `--roots`, a setup code and room for 10 accounts, its slot clock at `T0`; `f` changes the rest.
fn node_with(f: impl FnOnce(&mut Config)) -> Node {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(AtomicU64::new(T0));
    let mut cfg = Config::new(dir.path().to_path_buf());
    cfg.setup_code = Some(CODE.into());
    cfg.max_accounts = 10;
    cfg.roots = true;
    let c = clock.clone();
    cfg.roots_clock = Arc::new(move || c.load(Ordering::SeqCst));
    f(&mut cfg);
    let node = spawn(cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
    Node { url: node.url(), dir, clock, _node: node }
}

fn node() -> Node {
    node_with(|_| {})
}

impl Node {
    fn at(&self, t: u64) {
        self.clock.store(t, Ordering::SeqCst);
    }
    /// A request from a client address of its own (unless `headers` names one).
    fn req(&self, method: &str, path: &str, headers: &[(&str, String)], body: &[u8]) -> Reply {
        let mut h = headers.to_vec();
        if !h.iter().any(|(k, _)| *k == "x-forwarded-for") {
            h.push(("x-forwarded-for", fresh_ip()));
        }
        raw(&self.url, method, path, &h, body)
    }
    /// A claim with the setup code.
    fn claim(&self, rid: &str, hash: &str) -> Reply {
        self.req("POST", &format!("/v1/roots/{rid}/claim"), &[("x-evd-setup", CODE.into())], claim_body(hash).as_bytes())
    }
    fn put(&self, rid: &str, token: &str, body: &[u8]) -> Reply {
        self.req("PUT", &format!("/v1/roots/{rid}"), &[("x-evr-token", token.into())], body)
    }
    fn get(&self, rid: &str, token: &str) -> Reply {
        self.req("GET", &format!("/v1/roots/{rid}"), &[("x-evr-token", token.into())], b"")
    }
    fn del(&self, rid: &str, token: &str) -> Reply {
        self.req("DELETE", &format!("/v1/roots/{rid}"), &[("x-evr-token", token.into())], b"")
    }
    /// A new account on the node, with its first device (the Drive app's side of a leaf handoff).
    fn account(&self) -> Drive {
        let (d, reg) = Drive::create_account("first sample passphrase", KdfParams::FAST).unwrap();
        Client::new(&self.url).unwrap().register(&d, &reg, CODE).unwrap();
        d
    }
    /// A claim signed by device `d` at `time`.
    fn signed_claim(&self, d: &Drive, rid: &str, body: &[u8], time: u64) -> Reply {
        let path = format!("/v1/roots/{rid}/claim");
        let h: Vec<(&str, String)> = d.sign("POST", &path, body, time).headers().into_iter().collect();
        self.req("POST", &path, &h, body)
    }
}

#[test]
fn claim_put_get_and_delete_answer_as_the_table_says() {
    let n = node();
    let (r, t) = (rid(1), token(1));
    assert_eq!(n.claim(&r, &hash(&t)).sb(), (200, OK));
    // claimed, nothing stored yet: the same 404 as an unknown rid
    assert_eq!(n.get(&r, &t).sb(), (404, NOT_FOUND));
    let body = env_bytes(&r, 1);
    assert_eq!(n.put(&r, &t, &body).sb(), (200, OK));
    let g = n.get(&r, &t);
    assert_eq!((g.status, g.body.as_bytes()), (200, &body[..]));
    assert_eq!(g.header("content-type"), Some("application/json"));
    assert_eq!(g.header("cache-control"), Some("no-store"));
    // stored and served byte for byte: another key order, spaces and a final line break are kept
    let e = envelope(&r, 2);
    let mut keys: Vec<(&String, &Value)> = e.as_object().unwrap().iter().collect();
    keys.reverse();
    let text = format!("{{ {} }}\n", keys.iter().map(|(k, v)| format!("\"{k}\" : {v}")).collect::<Vec<_>>().join(" ,\n "));
    assert_eq!(n.put(&r, &t, text.as_bytes()).sb(), (200, OK));
    assert_eq!(n.get(&r, &t).sb(), (200, text.as_str()));
    // erased: envelope and slot
    assert_eq!(n.del(&r, &t).sb(), (200, OK));
    assert_eq!(n.get(&r, &t).sb(), (404, NOT_FOUND));
    assert_eq!(n.put(&r, &t, &env_bytes(&r, 3)).sb(), (404, NOT_FOUND));
    assert_eq!(n.del(&r, &t).sb(), (404, NOT_FOUND));
    assert!(!n.dir.path().join("roots").join(&r).exists());
    // the rid can be claimed again, and the old token does not open the new slot
    assert_eq!(n.claim(&r, &hash(&token(2))).sb(), (200, OK));
    assert_eq!(n.put(&r, &t, &env_bytes(&r, 1)).sb(), (404, NOT_FOUND));
    assert_eq!(n.put(&r, &token(2), &env_bytes(&r, 1)).sb(), (200, OK));
}

#[test]
fn claims_need_the_setup_code_or_a_device_of_an_account_on_the_node() {
    let n = node();
    let body = claim_body(&hash(&token(1)));
    let path = |r: &str| format!("/v1/roots/{r}/claim");
    // setup-code branch: no code, a wrong one, an empty one, one character short
    for code in [None, Some("WRONG-CODE-000000000"), Some(""), Some("TEST-SETUP-CODE-000")] {
        let h: Vec<(&str, String)> = code.map(|c| ("x-evd-setup", c.to_string())).into_iter().collect();
        assert_eq!(n.req("POST", &path(&rid(1)), &h, body.as_bytes()).sb(), (403, WRONG_CODE), "{code:?}");
    }
    // compared as register compares it: spaces and dashes dropped, letters uppercased
    for (i, code) in ["test-setup-code-0001", "TEST SETUP CODE 0001", " test setup-code - 0001 ", "TestSetupCode0001"].iter().enumerate() {
        let r = n.req("POST", &path(&rid(10 + i as u8)), &[("x-evd-setup", code.to_string())], body.as_bytes());
        assert_eq!(r.sb(), (200, OK), "{code:?}");
    }
    // device branch: a device of an account on this node
    let a = n.account();
    assert_eq!(n.signed_claim(&a, &rid(20), body.as_bytes(), now()).sb(), (200, OK));
    // a device the node does not know (its account is not on this node)
    let stranger = Drive::create_account("other sample passphrase", KdfParams::FAST).unwrap().0;
    assert_eq!(n.signed_claim(&stranger, &rid(21), body.as_bytes(), now()).sb(), (403, r#"{"error":"unknown device"}"#));
    // a signature over another body, or for another path
    let sig = |b: &[u8], p: &str| -> Vec<(&'static str, String)> { a.sign("POST", p, b, now()).headers().into_iter().collect() };
    assert_eq!(n.req("POST", &path(&rid(21)), &sig(b"{}", &path(&rid(21))), body.as_bytes()).sb(), (401, r#"{"error":"bad signature"}"#));
    assert_eq!(n.req("POST", &path(&rid(21)), &sig(body.as_bytes(), &path(&rid(22))), body.as_bytes()).sb(), (401, r#"{"error":"bad signature"}"#));
    // a clock more than 5 minutes off
    assert_eq!(n.signed_claim(&a, &rid(21), body.as_bytes(), now() - 400).sb(), (401, r#"{"error":"clock is off by more than 5 minutes"}"#));
    // a header missing
    let mut h = sig(body.as_bytes(), &path(&rid(21)));
    h.retain(|(k, _)| *k != "x-evd-time");
    assert_eq!(n.req("POST", &path(&rid(21)), &h, body.as_bytes()).sb(), (401, r#"{"error":"missing auth header"}"#));
    // an account id that is not one
    let mut h = sig(body.as_bytes(), &path(&rid(21)));
    for (k, v) in h.iter_mut() {
        if *k == "x-evd-account" {
            *v = "NOT-AN-ID".into();
        }
    }
    assert_eq!(n.req("POST", &path(&rid(21)), &h, body.as_bytes()).sb(), (400, r#"{"error":"bad account id"}"#));
    // with device headers the device branch is taken: the right setup code beside a bad signature does not help
    let mut h = sig(b"{}", &path(&rid(21)));
    h.push(("x-evd-setup", CODE.into()));
    assert_eq!(n.req("POST", &path(&rid(21)), &h, body.as_bytes()).status, 401);
    // nothing of that was claimed: rid 21 is still free
    assert_eq!(n.signed_claim(&a, &rid(21), body.as_bytes(), now()).sb(), (200, OK));
    // a node without a setup code takes no setup-code claim, whatever is sent
    let closed = node_with(|c| c.setup_code = None);
    assert_eq!(closed.claim(&rid(1), &hash(&token(1))).sb(), (403, WRONG_CODE));
    assert_eq!(closed.req("POST", &path(&rid(1)), &[], body.as_bytes()).sb(), (403, WRONG_CODE));
}

#[test]
fn claims_not_exactly_in_the_form_are_bad_claims() {
    let n = node();
    let h = hash(&token(1));
    let good = claim_body(&h);
    let bodies: Vec<String> = vec![
        String::new(),
        "{}".into(),
        "not json".into(),
        "[]".into(),
        format!(r#"{{"token_sha256":"{}"}}"#, h.to_uppercase()),
        format!(r#"{{"token_sha256":"{}"}}"#, &h[..63]),
        format!(r#"{{"token_sha256":"{h}0"}}"#),
        format!(r#"{{"token_sha256":"{}"}}"#, "g".repeat(64)),
        format!(r#"{{"token_sha256":"{h}","x":1}}"#),
        format!(r#"{{"x":1,"token_sha256":"{h}"}}"#),
        format!(r#"{{"token_sha256":"{h}","token_sha256":"{h}"}}"#),
        format!(r#"{{ "token_sha256": "{h}" }}"#),
        format!("{good}\n"),
        format!(" {good}"),
        format!(r#"["{h}"]"#),
        format!(r#"{{"token_sha256":["{h}"]}}"#),
        format!(r#"{{"token_sha256":"\u00{:x}{}"}}"#, h.as_bytes()[0], &h[1..]),
        format!(r#"{{"TOKEN_SHA256":"{h}"}}"#),
        format!(r#"{{"token_sha256":"{}"}}"#, b64(&hex::decode(&h).unwrap())),
        format!("{good}{}", " ".repeat(2000)),
    ];
    for b in &bodies {
        assert_eq!(n.req("POST", &format!("/v1/roots/{}/claim", rid(1)), &[("x-evd-setup", CODE.into())], b.as_bytes()).sb(), (400, BAD_CLAIM), "{b:?}");
    }
    // rids that are not 32 lowercase hex characters
    for r in [rid(1).to_uppercase(), rid(1)[..31].to_string(), format!("{}0", rid(1)), "g".repeat(32), hex::encode([1u8; 32]), "x".into()] {
        assert_eq!(n.req("POST", &format!("/v1/roots/{r}/claim"), &[("x-evd-setup", CODE.into())], good.as_bytes()).sb(), (400, BAD_CLAIM), "{r}");
    }
    // a wrong setup code comes first, whatever the body and the rid
    assert_eq!(n.req("POST", &format!("/v1/roots/{}/claim", rid(1)), &[("x-evd-setup", "nope".into())], b"{}").sb(), (403, WRONG_CODE));
    assert_eq!(n.req("POST", "/v1/roots/XYZ/claim", &[], good.as_bytes()).sb(), (403, WRONG_CODE));
    // a correctly signed claim with a bad body or rid: 400 after the signature
    let a = n.account();
    assert_eq!(n.signed_claim(&a, &rid(2), b"{}", now()).sb(), (400, BAD_CLAIM));
    assert_eq!(n.signed_claim(&a, "XYZ", good.as_bytes(), now()).sb(), (400, BAD_CLAIM));
    // nothing was claimed
    assert!(Roots::new(n.dir.path()).list().unwrap().is_empty());
    assert_eq!(n.claim(&rid(1), &h).sb(), (200, OK));
    assert_eq!(n.signed_claim(&a, &rid(2), good.as_bytes(), now()).sb(), (200, OK));
}

#[test]
fn a_claimed_rid_is_taken_and_each_owner_holds_at_most_4_slots() {
    let n = node();
    for i in 1..=4 {
        assert_eq!(n.claim(&rid(i), &hash(&token(i))).sb(), (200, OK));
    }
    // a fifth with the setup code
    assert_eq!(n.claim(&rid(5), &hash(&token(5))).sb(), (409, SLOT_LIMIT));
    // a claimed rid is "slot exists", checked before the limit, with any hash, empty or stored
    assert_eq!(n.claim(&rid(1), &hash(&token(9))).sb(), (409, SLOT_EXISTS));
    assert_eq!(n.put(&rid(2), &token(2), &env_bytes(&rid(2), 1)).sb(), (200, OK));
    assert_eq!(n.claim(&rid(2), &hash(&token(2))).sb(), (409, SLOT_EXISTS));
    // accounts are counted apart from the setup code and from each other
    let (a, b) = (n.account(), n.account());
    let body = |i: u8| claim_body(&hash(&token(i)));
    for i in 11..=14 {
        assert_eq!(n.signed_claim(&a, &rid(i), body(i).as_bytes(), now()).sb(), (200, OK));
    }
    assert_eq!(n.signed_claim(&a, &rid(15), body(15).as_bytes(), now()).sb(), (409, SLOT_LIMIT));
    for i in 21..=24 {
        assert_eq!(n.signed_claim(&b, &rid(i), body(i).as_bytes(), now()).sb(), (200, OK));
    }
    assert_eq!(n.signed_claim(&b, &rid(25), body(25).as_bytes(), now()).sb(), (409, SLOT_LIMIT));
    // a rid another owner holds is taken, whoever asks
    assert_eq!(n.signed_claim(&b, &rid(1), body(1).as_bytes(), now()).sb(), (409, SLOT_EXISTS));
    assert_eq!(n.claim(&rid(11), &hash(&token(11))).sb(), (409, SLOT_EXISTS));
    // a DELETE frees a place (slots with an envelope count like empty ones)
    assert_eq!(n.del(&rid(1), &token(1)).sb(), (200, OK));
    assert_eq!(n.claim(&rid(5), &hash(&token(5))).sb(), (200, OK));
    assert_eq!(n.claim(&rid(6), &hash(&token(6))).sb(), (409, SLOT_LIMIT));
    assert_eq!(n.del(&rid(2), &token(2)).sb(), (200, OK));
    assert_eq!(n.claim(&rid(6), &hash(&token(6))).sb(), (200, OK));
    assert_eq!(Roots::new(n.dir.path()).list().unwrap().len(), 12);
}

#[test]
fn without_the_right_token_put_get_and_delete_are_not_found() {
    let n = node();
    let (r, t) = (rid(1), token(1));
    assert_eq!(n.claim(&r, &hash(&t)).status, 200);
    let v1 = env_bytes(&r, 1);
    assert_eq!(n.put(&r, &t, &v1).status, 200);
    let v2 = env_bytes(&r, 2);
    let tokens: Vec<Vec<(&str, String)>> = vec![
        vec![],
        vec![("x-evr-token", t.to_uppercase())],
        vec![("x-evr-token", t[..63].to_string())],
        vec![("x-evr-token", format!("{t}0"))],
        vec![("x-evr-token", format!("{}zz", &t[..62]))],
        vec![("x-evr-token", "g".repeat(64))],
        vec![("x-evr-token", String::new())],
        vec![("x-evr-token", token(2))],
        vec![("x-evr-token", hash(&t))],
        vec![("x-evr-token", b64(&hex::decode(&t).unwrap()))],
        vec![("x-evr-token", format!("{t}{t}"))],
        vec![("x-evd-recovery", t.clone())],
    ];
    for h in &tokens {
        for (method, body) in [("GET", &b""[..]), ("PUT", &v2[..]), ("DELETE", &b""[..])] {
            assert_eq!(n.req(method, &format!("/v1/roots/{r}"), h, body).sb(), (404, NOT_FOUND), "{method} {h:?}");
        }
    }
    // the token twice (even the right one) is not "exactly one token"
    let host = n.url.trim_start_matches("http://").to_string();
    for method in ["GET", "DELETE"] {
        let head = format!("{method} /v1/roots/{r} HTTP/1.1\r\nhost: {host}\r\nx-forwarded-for: {}\r\nx-evr-token: {t}\r\nx-evr-token: {t}\r\nconnection: close\r\n\r\n", fresh_ip());
        assert_eq!(tcp(&n.url, &head), (404, NOT_FOUND.to_string()), "{method}");
    }
    // an unknown rid with a token that opens another slot
    for (method, body) in [("GET", &b""[..]), ("PUT", &env_bytes(&rid(9), 1)[..]), ("DELETE", &b""[..])] {
        assert_eq!(n.req(method, &format!("/v1/roots/{}", rid(9)), &[("x-evr-token", t.clone())], body).sb(), (404, NOT_FOUND));
    }
    // a malformed rid is an unknown one
    for bad in [r.to_uppercase(), r[..31].to_string(), format!("{r}0"), "g".repeat(32)] {
        assert_eq!(n.req("GET", &format!("/v1/roots/{bad}"), &[("x-evr-token", t.clone())], b"").sb(), (404, NOT_FOUND), "{bad}");
    }
    // nothing changed
    assert_eq!(n.get(&r, &t).body.as_bytes(), &v1[..]);
}

#[test]
fn envelopes_are_checked_in_the_order_of_the_table() {
    let n = node();
    let (r, t) = (rid(1), token(1));
    assert_eq!(n.claim(&r, &hash(&t)).status, 200);
    // over 65,536 bytes: 413 (a valid envelope padded with spaces)
    let mut big = env_bytes(&r, 1);
    big.resize(65_537, b' ');
    assert_eq!(n.put(&r, &t, &big).sb(), (413, TOO_LARGE));
    let good = envelope(&r, 1);
    let edit = |f: &dyn Fn(&mut Value)| {
        let mut v = good.clone();
        f(&mut v);
        v.to_string()
    };
    let set = |path: &'static [&'static str], val: Value| {
        edit(&move |v: &mut Value| {
            let mut at = v;
            for p in &path[..path.len() - 1] {
                at = &mut at[*p];
            }
            at[path[path.len() - 1]] = val.clone();
        })
    };
    let drop_key = |path: &'static [&'static str]| {
        edit(&move |v: &mut Value| {
            let mut at = v;
            for p in &path[..path.len() - 1] {
                at = &mut at[*p];
            }
            at.as_object_mut().unwrap().remove(path[path.len() - 1]);
        })
    };
    let sealed = good.to_string();
    let mut cases: Vec<(String, String)> = vec![
        ("unknown top-level field".into(), set(&["extra"], 1.into())),
        ("kdf with an extra key".into(), set(&["kdf", "extra"], 1.into())),
        ("format".into(), set(&["format"], "evolve-root2".into())),
        ("v 2".into(), set(&["v"], 2.into())),
        ("v as text".into(), set(&["v"], "1".into())),
        ("norm".into(), set(&["norm"], "NFC".into())),
        ("aead".into(), set(&["aead"], "A128GCM".into())),
        ("alg".into(), set(&["kdf", "alg"], "argon2i".into())),
        ("version 0".into(), set(&["version"], 0.into())),
        ("negative version".into(), set(&["version"], (-1).into())),
        ("fractional version".into(), set(&["version"], 1.5.into())),
        ("version as text".into(), set(&["version"], "1".into())),
        ("null version".into(), set(&["version"], Value::Null)),
        ("version 2^31".into(), set(&["version"], (1u64 << 31).into())),
        ("version 2^53 - 1".into(), set(&["version"], ((1u64 << 53) - 1).into())),
        ("rid as a number".into(), set(&["rid"], 7.into())),
        ("memory below the clamp".into(), set(&["kdf", "m"], 19_455.into())),
        ("memory above the clamp".into(), set(&["kdf", "m"], 131_073.into())),
        ("one pass".into(), set(&["kdf", "t"], 1.into())),
        ("seven passes".into(), set(&["kdf", "t"], 7.into())),
        ("two lanes".into(), set(&["kdf", "p"], 2.into())),
        ("memory times passes above 393216".into(), edit(&|v: &mut Value| {
            v["kdf"]["m"] = 131_072.into();
            v["kdf"]["t"] = 4.into();
        })),
        ("salt 15 bytes".into(), set(&["kdf", "salt"], b64(&[7; 15]).into())),
        ("salt 17 bytes".into(), set(&["kdf", "salt"], b64(&[7; 17]).into())),
        ("padded salt".into(), set(&["kdf", "salt"], format!("{}==", b64(&[7; 16])).into())),
        ("salt in the standard alphabet".into(), set(&["kdf", "salt"], "+/+/+/+/+/+/+/+/+/+/+w".into())),
        ("salt with stray low bits".into(), set(&["kdf", "salt"], "AAAAAAAAAAAAAAAAAAAAAB".into())),
        ("nonce 11 bytes".into(), set(&["nonce"], b64(&[7; 11]).into())),
        ("nonce 13 bytes".into(), set(&["nonce"], b64(&[7; 13]).into())),
        ("ciphertext shorter than the tag".into(), set(&["ct"], b64(&[7; 15]).into())),
        ("empty ciphertext".into(), set(&["ct"], "".into())),
        ("ciphertext not base64url".into(), set(&["ct"], "not base64!".into())),
        ("kdf as an array (serde reads a struct from one)".into(), set(&["kdf"], json!(["argon2id", 65536, 3, 1, b64(&[7; 16])]))),
        ("kdf null".into(), set(&["kdf"], Value::Null)),
    ];
    for k in ["format", "v", "rid", "version", "kdf", "norm", "aead", "nonce", "ct"] {
        cases.push((format!("no {k}"), drop_key(Box::leak(Box::new([k])))));
    }
    for k in ["alg", "m", "t", "p", "salt"] {
        cases.push((format!("no kdf {k}"), drop_key(Box::leak(Box::new(["kdf", k])))));
    }
    let arr: Vec<Value> = ["format", "v", "rid", "version", "kdf", "norm", "aead", "nonce", "ct"].iter().map(|k| good[*k].clone()).collect();
    cases.push(("the envelope as an array".into(), Value::Array(arr).to_string()));
    cases.push(("a key twice".into(), sealed.replacen('{', r#"{"norm":"EVN1","#, 1)));
    cases.push(("a kdf key twice".into(), sealed.replacen(r#""kdf":{"#, r#""kdf":{"t":3,"#, 1)));
    cases.push(("version past u64".into(), sealed.replacen(r#""version":1"#, r#""version":18446744073709551616"#, 1)));
    cases.push(("not JSON".into(), "version=1".into()));
    cases.push(("empty body".into(), String::new()));
    cases.push(("text after the JSON".into(), format!("{sealed} x")));
    for (what, body) in &cases {
        assert_eq!(n.put(&r, &t, body.as_bytes()).sb(), (400, BAD_ENVELOPE), "{what}: {body}");
    }
    let mut not_utf8 = sealed.clone().into_bytes();
    let at = not_utf8.windows(4).position(|w| w == b"EVN1").unwrap();
    not_utf8[at] = 0xff;
    assert_eq!(n.put(&r, &t, &not_utf8).sb(), (400, BAD_ENVELOPE));
    assert_eq!(n.get(&r, &t).sb(), (404, NOT_FOUND), "nothing was stored");
    // the body's rid differs from the path
    assert_eq!(n.put(&r, &t, &env_bytes(&rid(2), 1)).sb(), (400, r#"{"error":"rid mismatch"}"#));
    assert_eq!(n.put(&r, &t, &env_bytes(&r.to_uppercase(), 1)).sb(), (400, r#"{"error":"rid mismatch"}"#));
    // order: without a valid token, nothing about the body (even over the limit)
    assert_eq!(n.put(&r, &token(2), &big).sb(), (404, NOT_FOUND));
    assert_eq!(n.put(&r, &token(2), b"not json").sb(), (404, NOT_FOUND));
    assert_eq!(n.put(&rid(2), &t, &big).sb(), (404, NOT_FOUND));
    // size before shape; shape before the rid; the rid before the version
    let mut big_junk = b"not json".to_vec();
    big_junk.resize(65_537, b' ');
    assert_eq!(n.put(&r, &t, &big_junk).sb(), (413, TOO_LARGE));
    let other_rid_and_extra = {
        let mut v = envelope(&rid(2), 1);
        v["extra"] = 1.into();
        v.to_string()
    };
    assert_eq!(n.put(&r, &t, other_rid_and_extra.as_bytes()).sb(), (400, BAD_ENVELOPE));
    assert_eq!(n.put(&r, &t, &env_bytes(&r, 5)).sb(), (200, OK));
    assert_eq!(n.put(&r, &t, &env_bytes(&rid(2), 1)).sb(), (400, r#"{"error":"rid mismatch"}"#));
    // exactly 65,536 bytes is stored, byte for byte
    let mut exact = env_bytes(&r, 9);
    exact.resize(65_536, b' ');
    assert_eq!(n.put(&r, &t, &exact).sb(), (200, OK));
    assert_eq!(n.get(&r, &t).body.as_bytes(), &exact[..]);
    // the openers' fast vector settings (G4: m = 19456, t = 2) are inside the clamp
    let g4 = edit(&|v: &mut Value| {
        v["version"] = 10.into();
        v["kdf"]["m"] = 19_456.into();
        v["kdf"]["t"] = 2.into();
    });
    assert_eq!(n.put(&r, &t, g4.as_bytes()).sb(), (200, OK));
}

#[test]
fn versions_must_rise_and_an_equal_version_is_409() {
    let n = node();
    let (r, t) = (rid(1), token(1));
    assert_eq!(n.claim(&r, &hash(&t)).status, 200);
    // the first PUT may carry any version
    let first = env_bytes(&r, 3);
    assert_eq!(n.put(&r, &t, &first).sb(), (200, OK));
    // equal (other bytes), lower: refused, the stored copy stays
    let mut same_version = envelope(&r, 3);
    same_version["nonce"] = b64(&[9; 12]).into();
    assert_eq!(n.put(&r, &t, same_version.to_string().as_bytes()).sb(), (409, NOT_HIGHER));
    assert_eq!(n.put(&r, &t, &first).sb(), (409, NOT_HIGHER));
    for v in [2, 1] {
        assert_eq!(n.put(&r, &t, &env_bytes(&r, v)).sb(), (409, NOT_HIGHER), "{v}");
    }
    assert_eq!(n.get(&r, &t).body.as_bytes(), &first[..]);
    // higher by any step
    assert_eq!(n.put(&r, &t, &env_bytes(&r, 4)).sb(), (200, OK));
    assert_eq!(n.put(&r, &t, &env_bytes(&r, 40)).sb(), (200, OK));
    // the ceiling is the account page's, 2^31 - 1
    assert_eq!(MAX_ROOT_VERSION, (1 << 31) - 1);
    assert_eq!(n.put(&r, &t, &env_bytes(&r, (1 << 31) - 2)).sb(), (200, OK));
    assert_eq!(n.put(&r, &t, &env_bytes(&r, 1 << 31)).sb(), (400, BAD_ENVELOPE));
    assert_eq!(n.put(&r, &t, &env_bytes(&r, (1 << 31) - 1)).sb(), (200, OK));
    assert_eq!(n.put(&r, &t, &env_bytes(&r, (1 << 31) - 1)).sb(), (409, NOT_HIGHER));
    assert_eq!(n.put(&r, &t, &env_bytes(&r, 1 << 31)).sb(), (400, BAD_ENVELOPE));
    assert_eq!(n.get(&r, &t).body.as_bytes(), &env_bytes(&r, (1 << 31) - 1)[..]);
    // a fresh slot refuses a first version above the ceiling too
    assert_eq!(n.claim(&rid(2), &hash(&token(2))).status, 200);
    assert_eq!(n.put(&rid(2), &token(2), &env_bytes(&rid(2), 1 << 31)).sb(), (400, BAD_ENVELOPE));
    assert_eq!(n.put(&rid(2), &token(2), &env_bytes(&rid(2), (1 << 31) - 1)).sb(), (200, OK));
}

#[test]
fn an_unused_slot_is_kept_at_3599_seconds_and_freed_at_3600() {
    let n = node();
    for i in 1..=4 {
        assert_eq!(n.claim(&rid(i), &hash(&token(i))).status, 200);
    }
    n.at(T0 + 3599);
    // all four still count and still answer
    assert_eq!(n.claim(&rid(9), &hash(&token(9))).sb(), (409, SLOT_LIMIT));
    assert_eq!(n.claim(&rid(3), &hash(&token(9))).sb(), (409, SLOT_EXISTS));
    assert_eq!(n.put(&rid(1), &token(1), &env_bytes(&rid(1), 1)).sb(), (200, OK));
    assert_eq!(n.del(&rid(2), &token(2)).sb(), (200, OK));
    n.at(T0 + 3600);
    // rid 3 and 4 never received a PUT: freed, exactly like an unknown rid
    for i in [3, 4] {
        assert_eq!(n.put(&rid(i), &token(i), &env_bytes(&rid(i), 1)).sb(), (404, NOT_FOUND));
        assert_eq!(n.get(&rid(i), &token(i)).sb(), (404, NOT_FOUND));
        assert_eq!(n.del(&rid(i), &token(i)).sb(), (404, NOT_FOUND));
    }
    // and they no longer count: three places are free, and rid 3 can be claimed again
    assert_eq!(n.claim(&rid(3), &hash(&token(13))).sb(), (200, OK));
    assert_eq!(n.claim(&rid(5), &hash(&token(5))).sb(), (200, OK));
    assert_eq!(n.claim(&rid(6), &hash(&token(6))).sb(), (200, OK));
    assert_eq!(n.claim(&rid(7), &hash(&token(7))).sb(), (409, SLOT_LIMIT));
    assert!(!n.dir.path().join("roots").join(rid(4)).exists(), "a freed slot is erased at the next claim");
    // the new rid 3 slot runs its own hour from its own claim
    n.at(T0 + 3600 + 3599);
    assert_eq!(n.put(&rid(3), &token(13), &env_bytes(&rid(3), 1)).sb(), (200, OK));
    n.at(T0 + 3600 + 3600);
    assert_eq!(n.put(&rid(5), &token(5), &env_bytes(&rid(5), 1)).sb(), (404, NOT_FOUND));
    // a slot that received a PUT never expires
    n.at(T0 + 10_000_000);
    assert_eq!(n.get(&rid(1), &token(1)).body.as_bytes(), &env_bytes(&rid(1), 1)[..]);
    assert_eq!(n.get(&rid(3), &token(13)).status, 200);
}

#[test]
fn rotation_claims_a_second_slot_while_the_first_exists() {
    let n = node();
    let a = n.account();
    let claim = |r: &str, t: &str| n.signed_claim(&a, r, claim_body(&hash(t)).as_bytes(), now());
    // first store: the Drive app claims with its device key during the leaf handoff, the root context PUTs
    let (r1, t1) = (rid(1), token(1));
    assert_eq!(claim(&r1, &t1).sb(), (200, OK));
    assert_eq!(n.put(&r1, &t1, &env_bytes(&r1, 1)).sb(), (200, OK));
    // RSK rotation (spec 5.2): claim and PUT rid' while rid still exists, read it back, then DELETE rid
    let (r2, t2) = (rid(2), token(2));
    assert_eq!(claim(&r2, &t2).sb(), (200, OK));
    assert_eq!(n.put(&r2, &t2, &env_bytes(&r2, 1)).sb(), (200, OK));
    assert_eq!(n.get(&r2, &t2).body.as_bytes(), &env_bytes(&r2, 1)[..]);
    // each token opens its own slot only
    assert_eq!(n.get(&r1, &t2).status, 404);
    assert_eq!(n.get(&r2, &t1).status, 404);
    assert_eq!(n.del(&r1, &t1).sb(), (200, OK));
    assert_eq!(n.get(&r1, &t1).status, 404);
    assert_eq!(n.get(&r2, &t2).status, 200);
    // a lost RSK (spec 5.4): its slot can never be deleted over HTTP, yet the account can still claim a new root
    let (r3, lost) = (rid(3), token(3));
    assert_eq!(claim(&r3, &lost).sb(), (200, OK));
    assert_eq!(n.put(&r3, &lost, &env_bytes(&r3, 1)).sb(), (200, OK));
    assert_eq!(claim(&rid(4), &token(4)).sb(), (200, OK));
    assert_eq!(claim(&rid(5), &token(5)).sb(), (200, OK));
    assert_eq!(claim(&rid(6), &token(6)).sb(), (409, SLOT_LIMIT));
    // the operator removes the stale slot with the local command (here its library call, while the node runs)
    assert!(Roots::new(n.dir.path()).remove(&r3).unwrap());
    assert_eq!(n.get(&r3, &lost).status, 404);
    // (signed a second later: the same request again would be refused as a replay)
    assert_eq!(n.signed_claim(&a, &rid(6), claim_body(&hash(&token(6))).as_bytes(), now() + 1).sb(), (200, OK));
}

#[test]
fn vector_f2_the_token_is_hashed_as_32_bytes_not_as_hex_text() {
    let n = node();
    let r = vector("F1 rid");
    let (t, h) = (vector("F2 token https://node.example.org"), vector("F2 sha256 https://node.example.org"));
    let (t_b, h_b) = (vector("F2 token http://localhost:8787"), vector("F2 sha256 http://localhost:8787"));
    // a claim with F2's hash accepts the F2 token
    assert_eq!(n.claim(&r, &h).sb(), (200, OK));
    assert_eq!(n.put(&r, &t, &env_bytes(&r, 1)).sb(), (200, OK));
    assert_eq!(n.get(&r, &t).body.as_bytes(), &env_bytes(&r, 1)[..]);
    // the token of another origin (F2b) does not open it
    assert_eq!(n.get(&r, &t_b).sb(), (404, NOT_FOUND));
    // a claim with SHA-256 of the token's hex text does not accept the token
    let of_text = hex::encode(Sha256::digest(t.as_bytes()));
    assert_ne!(of_text, h);
    assert_eq!(n.claim(&rid(2), &of_text).sb(), (200, OK));
    assert_eq!(n.put(&rid(2), &t, &env_bytes(&rid(2), 1)).sb(), (404, NOT_FOUND));
    assert_eq!(n.get(&rid(2), &t).sb(), (404, NOT_FOUND));
    assert_eq!(n.del(&rid(2), &t).sb(), (404, NOT_FOUND));
    // F2b on its own
    assert_eq!(n.claim(&rid(3), &h_b).sb(), (200, OK));
    assert_eq!(n.put(&rid(3), &t_b, &env_bytes(&rid(3), 1)).sb(), (200, OK));
    // the slot file holds the hash, never the token
    let file = std::fs::read_to_string(n.dir.path().join("roots").join(&r)).unwrap();
    assert!(file.contains(&h) && !file.contains(&t));
}

/// Runs `f` with a new client address until one run starts and ends in the same minute of the node's rate counters
/// (fixed one-minute windows of the real clock), so its counts are exact. Returns that run's statuses.
fn in_one_minute(f: impl Fn(&str) -> Vec<u16>) -> Vec<u16> {
    for _ in 0..3 {
        let w = now() / 60;
        let s = f(&fresh_ip());
        if now() / 60 == w {
            return s;
        }
    }
    panic!("three runs each crossed a minute");
}

#[test]
fn rates_are_60_reads_and_20_writes_a_minute_per_client_and_come_first() {
    let n = node();
    let (r, t) = (rid(1), token(1));
    assert_eq!(n.claim(&r, &hash(&t)).status, 200);
    assert_eq!(n.put(&r, &t, &env_bytes(&r, 1)).status, 200);
    let path = format!("/v1/roots/{r}");
    let claim_path = format!("/v1/roots/{}/claim", rid(2));
    let tok = ("x-evr-token", t.clone());
    let from = |ip: &str| ("x-forwarded-for", ip.to_string());
    let put_same = |ip: &str| n.req("PUT", &path, &[tok.clone(), from(ip)], &env_bytes(&r, 1)).status;
    let bad_claim = |ip: &str| n.req("POST", &claim_path, &[("x-evd-setup", "nope".into()), from(ip)], b"{}").status;
    let del_other = |ip: &str| n.req("DELETE", &path, &[("x-evr-token", token(2)), from(ip)], b"").status;
    let get = |ip: &str| n.req("GET", &path, &[tok.clone(), from(ip)], b"").status;
    // and requests the routes refuse before any lookup: no token, a malformed rid
    let del_no_token = |ip: &str| n.req("DELETE", &path, &[from(ip)], b"").status;
    let put_bad_rid = |ip: &str| n.req("PUT", "/v1/roots/XYZ", &[tok.clone(), from(ip)], &env_bytes(&r, 1)).status;
    let writes: [&dyn Fn(&str) -> u16; 5] = [&put_same, &bad_claim, &del_other, &del_no_token, &put_bad_rid];
    // writes (claim, PUT, DELETE) share 20 a minute per client. Each of these would be refused anyway (409, 403, 404):
    // a 429 shows the rate is checked first.
    let s = in_one_minute(|ip| (0..25).map(|i| writes[i % 5](ip)).collect());
    let want: Vec<u16> = (0..25).map(|i| if i >= 20 { 429 } else { [409, 403, 404, 404, 404][i % 5] }).collect();
    assert_eq!(s, want);
    // each kind on its own reaches the same 20
    for f in writes {
        let s = in_one_minute(|ip| (0..21).map(|_| f(ip)).collect());
        assert_eq!((s[..20].iter().all(|x| *x != 429), s[20]), (true, 429), "{s:?}");
    }
    // over the limit, even a write that would succeed is 429, and a body over the size limit is not looked at
    let mut big = env_bytes(&r, 2);
    big.resize(65_537, b' ');
    let s = in_one_minute(|ip| {
        let mut s: Vec<u16> = (0..20).map(|_| n.req("PUT", &path, &[tok.clone(), from(ip)], &big).status).collect();
        s.push(n.req("PUT", &path, &[tok.clone(), from(ip)], &env_bytes(&r, 2)).status);
        s.push(n.req("PUT", &path, &[tok.clone(), from(ip)], &big).status);
        s
    });
    assert_eq!((s[..20].iter().all(|x| *x == 413), &s[20..]), (true, &[429, 429][..]), "{s:?}");
    // reads: 60 a minute, counted apart from writes (in both directions); without a token too
    let s = in_one_minute(|ip| {
        let mut s: Vec<u16> = (0..20).map(|_| put_same(ip)).collect();
        s.extend((0..61).map(|_| get(ip)));
        s.push(put_same(ip));
        s
    });
    let mut want = vec![409; 20];
    want.extend([200; 60]);
    want.extend([429, 429]);
    assert_eq!(s, want);
    let s = in_one_minute(|ip| {
        let mut s: Vec<u16> = (0..60).map(|_| get(ip)).collect();
        s.push(n.req("GET", &path, &[from(ip)], b"").status);
        s.push(put_same(ip));
        s
    });
    assert_eq!((s[..60].iter().all(|x| *x == 200), &s[60..]), (true, &[429, 409][..]), "{s:?}");
    for p in [format!("/v1/roots/{}", rid(9)), "/v1/roots/XYZ".into()] {
        let s = in_one_minute(|ip| (0..61).map(|_| n.req("GET", &p, &[tok.clone(), from(ip)], b"").status).collect());
        assert_eq!((s[..60].iter().all(|x| *x == 404), s[60]), (true, 429), "{p}: {s:?}");
    }
    // other clients are not limited
    assert_eq!(n.get(&r, &t).status, 200);
    assert_eq!(n.put(&r, &t, &env_bytes(&r, 2)).sb(), (200, OK));
}

#[test]
fn the_store_checks_the_token_and_expiry_again_when_it_writes() {
    // A PUT route checks the token before it reads the body; by the time it writes, the slot may have been freed,
    // erased, or claimed again with another token. The store's own check under its lock decides.
    let dir = tempfile::tempdir().unwrap();
    let roots = Roots::new(dir.path());
    let h = |t: &str| -> [u8; 32] { Sha256::digest(hex::decode(t).unwrap()).into() };
    let (r, t1, t2) = (rid(1), token(1), token(2));
    let e = String::from_utf8(env_bytes(&r, 1)).unwrap();
    assert_eq!(roots.claim(&r, "setup", &hash(&t1), T0, 4).unwrap(), Claimed::Ok);
    assert_eq!(roots.put(&r, &h(&t2), 1, &e, T0).unwrap(), RootPut::NotFound, "another token");
    assert_eq!(roots.put(&r, &h(&t1), 1, &e, T0 + 3600).unwrap(), RootPut::NotFound, "freed");
    assert!(!roots.delete(&r, &h(&t1), T0 + 3600).unwrap(), "freed");
    assert_eq!(roots.claim(&r, "setup", &hash(&t2), T0 + 3600, 4).unwrap(), Claimed::Ok);
    assert_eq!(roots.put(&r, &h(&t1), 1, &e, T0 + 3600).unwrap(), RootPut::NotFound, "the old token after a new claim");
    assert!(!roots.delete(&r, &h(&t1), T0 + 3600).unwrap());
    assert_eq!(roots.put(&r, &h(&t2), 1, &e, T0 + 3600).unwrap(), RootPut::Ok);
    assert_eq!(roots.envelope(&r, &h(&t2), T0 + 3600).unwrap(), Some(e));
    assert!(roots.delete(&r, &h(&t2), T0 + 3600).unwrap());
    assert_eq!(roots.put(&r, &h(&t2), 2, &String::from_utf8(env_bytes(&r, 2)).unwrap(), T0 + 3600).unwrap(), RootPut::NotFound, "erased");
}

#[test]
fn with_roots_off_the_paths_answer_as_any_unknown_path() {
    let web = tempfile::tempdir().unwrap();
    std::fs::write(web.path().join("index.html"), "<p>app</p>").unwrap();
    for with_web in [false, true] {
        let n = node_with(|c| {
            c.roots = false;
            if with_web {
                c.web_dir = Some(web.path().to_path_buf());
            }
        });
        let r = rid(1);
        let headers = vec![("x-evr-token", token(1)), ("x-evd-setup", CODE.to_string())];
        let body = claim_body(&hash(&token(1)));
        for method in ["GET", "HEAD", "POST", "PUT", "DELETE", "PATCH", "OPTIONS"] {
            for path in [format!("/v1/roots/{r}"), format!("/v1/roots/{r}/claim"), "/v1/roots".into(), "/v1/roots/".into(), format!("/v1/roots/{r}/x")] {
                let unknown = path.replace("/v1/roots", "/v1/rooty");
                // each on a connection of its own (`raw` makes a new agent for every request)
                let (a, b) = (n.req(method, &path, &headers, body.as_bytes()), n.req(method, &unknown, &headers, body.as_bytes()));
                // Compared without Date and the hop-by-hop headers. Neither route reads the body: when it has not fully
                // arrived as the answer is written, the HTTP server closes that connection (`connection: close`). That
                // depends on how the client's writes arrive, per connection, never on the path.
                let hop = |k: &str| ["date", "connection", "keep-alive"].iter().any(|x| k.eq_ignore_ascii_case(x));
                let keep = |r: &Reply| {
                    let mut h: Vec<(String, String)> = r.headers.iter().filter(|(k, _)| !hop(k)).map(|(k, v)| (k.to_ascii_lowercase(), v.clone())).collect();
                    h.sort();
                    (r.status, r.body.clone(), h)
                };
                assert_eq!(keep(&a), keep(&b), "{method} {path} (app folder: {with_web})");
                for r in [&a, &b] {
                    assert!(r.header("connection").is_none_or(|v| v.eq_ignore_ascii_case("close")) && r.header("keep-alive").is_none(), "{method} {path}: {:?}", r.headers);
                }
            }
        }
        assert!(!n.dir.path().join("roots").exists(), "nothing was written");
    }
}

#[test]
fn no_root_path_answers_with_a_redirect() {
    let web = tempfile::tempdir().unwrap();
    let r = rid(1);
    // an app folder with folders named like the routes: a static file server redirects `/x` to `/x/` for a folder
    for d in ["v1/roots".to_string(), format!("v1/roots/{r}/claim/x"), format!("v1/roots/{r}/x"), "v1/roots/claim".into()] {
        std::fs::create_dir_all(web.path().join(d)).unwrap();
    }
    std::fs::write(web.path().join("index.html"), "<p>app</p>").unwrap();
    let n = node_with(|c| c.web_dir = Some(web.path().to_path_buf()));
    let t = token(1);
    assert_eq!(n.claim(&r, &hash(&t)).status, 200);
    let paths = [
        "/v1/roots".to_string(),
        "/v1/roots/".into(),
        format!("/v1/roots/{r}"),
        format!("/v1/roots/{r}/"),
        format!("/v1/roots/{r}/claim"),
        format!("/v1/roots/{r}/claim/"),
        format!("/v1/roots/{r}/claim/x"),
        format!("/v1/roots/{r}/x"),
        format!("/v1/roots/{r}?a=1"),
        "/v1/roots//claim".into(),
        "/v1/roots/claim".into(),
        format!("/v1/roots/{}", r.to_uppercase()),
    ];
    for method in ["GET", "HEAD", "PUT", "POST", "DELETE", "PATCH"] {
        for path in &paths {
            for headers in [vec![], vec![("x-evr-token", t.clone())], vec![("x-evd-setup", CODE.to_string())]] {
                let reply = n.req(method, path, &headers, b"");
                assert!(!(300..400).contains(&reply.status), "{method} {path}: {} {:?}", reply.status, reply.header("location"));
            }
        }
    }
    // nothing lives below the routes: the JSON 404, not the app folder
    let below = ["/v1/roots".to_string(), "/v1/roots/".into(), format!("/v1/roots/{r}/"), format!("/v1/roots/{r}/claim/"), format!("/v1/roots/{r}/claim/x"), format!("/v1/roots/{r}/x"), "/v1/roots/claim".into(), "/v1/roots//x/y".into()];
    for path in &below {
        assert_eq!(n.req("GET", path, &[], b"").sb(), (404, NOT_FOUND), "{path}");
    }
    // the rest still reaches the app folder
    assert_eq!(n.req("GET", "/index.html", &[], b"").sb(), (200, "<p>app</p>"));
    assert_eq!(n.req("GET", "/v1/rooty/x", &[], b"").status, 404);
}

#[test]
fn pages_of_an_allowed_origin_can_use_the_root_routes() {
    let n = node_with(|c| c.origins = vec!["https://account.example".into()]);
    let (r, t) = (rid(1), token(1));
    let origin = ("origin", "https://account.example".to_string());
    let pre = n.req("OPTIONS", &format!("/v1/roots/{r}"), &[origin.clone(), ("access-control-request-method", "PUT".into()), ("access-control-request-headers", "x-evr-token,content-type".into())], b"");
    assert!(pre.status < 300, "{}", pre.status);
    assert_eq!(pre.header("access-control-allow-origin"), Some("https://account.example"));
    let allowed = pre.header("access-control-allow-headers").unwrap_or_default().to_ascii_lowercase();
    assert!(allowed == "*" || allowed.contains("x-evr-token"), "{allowed}");
    assert_eq!(n.req("POST", &format!("/v1/roots/{r}/claim"), &[origin.clone(), ("x-evd-setup", CODE.into())], claim_body(&hash(&t)).as_bytes()).status, 200);
    assert_eq!(n.req("PUT", &format!("/v1/roots/{r}"), &[origin.clone(), ("x-evr-token", t.clone())], &env_bytes(&r, 1)).status, 200);
    let g = n.req("GET", &format!("/v1/roots/{r}"), &[origin, ("x-evr-token", t.clone())], b"");
    assert_eq!((g.status, g.header("access-control-allow-origin")), (200, Some("https://account.example")));
    // another site gets no CORS answer
    let g = n.req("GET", &format!("/v1/roots/{r}"), &[("origin", "https://other.example".into()), ("x-evr-token", t)], b"");
    assert_eq!(g.header("access-control-allow-origin"), None);
}

#[test]
fn the_operator_lists_and_removes_slots_while_the_node_runs() {
    let n = node();
    n.at(now());
    let a = n.account();
    let (r1, r2, r3) = (rid(1), rid(2), rid(3));
    assert_eq!(n.claim(&r1, &hash(&token(1))).status, 200);
    assert_eq!(n.put(&r1, &token(1), &env_bytes(&r1, 7)).status, 200);
    assert_eq!(n.signed_claim(&a, &r2, claim_body(&hash(&token(2))).as_bytes(), now()).status, 200);
    assert_eq!(n.claim(&r3, &hash(&token(3))).status, 200);
    let roots = n.dir.path().join("roots");
    std::fs::write(roots.join(rid(4)), "{ not a slot").unwrap();
    let bin = env!("CARGO_BIN_EXE_evolve-drive-node");
    let run = |args: &[&str]| {
        let o = std::process::Command::new(bin).args(args).arg("--dir").arg(n.dir.path()).output().unwrap();
        (o.status.code(), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
    };
    let (code, out, _) = run(&["roots", "list"]);
    assert_eq!(code, Some(0));
    let line = |r: &str| out.lines().find(|l| l.starts_with(r)).unwrap_or_default().to_string();
    assert!(line(&r1).contains("owner setup") && line(&r1).contains(&format!("version 7, {} bytes", env_bytes(&r1, 7).len())), "{out}");
    assert!(line(&r2).contains(&format!("owner {}", a.account_id())) && line(&r2).contains("empty, freed in"), "{out}");
    assert!(line(&r3).contains("owner setup") && line(&r3).contains("empty"), "{out}");
    assert!(line(&rid(4)).contains("not a slot"), "{out}");
    for i in 1..=3 {
        assert!(!out.contains(&token(i)) && !out.contains(&hash(&token(i))), "no token or hash is shown");
    }
    // a file the operator's user cannot read is shown as such, with the reason (unix permissions; not as root)
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let f = roots.join(&r3);
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&f).is_err() {
            let (code, out, _) = run(&["roots", "list"]);
            assert_eq!(code, Some(0));
            assert!(out.lines().any(|l| l.starts_with(&r3) && l.contains("cannot be read: ")), "{out}");
            assert!(out.lines().any(|l| l.starts_with(&r1) && l.contains("version 7")), "the others are still listed: {out}");
        }
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    // remove: the slot is gone for the node at once
    let (code, out, _) = run(&["roots", "remove", r3.as_str()]);
    assert_eq!((code, out.trim()), (Some(0), format!("removed root slot {r3}").as_str()));
    assert_eq!(n.del(&r3, &token(3)).sb(), (404, NOT_FOUND));
    assert_eq!(n.claim(&r3, &hash(&token(3))).sb(), (200, OK));
    let (code, _, _) = run(&["roots", "remove", rid(9).as_str()]);
    assert_eq!(code, Some(1));
    let (code, _, _) = run(&["roots", "remove", rid(4).as_str()]);
    assert_eq!(code, Some(0), "an unreadable slot file can be removed");
    for bad in ["NOT-A-RID".to_string(), "../setup-code".into(), r1.to_uppercase()] {
        let bad = bad.as_str();
        assert_eq!(run(&["roots", "remove", bad]).0, Some(2), "{bad}");
    }
    assert_eq!(n.get(&r1, &token(1)).status, 200, "the others are untouched");
    // a slot without a PUT past its hour is shown as freed
    n.at(now() - 4000);
    assert_eq!(n.claim(&rid(5), &hash(&token(5))).status, 200);
    let (_, out, _) = run(&["roots", "list"]);
    assert!(out.lines().any(|l| l.starts_with(&rid(5)) && l.contains("freed (no PUT within an hour)")), "{out}");
    // a slot folder without the lock file (the node makes it at its first claim): remove makes none and removes nothing
    let bare = tempfile::tempdir().unwrap();
    std::fs::create_dir(bare.path().join("roots")).unwrap();
    std::fs::copy(roots.join(&r1), bare.path().join("roots").join(&r1)).unwrap();
    let o = std::process::Command::new(bin).args(["roots", "remove", r1.as_str(), "--dir"]).arg(bare.path()).output().unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("no lock file"), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(bare.path().join("roots").join(&r1).exists());
    assert!(!bare.path().join("roots").join(".lock").exists());
    // and an unknown rid there is simply not there
    let o = std::process::Command::new(bin).args(["roots", "remove", rid(9).as_str(), "--dir"]).arg(bare.path()).output().unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert!(!bare.path().join("roots").join(".lock").exists());
    // an empty data folder
    let empty = tempfile::tempdir().unwrap();
    let o = std::process::Command::new(bin).args(["roots", "list", "--dir"]).arg(empty.path()).output().unwrap();
    assert!(o.status.success() && String::from_utf8_lossy(&o.stdout).starts_with("no root slots"));
    assert!(!empty.path().join("roots").exists(), "listing creates nothing");
}

#[cfg(unix)]
#[test]
fn slot_files_are_private_to_the_node_user() {
    use std::os::unix::fs::PermissionsExt;
    let n = node();
    assert_eq!(n.claim(&rid(1), &hash(&token(1))).status, 200);
    assert_eq!(n.put(&rid(1), &token(1), &env_bytes(&rid(1), 1)).status, 200);
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let roots = n.dir.path().join("roots");
    assert_eq!(mode(&roots), 0o700);
    assert_eq!(mode(&roots.join(rid(1))), 0o600);
    assert_eq!(mode(&roots.join(".lock")), 0o600);
    let names: Vec<String> = std::fs::read_dir(&roots).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    assert_eq!(names.len(), 2, "no temporary file is left: {names:?}");
}
