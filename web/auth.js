// Remember (Labs, "evd.labs.remember"): how long this device stays signed in. See docs/DESIGN.md, "Signing in".
//
// The device key D opens this device's keys (device seal v2, localStorage "evd.device"). To survive a refresh, D is kept
// wrapped (AES-256-GCM, random 96-bit IV) under W, a non-extractable WebCrypto key in IndexedDB "evd-session". The record
// goes to sessionStorage "evd.session" for "this tab only", to "evd-session" otherwise. Scripts of the same address can
// still use W, which is why "Until I log out" and "Until I close the browser" are offered only where Drive has its address
// to itself. Nothing secret is written in the clear, sent on the channel, or logged; D reaches the page only as bytes,
// which the caller zeroes.

export const LABS = 'evd.labs.remember';
const SETTINGS = 'evd.remember', ACTIVE = 'evd.active', TAB = 'evd.session', DB = 'evd-session', PENDING = 'evd-pending', COOKIE = 'evd_open';
export const IDLE_MINUTES = [1, 5, 10, 30, 60];
const MODES = ['auto', 'never', 'idle', 'close', 'ask'];

export const labsOn = () => localStorage.getItem(LABS) === 'on';

/** This device's choice, `{ mode, idle }` (idle in minutes). Kept per browser, never synced. */
export function settings() {
  let s = null;
  try { s = JSON.parse(localStorage.getItem(SETTINGS)); } catch { /* unreadable: the default */ }
  return { mode: s && MODES.includes(s.mode) ? s.mode : 'auto', idle: s && IDLE_MINUTES.includes(s.idle) ? s.idle : 10 };
}
export const saveSettings = ({ mode, idle }) => localStorage.setItem(SETTINGS, JSON.stringify({ mode, idle }));

// ---- where Drive runs decides what it may remember ----
let kind = null;
/**
 * 'dedicated' when no other app shares this page's address: a node serves the page, its host is listed in hosts.json
 * (next to the page), or it is localhost. Anything else is 'shared', the safe default. Asked once per page load.
 */
export function originKind() {
  return (kind ||= (async () => {
    if (location.hostname === 'localhost') return 'dedicated';
    try {
      const r = await fetch(new URL('hosts.json', location.href), { cache: 'no-store', redirect: 'error' });
      const list = r.ok ? await r.json() : [];
      if (Array.isArray(list) && list.includes(location.hostname)) return 'dedicated';
    } catch { /* no list */ }
    try {
      const r = await fetch(`${location.origin}/v1/health`, { cache: 'no-store', redirect: 'error', signal: AbortSignal.timeout(4000) });
      const j = await r.json();
      if (j && j.app === 'evolve-drive-node') return 'dedicated';
    } catch { /* no node here */ }
    return 'shared';
  })());
}

/**
 * What the choice means here: `mode` 'never', 'close', 'idle', 'tab' (this tab only) or 'ask'; `store`, where the
 * record goes ('idb', 'tab', or null for none); `idleMs`, the idle limit (0: none). On a shared address every mode
 * keeps the record in this tab only, and "never" and "close" become "this tab".
 */
export function effective(s, where) {
  const shared = where !== 'dedicated';
  let mode = s.mode === 'auto' ? (shared ? 'tab' : 'never') : s.mode;
  if (shared && (mode === 'never' || mode === 'close')) mode = 'tab';
  const idleMs = mode === 'idle' ? Number(localStorage.getItem('evd.idleMsTest')) || s.idle * 60000 : 0; // tests shorten it
  return { mode, store: mode === 'ask' ? null : shared ? 'tab' : 'idb', idleMs, minutes: s.idle };
}

const minutes = (n) => `${n} minute${n === 1 ? '' : 's'}`;
/** The choice in plain words, for the Sign-in setting. */
export function describe(e) {
  if (e.mode === 'never') return 'You stay signed in on this device until you lock Drive or log out, even after the browser closes. Anyone who can use this computer, or copy its files, can open your drive. Choose a lock time if others use it.';
  if (e.mode === 'close') return 'You stay signed in until you close the browser. If your browser reopens your tabs from last time, you may still be signed in: choose a lock time to be sure.';
  if (e.mode === 'idle') return `Drive locks after ${minutes(e.minutes)} without use${e.store === 'tab' ? ', and when you close this tab' : ', in every tab'}.`;
  if (e.mode === 'tab') return 'You stay signed in until you close this tab. Other tabs ask for your passphrase.';
  return 'Drive asks for your passphrase every time you open it.';
}
/** What happens after unlocking, for the lock screen ('' for "ask", today's behaviour). */
export function unlockNote(e) {
  if (e.mode === 'never') return 'Once unlocked, this device stays signed in until you lock Drive or log out.';
  if (e.mode === 'close') return 'Once unlocked, you stay signed in until you close the browser.';
  if (e.mode === 'idle') return `Once unlocked, Drive locks after ${minutes(e.minutes)} without use.`;
  if (e.mode === 'tab') return 'Once unlocked, you stay signed in until you close this tab.';
  return '';
}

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
const aad = (account, mode, marker) => enc.encode(`evd-session/v1\n${account}\n${mode}\n${marker}`);
const b64 = (u8) => btoa(String.fromCharCode(...u8));
const unb64 = (s) => Uint8Array.from(atob(s), (c) => c.charCodeAt(0));
const hex = (u8) => Array.from(u8, (b) => b.toString(16).padStart(2, '0')).join('');

/** W: made once per address, never extractable. Two tabs making it at once keep the first one stored. */
async function wrapper() {
  const have = await kv(false, (st) => req(st.get('W')));
  if (have) return have;
  const w = await crypto.subtle.generateKey({ name: 'AES-GCM', length: 256 }, false, ['encrypt', 'decrypt']);
  return kv(true, async (st) => { const cur = await req(st.get('W')); if (cur) return cur; await req(st.put(w, 'W')); return w; });
}

/** Keeps D (bytes) for `account` as `e` says, replacing any older record. The caller zeroes `key` afterwards. */
export async function remember(key, account, e) {
  await forget();
  if (!e.store || !key) return;
  const w = await wrapper();
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const marker = e.mode === 'close' ? hex(crypto.getRandomValues(new Uint8Array(16))) : '';
  const ct = new Uint8Array(await crypto.subtle.encrypt({ name: 'AES-GCM', iv, additionalData: aad(account, e.mode, marker) }, w, key));
  const rec = { v: 1, account, mode: e.mode, marker, iv: b64(iv), ct: b64(ct) };
  if (marker) setCookie(marker);
  if (e.store === 'tab') sessionStorage.setItem(TAB, JSON.stringify(rec));
  else await kv(true, (st) => req(st.put(rec, 'rec')));
}

/**
 * D for `account` from a kept record (bytes the caller zeroes after use), or null. A record is refused, and deleted, if
 * the idle time is past, the close marker is missing or different, or the mode or account changed.
 */
export async function recall(account, e) {
  let rec = null;
  if (e.store === 'tab') { try { rec = JSON.parse(sessionStorage.getItem(TAB)); } catch { /* refused */ } }
  else if (e.store && await exists(DB)) rec = await kv(false, (st) => req(st.get('rec')));
  const ok = rec && rec.v === 1 && rec.account === account && rec.mode === e.mode && typeof rec.iv === 'string' && typeof rec.ct === 'string'
    && (e.mode !== 'close' || (!!rec.marker && cookie() === rec.marker))
    && !(e.idleMs && idlePast(e.idleMs));
  if (ok) {
    try {
      const w = (await exists(DB)) ? await kv(false, (st) => req(st.get('W'))) : null; // logged out elsewhere: no W
      if (w) return new Uint8Array(await crypto.subtle.decrypt({ name: 'AES-GCM', iv: unb64(rec.iv), additionalData: aad(account, e.mode, rec.marker || '') }, w, unb64(rec.ct)));
    } catch { /* refused below */ }
  }
  await forget();
  return null;
}

/** Lock: deletes this tab's record, the shared one and the close cookie. W, the device seal and settings stay. */
export async function forget() {
  sessionStorage.removeItem(TAB);
  clearCookie();
  if (await exists(DB)) await kv(true, (st) => req(st.delete('rec')));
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
const idlePast = (ms) => Date.now() - (Number(localStorage.getItem(ACTIVE)) || 0) > ms;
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
  if (Date.now() - Math.max(Number(localStorage.getItem(ACTIVE)) || 0, idle.last) > idle.ms) { const f = idle.onIdle; stopIdle(); f(); }
}
function stamp(now) {
  const gap = Math.min(15000, idle.ms / 4), since = Date.now() - idle.wrote;
  const write = () => { if (idle) { localStorage.setItem(ACTIVE, String(idle.last)); idle.wrote = Date.now(); } };
  clearTimeout(idle.trail);
  if (now || since >= gap) write(); else idle.trail = setTimeout(write, gap - since);
}
// Use after the limit (the first touch after the computer slept, before the timer ran) locks rather than counting.
for (const t of ['keydown', 'pointerdown', 'pointermove', 'wheel', 'focus', 'click', 'input']) {
  addEventListener(t, () => {
    if (idle && Date.now() - idle.last > idle.ms) checkIdle();
    if (idle) { idle.last = Date.now(); stamp(false); }
  }, { capture: true, passive: true });
}
document.addEventListener('visibilitychange', checkIdle);

// ---- other tabs ----
let chan = null;
const channel = () => (chan ||= typeof BroadcastChannel === 'function' ? new BroadcastChannel('evd-auth') : null);
/** Tells the other Drive tabs 'lock' or 'unlocked'. No secrets: a fake message from another app on a shared address can only lock, or make a tab look for a record. */
export function tell(t) { const c = channel(); if (c) c.postMessage({ t }); }
let hearing = false;
/** Calls `fn` with 'lock' or 'unlocked' from another tab, or 'settings' when the choice or the Labs switch changed there. */
export function hear(fn) {
  if (hearing) return;
  hearing = true;
  const c = channel();
  if (c) c.onmessage = (ev) => { const t = ev.data && ev.data.t; if (t === 'lock' || t === 'unlocked') fn(t); };
  addEventListener('storage', (ev) => { if (ev.key === SETTINGS || ev.key === LABS) fn('settings'); });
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
    const c = await req(st.openCursor(IDBKeyRange.bound(`${account}/`, `${account}/\uffff`)));
    if (!c) return null;
    const v = new Uint8Array(c.value);
    await req(c.delete());
    return v;
  });
}
