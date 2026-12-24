//! Authenticator codes (`--totp`) on a real node over HTTP: docs/DESIGN.md "Signing in", design 8 (b).

use evolve_drive_core::crypto::blake3_hex;
use evolve_drive_core::keys::KdfParams;
use evolve_drive_core::{pair, totp, Drive, NewDevice};
use evolve_drive_node::client::Client;
use evolve_drive_node::server::{When, Who, ROUTES};
use evolve_drive_node::{spawn, Config, NodeHandle};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const CODE: &str = "TEST-SETUP-CODE-0001";
const PASS: &str = "a long sample passphrase";
/// The node's code clock starts here (a Tuesday in 2026); request signatures use the real time.
const T0: u64 = 1_766_000_010;

fn real_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

struct Reply {
    status: u16,
    body: String,
}

impl Reply {
    fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap_or(serde_json::Value::Null)
    }
    fn is(&self, status: u16, error: &str) -> bool {
        self.status == status && self.json()["error"] == error
    }
}

impl std::fmt::Debug for Reply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.status, self.body)
    }
}

/// A node with its own code clock, and a fresh client address per request (the node takes `x-forwarded-for` from a
/// peer on loopback), so tests stay under the per-client limits unless they test them.
struct Node {
    node: Option<NodeHandle>,
    url: String,
    dir: PathBuf,
    clock: Arc<AtomicU64>,
    ip: AtomicU32,
    /// Trailing spaces added to JSON bodies: the same write twice in one second would carry the same signature.
    pad: AtomicU32,
    totp: bool,
    _tmp: tempfile::TempDir,
}

impl Node {
    fn start(totp: bool) -> Node {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("node-data");
        let clock = Arc::new(AtomicU64::new(T0));
        let mut n = Node { node: None, url: String::new(), dir, clock, ip: AtomicU32::new(1), pad: AtomicU32::new(0), totp, _tmp: tmp };
        n.restart(totp);
        n
    }

    fn restart(&mut self, totp: bool) {
        self.node = None; // stops the old one first
        let mut cfg = Config::new(self.dir.clone());
        cfg.setup_code = Some(CODE.into());
        cfg.max_accounts = 10;
        cfg.roots = true;
        cfg.totp = totp;
        let c = self.clock.clone();
        cfg.totp_clock = Arc::new(move || c.load(Ordering::SeqCst));
        let node = spawn(cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
        self.url = node.url();
        self.node = Some(node);
        self.totp = totp;
    }

    fn now(&self) -> u64 {
        self.clock.load(Ordering::SeqCst)
    }
    fn advance(&self, secs: u64) {
        self.clock.fetch_add(secs, Ordering::SeqCst);
    }
    fn step(&self) -> u64 {
        self.now() / totp::PERIOD
    }

    fn client(&self) -> Client {
        Client::new(&self.url).unwrap()
    }

    fn next_ip(&self) -> String {
        let i = self.ip.fetch_add(1, Ordering::SeqCst);
        format!("10.{}.{}.{}", i >> 16 & 255, i >> 8 & 255, i & 255)
    }

    fn raw_from(&self, ip: &str, method: &str, path: &str, headers: &[(&str, String)], body: &[u8]) -> Reply {
        let agent = ureq::AgentBuilder::new().redirects(0).build();
        let mut r = agent.request(method, &format!("{}{path}", self.url)).set("x-forwarded-for", ip);
        for (k, v) in headers {
            r = r.set(k, v);
        }
        let resp = match r.send_bytes(body) {
            Ok(resp) => resp,
            Err(ureq::Error::Status(_, resp)) => resp,
            Err(e) => panic!("{method} {path}: {e}"),
        };
        Reply { status: resp.status(), body: resp.into_string().unwrap_or_default() }
    }

    fn raw(&self, method: &str, path: &str, headers: &[(&str, String)], body: &[u8]) -> Reply {
        self.raw_from(&self.next_ip(), method, path, headers, body)
    }

    fn signed_from(&self, ip: &str, d: &Drive, method: &str, path: &str, body: &[u8]) -> Reply {
        let h: Vec<(&str, String)> = d.sign(method, path, body, real_now()).headers().into_iter().collect();
        self.raw_from(ip, method, path, &h, body)
    }

    fn signed(&self, d: &Drive, method: &str, path: &str, body: &[u8]) -> Reply {
        self.signed_from(&self.next_ip(), d, method, path, body)
    }

    /// Whether device `d` may sync: the status of a signed read of the update log.
    fn sync_status(&self, d: &Drive) -> Reply {
        self.signed(d, "GET", &format!("/v1/accounts/{}/updates/head", d.account_id()), b"")
    }

    fn verify(&self, d: &Drive, code: &str) -> Reply {
        self.verify_with(d, serde_json::json!({ "key": d.totp_key().as_str(), "code": code }))
    }

    fn body(&self, v: serde_json::Value) -> Vec<u8> {
        let pad = self.pad.fetch_add(1, Ordering::SeqCst) % 1000;
        (v.to_string() + &" ".repeat(pad as usize)).into_bytes()
    }

    fn verify_with(&self, d: &Drive, body: serde_json::Value) -> Reply {
        self.signed(d, "POST", &format!("/v2/accounts/{}/totp/verify", d.account_id()), &self.body(body))
    }

    fn put_totp(&self, d: &Drive, body: serde_json::Value) -> Reply {
        self.signed(d, "PUT", &format!("/v2/accounts/{}/totp", d.account_id()), &self.body(body))
    }

    fn account_dir(&self, d: &Drive) -> PathBuf {
        self.dir.join("accounts").join(d.account_id())
    }

    /// The stored codes file as text ("" when there is none).
    fn totp_file(&self, d: &Drive) -> String {
        fs::read_to_string(self.account_dir(d).join("totp.json")).unwrap_or_default()
    }
}

/// A new account and its first device.
fn account(n: &Node) -> Drive {
    let (d, reg) = Drive::create_account(PASS, KdfParams::FAST).unwrap();
    n.client().register(&d, &reg, CODE).unwrap();
    d
}

/// Another device of `a`'s account through the Emergency Kit (only while codes are off).
fn kit_device(n: &Node, a: &Drive) -> Drive {
    let c = n.client();
    let sealed = c.fetch_keyring(&a.account_id(), &a.recovery_token()).unwrap();
    let (d, dev, cert) = Drive::recover(&a.account_id(), &sealed, PASS, &a.secret_key_display()).unwrap();
    c.register_recovered_device(&a.account_id(), &a.recovery_token(), &dev, &cert).unwrap();
    d
}

/// A new device's request, answered and granted by `a` (pairing v3 through the node's mailbox).
fn pair_through(c: &Client, a: &Drive, nd: &mut NewDevice) -> Result<Drive, String> {
    let np = nd.nameplate();
    c.post_pair_request(&np, &nd.owner_token(), &nd.request())?;
    let req = c.get_pair_request(&pair::nameplate(&nd.code()).unwrap())?;
    let ap = a.begin_pairing(&nd.code(), &req).map_err(|e| e.to_string())?;
    c.post_pair_response(a, &np, ap.response())?;
    let mac = nd.confirm(&c.get_pair_response(&np)?).map_err(|e| e.to_string())?;
    c.post_confirm(&np, &nd.owner_token(), &mac)?;
    let grant = a.complete_pairing(&ap, &c.get_confirm(&np)?).map_err(|e| e.to_string())?;
    c.post_grant(a, &np, &grant)?;
    nd.accept(&c.get_grant(&np)?).map_err(|e| e.to_string())
}

struct Phone {
    secret: zeroize::Zeroizing<[u8; 32]>,
    recovery: Vec<zeroize::Zeroizing<String>>,
}

impl Phone {
    fn new() -> (Phone, Vec<String>) {
        let (recovery, hashes) = totp::recovery_codes();
        (Phone { secret: totp::new_secret(), recovery }, hashes)
    }
    fn code(&self, step: u64) -> String {
        totp::code_at(&*self.secret, step).to_string()
    }
    /// Six digits that are no code of this phone near `step`.
    fn wrong(&self, step: u64) -> String {
        let near: Vec<String> = (step.saturating_sub(2)..=step + 2).map(|s| self.code(s)).collect();
        (0..10).map(|d| d.to_string().repeat(6)).find(|c| !near.contains(c)).unwrap()
    }
    /// The setup body for this phone with a code for `step`.
    fn setup(&self, d: &Drive, hashes: &[String], step: u64) -> serde_json::Value {
        serde_json::json!({ "key": d.totp_key().as_str(), "secret": hex::encode(*self.secret), "code": self.code(step), "recovery": hashes })
    }
}

/// Turns codes on from device `d` with a new phone (its code for the current step). The node's clock then moves on one
/// step, so the next code is new.
fn enrol(n: &Node, d: &Drive) -> Phone {
    let (p, hashes) = Phone::new();
    let r = n.put_totp(d, p.setup(d, &hashes, n.step()));
    assert_eq!(r.status, 200, "{r:?}");
    n.advance(totp::PERIOD);
    p
}

#[test]
fn off_by_default_routes_unknown() {
    // Without --totp: the code routes answer exactly as an unknown path, health says nothing, and no file is added.
    let n = Node::start(false);
    let a = account(&n);
    let b = kit_device(&n, &a);
    let aid = a.account_id();
    let unknown = n.signed(&a, "POST", &format!("/v2/accounts/{aid}/nothing-here"), b"{}");
    let totp_routes: Vec<_> = ROUTES.iter().filter(|r| r.3 == When::Totp).collect();
    assert_eq!(totp_routes.len(), 6);
    for &&(path, method, ..) in &totp_routes {
        let path = path.replace(":aid", &aid);
        let r = n.signed(&a, method, &path, br#"{"key":"00","code":"123456"}"#);
        assert_eq!((r.status, r.body.as_str()), (unknown.status, unknown.body.as_str()), "{method} {path}");
        let r = n.raw("POST", &path, &[], br#"{"device":"00","token":"00"}"#);
        assert_eq!(r.status, unknown.status, "unsigned {path}");
    }
    let health = n.raw("GET", "/v1/health", &[], b"").json();
    assert!(health.get("auth").is_none(), "{health}");
    assert_eq!(n.sync_status(&b).status, 200);
    let mut names: Vec<String> = fs::read_dir(n.account_dir(&a)).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    assert_eq!(names, ["account.json", "blobs", "devices", "seen", "updates"], "nothing new is stored with the flag off");

    // With --totp, health says so; an account without codes works exactly as before and still stores nothing new.
    let mut n = n;
    n.restart(true);
    assert_eq!(n.raw("GET", "/v1/health", &[], b"").json()["auth"], serde_json::json!(["totp-1"]));
    let c = kit_device(&n, &a);
    assert_eq!(n.sync_status(&c).status, 200);
    // a device that sends a code to an account without codes is told so, and still nothing is stored
    assert!(n.verify(&c, "123456").is(409, "codes are off for this account"));
    let mut names2: Vec<String> = fs::read_dir(n.account_dir(&a)).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names2.sort();
    assert_eq!(names2, names);
    let list = n.client().device_info(&a).unwrap();
    assert_eq!(list.len(), 3);
    assert!(n.signed(&a, "GET", &format!("/v1/accounts/{aid}/devices"), b"").json()["info"][0].get("marked").is_none(), "no mark field with codes off");

    // Codes on, then the node restarted without --totp: no check runs (the operator's choice), the routes are unknown again.
    let _p = enrol(&n, &a);
    assert!(n.sync_status(&b).is(401, "code required"));
    n.restart(false);
    assert_eq!(n.sync_status(&b).status, 200, "without --totp no gate runs");
    let r = n.signed(&a, "GET", &format!("/v2/accounts/{aid}/totp"), b"");
    assert_eq!(r.status, 404);
}

#[test]
fn enable_needs_valid_code() {
    let n = Node::start(true);
    let a = account(&n);
    let b = kit_device(&n, &a);
    let (p, hashes) = Phone::new();
    // a wrong code, or one two steps away, turns nothing on
    for code in [p.wrong(n.step()), p.code(n.step() + 2), p.code(n.step() - 2)] {
        let mut body = p.setup(&a, &hashes, n.step());
        body["code"] = code.into();
        assert!(n.put_totp(&a, body).is(403, "wrong code"));
    }
    assert_eq!(n.totp_file(&a), "", "nothing stored");
    assert_eq!(n.sync_status(&b).status, 200, "codes still off");
    // the right code: on; this device is let in, every other device must type a code
    let r = n.put_totp(&a, p.setup(&a, &hashes, n.step()));
    assert_eq!((r.status, r.json()["codes_left"].as_u64()), (200, Some(10)), "{r:?}");
    let stored = n.totp_file(&a);
    for secret_form in [hex::encode(*p.secret), totp::secret_text(&*p.secret).to_string()] {
        assert!(!stored.contains(&secret_form), "the secret is sealed on disk");
    }
    for c in &p.recovery {
        assert!(!stored.contains(c.as_str()) && !stored.contains(&c.replace('-', "")), "recovery codes are stored hashed");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for f in ["totp.json", "totp.lock", &format!("verified/{}", a.device_pub())] {
            assert_eq!(fs::metadata(n.account_dir(&a).join(f)).unwrap().permissions().mode() & 0o777, 0o600, "{f}");
        }
    }
    assert_eq!(n.sync_status(&a).status, 200);
    assert!(n.sync_status(&b).is(401, "code required"));
    // the code it was turned on with is used up
    assert!(n.verify(&b, &p.code(n.step())).is(403, "wrong code"));
    n.advance(totp::PERIOD);
    assert_eq!(n.verify(&b, &p.code(n.step())).status, 200);
    assert_eq!(n.sync_status(&b).status, 200);

    // Replacing needs a proof: the device's own code from the last 10 minutes, a current code or a recovery code.
    n.advance(601);
    let (p2, h2) = Phone::new();
    assert!(n.put_totp(&a, p2.setup(&a, &h2, n.step())).is(401, "code required"), "no fresh code and no current one");
    let mut body = p2.setup(&a, &h2, n.step());
    body["current"] = p.wrong(n.step()).into();
    assert!(n.put_totp(&a, body.clone()).is(403, "wrong code"));
    body["current"] = p.code(n.step()).into();
    let r = n.put_totp(&a, body);
    assert_eq!(r.status, 200, "{r:?}");
    n.advance(totp::PERIOD);
    assert!(n.verify(&b, &p.code(n.step())).is(403, "wrong code"), "the old phone no longer works");
    assert!(n.verify(&b, &p.recovery[0]).is(403, "wrong code"), "nor its recovery codes");
    assert_eq!(n.verify(&b, &p2.code(n.step())).status, 200, "the new phone does");
    // a wrong key cannot replace the phone even from a fresh device (it would lock every other device out)
    let (p3, h3) = Phone::new();
    let mut body = p3.setup(&b, &h3, n.step());
    body["key"] = hex::encode([7u8; 32]).into();
    assert!(n.put_totp(&b, body).is(403, "wrong code"));

    // turning off: a proof again, then every mark and the file go
    n.advance(601);
    let off = |current: Option<String>| {
        let mut body = serde_json::json!({ "key": a.totp_key().as_str() });
        if let Some(c) = current {
            body["current"] = c.into();
        }
        n.signed(&a, "DELETE", &format!("/v2/accounts/{}/totp", a.account_id()), body.to_string().as_bytes())
    };
    assert!(off(None).is(401, "code required"));
    let r = off(Some(p2.code(n.step())));
    assert_eq!(r.status, 200, "{r:?}");
    assert_eq!(n.totp_file(&a), "");
    assert!(!n.account_dir(&a).join("verified").exists());
    assert!(off(Some(p2.code(n.step() + 1))).is(409, "codes are off for this account"));
    let c = kit_device(&n, &a);
    assert_eq!(n.sync_status(&c).status, 200, "a new device needs no code");
}

#[test]
fn window_plus_minus_one() {
    let n = Node::start(true);
    let a = account(&n);
    let b = kit_device(&n, &a);
    let p = enrol(&n, &a);
    n.advance(10 * totp::PERIOD);
    let t = n.step();
    assert!(n.verify(&b, &p.code(t + 2)).is(403, "wrong code"));
    assert!(n.verify(&b, &p.code(t - 2)).is(403, "wrong code"));
    assert!(n.verify(&b, &p.code(t + 3)).is(403, "wrong code"));
    for s in [t - 1, t, t + 1] {
        assert_eq!(n.verify(&b, &p.code(s)).status, 200, "step {s} of T={t}");
    }
    // the step is persisted: T+1 was used, so nothing up to it is accepted again, also after a restart
    let mut n = n;
    n.restart(true);
    assert!(n.verify(&b, &p.code(t + 1)).is(403, "wrong code"));
    n.advance(totp::PERIOD);
    assert_eq!(n.verify(&b, &p.code(t + 2)).status, 200);
}

#[test]
fn same_step_replay_refused() {
    let n = Node::start(true);
    let a = account(&n);
    let b = kit_device(&n, &a);
    let c = kit_device(&n, &a);
    let p = enrol(&n, &a);
    let t = n.step();
    assert_eq!(n.verify(&b, &p.code(t)).status, 200);
    // a second device within the same 30 seconds waits for the next code
    assert!(n.verify(&c, &p.code(t)).is(403, "wrong code"));
    assert!(n.verify(&c, &p.code(t - 1)).is(403, "wrong code"), "an earlier step neither");
    assert_eq!(n.verify(&c, &p.code(t + 1)).status, 200, "the next one works");
    assert_eq!(n.sync_status(&c).status, 200);
}

#[test]
fn lockout_escalates_and_survives_restart() {
    let mut n = Node::start(true);
    let a = account(&n);
    let b = kit_device(&n, &a);
    let c = kit_device(&n, &a);
    let p = enrol(&n, &a);
    let wrong = |n: &Node, k: usize| {
        for i in 0..k {
            let r = n.verify(&b, &p.wrong(n.step()));
            assert!(r.is(403, "wrong code"), "wrong code {i}: {r:?}");
        }
    };
    let blocked = |n: &Node| {
        let r = n.verify(&b, &p.code(n.step()));
        assert!(r.is(429, "too many wrong codes; try again later"), "{r:?}");
        r.json()["retry_after"].as_u64().unwrap()
    };
    wrong(&n, 5);
    assert_eq!(blocked(&n), 900, "5 wrong codes block tries for 15 minutes, even the right code");
    // a block refuses before anything is checked or counted, and a recovery code waits too
    assert!(n.verify(&b, &p.recovery[0]).is(429, "too many wrong codes; try again later"));
    n.advance(899);
    assert_eq!(blocked(&n), 1);
    n.advance(1);
    wrong(&n, 5);
    assert_eq!(blocked(&n), 1800, "5 more double it");
    n.restart(true);
    assert_eq!(blocked(&n), 1800, "the block survives a restart");
    n.advance(1800);
    let r = n.verify(&b, &p.code(n.step()));
    assert_eq!((r.status, r.json()["failed"].as_u64()), (200, Some(10)), "the right code: N failed attempts, then reset");
    wrong(&n, 5);
    assert_eq!(blocked(&n), 900, "reset on success");
    // doubling stops at a day
    let mut want = 900;
    for _ in 0..8 {
        let left = blocked(&n);
        assert_eq!(left, want.min(86_400));
        n.advance(left);
        wrong(&n, 5);
        want *= 2;
    }
    assert_eq!(blocked(&n), 86_400);
    // only this device is blocked: a marked device keeps working, another device can still type a code
    assert_eq!(n.sync_status(&a).status, 200);
    assert!(n.sync_status(&c).is(401, "code required"));
    assert_eq!(n.verify(&c, &p.code(n.step())).status, 200);
}

#[test]
fn wrong_key_answers_like_wrong_code() {
    let n = Node::start(true);
    let a = account(&n);
    let b = kit_device(&n, &a);
    let p = enrol(&n, &a);
    let t = n.step();
    assert_eq!(n.verify(&a, &p.code(t)).status, 200);
    let wrong_key = hex::encode([9u8; 32]);
    let replies = [
        n.verify(&b, &p.wrong(t)),                                                                                // wrong code
        n.verify_with(&b, serde_json::json!({ "key": wrong_key, "code": p.code(t + 1) })),                        // right code, wrong key
        n.verify(&b, &p.code(t)),                                                                                 // a used code
        n.verify_with(&b, serde_json::json!({ "key": wrong_key, "code": p.recovery[1].as_str() })),               // recovery code, wrong key
        n.verify(&b, "ABCDE-FGHIJ-KLMNO-PQRST-UVWXY-Z"),                                                          // not a recovery code
    ];
    for r in &replies {
        assert_eq!((r.status, r.body.as_str()), (403, r#"{"error":"wrong code"}"#));
    }
    // all five counted (5 in a row: 15 minutes for this device); neither the right code with a wrong key nor the recovery code was used up
    assert!(n.verify(&b, &p.code(t + 1)).is(429, "too many wrong codes; try again later"));
    n.advance(900);
    let r = n.verify(&b, &p.code(n.step()));
    assert_eq!((r.status, r.json()["failed"].as_u64(), r.json()["codes_left"].as_u64()), (200, Some(5), Some(10)), "{r:?}");
}

#[test]
fn recovery_code_works_once() {
    let n = Node::start(true);
    let a = account(&n);
    let b = kit_device(&n, &a);
    let p = enrol(&n, &a);
    let r = n.verify(&b, &p.recovery[0]);
    assert_eq!((r.status, r.json()["codes_left"].as_u64()), (200, Some(9)), "{r:?}");
    assert!(n.verify(&b, &p.recovery[0]).is(403, "wrong code"), "used once");
    let typed = p.recovery[3].to_lowercase().replace('-', " ");
    assert_eq!(n.verify(&b, &typed).json()["codes_left"].as_u64(), Some(8), "case and spaces do not matter");
    // Lost phone: right after a recovery code this device may set up a new phone without another code (10 minutes).
    let (p2, h2) = Phone::new();
    let r = n.put_totp(&b, p2.setup(&b, &h2, n.step()));
    assert_eq!((r.status, r.json()["codes_left"].as_u64()), (200, Some(10)), "{r:?}");
    assert!(n.verify(&a, &p.recovery[1]).is(403, "wrong code"), "a new phone setup replaces every recovery code");
    assert_eq!(n.verify(&a, &p2.recovery[1]).status, 200);
    // the window closes after 10 minutes
    n.advance(601);
    let (p3, h3) = Phone::new();
    assert!(n.put_totp(&a, p3.setup(&a, &h3, n.step())).is(401, "code required"));
    // a recovery code is also a proof for replacing
    let mut body = p3.setup(&a, &h3, n.step());
    body["current"] = p2.recovery[2].as_str().into();
    assert_eq!(n.put_totp(&a, body).status, 200);
}

#[test]
fn unmarked_device_401_on_every_gated_route() {
    let n = Node::start(true);
    let a = account(&n);
    let b = kit_device(&n, &a);
    let other = kit_device(&n, &a);
    let sealed_before = n.client().fetch_keyring(&a.account_id(), &a.recovery_token()).unwrap();
    let p = enrol(&n, &a);
    let aid = a.account_id();
    let blob = vec![5u8; 300];
    let bid = blake3_hex(&blob);
    let np = NewDevice::begin().nameplate();
    let rid = "0123456789abcdef0123456789abcdef";
    // Every route a registered device signs, from the node's own route list (the router is built from it, so a new
    // signed route is checked here without editing this test). The gate answers before any body is looked at.
    let routes: Vec<(&str, String, Vec<u8>)> = ROUTES
        .iter()
        .filter(|r| r.2 == Who::Signed)
        .map(|&(path, method, ..)| {
            let concrete = path.replace(":aid", &aid).replace(":dev", &other.device_pub()).replace(":id", &bid).replace(":np", &np).replace(":rid", rid);
            let body = match (method, path) {
                ("PUT", "/v1/accounts/:aid/blobs/:id") => blob.clone(),
                ("POST", "/v1/accounts/:aid/updates") => vec![1u8; 300],
                ("POST", "/v1/roots/:rid/claim") => format!(r#"{{"token_sha256":"{}"}}"#, "a".repeat(64)).into_bytes(),
                ("GET", _) | ("DELETE", "/v1/accounts/:aid/devices/:dev") | ("DELETE", "/v2/pair/:np") => vec![],
                _ => b"{}".to_vec(),
            };
            (method, concrete, body)
        })
        .collect();
    assert_eq!(routes.len(), 15, "{routes:?}");
    // the Kit routes: the keyring read also carries a device signature (Change passphrase)
    let kit: Vec<(&str, &str)> = ROUTES.iter().filter(|r| r.2 == Who::Kit).map(|r| (r.0, r.1)).collect();
    assert_eq!(kit, [("/v1/accounts/:aid/keyring", "GET"), ("/v1/accounts/:aid/devices", "POST")]);
    let with_recovery = |d: &Drive, method: &str, path: &str, body: &[u8]| {
        let mut h: Vec<(&str, String)> = d.sign(method, path, body, real_now()).headers().into_iter().collect();
        h.push(("x-evd-recovery", a.recovery_token()));
        n.raw(method, path, &h, body)
    };
    let keyring = format!("/v1/accounts/{aid}/keyring");
    for (method, path, body) in &routes {
        let r = n.signed(&b, method, path, body);
        assert_eq!((r.status, r.body.as_str()), (401, r#"{"error":"code required"}"#), "{method} {path}");
    }
    assert!(with_recovery(&b, "GET", &keyring, b"").is(401, "code required"));
    // the recovery-token routes without a grant
    let kr = n.raw("GET", &keyring, &[("x-evd-recovery", a.recovery_token())], b"");
    assert!(kr.is(401, "code required"), "{kr:?}");
    let sealed = n.client().fetch_keyring(&aid, &a.recovery_token()).unwrap_err();
    assert!(sealed.starts_with("401"), "{sealed}");
    // a device certificate the node accepts (as a Kit sign-in makes after its keyring read)
    let (_, dev, cert) = Drive::recover(&aid, &sealed_before, PASS, &a.secret_key_display()).unwrap();
    let add = n.raw("POST", &format!("/v1/accounts/{aid}/devices"), &[("x-evd-recovery", a.recovery_token())], serde_json::json!({ "device_pub": dev, "cert": cert }).to_string().as_bytes());
    assert!(add.is(401, "code required"), "{add:?}");
    // the open routes: pinned, and none of them looks for a signature or a mark, so a signed handler listed as Open
    // fails here (unsigned it would answer "missing auth header", signed by this unmarked device "code required")
    let open: Vec<(&str, &str)> = ROUTES.iter().filter(|r| r.2 == Who::Open).map(|r| (r.0, r.1)).collect();
    assert_eq!(
        open,
        [
            ("/v1/health", "GET"),
            ("/v1/accounts/:aid", "PUT"),
            ("/v1/accounts/:aid/keyring/*rest", "ANY"),
            ("/v2/pair/:np", "PUT"),
            ("/v2/pair/:np", "GET"),
            ("/v2/pair/:np/response", "GET"),
            ("/v2/pair/:np/confirm", "PUT"),
            ("/v2/pair/:np/confirm", "GET"),
            ("/v2/pair/:np/grant", "GET"),
            ("/v1/roots/:rid", "GET"),
            ("/v1/roots/:rid", "PUT"),
            ("/v1/roots/:rid", "DELETE"),
        ]
    );
    for &(path, method) in &open {
        let concrete = path.replace(":aid", &aid).replace(":np", &np).replace(":rid", rid).replace("*rest", "old");
        let methods: &[&str] = if method == "ANY" { &["GET", "PUT", "POST", "DELETE"] } else { &[method] };
        for &m in methods {
            let body: &[u8] = if m == "GET" { b"" } else { b"{}" };
            let r = n.raw(m, &concrete, &[], body);
            assert!(!r.is(401, "missing auth header") && !r.is(401, "code required"), "unsigned {m} {concrete}: {r:?}");
            let r = n.signed(&b, m, &concrete, body);
            assert!(!r.is(401, "code required"), "signed by an unmarked device {m} {concrete}: {r:?}");
        }
    }
    // the routes an unmarked device may use, on purpose: the code, Log out, and the status (who turned codes on, when)
    let unmarked: Vec<(&str, &str)> = ROUTES.iter().filter(|r| r.2 == Who::Unmarked).map(|r| (r.0, r.1)).collect();
    assert_eq!(unmarked, [("/v2/accounts/:aid/totp", "GET"), ("/v2/accounts/:aid/totp/verify", "POST"), ("/v2/accounts/:aid/sessions/end", "POST")]);
    let s = n.signed(&b, "GET", &format!("/v2/accounts/{aid}/totp"), b"").json();
    assert_eq!(s, serde_json::json!({ "on": true, "marked": false, "by": a.device_pub(), "since": T0 }), "only who and when");
    assert!(n.verify(&b, &p.wrong(n.step())).is(403, "wrong code"));
    assert_eq!(n.signed(&b, "POST", &format!("/v2/accounts/{aid}/sessions/end"), b"{}").status, 200);
    // marked, none of them answers "code required" any more
    assert_eq!(n.verify(&b, &p.code(n.step())).status, 200);
    for (method, path, body) in &routes {
        let r = n.signed(&b, method, path, body);
        assert!(!r.is(401, "code required"), "{method} {path}: {r:?}");
    }
    assert_eq!(with_recovery(&b, "GET", &keyring, b"").status, 200);
    assert_eq!(n.signed(&b, "GET", &format!("/v2/accounts/{aid}/totp"), b"").json()["marked"], true);
    // a pairing: only a marked approver answers, and the new device asks for a code on its first sync
    let c = n.client();
    let nb = pair_through(&c, &b, &mut NewDevice::begin()).unwrap();
    assert!(n.sync_status(&nb).is(401, "code required"));
    n.advance(totp::PERIOD);
    assert_eq!(n.verify(&nb, &p.code(n.step())).status, 200);
    assert_eq!(n.sync_status(&nb).status, 200);
    n.client().end_session(&b, false).unwrap();
    let Err(e) = pair_through(&c, &b, &mut NewDevice::begin()) else { panic!("an approver without a mark answered") };
    assert!(e.starts_with("401"), "an approver without a mark cannot answer: {e}");
}

#[test]
fn kit_grant_single_use_and_expires() {
    let n = Node::start(true);
    let a = account(&n);
    let aid = a.account_id();
    let p = enrol(&n, &a);
    let rec = || ("x-evd-recovery", a.recovery_token());
    let kit_verify = |code: &str| n.raw("POST", &format!("/v2/accounts/{aid}/totp/verify"), &[rec()], serde_json::json!({ "key": a.totp_key().as_str(), "code": code }).to_string().as_bytes());
    assert!(kit_verify(&p.wrong(n.step())).is(403, "wrong code"));
    // without the recovery token nobody may try
    let r = n.raw("POST", &format!("/v2/accounts/{aid}/totp/verify"), &[("x-evd-recovery", "0".repeat(64))], br#"{"key":"00","code":"1"}"#);
    assert!(r.is(403, "bad recovery token"));
    let r = kit_verify(&p.code(n.step()));
    assert_eq!((r.status, r.json()["failed"].as_u64()), (200, Some(1)), "{r:?}");
    let grant = r.json()["grant"].as_str().unwrap().to_string();
    assert_eq!(grant.len(), 64);
    let g = || ("x-evd-grant", grant.clone());
    // one keyring read
    let kr = n.raw("GET", &format!("/v1/accounts/{aid}/keyring"), &[rec(), g()], b"");
    assert_eq!(kr.status, 200);
    assert!(n.raw("GET", &format!("/v1/accounts/{aid}/keyring"), &[rec(), g()], b"").is(401, "code required"), "a second read");
    // one device add; the new device starts marked
    let sealed: evolve_drive_core::Sealed = serde_json::from_str(&kr.body).unwrap();
    let (d1, dev1, cert1) = Drive::recover(&aid, &sealed, PASS, &a.secret_key_display()).unwrap();
    let add = |dev: &str, cert: &str, grant: &str| n.raw("POST", &format!("/v1/accounts/{aid}/devices"), &[rec(), ("x-evd-grant", grant.to_string())], serde_json::json!({ "device_pub": dev, "cert": cert }).to_string().as_bytes());
    assert_eq!(add(&dev1, &cert1, &grant).status, 200);
    assert_eq!(n.sync_status(&d1).status, 200, "the new device starts marked");
    let (_, dev2, cert2) = Drive::recover(&aid, &sealed, PASS, &a.secret_key_display()).unwrap();
    assert!(add(&dev2, &cert2, &grant).is(401, "code required"), "a second add");
    // a grant expires after 10 minutes, and belongs to one account
    n.advance(totp::PERIOD);
    let grant2 = kit_verify(&p.code(n.step())).json()["grant"].as_str().unwrap().to_string();
    let other = account(&n);
    let kr2 = n.raw("GET", &format!("/v1/accounts/{}/keyring", other.account_id()), &[("x-evd-recovery", other.recovery_token()), ("x-evd-grant", grant2.clone())], b"");
    assert_eq!(kr2.status, 200, "codes are off for the other account: its token alone reads it");
    n.advance(601);
    assert!(n.raw("GET", &format!("/v1/accounts/{aid}/keyring"), &[rec(), ("x-evd-grant", grant2.clone())], b"").is(401, "code required"), "expired");
    // a recovery code works for the Kit too; "remember" unticked gives the new device 12 hours
    let r = n.raw("POST", &format!("/v2/accounts/{aid}/totp/verify"), &[rec()], serde_json::json!({ "key": a.totp_key().as_str(), "code": p.recovery[4].as_str(), "remember": false }).to_string().as_bytes());
    assert_eq!((r.status, r.json()["codes_left"].as_u64()), (200, Some(9)), "{r:?}");
    let grant3 = r.json()["grant"].as_str().unwrap().to_string();
    assert_eq!(add(&dev2, &cert2, &grant3).status, 200);
    let mark: serde_json::Value = serde_json::from_str(&fs::read_to_string(n.account_dir(&a).join("verified").join(&dev2)).unwrap()).unwrap();
    assert_eq!(mark["until"].as_u64(), Some(n.now() + 12 * 3600));
    // a device cannot ask for a grant with the Kit's form
    let r = n.raw("POST", &format!("/v2/accounts/{aid}/totp/verify"), &[rec()], serde_json::json!({ "key": a.totp_key().as_str(), "code": "000000", "device": a.device_pub() }).to_string().as_bytes());
    assert!(r.is(400, "bad code request"));
}

#[test]
fn logout_and_revoke_clear_mark() {
    let n = Node::start(true);
    let a = account(&n);
    let b = kit_device(&n, &a);
    let p = enrol(&n, &a);
    let c = n.client();
    assert_eq!(n.verify(&b, &p.code(n.step())).status, 200);
    assert!(n.account_dir(&a).join("verified").join(b.device_pub()).exists());
    // Log out
    c.end_session(&b, false).unwrap();
    assert!(!n.account_dir(&a).join("verified").join(b.device_pub()).exists());
    assert!(n.sync_status(&b).is(401, "code required"));
    // a revoke takes the mark too
    n.advance(totp::PERIOD);
    assert_eq!(n.verify(&b, &p.code(n.step())).status, 200);
    c.revoke_device(&a, &b.device_pub()).unwrap();
    assert!(!n.account_dir(&a).join("verified").join(b.device_pub()).exists());
    assert!(n.sync_status(&b).is(403, "unknown device"));
    // "Remember this device" unticked: 12 hours
    let d = Node::start(true);
    let a2 = account(&d);
    let b2 = kit_device(&d, &a2);
    let p2 = enrol(&d, &a2);
    let r = d.verify_with(&b2, serde_json::json!({ "key": b2.totp_key().as_str(), "code": p2.code(d.step()), "remember": false }));
    assert_eq!(r.status, 200);
    d.advance(12 * 3600 - 1);
    assert_eq!(d.sync_status(&b2).status, 200);
    d.advance(1);
    assert!(d.sync_status(&b2).is(401, "code required"));
}

#[test]
fn sign_out_others() {
    let n = Node::start(true);
    let a = account(&n);
    let b = kit_device(&n, &a);
    let c = kit_device(&n, &a);
    let p = enrol(&n, &a);
    assert_eq!(n.verify(&b, &p.code(n.step())).status, 200);
    let cl = n.client();
    // an unmarked device cannot sign the others out
    assert!(cl.end_session(&c, true).unwrap_err().starts_with("401"));
    assert_eq!(n.sync_status(&b).status, 200);
    cl.end_session(&a, true).unwrap();
    assert_eq!(n.sync_status(&a).status, 200, "this device stays signed in");
    assert!(n.sync_status(&b).is(401, "code required"));
    // a marked device lets another in with a fresh code (for MCP and screenless tools); an unmarked one cannot
    n.advance(totp::PERIOD);
    let let_in = |by: &Drive, who: &Drive, code: String| n.verify_with(by, serde_json::json!({ "key": by.totp_key().as_str(), "code": code, "device": who.device_pub() }));
    assert!(let_in(&c, &b, p.code(n.step())).is(401, "code required"));
    assert!(let_in(&a, &b, p.wrong(n.step())).is(403, "wrong code"));
    assert!(n.verify_with(&a, serde_json::json!({ "key": a.totp_key().as_str(), "code": p.code(n.step()), "device": "ab".repeat(32) })).is(404, "no such device"));
    assert_eq!(let_in(&a, &b, p.code(n.step())).status, 200);
    assert_eq!(n.sync_status(&b).status, 200);
    let info = n.signed(&a, "GET", &format!("/v1/accounts/{}/devices", a.account_id()), b"").json();
    let marked: Vec<(String, bool)> = info["info"].as_array().unwrap().iter().map(|i| (i["device"].as_str().unwrap().to_string(), i["marked"].as_bool().unwrap())).collect();
    assert!(marked.contains(&(c.device_pub(), false)) && marked.contains(&(b.device_pub(), true)), "{marked:?}");
    // a device let in by another did not type the code: it may not replace codes without one
    let (p2, h2) = Phone::new();
    assert!(n.put_totp(&b, p2.setup(&b, &h2, n.step())).is(401, "code required"));
}

#[test]
fn ask_choice_limits_marks_and_status() {
    let n = Node::start(true);
    let a = account(&n);
    let b = kit_device(&n, &a);
    let p = enrol(&n, &a);
    let status = |d: &Drive| n.signed(d, "GET", &format!("/v2/accounts/{}/totp", d.account_id()), b"").json();
    let s = status(&a);
    assert_eq!((s["on"].as_bool(), s["ask"].as_str(), s["codes_left"].as_u64(), s["failed"].as_u64(), s["fresh"].as_bool(), s["remembered"].as_bool()), (Some(true), Some("once"), Some(10), Some(0), Some(true), Some(true)));
    assert!(n.verify(&b, &p.wrong(n.step())).is(403, "wrong code"));
    assert_eq!(status(&a)["failed"].as_u64(), Some(1), "failed attempts are shown to signed-in devices");
    // a bad choice, then "every day" (the enrolling device is still fresh)
    assert!(n.put_totp(&a, serde_json::json!({ "key": a.totp_key().as_str(), "ask": "hourly" })).is(400, "bad codes setup"));
    assert_eq!(n.put_totp(&a, serde_json::json!({ "key": a.totp_key().as_str(), "ask": "1d" })).status, 200);
    assert_eq!(n.verify(&b, &p.code(n.step())).status, 200);
    n.advance(86_400 - 31);
    assert_eq!(n.sync_status(&b).status, 200);
    n.advance(31);
    assert!(n.sync_status(&b).is(401, "code required"), "a day after its code");
    assert!(n.sync_status(&a).is(401, "code required"), "every device");
    assert_eq!(n.verify(&a, &p.code(n.step())).status, 200);
    assert_eq!(n.put_totp(&a, serde_json::json!({ "key": a.totp_key().as_str(), "ask": "30d" })).status, 200);
    n.advance(29 * 86_400);
    assert_eq!(n.sync_status(&a).status, 200);
    n.advance(86_400);
    assert!(n.sync_status(&a).is(401, "code required"));
}

#[test]
fn operator_totp_off() {
    let n = Node::start(true);
    let a = account(&n);
    let b = kit_device(&n, &a);
    let _p = enrol(&n, &a);
    assert!(n.sync_status(&b).is(401, "code required"));
    let run = |args: &[&str]| {
        let o = std::process::Command::new(env!("CARGO_BIN_EXE_evolve-drive-node")).args(args).arg("--dir").arg(&n.dir).output().unwrap();
        (o.status.code(), String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr))
    };
    let aid = a.account_id();
    let (code, out) = run(&["totp", "off", &aid]);
    assert_eq!(code, Some(0), "{out}");
    assert!(out.contains("authenticator codes are off"), "{out}");
    assert_eq!(n.totp_file(&a), "");
    assert!(!n.account_dir(&a).join("verified").exists());
    assert_eq!(n.sync_status(&b).status, 200, "while the node runs");
    let (code, out) = run(&["totp", "off", &aid]);
    assert_eq!(code, Some(1));
    assert!(out.contains("has no authenticator codes"), "{out}");
    let (code, out) = run(&["totp", "off", "not-an-account"]);
    assert_eq!(code, Some(1));
    assert!(out.contains("not an account id"), "{out}");
    // codes can be turned on again afterwards
    let _p2 = enrol(&n, &b);
    assert!(n.sync_status(&a).is(401, "code required"));
}

#[test]
fn hostile_bodies() {
    let n = Node::start(true);
    let a = account(&n);
    let b = kit_device(&n, &a);
    let p = enrol(&n, &a);
    let aid = a.account_id();
    let key = a.totp_key().to_string();
    let (p2, h2) = Phone::new();
    let good_setup = p2.setup(&a, &h2, n.step());
    let before = n.totp_file(&a);
    let s = |v: serde_json::Value| v.to_string().into_bytes();
    let mut setups: Vec<Vec<u8>> = vec![
        b"[]".to_vec(),
        b"null".to_vec(),
        b"\"text\"".to_vec(),
        b"{".to_vec(),
        vec![0xff, 0xfe, 0x00],
        s(serde_json::json!([key, "123456"])),
        s(serde_json::json!({ "key": key, "secret": good_setup["secret"], "code": good_setup["code"] })), // no recovery codes
        s(serde_json::json!({ "key": key, "ask": "1d", "extra": 1 })),
        s(serde_json::json!({ "key": key.to_uppercase(), "ask": "1d" })),
        s(serde_json::json!({ "key": &key[..63], "ask": "1d" })),
        s(serde_json::json!({ "key": 5, "ask": "1d" })),
        s(serde_json::json!({ "key": key })),
    ];
    // 9 codes, 11, a repeat, one not hex
    for bad_recovery in [h2[..9].to_vec(), [h2.clone(), vec![h2[0].clone()]].concat(), [vec![h2[0].clone(); 2], h2[2..].to_vec()].concat(), [vec!["zz".repeat(32)], h2[1..].to_vec()].concat()] {
        let mut v = good_setup.clone();
        v["recovery"] = serde_json::json!(bad_recovery);
        setups.push(s(v));
    }
    let mut v = good_setup.clone();
    v["secret"] = serde_json::json!(&hex::encode(*p2.secret)[..62]);
    setups.push(s(v));
    setups.push(format!(r#"{{"key":"{key}","key":"{key}","ask":"1d"}}"#).into_bytes());
    for body in &setups {
        let r = n.signed(&a, "PUT", &format!("/v2/accounts/{aid}/totp"), body);
        assert!(r.is(400, "bad codes setup"), "{}: {r:?}", String::from_utf8_lossy(body));
    }
    let verifies: Vec<Vec<u8>> = vec![
        b"[]".to_vec(),
        b"{}".to_vec(),
        vec![0xff],
        s(serde_json::json!({ "key": key })),
        s(serde_json::json!({ "key": key, "code": 123456 })),
        s(serde_json::json!({ "key": key, "code": "123456", "remember": "yes" })),
        s(serde_json::json!({ "key": "nothex", "code": "123456" })),
        s(serde_json::json!({ "key": key, "code": "123456", "more": true })),
    ];
    for body in &verifies {
        let r = n.signed(&b, "POST", &format!("/v2/accounts/{aid}/totp/verify"), body);
        assert!(r.is(400, "bad code request"), "{}: {r:?}", String::from_utf8_lossy(body));
    }
    for body in [b"[]".to_vec(), b"{\"others\":1}".to_vec(), b"{\"x\":true}".to_vec(), s(serde_json::json!({ "device": b.device_pub(), "token": "a".repeat(64) }))] {
        assert!(n.signed(&a, "POST", &format!("/v2/accounts/{aid}/sessions/end"), &body).is(400, "bad body"));
    }
    // unsigned (a logout token): only {device, token}, both well formed
    let tok = "a".repeat(64);
    for body in [b"".to_vec(), b"{}".to_vec(), s(serde_json::json!({ "device": b.device_pub() })), s(serde_json::json!({ "token": tok })), s(serde_json::json!({ "device": b.device_pub(), "token": &tok[..63] })),
        s(serde_json::json!({ "device": b.device_pub(), "token": tok.to_uppercase() })), s(serde_json::json!({ "device": "x", "token": tok })), s(serde_json::json!({ "device": b.device_pub(), "token": tok, "others": true }))] {
        assert!(n.raw("POST", &format!("/v2/accounts/{aid}/sessions/end"), &[], &body).is(400, "bad body"), "{}", String::from_utf8_lossy(&body));
    }
    for body in [b"[]".to_vec(), b"{}".to_vec(), s(serde_json::json!({ "token": "a".repeat(63) })), s(serde_json::json!({ "token": "a".repeat(64), "x": 1 }))] {
        assert!(n.signed(&a, "PUT", &format!("/v2/accounts/{aid}/sessions/token"), &body).is(400, "bad body"), "{}", String::from_utf8_lossy(&body));
    }
    for body in [b"[]".to_vec(), s(serde_json::json!({ "key": key, "current": 1 })), s(serde_json::json!({ "key": key, "x": 1 }))] {
        assert!(n.signed(&a, "DELETE", &format!("/v2/accounts/{aid}/totp"), &body).is(400, "bad codes request"));
    }
    // too large: refused before it is parsed
    let big = vec![b' '; 5000];
    for (method, path) in [("PUT", "/totp"), ("POST", "/totp/verify"), ("DELETE", "/totp"), ("POST", "/sessions/end"), ("PUT", "/sessions/token")] {
        let r = n.signed(&a, method, &format!("/v2/accounts/{aid}{path}"), &big);
        assert_eq!(r.status, 413, "{method} {path}: {r:?}");
    }
    // a signed write cannot be sent twice
    let body = s(serde_json::json!({ "key": key, "code": p.wrong(n.step()) }));
    let path = format!("/v2/accounts/{aid}/totp/verify");
    let h: Vec<(&str, String)> = b.sign("POST", &path, &body, real_now()).headers().into_iter().collect();
    assert!(n.raw("POST", &path, &h, &body).is(403, "wrong code"));
    assert!(n.raw("POST", &path, &h, &body).is(409, "replayed request"));
    // a bad account id, an unknown device, a signature over another body
    assert!(n.signed(&b, "POST", "/v2/accounts/xyz/totp/verify", &body).is(400, "bad account id"));
    let stranger = Drive::create_account(PASS, KdfParams::FAST).unwrap().0;
    let h: Vec<(&str, String)> = stranger.sign("POST", &path, &body, real_now()).headers().into_iter().map(|(k, v)| (k, if k == "x-evd-account" { aid.clone() } else { v })).collect();
    let r = n.raw("POST", &path, &h, &body);
    assert!(r.is(401, "bad signature") || r.is(403, "unknown device"), "{r:?}");
    let h: Vec<(&str, String)> = b.sign("POST", &path, b"{}", real_now()).headers().into_iter().collect();
    assert!(n.raw("POST", &path, &h, &body).is(401, "bad signature"));
    // 20 tries a minute per client, whatever they answer (the account blocks after 5 wrong codes in a row)
    let ip = n.next_ip();
    for i in 0..20 {
        let r = n.signed_from(&ip, &b, "POST", &path, &n.body(serde_json::json!({ "key": key, "code": p.wrong(n.step()) })));
        assert!(r.is(403, "wrong code") || r.is(429, "too many wrong codes; try again later"), "try {i}: {r:?}");
    }
    let r = n.signed_from(&ip, &b, "POST", &path, &n.body(serde_json::json!({ "key": key, "code": p.code(n.step()) })));
    assert!(r.is(429, "too many requests, slow down"), "{r:?}");
    // nothing above changed the codes but the wrong-code count, and the node still works
    let after: serde_json::Value = serde_json::from_str(&n.totp_file(&a)).unwrap();
    let was: serde_json::Value = serde_json::from_str(&before).unwrap();
    assert_eq!((&after["secret"], &after["codes"], &after["ask"], &after["step"]), (&was["secret"], &was["codes"], &was["ask"], &was["step"]));
    n.advance(86_400 * 2);
    let r = n.verify(&b, &p.code(n.step()));
    assert_eq!(r.status, 200, "{r:?}");
    assert_eq!(n.sync_status(&b).status, 200);
    // a damaged codes file fails closed
    fs::write(n.account_dir(&a).join("totp.json"), b"{not json").unwrap();
    assert!(n.sync_status(&b).is(500, "storage error"));
    assert!(n.verify(&b, "123456").is(500, "storage error"));
}

/// A code with the recovery token (Emergency Kit sign-in), as from one address.
fn kit_verify(n: &Node, a: &Drive, code: &str) -> Reply {
    n.raw("POST", &format!("/v2/accounts/{}/totp/verify", a.account_id()), &[("x-evd-recovery", a.recovery_token())], serde_json::json!({ "key": a.totp_key().as_str(), "code": code }).to_string().as_bytes())
}

#[test]
fn lockout_is_per_device_and_kit() {
    let n = Node::start(true);
    let a = account(&n);
    let mine = kit_device(&n, &a); // the owner's device that logged out
    let stolen = kit_device(&n, &a); // a stolen device that logged out
    let p = enrol(&n, &a);
    let blocked = |r: &Reply| r.is(429, "too many wrong codes; try again later");
    // the stolen device and someone with the Kit each type 5 wrong codes
    for _ in 0..5 {
        assert!(n.verify(&stolen, &p.wrong(n.step())).is(403, "wrong code"));
        assert!(kit_verify(&n, &a, &p.wrong(n.step())).is(403, "wrong code"));
    }
    assert!(blocked(&n.verify(&stolen, &p.code(n.step()))), "the stolen device is blocked");
    assert!(blocked(&kit_verify(&n, &a, &p.code(n.step()))), "the Kit path is blocked");
    // neither blocks the owner's own devices: the right code works, and the node says what was typed elsewhere
    let r = n.verify(&mine, &p.code(n.step()));
    assert_eq!((r.status, r.json()["failed"].as_u64(), r.json()["elsewhere"].as_u64()), (200, Some(0), Some(10)), "{r:?}");
    assert_eq!(n.sync_status(&mine).status, 200);
    // a marked device sees all of them and its own block (none)
    let s = n.signed(&a, "GET", &format!("/v2/accounts/{}/totp", a.account_id()), b"").json();
    assert_eq!((s["failed"].as_u64(), s["blocked_until"].as_u64()), (Some(10), Some(0)), "{s}");
    // a block is that device's alone, on disk, and lasts past a restart
    let mut n = n;
    n.restart(true);
    n.advance(totp::PERIOD);
    assert!(blocked(&n.verify(&stolen, &p.code(n.step()))));
    let file: serde_json::Value = serde_json::from_str(&n.totp_file(&a)).unwrap();
    assert_eq!(file["tries"][stolen.device_pub()]["fails"], 5);
    assert_eq!(file["kit"]["fails"], 5);
    assert!(file["tries"].get(mine.device_pub()).is_none(), "a right code clears the device's count");
    // revoking the stolen device drops its count
    n.client().revoke_device(&a, &stolen.device_pub()).unwrap();
    let file: serde_json::Value = serde_json::from_str(&n.totp_file(&a)).unwrap();
    assert!(file["tries"].get(stolen.device_pub()).is_none(), "{file}");
    // the Kit's block ends on its schedule, and a right Kit code then resets only the Kit's count
    n.advance(900);
    let r = kit_verify(&n, &a, &p.code(n.step()));
    assert_eq!((r.status, r.json()["failed"].as_u64()), (200, Some(5)), "{r:?}");
}

#[test]
fn malformed_input_not_counted() {
    let n = Node::start(true);
    let a = account(&n);
    let b = kit_device(&n, &a);
    let p = enrol(&n, &a);
    let aid = a.account_id();
    let slips = ["", "12345", "1234567", "12a456", "hello", "ABCDE-FGHIJ", "ABCDE-FGHIJ-KLMNO-PQRST-UVWXY-ZZ", "ABCDE-FGHIJ-KLMNO-PQRST-UVWXY-9", "123456!", &"1".repeat(65)];
    // a dozen slips from the device and the Kit: each 400, none counted, nothing blocked
    for _ in 0..2 {
        for slip in slips {
            assert!(n.verify(&b, slip).is(400, "not a code"), "{slip:?}");
            assert!(kit_verify(&n, &a, slip).is(400, "not a code"), "kit {slip:?}");
        }
    }
    let file: serde_json::Value = serde_json::from_str(&n.totp_file(&a)).unwrap();
    assert_eq!((file["tries"].as_object().map(|t| t.len()), file["kit"]["fails"].as_u64()), (Some(0), Some(0)), "{file}");
    // a slip in a proof or a new phone's code is refused the same way
    let (p2, h2) = Phone::new();
    let mut body = p2.setup(&a, &h2, n.step());
    body["code"] = "12345".into();
    assert!(n.put_totp(&a, body).is(400, "not a code"));
    assert!(n.put_totp(&a, serde_json::json!({ "key": a.totp_key().as_str(), "ask": "1d", "current": "12345" })).is(400, "not a code"));
    let off = n.signed(&a, "DELETE", &format!("/v2/accounts/{aid}/totp"), serde_json::json!({ "key": a.totp_key().as_str(), "current": "abc" }).to_string().as_bytes());
    assert!(off.is(400, "not a code"));
    // the right code still works at once, with nothing counted
    let r = n.verify(&b, &p.code(n.step()));
    assert_eq!((r.status, r.json()["failed"].as_u64(), r.json()["elsewhere"].as_u64()), (200, Some(0), Some(0)), "{r:?}");
    // a recovery code read with 0, 1 and 8 for O, I and B, in lower case with spaces, is taken
    let misread = p.recovery[0].replace('O', "0").replace('I', "1").replace('B', "8").to_lowercase().replace('-', " ");
    let r = n.verify(&a, &misread);
    assert_eq!((r.status, r.json()["codes_left"].as_u64()), (200, Some(9)), "{misread}: {r:?}");
    // six digits typed with spaces or a dash are a code
    n.advance(totp::PERIOD);
    let c = p.code(n.step());
    assert_eq!(n.verify(&b, &format!("{} {}", &c[..3], &c[3..])).status, 200);
}

#[test]
fn kit_grant_cap_and_room() {
    let n = Node::start(true);
    let a = account(&n);
    let aid = a.account_id();
    let p = enrol(&n, &a);
    let read = |grant: &str| n.raw("GET", &format!("/v1/accounts/{aid}/keyring"), &[("x-evd-recovery", a.recovery_token()), ("x-evd-grant", grant.to_string())], b"");
    let grant_of = |r: &Reply| r.json()["grant"].as_str().unwrap_or_default().to_string();
    // four grants for one account, with recovery codes (each works once)
    let grants: Vec<String> = (0..4).map(|i| {
        let r = kit_verify(&n, &a, &p.recovery[i]);
        assert_eq!(r.status, 200, "{r:?}");
        grant_of(&r)
    }).collect();
    // a fifth: refused before the code is tried, so the recovery code is not spent
    let r = kit_verify(&n, &a, &p.recovery[4]);
    assert!(r.is(429, "too many Emergency Kit sign-ins at once"), "{r:?}");
    let s = n.signed(&a, "GET", &format!("/v2/accounts/{aid}/totp"), b"").json();
    assert_eq!(s["codes_left"].as_u64(), Some(6), "the fifth recovery code was not used up: {s}");
    // the cap is per account: another account's Kit sign-in still gets one
    let other = account(&n);
    let po = enrol(&n, &other);
    assert_eq!(kit_verify(&n, &other, &po.recovery[0]).status, 200);
    // a used-up grant (its read and its add) makes room again
    assert_eq!(read(&grants[0]).status, 200);
    let sealed: evolve_drive_core::Sealed = serde_json::from_str(&read(&grants[1]).body).unwrap();
    let (_, dev, cert) = Drive::recover(&aid, &sealed, PASS, &a.secret_key_display()).unwrap();
    let add = n.raw("POST", &format!("/v1/accounts/{aid}/devices"), &[("x-evd-recovery", a.recovery_token()), ("x-evd-grant", grants[0].clone())], serde_json::json!({ "device_pub": dev, "cert": cert }).to_string().as_bytes());
    assert_eq!(add.status, 200, "{add:?}");
    let r = kit_verify(&n, &a, &p.recovery[4]);
    assert_eq!((r.status, r.json()["codes_left"].as_u64()), (200, Some(5)), "{r:?}");
    let fresh = grant_of(&r);
    // "Sign out other devices" ends every Kit grant of the account
    n.client().end_session(&a, true).unwrap();
    for g in [&grants[2], &grants[3], &fresh] {
        assert!(read(g).is(401, "code required"), "signed out");
    }
    // so does a new phone (and the old grant would not open the new codes anyway)
    let g = grant_of(&kit_verify(&n, &a, &p.recovery[5]));
    let (p2, h2) = Phone::new();
    let mut body = p2.setup(&a, &h2, n.step());
    body["current"] = p.recovery[6].as_str().into();
    assert_eq!(n.put_totp(&a, body).status, 200);
    assert!(read(&g).is(401, "code required"), "new phone");
    // and codes off; turned on again later, a grant from before does not come back
    n.advance(totp::PERIOD);
    let g = grant_of(&kit_verify(&n, &a, &p2.recovery[0]));
    let r = n.signed(&a, "DELETE", &format!("/v2/accounts/{aid}/totp"), serde_json::json!({ "key": a.totp_key().as_str(), "current": p2.recovery[1].as_str() }).to_string().as_bytes());
    assert_eq!(r.status, 200, "{r:?}");
    let _p3 = enrol(&n, &a);
    assert!(read(&g).is(401, "code required"), "codes off and on again");
    // a grant from before an operator's `totp off` and a new setup does not open the new codes either
    let g = grant_of(&kit_verify(&n, &a, &_p3.recovery[0]));
    let o = std::process::Command::new(env!("CARGO_BIN_EXE_evolve-drive-node")).args(["totp", "off", &aid, "--dir"]).arg(&n.dir).output().unwrap();
    assert!(o.status.success());
    let _p4 = enrol(&n, &a);
    assert!(read(&g).is(401, "code required"), "operator off, then on again");
}

#[test]
fn lock_screen_logout_token() {
    let n = Node::start(true);
    let a = account(&n);
    let b = kit_device(&n, &a);
    let c = kit_device(&n, &a); // never types a code: no mark, no token
    let p = enrol(&n, &a);
    let aid = a.account_id();
    let token = |d: &Drive, t: &str| n.signed(d, "PUT", &format!("/v2/accounts/{aid}/sessions/token"), &n.body(serde_json::json!({ "token": t })));
    let end = |dev: &str, t: &str| n.raw("POST", &format!("/v2/accounts/{aid}/sessions/end"), &[], serde_json::json!({ "device": dev, "token": t }).to_string().as_bytes());
    let (t1, t2) = (hex::encode([1u8; 32]), hex::encode([2u8; 32]));
    // registering needs a mark
    assert!(token(&b, &t1).is(401, "code required"));
    assert_eq!(n.verify(&b, &p.code(n.step())).status, 200);
    assert_eq!(token(&b, &t1).status, 200);
    // the node keeps only its hash, in the device's mark
    let mark = fs::read_to_string(n.account_dir(&a).join("verified").join(b.device_pub())).unwrap();
    assert!(!mark.contains(&t1) && mark.contains(&blake3_hex(t1.as_bytes())), "{mark}");
    // a new one replaces it; a code typed again keeps it
    assert_eq!(token(&b, &t2).status, 200);
    n.advance(totp::PERIOD);
    assert_eq!(n.verify(&b, &p.code(n.step())).status, 200);
    // the token ends only this device's session: not with another token, not another device's; and the answer is the
    // same whether or not a mark was ended, so it does not tell who is signed in
    let same = |r: Reply, what: &str| assert!(r.status == 200 && r.json() == serde_json::json!({ "ok": true }), "{what}: {r:?}");
    same(end(&b.device_pub(), &t1), "the replaced token");
    same(end(&a.device_pub(), &t2), "another device's mark, which holds no token");
    same(end(&c.device_pub(), &t2), "a device without a mark");
    assert_eq!(n.sync_status(&a).status, 200);
    assert_eq!(n.sync_status(&b).status, 200);
    // with the right one (no signature: the keys are closed on the lock screen) the mark goes
    let r = end(&b.device_pub(), &t2);
    assert_eq!(r.json(), serde_json::json!({ "ok": true }));
    assert!(n.sync_status(&b).is(401, "code required"));
    assert_eq!(end(&b.device_pub(), &t2).status, 200, "nothing left to end");
    // it opens nothing: not as a grant, not as a recovery token
    let kr = n.raw("GET", &format!("/v1/accounts/{aid}/keyring"), &[("x-evd-recovery", t2.clone()), ("x-evd-grant", t2.clone())], b"");
    assert!(kr.is(403, "bad recovery token"), "{kr:?}");
    // an unknown device or account: the same answer, and nothing stored
    same(end(&"ab".repeat(32), &t2), "an unknown device");
    let other = "cd".repeat(32);
    let r = n.raw("POST", &format!("/v2/accounts/{other}/sessions/end"), &[], serde_json::json!({ "device": b.device_pub(), "token": t2 }).to_string().as_bytes());
    same(r, "an unknown account");
    assert!(!n.account_dir(&a).parent().unwrap().join(&other).exists());
    // unsigned tries are limited like codes: 20 a minute per client
    let ip = n.next_ip();
    for _ in 0..20 {
        let r = n.raw_from(&ip, "POST", &format!("/v2/accounts/{aid}/sessions/end"), &[], serde_json::json!({ "device": a.device_pub(), "token": t1 }).to_string().as_bytes());
        same(r, "a wrong token, again");
    }
    let r = n.raw_from(&ip, "POST", &format!("/v2/accounts/{aid}/sessions/end"), &[], serde_json::json!({ "device": a.device_pub(), "token": t1 }).to_string().as_bytes());
    assert!(r.is(429, "too many requests, slow down"), "{r:?}");
    // codes off: nothing to register
    let r = n.signed(&a, "DELETE", &format!("/v2/accounts/{aid}/totp"), serde_json::json!({ "key": a.totp_key().as_str(), "current": p.recovery[0].as_str() }).to_string().as_bytes());
    assert_eq!(r.status, 200, "{r:?}");
    assert!(token(&a, &t1).is(409, "codes are off for this account"));
}
