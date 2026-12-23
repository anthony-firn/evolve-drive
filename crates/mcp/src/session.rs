//! The running server's state: the unlocked device, the node client and the safety policy.

use crate::paths::{self, Scope};
use crate::state::{self, Lock};
use evolve_drive_core::Drive;
use evolve_drive_node::client::{status_of, Client};
use std::path::PathBuf;

/// What the model is told when a call to the node failed. The error text can come from the node (an error body, a
/// reply this program could not use), and the model would read it as this program's own words: so the model gets the
/// HTTP status and a fixed message, and the full text goes to this program's log (stderr).
pub fn node_error(what: &str, err: &str) -> String {
    eprintln!("evolve-drive-mcp: {what}: {err}");
    let why = match status_of(err) {
        Some(401) if err.contains("code required") => "the node asks this device for a code from your authenticator app: run `evolve-drive-mcp code` in a terminal, or choose \"Let in\" beside this device on the web app's Devices screen".to_string(),
        Some(403) => "the node answered with HTTP status 403 (it does not accept this device: was it revoked?)".to_string(),
        Some(429) => "the node answered with HTTP status 429 (too many requests: try again in a minute)".to_string(),
        Some(507) => "the node answered with HTTP status 507 (the account's storage on the node is full)".to_string(),
        Some(code) => format!("the node answered with HTTP status {code}"),
        None => "the node could not be reached, or its reply could not be used".to_string(),
    };
    format!("{what}: {why}. The details are in this program's log (stderr).")
}

/// Limits enforced by this program (not by cryptography: the device key can open the whole drive).
#[derive(Clone, Debug, Default)]
pub struct Policy {
    /// No write tool is listed or accepted.
    pub read_only: bool,
    /// The delete tool exists only with this.
    pub allow_delete: bool,
    /// Every tool is confined to this folder (a path from the drive's top level). Checked by `Session::open`:
    /// it must name a folder; exactly "/" means the whole drive.
    pub root: Option<String>,
}

pub struct Session {
    pub drive: Drive,
    pub client: Client,
    pub policy: Policy,
    pub state_dir: Option<PathBuf>,
    /// This device's name for people ("AI assistant (host)"). Written into the encrypted drive, never sent to the node in clear.
    pub label: String,
    /// The `--root` folder's id, fixed the first time the path is found. After that the folder is followed by id,
    /// so renaming it, or another device creating a folder with the same name, cannot change what is confined.
    root_id: Option<String>,
    _lock: Option<Lock>,
}

impl Session {
    /// Locks the state folder (a second server or a pair/unpair run on it gets a clear error), loads the device
    /// and its saved working state.
    pub fn open(dir: &std::path::Path, policy: Policy) -> Result<Session, String> {
        let lock = Lock::acquire(dir)?;
        Session::open_locked(dir, policy, lock)
    }

    pub fn open_locked(dir: &std::path::Path, mut policy: Policy, lock: Lock) -> Result<Session, String> {
        if let Some(r) = policy.root.take() {
            policy.root = paths::parse_root(&r)?;
        }
        let (meta, drive) = state::load_cached(dir)?;
        Ok(Session { drive, client: Client::new(&meta.node)?, policy, state_dir: Some(dir.to_path_buf()), label: meta.name.clone(), root_id: None, _lock: Some(lock) })
    }

    /// Saves the working state (unsent changes, sync position) to the state folder.
    pub fn persist(&self) {
        if let Some(d) = &self.state_dir {
            if let Err(e) = state::save_cache(d, &self.drive) {
                eprintln!("evolve-drive-mcp: warning: {e}");
            }
        }
    }

    /// Uploads local changes and pulls everyone else's, then saves the working state.
    pub fn sync(&mut self) -> Result<(), String> {
        let r = self.client.sync(&mut self.drive);
        // Save after any change (also after a failed attempt: part of it may have gone through).
        if !matches!(&r, Ok(rep) if *rep == Default::default()) {
            self.persist();
        }
        r.map_err(|e| node_error("cannot sync with the node", &e))?;
        if let Some(d) = &self.state_dir {
            state::mark_synced(d);
        }
        Ok(())
    }

    /// Makes sure this device's label is in the drive (it is written once, after pairing; this also covers a device
    /// paired by an older version, or whose label was removed). Best effort: the label is only a hint for people.
    pub fn ensure_label(&mut self) {
        if self.drive.device_labels().get(&self.drive.device_pub()).map(String::as_str) != Some(Drive::clean_label(&self.label).as_str()) {
            if self.drive.set_device_label(&self.label).is_ok() {
                let _ = self.sync();
            }
        }
    }

    /// The folder every path is relative to. The `--root` path is looked up once; after that its id is used.
    pub fn scope(&mut self) -> Result<Scope, String> {
        let Some(r) = self.policy.root.clone() else { return Ok(Scope::default()) };
        if let Some(id) = &self.root_id {
            return match self.drive.get(id) {
                Ok(e) if e.kind == "folder" => Ok(Scope { root: Some(id.clone()) }),
                _ => Err("the --root folder is no longer in the drive (it was deleted or is not a folder any more). Restart the server after fixing --root.".into()),
            };
        }
        let sc = paths::find_root(&self.drive, &r).map_err(|e| format!("the --root folder is not available: {e}"))?;
        self.root_id = sc.root.clone();
        Ok(sc)
    }
}
