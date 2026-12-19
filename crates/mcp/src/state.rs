//! The device state on disk: `meta.json` (plain facts), `device.sealed.json` (the device's keys, sealed with
//! Evolve Drive's own format) and `device.secret.json` (the passphrase and Secret Key that open the sealed file).
//!
//! Honest limit: the secret file sits next to the sealed one, so the protection is the file permissions
//! (folder 0700, files 0600), not a passphrase you remember. That is what lets an AI client start the
//! server without asking you anything. Anyone who can read these files can read the whole drive. (On Windows
//! no modes are set; keep the folder inside your own profile.)
//!
//! `drive.cache` is the drive's working state (tree, sheets, changes not yet uploaded, sync position), sealed
//! under a subkey of the drive key, so a write that could not be uploaded survives a restart.

use evolve_drive_core::crypto::{base32, random};
use evolve_drive_core::keys::{KdfParams, Sealed};
use evolve_drive_core::Drive;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Meta {
    pub version: u32,
    pub node: String,
    pub account_id: String,
    pub device_pub: String,
    /// Only kept here: the node lists devices by public key and has no names.
    pub name: String,
    pub paired_at: u64,
}

#[derive(Serialize, Deserialize)]
struct Secret {
    passphrase: String,
    secret_key: String,
}

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// `--state-dir`, else `$EVD_MCP_STATE`, else `$XDG_CONFIG_HOME/evolve-drive-mcp`, else `~/.config/evolve-drive-mcp`.
pub fn default_dir(flag: Option<&str>) -> Result<PathBuf, String> {
    if let Some(f) = flag.filter(|f| !f.is_empty()) {
        return Ok(PathBuf::from(f));
    }
    if let Some(e) = std::env::var_os("EVD_MCP_STATE").filter(|e| !e.is_empty()) {
        return Ok(PathBuf::from(e));
    }
    if let Some(x) = std::env::var_os("XDG_CONFIG_HOME").filter(|e| !e.is_empty()) {
        return Ok(PathBuf::from(x).join("evolve-drive-mcp"));
    }
    if let Some(h) = std::env::var_os("HOME").filter(|e| !e.is_empty()) {
        return Ok(PathBuf::from(h).join(".config").join("evolve-drive-mcp"));
    }
    if let Some(a) = std::env::var_os("APPDATA").filter(|e| !e.is_empty()) {
        return Ok(PathBuf::from(a).join("evolve-drive-mcp"));
    }
    Err("cannot find a place for the device state; pass --state-dir".into())
}

/// Creates the state folder with mode 0700 from the start (no window with the default mode).
/// An existing folder that is open to other users is warned about and tightened.
/// On Windows no file modes are set: keep the folder inside your own profile (see docs/mcp.md).
fn private_dir(dir: &Path) -> std::io::Result<()> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir)?;
    tighten(dir, 0o700);
    Ok(())
}

/// Warns and fixes a folder or file that other users can read or enter. Unix only; does nothing elsewhere.
fn tighten(path: &Path, want: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(m) = fs::metadata(path) {
            let mode = m.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                eprintln!("evolve-drive-mcp: warning: {} had mode {mode:o}, which other users can use; setting {want:o}", path.display());
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(want));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (path, want);
}

/// Checks the state folder and its files on load.
fn check_modes(dir: &Path) {
    tighten(dir, 0o700);
    for f in FILES {
        let p = dir.join(f);
        if p.exists() {
            tighten(&p, 0o600);
        }
    }
}

const FILES: [&str; 5] = ["meta.json", "device.sealed.json", "device.secret.json", DRIVE_CACHE, "last_sync"];
const DRIVE_CACHE: &str = "drive.cache";

/// Writes a file with mode 0600 from the start: a new temporary file with a random name (created exclusively,
/// never through a symlink), then a rename over the target.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.{}.tmp", base32(&random::<8>())));
    let mut o = fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut f = o.open(&tmp)?;
    let r = f.write_all(bytes).and_then(|_| f.sync_all());
    drop(f);
    match r.and_then(|_| fs::rename(&tmp, path)) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::rename(&tmp, tmp.with_extension("failed")); // never delete; this is a leftover of a failed write
            Err(e)
        }
    }
}

/// An exclusive lock on the state folder, held for as long as the value lives (the system drops it when the
/// process ends, however it ends, so there is no stale lock to clean up).
pub struct Lock {
    _file: fs::File,
}

impl Lock {
    pub fn acquire(dir: &Path) -> Result<Lock, String> {
        private_dir(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        let mut o = fs::OpenOptions::new();
        o.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        let f = o.open(dir.join("lock")).map_err(|e| format!("cannot open the lock file in {}: {e}", dir.display()))?;
        match f.try_lock() {
            Ok(()) => Ok(Lock { _file: f }),
            Err(fs::TryLockError::WouldBlock) => Err(format!("another evolve-drive-mcp is already using {} (a server, or a pair/unpair run). Stop it first, or use a different --state-dir.", dir.display())),
            Err(fs::TryLockError::Error(e)) => Err(format!("cannot lock {}: {e}", dir.display())),
        }
    }
}

pub fn exists(dir: &Path) -> bool {
    dir.join("meta.json").exists()
}

/// Stores a freshly paired device. Refuses to overwrite an existing pairing (unpair first).
pub fn save(dir: &Path, node: &str, name: &str, d: &Drive, kdf: KdfParams) -> Result<Meta, String> {
    if exists(dir) {
        return Err(format!("{} already holds a paired device. Run `evolve-drive-mcp unpair` first (it moves the old state aside).", dir.display()));
    }
    private_dir(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let passphrase = base32(&random::<20>());
    let sealed = d.seal_state(&passphrase, kdf).map_err(|e| e.to_string())?;
    let meta = Meta { version: 1, node: node.trim_end_matches('/').to_string(), account_id: d.account_id(), device_pub: d.device_pub(), name: name.to_string(), paired_at: now_secs() };
    let w = |f: &str, v: Vec<u8>| write_private(&dir.join(f), &v).map_err(|e| format!("cannot write {f}: {e}"));
    w("device.sealed.json", serde_json::to_vec(&sealed).unwrap())?;
    w("device.secret.json", serde_json::to_vec(&Secret { passphrase, secret_key: d.secret_key_display() }).unwrap())?;
    w("meta.json", serde_json::to_vec_pretty(&meta).unwrap())?; // last: its presence means "paired"
    Ok(meta)
}

pub fn load(dir: &Path) -> Result<(Meta, Drive), String> {
    check_modes(dir);
    let read = |f: &str| fs::read(dir.join(f)).map_err(|_| format!("no paired device in {}. Run `evolve-drive-mcp pair <node-url>` first.", dir.display()));
    let meta: Meta = serde_json::from_slice(&read("meta.json")?).map_err(|e| format!("meta.json is damaged: {e}"))?;
    let sealed: Sealed = serde_json::from_slice(&read("device.sealed.json")?).map_err(|e| format!("device.sealed.json is damaged: {e}"))?;
    let secret: Secret = serde_json::from_slice(&read("device.secret.json")?).map_err(|e| format!("device.secret.json is damaged: {e}"))?;
    let drive = Drive::unlock(&sealed, &secret.passphrase, &secret.secret_key).map_err(|e| format!("cannot open the device state: {e}"))?;
    if drive.account_id() != meta.account_id || drive.device_pub() != meta.device_pub {
        return Err("the device state files do not belong together".into());
    }
    Ok((meta, drive))
}

/// Like `load`, then restores the saved working state (tree, sheets, unsent changes, sync position) if there is
/// one. A cache that cannot be opened is moved aside with a warning and the drive starts from the node.
pub fn load_cached(dir: &Path) -> Result<(Meta, Drive), String> {
    let (meta, mut drive) = load(dir)?;
    let p = dir.join(DRIVE_CACHE);
    if let Ok(bytes) = fs::read(&p) {
        if let Err(e) = drive.restore_cache(&bytes) {
            let aside = dir.join(format!("{DRIVE_CACHE}.unreadable-{}", now_secs()));
            eprintln!("evolve-drive-mcp: warning: cannot use the saved drive state ({e}); moved it to {} and starting from the node", aside.display());
            let _ = fs::rename(&p, aside);
        }
    }
    Ok((meta, drive))
}

/// Saves the working state after a local write and after a sync (atomic, mode 0600, sealed under the drive key).
pub fn save_cache(dir: &Path, d: &Drive) -> Result<(), String> {
    let bytes = d.export_cache().map_err(|e| e.to_string())?;
    write_private(&dir.join(DRIVE_CACHE), &bytes).map_err(|e| format!("cannot save the drive state: {e}"))
}

pub fn mark_synced(dir: &Path) {
    let _ = write_private(&dir.join("last_sync"), now_secs().to_string().as_bytes());
}

pub fn last_sync(dir: &Path) -> Option<u64> {
    fs::read_to_string(dir.join("last_sync")).ok()?.trim().parse().ok()
}

/// Moves the state into `<dir>/unpaired-<unix time>-HOLDS-FULL-ACCOUNT-CREDENTIALS-DELETE-ME/` (never deletes). The
/// files still open the whole drive and can register a device again, and the name says so. Returns the new folder.
pub fn move_aside(dir: &Path) -> Result<PathBuf, String> {
    let aside = dir.join(format!("unpaired-{}-HOLDS-FULL-ACCOUNT-CREDENTIALS-DELETE-ME", now_secs()));
    private_dir(&aside).map_err(|e| e.to_string())?;
    for f in FILES {
        let from = dir.join(f);
        if from.exists() {
            fs::rename(&from, aside.join(f)).map_err(|e| format!("cannot move {f}: {e}"))?;
        }
    }
    Ok(aside)
}

/// Short, readable form of a long hex id.
pub fn short(id: &str) -> String {
    if id.len() > 16 { format!("{}...{}", &id[..8], &id[id.len() - 4..]) } else { id.to_string() }
}

pub fn hostname() -> String {
    for v in ["HOSTNAME", "COMPUTERNAME", "HOST"] {
        if let Ok(h) = std::env::var(v) {
            if !h.trim().is_empty() {
                return h.trim().to_string();
            }
        }
    }
    fs::read_to_string("/etc/hostname").map(|s| s.trim().to_string()).ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "this computer".into())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(p: &Path) -> u32 {
        fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    fn drive() -> Drive {
        Drive::create_account("a long passphrase", KdfParams::FAST).unwrap().0
    }

    #[test]
    fn state_folder_is_private_from_the_start_and_loosened_modes_are_tightened_on_load() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("a").join("b").join("state");
        let d = drive();
        save(&dir, "http://127.0.0.1:1", "test", &d, KdfParams::FAST).unwrap();
        assert_eq!(mode(&dir), 0o700);
        let names: Vec<String> = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        assert!(names.iter().all(|n| !n.ends_with(".tmp")), "no temporary file is left: {names:?}");
        save_cache(&dir, &d).unwrap();
        for f in ["meta.json", "device.sealed.json", "device.secret.json", "drive.cache"] {
            assert_eq!(mode(&dir.join(f)), 0o600, "{f}");
        }
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(dir.join("device.secret.json"), fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(dir.join("drive.cache"), fs::Permissions::from_mode(0o666)).unwrap();
        load_cached(&dir).unwrap();
        assert_eq!((mode(&dir), mode(&dir.join("device.secret.json")), mode(&dir.join("drive.cache"))), (0o700, 0o600, 0o600));
    }

    #[test]
    fn temp_files_are_unique_and_never_follow_a_symlink() {
        let t = tempfile::tempdir().unwrap();
        let target = t.path().join("victim");
        fs::write(&target, "keep").unwrap();
        // The old fixed temp name, planted as a symlink, is not touched.
        std::os::unix::fs::symlink(&target, t.path().join("f.tmp")).unwrap();
        write_private(&t.path().join("f"), b"new").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
        assert_eq!(fs::read(t.path().join("f")).unwrap(), b"new");
        assert_eq!(mode(&t.path().join("f")), 0o600);
    }

    #[test]
    fn the_state_folder_lock_is_exclusive() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("s");
        let first = Lock::acquire(&dir).unwrap();
        let e = Lock::acquire(&dir).err().unwrap();
        assert!(e.contains("already using"), "{e}");
        drop(first);
        assert!(Lock::acquire(&dir).is_ok(), "released when the holder goes");
    }

    #[test]
    fn an_unreadable_cache_is_moved_aside_not_deleted() {
        let t = tempfile::tempdir().unwrap();
        let d = drive();
        save(t.path(), "http://127.0.0.1:1", "test", &d, KdfParams::FAST).unwrap();
        fs::write(t.path().join("drive.cache"), b"garbage").unwrap();
        let (_, d2) = load_cached(t.path()).unwrap();
        assert_eq!(d2.cursor, 0);
        assert!(!t.path().join("drive.cache").exists());
        assert_eq!(fs::read_dir(t.path()).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("drive.cache.unreadable-")).count(), 1);
    }
}
