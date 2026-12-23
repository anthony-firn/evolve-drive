//! Blocking HTTP client for the node, used by tests and native tools. The browser app does the
//! same calls with `fetch` (web/app.js). HTTPS through rustls with a post-quantum key exchange (crate::tls); plain
//! http only to a node on this computer.

use base64::Engine as _;
use evolve_drive_core::keys::Sealed;
use evolve_drive_core::{Drive, FileReader, KeyringUpdate, PairGrant, PairRequest, PairResponse, Registration};
use crate::tls::{check_node_url, Tls};
use std::io::Read;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

pub type Res<T> = Result<T, String>;

/// One device as the node lists it: its key and two times. Never a name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    pub device: String,
    pub added: Option<u64>,
    pub last_seen: Option<u64>,
}

pub struct Client {
    base: String,
    agent: ureq::Agent,
    tls: Arc<Tls>,
    max_pages: usize,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub blobs_uploaded: usize,
    pub updates_sent: usize,
    pub updates_applied: usize,
}

/// Most pages one sync may read; a node that never stops sending pages is an error, not an endless loop.
pub const MAX_SYNC_PAGES: usize = 10_000;

/// Text that came from the node, made safe to show: control characters removed, at most `max` characters.
pub fn clean_text(s: &str, max: usize) -> String {
    let mut out: String = s.chars().filter(|c| !c.is_control()).take(max).collect();
    if s.chars().filter(|c| !c.is_control()).count() > max {
        out.push_str("...");
    }
    out
}

/// Why a download failed: a call to the node failed (`Node`: the node's answer or the connection's error, so not this
/// program's words), or a check made here on what the node sent (`Local`: written here, safe to show as is).
#[derive(Debug)]
pub enum DownloadError {
    Node(String),
    Local(String),
}

impl std::fmt::Display for DownloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DownloadError::Node(m) | DownloadError::Local(m) => f.write_str(m),
        }
    }
}

const DAMAGED: &str = "the file's data from the node did not decrypt or did not match its hash (changed or damaged on the node)";

/// The HTTP status an error from a node call starts with (`"<status>: <the node's text>"`), if it has one.
pub fn status_of(err: &str) -> Option<u16> {
    let (code, _) = err.split_once(": ")?;
    if code.len() == 3 && code.bytes().all(|b| b.is_ascii_digit()) { code.parse().ok() } else { None }
}

/// The stored keyring version a 409 from `replace_keyring` carries (`{"error":...,"version":<n>}`), if `err` is one.
pub fn stored_keyring_version(err: &str) -> Option<u64> {
    if status_of(err) != Some(409) {
        return None;
    }
    let body: serde_json::Value = serde_json::from_str(err.split_once(": ")?.1).ok()?;
    body.get("version")?.as_u64()
}

fn bad_reply() -> String {
    "the node sent a reply this program does not understand".to_string()
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

impl Client {
    /// A client for the node at `base` (`https://...`, or `http://` to this computer only: `tls::check_node_url`).
    pub fn new(base: &str) -> Res<Client> {
        Client::with_tls(base, Tls::system())
    }

    /// As `new`, with its own TLS trust (tests, or a node with its own certificate authority).
    pub fn with_tls(base: &str, tls: Tls) -> Res<Client> {
        check_node_url(base)?;
        let tls = Arc::new(tls);
        let agent = ureq::AgentBuilder::new().timeout(std::time::Duration::from_secs(30)).redirects(0).tls_connector(tls.clone()).resolver(crate::tls::resolve).build();
        Ok(Client { base: base.trim_end_matches('/').to_string(), agent, tls, max_pages: MAX_SYNC_PAGES })
    }

    /// The key exchange of the last TLS handshake with the node ("X25519MLKEM768" is post-quantum), or None (plain
    /// http to this computer, or no request yet).
    pub fn key_exchange(&self) -> Option<String> {
        self.tls.last_group().map(|g| format!("{g:?}"))
    }

    /// The connection for people, after an https request: (post-quantum?, text). One wording for `status --check`
    /// and the warnings of `pair` and `serve`.
    pub fn transport(&self) -> Option<(bool, String)> {
        let g = self.key_exchange()?;
        Some(if g == "X25519MLKEM768" {
            (true, format!("TLS 1.3, {g} (post-quantum key exchange)"))
        } else {
            (false, format!("TLS 1.3, {g} (classical only: the node's HTTPS server has no post-quantum key exchange; Caddy 2.10 or newer has it)"))
        })
    }

    /// Lowers the most pages one sync reads (tests).
    pub fn set_max_pages(&mut self, n: usize) {
        self.max_pages = n;
    }

    fn send(&self, method: &str, path: &str, headers: &[(String, String)], body: &[u8]) -> Res<Vec<u8>> {
        self.send_reading(method, path, headers, body, None).map(|(v, _)| v)
    }

    /// As `send`, and also returns the value of response header `header` (if asked for and sent).
    fn send_reading(&self, method: &str, path: &str, headers: &[(String, String)], body: &[u8], header: Option<&str>) -> Res<(Vec<u8>, Option<String>)> {
        let mut req = self.agent.request(method, &format!("{}{}", self.base, path));
        for (k, v) in headers {
            req = req.set(k, v);
        }
        match req.send_bytes(body) {
            Ok(r) if r.status() >= 300 => Err(format!("{}: the node answered with a redirect, which is not followed", r.status())),
            Ok(r) => {
                let value = header.and_then(|h| r.header(h)).map(str::to_string);
                let mut v = Vec::new();
                r.into_reader().take(8 << 20).read_to_end(&mut v).map_err(|e| e.to_string())?;
                Ok((v, value))
            }
            Err(ureq::Error::Status(code, r)) => {
                // The body comes from the node: read little of it, show less, and no control characters.
                let mut body = Vec::new();
                let _ = r.into_reader().take(1024).read_to_end(&mut body);
                Err(format!("{code}: {}", clean_text(&String::from_utf8_lossy(&body), 300)))
            }
            Err(e) => Err(clean_text(&e.to_string(), 300)),
        }
    }

    fn signed(&self, d: &Drive, method: &str, path: &str, body: &[u8]) -> Res<Vec<u8>> {
        let a = d.sign(method, path, body, now());
        let h: Vec<(String, String)> = a.headers().into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        self.send(method, path, &h, body)
    }

    /// Creating an account needs the node's setup code.
    pub fn register(&self, d: &Drive, reg: &Registration, setup_code: &str) -> Res<()> {
        let body = serde_json::to_vec(reg).unwrap();
        let path = format!("/v1/accounts/{}", reg.account_id);
        let a = d.sign("PUT", &path, &body, now());
        let mut h: Vec<(String, String)> = a.headers().into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        h.push(("x-evd-setup".into(), setup_code.into()));
        self.send("PUT", &path, &h, &body).map(|_| ())
    }

    pub fn fetch_keyring(&self, account_id: &str, recovery_token: &str) -> Res<Sealed> {
        let v = self.send("GET", &format!("/v1/accounts/{account_id}/keyring"), &[("x-evd-recovery".into(), recovery_token.into())], b"")?;
        serde_json::from_slice(&v).map_err(|e| e.to_string())
    }

    /// The sealed keyring the node holds and its version (0 until it is first replaced), for a passphrase change. A node
    /// without the keyring replace route sends no version: that is an error.
    pub fn fetch_keyring_versioned(&self, account_id: &str, recovery_token: &str) -> Res<(Sealed, u64)> {
        let (v, version) = self.send_reading("GET", &format!("/v1/accounts/{account_id}/keyring"), &[("x-evd-recovery".into(), recovery_token.into())], b"", Some(crate::server::KEYRING_VERSION_HEADER))?;
        let version = version.ok_or_else(|| "the node cannot replace the keyring (it sends no keyring version); update the node".to_string())?;
        let version = version.parse().map_err(|_| bad_reply())?;
        Ok((serde_json::from_slice(&v).map_err(|_| bad_reply())?, version))
    }

    /// Stores a keyring sealed again under a new passphrase (`Drive::change_passphrase` on what
    /// `fetch_keyring_versioned` returned). The node takes only the version after the one it holds; any other gives
    /// a 409 error that carries the stored version (`stored_keyring_version`).
    pub fn replace_keyring(&self, d: &Drive, update: &KeyringUpdate) -> Res<()> {
        let body = serde_json::to_vec(update).map_err(|e| e.to_string())?;
        self.signed(d, "PUT", &format!("/v1/accounts/{}/keyring", d.account_id()), &body).map(|_| ())
    }

    pub fn register_recovered_device(&self, account_id: &str, recovery_token: &str, device_pub: &str, cert: &str) -> Res<()> {
        let body = serde_json::json!({ "device_pub": device_pub, "cert": cert }).to_string();
        self.send("POST", &format!("/v1/accounts/{account_id}/devices"), &[("x-evd-recovery".into(), recovery_token.into())], body.as_bytes()).map(|_| ())
    }

    pub fn devices(&self, d: &Drive) -> Res<Vec<String>> {
        let v = self.signed(d, "GET", &format!("/v1/accounts/{}/devices", d.account_id()), b"")?;
        let j: serde_json::Value = serde_json::from_slice(&v).map_err(|e| e.to_string())?;
        j["devices"].as_array().ok_or_else(bad_reply)?.iter().map(|s| s.as_str().map(str::to_string).ok_or_else(bad_reply)).collect()
    }

    /// The account's devices with when each was added and last used (seconds since the epoch, if the node knows).
    pub fn device_info(&self, d: &Drive) -> Res<Vec<DeviceInfo>> {
        let v = self.signed(d, "GET", &format!("/v1/accounts/{}/devices", d.account_id()), b"")?;
        let j: serde_json::Value = serde_json::from_slice(&v).map_err(|e| e.to_string())?;
        j["info"]
            .as_array()
            .ok_or_else(bad_reply)?
            .iter()
            .map(|i| Ok(DeviceInfo { device: i["device"].as_str().ok_or_else(bad_reply)?.to_string(), added: i["added"].as_u64(), last_seen: i["last_seen"].as_u64() }))
            .collect()
    }

    pub fn revoke_device(&self, d: &Drive, device_pub: &str) -> Res<()> {
        self.signed(d, "DELETE", &format!("/v1/accounts/{}/devices/{device_pub}", d.account_id()), b"").map(|_| ())
    }

    // ---- authenticator codes (a node started with --totp) ----

    /// Sends an authenticator code, or a recovery code, so the node lets this device in (it answered `401: code
    /// required`); with `device`, another device of the account instead, which needs this one let in already. Returns the
    /// wrong codes typed since the last right one, and the recovery codes left.
    /// Sends a code: `(failed, elsewhere, codes_left)`, this device's wrong codes before it, those typed on other devices
    /// or with the Emergency Kit, and the recovery codes left.
    pub fn totp_verify(&self, d: &Drive, code: &str, device: Option<&str>) -> Res<(u64, u64, u64)> {
        let mut body = serde_json::json!({ "key": d.totp_key().as_str(), "code": code });
        if let Some(dev) = device {
            body["device"] = dev.into();
        }
        let body = zeroize::Zeroizing::new(body.to_string());
        let j: serde_json::Value = serde_json::from_slice(&self.signed(d, "POST", &format!("/v2/accounts/{}/totp/verify", d.account_id()), body.as_bytes())?).map_err(|_| bad_reply())?;
        Ok((j["failed"].as_u64().ok_or_else(bad_reply)?, j["elsewhere"].as_u64().unwrap_or(0), j["codes_left"].as_u64().ok_or_else(bad_reply)?))
    }

    /// Turns authenticator codes on (they were off): `secret` is the new phone's secret, `code` its current code and
    /// `recovery_hashes` what the node keeps of the 10 recovery codes (core `totp::recovery_codes`).
    pub fn totp_enable(&self, d: &Drive, secret: &[u8; 32], code: &str, recovery_hashes: &[String]) -> Res<()> {
        let body = serde_json::json!({ "key": d.totp_key().as_str(), "secret": hex::encode(secret), "code": code, "recovery": recovery_hashes });
        let body = zeroize::Zeroizing::new(body.to_string());
        self.signed(d, "PUT", &format!("/v2/accounts/{}/totp", d.account_id()), body.as_bytes()).map(|_| ())
    }

    /// Log out on the node: it asks this device for a code next time. `others`: every other device instead.
    pub fn end_session(&self, d: &Drive, others: bool) -> Res<()> {
        let body = serde_json::json!({ "others": others }).to_string();
        self.signed(d, "POST", &format!("/v2/accounts/{}/sessions/end", d.account_id()), body.as_bytes()).map(|_| ())
    }

    // ---- pairing ----

    pub fn post_pair_request(&self, nameplate: &str, owner: &str, req: &PairRequest) -> Res<()> {
        self.send("PUT", &format!("/v2/pair/{nameplate}"), &[("x-evd-pair-owner".into(), owner.into())], &serde_json::to_vec(req).unwrap()).map(|_| ())
    }
    pub fn get_pair_request(&self, nameplate: &str) -> Res<PairRequest> {
        serde_json::from_slice(&self.send("GET", &format!("/v2/pair/{nameplate}"), &[], b"")?).map_err(|e| e.to_string())
    }
    pub fn post_pair_response(&self, d: &Drive, nameplate: &str, r: &PairResponse) -> Res<()> {
        self.signed(d, "PUT", &format!("/v2/pair/{nameplate}/response"), &serde_json::to_vec(r).unwrap()).map(|_| ())
    }
    pub fn get_pair_response(&self, nameplate: &str) -> Res<PairResponse> {
        serde_json::from_slice(&self.send("GET", &format!("/v2/pair/{nameplate}/response"), &[], b"")?).map_err(|e| e.to_string())
    }
    pub fn post_confirm(&self, nameplate: &str, owner: &str, mac: &str) -> Res<()> {
        let body = serde_json::json!({ "mac": mac }).to_string();
        self.send("PUT", &format!("/v2/pair/{nameplate}/confirm"), &[("x-evd-pair-owner".into(), owner.into())], body.as_bytes()).map(|_| ())
    }
    pub fn get_confirm(&self, nameplate: &str) -> Res<String> {
        let v: serde_json::Value = serde_json::from_slice(&self.send("GET", &format!("/v2/pair/{nameplate}/confirm"), &[], b"")?).map_err(|e| e.to_string())?;
        Ok(v["mac"].as_str().unwrap_or_default().to_string())
    }
    pub fn post_grant(&self, d: &Drive, nameplate: &str, g: &PairGrant) -> Res<()> {
        self.signed(d, "PUT", &format!("/v2/pair/{nameplate}/grant"), &serde_json::to_vec(g).unwrap()).map(|_| ())
    }
    pub fn get_grant(&self, nameplate: &str) -> Res<PairGrant> {
        serde_json::from_slice(&self.send("GET", &format!("/v2/pair/{nameplate}/grant"), &[], b"")?).map_err(|e| e.to_string())
    }
    /// The new device cancels its slot (after a failed confirmation).
    pub fn burn(&self, nameplate: &str, owner: &str) -> Res<()> {
        self.send("DELETE", &format!("/v2/pair/{nameplate}"), &[("x-evd-pair-owner".into(), owner.into())], b"").map(|_| ())
    }

    // ---- sync ----

    /// Uploads queued blobs, then local changes, then pulls everything new.
    pub fn sync(&self, d: &mut Drive) -> Res<SyncReport> {
        let aid = d.account_id();
        let mut rep = SyncReport::default();
        for id in d.pending_blob_ids() {
            let Some(data) = d.pending_blob(&id).cloned() else { continue };
            self.signed(d, "PUT", &format!("/v1/accounts/{aid}/blobs/{id}"), &data)?;
            d.ack_blob(&id);
            rep.blobs_uploaded += 1;
        }
        if let Some(u) = d.prepare_update().map_err(|e| e.to_string())? {
            self.signed(d, "POST", &format!("/v1/accounts/{aid}/updates"), &u)?;
            d.ack_update();
            rep.updates_sent += 1;
        }
        while let Some(u) = d.prepare_sheet_update().map_err(|e| e.to_string())? {
            self.signed(d, "POST", &format!("/v1/accounts/{aid}/updates"), &u)?;
            d.ack_sheet_update();
            rep.updates_sent += 1;
        }
        for _ in 0..self.max_pages {
            let path = format!("/v1/accounts/{aid}/updates?after={}", d.cursor);
            let j: serde_json::Value = serde_json::from_slice(&self.signed(d, "GET", &path, b"")?).map_err(|_| bad_reply())?;
            let items = j["updates"].as_array().ok_or_else(bad_reply)?;
            if items.is_empty() {
                return Ok(rep);
            }
            let next = j["next"].as_u64().filter(|n| *n > d.cursor).ok_or_else(|| "the node did not move the sync position forward".to_string())?;
            for it in items {
                let ct = base64::engine::general_purpose::STANDARD.decode(it["data"].as_str().ok_or_else(bad_reply)?).map_err(|_| bad_reply())?;
                d.apply_update(&ct).map_err(|e| e.to_string())?;
                rep.updates_applied += 1;
            }
            d.cursor = next;
        }
        Err(format!("the node kept sending updates after {} pages; stopped (run sync again to continue)", self.max_pages))
    }

    pub fn get_blob(&self, d: &Drive, id: &str) -> Res<Vec<u8>> {
        self.signed(d, "GET", &format!("/v1/accounts/{}/blobs/{id}", d.account_id()), b"")
    }

    pub fn download_file(&self, d: &Drive, node_id: &str) -> Res<Vec<u8>> {
        self.download_file_max(d, node_id, usize::MAX).map_err(|e| e.to_string())
    }

    /// Like `download_file`, but refuses before fetching any chunk if the manifest itself says the file is
    /// bigger than `max` bytes, and stops as soon as the bytes fetched pass `max` (the size in the folder tree
    /// is only a claim made by a device).
    pub fn download_file_max(&self, d: &Drive, node_id: &str, max: usize) -> Result<Vec<u8>, DownloadError> {
        use DownloadError::{Local, Node};
        let e = d.get(node_id).map_err(|e| Local(e.to_string()))?;
        let manifest = self.get_blob(d, &e.manifest).map_err(Node)?;
        let r = FileReader::open(d.read_key(), &e.manifest, &manifest).map_err(|_| Local(DAMAGED.into()))?;
        if r.manifest.size > max as u64 {
            return Err(Local(format!("the file is {} bytes, over the limit of {max} bytes", r.manifest.size)));
        }
        let mut out = Vec::with_capacity((r.manifest.size as usize).min(max).min(64 << 20));
        for (i, id) in r.manifest.chunks.iter().enumerate() {
            let chunk = self.get_blob(d, id).map_err(Node)?;
            out.extend(r.decrypt_chunk(i, &chunk).map_err(|_| Local(DAMAGED.into()))?);
            if out.len() > max {
                return Err(Local(format!("the file is larger than the limit of {max} bytes; download stopped")));
            }
        }
        Ok(out)
    }
}
