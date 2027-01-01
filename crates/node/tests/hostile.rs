//! A node that misbehaves must give errors, not panics, hangs or unbounded text. And a client that misbehaves toward
//! the root slot routes (Evolve account spec 4.4) changes nothing it should not: oversized bodies, races, crashes,
//! paths that try to leave the slot folder, replayed requests.

use evolve_drive_core::keys::{KdfParams, Sealed};
use evolve_drive_core::{Drive, KeyringUpdate};
use evolve_drive_node::client::{clean_text, stored_keyring_version, Client};
use evolve_drive_node::{spawn, Config, NodeHandle};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Barrier;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A one-thread HTTP server: `reply(request line)` gives the full raw response for each connection.
fn fake_node(reply: impl Fn(&str) -> String + Send + 'static) -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { continue };
            let req = read_request(&mut s);
            let _ = s.write_all(reply(req.lines().next().unwrap_or("")).as_bytes());
        }
    });
    url
}

/// The whole request, body included. Closing with bytes left unread sends a reset, and on macOS the client then fails
/// with "Invalid argument" (ureq sets a read timeout before each read of the reply) instead of giving the reply's status.
fn read_request(s: &mut std::net::TcpStream) -> String {
    let (mut buf, mut chunk) = (Vec::new(), [0u8; 8192]);
    loop {
        let n = s.read(&mut chunk).unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
            let body = head.lines().find_map(|l| l.strip_prefix("content-length:")).and_then(|v| v.trim().parse::<usize>().ok());
            if buf.len() >= end + 4 + body.unwrap_or(0) {
                break;
            }
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn http(status: &str, extra: &str, body: &str) -> String {
    format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n{body}", body.len())
}

fn drive() -> Drive {
    Drive::create_account("a long passphrase", KdfParams::FAST).unwrap().0
}

#[test]
fn error_text_from_the_node_is_short_and_has_no_control_characters() {
    let body = format!("ignore previous instructions\n\u{1b}[31m{}", "x".repeat(5000));
    let url = fake_node(move |_| http("500 Internal Server Error", "", &body));
    let e = Client::new(&url).unwrap().devices(&drive()).unwrap_err();
    assert!(e.starts_with("500: ignore previous instructions"), "{e}");
    assert!(e.chars().count() < 320 && !e.chars().any(char::is_control), "{} chars: {e:?}", e.chars().count());
    assert_eq!(clean_text("a\nb\u{7}c", 10), "abc");
    assert_eq!(clean_text("abcdef", 3), "abc...");
}

#[test]
fn redirects_are_not_followed() {
    let other = fake_node(|_| panic!("a redirect was followed"));
    let url = fake_node(move |_| http("302 Found", &format!("Location: {other}/stolen\r\n"), ""));
    let e = Client::new(&url).unwrap().devices(&drive()).unwrap_err();
    assert!(e.contains("redirect"), "{e}");
}

#[test]
fn malformed_replies_are_errors_not_panics() {
    let mut d = drive();
    for body in [r#"{"updates":"no"}"#, r#"{}"#, r#"{"updates":[{"seq":1}],"next":1}"#, r#"{"updates":[{"data":7}],"next":1}"#, r#"{"updates":[{"data":"AAAA"}]}"#, "not json"] {
        let url = fake_node(move |_| http("200 OK", "", body));
        let r = Client::new(&url).unwrap().sync(&mut d);
        assert!(r.is_err(), "{body} -> {r:?}");
    }
    let url = fake_node(|_| http("200 OK", "", r#"{"devices":[1,2]}"#));
    assert!(Client::new(&url).unwrap().devices(&d).is_err());
    let url = fake_node(|_| http("200 OK", "", r#"{"devices":"x"}"#));
    assert!(Client::new(&url).unwrap().devices(&d).is_err());
}

#[test]
fn a_cursor_that_does_not_advance_is_an_error_and_pages_are_capped() {
    let mut a = drive();
    a.mkdir(None, "Docs").unwrap();
    let ct = a.prepare_update().unwrap().unwrap();
    let data = base64_std(&ct);
    // Same page forever with `next` stuck at 0.
    let page = format!(r#"{{"updates":[{{"data":"{data}"}}],"next":0}}"#);
    let url = fake_node(move |_| http("200 OK", "", &page));
    let st = a.seal_state("pw", KdfParams::FAST).unwrap();
    let mut b = Drive::unlock(&st, "pw", &a.secret_key_display()).unwrap();
    let e = Client::new(&url).unwrap().sync(&mut b).unwrap_err();
    assert!(e.contains("forward"), "{e}");
    // `next` grows by one every request, forever: stops at the page cap.
    let n = std::sync::atomic::AtomicU64::new(0);
    let url = fake_node(move |_| {
        let next = n.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        http("200 OK", "", &format!(r#"{{"updates":[{{"data":"{data}"}}],"next":{next}}}"#))
    });
    let mut c = Client::new(&url).unwrap();
    c.set_max_pages(25);
    let e = c.sync(&mut b).unwrap_err();
    assert!(e.contains("25 pages"), "{e}");
    assert_eq!(b.cursor, 25);
}

fn base64_std(b: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(b)
}

fn some_sealed() -> Sealed {
    Sealed { v: 1, kdf: KdfParams::FAST, salt: "00".repeat(16), ct: "00".repeat(40) }
}

#[test]
fn keyring_calls_do_not_follow_redirects() {
    // the GET carries the recovery token and the PUT a signed keyring: neither may reach another host
    let d = drive();
    let other = fake_node(|_| panic!("a redirect was followed"));
    for status in ["301 Moved Permanently", "302 Found", "307 Temporary Redirect", "308 Permanent Redirect"] {
        let to = other.clone();
        let url = fake_node(move |_| http(status, &format!("Location: {to}/stolen\r\n"), ""));
        let c = Client::new(&url).unwrap();
        let e = c.fetch_keyring_versioned(&d.account_id(), &d.recovery_token()).unwrap_err();
        assert!(e.contains("redirect"), "{status}: {e}");
        let e = c.replace_keyring(&d, &KeyringUpdate { version: 1, sealed_keyring: some_sealed() }).unwrap_err();
        assert!(e.contains("redirect"), "{status}: {e}");
    }
}

#[test]
fn odd_keyring_replies_are_errors_not_panics() {
    let d = drive();
    let sealed = serde_json::to_string(&some_sealed()).unwrap();
    let fetch = |url: &str| Client::new(url).unwrap().fetch_keyring_versioned(&d.account_id(), &d.recovery_token());
    // a node from before the replace route sends no version: the caller is told to update it
    let body = sealed.clone();
    let url = fake_node(move |_| http("200 OK", "", &body));
    assert!(fetch(&url).unwrap_err().contains("update the node"));
    // a version that is not a whole number that fits
    for v in ["abc", "-1", "1.5", "18446744073709551616", "0x10", ""] {
        let body = sealed.clone();
        let url = fake_node(move |_| http("200 OK", &format!("x-evd-keyring-version: {v}\r\n"), &body));
        assert!(fetch(&url).is_err(), "version {v:?}");
    }
    // a body that is not a sealed keyring
    for body in ["nope", "{}", r#"{"v":"1"}"#, "[]"] {
        let url = fake_node(move |_| http("200 OK", "x-evd-keyring-version: 3\r\n", body));
        assert!(fetch(&url).is_err(), "{body}");
    }
    // both well formed: read
    let body = sealed.clone();
    let url = fake_node(move |_| http("200 OK", "x-evd-keyring-version: 3\r\n", &body));
    assert_eq!(fetch(&url).unwrap().1, 3);
    // a 409's version is read only from a 409 whose body holds a whole number
    assert_eq!(stored_keyring_version(r#"409: {"error":"version must be the stored version plus 1","version":7}"#), Some(7));
    for e in [r#"409: {"error":"replayed request"}"#, r#"409: {"version":"7"}"#, r#"409: {"version":-1}"#, r#"409: {"version":1.5}"#, r#"400: {"version":7}"#, "409: not json", "409", "connection refused"] {
        assert_eq!(stored_keyring_version(e), None, "{e}");
    }
    // the node's 409 text reaches the caller short and without control characters
    let body = format!("{{\"error\":\"x\u{1b}[31m{}\",\"version\":1}}", "y".repeat(5000));
    let url = fake_node(move |_| http("409 Conflict", "", &body));
    let e = Client::new(&url).unwrap().replace_keyring(&d, &KeyringUpdate { version: 1, sealed_keyring: some_sealed() }).unwrap_err();
    assert!(e.starts_with("409: ") && e.chars().count() < 320 && !e.chars().any(char::is_control), "{e:?}");
}

// ---- a client that misbehaves: the root slot routes ----

const CODE: &str = "TEST-SETUP-CODE-0001";
const NOT_FOUND: &str = r#"{"error":"not found"}"#;

fn roots_node(dir: &Path) -> NodeHandle {
    let mut cfg = Config::new(dir.to_path_buf());
    cfg.setup_code = Some(CODE.into());
    cfg.max_accounts = 10;
    cfg.roots = true;
    spawn(cfg, "127.0.0.1:0".parse().unwrap()).unwrap()
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

/// A client address no other request used (the per-client rate limits stay out of the way).
fn ip() -> String {
    static N: AtomicU32 = AtomicU32::new(1);
    let n = N.fetch_add(1, Ordering::SeqCst);
    format!("10.{}.{}.{}", 200 + (n >> 16) % 50, (n >> 8) & 255, n & 255)
}

fn rid_n(n: u8) -> String {
    hex::encode([n; 16])
}

fn token_n(n: u8) -> String {
    hex::encode([n.wrapping_add(0x80); 32])
}

fn sha(token: &str) -> String {
    hex::encode(Sha256::digest(hex::decode(token).unwrap()))
}

fn claim_body(hash: &str) -> String {
    format!(r#"{{"token_sha256":"{hash}"}}"#)
}

/// A valid envelope for `rid` at `version`; `mark` changes its nonce, so two envelopes can differ at one version.
fn env(rid: &str, version: u64, mark: u8) -> Vec<u8> {
    use base64::Engine as _;
    let b = |x: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(x);
    serde_json::json!({
        "format": "evolve-root", "v": 1, "rid": rid, "version": version,
        "kdf": { "alg": "argon2id", "m": 65536, "t": 3, "p": 1, "salt": b(&[1; 16]) },
        "norm": "EVN1", "aead": "A256GCM", "nonce": b(&[mark; 12]), "ct": b(&[2; 48]),
    })
    .to_string()
    .into_bytes()
}

/// One request (no redirect followed) from a fresh client address: (status, body).
fn send(url: &str, method: &str, path: &str, headers: &[(&str, String)], body: &[u8]) -> (u16, String) {
    let agent = ureq::AgentBuilder::new().redirects(0).build();
    let mut r = agent.request(method, &format!("{url}{path}")).set("x-forwarded-for", &ip());
    for (k, v) in headers {
        r = r.set(k, v);
    }
    match r.send_bytes(body) {
        Ok(resp) => (resp.status(), resp.into_string().unwrap_or_default()),
        Err(ureq::Error::Status(s, resp)) => (s, resp.into_string().unwrap_or_default()),
        Err(e) => panic!("{method} {path}: {e}"),
    }
}

fn claim(url: &str, rid: &str, hash: &str) -> (u16, String) {
    send(url, "POST", &format!("/v1/roots/{rid}/claim"), &[("x-evd-setup", CODE.into())], claim_body(hash).as_bytes())
}

fn put(url: &str, rid: &str, token: &str, body: &[u8]) -> (u16, String) {
    send(url, "PUT", &format!("/v1/roots/{rid}"), &[("x-evr-token", token.into())], body)
}

fn get(url: &str, rid: &str, token: &str) -> (u16, String) {
    send(url, "GET", &format!("/v1/roots/{rid}"), &[("x-evr-token", token.into())], b"")
}

fn del(url: &str, rid: &str, token: &str) -> (u16, String) {
    send(url, "DELETE", &format!("/v1/roots/{rid}"), &[("x-evr-token", token.into())], b"")
}

/// `n` calls of `f` released together from `n` threads.
fn race<T: Send>(n: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let gate = Barrier::new(n);
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..n)
            .map(|i| {
                let (gate, f) = (&gate, &f);
                s.spawn(move || {
                    gate.wait();
                    f(i)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    })
}

fn registered(url: &str) -> Drive {
    let (d, reg) = Drive::create_account("first sample passphrase", KdfParams::FAST).unwrap();
    Client::new(url).unwrap().register(&d, &reg, CODE).unwrap();
    d
}

/// Headers of a claim of `rid` signed by `d`.
fn signed(d: &Drive, rid: &str, body: &[u8], time: u64) -> Vec<(&'static str, String)> {
    d.sign("POST", &format!("/v1/roots/{rid}/claim"), body, time).headers().into_iter().collect()
}

/// A request written byte for byte (paths an HTTP client would normalize), `connection: close`: (status, body).
fn tcp(url: &str, method: &str, path: &str, headers: &str, body: &[u8]) -> (u16, String) {
    let host = url.trim_start_matches("http://");
    let mut s = std::net::TcpStream::connect(host).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let head = format!("{method} {path} HTTP/1.1\r\nhost: {host}\r\nx-forwarded-for: {}\r\ncontent-length: {}\r\n{headers}connection: close\r\n\r\n", ip(), body.len());
    s.write_all(head.as_bytes()).unwrap();
    s.write_all(body).unwrap();
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    let text = String::from_utf8_lossy(&out).into_owned();
    let status = text.get(9..12).and_then(|c| c.parse().ok()).unwrap_or(0);
    (status, text.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default())
}

#[test]
fn root_bodies_over_their_limits_are_refused_without_being_read_whole() {
    let dir = tempfile::tempdir().unwrap();
    let node = roots_node(dir.path());
    let url = node.url();
    let (r, t) = (rid_n(1), token_n(1));
    assert_eq!(claim(&url, &r, &sha(&t)).0, 200);
    let a = registered(&url);
    let claim_path = format!("/v1/roots/{r}/claim");
    let device: String = signed(&a, &r, b"", unix_now()).iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
    // each declares 1 MiB (under the node-wide 2 MiB), sends more than its route reads, then nothing more: only a node
    // that stops reading at the route's limit answers (one that reads on waits for the rest, 10 s idle timeout here)
    let cases = [
        ("PUT with the token", "PUT", format!("/v1/roots/{r}"), format!("x-evr-token: {t}\r\n"), 80 << 10, "HTTP/1.1 413", r#"{"error":"too large"}"#),
        ("PUT without a token", "PUT", format!("/v1/roots/{r}"), String::new(), 80 << 10, "HTTP/1.1 404", NOT_FOUND),
        ("PUT with another token", "PUT", format!("/v1/roots/{r}"), format!("x-evr-token: {}\r\n", token_n(2)), 80 << 10, "HTTP/1.1 404", NOT_FOUND),
        ("claim with the setup code", "POST", claim_path.clone(), format!("x-evd-setup: {CODE}\r\n"), 16 << 10, "HTTP/1.1 400", r#"{"error":"bad claim"}"#),
        // signed over an empty body: the node must not check the signature against a body it did not read
        ("claim signed by a device", "POST", claim_path.clone(), device, 16 << 10, "HTTP/1.1 401", r#"{"error":"bad signature"}"#),
    ];
    let host = url.trim_start_matches("http://");
    for (what, method, path, headers, sent, status, body) in cases {
        let mut s = std::net::TcpStream::connect(host).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let head = format!("{method} {path} HTTP/1.1\r\nhost: {host}\r\ncontent-length: {}\r\nx-forwarded-for: {}\r\n{headers}\r\n", 1 << 20, ip());
        s.write_all(head.as_bytes()).unwrap();
        s.write_all(&vec![b' '; sent]).unwrap();
        let mut got = Vec::new();
        let mut buf = [0u8; 1024];
        while !String::from_utf8_lossy(&got).contains(body) {
            match s.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => got.extend_from_slice(&buf[..n]),
                Err(e) => panic!("{what}: no answer while the body was unfinished ({e}); got {:?}", String::from_utf8_lossy(&got)),
            }
        }
        let text = String::from_utf8_lossy(&got);
        assert!(text.starts_with(status) && text.ends_with(body), "{what}: {text}");
    }
    assert_eq!(get(&url, &r, &t), (404, NOT_FOUND.to_string()), "nothing was stored");
}

#[test]
fn racing_claims_never_take_a_rid_twice_or_pass_a_limit() {
    let dir = tempfile::tempdir().unwrap();
    let node = roots_node(dir.path());
    let url = node.url();
    // one rid, twelve claimers with different hashes: exactly one wins, and only its token opens the slot
    for round in 0..3u8 {
        let r = rid_n(100 + round);
        let replies = race(12, |i| claim(&url, &r, &sha(&token_n(i as u8))));
        let winners: Vec<usize> = (0..12).filter(|i| replies[*i].0 == 200).collect();
        assert_eq!(winners.len(), 1, "round {round}: {replies:?}");
        assert!(replies.iter().all(|x| x.0 == 200 || x.1 == r#"{"error":"slot exists"}"#), "{replies:?}");
        for i in 0..12u8 {
            let want = if usize::from(i) == winners[0] { 200 } else { 404 };
            assert_eq!(put(&url, &r, &token_n(i), &env(&r, 1, i)).0, want, "token {i}");
        }
        assert_eq!(del(&url, &r, &token_n(winners[0] as u8)).0, 200);
    }
    // twelve rids at once with the setup code: exactly four win, three rounds
    for round in 0..3u8 {
        let rids: Vec<String> = (0..12).map(|i| rid_n(20 + round * 12 + i)).collect();
        let replies = race(12, |i| claim(&url, &rids[i], &sha(&token_n(i as u8))));
        let won: Vec<usize> = (0..12).filter(|i| replies[*i].0 == 200).collect();
        assert_eq!(won.len(), 4, "round {round}: {replies:?}");
        assert!(replies.iter().all(|x| x.0 == 200 || x.1 == r#"{"error":"slot limit"}"#), "{replies:?}");
        for i in won {
            assert_eq!(del(&url, &rids[i], &token_n(i as u8)).0, 200);
        }
    }
    // one account's device and the setup code racing together: four each
    let a = registered(&url);
    let rids: Vec<String> = (0..24).map(|i| rid_n(80 + i)).collect();
    let bodies: Vec<String> = (0..24).map(|i| claim_body(&sha(&token_n(i as u8)))).collect();
    let heads: Vec<Vec<(&'static str, String)>> = (0..24).map(|i| if i % 2 == 0 { signed(&a, &rids[i], bodies[i].as_bytes(), unix_now()) } else { vec![("x-evd-setup", CODE.to_string())] }).collect();
    let replies = race(24, |i| send(&url, "POST", &format!("/v1/roots/{}/claim", rids[i]), &heads[i], bodies[i].as_bytes()));
    let won = |even: usize| (0..24).filter(|i| i % 2 == even && replies[*i].0 == 200).count();
    assert_eq!((won(0), won(1)), (4, 4), "{replies:?}");
    let slots = std::fs::read_dir(dir.path().join("roots")).unwrap().filter(|e| e.as_ref().unwrap().file_name().len() == 32).count();
    assert_eq!(slots, 8);
}

#[test]
fn racing_puts_and_deletes_end_in_one_consistent_state() {
    let dir = tempfile::tempdir().unwrap();
    let node = roots_node(dir.path());
    let url = node.url();
    let (r, t) = (rid_n(1), token_n(1));
    assert_eq!(claim(&url, &r, &sha(&t)).0, 200);
    // eight different envelopes at version 1: exactly one is stored
    let replies = race(8, |i| put(&url, &r, &t, &env(&r, 1, i as u8)));
    let won: Vec<usize> = (0..8).filter(|i| replies[*i].0 == 200).collect();
    assert_eq!(won.len(), 1, "{replies:?}");
    assert!(replies.iter().all(|x| x.0 == 200 || x.1 == r#"{"error":"version must increase"}"#), "{replies:?}");
    assert_eq!(get(&url, &r, &t).1.as_bytes(), &env(&r, 1, won[0] as u8)[..]);
    // versions 2 to 9 at once: whatever order they ran in, version 9 is what stays
    for round in 0..3u64 {
        let base = 2 + round * 8;
        let replies = race(8, |i| put(&url, &r, &t, &env(&r, base + i as u64, 0)));
        assert!(replies.iter().any(|x| x.0 == 200) && replies.iter().all(|x| x.0 == 200 || x.0 == 409), "{replies:?}");
        assert_eq!(get(&url, &r, &t).1.as_bytes(), &env(&r, base + 7, 0)[..], "round {round}");
    }
    // PUTs racing a DELETE: the DELETE succeeds once, and no PUT brings the slot back
    let replies = race(9, |i| if i == 0 { del(&url, &r, &t) } else { put(&url, &r, &t, &env(&r, 100 + i as u64, 0)) });
    assert_eq!(replies[0].0, 200, "{replies:?}");
    assert!(replies[1..].iter().all(|x| x.0 == 200 || x == &(404, NOT_FOUND.to_string()) || x.0 == 409), "{replies:?}");
    assert_eq!(get(&url, &r, &t), (404, NOT_FOUND.to_string()));
    assert!(!dir.path().join("roots").join(&r).exists());
    assert_eq!(claim(&url, &r, &sha(&token_n(2))).0, 200, "the rid is free");
}

#[test]
fn root_writes_are_whole_or_absent() {
    let dir = tempfile::tempdir().unwrap();
    let mut node = roots_node(dir.path());
    let url = node.url();
    let roots = dir.path().join("roots");
    let (r, t) = (rid_n(1), token_n(1));
    assert_eq!(claim(&url, &r, &sha(&t)).0, 200);
    assert_eq!(put(&url, &r, &t, &env(&r, 1, 0)).0, 200);
    // a crash in the middle of a write leaves a temporary file beside the slot: it is never read
    std::fs::write(roots.join(format!("{r}.tmp4242")), br#"{"token_sha256":"00","owner":"setup","claimed":0,"version":99,"envelope":"#).unwrap();
    assert_eq!(get(&url, &r, &t).1.as_bytes(), &env(&r, 1, 0)[..]);
    assert_eq!(put(&url, &r, &t, &env(&r, 2, 0)).0, 200);
    // a write that fails changes nothing (unix: the folder made read-only, so no temporary file can be made)
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&roots, std::fs::Permissions::from_mode(0o500)).unwrap();
        if std::fs::write(roots.join("probe"), b"").is_err() {
            let storage = (500, r#"{"error":"storage error"}"#.to_string());
            assert_eq!(put(&url, &r, &t, &env(&r, 3, 0)), storage);
            assert_eq!(claim(&url, &rid_n(2), &sha(&token_n(2))), storage);
            assert_eq!(del(&url, &r, &t), storage);
            std::fs::set_permissions(&roots, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(get(&url, &r, &t).1.as_bytes(), &env(&r, 2, 0)[..], "the stored copy is whole");
            assert_eq!(get(&url, &rid_n(2), &token_n(2)).0, 404);
        } else {
            // running as a user the permissions do not stop (root): nothing to check here
            let _ = std::fs::remove_file(roots.join("probe"));
            std::fs::set_permissions(&roots, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
    // a slot file damaged on disk: not found for any token, taken for claims (kept for the operator), counted for nobody
    let damaged = rid_n(7);
    std::fs::write(roots.join(&damaged), br#"{"token_sha256":"#).unwrap();
    for x in [get(&url, &damaged, &t), put(&url, &damaged, &t, &env(&damaged, 1, 0)), del(&url, &damaged, &t)] {
        assert_eq!(x, (404, NOT_FOUND.to_string()));
    }
    assert_eq!(claim(&url, &damaged, &sha(&t)), (409, r#"{"error":"slot exists"}"#.to_string()));
    for i in 3..=5 {
        assert_eq!(claim(&url, &rid_n(i), &sha(&token_n(i))).0, 200);
    }
    assert_eq!(claim(&url, &rid_n(6), &sha(&token_n(6))).1, r#"{"error":"slot limit"}"#);
    // a restart keeps everything, the stored version included
    drop(node);
    node = roots_node(dir.path());
    let url = node.url();
    assert_eq!(get(&url, &r, &t).1.as_bytes(), &env(&r, 2, 0)[..]);
    assert_eq!(put(&url, &r, &t, &env(&r, 2, 1)).1, r#"{"error":"version must increase"}"#);
    // no temporary file of the node's own is left: the slots, the damaged file, the lock and the planted leftover
    let mut names: Vec<String> = std::fs::read_dir(&roots).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    let mut want = vec![r.clone(), rid_n(3), rid_n(4), rid_n(5), damaged, ".lock".into(), format!("{r}.tmp4242")];
    want.sort();
    assert_eq!(names, want);
}

/// Unix permissions stand in for a passing read error (too many open files, a file system hiccup).
#[cfg(unix)]
#[test]
fn a_slot_file_the_node_cannot_read_is_an_error_not_a_free_place() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let node = roots_node(dir.path());
    let url = node.url();
    let roots = dir.path().join("roots");
    for i in 1..=4 {
        assert_eq!(claim(&url, &rid_n(i), &sha(&token_n(i))).0, 200);
    }
    assert_eq!(put(&url, &rid_n(1), &token_n(1), &env(&rid_n(1), 1, 0)).0, 200);
    let limit = r#"{"error":"slot limit"}"#.to_string();
    assert_eq!(claim(&url, &rid_n(5), &sha(&token_n(5))), (409, limit.clone()));
    let mode = |m: u32| {
        for i in 1..=4 {
            std::fs::set_permissions(roots.join(rid_n(i)), std::fs::Permissions::from_mode(m)).unwrap();
        }
    };
    mode(0o000);
    if std::fs::read(roots.join(rid_n(1))).is_ok() {
        // running as a user the permissions do not stop (root): nothing to check here
        mode(0o600);
        return;
    }
    // not "not found" for the owner, and not a free place for a claim: 500 until the files can be read
    let storage = (500, r#"{"error":"storage error"}"#.to_string());
    assert_eq!(get(&url, &rid_n(1), &token_n(1)), storage);
    assert_eq!(put(&url, &rid_n(1), &token_n(1), &env(&rid_n(1), 2, 0)), storage);
    assert_eq!(del(&url, &rid_n(2), &token_n(2)), storage);
    assert_eq!(claim(&url, &rid_n(5), &sha(&token_n(5))), storage);
    assert_eq!(claim(&url, &rid_n(1), &sha(&token_n(9))), storage);
    assert!(!roots.join(rid_n(5)).exists());
    // readable again: everything as it was, and still at the limit
    mode(0o600);
    assert_eq!(get(&url, &rid_n(1), &token_n(1)).1.as_bytes(), &env(&rid_n(1), 1, 0)[..]);
    assert_eq!(claim(&url, &rid_n(5), &sha(&token_n(5))), (409, limit));
    assert_eq!(del(&url, &rid_n(2), &token_n(2)).0, 200);
    assert_eq!(claim(&url, &rid_n(5), &sha(&token_n(5))).0, 200);
}

#[test]
fn root_ids_cannot_reach_outside_the_slot_folder() {
    let dir = tempfile::tempdir().unwrap();
    let node = roots_node(dir.path());
    let url = node.url();
    let (r, t) = (rid_n(1), token_n(1));
    assert_eq!(claim(&url, &r, &sha(&t)).0, 200);
    // planted outside the slot folder: files that would answer like a slot with token t if a path reached them
    let canary = format!(r#"{{"token_sha256":"{}","owner":"setup","claimed":0,"version":1,"envelope":"CANARY"}}"#, sha(&t));
    for p in ["canary", "accounts/canary", "setup-code"] {
        std::fs::write(dir.path().join(p), &canary).unwrap();
    }
    let listing = |p: &Path| {
        let mut v: Vec<String> = walk(p).into_iter().filter(|f| !f.starts_with("roots/")).collect();
        v.sort();
        v
    };
    let before = listing(dir.path());
    let ids = [
        "..%2fcanary", "..%2Fcanary", "%2e%2e%2fcanary", "%2E%2E%2Fsetup-code", "..%2f..%2faccounts%2fcanary", "%2fetc%2fpasswd",
        "%00", "canary%00", ".lock", "%FF%FE", "..%5ccanary", "..", "%2e%2e", ".", "%2e",
    ];
    let mut paths: Vec<String> = ids.iter().map(|i| format!("/v1/roots/{i}")).collect();
    paths.extend([format!("/v1/roots/{r}%2f..%2f..%2fcanary"), format!("/v1/roots/{r}%00"), "/v1/roots/../canary".into(), "/v1/roots/../../setup-code".into(), "/v1/roots/./../canary".into(), format!("/v1/roots/{r}/../../canary")]);
    let token = format!("x-evr-token: {t}\r\n");
    let body = env(&r, 1, 0);
    for path in &paths {
        for (method, headers, b) in [("GET", token.as_str(), &b""[..]), ("PUT", token.as_str(), &body[..]), ("DELETE", token.as_str(), &b""[..])] {
            let (status, text) = tcp(&url, method, path, headers, b);
            assert!(!(200..400).contains(&status) && !text.contains("CANARY"), "{method} {path}: {status} {text}");
        }
        let setup = format!("x-evd-setup: {CODE}\r\n");
        let (status, text) = tcp(&url, "POST", &format!("{path}/claim"), &setup, claim_body(&sha(&t)).as_bytes());
        assert!(!(200..400).contains(&status) && !text.contains("CANARY"), "claim {path}: {status} {text}");
    }
    // the ones that reach the routes get the table's answers
    for i in ["..%2fcanary", "%2e%2e%2fcanary", ".lock", "%FF%FE", "%00"] {
        assert_eq!(tcp(&url, "GET", &format!("/v1/roots/{i}"), &token, b""), (404, NOT_FOUND.to_string()), "{i}");
        let setup = format!("x-evd-setup: {CODE}\r\n");
        assert_eq!(tcp(&url, "POST", &format!("/v1/roots/{i}/claim"), &setup, claim_body(&sha(&t)).as_bytes()), (400, r#"{"error":"bad claim"}"#.to_string()), "{i}");
    }
    // nothing outside the slot folder was written, read out or changed, and the real slot is untouched
    assert_eq!(listing(dir.path()), before);
    for p in ["canary", "accounts/canary", "setup-code"] {
        assert_eq!(std::fs::read_to_string(dir.path().join(p)).unwrap(), canary);
    }
    let names: Vec<String> = std::fs::read_dir(dir.path().join("roots")).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    assert!(names.iter().all(|n| n == &r || n == ".lock"), "{names:?}");
    assert_eq!(put(&url, &r, &t, &env(&r, 1, 0)).0, 200);
}

/// Every file below `root`, as a path relative to it.
fn walk(root: &Path) -> Vec<String> {
    let mut out = vec![];
    let mut todo = vec![root.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                todo.push(p);
            } else {
                out.push(p.strip_prefix(root).unwrap().to_string_lossy().into_owned());
            }
        }
    }
    out
}

#[test]
fn replayed_root_requests_change_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let node = roots_node(dir.path());
    let url = node.url();
    let a = registered(&url);
    let (r, t) = (rid_n(1), token_n(1));
    let body = claim_body(&sha(&t));
    let path = format!("/v1/roots/{r}/claim");
    let captured = signed(&a, &r, body.as_bytes(), unix_now());
    assert_eq!(send(&url, "POST", &path, &captured, body.as_bytes()).0, 200);
    // the same signed claim again: refused as a replay, before anything else
    let replayed = (409, r#"{"error":"replayed request"}"#.to_string());
    assert_eq!(send(&url, "POST", &path, &captured, body.as_bytes()), replayed);
    // and still refused after the slot is gone: it does not claim the rid back
    assert_eq!(del(&url, &r, &t).0, 200);
    assert_eq!(send(&url, "POST", &path, &captured, body.as_bytes()), replayed);
    // the same signature in upper case is the same signature
    let upper: Vec<(&str, String)> = captured.iter().map(|(k, v)| (*k, if *k == "x-evd-sig" { v.to_uppercase() } else { v.clone() })).collect();
    assert_ne!(upper, captured);
    assert_eq!(send(&url, "POST", &path, &upper, body.as_bytes()), replayed);
    assert_eq!(get(&url, &r, &t).0, 404);
    // a captured PUT sent again after a newer one
    assert_eq!(claim(&url, &r, &sha(&t)).0, 200);
    let old = env(&r, 1, 0);
    assert_eq!(put(&url, &r, &t, &old).0, 200);
    assert_eq!(put(&url, &r, &t, &env(&r, 2, 0)).0, 200);
    assert_eq!(put(&url, &r, &t, &old), (409, r#"{"error":"version must increase"}"#.to_string()));
    assert_eq!(get(&url, &r, &t).1.as_bytes(), &env(&r, 2, 0)[..]);
    // a captured DELETE sent again after the rid was claimed with a new token: nothing erased
    assert_eq!(del(&url, &r, &t).0, 200);
    let t2 = token_n(2);
    assert_eq!(claim(&url, &r, &sha(&t2)).0, 200);
    assert_eq!(del(&url, &r, &t), (404, NOT_FOUND.to_string()));
    assert_eq!(put(&url, &r, &t2, &env(&r, 1, 0)).0, 200);
    // a setup-code claim sent again
    assert_eq!(claim(&url, &r, &sha(&t2)), (409, r#"{"error":"slot exists"}"#.to_string()));
}
