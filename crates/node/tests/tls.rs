//! HTTPS for the native client against a rustls server on 127.0.0.1 with a throwaway certificate (tests/tls/: a test
//! CA, a certificate for localhost, 127.0.0.1 and ::1, and another CA that signed nothing here). Checks that the
//! X25519MLKEM768 hybrid is negotiated end to end, that a server without it still works with X25519, that the
//! certificate and the host name are checked, and the plain-http rule. ML-KEM-768, the hybrid's KEM, is checked
//! against the NIST ACVP vectors.

include!("../../core/tests/common/mlkem_acvp.rs");

use evolve_drive_node::client::Client;
use evolve_drive_node::tls::{self, Tls, X25519MLKEM768};
use rustls::crypto::{CryptoProvider, SupportedKxGroup};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{NamedGroup, ServerConfig, ServerConnection, StreamOwned};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::thread::JoinHandle;

fn cert(pem: &[u8]) -> CertificateDer<'static> {
    CertificateDer::from_pem_slice(pem).unwrap()
}

fn trusting(pem: &[u8]) -> Tls {
    Tls::with_roots(vec![cert(pem)])
}

/// An HTTPS server for `requests` connections that answers any request with a pairing request. Returns its URL and
/// a handle that yields the key exchange group of each connection (None when the handshake failed).
fn serve(bind: &str, groups: Vec<&'static dyn SupportedKxGroup>, requests: usize) -> (String, JoinHandle<Vec<Option<NamedGroup>>>) {
    serve_with(bind, CryptoProvider { kx_groups: groups, ..tls::provider() }, requests)
}

fn serve_with(bind: &str, provider: CryptoProvider, requests: usize) -> (String, JoinHandle<Vec<Option<NamedGroup>>>) {
    let key = PrivateKeyDer::from_pem_slice(include_bytes!("tls/node.key")).unwrap();
    let config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert(include_bytes!("tls/node.pem"))], key)
        .unwrap();
    let config = Arc::new(config);
    let l = TcpListener::bind(format!("{bind}:0")).unwrap();
    let url = format!("https://{bind}:{}", l.local_addr().unwrap().port());
    let h = std::thread::spawn(move || {
        let mut seen = vec![];
        for _ in 0..requests {
            let (sock, _) = l.accept().unwrap();
            let mut s = StreamOwned::new(ServerConnection::new(config.clone()).unwrap(), sock);
            let (mut req, mut buf) = (Vec::new(), [0u8; 4096]);
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut buf) {
                    Ok(n) if n > 0 => req.extend_from_slice(&buf[..n]),
                    _ => break,
                }
            }
            let ok = req.windows(4).any(|w| w == b"\r\n\r\n");
            seen.push(if ok { s.conn.negotiated_key_exchange_group().map(|g| g.name()) } else { None });
            if ok {
                let body = r#"{"msg":"aa","sign_pub":"bb","box_pub":"cc"}"#;
                let resp = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(resp.as_bytes());
                s.conn.send_close_notify();
                let _ = s.flush();
            }
        }
        seen
    });
    (url, h)
}

#[test]
fn the_post_quantum_hybrid_is_negotiated() {
    // A server that speaks only X25519MLKEM768: the handshake succeeds only if the hybrid works both ways.
    let (url, server) = serve("127.0.0.1", vec![X25519MLKEM768], 1);
    let c = Client::with_tls(&url, trusting(include_bytes!("tls/ca.pem"))).unwrap();
    assert_eq!(c.key_exchange(), None);
    assert_eq!(c.get_pair_request("ABCD").unwrap().msg, "aa");
    assert_eq!(c.key_exchange().as_deref(), Some("X25519MLKEM768"));
    assert_eq!(server.join().unwrap(), vec![Some(NamedGroup::X25519MLKEM768)]);
}

#[test]
fn a_server_with_every_group_picks_the_hybrid() {
    let (url, server) = serve("127.0.0.1", tls::provider().kx_groups, 1);
    let c = Client::with_tls(&url, trusting(include_bytes!("tls/ca.pem"))).unwrap();
    c.get_pair_request("ABCD").unwrap();
    assert_eq!(c.key_exchange().as_deref(), Some("X25519MLKEM768"));
    assert_eq!(server.join().unwrap(), vec![Some(NamedGroup::X25519MLKEM768)]);
}

#[test]
fn a_server_without_the_hybrid_still_works_with_x25519() {
    // Older HTTPS servers: the classical share sent beside the hybrid is used (no extra round trip), and the client
    // can tell (`key_exchange`), so `evolve-drive-mcp status --check` can say the node's TLS is classical.
    for (groups, expected) in [(vec![rustls::crypto::ring::kx_group::X25519], NamedGroup::X25519), (vec![rustls::crypto::ring::kx_group::SECP256R1], NamedGroup::secp256r1)] {
        let (url, server) = serve("127.0.0.1", groups, 1);
        let c = Client::with_tls(&url, trusting(include_bytes!("tls/ca.pem"))).unwrap();
        c.get_pair_request("ABCD").unwrap();
        assert_eq!(c.key_exchange(), Some(format!("{expected:?}")));
        assert_eq!(server.join().unwrap(), vec![Some(expected)]);
    }
}

#[test]
fn only_256_bit_cipher_suites_are_accepted() {
    // A server that offers only AES-128-GCM gets no handshake; the default suites give AES-256-GCM.
    let aes128 = CryptoProvider { cipher_suites: vec![rustls::crypto::ring::cipher_suite::TLS13_AES_128_GCM_SHA256], ..tls::provider() };
    let (url, server) = serve_with("127.0.0.1", aes128, 1);
    let e = Client::with_tls(&url, trusting(include_bytes!("tls/ca.pem"))).unwrap().get_pair_request("ABCD").unwrap_err();
    assert!(e.contains("TLS handshake with 127.0.0.1 failed"), "{e}");
    assert_eq!(server.join().unwrap(), vec![None]);
}

/// `http://localhost` goes to 127.0.0.1 or ::1 whatever the hosts file says (tls::resolve has the unit test).
#[test]
fn plain_http_to_localhost_stays_on_this_computer() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let h = std::thread::spawn(move || {
        let (mut sock, peer) = l.accept().unwrap();
        let mut buf = [0u8; 1024];
        let _ = sock.read(&mut buf);
        let body = r#"{"msg":"aa","sign_pub":"bb","box_pub":"cc"}"#;
        let _ = write!(sock, "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
        peer.ip()
    });
    let c = Client::new(&format!("http://localhost:{port}")).unwrap();
    assert_eq!(c.get_pair_request("ABCD").unwrap().msg, "aa");
    assert!(h.join().unwrap().is_loopback());
    assert_eq!(c.key_exchange(), None);
}

#[test]
fn the_certificate_is_checked() {
    // Signed by a CA this client does not trust.
    let (url, server) = serve("127.0.0.1", tls::provider().kx_groups, 3);
    let e = Client::with_tls(&url, trusting(include_bytes!("tls/other-ca.pem"))).unwrap().get_pair_request("ABCD").unwrap_err();
    assert!(e.contains("TLS handshake with 127.0.0.1 failed") && e.contains("certificate"), "{e}");
    // The computer's own trust store does not know the test CA either.
    let e = Client::new(&url).unwrap().get_pair_request("ABCD").unwrap_err();
    assert!(e.contains("certificate") || e.contains("no trusted certificates"), "{e}");
    // No trusted certificates at all: a clear error instead of a handshake.
    let e = Client::with_tls(&url, Tls::with_roots(vec![])).unwrap().get_pair_request("ABCD").unwrap_err();
    assert!(e.contains("no trusted certificates were found"), "{e}");
    assert_eq!(server.join().unwrap(), vec![None, None, None]);
}

/// The certificate names localhost, 127.0.0.1 and ::1, not 127.0.0.2 (Linux answers on all of 127.0.0.0/8).
#[cfg(target_os = "linux")]
#[test]
fn the_host_name_is_checked() {
    let (url, server) = serve("127.0.0.2", tls::provider().kx_groups, 1);
    let e = Client::with_tls(&url, trusting(include_bytes!("tls/ca.pem"))).unwrap().get_pair_request("ABCD").unwrap_err();
    assert!(e.contains("TLS handshake with 127.0.0.2 failed") && e.contains("certificate"), "{e}");
    assert_eq!(server.join().unwrap(), vec![None]);
}

#[test]
fn plain_http_is_refused_except_to_this_computer() {
    for url in ["http://192.168.1.20:8787", "http://drive.example.org", "http://127.0.0.1@drive.example.org/"] {
        let e = Client::new(url).err().unwrap();
        assert!(e.contains("refusing plain http://") || e.contains("user name"), "{url}: {e}");
    }
    for url in ["http://127.0.0.1:8787", "http://localhost:8787", "http://[::1]:8787", "https://drive.example.org"] {
        assert!(Client::new(url).is_ok(), "{url}");
    }
}

#[test]
fn ml_kem_768_matches_the_nist_acvp_vectors() {
    check_acvp!(include_str!("../../core/tests/vectors/mlkem-acvp.json"), mlkem768, "ML-KEM-768", 1184, 2400, 1088);
}
