//! The keyring replace route, `PUT /v1/accounts/:aid/keyring` (Evolve account spec 4.6), on a real node over HTTP.

use evolve_drive_core::keys::{KdfParams, Sealed};
use evolve_drive_core::{Drive, KeyringUpdate};
use evolve_drive_node::client::{stored_keyring_version, Client};
use evolve_drive_node::store::{AccountFile, Replaced, Store, MAX_KEYRING_VERSION};
use evolve_drive_node::{spawn, Config, NodeHandle};
use std::fs;
use std::path::Path;
use std::sync::Barrier;
use std::time::{SystemTime, UNIX_EPOCH};

const CODE: &str = "TEST-SETUP-CODE-0001";
const OLD: &str = "first sample passphrase";

fn config(dir: &Path) -> Config {
    let mut cfg = Config::new(dir.to_path_buf());
    cfg.setup_code = Some(CODE.into());
    cfg.max_accounts = 10;
    cfg
}

fn start(dir: &Path) -> NodeHandle {
    spawn(config(dir), "127.0.0.1:0".parse().unwrap()).unwrap()
}

/// A new account on the node, with its first device.
fn account(c: &Client) -> Drive {
    let (d, reg) = Drive::create_account(OLD, KdfParams::FAST).unwrap();
    c.register(&d, &reg, CODE).unwrap();
    d
}

/// A second device of `a`'s account, signed in with the Emergency Kit (the node's sealed keyring, `pass`, Secret Key).
fn second_device(c: &Client, a: &Drive, pass: &str) -> Drive {
    let (sealed, _) = c.fetch_keyring_versioned(&a.account_id(), &a.recovery_token()).unwrap();
    let (d, dev, cert) = Drive::recover(&a.account_id(), &sealed, pass, &a.secret_key_display()).unwrap();
    c.register_recovered_device(&a.account_id(), &a.recovery_token(), &dev, &cert).unwrap();
    d
}

/// Whether `pass` opens the keyring the node holds now, as an Emergency Kit sign-in on a new device would.
fn opens(c: &Client, a: &Drive, pass: &str) -> bool {
    let (sealed, _) = c.fetch_keyring_versioned(&a.account_id(), &a.recovery_token()).unwrap();
    Drive::recover(&a.account_id(), &sealed, pass, &a.secret_key_display()).is_ok()
}

fn version(c: &Client, a: &Drive) -> u64 {
    c.fetch_keyring_versioned(&a.account_id(), &a.recovery_token()).unwrap().1
}

/// The keyring the node holds, sealed again by `d` from `old` to `new`, at the stored version plus one.
fn update(c: &Client, d: &Drive, old: &str, new: &str) -> KeyringUpdate {
    let (sealed, v) = c.fetch_keyring_versioned(&d.account_id(), &d.recovery_token()).unwrap();
    d.change_passphrase(&sealed, v, old, new, KdfParams::FAST).unwrap()
}

fn with_version(u: &KeyringUpdate, version: u64) -> KeyringUpdate {
    KeyringUpdate { version, sealed_keyring: u.sealed_keyring.clone() }
}

fn kpath(d: &Drive) -> String {
    format!("/v1/accounts/{}/keyring", d.account_id())
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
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

/// A PUT signed by device `d` at `time`. `client` is the address the node counts it under (it takes `x-forwarded-for`
/// from a peer on loopback), so each test stays under the per-client write limit.
fn signed_put(url: &str, d: &Drive, path: &str, body: &[u8], time: u64, client: &str) -> Reply {
    let mut h: Vec<(&str, String)> = d.sign("PUT", path, body, time).headers().into_iter().collect();
    h.push(("x-forwarded-for", client.to_string()));
    raw(url, "PUT", path, &h, body)
}

#[test]
fn only_the_stored_version_plus_one_is_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let node = start(dir.path());
    let c = Client::new(&node.url()).unwrap();
    let a = account(&c);
    assert_eq!(version(&c, &a), 0, "a new account's keyring is at version 0");
    let u = update(&c, &a, OLD, "second sample passphrase");
    assert_eq!(u.version, 1);
    // equal, +2, far above, the cap, just above it, u64::MAX: each refused with the stored version, nothing stored
    for v in [0, 2, 1 << 40, MAX_KEYRING_VERSION, MAX_KEYRING_VERSION + 1, u64::MAX] {
        let e = c.replace_keyring(&a, &with_version(&u, v)).unwrap_err();
        assert_eq!(stored_keyring_version(&e), Some(0), "version {v}: {e}");
        assert!(e.contains("version must be the stored version plus 1"), "{e}");
    }
    assert_eq!(version(&c, &a), 0);
    assert!(opens(&c, &a, OLD) && !opens(&c, &a, "second sample passphrase"));
    // the stored version plus one is stored: the old passphrase no longer opens the node's keyring, the new one does
    c.replace_keyring(&a, &u).unwrap();
    assert_eq!(version(&c, &a), 1);
    assert!(!opens(&c, &a, OLD));
    assert!(opens(&c, &a, "second sample passphrase"));
    // now equal (1), lower (0), +2 (3) and u64::MAX are refused with 1
    let u2 = update(&c, &a, "second sample passphrase", "third sample passphrase");
    for v in [1, 0, 3, u64::MAX] {
        let e = c.replace_keyring(&a, &with_version(&u2, v)).unwrap_err();
        assert_eq!(stored_keyring_version(&e), Some(1), "version {v}: {e}");
    }
    c.replace_keyring(&a, &u2).unwrap();
    assert_eq!(version(&c, &a), 2);
    assert!(opens(&c, &a, "third sample passphrase") && !opens(&c, &a, "second sample passphrase"));
    // same Secret Key and keys: the recovery token still fetches it, and this device still syncs
    assert_eq!(c.devices(&a).unwrap(), vec![a.device_pub()]);
}

#[test]
fn versions_stop_at_2_pow_53_minus_1() {
    let dir = tempfile::tempdir().unwrap();
    let (a, reg) = Drive::create_account(OLD, KdfParams::FAST).unwrap();
    {
        // an account whose stored version is one below the cap, written by the store itself
        let st = Store::open(dir.path()).unwrap();
        let file = AccountFile { account_pub: reg.account_pub.clone(), sealed_keyring: reg.sealed_keyring.clone(), recovery_hash: reg.recovery_hash.clone(), keyring_version: MAX_KEYRING_VERSION - 1 };
        st.create_account(&reg.account_id, &file, &reg.device_pub, &reg.cert, 1).unwrap();
    }
    let node = start(dir.path());
    let c = Client::new(&node.url()).unwrap();
    assert_eq!(version(&c, &a), MAX_KEYRING_VERSION - 1);
    let u = update(&c, &a, OLD, "second sample passphrase");
    assert_eq!(u.version, MAX_KEYRING_VERSION);
    c.replace_keyring(&a, &u).unwrap();
    assert_eq!(version(&c, &a), MAX_KEYRING_VERSION, "2^53 - 1 itself is accepted");
    // the next one would be the stored version plus one, but is above 2^53 - 1: refused, nothing stored
    let u2 = update(&c, &a, "second sample passphrase", "third sample passphrase");
    assert_eq!(u2.version, MAX_KEYRING_VERSION + 1);
    let e = c.replace_keyring(&a, &u2).unwrap_err();
    assert_eq!(stored_keyring_version(&e), Some(MAX_KEYRING_VERSION), "{e}");
    assert!(opens(&c, &a, "second sample passphrase"));
}

#[test]
fn a_revoked_device_cannot_replace_the_keyring() {
    let dir = tempfile::tempdir().unwrap();
    let node = start(dir.path());
    let c = Client::new(&node.url()).unwrap();
    let a = account(&c);
    let b = second_device(&c, &a, OLD);
    let u = update(&c, &b, OLD, "b sample passphrase");
    c.revoke_device(&a, &b.device_pub()).unwrap();
    let e = c.replace_keyring(&b, &u).unwrap_err();
    assert!(e.starts_with("403: ") && e.contains("unknown device"), "{e}");
    assert_eq!(version(&c, &a), 0);
    assert!(opens(&c, &a, OLD));
    // The store checks the device again under the account lock (a revoke takes the same lock), so a revoke that lands
    // between the signature check and the write still wins.
    let st = Store::open(dir.path()).unwrap();
    assert_eq!(st.replace_keyring(&a.account_id(), &b.device_pub(), 1, &u.sealed_keyring).unwrap(), Replaced::UnknownDevice);
    assert_eq!(st.replace_keyring(&a.account_id(), &"c".repeat(64), 1, &u.sealed_keyring).unwrap(), Replaced::UnknownDevice);
    assert_eq!(st.replace_keyring(&a.account_id(), &a.device_pub(), 2, &u.sealed_keyring).unwrap(), Replaced::Conflict(0));
    assert_eq!(version(&c, &a), 0);
}

#[test]
fn a_replayed_request_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let node = start(dir.path());
    let url = node.url();
    let c = Client::new(&url).unwrap();
    let a = account(&c);
    let b = second_device(&c, &a, OLD);
    let path = kpath(&a);
    // A sends version 2 while the node holds 0: refused, but the signed request could be captured and kept
    let early = serde_json::to_vec(&with_version(&update(&c, &a, OLD, "a sample passphrase"), 2)).unwrap();
    let t = now();
    let r = signed_put(&url, &a, &path, &early, t, "10.0.0.1");
    assert_eq!(r.status, 409, "{}", r.body);
    assert!(r.body.contains(r#""version":0"#), "{}", r.body);
    // B changes the passphrase: the node holds version 1, so A's old request would now be the next version
    c.replace_keyring(&b, &update(&c, &b, OLD, "b sample passphrase")).unwrap();
    // sent again, unchanged: refused as a replay, and B's keyring stays
    let r = signed_put(&url, &a, &path, &early, t, "10.0.0.1");
    assert_eq!((r.status, r.body.as_str()), (409, r#"{"error":"replayed request"}"#));
    // the same signature in upper case is the same signature
    let mut h: Vec<(&str, String)> = a.sign("PUT", &path, &early, t).headers().into_iter().collect();
    for (k, v) in h.iter_mut() {
        if *k == "x-evd-sig" {
            *v = v.to_uppercase();
        }
    }
    h.push(("x-forwarded-for", "10.0.0.1".into()));
    let r = raw(&url, "PUT", &path, &h, &early);
    assert_eq!((r.status, r.body.as_str()), (409, r#"{"error":"replayed request"}"#));
    assert_eq!(version(&c, &a), 1);
    assert!(opens(&c, &a, "b sample passphrase") && !opens(&c, &a, "a sample passphrase"));
    // a request signed more than 5 minutes ago is refused before anything else
    let late = serde_json::to_vec(&update(&c, &a, "b sample passphrase", "late sample passphrase")).unwrap();
    let r = signed_put(&url, &a, &path, &late, now() - 400, "10.0.0.1");
    assert_eq!(r.status, 401, "{}", r.body);
    assert_eq!(version(&c, &a), 1);
}

#[test]
fn only_a_device_of_the_same_account_may_replace_it() {
    let dir = tempfile::tempdir().unwrap();
    let node = start(dir.path());
    let url = node.url();
    let c = Client::new(&url).unwrap();
    let a = account(&c);
    let x = account(&c); // another account on the same node
    let body = serde_json::to_vec(&update(&c, &a, OLD, "new sample passphrase")).unwrap();
    let ip = "10.0.0.2";
    // x's device signs a replace of a's keyring
    let r = signed_put(&url, &x, &kpath(&a), &body, now(), ip);
    assert_eq!((r.status, r.body.as_str()), (403, r#"{"error":"unknown device"}"#));
    // a's signature for a's path, sent to x's path
    let mut h: Vec<(&str, String)> = a.sign("PUT", &kpath(&a), &body, now()).headers().into_iter().collect();
    h.push(("x-forwarded-for", ip.into()));
    assert_eq!(raw(&url, "PUT", &kpath(&x), &h, &body).status, 401);
    // a signature over another body
    let mut h: Vec<(&str, String)> = a.sign("PUT", &kpath(&a), b"{}", now()).headers().into_iter().collect();
    h.push(("x-forwarded-for", ip.into()));
    assert_eq!(raw(&url, "PUT", &kpath(&a), &h, &body).status, 401);
    // an account that is not on the node, and an id that is not one
    let r = signed_put(&url, &a, &format!("/v1/accounts/{}/keyring", "e".repeat(64)), &body, now(), ip);
    assert_eq!(r.status, 403, "{}", r.body);
    let r = signed_put(&url, &a, "/v1/accounts/NOT-AN-ID/keyring", &body, now(), ip);
    assert_eq!(r.status, 400, "{}", r.body);
    // no signature at all
    assert_eq!(raw(&url, "PUT", &kpath(&a), &[("x-forwarded-for", ip.into())], &body).status, 401);
    assert_eq!((version(&c, &a), version(&c, &x)), (0, 0));
    assert!(opens(&c, &a, OLD));
}

#[test]
fn the_body_is_checked_before_anything_is_stored() {
    let dir = tempfile::tempdir().unwrap();
    let node = start(dir.path());
    let url = node.url();
    let c = Client::new(&url).unwrap();
    let a = account(&c);
    let path = kpath(&a);
    let u = update(&c, &a, OLD, "new sample passphrase");
    let put = |body: &[u8], n: usize| signed_put(&url, &a, &path, body, now(), &format!("10.1.0.{n}"));
    // over 8 KiB: 413 before the signature is looked at (none is sent here)
    let r = raw(&url, "PUT", &path, &[("x-forwarded-for", "10.1.1.1".into())], &vec![b' '; (8 << 10) + 1]);
    assert_eq!((r.status, r.body.as_str()), (413, r#"{"error":"too large"}"#));
    // a correctly signed, valid update padded past 8 KiB is refused too
    let mut padded = serde_json::to_vec(&u).unwrap();
    padded.resize((8 << 10) + 1, b' ');
    let r = put(&padded, 1);
    assert_eq!((r.status, r.body.as_str()), (413, r#"{"error":"too large"}"#));
    // a body far larger is refused after 8 KiB, before the rest is sent (an_oversized_body_is_refused_without_being_read_whole)

    let good = serde_json::to_value(&u).unwrap();
    let sealed = serde_json::to_string(&u.sealed_keyring).unwrap();
    let edit = |f: &dyn Fn(&mut serde_json::Value)| {
        let mut v = good.clone();
        f(&mut v);
        v.to_string()
    };
    let hex = |n: usize| "ab".repeat(n);
    let mut cases: Vec<(&str, String)> = vec![
        ("unknown top-level field", edit(&|v| v["extra"] = 1.into())),
        ("unknown field in sealed_keyring", edit(&|v| v["sealed_keyring"]["extra"] = 1.into())),
        ("unknown field in kdf", edit(&|v| v["sealed_keyring"]["kdf"]["extra"] = 1.into())),
        ("no version", edit(&|v| drop(v.as_object_mut().unwrap().remove("version")))),
        ("no sealed_keyring", edit(&|v| drop(v.as_object_mut().unwrap().remove("sealed_keyring")))),
        ("no salt", edit(&|v| drop(v["sealed_keyring"].as_object_mut().unwrap().remove("salt")))),
        ("negative version", edit(&|v| v["version"] = (-1).into())),
        ("fractional version", edit(&|v| v["version"] = 1.5.into())),
        ("version as text", edit(&|v| v["version"] = "1".into())),
        ("null version", edit(&|v| v["version"] = serde_json::Value::Null)),
        ("sealed format 2", edit(&|v| v["sealed_keyring"]["v"] = 2.into())),
        ("memory above 256 MiB", edit(&|v| v["sealed_keyring"]["kdf"]["m_kib"] = (256 * 1024 + 1).into())),
        ("zero passes", edit(&|v| v["sealed_keyring"]["kdf"]["t"] = 0.into())),
        ("five lanes", edit(&|v| v["sealed_keyring"]["kdf"]["p"] = 5.into())),
        ("short salt", edit(&|v| v["sealed_keyring"]["salt"] = hex(15).into())),
        ("upper-case salt", edit(&|v| v["sealed_keyring"]["salt"] = hex(16).to_uppercase().into())),
        ("salt not hex", edit(&|v| v["sealed_keyring"]["salt"] = "zz".repeat(16).into())),
        ("ciphertext shorter than nonce and tag", edit(&|v| v["sealed_keyring"]["ct"] = hex(39).into())),
        ("odd-length ciphertext", edit(&|v| v["sealed_keyring"]["ct"] = format!("{}a", hex(60)).into())),
        ("empty ciphertext", edit(&|v| v["sealed_keyring"]["ct"] = "".into())),
        ("salt as a number", edit(&|v| v["sealed_keyring"]["salt"] = 7.into())),
        ("kdf as an array (serde reads a struct from one)", edit(&|v| v["sealed_keyring"]["kdf"] = serde_json::json!([64, 1, 1]))),
        ("sealed_keyring as an array", edit(&|v| v["sealed_keyring"] = serde_json::json!([1, { "m_kib": 64, "t": 1, "p": 1 }, hex(16), hex(60)]))),
    ];
    cases.push(("version past u64", format!(r#"{{"version":18446744073709551616,"sealed_keyring":{sealed}}}"#)));
    cases.push(("repeated version", format!(r#"{{"version":1,"version":1,"sealed_keyring":{sealed}}}"#)));
    cases.push(("repeated field in sealed_keyring", format!(r#"{{"version":1,"sealed_keyring":{}}}"#, sealed.replacen('{', r#"{"v":1,"#, 1))));
    cases.push(("not JSON", "version=1".into()));
    cases.push(("a JSON array", format!("[1,{sealed}]")));
    cases.push(("empty body", String::new()));
    for (i, (what, body)) in cases.iter().enumerate() {
        let r = put(body.as_bytes(), i + 2);
        assert_eq!((r.status, r.body.as_str()), (400, r#"{"error":"bad keyring update"}"#), "{what}: {body}");
    }
    assert_eq!(version(&c, &a), 0);
    assert!(opens(&c, &a, OLD));
    // the valid update padded to exactly 8 KiB is accepted
    let mut exact = serde_json::to_vec(&u).unwrap();
    exact.resize(8 << 10, b' ');
    let r = put(&exact, 200);
    assert_eq!((r.status, r.body.as_str()), (200, r#"{"ok":true}"#));
    assert_eq!(version(&c, &a), 1);
    assert!(opens(&c, &a, "new sample passphrase"));
}

#[test]
fn account_files_from_before_the_route_load_as_version_0() {
    let dir = tempfile::tempdir().unwrap();
    let (a, reg) = Drive::create_account(OLD, KdfParams::FAST).unwrap();
    // the account as nodes wrote it before keyring_version existed (store.rs layout, those three fields)
    let acct = dir.path().join("accounts").join(&reg.account_id);
    for sub in ["devices", "blobs", "updates"] {
        fs::create_dir_all(acct.join(sub)).unwrap();
    }
    fs::write(acct.join("devices").join(&reg.device_pub), &reg.cert).unwrap();
    let old = serde_json::json!({ "account_pub": reg.account_pub, "sealed_keyring": reg.sealed_keyring, "recovery_hash": reg.recovery_hash }).to_string();
    fs::write(acct.join("account.json"), &old).unwrap();
    let node = start(dir.path());
    let c = Client::new(&node.url()).unwrap();
    // it loads: recovery and signed requests work, the version reads as 0, and reading changes nothing on disk
    assert_eq!(version(&c, &a), 0);
    assert!(opens(&c, &a, OLD));
    assert_eq!(c.devices(&a).unwrap(), vec![reg.device_pub.clone()]);
    assert_eq!(fs::read_to_string(acct.join("account.json")).unwrap(), old);
    // the first replace must be version 1 (0 counts as the stored one)
    let u = update(&c, &a, OLD, "second sample passphrase");
    assert_eq!(stored_keyring_version(&c.replace_keyring(&a, &with_version(&u, 0)).unwrap_err()), Some(0));
    c.replace_keyring(&a, &u).unwrap();
    // only the keyring and its version changed
    let now: serde_json::Value = serde_json::from_slice(&fs::read(acct.join("account.json")).unwrap()).unwrap();
    assert_eq!(now["account_pub"], reg.account_pub.as_str());
    assert_eq!(now["recovery_hash"], reg.recovery_hash.as_str());
    assert_eq!(now["keyring_version"], 1);
    assert_eq!(now["sealed_keyring"], serde_json::to_value(&u.sealed_keyring).unwrap());
    assert!(opens(&c, &a, "second sample passphrase") && !opens(&c, &a, OLD));
    // and the node still starts on it afterwards
    drop(node);
    let node = start(dir.path());
    assert_eq!(version(&Client::new(&node.url()).unwrap(), &a), 1);
}

#[test]
fn of_racing_devices_exactly_one_wins() {
    let dir = tempfile::tempdir().unwrap();
    let node = start(dir.path());
    let url = node.url();
    let c = Client::new(&url).unwrap();
    let a = account(&c);
    let b = second_device(&c, &a, OLD);
    let path = kpath(&a);
    let mut current = OLD.to_string();
    for round in 0..3u64 {
        let (sealed, v): (Sealed, u64) = c.fetch_keyring_versioned(&a.account_id(), &a.recovery_token()).unwrap();
        assert_eq!(v, round);
        // eight requests at once, four from each device, each sealed under its own new passphrase (distinct bodies)
        let attempts: Vec<(&Drive, String, Vec<u8>)> = (0..8)
            .map(|i| {
                let d = if i % 2 == 0 { &a } else { &b };
                let pass = format!("round {round} passphrase {i}");
                let body = serde_json::to_vec(&d.change_passphrase(&sealed, v, &current, &pass, KdfParams::FAST).unwrap()).unwrap();
                (d, pass, body)
            })
            .collect();
        // signed here, sent from eight threads released together
        let requests: Vec<(Vec<(&str, String)>, &Vec<u8>)> = attempts
            .iter()
            .enumerate()
            .map(|(i, (d, _, body))| {
                let mut h: Vec<(&str, String)> = d.sign("PUT", &path, body, now()).headers().into_iter().collect();
                h.push(("x-forwarded-for", format!("10.2.{round}.{i}")));
                (h, body)
            })
            .collect();
        let gate = Barrier::new(requests.len());
        let replies: Vec<Reply> = std::thread::scope(|s| {
            let handles: Vec<_> = requests
                .iter()
                .map(|(h, body)| {
                    let (gate, url, path) = (&gate, &url, &path);
                    s.spawn(move || {
                        gate.wait();
                        raw(url, "PUT", path, h, body)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let winners: Vec<usize> = replies.iter().enumerate().filter(|(_, r)| r.status == 200).map(|(i, _)| i).collect();
        assert_eq!(winners.len(), 1, "round {round}: {:?}", replies.iter().map(|r| (r.status, r.body.as_str())).collect::<Vec<_>>());
        for r in replies.iter().filter(|r| r.status != 200) {
            assert_eq!(r.status, 409, "{}", r.body);
            assert!(r.body.contains(&format!(r#""version":{}"#, v + 1)), "{}", r.body);
        }
        current = attempts[winners[0]].1.clone();
        assert_eq!(version(&c, &a), v + 1);
        assert!(opens(&c, &a, &current), "the winner's keyring is the one stored");
    }
}

#[test]
fn keyring_writes_are_rate_limited_per_client() {
    let dir = tempfile::tempdir().unwrap();
    let node = start(dir.path());
    let url = node.url();
    let a = account(&Client::new(&url).unwrap());
    let path = kpath(&a);
    // 20 writes a minute per client, counted before anything else. 41 requests reach the limit even if a minute
    // boundary falls among them.
    let statuses: Vec<u16> = (0..41).map(|_| raw(&url, "PUT", &path, &[("x-forwarded-for", "10.3.0.1".into())], b"{}").status).collect();
    assert!(statuses.contains(&429), "{statuses:?}");
    assert!(statuses.iter().all(|s| *s == 401 || *s == 429), "{statuses:?}");
    assert_eq!(raw(&url, "PUT", &path, &[("x-forwarded-for", "10.3.0.2".into())], b"{}").status, 401, "another client is not limited");
    // the rate comes before the size check too: oversized bodies count, and get 429 once over
    let big = vec![b' '; (8 << 10) + 1];
    let statuses: Vec<u16> = (0..41).map(|_| raw(&url, "PUT", &path, &[("x-forwarded-for", "10.3.0.3".into())], &big).status).collect();
    assert!(statuses.contains(&429), "{statuses:?}");
    assert!(statuses.iter().all(|s| *s == 413 || *s == 429), "{statuses:?}");
}

#[test]
fn an_oversized_body_is_refused_without_being_read_whole() {
    use std::io::{Read, Write};
    let dir = tempfile::tempdir().unwrap();
    let node = start(dir.path());
    let url = node.url();
    let a = account(&Client::new(&url).unwrap());
    // declares 1 MiB (under the node-wide 2 MiB limit), sends 16 KiB of it, then nothing more. Only a node that stops
    // reading at the route's 8 KiB answers; one that reads on waits for the rest (10 s idle timeout here).
    let host = url.trim_start_matches("http://");
    let mut s = std::net::TcpStream::connect(host).unwrap();
    s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
    let head = format!("PUT {} HTTP/1.1\r\nhost: {host}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nx-forwarded-for: 10.1.2.1\r\n\r\n", kpath(&a), 1 << 20);
    s.write_all(head.as_bytes()).unwrap();
    s.write_all(&vec![b' '; 16 << 10]).unwrap();
    let mut got = Vec::new();
    let mut buf = [0u8; 1024];
    while !String::from_utf8_lossy(&got).contains("too large") {
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => got.extend_from_slice(&buf[..n]),
            Err(e) => panic!("no answer while the body was unfinished ({e}); got {:?}", String::from_utf8_lossy(&got)),
        }
    }
    let text = String::from_utf8_lossy(&got);
    assert!(text.starts_with("HTTP/1.1 413"), "{text}");
    assert!(text.ends_with(r#"{"error":"too large"}"#), "{text}");
}

#[test]
fn the_route_never_answers_with_a_redirect() {
    let dir = tempfile::tempdir().unwrap();
    let web = tempfile::tempdir().unwrap();
    let (a, reg) = Drive::create_account(OLD, KdfParams::FAST).unwrap();
    // a web folder with folders named like the route: a static file server would redirect `.../keyring` to `.../keyring/`
    fs::create_dir_all(web.path().join("v1/accounts").join(&reg.account_id).join("keyring/x")).unwrap();
    let mut cfg = config(dir.path());
    cfg.web_dir = Some(web.path().to_path_buf());
    let node = spawn(cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
    let url = node.url();
    Client::new(&url).unwrap().register(&a, &reg, CODE).unwrap();
    let p = kpath(&a);
    let token = ("x-evd-recovery", a.recovery_token());
    // the route and every path below it (the clients send no other spelling: their node address is an origin)
    for (method, path) in [("GET", p.clone()), ("HEAD", p.clone()), ("PUT", p.clone()), ("DELETE", p.clone()), ("POST", p.clone()), ("PATCH", p.clone()), ("GET", format!("{p}/")), ("PUT", format!("{p}/")), ("GET", format!("{p}/x")), ("HEAD", format!("{p}/x")), ("GET", format!("{p}/x/y")), ("GET", format!("{p}?a=1"))] {
        for headers in [vec![], vec![token.clone()]] {
            let r = raw(&url, method, &path, &headers, b"");
            assert!(!(300..400).contains(&r.status), "{method} {path}: {} {:?}", r.status, r.header("location"));
        }
    }
}

#[test]
fn pages_of_an_allowed_origin_can_read_the_keyring_version() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(dir.path());
    cfg.origins = vec!["http://page.example".into()];
    let node = spawn(cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
    let url = node.url();
    let a = account(&Client::new(&url).unwrap());
    let r = raw(&url, "GET", &kpath(&a), &[("origin", "http://page.example".into()), ("x-evd-recovery", a.recovery_token())], b"");
    assert_eq!(r.status, 200);
    assert_eq!(r.header("x-evd-keyring-version"), Some("0"));
    assert_eq!(r.header("access-control-allow-origin"), Some("http://page.example"));
    let exposed = r.header("access-control-expose-headers").unwrap_or_default().to_ascii_lowercase();
    assert!(exposed.split(',').any(|h| h.trim() == "x-evd-keyring-version"), "{exposed:?}");
    // the body is the sealed keyring alone, as before the route existed
    let body: serde_json::Value = serde_json::from_str(&r.body).unwrap();
    let mut keys: Vec<&String> = body.as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(keys, ["ct", "kdf", "salt", "v"]);
}
