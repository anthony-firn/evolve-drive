//! Blocking HTTP client for the node, used by tests and native tools. The browser app does the
//! same calls with `fetch` (web/app.js).

use base64::Engine as _;
use evolve_drive_core::keys::Sealed;
use evolve_drive_core::{Drive, FileReader, PairGrant, PairRequest, PairResponse, Registration};
use std::io::Read;
use std::time::{SystemTime, UNIX_EPOCH};

pub type Res<T> = Result<T, String>;

pub struct Client {
    base: String,
    agent: ureq::Agent,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub blobs_uploaded: usize,
    pub updates_sent: usize,
    pub updates_applied: usize,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

impl Client {
    pub fn new(base: &str) -> Client {
        Client { base: base.trim_end_matches('/').to_string(), agent: ureq::AgentBuilder::new().timeout(std::time::Duration::from_secs(30)).build() }
    }

    fn send(&self, method: &str, path: &str, headers: &[(String, String)], body: &[u8]) -> Res<Vec<u8>> {
        let mut req = self.agent.request(method, &format!("{}{}", self.base, path));
        for (k, v) in headers {
            req = req.set(k, v);
        }
        match req.send_bytes(body) {
            Ok(r) => {
                let mut v = Vec::new();
                r.into_reader().take(8 << 20).read_to_end(&mut v).map_err(|e| e.to_string())?;
                Ok(v)
            }
            Err(ureq::Error::Status(code, r)) => Err(format!("{code}: {}", r.into_string().unwrap_or_default())),
            Err(e) => Err(e.to_string()),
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

    pub fn register_recovered_device(&self, account_id: &str, recovery_token: &str, device_pub: &str, cert: &str) -> Res<()> {
        let body = serde_json::json!({ "device_pub": device_pub, "cert": cert }).to_string();
        self.send("POST", &format!("/v1/accounts/{account_id}/devices"), &[("x-evd-recovery".into(), recovery_token.into())], body.as_bytes()).map(|_| ())
    }

    pub fn devices(&self, d: &Drive) -> Res<Vec<String>> {
        let v = self.signed(d, "GET", &format!("/v1/accounts/{}/devices", d.account_id()), b"")?;
        let j: serde_json::Value = serde_json::from_slice(&v).map_err(|e| e.to_string())?;
        Ok(j["devices"].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect())
    }

    pub fn revoke_device(&self, d: &Drive, device_pub: &str) -> Res<()> {
        self.signed(d, "DELETE", &format!("/v1/accounts/{}/devices/{device_pub}", d.account_id()), b"").map(|_| ())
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
            let data = d.pending_blob(&id).unwrap().clone();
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
        loop {
            let path = format!("/v1/accounts/{aid}/updates?after={}", d.cursor);
            let j: serde_json::Value = serde_json::from_slice(&self.signed(d, "GET", &path, b"")?).map_err(|e| e.to_string())?;
            let items = j["updates"].as_array().unwrap();
            if items.is_empty() {
                return Ok(rep);
            }
            for it in items {
                let ct = base64::engine::general_purpose::STANDARD.decode(it["data"].as_str().unwrap()).map_err(|e| e.to_string())?;
                d.apply_update(&ct).map_err(|e| e.to_string())?;
                rep.updates_applied += 1;
            }
            d.cursor = j["next"].as_u64().unwrap();
        }
    }

    pub fn get_blob(&self, d: &Drive, id: &str) -> Res<Vec<u8>> {
        self.signed(d, "GET", &format!("/v1/accounts/{}/blobs/{id}", d.account_id()), b"")
    }

    pub fn download_file(&self, d: &Drive, node_id: &str) -> Res<Vec<u8>> {
        let e = d.get(node_id).map_err(|e| e.to_string())?;
        let r = FileReader::open(d.read_key(), &e.manifest, &self.get_blob(d, &e.manifest)?).map_err(|e| e.to_string())?;
        let mut out = Vec::with_capacity(e.size as usize);
        for (i, id) in r.manifest.chunks.iter().enumerate() {
            out.extend(r.decrypt_chunk(i, &self.get_blob(d, id)?).map_err(|e| e.to_string())?);
        }
        Ok(out)
    }
}
