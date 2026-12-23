//! Real node on 127.0.0.1, real HTTP, two devices.

use evolve_drive_core::keys::{KdfParams, SecretKey};
use evolve_drive_core::{pair, Drive, NewDevice, CHUNK};
use evolve_drive_node::client::Client;
use evolve_drive_node::{spawn, Config};
use std::path::Path;

const CODE: &str = "TEST-SETUP-CODE-0001";

fn config(dir: &Path) -> Config {
    let mut cfg = Config::new(dir.to_path_buf());
    cfg.setup_code = Some(CODE.into());
    cfg.max_accounts = 10;
    cfg
}

fn start(dir: &Path) -> evolve_drive_node::NodeHandle {
    spawn(config(dir), "127.0.0.1:0".parse().unwrap()).unwrap()
}

/// Pairs a new device by code through the node: request, answer, confirmation, grant.
fn pair_through(c: &Client, a: &Drive, nd: &mut NewDevice) -> Result<Drive, String> {
    let np = nd.nameplate();
    c.post_pair_request(&np, &nd.owner_token(), &nd.request())?;
    // Existing device: types the code, fetches the request, answers.
    let req = c.get_pair_request(&pair::nameplate(&nd.code()).unwrap())?;
    let ap = a.begin_pairing(&nd.code(), &req).map_err(|e| e.to_string())?;
    c.post_pair_response(a, &np, ap.response())?;
    // New device: checks the answer, confirms.
    let mac = nd.confirm(&c.get_pair_response(&np)?).map_err(|e| e.to_string())?;
    c.post_confirm(&np, &nd.owner_token(), &mac)?;
    // Existing device: sees the confirmation, then (only then) seals and posts the grant.
    let grant = a.complete_pairing(&ap, &c.get_confirm(&np)?).map_err(|e| e.to_string())?;
    c.post_grant(a, &np, &grant)?;
    nd.accept(&c.get_grant(&np)?).map_err(|e| e.to_string())
}

/// Account on the node plus a second device paired by code. Returns (A, B).
fn two_devices(c: &Client) -> (Drive, Drive) {
    let (mut a, reg) = Drive::create_account("a long passphrase", KdfParams::FAST).unwrap();
    c.register(&a, &reg, CODE).unwrap();
    let b = pair_through(c, &a, &mut NewDevice::begin()).unwrap();
    c.sync(&mut a).unwrap();
    (a, b)
}

fn pattern(n: usize, seed: u8) -> Vec<u8> {
    (0..n).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
}

#[test]
fn two_devices_converge_through_a_node() {
    let dir = tempfile::tempdir().unwrap();
    let node = start(dir.path());
    let c = Client::new(&node.url()).unwrap();
    let (mut a, mut b) = two_devices(&c);

    // A uploads a multi-chunk file into a folder.
    let data = pattern(CHUNK * 2 + 4321, 7);
    let folder = a.mkdir(None, "Project files").unwrap();
    let f = a.put_file(Some(&folder), "report-draft.bin", &data, 1_700_000_000_000).unwrap();
    let small = a.put_file(None, "todo.txt", b"buy sample widgets", 1).unwrap();
    let rep = c.sync(&mut a).unwrap();
    assert_eq!((rep.blobs_uploaded, rep.updates_sent), (3 + 1 + 1 + 1, 1));

    // B (never saw the file) syncs and downloads identical bytes.
    c.sync(&mut b).unwrap();
    assert_eq!(b.list(None).unwrap().len(), 2);
    let e = b.list(Some(&folder)).unwrap().remove(0);
    assert_eq!((e.name.as_str(), e.size), ("report-draft.bin", data.len() as u64));
    assert_eq!(c.download_file(&b, &f).unwrap(), data);
    assert_eq!(c.download_file(&b, &small).unwrap(), b"buy sample widgets");

    // Concurrent edits while both are "offline": A renames, B moves (and renames another file).
    a.rename(&f, "report-final.bin").unwrap();
    let archive = b.mkdir(None, "Archive").unwrap();
    b.mv(&f, Some(&archive)).unwrap();
    b.rename(&small, "todo-b.txt").unwrap();
    a.rename(&small, "todo-a.txt").unwrap();
    c.sync(&mut a).unwrap();
    c.sync(&mut b).unwrap();
    c.sync(&mut a).unwrap();
    let (ea, eb) = (a.get(&f).unwrap(), b.get(&f).unwrap());
    assert_eq!(ea, eb);
    assert_eq!((ea.name.as_str(), ea.parent.as_str()), ("report-final.bin", archive.as_str()), "rename and move both survive");
    assert_eq!(a.get(&small).unwrap(), b.get(&small).unwrap(), "conflicting renames pick one winner on both");
    assert_eq!(a.list(None).unwrap(), b.list(None).unwrap());
    assert_eq!(c.download_file(&a, &f).unwrap(), data);

    // Delete propagates; a fresh sync of everything from the node alone rebuilds the same tree.
    b.delete(&small).unwrap();
    c.sync(&mut b).unwrap();
    c.sync(&mut a).unwrap();
    assert!(a.get(&small).is_err());
    let (mut third, _, _) = Drive::recover(&a.account_id(), &c.fetch_keyring(&a.account_id(), &a.recovery_token()).unwrap(), "a long passphrase", &a.secret_key_display()).unwrap();
    assert!(c.sync(&mut third).is_err(), "unregistered device is refused until registered");
}

#[test]
fn recovery_with_emergency_kit() {
    let dir = tempfile::tempdir().unwrap();
    let node = start(dir.path());
    let c = Client::new(&node.url()).unwrap();
    let (mut a, reg) = Drive::create_account("a long passphrase", KdfParams::FAST).unwrap();
    c.register(&a, &reg, CODE).unwrap();
    assert!(c.register(&a, &reg, CODE).is_err(), "account id is taken");
    let id = a.put_file(None, "sample.txt", b"kit test", 0).unwrap();
    c.sync(&mut a).unwrap();

    let kit = a.secret_key_display();
    let token = SecretKey::parse(&kit).unwrap().recovery_token();
    assert!(c.fetch_keyring(&reg.account_id, &"0".repeat(64)).is_err(), "wrong token gets nothing");
    let sealed = c.fetch_keyring(&reg.account_id, &token).unwrap();
    assert!(Drive::recover(&reg.account_id, &sealed, "wrong passphrase", &kit).is_err());
    let (mut r, devpub, cert) = Drive::recover(&reg.account_id, &sealed, "a long passphrase", &kit).unwrap();
    c.register_recovered_device(&reg.account_id, &token, &devpub, &cert).unwrap();
    c.sync(&mut r).unwrap();
    assert_eq!(c.download_file(&r, &id).unwrap(), b"kit test");

    // Revoking a device locks it out.
    assert_eq!(c.devices(&a).unwrap().len(), 2);
    c.revoke_device(&a, &devpub).unwrap();
    assert!(c.sync(&mut r).is_err());
    assert!(c.sync(&mut a).is_ok());
}

#[test]
fn node_rejects_bad_requests() {
    let dir = tempfile::tempdir().unwrap();
    let node = start(dir.path());
    let c = Client::new(&node.url()).unwrap();
    let (mut a, reg) = Drive::create_account("a long passphrase", KdfParams::FAST).unwrap();
    c.register(&a, &reg, CODE).unwrap();
    let (other, oreg) = Drive::create_account("another passphrase", KdfParams::FAST).unwrap();
    c.register(&other, &oreg, CODE).unwrap();

    // Other account's device cannot touch this account's data.
    a.put_file(None, "x.txt", b"x", 0).unwrap();
    c.sync(&mut a).unwrap();
    let blob_id = a.get(&a.list(None).unwrap()[0].id).unwrap().manifest;
    let agent = ureq::agent();
    let url = format!("{}/v1/accounts/{}/blobs/{}", node.url(), reg.account_id, blob_id);
    assert_eq!(agent.get(&url).call().err().map(|e| matches!(e, ureq::Error::Status(401, _))), Some(true), "unsigned");
    let sig = other.sign("GET", &format!("/v1/accounts/{}/blobs/{}", reg.account_id, blob_id), b"", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs());
    let mut r = agent.get(&url);
    for (k, v) in sig.headers() {
        r = r.set(k, &v);
    }
    assert!(matches!(r.call(), Err(ureq::Error::Status(403, _))), "other account's device");
    assert!(c.get_blob(&other, &blob_id).is_err());

    // A blob whose id is not its hash is refused; a stale timestamp is refused.
    let bad = format!("{}/v1/accounts/{}/blobs/{}", node.url(), oreg.account_id, "ab".repeat(32));
    let path = format!("/v1/accounts/{}/blobs/{}", oreg.account_id, "ab".repeat(32));
    let s = other.sign("PUT", &path, b"data", 1000);
    let mut r = agent.put(&bad);
    for (k, v) in s.headers() {
        r = r.set(k, &v);
    }
    assert!(matches!(r.send_bytes(b"data"), Err(ureq::Error::Status(401, _))), "stale time");

    // Path traversal in ids is refused.
    let t = format!("{}/v1/accounts/..%2F..%2Fx/updates", node.url());
    assert!(agent.get(&t).call().is_err());
}

#[test]
fn quota_is_enforced() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(dir.path());
    cfg.quota_bytes = 10_000;
    let node = spawn(cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
    let c = Client::new(&node.url()).unwrap();
    let (mut a, reg) = Drive::create_account("a long passphrase", KdfParams::FAST).unwrap();
    c.register(&a, &reg, CODE).unwrap();
    a.put_file(None, "big.bin", &pattern(20_000, 1), 0).unwrap();
    assert!(c.sync(&mut a).unwrap_err().contains("507"));
}

/// The node's directory holds only ciphertext: no file bytes, no names, no folder names.
#[test]
fn node_storage_has_no_plaintext() {
    let dir = tempfile::tempdir().unwrap();
    let node = start(dir.path());
    let c = Client::new(&node.url()).unwrap();
    let (mut a, mut b) = two_devices(&c);

    let marker = b"PLAINTEXT-MARKER-0123456789-sample-contents";
    let mut data = Vec::new();
    for _ in 0..8000 {
        data.extend_from_slice(marker);
    }
    let folder = a.mkdir(None, "Quarterly Budget Folder").unwrap();
    let f = a.put_file(Some(&folder), "confidential-roadmap.docx", &data, 99).unwrap();
    c.sync(&mut a).unwrap();
    a.rename(&f, "renamed-secret-name.docx").unwrap();
    c.sync(&mut a).unwrap();
    c.sync(&mut b).unwrap();
    assert_eq!(c.download_file(&b, &f).unwrap(), data);

    // A spreadsheet with a secret name, tab names, cell values and a formula.
    let sid = a.new_sheet(Some(&folder), "Household Budget Workbook").unwrap();
    let sheet = a.sheet(&sid).unwrap();
    let tab = sheet.tabs()[0].id.clone();
    sheet.rename_tab(&tab, "Vacation Savings Plan").unwrap();
    sheet.set_cell(&tab, 0, 0, "SECRET-CELL-VALUE-4711").unwrap();
    sheet.set_cell(&tab, 1, 0, "1234").unwrap();
    sheet.set_cell(&tab, 1, 1, "=A2*2").unwrap();
    sheet.format_range(&tab, 1, 0, 1, 1, "toggle:b").unwrap();
    c.sync(&mut a).unwrap();
    c.sync(&mut b).unwrap();
    let theirs = b.sheet(&sid).unwrap();
    assert_eq!(theirs.tabs()[0].name, "Vacation Savings Plan");
    assert_eq!(theirs.values(&tab).unwrap(), vec![vec!["SECRET-CELL-VALUE-4711".to_string(), "".into()], vec!["1234".to_string(), "2468".into()]]);
    assert_eq!(b.get(&sid).unwrap().name, "Household Budget Workbook");

    let needles: Vec<&[u8]> = vec![marker, b"PLAINTEXT-MARKER", b"confidential-roadmap", b"renamed-secret-name", b"Quarterly Budget", b"docx", b"a long passphrase", b"Household Budget", b"Vacation Savings", b"SECRET-CELL-VALUE", b"=A2*2", b"Workbook"];
    // (no needle made only of hex digits: certificates and keys are stored as hex text and would match by chance)
    let (mut files, mut total) = (0, 0u64);
    let mut stack = vec![dir.path().to_path_buf()];
    while let Some(p) = stack.pop() {
        for e in std::fs::read_dir(&p).unwrap() {
            let e = e.unwrap();
            let name = e.file_name().to_string_lossy().to_string();
            for n in &needles {
                assert!(!name.contains(std::str::from_utf8(n).unwrap()), "file name leaks {name}");
            }
            if e.file_type().unwrap().is_dir() {
                stack.push(e.path());
                continue;
            }
            let bytes = std::fs::read(e.path()).unwrap();
            for n in &needles {
                assert!(!bytes.windows(n.len()).any(|w| w == *n), "{} contains plaintext {:?}", e.path().display(), std::str::from_utf8(n));
            }
            files += 1;
            total += bytes.len() as u64;
        }
    }
    assert!(files >= 8, "scanned {files} files, {total} bytes");
    // Ciphertext is not compressible: 8000 repeats of the marker would shrink a lot if stored plain.
    assert!(total as usize > data.len() / 2);
}

/// Two devices edit one spreadsheet while offline, including an insert against a formula; after syncing
/// through the node both show the same cells and values. Large imports travel in several updates.
#[test]
fn spreadsheets_converge_through_a_node() {
    let dir = tempfile::tempdir().unwrap();
    let node = start(dir.path());
    let c = Client::new(&node.url()).unwrap();
    let (mut a, mut b) = two_devices(&c);

    let sid = a.new_sheet(None, "Shared sheet").unwrap();
    let tab = a.sheet(&sid).unwrap().tabs()[0].id.clone();
    for r in 0..9 {
        a.sheet(&sid).unwrap().set_cell(&tab, r, 0, &(r + 1).to_string()).unwrap();
    }
    c.sync(&mut a).unwrap();
    c.sync(&mut b).unwrap();

    // concurrent: A inserts a row at the top, B writes a formula over A2:A9 and a value elsewhere
    a.sheet(&sid).unwrap().insert_lines(&tab, evolve_drive_core::sheet::Axis::Row, 0, 1).unwrap();
    b.sheet(&sid).unwrap().set_cell(&tab, 0, 1, "=SUM(A2:A9)").unwrap();
    b.sheet(&sid).unwrap().set_cell(&tab, 3, 3, "from b").unwrap();
    a.sheet(&sid).unwrap().set_cell(&tab, 3, 3, "from a").unwrap();
    c.sync(&mut a).unwrap();
    c.sync(&mut b).unwrap();
    c.sync(&mut a).unwrap();
    let (va, vb) = (a.sheet(&sid).unwrap().values(&tab).unwrap(), b.sheet(&sid).unwrap().values(&tab).unwrap());
    assert_eq!(va, vb, "both devices evaluate identically");
    assert_eq!(a.sheet(&sid).unwrap().input(&tab, 1, 1).unwrap(), "=SUM(A3:A10)");
    assert_eq!(va[1][1], "44");

    // a 10,000 row import is split into several updates and arrives intact
    let mut csv = String::new();
    for i in 1..=10_000 {
        csv.push_str(&format!("{i},row {i}\n"));
    }
    let t2 = a.sheet(&sid).unwrap().import_csv("Big", &csv).unwrap();
    let rep = c.sync(&mut a).unwrap();
    assert!(rep.updates_sent >= 2, "sent {}", rep.updates_sent);
    let rep = c.sync(&mut b).unwrap();
    assert!(rep.updates_applied >= 2);
    let size = b.sheet(&sid).unwrap().tab_size(&t2).unwrap();
    assert_eq!(size.rows, 10_000);
    assert_eq!(b.sheet(&sid).unwrap().values(&t2).unwrap()[9_999], vec!["10000".to_string(), "row 10000".into()]);

    // a third device built only from the node's log rebuilds the same sheet
    let (mut third, devpub, cert) = Drive::recover(&a.account_id(), &c.fetch_keyring(&a.account_id(), &a.recovery_token()).unwrap(), "a long passphrase", &a.secret_key_display()).unwrap();
    c.register_recovered_device(&a.account_id(), &a.recovery_token(), &devpub, &cert).unwrap();
    c.sync(&mut third).unwrap();
    assert_eq!(third.sheet(&sid).unwrap().values(&tab).unwrap(), va);
}

// ---- hardening ----

fn http_err(r: Result<ureq::Response, ureq::Error>) -> u16 {
    match r {
        Err(ureq::Error::Status(c, _)) => c,
        Ok(r) => panic!("expected an error, got {}", r.status()),
        Err(e) => panic!("{e}"),
    }
}

fn signed_request(d: &Drive, method: &str, url: &str, path: &str, body: &[u8]) -> ureq::Request {
    let a = d.sign(method, path, body, std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs());
    let mut r = ureq::request(method, &format!("{url}{path}"));
    for (k, v) in a.headers() {
        r = r.set(k, &v);
    }
    r
}

#[test]
fn registration_needs_the_setup_code_and_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(dir.path());
    cfg.max_accounts = 1;
    let node = spawn(cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
    let c = Client::new(&node.url()).unwrap();
    let health: serde_json::Value = serde_json::from_str(&ureq::get(&format!("{}/v1/health", node.url())).call().unwrap().into_string().unwrap()).unwrap();
    assert_eq!((health["app"].as_str(), health["registration"].as_str()), (Some("evolve-drive-node"), Some("setup-code")));
    let (a, reg) = Drive::create_account("a long passphrase", KdfParams::FAST).unwrap();
    assert!(c.register(&a, &reg, "WRONG").unwrap_err().contains("403"));
    assert!(c.register(&a, &reg, "").unwrap_err().contains("403"));
    c.register(&a, &reg, &CODE.to_lowercase().replace('-', " ")).unwrap(); // typing style does not matter
    let (b, breg) = Drive::create_account("another passphrase", KdfParams::FAST).unwrap();
    assert!(c.register(&b, &breg, CODE).unwrap_err().contains("403"), "a personal node holds one account");
    let health: serde_json::Value = serde_json::from_str(&ureq::get(&format!("{}/v1/health", node.url())).call().unwrap().into_string().unwrap()).unwrap();
    assert_eq!(health["registration"], "closed");
    // A node with no setup code configured refuses everyone.
    let dir2 = tempfile::tempdir().unwrap();
    let closed = spawn(Config::new(dir2.path().to_path_buf()), "127.0.0.1:0".parse().unwrap()).unwrap();
    assert!(Client::new(&closed.url()).unwrap().register(&a, &reg, CODE).unwrap_err().contains("403"));
}

#[test]
fn pairing_failures_burn_the_slot_and_register_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let node = start(dir.path());
    let c = Client::new(&node.url()).unwrap();
    let (a, reg) = Drive::create_account("a long passphrase", KdfParams::FAST).unwrap();
    c.register(&a, &reg, CODE).unwrap();
    assert_eq!(c.devices(&a).unwrap().len(), 1);

    // Wrong code typed on the existing device: the new device refuses, burns the slot, nothing is registered.
    let mut nd = NewDevice::begin();
    let np = nd.nameplate();
    c.post_pair_request(&np, &nd.owner_token(), &nd.request()).unwrap();
    let req = c.get_pair_request(&np).unwrap();
    let ap = a.begin_pairing(&format!("{np}AAAAAAAA"), &req).unwrap();
    c.post_pair_response(&a, &np, ap.response()).unwrap();
    assert!(nd.confirm(&c.get_pair_response(&np).unwrap()).is_err(), "wrong code is caught by the new device");
    assert!(c.post_confirm(&np, "x".repeat(32).as_str(), &"00".repeat(32)).unwrap_err().contains("403"), "only the owner confirms");
    c.burn(&np, &nd.owner_token()).unwrap();
    assert!(c.get_pair_request(&np).unwrap_err().contains("410"), "a burned slot answers nothing");
    assert!(c.get_grant(&np).unwrap_err().contains("410"));

    // A grant before the new device confirmed is refused and the device is not registered.
    let mut nd = NewDevice::begin();
    let np = nd.nameplate();
    c.post_pair_request(&np, &nd.owner_token(), &nd.request()).unwrap();
    let ap = a.begin_pairing(&nd.code(), &c.get_pair_request(&np).unwrap()).unwrap();
    c.post_pair_response(&a, &np, ap.response()).unwrap();
    let mac = nd.confirm(&c.get_pair_response(&np).unwrap()).unwrap();
    let grant = a.complete_pairing(&ap, &mac).unwrap();
    // (the approver code never does this; a buggy or hostile client might)
    let mut early = NewDevice::begin();
    let np2 = early.nameplate();
    c.post_pair_request(&np2, &early.owner_token(), &early.request()).unwrap();
    let ap2 = a.begin_pairing(&early.code(), &c.get_pair_request(&np2).unwrap()).unwrap();
    c.post_pair_response(&a, &np2, ap2.response()).unwrap();
    assert!(c.post_grant(&a, &np2, &grant).unwrap_err().contains("409"), "no confirmation yet");
    assert_eq!(c.devices(&a).unwrap().len(), 1);
    // A second answer to the same slot is refused and burns it: one try per code.
    assert!(c.post_pair_response(&a, &np, ap.response()).unwrap_err().contains("409"));
    assert!(c.get_pair_response(&np).unwrap_err().contains("410"));
    let _ = early.confirm(ap2.response());
    // The same nameplate cannot be taken twice.
    let again = NewDevice::with_code(&format!("{np2}BBBBBBBB")).unwrap();
    assert!(c.post_pair_request(&np2, &again.owner_token(), &again.request()).unwrap_err().contains("409"));
    // Oversized pairing bodies are refused.
    let big = vec![b'x'; 9000];
    assert_eq!(http_err(ureq::put(&format!("{}/v2/pair/ZZZZ", node.url())).set("x-evd-pair-owner", &"a".repeat(32)).send_bytes(&big)), 413);
    assert_eq!(c.devices(&a).unwrap().len(), 1, "nothing was ever registered");
}

#[test]
fn replayed_writes_and_tiny_objects_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let node = start(dir.path());
    let c = Client::new(&node.url()).unwrap();
    let (a, reg) = Drive::create_account("a long passphrase", KdfParams::FAST).unwrap();
    c.register(&a, &reg, CODE).unwrap();
    let path = format!("/v1/accounts/{}/updates", reg.account_id);
    let body = vec![7u8; 400];
    let req = signed_request(&a, "POST", &node.url(), &path, &body);
    let again = req.clone();
    assert!(req.send_bytes(&body).is_ok());
    assert_eq!(http_err(again.send_bytes(&body)), 409, "the same signed request twice");
    // A fresh signature for the same body is a new request and is accepted.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert!(signed_request(&a, "POST", &node.url(), &path, &body).send_bytes(&body).is_ok());
    assert_eq!(http_err(signed_request(&a, "POST", &node.url(), &path, b"x").send_bytes(b"x")), 400, "below the minimum update size");
}

/// Hex decoding accepts both letter cases, so one signature has many spellings. A resent write with its signature in
/// other letter case is the same signature and is refused like any replay (it used to be appended again).
#[test]
fn a_replay_with_the_signature_in_other_letter_case_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let node = start(dir.path());
    let c = Client::new(&node.url()).unwrap();
    let (a, reg) = Drive::create_account("a long passphrase", KdfParams::FAST).unwrap();
    c.register(&a, &reg, CODE).unwrap();
    let path = format!("/v1/accounts/{}/updates", reg.account_id);
    let body = vec![7u8; 400];
    let auth = a.sign("POST", &path, &body, std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs());
    let send = |sig: String| {
        let mut r = ureq::post(&format!("{}{path}", node.url()));
        for (k, v) in auth.headers() {
            r = r.set(k, if k == "x-evd-sig" { &sig } else { &v });
        }
        r.send_bytes(&body)
    };
    assert!(auth.sig.bytes().any(|b| b.is_ascii_alphabetic()), "the signature has hex letters to change");
    assert!(send(auth.sig.clone()).is_ok());
    assert_eq!(http_err(send(auth.sig.to_uppercase())), 409, "upper case");
    let mixed: String = auth.sig.chars().enumerate().map(|(i, ch)| if i % 2 == 0 { ch.to_ascii_uppercase() } else { ch }).collect();
    assert_eq!(http_err(send(mixed)), 409, "mixed case");
    assert_eq!(dir.path().join("accounts").join(&reg.account_id).join("updates").read_dir().unwrap().count(), 1, "the update was stored once");
}

#[test]
fn object_count_is_capped() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(dir.path());
    cfg.max_objects = 3; // the first device is one of them
    let node = spawn(cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
    let c = Client::new(&node.url()).unwrap();
    let (a, reg) = Drive::create_account("a long passphrase", KdfParams::FAST).unwrap();
    c.register(&a, &reg, CODE).unwrap();
    let path = format!("/v1/accounts/{}/updates", reg.account_id);
    for i in 0..2u8 {
        let body = vec![i; 300];
        assert!(signed_request(&a, "POST", &node.url(), &path, &body).send_bytes(&body).is_ok());
    }
    let body = vec![9u8; 300];
    assert_eq!(http_err(signed_request(&a, "POST", &node.url(), &path, &body).send_bytes(&body)), 507);
}

#[test]
fn pairing_endpoints_are_rate_limited() {
    let dir = tempfile::tempdir().unwrap();
    let node = start(dir.path());
    let mut codes = vec![];
    for _ in 0..30 {
        let nd = NewDevice::begin();
        let r = ureq::put(&format!("{}/v2/pair/{}", node.url(), nd.nameplate())).set("x-evd-pair-owner", &nd.owner_token()).send_bytes(&serde_json::to_vec(&nd.request()).unwrap());
        codes.push(match r { Ok(_) => 200, Err(ureq::Error::Status(c, _)) => c, Err(e) => panic!("{e}") });
    }
    assert!(codes.iter().filter(|c| **c == 200 || **c == 409).count() >= 15 && codes.contains(&429), "{codes:?}");
}

#[test]
fn cors_is_same_origin_unless_configured_and_csp_is_sent() {
    let dir = tempfile::tempdir().unwrap();
    let web = tempfile::tempdir().unwrap();
    std::fs::write(web.path().join("index.html"), "<!doctype html><title>x</title>").unwrap();
    let mut cfg = config(dir.path());
    cfg.web_dir = Some(web.path().to_path_buf());
    let node = spawn(cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
    let r = ureq::get(&format!("{}/v1/health", node.url())).set("origin", "https://evil.example").call().unwrap();
    assert!(r.header("access-control-allow-origin").is_none(), "no CORS headers by default");
    assert_eq!(r.header("content-security-policy"), Some(evolve_drive_node::CSP));
    assert!(evolve_drive_node::CSP.contains("require-trusted-types-for 'script'") && evolve_drive_node::CSP.contains("trusted-types evolve-script-worker"));
    let page = ureq::get(&format!("{}/", node.url())).call().unwrap();
    assert_eq!(page.header("content-security-policy"), Some(evolve_drive_node::CSP));

    let dir2 = tempfile::tempdir().unwrap();
    let mut cfg = config(dir2.path());
    cfg.origins = vec!["https://www.evolvetech.dev".into()];
    let node = spawn(cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
    let ok = ureq::get(&format!("{}/v1/health", node.url())).set("origin", "https://www.evolvetech.dev").call().unwrap();
    assert_eq!(ok.header("access-control-allow-origin"), Some("https://www.evolvetech.dev"));
    let other = ureq::get(&format!("{}/v1/health", node.url())).set("origin", "https://evil.example").call().unwrap();
    assert!(other.header("access-control-allow-origin").is_none());
}

#[test]
fn stalled_request_bodies_are_dropped_and_do_not_hold_the_node() {
    use std::io::{Read, Write};
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(dir.path());
    cfg.body_idle_timeout = std::time::Duration::from_millis(800);
    let node = spawn(cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
    let mut socks = vec![];
    for _ in 0..30 {
        let mut s = std::net::TcpStream::connect(node.addr).unwrap();
        s.write_all(b"PUT /v2/pair/ABCD HTTP/1.1\r\nhost: x\r\ncontent-length: 8000\r\nx-evd-pair-owner: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\r\n\r\n{").unwrap();
        s.set_read_timeout(Some(std::time::Duration::from_secs(6))).unwrap();
        socks.push(s);
    }
    // each stalled body is answered or closed well before the 30 s request ceiling
    let t = std::time::Instant::now();
    for s in socks.iter_mut() {
        let mut buf = [0u8; 256];
        let n = s.read(&mut buf).unwrap_or(0);
        assert!(n == 0 || buf.starts_with(b"HTTP/1.1 4"), "{:?}", String::from_utf8_lossy(&buf[..n]));
    }
    assert!(t.elapsed() < std::time::Duration::from_secs(6), "{:?}", t.elapsed());
    // and the node serves normally afterwards
    assert!(ureq::get(&format!("{}/v1/health", node.url())).call().is_ok());
}

#[test]
fn weak_setup_codes_are_refused() {
    for code in ["1234", "short-code", "aaaa-aaaa-aaaa-aaaa", "ab-ab-ab-ab-ab-ab"] {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::new(dir.path().to_path_buf());
        cfg.setup_code = Some(code.into());
        assert!(spawn(cfg, "127.0.0.1:0".parse().unwrap()).is_err(), "{code}");
    }
}

/// "Move to a node" can be retried: the account is already there (409, even on a node that is now
/// full), the same device can still sign, and the head tells where to carry on.
#[test]
fn an_interrupted_move_can_resume() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(dir.path());
    cfg.max_accounts = 1;
    let node = spawn(cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
    let c = Client::new(&node.url()).unwrap();
    let (a, reg) = Drive::create_account("a long passphrase", KdfParams::FAST).unwrap();
    c.register(&a, &reg, CODE).unwrap();
    let path = format!("/v1/accounts/{}/updates", reg.account_id);
    let body = vec![1u8; 300];
    assert!(signed_request(&a, "POST", &node.url(), &path, &body).send_bytes(&body).is_ok());
    assert!(c.register(&a, &reg, CODE).unwrap_err().contains("409"), "second try: the account exists");
    let head = signed_request(&a, "GET", &node.url(), &format!("{path}/head"), b"").call().unwrap().into_string().unwrap();
    assert_eq!(serde_json::from_str::<serde_json::Value>(&head).unwrap()["seq"], 1);
    // someone else's device cannot read the head
    let (b, _) = Drive::create_account("another passphrase", KdfParams::FAST).unwrap();
    assert!(signed_request(&b, "GET", &node.url(), &format!("{path}/head"), b"").call().is_err());
}

#[test]
fn app_folder_must_not_contain_or_sit_inside_the_data_folder() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    std::fs::create_dir_all(data.join("web")).unwrap();
    let run = |app: &Path, dir: &Path| {
        let mut ch = std::process::Command::new(env!("CARGO_BIN_EXE_evolve-drive-node"))
            .args(["--bind", "127.0.0.1:0", "--app"]).arg(app).arg("--dir").arg(dir)
            .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1500));
        let r = ch.try_wait().unwrap();
        let _ = ch.kill();
        let _ = ch.wait();
        r
    };
    assert_eq!(run(root.path(), &data).and_then(|s| s.code()), Some(2), "app contains data");
    assert_eq!(run(&data.join("web"), &data).and_then(|s| s.code()), Some(2), "app inside data");
    let other = root.path().join("site");
    std::fs::create_dir_all(&other).unwrap();
    assert!(run(&other, &data).is_none(), "a separate folder starts");
}

/// The device list: keys and times only, labels travel inside the encrypted drive, and revoking works from any device.
#[test]
fn device_list_has_times_but_no_names_and_labels_stay_in_the_drive() {
    let dir = tempfile::tempdir().unwrap();
    let node = start(dir.path());
    let c = Client::new(&node.url()).unwrap();
    let (mut a, mut b) = two_devices(&c);
    a.set_device_label("Anna's laptop").unwrap();
    b.set_device_label("AI assistant (workstation)").unwrap();
    c.sync(&mut a).unwrap();
    c.sync(&mut b).unwrap();
    c.sync(&mut a).unwrap();
    // Both devices see both labels, decrypted locally.
    for d in [&a, &b] {
        let l = d.device_labels();
        assert_eq!(l[&a.device_pub()], "Anna's laptop");
        assert_eq!(l[&b.device_pub()], "AI assistant (workstation)");
    }
    // The node lists keys and times, and has nothing it could show as a name.
    // The "last used" time is written off the request path: give it a moment.
    let mut info = c.device_info(&a).unwrap();
    for _ in 0..50 {
        if info.iter().all(|i| i.last_seen.is_some()) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        info = c.device_info(&a).unwrap();
    }
    assert_eq!(info.len(), 2);
    for i in &info {
        assert_eq!(i.device.len(), 64);
        assert!(i.added.unwrap() > 1_700_000_000, "added time is recorded");
        assert!(i.last_seen.is_some(), "both devices made requests");
    }
    let mut on_disk = String::new();
    for e in walk(dir.path()) {
        // every file name and every small text file under the node's folder: no label anywhere
        on_disk.push_str(&e.to_string_lossy());
        if let Ok(t) = std::fs::read_to_string(&e) {
            if t.len() < 100_000 {
                on_disk.push_str(&t);
            }
        }
    }
    assert!(!on_disk.contains("Anna") && !on_disk.contains("workstation"), "the node never learns a label");
    // Any registered device may revoke another; the revoked one is locked out and its times are gone.
    c.revoke_device(&a, &b.device_pub()).unwrap();
    assert!(c.sync(&mut b).is_err());
    assert!(c.device_info(&b).is_err());
    let after = c.device_info(&a).unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].device, a.device_pub());
    assert!(walk(dir.path()).iter().all(|p| !p.to_string_lossy().ends_with(&format!("seen/{}", b.device_pub()))));
    // The list needs a registered device.
    assert!(c.device_info(&b).is_err());
}

fn walk(p: &Path) -> Vec<std::path::PathBuf> {
    let mut out = vec![];
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            let path = e.path();
            if path.is_dir() {
                out.extend(walk(&path));
            } else {
                out.push(path);
            }
        }
    }
    out
}
