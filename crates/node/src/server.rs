use crate::store::{valid_id, valid_rid, AccountFile, Added, Claimed, Created, Mark, Replaced, RootPut, Store, TotpFile, Tries, MAX_ROOT_VERSION, ROOT_SLOTS_PER_OWNER, SETUP_OWNER};
use axum::body::Bytes;
use axum::extract::rejection::{BytesRejection, PathRejection};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, State};
use axum::handler::Handler;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, post, put, MethodRouter};
use axum::{Json, Router};
use base64::Engine as _;
use evolve_drive_core::crypto::{normalize_code, random, NONCE_LEN, TAG_LEN};
use evolve_drive_core::keys::{verify_cert, verify_request, KdfParams, RequestAuth, Sealed};
use evolve_drive_core::{pair, totp, PairGrant, PairRequest, PairResponse, Registration};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tower::limit::ConcurrencyLimitLayer;
use tower_http::cors::{AllowOrigin, Any, CorsLayer};
use tower_http::services::ServeDir;
use tower_http::set_header::SetResponseHeaderLayer;
use tower_http::timeout::{RequestBodyTimeoutLayer, TimeoutLayer};
use zeroize::{Zeroize, Zeroizing};

/// The policy the pages run under in production (also what the hosted site sends).
pub const CSP: &str = "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; img-src 'self' blob: data:; connect-src 'self' https: http://localhost:* http://127.0.0.1:*; worker-src 'self'; manifest-src 'self'; font-src 'self'; object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'; require-trusted-types-for 'script'; trusted-types evolve-script-worker";

const MAX_BODY: usize = 2 << 20;
const CLOCK_SKEW_SECS: u64 = 300;
const PAIR_TTL: Duration = Duration::from_secs(600);
const MAX_PAIRS: usize = 1000;
/// Pairing messages are tiny; a grant is the sealed keyring.
const MAX_PAIR_BODY: usize = 8 << 10;
/// A keyring replace carries one sealed keyring (well under 1 KiB) and a version. It is also the route's own body
/// limit, so a larger body is refused without being read whole.
const MAX_KEYRING_BODY: usize = 8 << 10;
/// Response header of `GET /v1/accounts/:aid/keyring`: the stored keyring's version (0 until it is first replaced).
/// The body is the sealed keyring, as before the replace route existed.
pub const KEYRING_VERSION_HEADER: &str = "x-evd-keyring-version";
/// Updates are padded by the client to at least this size.
const MIN_UPDATE: usize = 256;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_CONCURRENT: usize = 64;
/// Per client: requests per minute, and requests being served at once.
const CLIENT_RATE: u32 = 1800;
const CLIENT_INFLIGHT: u32 = 24;
/// Entries the rate limiter remembers; past this, new clients share one bucket.
const LIMITER_MAX: usize = 10_000;
/// Signed writes remembered for replay protection (whole node, and per account).
const SEEN_MAX: usize = 20_000;
const SEEN_MAX_PER_ACCOUNT: u32 = 2_000;
/// A device's last-used time is written to disk at most this often.
const TOUCH_EVERY: u64 = 600;
const SEEN_WINDOW: u64 = 2 * CLOCK_SKEW_SECS;
/// An operator-chosen setup code must have at least this many characters (after removing dashes and spaces).
pub const MIN_SETUP_CODE: usize = 12;
/// A root envelope is at most this many bytes (Evolve account spec 4.2). It is also the PUT route's own body limit, so
/// a larger body is refused without being read whole.
pub const MAX_ROOT_ENVELOPE: usize = 65_536;
/// A claim body is exactly `{"token_sha256":"<64 hex>"}` (83 bytes); the route reads no more than this.
const MAX_CLAIM_BODY: usize = 1024;
/// Seconds since 1970: the node's clock for root slot claim times and their expiry (tests set their own).
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;
/// The authenticator code routes read at most this many bytes (a setup is under 1 KiB).
const TOTP_BODY: usize = 4096;
/// A Kit grant (Emergency Kit sign-in with a code) lasts this many seconds, held in memory only; at most this many at
/// once, and this many for one account.
const GRANT_TTL: u64 = 600;
const MAX_GRANTS: usize = 256;
const GRANTS_PER_ACCOUNT: usize = 4;
/// A device that typed a code this many seconds ago or less may replace or turn off codes without typing another.
const FRESH: u64 = 600;
/// "Remember this device" unticked: the mark lasts this many seconds.
const SHORT_MARK: u64 = 12 * 3600;
const CODE_REQUIRED: &str = "code required";
const WRONG_CODE: &str = "wrong code";
/// Neither six digits nor a recovery code: a typing slip, answered without a try and not counted.
const NOT_A_CODE: &str = "not a code";
/// How often a device needs a new code (`TotpFile::ask`): once, every 30 days, every day.
const ASK: [&str; 3] = ["once", "30d", "1d"];

#[derive(Clone)]
pub struct Config {
    pub dir: PathBuf,
    /// Bytes of blobs plus updates per account.
    pub quota_bytes: u64,
    pub max_accounts: usize,
    /// Optional static web app to serve from the same origin.
    pub web_dir: Option<PathBuf>,
    /// Creating an account needs this code (header `x-evd-setup`). `None` closes registration.
    pub setup_code: Option<String>,
    /// Objects (blobs plus updates) per account.
    pub max_objects: u64,
    /// Web origins allowed to call the node from another site (CORS). Empty: same origin only.
    pub origins: Vec<String>,
    /// A request body that sends nothing for this long is dropped.
    pub body_idle_timeout: Duration,
    /// Serve the root slot routes `/v1/roots/...` (Evolve account spec 4.4). Off: those paths answer as any unknown path.
    pub roots: bool,
    /// The clock root slots are claimed and freed by.
    pub roots_clock: Clock,
    /// Check authenticator codes (`--totp`): serve `/v2/accounts/:aid/totp`, `.../totp/verify` and `.../sessions/end`, and
    /// answer 401 `code required` to a device without a mark on every signed route of an account with codes on. Off: those
    /// paths answer as any unknown path and no check runs.
    pub totp: bool,
    /// The clock codes, lockouts, device marks and Kit grants go by.
    pub totp_clock: Clock,
}

impl Config {
    /// A personal node: one account, registration closed until a setup code is set.
    pub fn new(dir: PathBuf) -> Config {
        Config { dir, quota_bytes: 1 << 30, max_accounts: 1, web_dir: None, setup_code: None, max_objects: 100_000, origins: vec![], body_idle_timeout: Duration::from_secs(10), roots: false, roots_clock: Arc::new(now), totp: false, totp_clock: Arc::new(now) }
    }
}

struct PairSlot {
    created: Instant,
    request: PairRequest,
    /// BLAKE3 of the owner token the new device sent; proves who may confirm or cancel.
    owner: String,
    response: Option<PairResponse>,
    confirm: Option<String>,
    grant: Option<PairGrant>,
    /// A failed or cancelled attempt: the slot answers 410 and accepts nothing more.
    burned: bool,
}

/// Counts events per key in fixed windows. Holds at most `LIMITER_MAX` keys: when full, stale ones are
/// swept (at most once per window) and any further new client shares one overflow bucket.
#[derive(Default)]
struct Limiter(Mutex<LimiterState>);

#[derive(Default)]
struct LimiterState {
    map: HashMap<String, (u64, u32)>,
    swept: u64,
}

impl Limiter {
    fn allow(&self, key: &str, limit: u32) -> bool {
        let win = now() / 60;
        let mut st = self.0.lock().unwrap();
        if st.map.len() >= LIMITER_MAX && st.swept != win {
            st.map.retain(|_, v| v.0 == win);
            st.swept = win;
        }
        let key = if st.map.len() >= LIMITER_MAX && !st.map.contains_key(key) { "overflow" } else { key };
        let e = st.map.entry(key.to_string()).or_insert((win, 0));
        if e.0 != win {
            *e = (win, 0);
        }
        e.1 = e.1.saturating_add(1);
        e.1 <= limit
    }
}

/// Replay protection: signatures seen in the last `SEEN_WINDOW` seconds. O(1) lookup, expiry from the
/// front of a queue, hard caps overall and per account.
#[derive(Default)]
struct Replay {
    seen: HashMap<String, u64>,
    order: VecDeque<(u64, String, String)>,
    per_account: HashMap<String, u32>,
}

impl Replay {
    fn check(&mut self, t: u64, account: &str, sig: &str) -> R<()> {
        while let Some((at, _, _)) = self.order.front() {
            if t.saturating_sub(*at) <= SEEN_WINDOW {
                break;
            }
            let (_, sig, acct) = self.order.pop_front().unwrap();
            self.seen.remove(&sig);
            if let Some(n) = self.per_account.get_mut(&acct) {
                *n -= 1;
                if *n == 0 {
                    self.per_account.remove(&acct);
                }
            }
        }
        if self.seen.contains_key(sig) {
            return bad(409, "replayed request");
        }
        if self.seen.len() >= SEEN_MAX || self.per_account.get(account).copied().unwrap_or(0) >= SEEN_MAX_PER_ACCOUNT {
            return bad(429, "too many writes, slow down");
        }
        self.seen.insert(sig.to_string(), t);
        self.order.push_back((t, sig.to_string(), account.to_string()));
        *self.per_account.entry(account.to_string()).or_default() += 1;
        Ok(())
    }
}

struct App {
    cfg: Config,
    store: Arc<Store>,
    pairs: Mutex<HashMap<String, PairSlot>>,
    limiter: Limiter,
    /// Signatures of write requests seen within the clock-skew window (replay protection).
    seen: Mutex<Replay>,
    /// When each device's last-used time was last written to disk (account/device -> seconds), to write it rarely.
    touched: Mutex<HashMap<String, u64>>,
    /// Requests being served per client (entries exist only while a request is in flight).
    inflight: Mutex<HashMap<String, u32>>,
    /// Kit grants by BLAKE3 of their token (`--totp`).
    grants: Mutex<HashMap<String, Grant>>,
}

/// What an Emergency Kit sign-in may do after its code: one keyring read and one device add, within `GRANT_TTL`, while
/// the account's codes are the ones it was given under (`secret`, the sealed secret). Taken (`held`) before its code is
/// tried, so a code is never spent when no grant can be given.
struct Grant {
    aid: String,
    at: u64,
    read: bool,
    add: bool,
    remember: bool,
    held: bool,
    secret: String,
}

/// A grant's place, held while its code is tried: given back when dropped (a wrong code, an error, the client gone)
/// unless `App::fill` gave the grant.
struct Seat {
    app: Arc<App>,
    id: String,
    token: String,
    kept: bool,
}

impl Drop for Seat {
    fn drop(&mut self) {
        if !self.kept {
            self.app.grants.lock().unwrap().remove(&self.id);
        }
        self.token.zeroize();
    }
}

type S = State<Arc<App>>;
type R<T> = Result<T, ApiError>;

pub struct ApiError(StatusCode, &'static str);
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}
fn bad<T>(c: u16, m: &'static str) -> R<T> {
    Err(ApiError(StatusCode::from_u16(c).unwrap(), m))
}
impl From<std::io::Error> for ApiError {
    fn from(_: std::io::Error) -> Self {
        ApiError(StatusCode::INTERNAL_SERVER_ERROR, "storage error")
    }
}

/// Runs file-system work off the async workers.
async fn blk<T: Send + 'static>(app: &Arc<App>, f: impl FnOnce(&Store) -> T + Send + 'static) -> R<T> {
    let st = app.store.clone();
    tokio::task::spawn_blocking(move || f(&st)).await.map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "storage error"))
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

fn hdr(h: &HeaderMap, name: &str) -> Option<String> {
    h.get(name)?.to_str().ok().map(|s| s.to_string())
}

fn auth_of(h: &HeaderMap) -> R<RequestAuth> {
    let g = |n| hdr(h, n).ok_or(ApiError(StatusCode::UNAUTHORIZED, "missing auth header"));
    Ok(RequestAuth {
        account: g("x-evd-account")?,
        device: g("x-evd-device")?,
        time: g("x-evd-time")?.parse().map_err(|_| ApiError(StatusCode::UNAUTHORIZED, "bad time"))?,
        sig: g("x-evd-sig")?,
    })
}

/// Peers we trust to report the real client in `x-forwarded-for`: a reverse proxy on this machine or
/// on a private network (Caddy next to the node in Docker). A public peer's header is ignored.
fn is_local_proxy(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(a) => a.is_loopback() || a.is_private(),
        std::net::IpAddr::V6(a) => a.is_loopback() || (a.segments()[0] & 0xfe00) == 0xfc00,
    }
}

/// An address as a rate-limit key: IPv4 as is, IPv6 by its /64 (a client owns a whole /64 and could
/// otherwise rotate through addresses for free).
fn ip_key(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(a) => a.to_string(),
        IpAddr::V6(a) => match a.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => {
                let mut o = a.octets();
                o[8..].fill(0);
                format!("{}/64", Ipv6Addr::from(o))
            }
        },
    }
}

/// Who is calling, for rate limits: the peer address, or the proxy-reported one behind a local proxy
/// (the last `x-forwarded-for` entry, which is the one that proxy added). Never trusted from a public peer.
fn client_key(peer: SocketAddr, h: &HeaderMap) -> String {
    if is_local_proxy(peer.ip()) {
        if let Some(ip) = hdr(h, "x-forwarded-for").and_then(|f| f.rsplit(',').next().and_then(|l| l.trim().parse::<IpAddr>().ok())) {
            return ip_key(ip);
        }
    }
    ip_key(peer.ip())
}

fn ct_eq(a: &str, b: &str) -> bool {
    let (x, y) = (blake3::hash(a.as_bytes()), blake3::hash(b.as_bytes()));
    x == y
}

fn pq(uri: &Uri) -> String {
    uri.path_and_query().map(|p| p.as_str().to_string()).unwrap_or_default()
}

fn hex32(s: &str) -> Option<[u8; 32]> {
    hex::decode(s).ok()?.try_into().ok()
}

/// Pairing v2 (a message without `v`) after its end date (`pair::V2_SUNSET_MS`): refused here too, though the
/// devices refuse it themselves.
fn v2_ended(v: Option<u32>) -> R<()> {
    if v.is_none() && !pair::v2_allowed(now() * 1000) {
        return bad(400, pair::V2_ENDED);
    }
    Ok(())
}

/// An optional pairing v3 field (ML-KEM key or ciphertext): absent, or hex of exactly `len` bytes.
fn hex_len_or_none(s: &Option<String>, len: usize) -> bool {
    s.as_deref().is_none_or(|s| hex::decode(s).is_ok_and(|b| b.len() == len))
}

impl App {
    /// Checks timestamp and signature, no registration needed (used for registration itself).
    fn check_signature(&self, h: &HeaderMap, method: &Method, uri: &Uri, body: &[u8]) -> R<RequestAuth> {
        let a = auth_of(h)?;
        if now().abs_diff(a.time) > CLOCK_SKEW_SECS {
            return bad(401, "clock is off by more than 5 minutes");
        }
        verify_request(&a, method.as_str(), &pq(uri), body).map_err(|_| ApiError(StatusCode::UNAUTHORIZED, "bad signature"))?;
        Ok(a)
    }

    /// A registered device of account `aid` signed this request, and (codes on, `--totp`) it has a live mark.
    fn authenticate(&self, aid: &str, h: &HeaderMap, method: &Method, uri: &Uri, body: &[u8]) -> R<RequestAuth> {
        let a = self.signed_by_device(aid, h, method, uri, body)?;
        self.gate(aid, &a.device)?;
        Ok(a)
    }

    /// With `--totp` and codes on for the account: 401 `code required` unless device `dev` has a live mark. A codes file
    /// that cannot be read fails closed (500).
    fn gate(&self, aid: &str, dev: &str) -> R<()> {
        if !self.cfg.totp {
            return Ok(());
        }
        let Some(t) = self.store.totp(aid)? else { return Ok(()) };
        if self.store.mark_of(aid, dev).is_some_and(|m| mark_live(&m, &t, (self.cfg.totp_clock)())) {
            return Ok(());
        }
        bad(401, CODE_REQUIRED)
    }

    /// As `authenticate`, without the code check: only for totp/verify and sessions/end.
    fn signed_by_device(&self, aid: &str, h: &HeaderMap, method: &Method, uri: &Uri, body: &[u8]) -> R<RequestAuth> {
        if !valid_id(aid) {
            return bad(400, "bad account id");
        }
        let a = self.check_signature(h, method, uri, body)?;
        if a.account != aid || !valid_id(&a.device) || self.store.device_cert(aid, &a.device).is_none() {
            return bad(403, "unknown device");
        }
        self.note_use(aid, &a.device);
        Ok(a)
    }

    /// Remembers that a device is in use: at most one small file write per device per `TOUCH_EVERY` seconds.
    fn note_use(&self, aid: &str, dev: &str) {
        let t = now();
        {
            let mut m = self.touched.lock().unwrap();
            if m.len() > 10_000 {
                m.clear();
            }
            let last = m.entry(format!("{aid}/{dev}")).or_insert(0);
            if t.saturating_sub(*last) < TOUCH_EVERY {
                return;
            }
            *last = t;
        }
        // File I/O under the account lock: off the async workers (inline only when there is no runtime).
        let (st, aid, dev) = (self.store.clone(), aid.to_string(), dev.to_string());
        match tokio::runtime::Handle::try_current() {
            Ok(h) => {
                h.spawn_blocking(move || st.touch_seen(&aid, &dev));
            }
            Err(_) => st.touch_seen(&aid, &dev),
        }
    }

    /// Rejects a write whose signature was already used inside the skew window. Keyed on the signature's 64 bytes, not
    /// on the header text: hex decoding accepts either letter case, so one signature can be spelled many ways.
    fn not_replayed(&self, account: &str, sig: &str) -> R<()> {
        let bytes: [u8; 64] = hex::decode(sig).ok().and_then(|v| v.try_into().ok()).ok_or(ApiError(StatusCode::UNAUTHORIZED, "bad signature"))?;
        self.seen.lock().unwrap().check(now(), account, &hex::encode(bytes))
    }

    fn rate(&self, who: &str, kind: &str, limit: u32) -> R<()> {
        if self.limiter.allow(&format!("{kind}/{who}"), limit) { Ok(()) } else { bad(429, "too many requests, slow down") }
    }

    fn recovery_ok(&self, aid: &str, h: &HeaderMap) -> R<AccountFile> {
        if !valid_id(aid) {
            return bad(400, "bad account id");
        }
        let acct = self.store.account(aid).ok_or(ApiError(StatusCode::NOT_FOUND, "no such account"))?;
        let token = hdr(h, "x-evd-recovery").unwrap_or_default();
        let hash = hex::encode(blake3::hash(token.as_bytes()).as_bytes());
        // Constant-time enough: compare equal-length hex of hashes of the same input size.
        if hash.len() != acct.recovery_hash.len() || hash.bytes().zip(acct.recovery_hash.bytes()).fold(0u8, |a, (x, y)| a | (x ^ y)) != 0 {
            return bad(403, "bad recovery token");
        }
        Ok(acct)
    }

    /// With `--totp` and codes on, a recovery-token route also needs a Kit grant (`x-evd-grant`), whose keyring read
    /// (`read`) or device add it uses up, or for a keyring read a marked device's signature. `Some(remember)` when a grant
    /// was used.
    fn kit_allowed(&self, aid: &str, h: &HeaderMap, m: &Method, uri: &Uri, read: bool) -> R<Option<bool>> {
        let Some(t) = (if self.cfg.totp { self.store.totp(aid)? } else { None }) else { return Ok(None) };
        if let Some(remember) = self.use_grant(aid, h, read, &t.secret) {
            return Ok(Some(remember));
        }
        if read && h.contains_key("x-evd-sig") {
            self.authenticate(aid, h, m, uri, b"")?;
            return Ok(None);
        }
        bad(401, CODE_REQUIRED)
    }

    /// Holds a place for a Kit grant of account `aid` before its code is tried: 429 when `MAX_GRANTS` are held, or
    /// `GRANTS_PER_ACCOUNT` for this account.
    fn seat(self: &Arc<Self>, aid: &str, now: u64) -> R<Seat> {
        let token = hex::encode(random::<32>());
        let id = hex::encode(blake3::hash(token.as_bytes()).as_bytes());
        let mut g = self.grants.lock().unwrap();
        g.retain(|_, x| now.saturating_sub(x.at) < GRANT_TTL && (x.held || x.read || x.add));
        if g.len() >= MAX_GRANTS || g.values().filter(|x| x.aid == aid).count() >= GRANTS_PER_ACCOUNT {
            return bad(429, "too many Emergency Kit sign-ins at once");
        }
        g.insert(id.clone(), Grant { aid: aid.to_string(), at: now, read: false, add: false, remember: false, held: true, secret: String::new() });
        Ok(Seat { app: self.clone(), id, token, kept: false })
    }

    /// The grant in `seat`, now that its code was right: its token, or None if the account's grants were dropped meanwhile.
    fn fill(&self, mut seat: Seat, remember: bool, secret: String) -> Option<String> {
        let mut g = self.grants.lock().unwrap();
        let x = g.get_mut(&seat.id)?;
        (x.read, x.add, x.remember, x.held, x.secret) = (true, true, remember, false, secret);
        seat.kept = true;
        Some(std::mem::take(&mut seat.token))
    }

    /// Drops every Kit grant of account `aid` (a new phone, codes off, "Sign out other devices").
    fn drop_grants(&self, aid: &str) {
        self.grants.lock().unwrap().retain(|_, x| x.aid != aid);
    }

    /// Uses up the keyring read (`read`) or the device add of the live grant for `aid` in `x-evd-grant`, given under the
    /// account's codes now (`secret`).
    fn use_grant(&self, aid: &str, h: &HeaderMap, read: bool, secret: &str) -> Option<bool> {
        let id = hex::encode(blake3::hash(hdr(h, "x-evd-grant")?.as_bytes()).as_bytes());
        let now = (self.cfg.totp_clock)();
        let mut g = self.grants.lock().unwrap();
        let x = g.get_mut(&id).filter(|x| x.aid == aid && !x.held && x.secret == secret && now.saturating_sub(x.at) < GRANT_TTL)?;
        let left = if read { &mut x.read } else { &mut x.add };
        std::mem::replace(left, false).then_some(x.remember)
    }
}

// ---- accounts ----

async fn register(State(app): S, ConnectInfo(peer): ConnectInfo<SocketAddr>, Path(aid): Path<String>, h: HeaderMap, m: Method, uri: Uri, body: Bytes) -> R<Json<serde_json::Value>> {
    app.rate(&client_key(peer, &h), "register", 20)?;
    let Some(code) = &app.cfg.setup_code else { return bad(403, "registration closed") };
    if !ct_eq(&normalize_code(code), &normalize_code(&hdr(&h, "x-evd-setup").unwrap_or_default())) {
        return bad(403, "wrong setup code");
    }
    let reg: Registration = serde_json::from_slice(&body).map_err(|_| ApiError(StatusCode::BAD_REQUEST, "bad registration"))?;
    let a = app.check_signature(&h, &m, &uri, &body)?;
    let (Some(acct_pub), Some(dev_pub)) = (hex32(&reg.account_pub), hex32(&reg.device_pub)) else { return bad(400, "bad keys") };
    if !valid_id(&aid) || aid != reg.account_id || aid != a.account || reg.device_pub != a.device {
        return bad(400, "ids do not match");
    }
    if evolve_drive_core::keys::account_id_for(&acct_pub) != aid {
        return bad(400, "account id is not the hash of the account key");
    }
    if verify_cert(&acct_pub, &dev_pub, &reg.cert).is_err() {
        return bad(400, "bad device certificate");
    }
    if !valid_id(&reg.recovery_hash) {
        return bad(400, "bad registration");
    }
    let file = AccountFile { account_pub: reg.account_pub, sealed_keyring: reg.sealed_keyring, recovery_hash: reg.recovery_hash, keyring_version: 0 };
    let (max, dev, cert) = (app.cfg.max_accounts, reg.device_pub, reg.cert);
    match blk(&app, move |st| st.create_account(&aid, &file, &dev, &cert, max)).await?? {
        Created::Ok => Ok(Json(json!({ "ok": true }))),
        Created::Exists => bad(409, "account exists"),
        Created::Full => bad(403, "registration closed"),
    }
}

async fn get_keyring(State(app): S, Path(aid): Path<String>, h: HeaderMap, m: Method, uri: Uri) -> R<Response> {
    let acct = app.recovery_ok(&aid, &h)?;
    app.kit_allowed(&aid, &h, &m, &uri, true)?;
    Ok(([(HeaderName::from_static(KEYRING_VERSION_HEADER), HeaderValue::from(acct.keyring_version))], Json(acct.sealed_keyring)).into_response())
}

/// Body of `PUT /v1/accounts/:aid/keyring` (core `KeyringUpdate`). Unknown or repeated fields are refused at every level.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyringPut {
    version: u64,
    sealed_keyring: StrictSealed,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictSealed {
    v: u32,
    kdf: StrictKdf,
    salt: String,
    ct: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictKdf {
    m_kib: u32,
    t: u32,
    p: u32,
}

fn lower_hex(s: &str) -> bool {
    !s.is_empty() && s.len() % 2 == 0 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl StrictSealed {
    /// Only the shape `seal_with_passphrase` makes: `Sealed` v1, key derivation settings every client opens
    /// (`KdfParams::check`), a 16-byte salt and a ciphertext at least a nonce and a tag long, all lowercase hex. The
    /// node cannot check that it opens.
    fn checked(self) -> Option<Sealed> {
        let kdf = KdfParams { m_kib: self.kdf.m_kib, t: self.kdf.t, p: self.kdf.p };
        let ok = self.v == 1 && kdf.check().is_ok() && self.salt.len() == 32 && lower_hex(&self.salt) && lower_hex(&self.ct) && self.ct.len() >= 2 * (NONCE_LEN + TAG_LEN);
        ok.then_some(Sealed { v: self.v, kdf, salt: self.salt, ct: self.ct })
    }
}

/// Replaces the sealed keyring (Evolve account spec 4.6), for a passphrase change: a registered device of the account
/// sends the keyring sealed again, with the stored version plus one. Checked in this order: rate, size (the body is
/// read only up to `MAX_KEYRING_BODY`, before any parsing), a registered device's signature, replay, the body's shape;
/// then, under the account lock, that the device is still registered and the version. Any version but the stored one
/// plus one is 409 with the stored version.
async fn put_keyring(State(app): S, ConnectInfo(peer): ConnectInfo<SocketAddr>, Path(aid): Path<String>, h: HeaderMap, m: Method, uri: Uri, body: Result<Bytes, BytesRejection>) -> R<Response> {
    app.rate(&client_key(peer, &h), "keyring-write", 20)?;
    // a body over the route's limit is an error here (taken as a Result so the rate check still comes first)
    let body = match body {
        Ok(b) if b.len() <= MAX_KEYRING_BODY => b,
        Err(e) if e.status() != StatusCode::PAYLOAD_TOO_LARGE => return bad(400, "could not read the body"),
        _ => return bad(413, "too large"),
    };
    let a = app.authenticate(&aid, &h, &m, &uri, &body)?;
    app.not_replayed(&a.account, &a.sig)?;
    let bad_update = || ApiError(StatusCode::BAD_REQUEST, "bad keyring update");
    // serde also reads a struct from a JSON array (fields in order): only objects are taken, at every level
    let objects = |v: serde_json::Value| {
        let sealed = v.as_object().and_then(|o| o.get("sealed_keyring")).and_then(|s| s.as_object());
        sealed.and_then(|s| s.get("kdf")).is_some_and(|k| k.is_object())
    };
    if !serde_json::from_slice(&body).is_ok_and(objects) {
        return Err(bad_update());
    }
    let put: KeyringPut = serde_json::from_slice(&body).map_err(|_| bad_update())?;
    let sealed = put.sealed_keyring.checked().ok_or_else(bad_update)?;
    let (version, dev) = (put.version, a.device);
    match blk(&app, move |st| st.replace_keyring(&aid, &dev, version, &sealed)).await?? {
        Replaced::Ok => Ok(Json(json!({ "ok": true })).into_response()),
        Replaced::Conflict(stored) => Ok((StatusCode::CONFLICT, Json(json!({ "error": "version must be the stored version plus 1", "version": stored }))).into_response()),
        Replaced::UnknownDevice => bad(403, "unknown device"),
        Replaced::NoAccount => bad(404, "no such account"),
    }
}

/// Nothing lives below the keyring route. Without this the app folder (`--app`) would answer there, and a static file
/// server answers some paths with a redirect.
async fn nothing_below() -> ApiError {
    ApiError(StatusCode::NOT_FOUND, "not found")
}

// ---- root slots (Evolve account spec 4.4, only with --roots) ----
// Statuses, bodies and the order of checks are the spec's wire-format table: a request without a valid token (or, for
// a claim, without the setup code or a device signature) learns nothing about the body checks.

/// The `rid` path segment when it is a root record id (a segment that cannot be decoded is not one).
fn rid_of(rid: Result<Path<String>, PathRejection>) -> Option<String> {
    rid.ok().map(|Path(r)| r).filter(|r| valid_rid(r))
}

/// SHA-256 of the 32 bytes `x-evr-token` encodes (not of its hex text). `None` unless there is exactly one such header
/// of exactly 64 lowercase hex characters; the callers treat that exactly like an unknown rid.
fn root_token(h: &HeaderMap) -> Option<[u8; 32]> {
    let mut all = h.get_all("x-evr-token").iter();
    let (Some(v), None) = (all.next(), all.next()) else { return None };
    let text = v.to_str().ok()?;
    if !(text.len() == 64 && lower_hex(text)) {
        return None;
    }
    let bytes: [u8; 32] = hex::decode(text).ok()?.try_into().ok()?;
    Some(Sha256::digest(bytes).into())
}

/// The token hash of a claim body that is exactly `{"token_sha256":"<64 lowercase hex>"}`, byte for byte.
fn claim_hash(body: &[u8]) -> Option<String> {
    let hash = body.strip_prefix(br#"{"token_sha256":""#)?.strip_suffix(br#""}"#)?;
    let hash = std::str::from_utf8(hash).ok()?;
    valid_id(hash).then(|| hash.to_string())
}

fn root_not_found<T>() -> R<T> {
    bad(404, "not found")
}

/// `POST /v1/roots/:rid/claim`. Checked in this order: rate; who claims (a device signature when any device header,
/// `x-evd-account`, `-device`, `-time` or `-sig`, is present, otherwise the setup code, compared as `register` does);
/// the rid and the body; a live slot for the rid; the owner's slot count.
async fn claim_root(State(app): S, ConnectInfo(peer): ConnectInfo<SocketAddr>, rid: Result<Path<String>, PathRejection>, h: HeaderMap, m: Method, uri: Uri, body: Result<Bytes, BytesRejection>) -> R<Json<serde_json::Value>> {
    app.rate(&client_key(peer, &h), "root-write", 20)?;
    let signed = ["x-evd-account", "x-evd-device", "x-evd-time", "x-evd-sig"].iter().any(|n| h.contains_key(*n));
    let owner = if signed {
        let a = auth_of(&h)?;
        // the signature covers the whole body: one the route did not read whole cannot be checked
        let Ok(b) = &body else { return bad(401, "bad signature") };
        let a = app.authenticate(&a.account, &h, &m, &uri, b)?;
        app.not_replayed(&a.account, &a.sig)?;
        a.account
    } else {
        let typed = normalize_code(&hdr(&h, "x-evd-setup").unwrap_or_default());
        if !app.cfg.setup_code.as_ref().is_some_and(|code| ct_eq(&normalize_code(code), &typed)) {
            return bad(403, "wrong setup code");
        }
        SETUP_OWNER.to_string()
    };
    let (Some(rid), Some(hash)) = (rid_of(rid), body.ok().and_then(|b| claim_hash(&b))) else { return bad(400, "bad claim") };
    let now = (app.cfg.roots_clock)();
    match blk(&app, move |st| st.roots.claim(&rid, &owner, &hash, now, ROOT_SLOTS_PER_OWNER)).await?? {
        Claimed::Ok => Ok(Json(json!({ "ok": true }))),
        Claimed::Exists => bad(409, "slot exists"),
        Claimed::Limit => bad(409, "slot limit"),
    }
}

/// A root envelope (spec 4.2) as the node checks it: exactly these keys at both levels (no key twice), the constants,
/// and each value of its stated kind. The node cannot check that it opens.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    format: String,
    v: u64,
    rid: String,
    version: u64,
    kdf: EnvelopeKdf,
    norm: String,
    aead: String,
    nonce: String,
    ct: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnvelopeKdf {
    alg: String,
    m: u64,
    t: u64,
    p: u64,
    salt: String,
}

/// Bytes of canonical unpadded base64url text.
fn b64url_len(s: &str) -> Option<usize> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(s).ok().map(|b| b.len())
}

impl Envelope {
    /// The four constants of the wire-format table plus `alg`; `version` from 1 to 2^31 - 1; the key derivation
    /// settings inside the openers' clamp (spec 4.1); a 16-byte salt, a 12-byte nonce and a ciphertext at least a tag
    /// long, as unpadded base64url.
    fn ok(&self) -> bool {
        let k = &self.kdf;
        self.format == "evolve-root"
            && self.v == 1
            && self.norm == "EVN1"
            && self.aead == "A256GCM"
            && k.alg == "argon2id"
            && (1..=MAX_ROOT_VERSION).contains(&self.version)
            && (19_456..=131_072).contains(&k.m)
            && (2..=6).contains(&k.t)
            && k.p == 1
            && k.m.saturating_mul(k.t) <= 393_216
            && b64url_len(&k.salt) == Some(16)
            && b64url_len(&self.nonce) == Some(12)
            && b64url_len(&self.ct).is_some_and(|n| n >= 16)
    }
}

/// The envelope text and its version, when the body is a valid envelope.
fn envelope_of(body: &[u8]) -> Option<(String, Envelope)> {
    // serde also reads a struct from a JSON array (fields in order): only objects are taken, at both levels
    let objects = |v: serde_json::Value| v.as_object().and_then(|o| o.get("kdf")).is_some_and(|k| k.is_object());
    if !serde_json::from_slice(body).is_ok_and(objects) {
        return None;
    }
    let e: Envelope = serde_json::from_slice(body).ok()?;
    let text = String::from_utf8(body.to_vec()).ok()?;
    e.ok().then_some((text, e))
}

/// `PUT /v1/roots/:rid`. Checked in this order: rate; the rid and the token; size (the route reads at most
/// `MAX_ROOT_ENVELOPE` bytes, before any parsing); the envelope; its `rid`; then, under the slots' lock, the token again
/// and the version.
async fn put_root(State(app): S, ConnectInfo(peer): ConnectInfo<SocketAddr>, rid: Result<Path<String>, PathRejection>, h: HeaderMap, body: Result<Bytes, BytesRejection>) -> R<Json<serde_json::Value>> {
    app.rate(&client_key(peer, &h), "root-write", 20)?;
    let now = (app.cfg.roots_clock)();
    let (Some(rid), Some(token)) = (rid_of(rid), root_token(&h)) else { return root_not_found() };
    let found = {
        let rid = rid.clone();
        blk(&app, move |st| st.roots.holds(&rid, &token, now)).await??
    };
    if !found {
        return root_not_found();
    }
    let body = match body {
        Ok(b) => b,
        Err(e) if e.status() == StatusCode::PAYLOAD_TOO_LARGE => return bad(413, "too large"),
        Err(_) => return bad(400, "bad envelope"),
    };
    let Some((text, e)) = envelope_of(&body) else { return bad(400, "bad envelope") };
    if e.rid != rid {
        return bad(400, "rid mismatch");
    }
    match blk(&app, move |st| st.roots.put(&rid, &token, e.version, &text, now)).await?? {
        RootPut::Ok => Ok(Json(json!({ "ok": true }))),
        RootPut::NotFound => root_not_found(),
        RootPut::NotHigher => bad(409, "version must increase"),
    }
}

/// `GET /v1/roots/:rid`: the envelope bytes exactly as stored, never cached.
async fn get_root(State(app): S, ConnectInfo(peer): ConnectInfo<SocketAddr>, rid: Result<Path<String>, PathRejection>, h: HeaderMap) -> R<Response> {
    app.rate(&client_key(peer, &h), "root-read", 60)?;
    let now = (app.cfg.roots_clock)();
    let (Some(rid), Some(token)) = (rid_of(rid), root_token(&h)) else { return root_not_found() };
    let Some(envelope) = blk(&app, move |st| st.roots.envelope(&rid, &token, now)).await?? else { return root_not_found() };
    Ok(([(header::CONTENT_TYPE, "application/json"), (header::CACHE_CONTROL, "no-store")], envelope).into_response())
}

/// `DELETE /v1/roots/:rid`: erases the envelope and the slot.
async fn delete_root(State(app): S, ConnectInfo(peer): ConnectInfo<SocketAddr>, rid: Result<Path<String>, PathRejection>, h: HeaderMap) -> R<Json<serde_json::Value>> {
    app.rate(&client_key(peer, &h), "root-write", 20)?;
    let now = (app.cfg.roots_clock)();
    let (Some(rid), Some(token)) = (rid_of(rid), root_token(&h)) else { return root_not_found() };
    if !blk(&app, move |st| st.roots.delete(&rid, &token, now)).await?? {
        return root_not_found();
    }
    Ok(Json(json!({ "ok": true })))
}

/// Paths no route matched. With `--roots`, nothing lives under `/v1/roots` but its routes, and no such request is
/// answered by the app folder (a static file server answers some paths with a redirect, which would carry
/// `x-evr-token` to another host). Everything else goes where it went before: the app folder, or a plain 404.
async fn unknown_path(web: Option<ServeDir>, req: axum::extract::Request) -> Response {
    let p = req.uri().path();
    if p == "/v1/roots" || p.starts_with("/v1/roots/") {
        return ApiError(StatusCode::NOT_FOUND, "not found").into_response();
    }
    match web {
        Some(mut w) => match tower::Service::call(&mut w, req).await {
            Ok(r) => r.into_response(),
            Err(never) => match never {},
        },
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn add_device(app: &Arc<App>, aid: &str, dev: String, cert: String) -> R<()> {
    let (aid, quota, objs) = (aid.to_string(), app.cfg.quota_bytes, app.cfg.max_objects);
    match blk(app, move |st| st.add_device(&aid, &dev, &cert, quota, objs)).await?? {
        Added::Ok => Ok(()),
        Added::TooMany => bad(409, "this account already has the most devices allowed"),
        Added::Quota => bad(507, "quota exceeded"),
    }
}

#[derive(Deserialize)]
struct NewDev {
    device_pub: String,
    cert: String,
}

async fn add_device_recovery(State(app): S, Path(aid): Path<String>, h: HeaderMap, m: Method, uri: Uri, body: Bytes) -> R<Json<serde_json::Value>> {
    let acct = app.recovery_ok(&aid, &h)?;
    let d: NewDev = serde_json::from_slice(&body).map_err(|_| ApiError(StatusCode::BAD_REQUEST, "bad body"))?;
    let (Some(ap), Some(dp)) = (hex32(&acct.account_pub), hex32(&d.device_pub)) else { return bad(400, "bad keys") };
    if verify_cert(&ap, &dp, &d.cert).is_err() {
        return bad(400, "bad device certificate");
    }
    // codes on: the Kit grant's one device add, and the new device starts marked
    let granted = app.kit_allowed(&aid, &h, &m, &uri, false)?;
    let dev = d.device_pub.clone();
    add_device(&app, &aid, d.device_pub, d.cert).await?;
    if let Some(remember) = granted {
        let now = (app.cfg.totp_clock)();
        let mark = Mark { at: now, until: if remember { 0 } else { now + SHORT_MARK }, own: true, out: None };
        blk(&app, move |st| st.mark(&aid, &dev, mark)).await??;
    }
    Ok(Json(json!({ "ok": true })))
}

async fn list_devices(State(app): S, Path(aid): Path<String>, h: HeaderMap, m: Method, uri: Uri) -> R<Json<serde_json::Value>> {
    app.authenticate(&aid, &h, &m, &uri, b"")?;
    // `devices` (keys only) is the original shape; `info` adds when each was added and last used. No names:
    // labels live encrypted inside the drive, so the node never learns them.
    let list = app.store.devices(&aid);
    // with codes on, whether each device has a live mark (the web app offers "Let in" for one without)
    let codes = if app.cfg.totp { app.store.totp(&aid)? } else { None };
    let now = (app.cfg.totp_clock)();
    let info: Vec<_> = list
        .iter()
        .map(|d| {
            let (added, last_seen) = app.store.device_times(&aid, d);
            let mut i = json!({ "device": d, "added": added, "last_seen": last_seen });
            if let Some(t) = &codes {
                i["marked"] = json!(app.store.mark_of(&aid, d).is_some_and(|m| mark_live(&m, t, now)));
            }
            i
        })
        .collect();
    Ok(Json(json!({ "devices": list, "info": info })))
}

async fn revoke_device(State(app): S, Path((aid, dev)): Path<(String, String)>, h: HeaderMap, m: Method, uri: Uri) -> R<Json<serde_json::Value>> {
    app.authenticate(&aid, &h, &m, &uri, b"")?;
    if !valid_id(&dev) || app.store.device_cert(&aid, &dev).is_none() {
        return bad(404, "no such device");
    }
    let (aid2, dev2) = (aid.clone(), dev.clone());
    blk(&app, move |st| st.remove_device(&aid2, &dev2)).await??;
    if app.cfg.totp {
        // its wrong-code count goes with it (writes nothing when codes are off)
        blk(&app, move |st| st.totp_update(&aid, |t| t.as_mut().map(|t| t.tries.remove(&dev)))).await??;
    }
    Ok(Json(json!({ "ok": true })))
}

// ---- blobs and updates ----

async fn put_blob(State(app): S, Path((aid, id)): Path<(String, String)>, h: HeaderMap, m: Method, uri: Uri, body: Bytes) -> R<Json<serde_json::Value>> {
    app.authenticate(&aid, &h, &m, &uri, &body)?;
    if !valid_id(&id) || hex::encode(blake3::hash(&body).as_bytes()) != id {
        return bad(400, "id is not the BLAKE3 hash of the body");
    }
    let (quota, objs) = (app.cfg.quota_bytes, app.cfg.max_objects);
    if !blk(&app, move |st| st.put_blob(&aid, &id, &body, quota, objs)).await?? {
        return bad(507, "quota exceeded");
    }
    Ok(Json(json!({ "ok": true })))
}

async fn get_blob(State(app): S, Path((aid, id)): Path<(String, String)>, h: HeaderMap, m: Method, uri: Uri) -> R<Response> {
    app.authenticate(&aid, &h, &m, &uri, b"")?;
    if !valid_id(&id) {
        return bad(400, "bad id");
    }
    let data = app.store.get_blob(&aid, &id).ok_or(ApiError(StatusCode::NOT_FOUND, "no such blob"))?;
    Ok(([(header::CONTENT_TYPE, "application/octet-stream")], data).into_response())
}

async fn post_update(State(app): S, Path(aid): Path<String>, h: HeaderMap, m: Method, uri: Uri, body: Bytes) -> R<Json<serde_json::Value>> {
    let a = app.authenticate(&aid, &h, &m, &uri, &body)?;
    if body.len() < MIN_UPDATE {
        return bad(400, "update too small");
    }
    app.not_replayed(&a.account, &a.sig)?;
    let (quota, objs) = (app.cfg.quota_bytes, app.cfg.max_objects);
    match blk(&app, move |st| st.append_update(&aid, &body, quota, objs)).await?? {
        Some(seq) => Ok(Json(json!({ "seq": seq }))),
        None => bad(507, "quota exceeded"),
    }
}

/// The number of the newest update; lets a client that was interrupted mid-upload carry on.
async fn updates_head(State(app): S, Path(aid): Path<String>, h: HeaderMap, m: Method, uri: Uri) -> R<Json<serde_json::Value>> {
    app.authenticate(&aid, &h, &m, &uri, b"")?;
    let seq = blk(&app, move |st| st.head_seq(&aid)).await?;
    Ok(Json(json!({ "seq": seq })))
}

#[derive(Deserialize)]
struct After {
    after: Option<u64>,
}

async fn get_updates(State(app): S, Path(aid): Path<String>, Query(q): Query<After>, h: HeaderMap, m: Method, uri: Uri) -> R<Json<serde_json::Value>> {
    app.authenticate(&aid, &h, &m, &uri, b"")?;
    let (mut seq, mut out, mut bytes) = (q.after.unwrap_or(0).min(u64::MAX - 1), vec![], 0usize);
    let b64 = base64::engine::general_purpose::STANDARD;
    while bytes < (4 << 20) {
        let Some(d) = app.store.get_update(&aid, seq + 1) else { break };
        seq += 1;
        bytes += d.len();
        out.push(json!({ "seq": seq, "data": b64.encode(d) }));
    }
    Ok(Json(json!({ "updates": out, "next": seq })))
}

// ---- pairing (protocol v3, and v2 for older apps; see core/src/pair.rs) ----
// The node is a mailbox: it relays messages between the two devices and never learns the code's
// secret part. A grant registers the new device only after the new device's confirmation was posted.

fn nameplate_ok(np: &str) -> R<()> {
    if np.len() == 4 && np.bytes().all(|b| b.is_ascii_uppercase() || (b'2'..=b'7').contains(&b)) { Ok(()) } else { bad(400, "bad code") }
}

fn small(body: &[u8]) -> R<()> {
    if body.len() > MAX_PAIR_BODY { bad(413, "too large") } else { Ok(()) }
}

fn owner_hash(h: &HeaderMap) -> R<String> {
    let t = hdr(h, "x-evd-pair-owner").unwrap_or_default();
    if t.len() < 32 || t.len() > 128 {
        return bad(401, "missing pairing token");
    }
    Ok(hex::encode(blake3::hash(t.as_bytes()).as_bytes()))
}

/// Runs `f` on a live, unburned slot.
fn slot<T>(app: &App, np: &str, f: impl FnOnce(&mut PairSlot) -> R<T>) -> R<T> {
    nameplate_ok(np)?;
    let mut p = app.pairs.lock().unwrap();
    let s = p.get_mut(np).filter(|s| s.created.elapsed() < PAIR_TTL).ok_or(ApiError(StatusCode::NOT_FOUND, "no such code"))?;
    if s.burned {
        return bad(410, "this pairing attempt failed or was cancelled; start again");
    }
    f(s)
}

async fn pair_put(State(app): S, ConnectInfo(peer): ConnectInfo<SocketAddr>, Path(np): Path<String>, h: HeaderMap, body: Bytes) -> R<Json<serde_json::Value>> {
    nameplate_ok(&np)?;
    small(&body)?;
    app.rate(&client_key(peer, &h), "pair-write", 20)?;
    let owner = owner_hash(&h)?;
    let req: PairRequest = serde_json::from_slice(&body).map_err(|_| ApiError(StatusCode::BAD_REQUEST, "bad request"))?;
    if hex32(&req.sign_pub).is_none() || hex32(&req.box_pub).is_none() || hex::decode(&req.msg).map(|m| m.len() != 33).unwrap_or(true) || !hex_len_or_none(&req.kem_pub, pair::KEM_PUBLIC_LEN) {
        return bad(400, "bad keys");
    }
    v2_ended(req.v)?;
    let mut p = app.pairs.lock().unwrap();
    p.retain(|_, s| s.created.elapsed() < PAIR_TTL);
    if p.len() >= MAX_PAIRS || p.contains_key(&np) {
        return bad(409, "try another code");
    }
    p.insert(np, PairSlot { created: Instant::now(), request: req, owner, response: None, confirm: None, grant: None, burned: false });
    Ok(Json(json!({ "ok": true })))
}

async fn pair_get(State(app): S, ConnectInfo(peer): ConnectInfo<SocketAddr>, Path(np): Path<String>, h: HeaderMap) -> R<Json<PairRequest>> {
    app.rate(&client_key(peer, &h), "pair-read", 240)?;
    slot(&app, &np, |s| Ok(Json(s.request.clone())))
}

/// The approver's answer. Signed by a registered device; written once, so a slot allows one try.
async fn response_put(State(app): S, ConnectInfo(peer): ConnectInfo<SocketAddr>, Path(np): Path<String>, h: HeaderMap, m: Method, uri: Uri, body: Bytes) -> R<Json<serde_json::Value>> {
    small(&body)?;
    app.rate(&client_key(peer, &h), "pair-write", 20)?;
    let a = auth_of(&h)?;
    app.authenticate(&a.account, &h, &m, &uri, &body)?;
    let r: PairResponse = serde_json::from_slice(&body).map_err(|_| ApiError(StatusCode::BAD_REQUEST, "bad response"))?;
    if r.account_id != a.account || r.approver_device_pub != a.device {
        return bad(400, "response does not match the signing device");
    }
    v2_ended(r.v)?;
    slot(&app, &np, |s| {
        if s.response.is_some() {
            s.burned = true;
            return bad(409, "this code was already answered");
        }
        s.response = Some(r);
        Ok(Json(json!({ "ok": true })))
    })
}

async fn response_get(State(app): S, ConnectInfo(peer): ConnectInfo<SocketAddr>, Path(np): Path<String>, h: HeaderMap) -> R<Json<PairResponse>> {
    app.rate(&client_key(peer, &h), "pair-read", 240)?;
    slot(&app, &np, |s| s.response.clone().map(Json).ok_or(ApiError(StatusCode::NOT_FOUND, "not answered yet")))
}

#[derive(serde::Serialize, Deserialize)]
struct Confirm {
    mac: String,
}

/// The new device's confirmation. Needs its owner token; written once.
async fn confirm_put(State(app): S, ConnectInfo(peer): ConnectInfo<SocketAddr>, Path(np): Path<String>, h: HeaderMap, body: Bytes) -> R<Json<serde_json::Value>> {
    small(&body)?;
    app.rate(&client_key(peer, &h), "pair-write", 20)?;
    let owner = owner_hash(&h)?;
    let c: Confirm = serde_json::from_slice(&body).map_err(|_| ApiError(StatusCode::BAD_REQUEST, "bad confirmation"))?;
    if hex32(&c.mac).is_none() {
        return bad(400, "bad confirmation");
    }
    slot(&app, &np, |s| {
        if s.owner != owner {
            return bad(403, "not your code");
        }
        if s.response.is_none() || s.confirm.is_some() {
            return bad(409, "out of order");
        }
        s.confirm = Some(c.mac);
        Ok(Json(json!({ "ok": true })))
    })
}

async fn confirm_get(State(app): S, ConnectInfo(peer): ConnectInfo<SocketAddr>, Path(np): Path<String>, h: HeaderMap) -> R<Json<Confirm>> {
    app.rate(&client_key(peer, &h), "pair-read", 240)?;
    slot(&app, &np, |s| s.confirm.clone().map(|mac| Json(Confirm { mac })).ok_or(ApiError(StatusCode::NOT_FOUND, "not confirmed yet")))
}

/// The grant. Only the device that answered may post it, only after the new device confirmed.
/// This is where the node registers the new device.
async fn grant_put(State(app): S, ConnectInfo(peer): ConnectInfo<SocketAddr>, Path(np): Path<String>, h: HeaderMap, m: Method, uri: Uri, body: Bytes) -> R<Json<serde_json::Value>> {
    small(&body)?;
    app.rate(&client_key(peer, &h), "pair-write", 20)?;
    let a = auth_of(&h)?;
    app.authenticate(&a.account, &h, &m, &uri, &body)?;
    let grant: PairGrant = serde_json::from_slice(&body).map_err(|_| ApiError(StatusCode::BAD_REQUEST, "bad grant"))?;
    if !hex_len_or_none(&grant.kem_ct, pair::KEM_CIPHERTEXT_LEN) {
        return bad(400, "bad grant");
    }
    if grant.account_id != a.account || grant.approver_device_pub != a.device {
        return bad(400, "grant does not match the signing device");
    }
    let acct = app.store.account(&a.account).ok_or(ApiError(StatusCode::NOT_FOUND, "no such account"))?;
    let check = slot(&app, &np, |s| {
        let answered_by_us = s.response.as_ref().map(|r| r.account_id == a.account && r.approver_device_pub == a.device).unwrap_or(false);
        if !answered_by_us || s.confirm.is_none() || s.grant.is_some() {
            return bad(409, "out of order");
        }
        let (Some(ap), Some(dp)) = (hex32(&acct.account_pub), hex32(&s.request.sign_pub)) else { return bad(400, "bad keys") };
        if verify_cert(&ap, &dp, &grant.cert).is_err() {
            return bad(400, "bad device certificate");
        }
        Ok(s.request.sign_pub.clone())
    })?;
    // The disk write happens outside the pairing lock; the slot is checked again before the grant is stored.
    add_device(&app, &a.account, check, grant.cert.clone()).await?;
    slot(&app, &np, |s| {
        if s.grant.is_some() {
            return bad(409, "out of order");
        }
        s.grant = Some(grant);
        Ok(Json(json!({ "ok": true })))
    })
}

async fn grant_get(State(app): S, ConnectInfo(peer): ConnectInfo<SocketAddr>, Path(np): Path<String>, h: HeaderMap) -> R<Json<PairGrant>> {
    app.rate(&client_key(peer, &h), "pair-read", 240)?;
    slot(&app, &np, |s| s.grant.clone().map(Json).ok_or(ApiError(StatusCode::NOT_FOUND, "not approved yet")))
}

/// Burns the slot after a failed confirmation or a cancel. The new device proves itself with its
/// owner token; the approver with a signed request.
async fn pair_burn(State(app): S, ConnectInfo(peer): ConnectInfo<SocketAddr>, Path(np): Path<String>, h: HeaderMap, m: Method, uri: Uri) -> R<Json<serde_json::Value>> {
    nameplate_ok(&np)?;
    app.rate(&client_key(peer, &h), "pair-write", 20)?;
    let owner = if h.contains_key("x-evd-pair-owner") {
        Some(owner_hash(&h)?)
    } else {
        let a = auth_of(&h)?;
        app.authenticate(&a.account, &h, &m, &uri, b"")?;
        None
    };
    let mut p = app.pairs.lock().unwrap();
    match p.get_mut(&np) {
        Some(s) if owner.as_ref().map(|o| *o == s.owner).unwrap_or(true) => {
            s.burned = true;
            s.grant = None;
            Ok(Json(json!({ "ok": true })))
        }
        Some(_) => bad(403, "not your code"),
        None => bad(404, "no such code"),
    }
}

// ---- authenticator codes (--totp; docs/DESIGN.md "Signing in") ----
// Statuses: 401 `code required` (no live mark, or no proof where one is needed), 403 `wrong code` (a wrong code, a wrong
// totp_key and a used code alike), 400 `not a code` (neither six digits nor a recovery code: not counted), 429 with
// `retry_after` while the device (or the Emergency Kit path) is blocked, 409 when codes are off.

/// A live mark: not past its own end, nor (account choice `ask`) older than 30 days or a day.
fn mark_live(m: &Mark, t: &TotpFile, now: u64) -> bool {
    let period = match t.ask.as_str() {
        "30d" => Some(30 * 86_400),
        "1d" => Some(86_400),
        _ => None,
    };
    (m.until == 0 || now < m.until) && period.is_none_or(|p| now < m.at.saturating_add(p))
}

/// A JSON object body as `T` (serde also reads a struct from an array: only objects are taken). Read straight into
/// `T`, with no copy of the text in between; then the body's bytes are wiped (`wipe`).
fn object<T: serde::de::DeserializeOwned>(body: Bytes) -> Option<T> {
    let r = if body.trim_ascii_start().first() == Some(&b'{') { serde_json::from_slice(&body).ok() } else { None };
    wipe(body);
    r
}

/// Zeroes a body that held a code or a key, when nothing else holds its bytes (otherwise they are left as they are: the
/// HTTP layer may still share them).
fn wipe(body: Bytes) {
    if let Ok(mut b) = body.try_into_mut() {
        b.as_mut().zeroize();
    }
}

/// A string field of a request that is wiped when dropped (a code, a key, a secret).
fn wiped<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Zeroizing<String>, D::Error> {
    String::deserialize(d).map(Zeroizing::new)
}

fn wiped_opt<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Zeroizing<String>>, D::Error> {
    Option::<String>::deserialize(d).map(|s| s.map(Zeroizing::new))
}

/// 32 bytes as 64 lowercase hex characters (totp_key, a new secret).
fn key_of(s: &str) -> Option<Zeroizing<[u8; 32]>> {
    (s.len() == 64 && lower_hex(s)).then(|| hex32(s).map(Zeroizing::new))?
}

/// The body when it is within `max` bytes (taken as a Result so the rate check still comes first).
fn within(body: Result<Bytes, BytesRejection>, max: usize) -> R<Bytes> {
    match body {
        Ok(b) if b.len() <= max => Ok(b),
        Err(e) if e.status() != StatusCode::PAYLOAD_TOO_LARGE => bad(400, "could not read the body"),
        _ => bad(413, "too large"),
    }
}

enum Denied {
    Blocked(u64),
    Wrong,
    Required,
}

fn denied(d: Denied, now: u64) -> Response {
    match d {
        Denied::Blocked(until) => (StatusCode::TOO_MANY_REQUESTS, Json(json!({ "error": "too many wrong codes; try again later", "retry_after": until.saturating_sub(now) }))).into_response(),
        Denied::Wrong => ApiError(StatusCode::FORBIDDEN, WRONG_CODE).into_response(),
        Denied::Required => ApiError(StatusCode::UNAUTHORIZED, CODE_REQUIRED).into_response(),
    }
}

/// Whose wrong codes a try counts with: the signing device's own, or the Emergency Kit path's (the recovery token).
enum By {
    Device(String),
    Kit,
}

impl By {
    fn tries(&self, t: &TotpFile) -> Tries {
        match self {
            By::Device(d) => t.tries.get(d).copied().unwrap_or_default(),
            By::Kit => t.kit,
        }
    }
    /// The wrong codes not yet followed by a right one, counted by every other device and the Kit.
    fn elsewhere(&self, t: &TotpFile) -> u32 {
        let kit = if matches!(self, By::Kit) { 0 } else { t.kit.fails };
        t.tries.iter().filter(|(d, _)| !matches!(self, By::Device(me) if me == *d)).fold(kit, |n, (_, x)| n.saturating_add(x.fails))
    }
}

/// What a right code returns: `by`'s wrong codes before it, everyone else's, and the recovery codes left.
struct Taken {
    failed: u32,
    elsewhere: u32,
    left: usize,
}

/// Tries `code` (six digits, or a recovery code: `shaped`) against the account's codes opened with `key`, counted with
/// `by`'s wrong codes only. A right one resets those and uses up its step or its recovery code; a wrong one counts, and
/// every 5 in a row block `by`'s tries for 15 minutes, doubling up to a day. A wrong key does the same work as a right
/// one and answers alike. Under the account lock (`Store::totp_update`).
fn try_code(t: &mut TotpFile, aid: &str, key: &[u8; 32], code: &str, by: &By, now: u64) -> Result<Taken, Denied> {
    let until = by.tries(t).until;
    if now < until {
        return Err(Denied::Blocked(until));
    }
    let opened = totp::open_secret(key, aid, &t.secret);
    let key_ok = opened.is_some();
    let secret = opened.unwrap_or_else(|| Zeroizing::new([0u8; 32]));
    let ok = if totp::is_code(code) {
        match totp::check(&*secret, code, now, t.step) {
            Some(step) if key_ok => {
                t.step = step;
                true
            }
            _ => false,
        }
    } else {
        let h = totp::recovery_hash(code).unwrap_or_default();
        let at = t.codes.iter().enumerate().fold(None, |at, (i, c)| if ct_eq(c, &h) && !h.is_empty() { Some(i) } else { at });
        match at {
            Some(i) if key_ok => {
                t.codes.remove(i);
                true
            }
            _ => false,
        }
    };
    if ok {
        let failed = match by {
            By::Device(d) => t.tries.remove(d).unwrap_or_default().fails,
            By::Kit => std::mem::take(&mut t.kit).fails,
        };
        return Ok(Taken { failed, elsewhere: by.elsewhere(t), left: t.codes.len() });
    }
    let x = match by {
        By::Device(d) => t.tries.entry(d.clone()).or_default(),
        By::Kit => &mut t.kit,
    };
    x.fails = x.fails.saturating_add(1);
    if x.fails % 5 == 0 {
        x.until = now + (900u64 << (x.fails / 5 - 1).min(7)).min(86_400);
    }
    Err(Denied::Wrong)
}

/// What replacing or turning off codes needs: a current code or a recovery code (`current`, which counts like any code),
/// or a code this device typed itself in the last `FRESH` seconds (`fresh`) with a key that opens the stored secret.
fn proof(t: &mut TotpFile, aid: &str, key: &[u8; 32], current: Option<&str>, by: &By, fresh: bool, now: u64) -> Result<(), Denied> {
    let until = by.tries(t).until;
    if now < until {
        return Err(Denied::Blocked(until));
    }
    match current {
        Some(c) => try_code(t, aid, key, c, by, now).map(|_| ()),
        None if fresh && totp::open_secret(key, aid, &t.secret).is_some() => Ok(()),
        None if fresh => Err(Denied::Wrong),
        None => Err(Denied::Required),
    }
}

/// A code the node tries: six digits or a recovery code (core `totp::well_formed`), at most 64 characters as typed.
/// Anything else is answered 400 `not a code` and costs no try.
fn shaped(s: &str) -> bool {
    s.len() <= 64 && totp::well_formed(s)
}

/// Whether device `dev` typed a code itself within the last `FRESH` seconds.
fn fresh_mark(app: &App, aid: &str, dev: &str, now: u64) -> bool {
    app.store.mark_of(aid, dev).is_some_and(|m| m.own && m.at <= now && now - m.at <= FRESH)
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VerifyBody {
    #[serde(deserialize_with = "wiped")]
    key: Zeroizing<String>,
    #[serde(deserialize_with = "wiped")]
    code: Zeroizing<String>,
    #[serde(default = "yes")]
    remember: bool,
    #[serde(default)]
    device: Option<String>,
}

/// `POST /v2/accounts/:aid/totp/verify` `{key, code, remember?, device?}`: a code (six digits, or a recovery code) with
/// totp_key. Signed by a registered device (marked or not): marks it, or (`device`) another device of the account, which
/// needs the signer marked; the try counts with the signer's wrong codes. With the recovery token instead (Emergency Kit
/// sign-in): a grant for one keyring read and one device add, the new device starting marked; its place is held before
/// the code is tried (429 when the account has `GRANTS_PER_ACCOUNT` already), and the try counts with the Kit's wrong
/// codes. Checked in this order: rate (20 a minute per client), size, who asks, the body, the code's shape (400 `not a
/// code`, not counted), then under the account lock the lockout and the code. `remember` false: the mark lasts 12 hours.
async fn totp_verify(State(app): S, ConnectInfo(peer): ConnectInfo<SocketAddr>, Path(aid): Path<String>, h: HeaderMap, m: Method, uri: Uri, body: Result<Bytes, BytesRejection>) -> R<Response> {
    app.rate(&client_key(peer, &h), "totp", 20)?;
    let body = within(body, TOTP_BODY)?;
    let signer = if h.contains_key("x-evd-sig") {
        let a = app.signed_by_device(&aid, &h, &m, &uri, &body)?;
        app.not_replayed(&a.account, &a.sig)?;
        Some(a.device)
    } else {
        app.recovery_ok(&aid, &h)?;
        None
    };
    let bad_body = || ApiError(StatusCode::BAD_REQUEST, "bad code request");
    let b: VerifyBody = object(body).ok_or_else(bad_body)?;
    let key = key_of(&b.key).ok_or_else(bad_body)?;
    let target = match (&signer, b.device) {
        (None, None) => None,
        (None, Some(_)) => return Err(bad_body()),
        (Some(me), None) => Some(me.clone()),
        (Some(me), Some(d)) if d == *me => Some(d),
        (Some(me), Some(d)) => {
            if !valid_id(&d) || app.store.device_cert(&aid, &d).is_none() {
                return bad(404, "no such device");
            }
            app.gate(&aid, me)?; // only a marked device lets another in
            Some(d)
        }
    };
    if !shaped(&b.code) {
        return bad(400, NOT_A_CODE);
    }
    let now = (app.cfg.totp_clock)();
    let seat = if signer.is_none() { Some(app.seat(&aid, now)?) } else { None };
    let by = signer.clone().map_or(By::Kit, By::Device);
    let (a2, code) = (aid.clone(), b.code);
    let tried = blk(&app, move |st| st.totp_update(&a2, |t| t.as_mut().map(|t| try_code(t, &a2, &key, &code, &by, now).map(|x| (x, t.secret.clone()))))).await??;
    let (taken, secret) = match tried {
        None => return bad(409, "codes are off for this account"),
        Some(Err(d)) => return Ok(denied(d, now)),
        Some(Ok(r)) => r,
    };
    let mut reply = json!({ "ok": true, "failed": taken.failed, "elsewhere": taken.elsewhere, "codes_left": taken.left });
    match (target, seat) {
        (Some(dev), _) => {
            let mark = Mark { at: now, until: if b.remember { 0 } else { now + SHORT_MARK }, own: Some(&dev) == signer.as_ref(), out: None };
            if !blk(&app, move |st| st.mark(&aid, &dev, mark)).await?? {
                return bad(403, "unknown device");
            }
        }
        (None, Some(seat)) => reply["grant"] = json!(app.fill(seat, b.remember, secret).ok_or(ApiError(StatusCode::CONFLICT, "codes changed meanwhile; try again"))?),
        (None, None) => return Err(bad_body()),
    }
    Ok(Json(reply).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TotpPut {
    #[serde(deserialize_with = "wiped")]
    key: Zeroizing<String>,
    #[serde(default, deserialize_with = "wiped_opt")]
    current: Option<Zeroizing<String>>,
    #[serde(default, deserialize_with = "wiped_opt")]
    secret: Option<Zeroizing<String>>,
    #[serde(default, deserialize_with = "wiped_opt")]
    code: Option<Zeroizing<String>>,
    #[serde(default)]
    recovery: Option<Vec<String>>,
    #[serde(default)]
    ask: Option<String>,
}

enum Put {
    /// Codes were off and are on now.
    Enrolled,
    /// Replaced or changed: recovery codes left, and whether the phone was replaced.
    Changed(usize, bool),
    Denied(Denied),
    /// A change of settings only, with codes off.
    Off,
}

/// `PUT /v2/accounts/:aid/totp` `{key, secret?, code?, recovery?, current?, ask?}`, signed by a device (marked, when
/// codes are on). A new phone is `secret` (32 bytes, hex), a code for it and 10 recovery code values, all three or none;
/// `ask` is "once", "30d" or "1d". With codes off this turns them on (the new phone is needed), marks this device and
/// takes every other mark away, so each device types a code once. With codes on it replaces the phone and the recovery
/// codes, or changes `ask`, given a proof (`proof`). The code for a new secret is checked first and a wrong one is not
/// counted (the device made that secret). A new phone, or codes turned on, ends every Kit grant of the account.
async fn totp_put(State(app): S, ConnectInfo(peer): ConnectInfo<SocketAddr>, Path(aid): Path<String>, h: HeaderMap, m: Method, uri: Uri, body: Result<Bytes, BytesRejection>) -> R<Response> {
    app.rate(&client_key(peer, &h), "totp", 20)?;
    let body = within(body, TOTP_BODY)?;
    let a = app.authenticate(&aid, &h, &m, &uri, &body)?;
    app.not_replayed(&a.account, &a.sig)?;
    let bad_body = || ApiError(StatusCode::BAD_REQUEST, "bad codes setup");
    let b: TotpPut = object(body).ok_or_else(bad_body)?;
    let key = key_of(&b.key).ok_or_else(bad_body)?;
    let now = (app.cfg.totp_clock)();
    let phone = match (&b.secret, &b.code, &b.recovery) {
        (None, None, None) => None,
        (Some(s), Some(c), Some(r)) => {
            let secret = key_of(s).ok_or_else(bad_body)?;
            let distinct: std::collections::HashSet<&String> = r.iter().collect();
            if r.len() != totp::RECOVERY_CODES || distinct.len() != r.len() || !r.iter().all(|c| valid_id(c)) {
                return Err(bad_body());
            }
            if c.len() > 64 || !totp::is_code(c) {
                return bad(400, NOT_A_CODE);
            }
            let Some(step) = totp::check(&*secret, c, now, 0) else { return bad(403, WRONG_CODE) };
            Some((secret, step, r.clone()))
        }
        _ => return Err(bad_body()),
    };
    if b.ask.as_deref().is_some_and(|x| !ASK.contains(&x)) || (phone.is_none() && b.ask.is_none()) {
        return Err(bad_body());
    }
    if b.current.as_deref().is_some_and(|c| !shaped(c)) {
        return bad(400, NOT_A_CODE);
    }
    let fresh = fresh_mark(&app, &aid, &a.device, now);
    let (a2, current, ask, dev) = (aid.clone(), b.current, b.ask, a.device.clone());
    let r = blk(&app, move |st| {
        st.totp_update(&a2, |t| match t {
            None => match phone {
                Some((secret, step, codes)) => {
                    let seal = totp::seal_secret(&key, &a2, &secret);
                    *t = Some(TotpFile { v: 1, secret: seal, step, tries: Default::default(), kit: Tries::default(), codes, ask: ask.unwrap_or_else(|| "once".into()), by: dev, on: now });
                    Put::Enrolled
                }
                None => Put::Off,
            },
            Some(cur) => {
                if let Err(d) = proof(cur, &a2, &key, current.as_deref().map(|c| c.as_str()), &By::Device(dev), fresh, now) {
                    return Put::Denied(d);
                }
                let new_phone = phone.is_some();
                if let Some((secret, step, codes)) = phone {
                    (cur.secret, cur.step, cur.codes) = (totp::seal_secret(&key, &a2, &secret), step, codes);
                }
                if let Some(x) = ask {
                    cur.ask = x;
                }
                Put::Changed(cur.codes.len(), new_phone)
            }
        })
    })
    .await??;
    match r {
        Put::Enrolled => {
            app.drop_grants(&aid);
            let (a2, dev) = (aid.clone(), a.device.clone());
            blk(&app, move |st| st.unmark_all_but(&a2, Some(&dev))).await??;
            let dev = a.device;
            blk(&app, move |st| st.mark(&aid, &dev, Mark { at: now, until: 0, own: true, out: None })).await??;
            Ok(Json(json!({ "ok": true, "codes_left": totp::RECOVERY_CODES })).into_response())
        }
        Put::Changed(left, new_phone) => {
            if new_phone {
                app.drop_grants(&aid);
            }
            Ok(Json(json!({ "ok": true, "codes_left": left })).into_response())
        }
        Put::Denied(d) => Ok(denied(d, now)),
        Put::Off => bad(409, "codes are off for this account"),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TotpOff {
    #[serde(deserialize_with = "wiped")]
    key: Zeroizing<String>,
    #[serde(default, deserialize_with = "wiped_opt")]
    current: Option<Zeroizing<String>>,
}

/// `DELETE /v2/accounts/:aid/totp` `{key, current?}`, signed by a marked device: turns codes off, with a proof (`proof`).
/// Every device mark and Kit grant goes too.
async fn totp_delete(State(app): S, ConnectInfo(peer): ConnectInfo<SocketAddr>, Path(aid): Path<String>, h: HeaderMap, m: Method, uri: Uri, body: Result<Bytes, BytesRejection>) -> R<Response> {
    app.rate(&client_key(peer, &h), "totp", 20)?;
    let body = within(body, TOTP_BODY)?;
    let a = app.authenticate(&aid, &h, &m, &uri, &body)?;
    app.not_replayed(&a.account, &a.sig)?;
    let bad_body = || ApiError(StatusCode::BAD_REQUEST, "bad codes request");
    let b: TotpOff = object(body).ok_or_else(bad_body)?;
    let key = key_of(&b.key).ok_or_else(bad_body)?;
    if b.current.as_deref().is_some_and(|c| !shaped(c)) {
        return bad(400, NOT_A_CODE);
    }
    let now = (app.cfg.totp_clock)();
    let fresh = fresh_mark(&app, &aid, &a.device, now);
    let (a2, current, by) = (aid.clone(), b.current, By::Device(a.device));
    let r = blk(&app, move |st| {
        st.totp_update(&a2, |t| {
            let cur = t.as_mut().ok_or(None)?;
            proof(cur, &a2, &key, current.as_deref().map(|c| c.as_str()), &by, fresh, now).map_err(Some)?;
            *t = None;
            Ok(())
        })
    })
    .await??;
    match r {
        Ok(()) => {
            app.drop_grants(&aid);
            Ok(Json(json!({ "ok": true })).into_response())
        }
        Err(Some(d)) => Ok(denied(d, now)),
        Err(None) => bad(409, "codes are off for this account"),
    }
}

/// `GET /v2/accounts/:aid/totp`, signed by a registered device. Codes off: `{on: false}`. A marked device: `{on, marked,
/// ask, codes_left, failed, blocked_until, fresh, remembered}`: `failed` counts the wrong codes not yet followed by a
/// right one from every device and the Emergency Kit, `blocked_until` is this device's block (0 for none), `fresh` says
/// it may change codes without typing another, `remembered` that its mark lasts until Log out, not 12 hours. A device
/// without a live mark gets only `{on, marked: false, by, since}`: which device turned codes on and when, for its prompt.
async fn totp_status(State(app): S, Path(aid): Path<String>, h: HeaderMap, m: Method, uri: Uri) -> R<Json<serde_json::Value>> {
    let a = app.signed_by_device(&aid, &h, &m, &uri, b"")?;
    let now = (app.cfg.totp_clock)();
    let Some(t) = app.store.totp(&aid)? else { return Ok(Json(json!({ "on": false }))) };
    let mark = app.store.mark_of(&aid, &a.device).filter(|m| mark_live(m, &t, now));
    let Some(mark) = mark else { return Ok(Json(json!({ "on": true, "marked": false, "by": t.by, "since": t.on }))) };
    let failed = By::Kit.elsewhere(&t).saturating_add(t.kit.fails);
    let until = By::Device(a.device.clone()).tries(&t).until;
    Ok(Json(json!({ "on": true, "marked": true, "ask": t.ask, "codes_left": t.codes.len(), "failed": failed, "blocked_until": if now < until { until } else { 0 }, "fresh": fresh_mark(&app, &aid, &a.device, now), "remembered": mark.until == 0 })))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct EndBody {
    #[serde(default)]
    others: bool,
    #[serde(default)]
    device: Option<String>,
    #[serde(default, deserialize_with = "wiped_opt")]
    token: Option<Zeroizing<String>>,
}

/// `POST /v2/accounts/:aid/sessions/end`. Signed by a registered device, empty, `{}` or `{"others": true}`: Log out takes
/// this device's mark away, so the node asks it for a code next time; `others` ("Sign out other devices") takes every
/// other device's mark and the account's Kit grants away instead, and needs this device marked. Unsigned, `{device,
/// token}`: the lock screen's Log out, where the keys are not open to sign, with the logout token that device registered
/// (`sessions_token`). It ends that one device's mark and nothing else. The answer is `{ok}` whether or not a mark was
/// ended (another token, no token, no mark, no such device or account), after the same reads, so it does not tell who is
/// signed in. Rate-limited like a code.
async fn sessions_end(State(app): S, ConnectInfo(peer): ConnectInfo<SocketAddr>, Path(aid): Path<String>, h: HeaderMap, m: Method, uri: Uri, body: Result<Bytes, BytesRejection>) -> R<Json<serde_json::Value>> {
    let bad_body = || ApiError(StatusCode::BAD_REQUEST, "bad body");
    if !h.contains_key("x-evd-sig") {
        app.rate(&client_key(peer, &h), "totp", 20)?;
        let body = within(body, TOTP_BODY)?;
        if !valid_id(&aid) {
            return bad(400, "bad account id");
        }
        let b: EndBody = object(body).ok_or_else(bad_body)?;
        let (Some(dev), Some(token), false) = (b.device, b.token, b.others) else { return Err(bad_body()) };
        if !valid_id(&dev) || key_of(&token).is_none() {
            return Err(bad_body());
        }
        let hash = hex::encode(blake3::hash(token.as_bytes()).as_bytes());
        blk(&app, move |st| {
            if st.device_cert(&aid, &dev).is_none() {
                let _ = st.mark_of(&aid, &dev); // the same reads, and no account lock kept for an id nobody registered
                return Ok(());
            }
            st.mark_update(&aid, &dev, |mk| {
                if mk.as_ref().is_some_and(|x| x.out.as_deref().is_some_and(|o| ct_eq(o, &hash))) {
                    *mk = None;
                }
            })
        })
        .await??;
        return Ok(Json(json!({ "ok": true }))); // the same whether or not a mark was ended
    }
    let body = within(body, TOTP_BODY)?;
    let a = app.signed_by_device(&aid, &h, &m, &uri, &body)?;
    app.not_replayed(&a.account, &a.sig)?;
    let b: EndBody = if body.is_empty() { EndBody::default() } else { object(body).ok_or_else(bad_body)? };
    if b.device.is_some() || b.token.is_some() {
        return Err(bad_body());
    }
    let dev = a.device;
    if b.others {
        app.gate(&aid, &dev)?;
        app.drop_grants(&aid);
        blk(&app, move |st| st.unmark_all_but(&aid, Some(&dev))).await??;
    } else {
        blk(&app, move |st| st.unmark(&aid, &dev)).await??;
    }
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenBody {
    #[serde(deserialize_with = "wiped")]
    token: Zeroizing<String>,
}

/// `PUT /v2/accounts/:aid/sessions/token` `{token}` (32 random bytes, hex), signed by a marked device: its logout token,
/// which the web app registers at each unlock and keeps for the lock screen's Log out (`sessions_end`). The node keeps
/// only its BLAKE3 hash, in the device's mark; a new one replaces it, and the mark's end ends it. 409 with codes off.
async fn sessions_token(State(app): S, ConnectInfo(peer): ConnectInfo<SocketAddr>, Path(aid): Path<String>, h: HeaderMap, m: Method, uri: Uri, body: Result<Bytes, BytesRejection>) -> R<Json<serde_json::Value>> {
    app.rate(&client_key(peer, &h), "totp", 20)?;
    let body = within(body, TOTP_BODY)?;
    let a = app.authenticate(&aid, &h, &m, &uri, &body)?;
    app.not_replayed(&a.account, &a.sig)?;
    let b: TokenBody = object(body).filter(|b: &TokenBody| key_of(&b.token).is_some()).ok_or(ApiError(StatusCode::BAD_REQUEST, "bad body"))?;
    if app.store.totp(&aid)?.is_none() {
        return bad(409, "codes are off for this account");
    }
    let (hash, dev) = (hex::encode(blake3::hash(b.token.as_bytes()).as_bytes()), a.device);
    if !blk(&app, move |st| st.mark_update(&aid, &dev, |mk| mk.as_mut().map(|x| x.out = Some(hash)).is_some())).await?? {
        return bad(401, CODE_REQUIRED);
    }
    Ok(Json(json!({ "ok": true })))
}

/// Runs first, before any body is read: a per-client request rate and a per-client cap on requests in
/// flight, so one client cannot hold every concurrency permit with slow uploads.
async fn guard(State(app): S, ConnectInfo(peer): ConnectInfo<SocketAddr>, req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let who = client_key(peer, req.headers());
    if !app.limiter.allow(&format!("all/{who}"), CLIENT_RATE) {
        return ApiError(StatusCode::TOO_MANY_REQUESTS, "too many requests, slow down").into_response();
    }
    {
        let mut m = app.inflight.lock().unwrap();
        let n = m.entry(who.clone()).or_default();
        if *n >= CLIENT_INFLIGHT {
            return ApiError(StatusCode::TOO_MANY_REQUESTS, "too many requests at once").into_response();
        }
        *n += 1;
    }
    struct Done(Arc<App>, String);
    impl Drop for Done {
        fn drop(&mut self) {
            let mut m = self.0.inflight.lock().unwrap();
            if let Some(n) = m.get_mut(&self.1) {
                *n -= 1;
                if *n == 0 {
                    m.remove(&self.1);
                }
            }
        }
    }
    let _done = Done(app.clone(), who);
    next.run(req).await
}

/// Who may call a route. tests/totp.rs sends every `Signed` route from a device without a code and expects the gate's
/// 401: every route is in `ROUTES` and the router is built from it, so a new signed route cannot miss that test.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Who {
    /// No device signature: health, registration (setup code), the new device's side of pairing (its owner token), root
    /// slots (each slot's token), and the 404 below the keyring.
    Open,
    /// A registered device's signature and, with codes on, a live mark (`App::authenticate`). A pairing burn also takes
    /// the new device's owner token instead, and a root claim the setup code.
    Signed,
    /// A registered device's signature without the mark, on purpose: the code itself (totp/verify), Log out (sessions/end,
    /// also unsigned with a logout token), and the code status (without a mark: only who turned codes on and when).
    Unmarked,
    /// The recovery token and, with codes on, a Kit grant (for the keyring read also a marked device's signature).
    Kit,
}

/// When a route exists: always, with `--totp`, with `--roots`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum When {
    Always,
    Totp,
    Roots,
}

/// Every route the node serves: path, method ("ANY" for every method), who may call it, when it exists.
pub const ROUTES: &[(&str, &str, Who, When)] = &[
    ("/v1/health", "GET", Who::Open, When::Always),
    ("/v1/accounts/:aid", "PUT", Who::Open, When::Always),
    ("/v1/accounts/:aid/keyring", "GET", Who::Kit, When::Always),
    ("/v1/accounts/:aid/keyring", "PUT", Who::Signed, When::Always),
    ("/v1/accounts/:aid/keyring/*rest", "ANY", Who::Open, When::Always),
    ("/v1/accounts/:aid/devices", "GET", Who::Signed, When::Always),
    ("/v1/accounts/:aid/devices", "POST", Who::Kit, When::Always),
    ("/v1/accounts/:aid/devices/:dev", "DELETE", Who::Signed, When::Always),
    ("/v1/accounts/:aid/blobs/:id", "PUT", Who::Signed, When::Always),
    ("/v1/accounts/:aid/blobs/:id", "GET", Who::Signed, When::Always),
    ("/v1/accounts/:aid/updates", "POST", Who::Signed, When::Always),
    ("/v1/accounts/:aid/updates", "GET", Who::Signed, When::Always),
    ("/v1/accounts/:aid/updates/head", "GET", Who::Signed, When::Always),
    ("/v2/pair/:np", "PUT", Who::Open, When::Always),
    ("/v2/pair/:np", "GET", Who::Open, When::Always),
    ("/v2/pair/:np", "DELETE", Who::Signed, When::Always),
    ("/v2/pair/:np/response", "PUT", Who::Signed, When::Always),
    ("/v2/pair/:np/response", "GET", Who::Open, When::Always),
    ("/v2/pair/:np/confirm", "PUT", Who::Open, When::Always),
    ("/v2/pair/:np/confirm", "GET", Who::Open, When::Always),
    ("/v2/pair/:np/grant", "PUT", Who::Signed, When::Always),
    ("/v2/pair/:np/grant", "GET", Who::Open, When::Always),
    ("/v2/accounts/:aid/totp", "GET", Who::Unmarked, When::Totp),
    ("/v2/accounts/:aid/totp", "PUT", Who::Signed, When::Totp),
    ("/v2/accounts/:aid/totp", "DELETE", Who::Signed, When::Totp),
    ("/v2/accounts/:aid/totp/verify", "POST", Who::Unmarked, When::Totp),
    ("/v2/accounts/:aid/sessions/end", "POST", Who::Unmarked, When::Totp),
    ("/v2/accounts/:aid/sessions/token", "PUT", Who::Signed, When::Totp),
    ("/v1/roots/:rid", "GET", Who::Open, When::Roots),
    ("/v1/roots/:rid", "PUT", Who::Open, When::Roots),
    ("/v1/roots/:rid", "DELETE", Who::Open, When::Roots),
    ("/v1/roots/:rid/claim", "POST", Who::Signed, When::Roots),
];

/// The handler of one entry of `ROUTES`.
fn handler(app: &Arc<App>, path: &str, method: &str) -> MethodRouter<Arc<App>> {
    let codes = || DefaultBodyLimit::max(TOTP_BODY);
    match (path, method) {
        ("/v1/health", "GET") => {
            let health = app.clone();
            get(move || {
                let open = health.cfg.setup_code.is_some() && health.store.account_count() < health.cfg.max_accounts;
                let mut info = json!({ "ok": true, "app": "evolve-drive-node", "pairing": evolve_drive_core::pair::PROTOCOL, "registration": if open { "setup-code" } else { "closed" } });
                if health.cfg.totp {
                    info["auth"] = json!(["totp-1"]);
                }
                async move { Json(info) }
            })
        }
        ("/v1/accounts/:aid", "PUT") => put(register),
        ("/v1/accounts/:aid/keyring", "GET") => get(get_keyring),
        ("/v1/accounts/:aid/keyring", "PUT") => put(put_keyring.layer(DefaultBodyLimit::max(MAX_KEYRING_BODY))),
        ("/v1/accounts/:aid/keyring/*rest", "ANY") => any(nothing_below),
        ("/v1/accounts/:aid/devices", "GET") => get(list_devices),
        ("/v1/accounts/:aid/devices", "POST") => post(add_device_recovery),
        ("/v1/accounts/:aid/devices/:dev", "DELETE") => delete(revoke_device),
        ("/v1/accounts/:aid/blobs/:id", "PUT") => put(put_blob),
        ("/v1/accounts/:aid/blobs/:id", "GET") => get(get_blob),
        ("/v1/accounts/:aid/updates", "POST") => post(post_update),
        ("/v1/accounts/:aid/updates", "GET") => get(get_updates),
        ("/v1/accounts/:aid/updates/head", "GET") => get(updates_head),
        ("/v2/pair/:np", "PUT") => put(pair_put),
        ("/v2/pair/:np", "GET") => get(pair_get),
        ("/v2/pair/:np", "DELETE") => delete(pair_burn),
        ("/v2/pair/:np/response", "PUT") => put(response_put),
        ("/v2/pair/:np/response", "GET") => get(response_get),
        ("/v2/pair/:np/confirm", "PUT") => put(confirm_put),
        ("/v2/pair/:np/confirm", "GET") => get(confirm_get),
        ("/v2/pair/:np/grant", "PUT") => put(grant_put),
        ("/v2/pair/:np/grant", "GET") => get(grant_get),
        ("/v2/accounts/:aid/totp", "GET") => get(totp_status),
        ("/v2/accounts/:aid/totp", "PUT") => put(totp_put.layer(codes())),
        ("/v2/accounts/:aid/totp", "DELETE") => delete(totp_delete.layer(codes())),
        ("/v2/accounts/:aid/totp/verify", "POST") => post(totp_verify.layer(codes())),
        ("/v2/accounts/:aid/sessions/end", "POST") => post(sessions_end.layer(codes())),
        ("/v2/accounts/:aid/sessions/token", "PUT") => put(sessions_token.layer(codes())),
        ("/v1/roots/:rid", "GET") => get(get_root),
        ("/v1/roots/:rid", "PUT") => put(put_root.layer(DefaultBodyLimit::max(MAX_ROOT_ENVELOPE))),
        ("/v1/roots/:rid", "DELETE") => delete(delete_root),
        ("/v1/roots/:rid/claim", "POST") => post(claim_root.layer(DefaultBodyLimit::max(MAX_CLAIM_BODY))),
        _ => unreachable!("{method} {path} is in ROUTES without a handler"),
    }
}

fn router(app: Arc<App>) -> Router {
    let on = |w: When| match w {
        When::Always => true,
        When::Totp => app.cfg.totp,
        When::Roots => app.cfg.roots,
    };
    let mut r = Router::new();
    let mut done: Vec<&str> = Vec::new();
    for &(path, ..) in ROUTES {
        if done.contains(&path) {
            continue;
        }
        done.push(path);
        let methods = ROUTES.iter().filter(|x| x.0 == path && on(x.3)).fold(None, |mr: Option<MethodRouter<Arc<App>>>, x| {
            let h = handler(&app, path, x.1);
            Some(match mr {
                Some(mr) => mr.merge(h),
                None => h,
            })
        });
        if let Some(methods) = methods {
            r = r.route(path, methods);
        }
    }
    let web = app.cfg.web_dir.as_ref().map(ServeDir::new);
    if app.cfg.roots {
        r = r.fallback(move |req: axum::extract::Request| unknown_path(web.clone(), req));
    } else if let Some(web) = web {
        r = r.fallback_service(web);
    }
    // The same policy as the hosted site; it applies to the node's own pages and API replies.
    r = r
        .layer(SetResponseHeaderLayer::if_not_present(HeaderName::from_static("content-security-policy"), HeaderValue::from_static(CSP)))
        .layer(SetResponseHeaderLayer::if_not_present(HeaderName::from_static("x-content-type-options"), HeaderValue::from_static("nosniff")))
        .layer(DefaultBodyLimit::max(MAX_BODY))
        // a body that stalls is dropped, then the whole request has a ceiling
        .layer(RequestBodyTimeoutLayer::new(app.cfg.body_idle_timeout))
        .layer(TimeoutLayer::with_status_code(StatusCode::REQUEST_TIMEOUT, REQUEST_TIMEOUT))
        .layer(ConcurrencyLimitLayer::new(MAX_CONCURRENT))
        // outermost: the per-client limits run before any permit is taken or body read
        .layer(axum::middleware::from_fn_with_state(app.clone(), guard));
    // Same origin by default (no CORS headers at all). `--origin` lists sites allowed to call this node.
    if !app.cfg.origins.is_empty() {
        let origins: Vec<HeaderValue> = app.cfg.origins.iter().filter_map(|o| o.parse().ok()).collect();
        // the keyring version header must be readable by those pages (Change passphrase)
        let exposed = [HeaderName::from_static(KEYRING_VERSION_HEADER)];
        r = r.layer(CorsLayer::new().allow_origin(AllowOrigin::list(origins)).allow_methods(Any).allow_headers(Any).expose_headers(exposed));
    }
    r.with_state(app)
}

/// A running node. Dropping it stops the server.
pub struct NodeHandle {
    pub addr: SocketAddr,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl NodeHandle {
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for NodeHandle {
    fn drop(&mut self) {
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Starts the node on its own thread. Pass `127.0.0.1:0` in tests for a free port.
pub fn spawn(cfg: Config, bind: SocketAddr) -> std::io::Result<NodeHandle> {
    if let Some(c) = &cfg.setup_code {
        let n = normalize_code(c);
        let mut distinct: Vec<char> = n.chars().collect();
        distinct.sort_unstable();
        distinct.dedup();
        if n.chars().count() < MIN_SETUP_CODE || distinct.len() < 6 {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("the setup code must have at least {MIN_SETUP_CODE} characters and not be a repeated pattern")));
        }
    }
    let app = Arc::new(App { store: Arc::new(Store::open(&cfg.dir)?), cfg, pairs: Mutex::new(HashMap::new()), limiter: Limiter::default(), seen: Mutex::new(Replay::default()), touched: Mutex::new(HashMap::new()), inflight: Mutex::new(HashMap::new()), grants: Mutex::new(HashMap::new()) });
    let listener = std::net::TcpListener::bind(bind)?;
    listener.set_nonblocking(true)?;
    let addr = listener.local_addr()?;
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let thread = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        rt.block_on(async move {
            let l = tokio::net::TcpListener::from_std(listener).unwrap();
            let _ = axum::serve(l, router(app).into_make_service_with_connect_info::<SocketAddr>()).with_graceful_shutdown(async { let _ = rx.await; }).await;
        });
    });
    Ok(NodeHandle { addr, stop: Some(tx), thread: Some(thread) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv6_clients_share_one_key_per_64() {
        let h = HeaderMap::new();
        let a: SocketAddr = "[2001:db8:1:2:aaaa:bbbb:cccc:dddd]:1".parse().unwrap();
        let b: SocketAddr = "[2001:db8:1:2:1::9]:2".parse().unwrap();
        let c: SocketAddr = "[2001:db8:1:3::1]:2".parse().unwrap();
        assert_eq!(client_key(a, &h), client_key(b, &h));
        assert_ne!(client_key(a, &h), client_key(c, &h));
        // a public peer cannot choose its own key with x-forwarded-for
        let mut f = HeaderMap::new();
        f.insert("x-forwarded-for", HeaderValue::from_static("9.9.9.9"));
        let public: SocketAddr = "8.8.8.8:5".parse().unwrap();
        assert_eq!(client_key(public, &f), "8.8.8.8");
        let proxy: SocketAddr = "172.17.0.1:5".parse().unwrap();
        assert_eq!(client_key(proxy, &f), "9.9.9.9");
        assert_eq!(client_key(proxy, &HeaderMap::new()), "172.17.0.1");
    }

    #[test]
    fn limiter_is_bounded() {
        let l = Limiter::default();
        for i in 0..LIMITER_MAX + 500 {
            l.allow(&format!("k{i}"), 5);
        }
        assert!(l.0.lock().unwrap().map.len() <= LIMITER_MAX + 1);
        // past the cap, new clients share one bucket
        let denied = (0..10).filter(|_| !l.allow("brand-new", 5)).count();
        assert!(denied >= 5);
    }

    #[test]
    fn replay_map_is_capped_expires_and_looks_up_directly() {
        let mut r = Replay::default();
        assert!(r.check(1000, "acct", "s1").is_ok());
        assert_eq!(r.check(1001, "acct", "s1").err().map(|e| e.0), Some(StatusCode::CONFLICT));
        // one account cannot fill the map
        for i in 0..SEEN_MAX_PER_ACCOUNT {
            let _ = r.check(1000, "acct", &format!("x{i}"));
        }
        assert_eq!(r.check(1000, "acct", "over").err().map(|e| e.0), Some(StatusCode::TOO_MANY_REQUESTS));
        assert!(r.check(1000, "other", "o1").is_ok(), "another account is unaffected");
        // everything expires with the window
        assert!(r.check(1000 + SEEN_WINDOW + 1, "acct", "s1").is_ok());
        assert!(r.seen.len() <= 2 && r.order.len() == r.seen.len());
        // the whole map has a hard cap too
        let mut r = Replay::default();
        for i in 0..SEEN_MAX as u64 + 10 {
            let _ = r.check(5, &format!("a{}", i / 1000), &format!("s{i}"));
        }
        assert!(r.seen.len() <= SEEN_MAX);
    }
}
