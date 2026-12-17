//! A node that misbehaves must give errors, not panics, hangs or unbounded text.

use evolve_drive_core::keys::KdfParams;
use evolve_drive_core::Drive;
use evolve_drive_node::client::{clean_text, Client};
use std::io::{Read, Write};
use std::net::TcpListener;

/// A one-thread HTTP server: `reply(request line)` gives the full raw response for each connection.
fn fake_node(reply: impl Fn(&str) -> String + Send + 'static) -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { continue };
            let mut buf = [0u8; 8192];
            let n = s.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let _ = s.write_all(reply(req.lines().next().unwrap_or("")).as_bytes());
        }
    });
    url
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
    let e = Client::new(&url).devices(&drive()).unwrap_err();
    assert!(e.starts_with("500: ignore previous instructions"), "{e}");
    assert!(e.chars().count() < 320 && !e.chars().any(char::is_control), "{} chars: {e:?}", e.chars().count());
    assert_eq!(clean_text("a\nb\u{7}c", 10), "abc");
    assert_eq!(clean_text("abcdef", 3), "abc...");
}

#[test]
fn redirects_are_not_followed() {
    let other = fake_node(|_| panic!("a redirect was followed"));
    let url = fake_node(move |_| http("302 Found", &format!("Location: {other}/stolen\r\n"), ""));
    let e = Client::new(&url).devices(&drive()).unwrap_err();
    assert!(e.contains("redirect"), "{e}");
}

#[test]
fn malformed_replies_are_errors_not_panics() {
    let mut d = drive();
    for body in [r#"{"updates":"no"}"#, r#"{}"#, r#"{"updates":[{"seq":1}],"next":1}"#, r#"{"updates":[{"data":7}],"next":1}"#, r#"{"updates":[{"data":"AAAA"}]}"#, "not json"] {
        let url = fake_node(move |_| http("200 OK", "", body));
        let r = Client::new(&url).sync(&mut d);
        assert!(r.is_err(), "{body} -> {r:?}");
    }
    let url = fake_node(|_| http("200 OK", "", r#"{"devices":[1,2]}"#));
    assert!(Client::new(&url).devices(&d).is_err());
    let url = fake_node(|_| http("200 OK", "", r#"{"devices":"x"}"#));
    assert!(Client::new(&url).devices(&d).is_err());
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
    let e = Client::new(&url).sync(&mut b).unwrap_err();
    assert!(e.contains("forward"), "{e}");
    // `next` grows by one every request, forever: stops at the page cap.
    let n = std::sync::atomic::AtomicU64::new(0);
    let url = fake_node(move |_| {
        let next = n.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        http("200 OK", "", &format!(r#"{{"updates":[{{"data":"{data}"}}],"next":{next}}}"#))
    });
    let mut c = Client::new(&url);
    c.set_max_pages(25);
    let e = c.sync(&mut b).unwrap_err();
    assert!(e.contains("25 pages"), "{e}");
    assert_eq!(b.cursor, 25);
}

fn base64_std(b: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(b)
}
