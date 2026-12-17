//! Pairing this program as a new device. The new device makes the code; an existing device approves it in
//! the web app ("Add a device"). This is the same exchange as the browser's "Add this device with a code".

use evolve_drive_core::{Drive, NewDevice};
use evolve_drive_node::client::Client;
use std::time::{Duration, Instant};

fn gone(e: &str) -> bool {
    e.starts_with("410")
}
fn missing(e: &str) -> bool {
    e.starts_with("404")
}

/// Polls `get` until it returns something. `Ok(None)` is not used: errors end the attempt.
fn wait<T>(deadline: Instant, poll: Duration, mut get: impl FnMut() -> Result<T, String>) -> Result<T, String> {
    loop {
        match get() {
            Ok(v) => return Ok(v),
            Err(e) if gone(&e) => return Err("pairing was cancelled or failed on the other device. Start again.".into()),
            Err(e) if missing(&e) => {}
            Err(e) => return Err(e),
        }
        if Instant::now() > deadline {
            return Err("the code expired before it was approved. Start again.".into());
        }
        std::thread::sleep(poll);
    }
}

/// Registers a pairing slot, calls `show_code` with the code, waits for approval, and returns the new device's drive.
pub fn pair_new_device(c: &Client, timeout: Duration, poll: Duration, show_code: impl FnOnce(&str)) -> Result<Drive, String> {
    let mut nd = NewDevice::begin();
    for tries in 0.. {
        match c.post_pair_request(&nd.nameplate(), &nd.owner_token(), &nd.request()) {
            Ok(()) => break,
            Err(e) if e.starts_with("409") && tries < 5 => nd = NewDevice::begin(), // slot taken: pick another code
            Err(e) => return Err(format!("cannot reach the node to start pairing: {e}")),
        }
    }
    let np = nd.nameplate();
    show_code(&nd.code());
    let deadline = Instant::now() + timeout;
    let owner = nd.owner_token();
    let burn = |why: String| -> String {
        let _ = c.burn(&np, &owner);
        why
    };
    let resp = wait(deadline, poll, || c.get_pair_response(&np)).map_err(burn)?;
    let mac = nd.confirm(&resp).map_err(|_| burn("the code did not match, or the messages were changed on the way. Nothing was shared. Start again.".into()))?;
    c.post_confirm(&np, &owner, &mac)?;
    let grant = wait(deadline, poll, || c.get_grant(&np)).map_err(burn)?;
    nd.accept(&grant).map_err(|_| burn("the grant could not be verified. Nothing was stored. Start again.".into()))
}
