//! TLS for the native client (CLI, MCP): rustls 1.3 with the *ring* provider, the computer's trusted certificates, and
//! the hybrid post-quantum key exchange X25519MLKEM768 offered first.
//!
//! X25519MLKEM768 (codepoint 0x11EC, draft-ietf-tls-ecdhe-mlkem; what browsers, Cloudflare, Go 1.24+ and so Caddy
//! 2.10+ speak) is built here from ML-KEM-768 of the vendored libcrux crate and x25519-dalek (the same code as
//! pairing v3), because ring has no ML-KEM and the aws-lc-rs provider would bring about 67 MB of C (see docs/DESIGN.md
//! "The native client's connection"). Shares and secrets are concatenated ML-KEM first, as the draft says:
//! client share `ek (1184) || x25519 (32)`, server share `ct (1088) || x25519 (32)`, secret `ss_mlkem || ss_x25519`.
//! The classical X25519 share is offered beside it, so a server without the hybrid needs no extra round trip.
//!
//! Only the 256-bit cipher suites: AES-256-GCM and ChaCha20-Poly1305 (Go, and so Caddy, would pick AES-128-GCM
//! first). Plain `http://` is refused except to this computer (`check_node_url`), and `localhost` resolves only to
//! 127.0.0.1 and ::1 (`resolve`).

use libcrux_ml_kem::{mlkem768, MlKemCiphertext, MlKemPublicKey};
use rustls::client::ClientConnection;
use rustls::crypto::ring::cipher_suite::{TLS13_AES_256_GCM_SHA384, TLS13_CHACHA20_POLY1305_SHA256};
use rustls::crypto::ring::kx_group;
use rustls::crypto::{ActiveKeyExchange, CompletedKeyExchange, CryptoProvider, SharedSecret, SupportedKxGroup};
use rustls::ffdhe_groups::FfdheGroup;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, NamedGroup, PeerMisbehaved, ProtocolVersion, RootCertStore, StreamOwned};
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use evolve_drive_core::crypto::random;
use std::sync::{Arc, Mutex, OnceLock};
use x25519_dalek::{PublicKey as XPublic, StaticSecret};
use zeroize::Zeroizing;

/// ML-KEM-768 (FIPS 203) encapsulation key and ciphertext sizes.
const EK_LEN: usize = 1184;
const CT_LEN: usize = 1088;
const X25519_LEN: usize = 32;

fn invalid_share() -> rustls::Error {
    rustls::Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare)
}

/// The hybrid group. `start` is the client side; `start_and_complete` the server side (used by the tests' server).
#[derive(Debug)]
pub struct X25519MlKem768;

pub static X25519MLKEM768: &dyn SupportedKxGroup = &X25519MlKem768;

/// X25519 (x25519-dalek, as in pairing, so a known-answer test can fix the key), refusing an all-zero result (a
/// low-order share) as ring's X25519 does.
fn x25519(secret: &StaticSecret, peer: &[u8]) -> Result<Zeroizing<[u8; X25519_LEN]>, rustls::Error> {
    let peer: [u8; X25519_LEN] = peer.try_into().map_err(|_| invalid_share())?;
    let ss = secret.diffie_hellman(&XPublic::from(peer));
    if !ss.was_contributory() {
        return Err(invalid_share());
    }
    Ok(Zeroizing::new(*ss.as_bytes()))
}

fn concat(a: &[u8], b: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(a.len() + b.len());
    v.extend_from_slice(a);
    v.extend_from_slice(b);
    v
}

impl SupportedKxGroup for X25519MlKem768 {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, rustls::Error> {
        let seed = Zeroizing::new(random::<64>());
        let x = Zeroizing::new(random::<32>());
        Ok(Box::new(ActiveHybrid::new(*seed, *x)))
    }

    fn start_and_complete(&self, client_share: &[u8]) -> Result<CompletedKeyExchange, rustls::Error> {
        if client_share.len() != EK_LEN + X25519_LEN {
            return Err(invalid_share());
        }
        let (ek, x) = client_share.split_at(EK_LEN);
        let ek = MlKemPublicKey::<EK_LEN>::from(<&[u8; EK_LEN]>::try_from(ek).map_err(|_| invalid_share())?);
        if !mlkem768::validate_public_key(&ek) {
            return Err(invalid_share());
        }
        let secret = StaticSecret::from(*Zeroizing::new(random::<32>()));
        let ss_x = x25519(&secret, x)?;
        let m = Zeroizing::new(random::<32>());
        let (ct, ss_m) = mlkem768::encapsulate(&ek, *m);
        let ss_m = Zeroizing::new(ss_m);
        let pub_key = concat(ct.as_slice(), XPublic::from(&secret).as_bytes());
        Ok(CompletedKeyExchange { group: NamedGroup::X25519MLKEM768, pub_key, secret: SharedSecret::from(concat(&ss_m[..], &ss_x[..])) })
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }

    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        version == ProtocolVersion::TLSv1_3
    }
}

struct ActiveHybrid {
    /// Both private halves are wiped on drop.
    kem: mlkem768::MlKem768KeyPair,
    x25519: StaticSecret,
    share: Vec<u8>,
}

impl ActiveHybrid {
    /// The client's key pair from the ML-KEM-768 seed (d || z) and the X25519 private key.
    fn new(seed: [u8; 64], x25519: [u8; 32]) -> ActiveHybrid {
        let kem = mlkem768::generate_key_pair(seed);
        let x25519 = StaticSecret::from(x25519);
        let share = concat(kem.pk(), XPublic::from(&x25519).as_bytes());
        ActiveHybrid { kem, x25519, share }
    }
}

impl ActiveKeyExchange for ActiveHybrid {
    fn complete(self: Box<Self>, server_share: &[u8]) -> Result<SharedSecret, rustls::Error> {
        if server_share.len() != CT_LEN + X25519_LEN {
            return Err(invalid_share());
        }
        let (ct, x) = server_share.split_at(CT_LEN);
        let ct = MlKemCiphertext::<CT_LEN>::from(<&[u8; CT_LEN]>::try_from(ct).map_err(|_| invalid_share())?);
        let ss_x = x25519(&self.x25519, x)?;
        let ss_m = Zeroizing::new(mlkem768::decapsulate(self.kem.private_key(), &ct));
        Ok(SharedSecret::from(concat(&ss_m[..], &ss_x[..])))
    }

    /// The classical half also goes into the ClientHello on its own (as X25519), with the same key.
    fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
        Some((NamedGroup::X25519, &self.share[EK_LEN..]))
    }

    fn complete_hybrid_component(self: Box<Self>, peer_pub_key: &[u8]) -> Result<SharedSecret, rustls::Error> {
        Ok(SharedSecret::from(&x25519(&self.x25519, peer_pub_key)?[..]))
    }

    fn pub_key(&self) -> &[u8] {
        &self.share
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }
}

/// ring for everything else, with the key exchange groups in order of preference (the hybrid first) and only the
/// 256-bit cipher suites.
pub fn provider() -> CryptoProvider {
    // rustls 0.23.48 marks ring's provider deprecated because it has no post-quantum group; this adds one. Its random
    // source, key loader and signature list are reachable only through this function.
    #[allow(deprecated)]
    let ring = rustls::crypto::ring::default_provider();
    CryptoProvider {
        cipher_suites: vec![TLS13_AES_256_GCM_SHA384, TLS13_CHACHA20_POLY1305_SHA256],
        kx_groups: vec![X25519MLKEM768, kx_group::X25519, kx_group::SECP256R1, kx_group::SECP384R1],
        ..ring
    }
}

fn config_with(roots: RootCertStore) -> Arc<ClientConfig> {
    let config = ClientConfig::builder_with_provider(Arc::new(provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("the ring provider supports TLS 1.3")
        .with_root_certificates(roots)
        .with_no_client_auth();
    Arc::new(config)
}

/// The computer's trusted certificates, read once, and whether there were none.
fn system_config() -> (Arc<ClientConfig>, bool) {
    static CONFIG: OnceLock<(Arc<ClientConfig>, bool)> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let mut roots = RootCertStore::empty();
            roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
            let none = roots.is_empty();
            (config_with(roots), none)
        })
        .clone()
}

/// The ureq TLS connector. Remembers the key exchange group of the last handshake, for status output and tests.
pub struct Tls {
    config: Arc<ClientConfig>,
    no_roots: bool,
    group: Mutex<Option<NamedGroup>>,
}

impl Tls {
    /// Trusts the computer's certificate store.
    pub fn system() -> Tls {
        let (config, no_roots) = system_config();
        Tls { config, no_roots, group: Mutex::new(None) }
    }
    /// Trusts only `roots` (tests, or a node with its own certificate authority).
    pub fn with_roots(roots: Vec<CertificateDer<'static>>) -> Tls {
        let mut store = RootCertStore::empty();
        store.add_parsable_certificates(roots);
        let no_roots = store.is_empty();
        Tls { config: config_with(store), no_roots, group: Mutex::new(None) }
    }
    /// The key exchange of the last TLS handshake, e.g. "X25519MLKEM768", if there was one.
    pub fn last_group(&self) -> Option<NamedGroup> {
        *self.group.lock().unwrap()
    }
}

fn io_error(msg: String) -> ureq::Error {
    io::Error::other(msg).into()
}

impl ureq::TlsConnector for Tls {
    fn connect(&self, dns_name: &str, mut io: Box<dyn ureq::ReadWrite>) -> Result<Box<dyn ureq::ReadWrite>, ureq::Error> {
        if self.no_roots {
            return Err(io_error("no trusted certificates were found on this computer, so no https:// server can be checked (install the system's CA certificates package)".into()));
        }
        // ureq passes IPv6 addresses in brackets.
        let host = dns_name.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(dns_name);
        let name = ServerName::try_from(host.to_string()).map_err(|_| io_error(format!("TLS: {host} is not a valid server name")))?;
        let mut conn = ClientConnection::new(self.config.clone(), name).map_err(|e| io_error(format!("TLS: {e}")))?;
        while conn.is_handshaking() {
            conn.complete_io(&mut io).map_err(|e| io_error(format!("TLS handshake with {host} failed: {e}")))?;
        }
        *self.group.lock().unwrap() = conn.negotiated_key_exchange_group().map(|g| g.name());
        Ok(Box::new(TlsStream(StreamOwned::new(conn, io))))
    }
}

struct TlsStream(StreamOwned<ClientConnection, Box<dyn ureq::ReadWrite>>);

impl ureq::ReadWrite for TlsStream {
    fn socket(&self) -> Option<&TcpStream> {
        self.0.get_ref().socket()
    }
}

impl Read for TlsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for TlsStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl fmt::Debug for TlsStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TlsStream")
    }
}

/// The client's name resolution: `localhost` is 127.0.0.1 and ::1 only, never the hosts file or DNS, so plain http to
/// "this computer" cannot leave it. Other names resolve as usual. `netloc` is "host:port", as ureq passes it.
pub fn resolve(netloc: &str) -> io::Result<Vec<SocketAddr>> {
    if let Some((host, port)) = netloc.rsplit_once(':') {
        if host.eq_ignore_ascii_case("localhost") {
            let port: u16 = port.parse().map_err(|_| io::Error::other(format!("bad port in {netloc}")))?;
            return Ok(vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port)), SocketAddr::from((Ipv6Addr::LOCALHOST, port))]);
        }
    }
    netloc.to_socket_addrs().map(Iterator::collect)
}

/// The node address rule: `https://`, or plain `http://` only to this computer (`localhost`, `127.0.0.1`, `[::1]`).
/// Over plain http to another machine, anyone on the network could read the recovery token and the pairing messages
/// and change what the node answers. No user name or password in the address.
pub fn check_node_url(base: &str) -> Result<(), String> {
    let shown = crate::client::clean_text(base, 200);
    let url = url::Url::parse(base).map_err(|_| format!("the node address {shown} is not a web address like https://drive.example.org"))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("the node address must not contain a user name or password".into());
    }
    let local = match url.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip == Ipv4Addr::LOCALHOST,
        Some(url::Host::Ipv6(ip)) => ip == Ipv6Addr::LOCALHOST,
        None => false,
    };
    match url.scheme() {
        "https" if url.host().is_some() => Ok(()),
        "http" if local => Ok(()),
        "http" => Err(format!(
            "refusing plain http:// to {}: anyone on the network could read and change what is sent. Use https:// (run the node behind HTTPS, for example the Caddy in the README); plain http:// is only for a node on this computer (localhost, 127.0.0.1 or [::1])",
            crate::client::clean_text(url.host_str().unwrap_or(""), 100)
        )),
        _ => Err(format!("the node address {shown} must start with https:// (or http:// for a node on this computer)")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_http_only_to_this_computer() {
        for ok in [
            "https://drive.example.org",
            "https://drive.example.org:8443/",
            "https://127.0.0.1:8787",
            "https://[2001:db8::1]:443",
            "http://localhost:8787",
            "http://LOCALHOST:8787/",
            "http://127.0.0.1:8787",
            "http://[::1]:8787",
            "http://2130706433:8787", // another spelling of 127.0.0.1, as the URL standard reads it
        ] {
            assert_eq!(check_node_url(ok), Ok(()), "{ok}");
        }
        for (bad, why) in [
            ("http://drive.example.org", "refusing plain http:// to drive.example.org"),
            ("http://192.168.1.20:8787", "refusing plain http:// to 192.168.1.20"),
            ("http://127.0.0.2:8787", "refusing plain http://"),
            ("http://[::ffff:127.0.0.1]:8787", "refusing plain http://"),
            ("http://localhost.example.org", "refusing plain http://"),
            ("http://127.0.0.1.nip.io", "refusing plain http://"),
            ("http://127.0.0.1@drive.example.org", "user name"),
            ("https://user:secret@drive.example.org", "user name"),
            ("ftp://drive.example.org", "must start with https://"),
            ("drive.example.org", "is not a web address"),
            ("localhost:8787", "must start with https://"),
            ("", "is not a web address"),
        ] {
            let e = check_node_url(bad).unwrap_err();
            assert!(e.contains(why), "{bad}: {e}");
        }
    }

    #[test]
    fn the_hybrid_is_offered_first_and_only_for_tls_13() {
        let p = provider();
        assert_eq!(p.kx_groups[0].name(), NamedGroup::X25519MLKEM768);
        assert_eq!(p.kx_groups[1].name(), NamedGroup::X25519);
        assert!(X25519MLKEM768.usable_for_version(ProtocolVersion::TLSv1_3));
        assert!(!X25519MLKEM768.usable_for_version(ProtocolVersion::TLSv1_2));
        assert!(p.cipher_suites.iter().all(|s| s.version().version == ProtocolVersion::TLSv1_3));
    }

    /// Bytes from an independent implementation (OpenSSL 3.5's ML-KEM-768 and X25519, scripts/x25519mlkem768_vector.mjs)
    /// pin the share layout and the secret order: ML-KEM first.
    #[test]
    fn matches_the_openssl_known_answer() {
        let v: serde_json::Value = serde_json::from_str(include_str!("../tests/vectors/x25519mlkem768.json")).unwrap();
        let b = |k: &str| hex::decode(v[k].as_str().unwrap()).unwrap();
        let client = Box::new(ActiveHybrid::new(b("client_mlkem_seed").try_into().unwrap(), b("client_x25519_private").try_into().unwrap()));
        assert_eq!(client.pub_key(), &b("client_share")[..], "client share: OpenSSL's ek, then its X25519 key");
        assert_eq!(client.hybrid_component().unwrap().1, &b("client_share")[EK_LEN..]);
        assert_eq!(client.complete(&b("server_share")).unwrap().secret_bytes(), &b("shared_secret")[..]);
    }

    #[test]
    fn only_256_bit_cipher_suites() {
        let p = provider();
        assert_eq!(p.cipher_suites.len(), 2);
        for s in &p.cipher_suites {
            assert_eq!(s.tls13().expect("TLS 1.3 only").aead_alg.key_len(), 32, "{:?}", s.suite());
            assert_ne!(s.suite(), rustls::CipherSuite::TLS13_AES_128_GCM_SHA256);
        }
    }

    #[test]
    fn localhost_resolves_only_to_this_computer() {
        let lo = |port| vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port)), SocketAddr::from((Ipv6Addr::LOCALHOST, port))];
        assert_eq!(resolve("localhost:8787").unwrap(), lo(8787));
        assert_eq!(resolve("LocalHost:443").unwrap(), lo(443));
        assert!(resolve("localhost:x").is_err());
        assert_eq!(resolve("127.0.0.1:9").unwrap(), vec![SocketAddr::from((Ipv4Addr::LOCALHOST, 9))]);
        assert_eq!(resolve("[::1]:9").unwrap(), vec![SocketAddr::from((Ipv6Addr::LOCALHOST, 9))]);
    }

    #[test]
    fn hybrid_key_exchange_round_trip_and_bad_shares() {
        let client = X25519MLKEM768.start().unwrap();
        assert_eq!(client.pub_key().len(), EK_LEN + X25519_LEN);
        let (_, classical) = client.hybrid_component().unwrap();
        assert_eq!(classical, &client.pub_key()[EK_LEN..], "the classical share is the hybrid's X25519 half");
        let server = X25519MLKEM768.start_and_complete(client.pub_key()).unwrap();
        assert_eq!(server.pub_key.len(), CT_LEN + X25519_LEN);
        let server_secret = server.secret.secret_bytes().to_vec();
        assert_eq!(server_secret.len(), 64);
        assert_eq!(client.complete(&server.pub_key).unwrap().secret_bytes(), &server_secret[..]);

        // Wrong lengths, a changed ciphertext (implicit rejection: another secret), a low-order X25519 share.
        let client = X25519MLKEM768.start().unwrap();
        let server = X25519MLKEM768.start_and_complete(client.pub_key()).unwrap();
        assert!(X25519MLKEM768.start().unwrap().complete(&server.pub_key[1..]).is_err());
        let mut changed = server.pub_key.clone();
        changed[5] ^= 1;
        assert_ne!(client.complete(&changed).unwrap().secret_bytes(), server.secret.secret_bytes());
        let client = X25519MLKEM768.start().unwrap();
        let mut low = X25519MLKEM768.start_and_complete(client.pub_key()).unwrap().pub_key;
        low[CT_LEN..].fill(0);
        assert!(client.complete(&low).is_err());
        // The server side refuses short shares and ML-KEM keys that fail the FIPS 203 check.
        let share = X25519MLKEM768.start().unwrap().pub_key().to_vec();
        assert!(X25519MLKEM768.start_and_complete(&share[..share.len() - 1]).is_err());
        let mut over_q = share.clone();
        over_q[0] = 0x01;
        over_q[1] = (over_q[1] & 0xf0) | 0x0d;
        assert!(X25519MLKEM768.start_and_complete(&over_q).is_err());
    }
}
