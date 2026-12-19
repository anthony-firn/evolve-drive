use evolve_drive_node::{spawn, Config};
use std::net::SocketAddr;
use std::path::PathBuf;

fn usage() -> ! {
    eprintln!(
        "evolve-drive-node [--dir DIR] [--bind ADDR] [--allow-public] [--app WEBDIR] [--quota-mb N] [--max-accounts N]\n\
         \x20                 [--setup-code CODE] [--origin URL]...\n\
         Defaults: --dir ./node-data --bind 127.0.0.1:8787 --max-accounts 1.\n\
         Creating an account needs the setup code: generated on first start into DIR/setup-code and printed\n\
         in the log, or set with --setup-code or EVD_SETUP_CODE (at least 12 characters, not a repeated pattern; random is best). --origin (or EVD_ORIGINS, comma separated) lets\n\
         a web page on another site call this node (repeat it; e.g. --origin https://www.evolvetech.dev);\n\
         by default only the node's own pages can.\n\
         A non-loopback address needs --allow-public; put it behind HTTPS first (browsers need it for\n\
         encryption outside localhost)."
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

fn main() {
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
