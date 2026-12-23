use evolve_drive_node::store::{totp_off, valid_rid, Roots, SlotFile, ROOT_SLOT_TTL};
use evolve_drive_node::{spawn, Config};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn usage() -> ! {
    eprintln!(
        "evolve-drive-node [--dir DIR] [--bind ADDR] [--allow-public] [--app WEBDIR] [--quota-mb N] [--max-accounts N]\n\
         \x20                 [--setup-code CODE] [--origin URL]... [--roots] [--totp]\n\
         evolve-drive-node roots list [--dir DIR]\n\
         evolve-drive-node roots remove RID [--dir DIR]\n\
         evolve-drive-node totp off ACCOUNT [--dir DIR]\n\
         Defaults: --dir ./node-data --bind 127.0.0.1:8787 --max-accounts 1.\n\
         Creating an account needs the setup code: generated on first start into DIR/setup-code and printed\n\
         in the log, or set with --setup-code or EVD_SETUP_CODE (at least 12 characters, not a repeated pattern; random is best). --origin (or EVD_ORIGINS, comma separated) lets\n\
         a web page on another site call this node (repeat it; e.g. --origin https://www.evolvetech.dev);\n\
         by default only the node's own pages can.\n\
         A non-loopback address needs --allow-public; put it behind HTTPS first (browsers need it for\n\
         encryption outside localhost).\n\
         --roots serves the Evolve account root record slots (/v1/roots/...); off by default.\n\
         `roots list` shows the slots in DIR, `roots remove RID` erases one (a slot whose token is lost);\n\
         both work while the node runs. Run them as the node's user: `roots remove` takes the lock file the\n\
         node makes at its first claim and never makes one.\n\
         --totp checks authenticator codes: an account that turns codes on in the web app then needs a code\n\
         (or a recovery code) on each new device and after Log out; off by default. `totp off ACCOUNT`\n\
         turns an account's codes off when its phone and every recovery code are lost (works while the node\n\
         runs; run it as the node's user)."
    );
    std::process::exit(2)
}

/// Reads DIR/setup-code or makes a new random one (0600 where supported).
fn stored_setup_code(dir: &std::path::Path) -> std::io::Result<String> {
    let path = dir.join("setup-code");
    if let Ok(c) = std::fs::read_to_string(&path) {
        if c.trim().len() >= 12 {
            return Ok(c.trim().to_string());
        }
    }
    evolve_drive_node::store::private_dir(dir)?;
    let code = evolve_drive_core::crypto::group(&evolve_drive_core::crypto::base32(&evolve_drive_core::crypto::random::<10>()), 4);
    let mut f = std::fs::OpenOptions::new();
    f.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut f, 0o600);
    std::io::Write::write_all(&mut f.open(&path)?, format!("{code}\n").as_bytes())?;
    Ok(code)
}

/// `totp off ACCOUNT`: the operator turns an account's authenticator codes off (phone and every recovery code lost). Exits.
fn totp_command(args: &[String]) -> ! {
    let mut dir = PathBuf::from("node-data");
    let mut rest = vec![];
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--dir" => dir = it.next().unwrap_or_else(|| usage()).into(),
            _ => rest.push(a.as_str()),
        }
    }
    let ["off", account] = rest.as_slice() else { usage() };
    match totp_off(&dir, account) {
        Ok(true) => {
            println!("authenticator codes are off for account {account}; its devices no longer need a code (turn them on again in the web app)");
            std::process::exit(0)
        }
        Ok(false) => {
            eprintln!("account {account} has no authenticator codes in {}", dir.display());
            std::process::exit(1)
        }
        Err(e) => {
            eprintln!("cannot turn codes off for account {account}: {e}");
            std::process::exit(1)
        }
    }
}

/// `roots list` and `roots remove RID`: the operator's view of the root slots in the data folder. Exits.
fn roots_command(args: &[String]) -> ! {
    let mut dir = PathBuf::from("node-data");
    let mut rest = vec![];
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--dir" => dir = it.next().unwrap_or_else(|| usage()).into(),
            _ => rest.push(a.as_str()),
        }
    }
    let roots = Roots::new(&dir);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    match rest.as_slice() {
        ["list"] => {
            let all = roots.list().unwrap_or_else(|e| {
                eprintln!("cannot list {}: {e}", dir.join("roots").display());
                std::process::exit(1)
            });
            if all.is_empty() {
                println!("no root slots in {}", dir.join("roots").display());
            }
            for (rid, f) in all {
                let s = match f {
                    SlotFile::Slot(s) => s,
                    SlotFile::Damaged => {
                        println!("{rid}  not a slot (remove it with: roots remove {rid})");
                        continue;
                    }
                    SlotFile::Unreadable(e) => {
                        println!("{rid}  cannot be read: {e}");
                        continue;
                    }
                };
                let age = now.saturating_sub(s.claimed);
                let state = match &s.envelope {
                    Some(e) => format!("version {}, {} bytes", s.version, e.len()),
                    None if s.freed(now) => "empty, freed (no PUT within an hour); erased at the next claim".to_string(),
                    None => format!("empty, freed in {} s unless a PUT comes", ROOT_SLOT_TTL.saturating_sub(age)),
                };
                println!("{rid}  owner {}  claimed {} ({age} s ago)  {state}", s.owner, s.claimed);
            }
            std::process::exit(0)
        }
        ["remove", rid] if valid_rid(rid) => match roots.remove(rid) {
            Ok(true) => {
                println!("removed root slot {rid}");
                std::process::exit(0)
            }
            Ok(false) => {
                eprintln!("no root slot {rid} in {}", dir.join("roots").display());
                std::process::exit(1)
            }
            Err(e) => {
                eprintln!("cannot remove root slot {rid}: {e}");
                std::process::exit(1)
            }
        },
        _ => usage(),
    }
}

fn main() {
    let all: Vec<String> = std::env::args().skip(1).collect();
    if all.first().map(String::as_str) == Some("roots") {
        roots_command(all.get(1..).unwrap_or_default());
    }
    if all.first().map(String::as_str) == Some("totp") {
        totp_command(all.get(1..).unwrap_or_default());
    }
    let mut cfg = Config::new(PathBuf::from("node-data"));
    let mut bind: SocketAddr = "127.0.0.1:8787".parse().unwrap();
    let mut allow_public = false;
    let mut code = std::env::var("EVD_SETUP_CODE").ok().filter(|c| !c.trim().is_empty());
    // EVD_ORIGINS: comma separated, the same as repeating --origin (handy in containers)
    for o in std::env::var("EVD_ORIGINS").unwrap_or_default().split(',').map(str::trim).filter(|o| !o.is_empty()) {
        cfg.origins.push(o.trim_end_matches('/').to_string());
    }
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut val = || args.next().unwrap_or_else(|| usage());
        match a.as_str() {
            "--dir" => cfg.dir = val().into(),
            "--bind" => bind = val().parse().unwrap_or_else(|_| usage()),
            "--allow-public" => allow_public = true,
            "--app" => cfg.web_dir = Some(val().into()),
            "--quota-mb" => cfg.quota_bytes = val().parse::<u64>().unwrap_or_else(|_| usage()) << 20,
            "--max-accounts" => cfg.max_accounts = val().parse().unwrap_or_else(|_| usage()),
            "--setup-code" => code = Some(val()),
            "--origin" => cfg.origins.push(val().trim_end_matches('/').to_string()),
            "--roots" => cfg.roots = true,
            "--totp" => cfg.totp = true,
            _ => usage(),
        }
    }
    if !bind.ip().is_loopback() && !allow_public {
        eprintln!("refusing to bind {bind}: not a loopback address (use --allow-public behind HTTPS)");
        std::process::exit(2);
    }
    // The web app is served as static files: it must never be able to reach the data folder (it holds the setup code).
    if let Some(app) = &cfg.web_dir {
        let _ = evolve_drive_node::store::private_dir(&cfg.dir);
        let (a, d) = (app.canonicalize(), cfg.dir.canonicalize());
        match (a, d) {
            (Ok(a), Ok(d)) if a.starts_with(&d) || d.starts_with(&a) => {
                eprintln!("refusing to start: --app {} and --dir {} contain one another, so the node would serve its own data folder", a.display(), d.display());
                std::process::exit(2);
            }
            (Err(e), _) => {
                eprintln!("cannot use --app {}: {e}", app.display());
                std::process::exit(2);
            }
            _ => {}
        }
    }
    let code = match code {
        Some(c) => c,
        None => stored_setup_code(&cfg.dir).unwrap_or_else(|e| {
            eprintln!("cannot write the setup code in {}: {e}", cfg.dir.display());
            std::process::exit(1)
        }),
    };
    cfg.setup_code = Some(code.clone());
    let dir = cfg.dir.clone();
    let node = spawn(cfg, bind).unwrap_or_else(|e| {
        eprintln!("cannot start: {e}");
        std::process::exit(1)
    });
    println!("evolve-drive-node listening on {}", node.url());
    println!("setup code (asked once, when you create your drive): {code}");
    println!("  (generated codes are also kept in {}/setup-code)", dir.display());
    loop {
        std::thread::park();
    }
}
