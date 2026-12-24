use evolve_drive_core::keys::KdfParams;
use evolve_drive_mcp::session::{Policy, Session};
use evolve_drive_mcp::{pairing, rpc, state};
use evolve_drive_node::client::Client;
use std::path::PathBuf;
use std::time::Duration;

const HELP: &str = "evolve-drive-mcp: lets an AI assistant read and edit your Evolve Drive files and Evolve Grid spreadsheets.

USAGE
  evolve-drive-mcp pair <node-url> [--name NAME]   become a paired device (you approve a code in the web app); the
                                                   node URL is https://, or http:// only to this computer (localhost)
  evolve-drive-mcp status [--check]                show the paired account, node and last sync (--check asks the node)
  evolve-drive-mcp unpair [--local-only]           revoke this device on the node, then move the local state aside
  evolve-drive-mcp code                            type a code from your authenticator app (or a recovery code) when
                                                   your node asks this device for one (codes on, node run with --totp)
  evolve-drive-mcp [serve] [options]               run the MCP server on stdin/stdout (what AI clients start)

SERVE OPTIONS
  --read-only         list no write tools at all
  --root <folder>     confine every tool to this folder, e.g. --root /Reports (enforced by this program only; found once, then
                      followed by id; an empty or dot-only value is an error, only exactly / means the whole drive)
  --allow-delete      also offer the delete tool (off by default)

PAIR OPTIONS
  --older-app         make a code for an approving device with an older app (pairing v2, until 30 June 2027). That
                      pairing hands over your keys without protection against future quantum computers: anyone who
                      records it, the node included, might open your drive later. Only if you cannot update that app

COMMON OPTIONS
  --state-dir <dir>   where the device state lives (default: $EVD_MCP_STATE, else ~/.config/evolve-drive-mcp)
  -h, --help          this text        -V, --version

The drive is end-to-end encrypted: this program holds a device key that can open the WHOLE drive. --read-only and
--root are limits in this program, not in the cryptography. Never printed: keys, passphrases, file contents (to logs).
Docs: docs/mcp.md";

struct Args {
    cmd: String,
    pos: Vec<String>,
    state_dir: Option<String>,
    name: Option<String>,
    root: Option<String>,
    read_only: bool,
    allow_delete: bool,
    check: bool,
    local_only: bool,
    older_app: bool,
    timeout: u64,
}

fn parse() -> Result<Args, String> {
    let mut a = Args { cmd: String::new(), pos: vec![], state_dir: None, name: None, root: None, read_only: false, allow_delete: false, check: false, local_only: false, older_app: false, timeout: 600 };
    let mut it = std::env::args().skip(1);
    while let Some(x) = it.next() {
        let mut val = |f: &str| it.next().ok_or_else(|| format!("{f} needs a value"));
        match x.as_str() {
            "-h" | "--help" => {
                println!("{HELP}");
                std::process::exit(0)
            }
            "-V" | "--version" => {
                println!("evolve-drive-mcp {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0)
            }
            "--state-dir" => a.state_dir = Some(val("--state-dir")?),
            "--name" => a.name = Some(val("--name")?),
            "--root" => a.root = Some(val("--root")?),
            "--read-only" => a.read_only = true,
            "--allow-delete" => a.allow_delete = true,
            "--check" => a.check = true,
            "--local-only" => a.local_only = true,
            "--older-app" => a.older_app = true,
            "--timeout-secs" => a.timeout = val("--timeout-secs")?.parse().map_err(|_| "--timeout-secs needs a number".to_string())?,
            s if s.starts_with("--") => return Err(format!("unknown option {s} (see --help)")),
            s if a.cmd.is_empty() && matches!(s, "pair" | "status" | "unpair" | "code" | "serve") => a.cmd = s.to_string(),
            s => a.pos.push(s.to_string()),
        }
    }
    if a.cmd.is_empty() {
        a.cmd = "serve".into();
    }
    Ok(a)
}

fn when(secs: u64) -> String {
    format!("{} ({} min ago)", evolve_drive_mcp::tools::iso(secs as i64 * 1000), state::now_secs().saturating_sub(secs) / 60)
}

fn pair(a: &Args, dir: &PathBuf) -> Result<(), String> {
    let [node] = a.pos.as_slice() else { return Err("usage: evolve-drive-mcp pair <node-url>   e.g. https://drive.example.org or http://127.0.0.1:8787".into()) };
    let c = Client::new(node)?; // https://, or http:// to this computer only
    let lock = state::Lock::acquire(dir)?; // a second pair, or a running server, on this folder is refused
    if state::exists(dir) {
        return Err(format!("{} already holds a paired device (run `evolve-drive-mcp status`, or `unpair` first)", dir.display()));
    }
    let name = a.name.clone().unwrap_or_else(|| format!("AI assistant ({})", state::hostname()));
    if a.older_app {
        println!("Warning: --older-app makes a code for an approving device with an older app (pairing v2). That pairing hands over your keys without protection against future quantum computers: anyone who records it, the node included, might open your drive later. Update that app instead if you can.\n");
    }
    let d = pairing::pair_new_device(&c, Duration::from_secs(a.timeout), Duration::from_secs(1), a.older_app, |code| {
        if let Some((false, t)) = c.transport() {
            println!("Warning: transport {t}.\n");
        }
        println!("Pairing code:  {code}\n");
        println!("Approve it on a device that is already signed in to your drive:");
        println!("  1. Open the Evolve Drive web app, connected to this node ({node}).");
        println!("  2. Choose \"Add a device\", type the code above, and press Continue.");
        println!("The code works once and expires in 10 minutes. Waiting...");
    })?;
    let meta = state::save(dir, node, &name, &d, KdfParams::DEFAULT)?;
    println!("\nPaired as \"{}\". The node lists devices by key only; the name is kept inside your encrypted drive.", meta.name);
    println!("Device state saved in {} (private to your user). It can open your whole drive: guard it like a password.", dir.display());
    let mut s = Session::open_locked(dir, Policy::default(), lock)?;
    // The node lists devices by key only. The name goes inside the encrypted drive, where the web app's
    // Devices screen reads it.
    let labelled = s.drive.set_device_label(&name).is_ok();
    match s.sync() {
        Ok(()) => {
            if labelled {
                println!("Registered the label \"{}\" in your drive (encrypted; the web app's Devices screen shows it).", meta.name);
            }
            println!("First sync done. Next: add `evolve-drive-mcp` to your AI client (see docs/mcp.md).");
        }
        Err(e) => println!("Paired, but the first sync failed. {e} It will retry when the server runs."),
    }
    Ok(())
}

fn status(a: &Args, dir: &PathBuf) -> Result<(), String> {
    let (m, mut d) = state::load(dir)?;
    if let Ok(bytes) = std::fs::read(dir.join("drive.cache")) {
        let _ = d.restore_cache(&bytes); // read only: an unreadable cache is left for the server to deal with
    }
    println!("State folder : {}", dir.display());
    println!("Account      : {}", state::short(&m.account_id));
    println!("Node         : {}", m.node);
    println!("Device       : {} \"{}\"", state::short(&m.device_pub), m.name);
    match d.device_labels().get(&m.device_pub) {
        Some(l) => println!("Label        : \"{l}\" (registered in your drive; shown in the web app's Devices screen)"),
        None => println!("Label        : not registered yet (it is written at the next sync; expected \"{}\")", m.name),
    }
    println!("Paired       : {}", when(m.paired_at));
    println!("Last sync    : {}", state::last_sync(dir).map(when).unwrap_or_else(|| "never".into()));
    if a.check {
        let c = Client::new(&m.node);
        match c.as_ref().map_err(|e| e.clone()).and_then(|c| c.devices(&d)) {
            Ok(list) if list.contains(&m.device_pub) => println!("Node check   : ok, this device is registered ({} device(s) on the account)", list.len()),
            Ok(_) => println!("Node check   : the node no longer lists this device (revoked). Run `unpair`, then `pair` again."),
            Err(e) => println!("Node check   : failed: {e}"),
        }
        match c.ok().and_then(|c| c.transport()) {
            Some((_, t)) => println!("Transport    : {t}"),
            None if m.node.starts_with("http://") => println!("Transport    : plain http (this computer only)"),
            None => {}
        }
    }
    Ok(())
}

/// `code`: asks for a code on the terminal and sends it, so the node lets this device sync (it answered "code required").
/// Not taken as an argument, so it stays out of the shell's history, and not shown as it is typed (`read_hidden`).
fn code(dir: &PathBuf) -> Result<(), String> {
    let (m, d) = state::load(dir)?;
    let c = Client::new(&m.node)?;
    println!("Your node asks this device for a code. Type the 6-digit code from your authenticator app,");
    println!("or one of your recovery codes if you lost your phone, then press Enter{}:", if cfg!(unix) { " (it is not shown as you type)" } else { "" });
    let line = read_hidden().map_err(|e| format!("cannot read the code: {e}"))?;
    let typed = line.trim();
    if typed.is_empty() {
        return Err("no code typed; nothing was sent".into());
    }
    if !evolve_drive_core::totp::well_formed(typed) {
        return Err("that is not a code: type the 6 digits the app shows, or a recovery code (26 letters and digits). Nothing was sent.".into());
    }
    match c.totp_verify(&d, typed, None) {
        Ok((failed, elsewhere, left)) => {
            println!("The node took the code: this device can sync again.");
            if failed > 0 {
                println!("{failed} failed code attempt(s) since you last signed in.");
            }
            if elsewhere > 0 {
                println!("{elsewhere} wrong code(s) typed on another device or with your Emergency Kit. If that was not you, check Devices in the web app.");
            }
            if !evolve_drive_core::totp::is_code(typed) {
                println!("Recovery code used, {left} left. Set up your new phone now (web app: Devices, Set up a new phone).");
            }
            Ok(())
        }
        Err(e) if e.contains("wrong code") => Err("the node did not take that code (wrong, or used before). Wait for the next code and run this again.".into()),
        Err(e) if e.starts_with("429") && e.contains("wrong codes") => Err("too many wrong codes, so the node waits before it takes another. Try again later.".into()),
        Err(e) if e.starts_with("409") || e.starts_with("404") => Err("this device's node does not ask for codes (codes are off, or it does not run with --totp).".into()),
        Err(e) => Err(evolve_drive_mcp::session::node_error("cannot send the code", &e)),
    }
}

/// One line from standard input, in memory that is wiped, without the terminal showing it: a recovery code is a secret
/// that lasts, unlike a 6-digit code. Echo comes back before this returns, also on an error. From a pipe, or off unix,
/// the line is read as it comes. Standard input's own buffer keeps its copy until later input overwrites it: that buffer
/// is not ours to wipe.
fn read_hidden() -> std::io::Result<evolve_drive_core::zeroize::Zeroizing<String>> {
    use std::io::BufRead;
    #[cfg(unix)]
    let _echo = EchoOff::new();
    let mut line = evolve_drive_core::zeroize::Zeroizing::new(String::with_capacity(256)); // a code is far shorter: no regrowth
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line)
}

/// The terminal's echo off while this lives (standard input only, and only when it is a terminal). Echo comes back when
/// it is dropped (every return, an error included), and also when the process is stopped by Ctrl+C or another signal
/// that ends it (SIGINT, SIGTERM, SIGHUP, SIGQUIT), or panics with `panic = "abort"`, where nothing is dropped.
#[cfg(unix)]
struct EchoOff(Option<[libc::sighandler_t; 4]>);

#[cfg(unix)]
const ENDING_SIGNALS: [libc::c_int; 4] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT];

/// The terminal settings from before `EchoOff`, and whether they are to be put back: set once and read with no lock, so
/// `restore_echo` may run in a signal handler.
#[cfg(unix)]
static SAVED_TERMIOS: std::sync::OnceLock<libc::termios> = std::sync::OnceLock::new();
#[cfg(unix)]
static ECHO_IS_OFF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(unix)]
fn restore_echo() {
    if ECHO_IS_OFF.swap(false, std::sync::atomic::Ordering::SeqCst) {
        if let Some(t) = SAVED_TERMIOS.get() {
            // SAFETY: tcsetattr is async-signal-safe; `t` came from tcgetattr and does not change once set.
            unsafe {
                libc::tcsetattr(0, libc::TCSANOW, t);
            }
        }
    }
}

#[cfg(unix)]
extern "C" fn echo_back_then_end(sig: libc::c_int) {
    restore_echo();
    // SAFETY: signal and raise are async-signal-safe; the signal's default action (ending the process) then runs.
    unsafe {
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
    }
}

#[cfg(unix)]
impl EchoOff {
    fn new() -> EchoOff {
        // SAFETY: isatty, tcgetattr, tcsetattr and signal on file descriptor 0 and this process, with values owned here.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::isatty(0) != 1 || libc::tcgetattr(0, &mut t) != 0 || SAVED_TERMIOS.set(t).is_err() {
                return EchoOff(None); // not a terminal, or already done once in this process: echo stays as it is
            }
            let handler = echo_back_then_end as extern "C" fn(libc::c_int) as libc::sighandler_t;
            let before = ENDING_SIGNALS.map(|s| libc::signal(s, handler));
            let hook = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                restore_echo();
                hook(info)
            }));
            ECHO_IS_OFF.store(true, std::sync::atomic::Ordering::SeqCst); // before the change: a signal in between puts back what was
            t.c_lflag &= !libc::ECHO;
            t.c_lflag |= libc::ECHONL; // the Enter still moves to a new line
            let e = EchoOff(Some(before));
            if libc::tcsetattr(0, libc::TCSANOW, &t) != 0 {
                drop(e); // handlers back; echo was never turned off
                return EchoOff(None);
            }
            e
        }
    }
}

#[cfg(unix)]
impl Drop for EchoOff {
    fn drop(&mut self) {
        restore_echo();
        if let Some(before) = self.0.take() {
            for (s, h) in ENDING_SIGNALS.into_iter().zip(before) {
                if h != libc::SIG_ERR {
                    // SAFETY: puts back the handler that was there before `new`.
                    unsafe {
                        libc::signal(s, h);
                    }
                }
            }
        }
    }
}

fn unpair(a: &Args, dir: &PathBuf) -> Result<(), String> {
    if !state::exists(dir) {
        return Err(format!("no paired device in {}", dir.display()));
    }
    let _lock = state::Lock::acquire(dir)?; // not while a server is using this state
    if !a.local_only {
        match state::load_cached(dir) {
            Ok((m, mut d)) => {
                // Take this device's label out of the drive first (best effort), so the Devices screen does not keep a name for it.
                // Pull first: removing a label that this copy has not seen yet would record nothing.
                let c = Client::new(&m.node);
                if let Ok(c) = &c {
                    if c.sync(&mut d).is_ok() && d.set_device_label("").is_ok() {
                        let _ = c.sync(&mut d);
                    }
                }
                match c.and_then(|c| c.revoke_device(&d, &m.device_pub)) {
                    Ok(()) => println!("Revoked this device on the node: it can no longer sync."),
                    Err(e) => println!("Could not revoke this device on the node ({e}). Continuing with the local part; try again later or see docs/mcp.md."),
                }
            }
            Err(e) => println!("Could not open the saved state to revoke it ({e}). Continuing with the local part."),
        }
    }
    let aside = state::move_aside(dir)?;
    println!("Moved the local device state to {}. Nothing was deleted.", aside.display());
    println!("That folder STILL HOLDS THE FULL ACCOUNT CREDENTIALS: the keys, passphrase and Secret Key that open your whole drive");
    println!("and can register a device on the account again. Delete that folder now (for example: rm -r <that folder>).");
    println!("Note: revoking stops node access, but the account keys this device held cannot be taken back (key rotation is not built yet).");
    Ok(())
}

fn serve(a: &Args, dir: &PathBuf) -> Result<(), String> {
    let policy = Policy { read_only: a.read_only, allow_delete: a.allow_delete && !a.read_only, root: a.root.clone() };
    if a.read_only && a.allow_delete {
        eprintln!("evolve-drive-mcp: --allow-delete ignored because of --read-only");
    }
    let mut s = Session::open(dir, policy)?; // refuses a --root that names no folder (only exactly "/" means everything)
    // Push whatever an earlier run could not upload, catch up, and fix the --root folder by id.
    let synced = s.sync();
    if let Err(e) = &synced {
        eprintln!("evolve-drive-mcp: {e} Changes are kept on this device and retried on the next call.");
    }
    if synced.is_ok() {
        s.ensure_label();
    }
    if let Some((false, t)) = s.client.transport() {
        eprintln!("evolve-drive-mcp: warning: transport {t}");
    }
    if let Err(e) = s.scope() {
        if synced.is_ok() {
            return Err(e);
        }
        eprintln!("evolve-drive-mcp: {e}");
    }
    eprintln!("evolve-drive-mcp {}: serving on stdio (read-only: {}, delete: {}, root: {})", env!("CARGO_PKG_VERSION"), s.policy.read_only, s.policy.allow_delete, s.policy.root.as_deref().unwrap_or("whole drive"));
    rpc::serve(&mut s, std::io::stdin().lock(), std::io::stdout().lock()).map_err(|e| e.to_string())
}

fn main() {
    let r = parse().and_then(|a| {
        let dir = state::default_dir(a.state_dir.as_deref())?;
        match a.cmd.as_str() {
            "pair" => pair(&a, &dir),
            "status" => status(&a, &dir),
            "unpair" => unpair(&a, &dir),
            "code" => code(&dir),
            _ => serve(&a, &dir),
        }
    });
    if let Err(e) = r {
        eprintln!("evolve-drive-mcp: {e}");
        std::process::exit(1);
    }
}
