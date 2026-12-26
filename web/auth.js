// Remember (Labs, "evd.labs.remember"): how long this device stays signed in. See docs/DESIGN.md, "Signing in".
//
// The device key D opens this device's keys (device seal v2, localStorage "evd.device"). To survive a refresh, D is kept
// wrapped (AES-256-GCM, random 96-bit IV) under W, a non-extractable WebCrypto key in IndexedDB "evd-session". The record
// goes to sessionStorage "evd.session" for "this tab only", to "evd-session" otherwise, and carries its time: a lock
// writes "evd.lockedAt", and a record made before the last lock is refused, also in a tab that missed the lock. Scripts
// of the same address can still use W, which is why "Until I log out" and "Until I close the browser" are offered only
// where Drive has its address to itself. Nothing secret is written in the clear, sent on the channel, or logged; D
// reaches the page only as bytes, which the caller zeroes.
//
// With a passkey (web/passkey.js) and "Open with a tap instead of the passphrase", the record holds only the passphrase
// share P instead of D (a "tap record"): P opens nothing without a tap, so the record outlives a lock, the idle limit and
// the browser closing, and each new load opens with a tap and no passphrase.

export const LABS = 'evd.labs.remember';
const SETTINGS = 'evd.remember', ACTIVE = 'evd.active', LOCKED = 'evd.lockedAt', TAB = 'evd.session', DB = 'evd-session', PENDING = 'evd-pending';
// Cookies ignore the port, so on localhost Drives on other ports would share one: the name carries the port.
const COOKIE = `evd_open${location.port ? `_${location.port}` : ''}`;
const SLACK = 5000; // a time further ahead than this was not written by a Drive tab of this browser
export const IDLE_MINUTES = [1, 5, 10, 30, 60];
const MODES = ['auto', 'never', 'idle', 'close', 'ask'];

export const labsOn = () => localStorage.getItem(LABS) === 'on';

/** This device's choice, `{ mode, idle, tap }` (idle in minutes; tap: open with a passkey tap). Kept per browser, never synced. */
export function settings() {
  let s = null;
  try { s = JSON.parse(localStorage.getItem(SETTINGS)); } catch { /* unreadable: the default */ }
  return { mode: s && MODES.includes(s.mode) ? s.mode : 'auto', idle: s && IDLE_MINUTES.includes(s.idle) ? s.idle : 10, tap: !!s && s.tap === true };
}
// "tap" is written only when chosen, so without passkeys the setting reads as before
export const saveSettings = ({ mode, idle, tap }) => localStorage.setItem(SETTINGS, JSON.stringify(tap ? { mode, idle, tap } : { mode, idle }));

// ---- where Drive runs decides what it may remember ----
// Built in: the address published for Drive alone. Self-hosters list theirs in hosts.json next to the page.
const BUILT_IN = ['drive.evolvetech.dev'];
let where = null;
/**
 * `{ kind, listed }`. kind: 'dedicated' when no other app shares this page's address (localhost, a host built in or
 * listed in hosts.json, or a node serves the page); 'shared' when the checks say so; 'unknown' when a check could not be
 * made (no network, a server error): then nothing is resumed, kept or deleted. listed: the hosts in hosts.json, for the
 * note. Asked once per page load, again after 'unknown'.
 */
export function origin() {
  if (where) return where;
  const p = (where = (async () => {
    const host = location.hostname;
    let listed = [], unknown = false;
    try {
      const r = await fetch(new URL('hosts.json', location.href), { cache: 'no-store', redirect: 'manual' });
      if (r.ok) {
        let list = null;
        try { list = await r.json(); } catch { /* not a list: none */ }
        if (Array.isArray(list)) listed = list.filter((x) => typeof x === 'string');
      } else if (r.status >= 500) unknown = true;
    } catch { unknown = true; }
    if (host === 'localhost' || BUILT_IN.includes(host) || listed.includes(host)) return { kind: 'dedicated', listed };
    try {
      const r = await fetch(`${location.origin}/v1/health`, { cache: 'no-store', redirect: 'manual', signal: AbortSignal.timeout(4000) });
      if (r.ok) {
        let j = null;
        try { j = await r.json(); } catch { /* a page, not a node */ }
        if (j && j.app === 'evolve-drive-node') return { kind: 'dedicated', listed };
      } else if (r.status >= 500) unknown = true;
    } catch { unknown = true; }
    return { kind: unknown ? 'unknown' : 'shared', listed };
  })());
  p.then((o) => { if (o.kind === 'unknown' && where === p) where = null; });
  return p;
}
export const originKind = async () => (await origin()).kind;

/**
 * What the choice means here: `mode` 'never', 'close', 'idle', 'tab' (this tab only) or 'ask'; `store`, where the
 * record goes ('idb', 'tab', or null for none); `idleMs`, the idle limit (0: none); `unknown`, the address could not be
 * checked. On a shared address every mode keeps the record in this tab only, and "never" and "close" become "this tab".
 */
export function effective(s, kind) {
  const shared = kind !== 'dedicated';
  let mode = s.mode === 'auto' ? (shared ? 'tab' : 'never') : s.mode;
  if (shared && (mode === 'never' || mode === 'close')) mode = 'tab';
  const limit = s.idle * 60000, test = Number(localStorage.getItem('evd.idleMsTest')); // tests may shorten it, never lengthen
  const idleMs = mode === 'idle' ? (test > 0 && test < limit ? test : limit) : 0;
  const store = mode === 'ask' ? null : shared ? 'tab' : 'idb';
  // tap: the caller also needs a passkey on this device (app.js rememberMode)
  return { mode, store, idleMs, minutes: s.idle, unknown: kind === 'unknown', tap: !!s.tap && store === 'idb' };
}

const minutes = (n) => `${n} minute${n === 1 ? '' : 's'}`;
const REOPEN = 'Reopening a closed tab, or a browser that restores your last session, brings it back signed in.';
/** The choice in plain words, for the Sign-in setting. */
export function describe(e) {
  if (e.mode === 'never') return 'You stay signed in on this device until you lock Drive or log out, even after the browser closes. Anyone who can use this computer, or copy its files, can open your drive. Choose a lock time if others use it.';
  if (e.mode === 'close') return 'You stay signed in until you close the browser. If your browser reopens your tabs from last time, you may still be signed in: choose a lock time to be sure.';
  if (e.mode === 'idle') return e.store === 'tab'
    ? `Drive locks after ${minutes(e.minutes)} without use, and when you close this tab. ${REOPEN.replace('.', ' within that time.')}`
    : `Drive locks after ${minutes(e.minutes)} without use, in every tab.`;
  if (e.mode === 'tab') return `You stay signed in until you close this tab. ${REOPEN} Other tabs ask for your passphrase.`;
  return 'Drive asks for your passphrase every time you open it.';
}
/** What happens after unlocking, for the lock screen ('' for "ask", today's behaviour). */
export function unlockNote(e) {
  if (e.unknown) return UNKNOWN;
  if (e.tap) return 'Once unlocked, a new tab, a restart or reopening after Lock takes a tap of your passkey, without the passphrase.';
  if (e.mode === 'never') return 'Once unlocked, this device stays signed in until you lock Drive or log out.';
  if (e.mode === 'close') return 'Once unlocked, you stay signed in until you close the browser.';
  if (e.mode === 'idle') return `Once unlocked, Drive locks after ${minutes(e.minutes)} without use.`;
  if (e.mode === 'tab') return 'Once unlocked, you stay signed in until you close this tab.';
  return '';
}
/** Why the choices that outlive the tab are greyed here. Names the host only when this copy lists one. */
export function sharedNote(listed) {
  return listed.length
    ? `For your safety, staying signed in after this tab closes is only offered at ${listed[0]}, which runs nothing but Drive.`
    : 'For your safety, staying signed in after this tab closes is only offered at an address that runs nothing but Drive, such as your node\'s own address.';
}
export const UNKNOWN = 'Drive could not check this address just now, so it will ask for your passphrase next time.';

// ---- IndexedDB, W and the record ----
const req = (r) => new Promise((ok, fail) => { r.onsuccess = () => ok(r.result); r.onerror = () => fail(r.error); });
/** Whether a database exists, without making it (opening one makes it). */
async function exists(name) {
  try { return (await indexedDB.databases()).some((d) => d.name === name); } catch { return true; }
}
async function withStore(name, store, write, fn) {
  const o = indexedDB.open(name, 1);
  o.onupgradeneeded = () => o.result.createObjectStore(store);
  const db = await req(o);
  try { return await fn(db.transaction(store, write ? 'readwrite' : 'readonly').objectStore(store)); } finally { db.close(); }
}
const kv = (write, fn) => withStore(DB, 'kv', write, fn);

const enc = new TextEncoder();
const aad = (account, mode, marker, t, tap) => enc.encode(`evd-session/v1\n${account}\n${mode}\n${marker}\n${t}${tap ? '\ntap' : ''}`);
const b64 = (u8) => btoa(String.fromCharCode(...u8));
const unb64 = (s) => Uint8Array.from(atob(s), (c) => c.charCodeAt(0));
const hex = (u8) => Array.from(u8, (b) => b.toString(16).padStart(2, '0')).join('');
// W as made below. Anything else found under its name (another app on a shared address can write there) is replaced.
const isW = (w) => w instanceof CryptoKey && w.type === 'secret' && w.extractable === false && w.algorithm.name === 'AES-GCM'
  && w.algorithm.length === 256 && w.usages.includes('encrypt') && w.usages.includes('decrypt');

/** W: made once per address, never extractable. Two tabs making it at once keep the first one stored. */
async function wrapper() {
  const have = await kv(false, (st) => req(st.get('W')));
  if (isW(have)) return have;
  const w = await crypto.subtle.generateKey({ name: 'AES-GCM', length: 256 }, false, ['encrypt', 'decrypt']);
  return kv(true, async (st) => { const cur = await req(st.get('W')); if (isW(cur)) return cur; await req(st.put(w, 'W')); return w; });
}

/**
 * Keeps D (bytes) for `account` as `e` says, replacing any older record; with `e.tap`, P instead (a tap record). The
 * caller zeroes `key` afterwards.
 */
export async function remember(key, account, e) {
  if (e.unknown) return; // not knowing where Drive runs, keep nothing and delete nothing
  await forget();
  if (!e.store || !key) return;
  const w = await wrapper();
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const tap = !!e.tap;
  const marker = e.mode === 'close' && !tap ? hex(crypto.getRandomValues(new Uint8Array(16))) : '';
  const t = Math.max(Date.now(), lockedAt() + 1);
  const ct = new Uint8Array(await crypto.subtle.encrypt({ name: 'AES-GCM', iv, additionalData: aad(account, e.mode, marker, t, tap) }, w, key));
  if (lockedAt() >= t) return; // locked meanwhile (here or in another tab): the record would open nothing, so none is kept
  const rec = { v: 1, account, mode: e.mode, marker, t, iv: b64(iv), ct: b64(ct), ...(tap ? { tap } : {}) };
  if (marker) setCookie(marker);
  if (e.store === 'tab') sessionStorage.setItem(TAB, JSON.stringify(rec));
  else await kv(true, (st) => req(st.put(rec, 'rec')));
}

/** The kept record for `account` if `e` may use it, else null (and it is deleted). See `recall`. */
async function valid(account, e) {
  let rec = null;
  if (e.store === 'tab') { try { rec = JSON.parse(sessionStorage.getItem(TAB)); } catch { /* refused */ } }
  else if (e.store && await exists(DB)) rec = await kv(false, (st) => req(st.get('rec')));
  const tap = !!e.tap; // a tap record holds only P, so the idle limit and the browser closing do not end it
  const ok = rec && rec.v === 1 && rec.account === account && rec.mode === e.mode && typeof rec.iv === 'string' && typeof rec.ct === 'string'
    && (rec.tap === true) === tap
    && Number.isSafeInteger(rec.t) && rec.t > lockedAt() && rec.t <= Date.now() + SLACK
    && (tap || e.mode !== 'close' || (!!rec.marker && cookie() === rec.marker))
    && (tap || !(e.idleMs && idlePast(e.idleMs)));
  if (ok) return rec;
  await forget();
  return null;
}
/**
 * D for `account` from a kept record (bytes the caller zeroes after use), or null; with `e.tap` P from a tap record. A
 * record is refused, and deleted, if it was made before the last lock, the idle time is past, the close marker is
 * missing or different (neither for a tap record), the mode or account changed, or it is not of the kind `e` asks for.
 * With the address unknown nothing is read or deleted.
 */
export async function recall(account, e) {
  if (e.unknown) return null;
  const rec = await valid(account, e);
  if (!rec) return null;
  try {
    const w = (await exists(DB)) ? await kv(false, (st) => req(st.get('W'))) : null; // logged out elsewhere: no W
    if (isW(w)) return new Uint8Array(await crypto.subtle.decrypt({ name: 'AES-GCM', iv: unb64(rec.iv), additionalData: aad(account, e.mode, rec.marker || '', rec.t, rec.tap) }, w, unb64(rec.ct)));
  } catch { /* refused below */ }
  await forget();
  return null;
}
/** Whether a tap record `recall` would take is kept (read without opening it): the page then offers "Open Drive". */
export const tapKept = async (account, e) => !e.unknown && !!e.tap && !!(await valid(account, e));

// The time of the last lock in any tab. Unreadable, or ahead of now (the clock was set back, or another app wrote it),
// counts as a lock now and is stored so: records made before are refused, and new ones work again.
function lockedAt() {
  const v = Number(localStorage.getItem(LOCKED)), now = Date.now();
  if (Number.isFinite(v) && v <= now + SLACK) return v;
  localStorage.setItem(LOCKED, String(now));
  return now;
}
/** Whether any tab locked at or after `t` (a tab that opened its keys at `t` must lock too). */
export const lockedSince = (t) => lockedAt() >= t;

// The shared record; with `dropW` also W, so no record kept in any tab (sessionStorage) can be opened any more.
async function deleteShared(dropW = false) {
  if (await exists(DB)) await kv(true, async (st) => { await req(st.delete('rec')); if (dropW) await req(st.delete('W')); });
}
/** Deletes this tab's record, the shared one and the close cookie. W, the device seal and settings stay. */
export async function forget() {
  sessionStorage.removeItem(TAB);
  clearCookie();
  await deleteShared();
}
/**
 * Lock everywhere, first the parts that need no waiting: the time of this lock (records made before it are refused, also
 * by tabs that missed the message), this tab's record, the cookie and a 'lock' to the other tabs. The returned promise
 * deletes the shared record and, where Drive does not have its address to itself, W: there records live only in tabs,
 * and a tab that missed the lock (with "evd.lockedAt" removed by another app) must not reopen with its own. The next
 * unlock makes a new W.
 */
export function lockAll() {
  localStorage.setItem(LOCKED, String(Date.now()));
  sessionStorage.removeItem(TAB);
  clearCookie();
  tell('lock');
  return (async () => deleteShared((await originKind()) !== 'dedicated'))();
}
/** This tab's record only (when another tab locked: it already deleted the rest). */
export const forgetTab = () => sessionStorage.removeItem(TAB);

/** Log out: the records, W (the whole "evd-session" database), the close cookie and the idle stamp. */
export async function wipe() {
  sessionStorage.removeItem(TAB);
  clearCookie();
  localStorage.removeItem(ACTIVE);
  if (!(await exists(DB))) return;
  await new Promise((ok) => { const r = indexedDB.deleteDatabase(DB); r.onsuccess = r.onerror = () => ok(); setTimeout(ok, 5000); });
}

// ---- "Until I close the browser": a session cookie that is not secret, only a marker the record must match ----
const cookieTail = () => `; path=${location.pathname.replace(/[^/]*$/, '')}; SameSite=Strict${location.protocol === 'https:' ? '; Secure' : ''}`;
function setCookie(v) { document.cookie = `${COOKIE}=${v}${cookieTail()}`; }
function clearCookie() { if (cookie()) document.cookie = `${COOKIE}=; max-age=0${cookieTail()}`; }
function cookie() {
  const c = document.cookie.split('; ').find((x) => x.startsWith(`${COOKIE}=`));
  return c ? c.slice(COOKIE.length + 1) : '';
}

// ---- idle time, shared by every Drive tab through localStorage "evd.active" ----
// The stamp another tab wrote, or null if it cannot be one (not a number, or ahead of now: another app wrote it).
function stamped() {
  const a = Number(localStorage.getItem(ACTIVE));
  return Number.isFinite(a) && a <= Date.now() + SLACK ? a : null;
}
const idlePast = (ms) => { const a = stamped(); return a === null || Date.now() - a > ms; };
let idle = null; // { ms, onIdle, last, wrote, trail, timer } while watching
/**
 * Calls `onIdle` once after `ms` without use in any Drive tab (keys, pointer, wheel, focus; sync does not count). Checks
 * every 30 s at most, when the tab is shown or hidden, and at the first use after the limit (after sleep). Use is
 * written at most every 15 s (sooner for short tests), with a last write after it stops, so no tab locks early.
 * `used`: the person just acted here (typed the passphrase, changed the choice). Otherwise only a tab on screen counts
 * its start as use: one reopened in the background does not extend the time.
 */
export function watchIdle(ms, onIdle, used = false) {
  stopIdle();
  if (!ms) return;
  const shown = used || document.visibilityState === 'visible';
  idle = { ms, onIdle, last: shown ? Date.now() : 0, wrote: 0, trail: 0, timer: 0 };
  if (shown) stamp(true);
  const tick = () => { checkIdle(); if (idle) idle.timer = setTimeout(tick, Math.min(30000, Math.max(250, idle.ms / 4))); };
  idle.timer = setTimeout(tick, Math.min(30000, Math.max(250, ms / 4)));
}
export function stopIdle() {
  if (idle) { clearTimeout(idle.timer); clearTimeout(idle.trail); }
  idle = null;
}
function checkIdle() {
  if (!idle) return;
  if (idle.last > Date.now() + SLACK) idle.last = Date.now(); // the clock was set back: count from now
  const a = stamped(); // a stamp that cannot be real is ignored: this tab's own use still counts
  if (Date.now() - Math.max(a ?? 0, idle.last) > idle.ms) { const f = idle.onIdle; stopIdle(); f(); }
}
function stamp(now) {
  const gap = Math.min(15000, idle.ms / 4), since = Date.now() - idle.wrote;
  const write = () => { if (idle) { localStorage.setItem(ACTIVE, String(idle.last)); idle.wrote = Date.now(); } };
  clearTimeout(idle.trail);
  if (now || since >= gap) write(); else idle.trail = setTimeout(write, gap - since);
}
// Use after the limit (the first touch after the computer slept, before the timer ran) locks rather than counting.
let quiet = false;
for (const t of ['keydown', 'pointerdown', 'pointermove', 'wheel', 'focus', 'click', 'input']) {
  addEventListener(t, () => {
    if (quiet) return;
    if (idle && Date.now() - idle.last > idle.ms) checkIdle();
    if (idle) { idle.last = Date.now(); stamp(false); }
  }, { capture: true, passive: true });
}
document.addEventListener('visibilitychange', checkIdle);
/** Runs `fn` (which may move the focus) without counting it as use: the page putting the focus back after it drew
 *  the list again for a sync is not someone using it, so it must not keep Drive from locking. */
export function withoutUse(fn) {
  quiet = true;
  try { return fn(); } finally { quiet = false; }
}

// ---- other tabs ----
let chan = null;
const channel = () => (chan ||= typeof BroadcastChannel === 'function' ? new BroadcastChannel('evd-auth') : null);
/**
 * Tells the other Drive tabs 'lock', 'unlocked' or 'removed' (Remove this device). No secrets: a fake message from another
 * app on a shared address can only lock a tab with the switch on, or make a tab look for a record.
 */
export function tell(t) { const c = channel(); if (c) c.postMessage({ t }); }
let hearing = false;
/**
 * Calls `fn` with 'lock', 'unlocked' or 'removed' from another tab (a lock also arrives as the change of "evd.lockedAt",
 * in case the channel message is missed), or 'settings' when the choice or the Labs switch changed there.
 */
export function hear(fn) {
  if (hearing) return;
  hearing = true;
  const c = channel();
  if (c) c.onmessage = (ev) => { const t = ev.data && ev.data.t; if (t === 'lock' || t === 'unlocked' || t === 'removed') fn(t); };
  addEventListener('storage', (ev) => {
    if (ev.key === LOCKED) fn('lock');
    else if (ev.key === SETTINGS || ev.key === LABS) fn('settings');
  });
}

// "This tab only": leaving Drive by a link on the page (not Back or the address bar) ends this tab's sign-in, so a page
// opened next in the same tab cannot use it. Links Drive handles itself, new tabs and downloads do not count.
addEventListener('click', (ev) => {
  const a = ev.target instanceof Element ? ev.target.closest('a[href]') : null;
  if (!a || ev.defaultPrevented || ev.ctrlKey || ev.metaKey || ev.shiftKey || ev.altKey || a.target === '_blank' || a.hasAttribute('download')) return;
  const u = new URL(a.href, location.href);
  if (u.origin !== location.origin || u.pathname !== location.pathname) sessionStorage.removeItem(TAB);
});

// ---- unsent changes kept when Drive locks, sealed by the engine (core export_cache) ----
// One entry per tab that locked with changes unsent ("<account>/<random>"), so two tabs never overwrite each other.
/** Keeps them for `account` until an unlock takes them. */
export async function keepPending(account, bytes) {
  await withStore(PENDING, 'cache', true, (st) => req(st.put(bytes, `${account}/${hex(crypto.getRandomValues(new Uint8Array(8)))}`)));
}
/**
 * Takes one entry for `account` out: read and deleted in one step, so each is carried on by exactly one engine (which
 * continues its CRDT peer). Another entry waits for the next unlock in any tab.
 */
export async function takePending(account) {
  if (!(await exists(PENDING))) return null;
  return withStore(PENDING, 'cache', true, async (st) => {
    const c = await req(st.openCursor(IDBKeyRange.bound(`${account}/`, `${account}/￿`)));
    if (!c) return null;
    const v = new Uint8Array(c.value);
    await req(c.delete());
    return v;
  });
}
