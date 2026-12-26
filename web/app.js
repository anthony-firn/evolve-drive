// Evolve Drive web app. All crypto is in the WASM core; this file draws the page and talks to the node.
// The spreadsheet screen (Evolve Grid) is web/sheet.js.
// Page text is only ever set with textContent: file names are user data.
import { openSheet, fileName, importCsvText, csvTabName, MAX_CSV_BYTES } from './sheet.js';
import { icon, openMenu, openMenuAt, onContext, isMenuKey, ask, closeMenu } from './menu.js';
import { LocalStore } from './localstore.js';
import { devicesScreen, signInSection, deviceName } from './devices.js';
import * as auth from './auth.js';
import * as codes from './codes.js';
import * as passkey from './passkey.js';
import init, { Engine, Pairing, Tap, Upload, pairNameplate, recoveryTokenFor, totpKeyFor, totpSetup } from './pkg/evolve_drive_wasm.js';

const CHUNK = 256 * 1024;
const MAX_SYNC_PAGES = 10000; // most update pages one sync reads (as MAX_SYNC_PAGES in crates/node/src/client.rs)
// device: this device's keys, device seal v2. secret and state: what earlier versions kept (the device state v1 with the
// Secret Key in plain text beside it); read only to move a device to v2, see openDevice.
const LS = { node: 'evd.node', device: 'evd.device', secret: 'evd.secretKey', state: 'evd.sealedState', mode: 'evd.mode', local: 'evd.localAccount', labsPass: 'evd.labs.changePassphrase', labsRemember: auth.LABS, endSession: 'evd.endSession', labsCodes: codes.LABS, endToken: 'evd.endToken', labsPasskey: passkey.LABS };
const $app = document.getElementById('app');
const $status = document.getElementById('status');

let engine = null;
let node = '';
let mode = 'node'; // 'node', or 'local' (this browser only, see localstore.js)
let local = null; // the LocalStore in local mode
let cwd = ''; // current folder id, '' is the top level
let pollTimer = null;
let activeSheet = null; // the open spreadsheet screen, if any
// A lock ends the session at once: `epoch` moves, so work started before it ends quietly; node requests in flight are
// aborted; the engine (the keys) is freed. `openedAt`: when this tab last opened the keys.
let epoch = 0;
let aborter = new AbortController();
let openedAt = 0;
const pollMs = () => Number(localStorage.getItem('evd.pollMs')) || 5000; // tests shorten it

// ---- tiny DOM helper ----
function h(tag, attrs = {}, ...kids) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (k.startsWith('on')) e[k] = v;
    else if (v !== false && v != null) e.setAttribute(k, v === true ? '' : v);
  }
  for (const c of kids.flat()) e.append(c instanceof Node ? c : document.createTextNode(String(c)));
  return e;
}
// Each new screen bumps `screen`; the drive list redrawing itself (render) does not. An async step that draws when it
// is done takes sameScreen() before its first await and draws only if that screen is still up, so a late poll tick
// or sync never replaces a screen opened meanwhile (Add a device, Devices...).
let screen = 0;
const sameScreen = () => { const s = screen; return () => s === screen; };
function show(...nodes) {
  const was = document.activeElement, same = was && was !== document.body && $app.contains(was) ? was.id : '';
  screen++; dropTap(); document.getElementById('btn-undo-move')?.remove(); $app.replaceChildren(...nodes);
  arrive(same);
}
// A screen drawn in place of another takes the focus the old one lost with it, so the keyboard goes on from the new
// screen and a screen reader says where it is: the control with the same id when a screen is drawn again (a switch on
// Devices), else what the screen marks data-autofocus (the grid of a spreadsheet), its first field to type in, or its
// heading (on the drive screen: the crumb of the folder shown). A field is described by the text above it. Not when the
// focus is somewhere that was not replaced (a dialog, the theme menu). The page moving the focus is not use for auto-lock.
const FIELD = 'input:not([type=checkbox]):not([type=radio]):not([type=file]):not([type=hidden]):not(:disabled), textarea:not(:disabled)';
function arrive(same = '') {
  if (document.activeElement && document.activeElement !== document.body) return;
  const seen = (e) => !!e && e.getClientRects().length > 0;
  const to = [same && $app.querySelector('#' + CSS.escape(same)), $app.querySelector('[data-autofocus]'),
    [...$app.querySelectorAll(FIELD)].find(seen), $app.querySelector('h2, h3, [aria-current="page"]')].find(seen);
  if (!to) return;
  if (to.matches('h2, h3')) to.tabIndex = -1;
  if (to.matches(FIELD) && !to.hasAttribute('aria-describedby')) {
    // the text between the screen's heading and the field, which the focus skipped (an intro, a warning), is read with it
    const before = (e) => !!(e.compareDocumentPosition(to) & Node.DOCUMENT_POSITION_FOLLOWING);
    const top = [...$app.querySelectorAll('h2, h3')].filter(before).pop();
    const above = [...$app.querySelectorAll('p')].filter((p) => before(p) && (!top || top.compareDocumentPosition(p) & Node.DOCUMENT_POSITION_FOLLOWING) && seen(p) && p.textContent.trim());
    if (above.length) to.setAttribute('aria-describedby', above.map((p) => (p.id ||= `about-${++abouts}`)).join(' '));
  }
  auth.withoutUse(() => to.focus());
}
let abouts = 0; // ids given to text that describes a field
// B from a tap on the lock screen (a Tap, in the engine's memory), so a mistyped passphrase needs no second tap. Freed, and
// so zeroed, when the screen changes, after TAP_HOLD_MS, after TAP_TRIES wrong passphrases, or when the tab is hidden; a
// tap that completes in a tab already hidden is not kept at all (no visibilitychange would come to drop it).
const TAP_HOLD_MS = 60000, TAP_TRIES = 3;
let heldTap = null, tapTimer = 0, tapMisses = 0;
function holdTap(t) {
  dropTap();
  if (!t) return;
  if (document.hidden) { t.free(); return; }
  heldTap = t;
  const test = Number(localStorage.getItem('evd.tapHoldMsTest')); // tests may shorten it, never lengthen
  tapTimer = setTimeout(dropTap, test > 0 && test < TAP_HOLD_MS ? test : TAP_HOLD_MS);
}
function dropTap() { clearTimeout(tapTimer); tapTimer = 0; tapMisses = 0; if (heldTap) { heldTap.free(); heldTap = null; } }
document.addEventListener('visibilitychange', () => { if (document.hidden) dropTap(); });
let sayTimer = 0;
function say(msg, isError = false) {
  $status.textContent = msg; $status.className = isError ? 'error' : '';
  // on a sheet the message is a toast over the grid: it goes away by itself
  clearTimeout(sayTimer);
  if (document.body.classList.contains('wide')) sayTimer = setTimeout(() => { if (document.body.classList.contains('wide')) { $status.textContent = ''; $status.className = ''; } }, isError ? 9000 : 5000);
}
async function guarded(fn) {
  const ep = epoch;
  try { return await fn(); } catch (e) {
    if (ep !== epoch) return; // Drive locked meanwhile: the work was stopped on purpose
    say(String(e && e.message ? e.message : e), true); console.error(e);
  }
}

// ---- node calls ----
const enc = new TextEncoder();
// Raw call to a node over HTTP(S). Signed unless the endpoint is one of the unauthenticated ones.
// An error answer carries `status` and the parsed JSON body as `data`. No redirect is followed: these calls carry
// signatures, the setup code, the recovery token or encrypted data, and a node never redirects its API.
async function nodeCallOnce(method, path, body, { signed = true, raw = false, headers = {} } = {}) {
  const bytes = body == null ? new Uint8Array(0) : body instanceof Uint8Array ? body : enc.encode(JSON.stringify(body));
  const hd = { ...headers };
  if (signed) {
    const a = JSON.parse(engine.sign(method, path, bytes, Math.floor(Date.now() / 1000)));
    Object.assign(hd, { 'x-evd-account': a.account, 'x-evd-device': a.device, 'x-evd-time': a.time, 'x-evd-sig': a.sig });
  }
  const res = await fetch(node + path, { method, headers: hd, body: method === 'GET' || (method === 'DELETE' && body == null) ? undefined : bytes, redirect: 'error', signal: aborter.signal });
  if (!res.ok) {
    let msg = res.status, data = null;
    try { data = await res.json(); msg = (data && data.error) || msg; } catch { /* not json */ }
    const e = new Error(`node: ${msg}`);
    e.status = res.status;
    e.data = data;
    throw e;
  }
  return raw ? new Uint8Array(await res.arrayBuffer()) : res.json();
}
// A node with authenticator codes on asks a device without a mark for a code (401 "code required"): the code prompt
// opens (one for every call waiting), and once the node takes the code the call is made again. `noCode`: the caller
// handles it.
const codeNeeded = (e) => !!e && e.status === 401 && !!e.data && e.data.error === 'code required';
async function nodeCall(method, path, body, opts = {}) {
  try { return await nodeCallOnce(method, path, body, opts); } catch (e) {
    if (!codeNeeded(e) || opts.signed === false || opts.noCode || !engine) throw e;
    await codeRequired();
    return nodeCallOnce(method, path, body, opts);
  }
}
// All sync traffic goes through here. In "this browser" mode the same endpoints are answered by IndexedDB.
async function call(method, path, body, opts = {}) {
  if (mode !== 'local') return nodeCall(method, path, body, opts);
  const bytes = body == null ? new Uint8Array(0) : body instanceof Uint8Array ? body : enc.encode(JSON.stringify(body));
  return local.call(method, path, bytes, opts.raw);
}
const acct = () => `/v1/accounts/${engine.accountId()}`;

let chain = Promise.resolve();
const sync = () => (chain = chain.then(doSync, doSync));
async function flushBlobs() {
  for (const id of engine.pendingBlobIds()) {
    await call('PUT', `${acct()}/blobs/${id}`, engine.pendingBlob(id));
    engine.ackBlob(id);
  }
}
async function doSync() {
  await flushBlobs();
  const u = engine.prepareUpdate();
  if (u) { await call('POST', `${acct()}/updates`, u); engine.ackUpdate(); }
  for (let s = engine.prepareSheetUpdate(); s; s = engine.prepareSheetUpdate()) { await call('POST', `${acct()}/updates`, s); engine.ackSheetUpdate(); }
  // A node that never stops sending pages, or does not move the position forward, is an error, not an endless loop
  // (the same checks as the native client, crates/node/src/client.rs).
  for (let page = 0; ; page++) {
    if (page >= MAX_SYNC_PAGES) throw new Error(`The node kept sending updates after ${MAX_SYNC_PAGES.toLocaleString('en-US')} pages, so sync stopped. Press Sync now to continue.`);
    const cursor = engine.cursor();
    const r = await call('GET', `${acct()}/updates?after=${cursor}`);
    if (!r || !Array.isArray(r.updates)) throw new Error('The node sent a reply this app does not understand, so sync stopped.');
    if (!r.updates.length) break;
    if (!Number.isSafeInteger(r.next) || r.next <= cursor) throw new Error('The node did not move the sync position forward, so sync stopped. If this keeps happening, the node is not working properly.');
    for (const it of r.updates) engine.applyUpdate(Uint8Array.from(atob(it.data), (c) => c.charCodeAt(0)));
    engine.setCursor(r.next);
  }
}

// ---- storage ----
// The Secret Key is never stored in the clear: it is inside the device seal, which the passphrase opens. `sealed`: a seal of
// `engine` already made (and stored) for `passphrase`.
function saveDevice(passphrase, sealed = engine.sealDevice(passphrase)) {
  localStorage.setItem(LS.node, node);
  localStorage.setItem(LS.mode, mode);
  localStorage.setItem(LS.device, sealed);
  localStorage.removeItem(LS.secret);
  localStorage.removeItem(LS.state);
  tapOff(); // new keys, no passkey
}
// "Open with a tap" goes with the last passkey (and with new keys): it would come back by itself with a later one.
function tapOff() { const s = auth.settings(); if (s.tap) auth.saveSettings({ ...s, tap: false }); }
// Passkeys that a removed or replaced seal named open nothing now: the passkey manager is told where the browser can.
const forgetPasskeys = (old) => { for (const s of old) if (s.rp_id === location.hostname) passkey.forget(s.rp_id, s.id); };
// Only this app's own keys: the page may share an origin with other tools. Also ends a remembered sign-in, and the other
// tabs end their session (they hold the keys being removed): with the switch on, a full lock (tabs that are frozen or kept
// for Back check its time when shown again); with it off, the "removed" message only.
const forgetDevice = async () => {
  const on = auth.labsOn(), old = passkey.slots(localStorage.getItem(LS.device));
  for (const k of Object.values(LS)) localStorage.removeItem(k);
  forgetPasskeys(old);
  auth.stopIdle();
  const locked = on ? auth.lockAll().catch(() => {}) : null;
  auth.tell('removed');
  await locked; // before wipe() deletes the database the lock is still writing to
  return auth.wipe();
};

// This device's keys for `pass`. An earlier version kept the device state v1 (evd.sealedState) with the Secret Key in
// plain text beside it (evd.secretKey). While both are here they come first, even if a v2 seal exists too (an older
// version may have written them after it, or a move to v2 was cut short): the unlock opens v1 and moves it to v2 (see
// moveToV2). If the passphrase does not open v1, the v2 seal is tried. The plain key is deleted only once a stored,
// checked v2 seal holds that same Secret Key. Never for a seal with a passkey (see the unlock screen and dropOldState).
function openDevice(pass) {
  const sealed = localStorage.getItem(LS.device), v1 = localStorage.getItem(LS.state), sk = localStorage.getItem(LS.secret);
  if (v1 && sk) {
    let e = null;
    try { e = Engine.unlock(v1, pass, sk); }
    catch (err) {
      if (!sealed) throw err;
      e = Engine.unlockV2(sealed, pass);
      dropPlainKeyIfHeld(e, sk); // this seal already holds that Secret Key (its move to v2 was cut short)
      return e;
    }
    moveToV2(e, pass);
    return e;
  }
  if (sealed) return Engine.unlockV2(sealed, pass);
  throw new Error('This device\'s keys are incomplete, so it cannot be unlocked. Remove this device, then sign in again (on a node: with a code from another device or your Emergency Kit).');
}
// Seals `e` as v2 and checks, before storing it, that the seal opens to the same keys; stores it, reads it back, and only
// then deletes the plain Secret Key. On any failure the plain key stays (the next unlock tries again) and a seal this call
// stored is taken back, but only if it is still the one stored (another tab may have stored its own since).
function moveToV2(e, pass) {
  let wrote = null;
  try {
    const s = e.sealDevice(pass, localStorage.getItem(LS.device)); // the core refuses to seal v2 over a seal with a passkey
    const back = Engine.unlockV2(s, pass);
    const same = back.accountId() === e.accountId() && back.devicePub() === e.devicePub() && back.recoveryToken() === e.recoveryToken();
    back.free();
    if (!same) throw new Error('the new seal does not hold this device\'s keys');
    localStorage.setItem(LS.device, s);
    wrote = s;
    if (localStorage.getItem(LS.device) !== s) throw new Error('the browser did not keep the new seal');
    localStorage.removeItem(LS.secret);
  } catch (err) {
    if (wrote && localStorage.getItem(LS.device) === wrote) localStorage.removeItem(LS.device);
    console.error('This device\'s keys could not be moved to the new format; it tries again at the next unlock:', String((err && err.message) || err));
  }
}
// The plain Secret Key goes once the open engine `e` (from the stored v2 seal) holds the same one: same recovery token.
function dropPlainKeyIfHeld(e, sk) {
  try { if (sk && recoveryTokenFor(sk) === e.recoveryToken()) localStorage.removeItem(LS.secret); } catch { /* not a key: left alone */ }
}
// A device state from an earlier version beside a seal with a passkey (an older version can write one there) opens with
// the passphrase and its plain Secret Key alone. It is never opened or moved there, and goes, with that key, once a tap
// unlock shows the seal holds the same Secret Key, or once a passphrase change is stored on this device (it would still
// open with the old passphrase). One holding another Secret Key is not this device's: it stays. `token`: this drive's
// recovery token (read while the engine is open).
function dropOldState(token) {
  const sk = localStorage.getItem(LS.secret);
  try { if (sk && token && recoveryTokenFor(sk) === token) { localStorage.removeItem(LS.state); localStorage.removeItem(LS.secret); } } catch { /* not a key: left alone */ }
}

// ---- node address ----
// https:// anywhere, or http:// on this computer only (an https page may not call plain http elsewhere).
function checkNodeUrl(u) {
  if (!u) throw new Error('Enter the address of your node, for example https://drive.example.org or http://localhost:8787.');
  let url;
  try { url = new URL(u); } catch { throw new Error('That is not a web address. Use https://... or http://localhost:8787.'); }
  const here = url.hostname === 'localhost' || url.hostname === '127.0.0.1';
  if (url.protocol !== 'https:' && !(url.protocol === 'http:' && here)) throw new Error('Use https:// (or http://localhost for a node on this computer). Browsers block plain http to other machines.');
  if (url.username || url.password || url.search || url.hash || (url.pathname && url.pathname !== '/')) throw new Error('Give only the address, like https://drive.example.org');
  return url.origin;
}
// Asks a node for its public status. Resolves to the info, or null if nothing like a node answers.
async function probeNode(url) {
  try {
    const r = await fetch(`${url}/v1/health`, { signal: AbortSignal.timeout(4000) });
    const j = await r.json();
    return j && j.app === 'evolve-drive-node' ? j : null;
  } catch { return null; }
}

// ---- screens ----
// Said next to every passphrase field that protects this device.
const DEVICE_NOTE = 'On this device your passphrase alone protects your files, so make it a strong one: the device keeps your Secret Key (the long key on your Emergency Kit) locked inside its keys.';
// Plain words first, the technical term after them in small text (a node's own pages and logs use it). Inside a button
// the term goes on a second line (class twoline).
const term = (plain, technical) => [plain, ' ', h('small', { class: 'term' }, technical)];
const SETUP_LABEL = () => term('Setup code, from whoever set up your storage server', '(setup code of the node)');
// A screen's fields in a real form, so Enter in any of them presses its main button. `submit` runs on the submit event
// only: the main button is type="submit" (the first in the form), every other button in it type="button". It never
// navigates: preventDefault, method="dialog" outside a dialog, and the page policy's form-action 'none'.
const form = (submit, ...kids) => {
  const f = h('form', { method: 'dialog', novalidate: true, onsubmit: (ev) => { ev.preventDefault(); oneAtATime(f, submit, f.querySelector('button[type="submit"]')); } }, ...kids);
  return f;
};
// One action at a time in a form: its submit, or another button in it that acts (Pair with the older app anyway). While
// `fn` runs (it returns its promise) the form's main button and the one pressed are disabled and another action is
// ignored, so a held Enter or a double click cannot unlock twice (the first engine left unfreed) or answer one pairing
// code twice.
const busyForms = new WeakSet();
async function oneAtATime(f, fn, ...buttons) {
  if (busyForms.has(f)) return;
  busyForms.add(f);
  const bs = buttons.filter(Boolean), had = bs.find((b) => b === document.activeElement);
  for (const b of bs) b.disabled = true;
  try { await fn(); } finally {
    busyForms.delete(f);
    for (const b of bs) b.disabled = false;
    // a disabled button loses the focus: it gets it back, which is not someone using the page (auto-lock)
    if (had && had.isConnected && document.activeElement === document.body) auth.withoutUse(() => had.focus());
  }
}

async function start() {
  node = localStorage.getItem(LS.node) || '';
  mode = localStorage.getItem(LS.mode) === 'local' ? 'local' : 'node';
  listen(); // whatever the Labs switch says now: another tab may switch it on
  // A plain Secret Key from an earlier version is deleted here only when no v1 state is beside it (nothing it opens);
  // otherwise the next unlock moves it into a v2 seal first (openDevice).
  const v1 = localStorage.getItem(LS.state);
  if (!v1) localStorage.removeItem(LS.secret);
  if (!localStorage.getItem(LS.device) && !v1) return welcomeScreen();
  if (auth.labsOn() && await guarded(resumeSaved)) return;
  unlockScreen();
}

// ---- Remember (Labs: ticked on the Devices screen; see web/auth.js) ----
async function rememberMode() {
  const e = auth.effective(auth.settings(), await auth.originKind());
  e.tap = e.tap && passkey.labsOn() && hasPasskey(); // "Open with a tap" needs a passkey on this device
  return e;
}
const hasPasskey = () => passkey.slots(localStorage.getItem(LS.device)).length > 0;
// the Passkeys section: with the Labs switch on, and on a device that has one (so it can always be removed)
const passkeysShown = () => passkey.labsOn() || hasPasskey();
// A tab that missed a lock (frozen, discarded, kept for Back) locks when it is shown again.
function recheck() { if (engine && auth.labsOn() && auth.lockedSince(openedAt)) guarded(() => lockNow(false, 'Locked in another tab.', { notMine: true })); }
document.addEventListener('visibilitychange', recheck);
document.addEventListener('resume', recheck); // after the browser froze the tab
addEventListener('pageshow', (ev) => { if (ev.persisted) recheck(); });

/** Opens this device from a remembered sign-in, if a valid one is kept. True when it did. */
async function resumeSaved() {
  const here = sameScreen();
  const sealed = localStorage.getItem(LS.device);
  let account = '';
  try { account = JSON.parse(sealed).account; } catch { return false; }
  const e = await rememberMode();
  if (e.unknown) return false; // the address could not be checked: nothing is resumed, nothing deleted
  if (e.tap) { // a tap record holds only P: Drive opens after a tap, without the passphrase
    if (!(await auth.tapKept(account, e)) || !here()) return false;
    tapScreen();
    return true;
  }
  const t0 = Date.now();
  const key = await auth.recall(account, e);
  if (!key) return false;
  if (!here()) { key.fill(0); return false; } // another screen opened meanwhile: it stays
  try { engine = Engine.resume(sealed, key); }
  catch { await auth.forget(); return false; }
  finally { key.fill(0); }
  if (auth.lockedSince(t0)) { dropKeys(); return false; } // a lock landed while this tab was resuming: it wins
  await opened(false, t0);
  return true;
}

/** After the keys are open, with the passphrase or a remembered sign-in (`used`: by the person's action, such as a tap). */
async function opened(withPassphrase, t = 0, used = withPassphrase) {
  const here = sameScreen();
  openedAt = t || Date.now();
  if (mode === 'local') local = await LocalStore.open(engine.accountId());
  await endSessionLeft();
  if (endToken() || (mode !== 'local' && codes.labsOn())) registerOut(); // a new logout token at each unlock (not waited for; 409 when codes are off)
  await restorePending();
  if (auth.labsOn()) {
    const e = await rememberMode();
    if (withPassphrase && e.unknown) say(auth.UNKNOWN);
    else if (withPassphrase) {
      try { await keepSignIn(e); if (e.store === 'idb') auth.tell('unlocked'); }
      catch { say('This browser could not keep you signed in, so Drive will ask for your passphrase next time.', true); }
    }
    auth.watchIdle(e.idleMs, idleLock, used);
  }
  if (here()) await driveScreen(); // not over a screen opened meanwhile (a lock in another tab, a removal)
}

/**
 * Keeps (or drops) the remembered sign-in for the current choice: D, or for "Open with a tap" P (when this session knows
 * it; otherwise nothing is kept, and the next load asks for the passphrase and a tap). They leave the engine only as
 * bytes, zeroed after.
 */
async function keepSignIn(e) {
  if (e.unknown) return;
  const key = e.tap ? engine.passShare() : engine.deviceKey();
  try { await auth.remember(key, engine.accountId(), e); } finally { if (key) key.fill(0); }
}

// Unsent changes kept (sealed) when Drive locks: the next unlock carries them on. Read and deleted in one step, so only
// one engine continues them (it takes over their CRDT peer). Not a Labs feature: data kept earlier is never left behind.
// A failure here never stops the unlock.
async function restorePending() {
  let kept = null;
  try { kept = await auth.takePending(engine.accountId()); } catch { return; } // the browser's store failed: next time
  if (!kept) return;
  try { engine.restoreCache(kept); }
  catch {
    await auth.keepPending(engine.accountId(), kept).catch(() => {}); // still sealed: kept for a later try, never dropped
    say('Changes kept from before the last lock could not be restored this time. They are still kept on this device.', true);
  }
}

/**
 * Ends this tab's session at once: work in flight stops quietly, node requests are aborted, and the engine (the keys) is
 * freed. `seal(engine)` runs just before, to take what must be kept (sealed bytes only). Also for Lock with Labs off.
 */
function dropKeys(seal) {
  epoch++;
  clearInterval(pollTimer);
  closeSheet();
  closeMenu();
  for (const d of document.querySelectorAll('.shade')) d.remove();
  auth.stopIdle();
  aborter.abort(); // also closes a code prompt (its promise rejects)
  aborter = new AbortController();
  codeAsk = null;
  const old = engine;
  engine = null;
  if (old) { if (seal) seal(old); old.free(); }
  say(''); // the last message can name a file or folder ("Moved ...", "Downloading ..."): not on the lock screen
}

/**
 * Lock with Remember on. `here`: this tab decided, so the lock is stamped, the records and cookie go and the other tabs
 * are told, before anything else; otherwise another tab did that already. Then the keys leave memory, and changes not
 * yet sent are kept (sealed by the engine before it is freed) for the next unlock. `why` is said on the lock screen.
 * `out`: Log out. `notMine`: the person did not start this lock here (another tab, a time without use), see unlockScreen.
 */
async function lockNow(here, why = '', { out = false, notMine = false } = {}) {
  // "Open with a tap": the record holds only P, so it outlives the lock. The tab that locks keeps it again after the lock
  // time and tells the other tabs, which then offer the tap (not for Log out).
  const tap = here && !out && engine && auth.labsOn() && auth.settings().tap && passkey.labsOn() && hasPasskey() ? { account: engine.accountId(), share: engine.passShare() } : null;
  const gone = here ? auth.lockAll().catch(() => {}) : auth.forgetTab();
  let kept = null, lost = false;
  dropKeys(auth.labsOn() ? (e) => {
    try { if (e.hasUnsent()) kept = { account: e.accountId(), bytes: e.exportCache() }; } catch { lost = true; }
  } : null);
  unlockScreen(null, { notMine });
  say(why);
  await gone;
  if (tap && tap.share) {
    try {
      const e = await rememberMode();
      if (e.tap) {
        await auth.remember(tap.share, tap.account, e);
        auth.tell('unlocked'); // the other tabs look for it, and offer the tap
        if (!engine && document.getElementById('btn-unlock') && !document.getElementById('pass').value) tapScreen();
      }
    } catch { /* asks for the passphrase next time */ } finally { tap.share.fill(0); }
  }
  if (kept) await auth.keepPending(kept.account, kept.bytes).catch(() => { lost = true; });
  if (lost) say('Some changes had not been sent yet and could not be kept for the next unlock.', true);
}
const idleLock = () => guarded(() => lockNow(true, 'Locked after a time without use.', { notMine: true }));
// Log out, from the drive or the lock screen. With codes (Labs) the node is told too, so it asks this device for a code
// next time: signed from the drive, with the logout token from the lock screen (registerOut). A Log out it does not hear
// now is sent first at the next unlock.
const showLogOut = () => auth.labsOn() || (mode !== 'local' && codes.labsOn());
async function logOut() {
  let told = '';
  if (mode !== 'local' && codes.labsOn()) {
    localStorage.setItem(LS.endSession, engine ? engine.accountId() : 'next');
    told = engine ? await endSessionLeft() : await endWithToken();
  }
  if (engine) await lockNow(true, '', { out: true }); else await auth.lockAll().catch(() => {});
  await auth.wipe();
  say([auth.labsOn() ? 'Logged out. This browser no longer keeps you signed in.' : 'Logged out.',
    told === 'ended' ? 'Your node will ask this device for a code next time.' : told === 'kept' ? 'Your node will ask this device for a code after the next unlock.' : ''].join(' ').trim());
}
/** Sends a Log out the node has not heard yet. 'ended', 'kept' (not heard: sent at the next unlock), 'none' (the node has no codes) or ''. */
async function endSessionLeft() {
  const left = localStorage.getItem(LS.endSession);
  if (!left || mode === 'local' || (left !== 'next' && left !== engine.accountId())) return '';
  return endCall(`/v2/accounts/${engine.accountId()}/sessions/end`, {}, true);
}
/**
 * Log out on the lock screen. The keys are closed there, so nothing can be signed; the page instead sends the logout
 * token this device registered at unlock, which the node takes for one thing only: ending this device's session (its
 * mark). Chosen over asking for the passphrase: Log out must work for someone who does not have it, and the token can
 * do nothing a click on Log out at this device could not.
 */
async function endWithToken() {
  const t = endToken();
  if (!t) return 'kept';
  return endCall(`/v2/accounts/${t.account}/sessions/end`, { device: t.device, token: t.token }, false);
}
/**
 * One Log out call. 'ended'; 'none' (404 or 405: a node without --totp); otherwise 'kept': no answer, 408, 429, a 5xx
 * or any other refusal, so evd.endSession stays and the next unlock sends it signed. Signed, 'ended' and 'none' clear
 * it, and the logout token with it. Unsigned (the token), the node answers {ok} whether or not it ended a session, so
 * that the answer does not tell who is signed in: the token is used up, but evd.endSession stays and the next unlock
 * sends the signed Log out too (harmless when there is nothing left to end).
 */
async function endCall(path, body, signed) {
  let r = 'ended';
  try { await nodeCallOnce('POST', path, body, { signed }); }
  catch (e) { if (!e || (e.status !== 404 && e.status !== 405)) return 'kept'; r = 'none'; }
  if (signed || r === 'none') localStorage.removeItem(LS.endSession);
  localStorage.removeItem(LS.endToken);
  return r;
}
/**
 * The logout token: { account, device, token }. Registered with the node (signed) at each unlock while codes are on,
 * and after a code; the node keeps only its BLAKE3 hash, in this device's mark. It is kept here in plain localStorage on
 * purpose: it can only end this device's session on the node, nothing else (no read, no write, no other device), which
 * anyone at this device can do with Log out anyway; it opens nothing and is not a secret in that sense.
 */
function endToken() {
  try {
    const t = JSON.parse(localStorage.getItem(LS.endToken));
    return t && typeof t.token === 'string' && typeof t.device === 'string' && typeof t.account === 'string' ? t : null;
  } catch { return null; }
}
async function registerOut() {
  if (mode === 'local' || !engine) return;
  const account = engine.accountId(), device = engine.devicePub();
  const token = Array.from(crypto.getRandomValues(new Uint8Array(32)), (b) => b.toString(16).padStart(2, '0')).join('');
  try { await nodeCallOnce('PUT', `/v2/accounts/${account}/sessions/token`, { token }); }
  catch (e) { if (e && (e.status === 409 || e.status === 404)) localStorage.removeItem(LS.endToken); return; } // codes off, or no --totp
  // the node now holds this one: kept even if Drive locked meanwhile (the lock screen needs it), unless the device is gone
  if (localStorage.getItem(LS.device) || localStorage.getItem(LS.state)) localStorage.setItem(LS.endToken, JSON.stringify({ account, device, token }));
}
// Remove this device in another tab: believed only once this device's keys are really gone. The message can arrive
// before this tab sees them go, so their removal is heard too.
function removedElsewhere() {
  if (!engine && !document.getElementById('btn-unlock')) return;
  if (localStorage.getItem(LS.device) || localStorage.getItem(LS.state)) return;
  dropKeys(); auth.forgetTab(); node = ''; welcomeScreen();
  say('This device was removed in another tab.');
}
function listen() {
  addEventListener('storage', (ev) => { if ((ev.key === LS.device || ev.key === LS.state) && ev.newValue === null) removedElsewhere(); });
  auth.hear((t) => guarded(async () => {
    if (t === 'removed') removedElsewhere();
    else if (t === 'settings') {
      if (!engine) return;
      const here = sameScreen();
      if (auth.labsOn()) auth.watchIdle((await rememberMode()).idleMs, idleLock); else auth.stopIdle();
      // the drive's buttons show or hide Log out
      if (here() && !activeSheet && document.getElementById('btn-lock') && !document.querySelector('[data-editing], .menu, .shade')) render();
    } else if (!auth.labsOn()) {
      // switch off: lock messages and lock times are ignored (another app on a shared address can send them)
    } else if (t === 'lock') { if (engine) await lockNow(false, 'Locked in another tab.', { notMine: true }); else auth.forgetTab(); }
    else if (t === 'unlocked') { if (!engine && document.getElementById('btn-unlock')) await resumeSaved(); }
  }));
}
/** The Labs switch. On: this sign-in is kept at once, as the current choice says. Off: it is forgotten everywhere. */
async function setRemember(on) {
  if (!on) { auth.stopIdle(); localStorage.removeItem(LS.labsRemember); await auth.wipe(); return; }
  localStorage.setItem(LS.labsRemember, 'on');
  const e = await rememberMode();
  await keepSignIn(e);
  auth.watchIdle(e.idleMs, idleLock, true);
}
/** A new choice in the Sign-in setting. */
async function applySignIn(s) {
  // "Open with a tap" keeps P, which a session resumed with D alone does not know: the passphrase is asked once
  const share = s.tap && !auth.settings().tap ? engine.passShare() : null;
  if (share) share.fill(0);
  else if (s.tap && !auth.settings().tap) {
    const pass = await passkey.askPassphrase(h, 'Open with a tap keeps a key made from your passphrase on this device (it opens nothing without your passkey), so Drive needs your passphrase once.');
    if (pass == null) throw new Error('Nothing was changed.');
    engine.learnPassShare(localStorage.getItem(LS.device), pass);
  }
  auth.saveSettings(s);
  const e = await rememberMode();
  await keepSignIn(e);
  auth.watchIdle(e.idleMs, idleLock, true);
}
const rememberApi = () => ({ set: setRemember, apply: applySignIn, tap: () => passkey.labsOn() && hasPasskey() });
function signInScreen() {
  clearInterval(pollTimer);
  return guarded(async () => show(h('section', {}, auth.labsOn() ? await signInSection({ h, say, remember: rememberApi() }) : '',
    passkeysShown() ? await passkeySection() : '',
    codes.labsOn() ? h('div', { id: 'codes' }, h('h3', {}, 'Authenticator codes'), h('p', { id: 'codes-local' }, codes.BROWSER_ONLY)) : '',
    h('div', {}, h('button', { id: 'btn-signin-back', onclick: () => driveScreen() }, 'Back')))));
}

// The node address field. Starts empty unless a node answers on this page's own address.
function nodeField() {
  const input = h('input', { id: 'node', type: 'text', value: node, placeholder: 'https://drive.example.org', autocomplete: 'off', spellcheck: 'false' });
  const note = h('p', { class: 'muted', id: 'node-note' }, 'Its web address, as https://... (or http://localhost:8787 if it runs on this computer; browsers block plain http to other machines).');
  nodeFilled = Promise.resolve();
  if (!node && location.protocol.startsWith('http')) {
    nodeFilled = probeNode(location.origin).then((info) => {
      if (info && !input.value) { input.value = location.origin; note.textContent = 'This page comes from a storage server, so its address is filled in.'; }
    });
  }
  return h('div', {}, h('label', { for: 'node' }, term('Address of your storage server', '(your node)')), input, note);
}
// The address field of a node served by this page is filled in once the node has answered. An action that reads the
// field waits for that, so a quick click on "Create" or "Add this device" does not find it empty.
let nodeFilled = Promise.resolve();
async function readNode() { await nodeFilled; node = checkNodeUrl(document.getElementById('node').value.trim()); return node; }


let landOnSheet = false; // after the Emergency Kit, open a new spreadsheet instead of the drive list
function welcomeScreen() {
  mode = 'node';
  landOnSheet = false; // a New spreadsheet started and abandoned must not follow the node path
  show(h('section', {},
    h('p', {}, 'Your files and spreadsheets, kept in sync between your own devices. Everything is encrypted in this page before it is stored, so whoever stores it sees only scrambled data (ciphertext).'),
    // two equal paths, asked as questions: a starting button that looks like the main one sends people who already
    // have a drive into a new, separate one
    h('div', { class: 'choices' },
      h('div', { class: 'choice', id: 'choice-new' },
        h('h2', {}, 'New to Evolve Drive?'),
        h('div', { class: 'choicebtns' },
          h('button', { id: 'btn-start-local', onclick: () => localScreen() }, 'Start in this browser (no setup)'),
          h('button', { id: 'btn-new-sheet', onclick: () => localScreen({ sheet: true }) }, icon('sheet'), 'New spreadsheet')),
        h('p', { class: 'muted' }, 'Try it now. This starts a new drive that lives only in this browser, encrypted. Other devices cannot join until you move it to a storage server (a node). "New spreadsheet" does the same and opens a blank spreadsheet (Evolve Grid) straight away.')),
      h('div', { class: 'choice', id: 'choice-have' },
        h('h2', {}, 'Already have a drive?'),
        h('div', { class: 'choicebtns' }, h('button', { id: 'btn-connect-node', class: 'twoline', onclick: nodeScreen }, term('Use your storage server', 'Connect to your node'))),
        h('p', { class: 'muted' }, 'Sign in to it on this device. Or set up your own storage server (',
          h('a', { href: 'https://github.com/anthony-firn/evolve-drive#run-your-own-node', target: '_blank', rel: 'noopener noreferrer' }, 'setup guide'),
          ') and start a drive there, to use it from all your devices.')))));
}

function localScreen({ sheet = false } = {}) {
  landOnSheet = sheet;
  show(h('section', {},
    h('h2', {}, sheet ? 'Start a spreadsheet in this browser' : 'Start in this browser'),
    h('p', { class: 'muted' }, 'Clearing this site\'s data in your browser deletes the drive. Keep the Emergency Kit and use "Move to a node" when you want backups or a second device.'),
    form(() => guarded(createLocal),
      h('label', { for: 'pass' }, 'Choose a passphrase (8 or more characters)'),
      h('input', { id: 'pass', type: 'password', autocomplete: 'new-password' }),
      h('p', { class: 'muted', id: 'device-note' }, DEVICE_NOTE),
      h('div', {}, h('button', { id: 'btn-create-local', type: 'submit' }, sheet ? 'Create spreadsheet' : 'Create drive'), h('button', { type: 'button', onclick: welcomeScreen }, 'Back')))));
}

function nodeScreen() {
  landOnSheet = false;
  show(h('section', {},
    h('h2', {}, term('Use your storage server', '(your node)')),
    form(() => guarded(createAccount),
      nodeField(),
      h('h3', {}, 'New here'),
      h('label', { for: 'setup-code' }, SETUP_LABEL()),
      h('input', { id: 'setup-code', type: 'text', autocomplete: 'off', spellcheck: 'false' }),
      h('p', { class: 'muted' }, 'Asked once, to create your drive. If you set up the server yourself: the node prints the code in its log when it first starts, and keeps it in its data folder as setup-code.'),
      h('label', { for: 'pass' }, 'Choose a passphrase (8 or more characters)'),
      h('input', { id: 'pass', type: 'password', autocomplete: 'new-password' }),
      h('p', { class: 'muted', id: 'device-note' }, DEVICE_NOTE),
      h('div', {}, h('button', { id: 'btn-create', type: 'submit' }, 'Create drive')),
      h('h3', {}, 'Already have a drive'),
      h('div', {},
        h('button', { id: 'btn-pair-new', type: 'button', onclick: () => guarded(pairNewDevice) }, 'Add this device with a code'),
        h('button', { id: 'btn-recover', type: 'button', onclick: recoverScreen }, 'Use my Emergency Kit'),
        h('button', { type: 'button', onclick: welcomeScreen }, 'Back')))));
}

function newEngine(pass) {
  if (pass.trim().length < 8) throw new Error('Use a passphrase of at least 8 characters.');
  say('Creating keys (this takes a moment)...');
  return Engine.createAccount(pass);
}

async function createAccount() {
  await readNode();
  const code = document.getElementById('setup-code').value.trim();
  const pass = document.getElementById('pass').value;
  if (!code) throw new Error('Enter the node\'s setup code (see its log).');
  say('Checking the node...');
  const info = await probeNode(node);
  if (!info) throw new Error('No Evolve Drive node answers at that address.');
  if (info.registration !== 'setup-code') throw new Error('This node is not accepting new drives (a personal node holds one account).');
  engine = newEngine(pass); openedAt = Date.now();
  engine.setDeviceLabel(defaultLabel());
  await nodeCall('PUT', `/v1/accounts/${engine.accountId()}`, JSON.parse(engine.registrationJson()), { headers: { 'x-evd-setup': code } });
  saveDevice(pass);
  say('');
  kitScreen();
}

async function createLocal() {
  const pass = document.getElementById('pass').value;
  mode = 'local';
  engine = newEngine(pass); openedAt = Date.now();
  local = await LocalStore.open(engine.accountId());
  await local.call('PUT', `/v1/accounts/${engine.accountId()}`, enc.encode(engine.registrationJson()));
  localStorage.setItem(LS.local, engine.accountId());
  node = '';
  saveDevice(pass);
  // Ask the browser not to evict this drive under storage pressure (or Safari's 7-day cleanup).
  let kept = false;
  try { kept = !!(navigator.storage && navigator.storage.persist && await navigator.storage.persist()); } catch { /* not available */ }
  persistNote = kept ? '' : 'Your browser did not promise to keep this drive, so it may be cleared if the device runs low on space. Keep your Emergency Kit and move the drive to a node soon.';
  say('');
  kitScreen();
}

let persistNote = '';
function kitScreen() {
  const where = mode === 'local' ? 'none (this browser only)' : node;
  const text = `Evolve Drive Emergency Kit\nAccount: ${engine.accountId()}\nSecret Key: ${engine.secretKey()}\nNode: ${where}\n\nKeep this somewhere safe and offline. With your passphrase it is the only way back in if you lose every device.\n`;
  const url = URL.createObjectURL(new Blob([text], { type: 'text/plain' }));
  show(h('section', {},
    h('h2', {}, 'Your Emergency Kit'),
    h('p', {}, 'Without your passphrase and this Secret Key nobody can open your files, including us. We cannot reset them.'),
    persistNote ? h('p', { id: 'persist-note', class: 'muted' }, persistNote) : '',
    h('div', { class: 'kit' },
      h('div', {}, 'Account ', h('code', { id: 'kit-account' }, engine.accountId())),
      h('div', {}, 'Secret Key ', h('code', { id: 'kit-secret', class: 'big' }, engine.secretKey()))),
    h('p', {}, h('a', { href: url, download: 'evolve-drive-emergency-kit.txt', id: 'kit-download' }, 'Download the kit')),
    h('label', {}, h('input', { type: 'checkbox', id: 'kit-saved' }), ' I have saved my Emergency Kit'),
    h('button', { id: 'btn-kit-continue', onclick: () => { if (document.getElementById('kit-saved').checked) { URL.revokeObjectURL(url); const sheet = landOnSheet; landOnSheet = false; driveScreen({ newSheet: sheet }); } else say('Tick the box once you have saved the kit.', true); } }, 'Continue')));
}

const lockedLine = () => h('p', {}, mode === 'local' ? 'Locked. Stored in this browser only.' : ['Locked. Storage server ', h('small', { class: 'term' }, '(node)'), ': ', h('code', {}, node)]);
// On the lock screen of a device with a passkey: the way in without it.
const lostLine = () => h('p', { class: 'muted', id: 'passkey-lost' }, passkey.LOST, ' ',
  h('button', { id: 'btn-passkey-kit', class: 'link', onclick: () => (mode === 'local' ? localKitScreen() : recoverScreen({ lost: true })) }, 'Use my Emergency Kit'));
/**
 * `held`: a Tap already made on the screen before (its record could not be used), so the passphrase is enough now.
 * `notMine`: a lock this person did not start here (another tab, a time without use). It can come while they type in a
 * cell or a dialog, so the first line takes the focus, not the passphrase field: the next keys go nowhere and Enter
 * tries no passphrase. One Tab reaches the field. A lock they started (Lock, Log out) puts the focus in the field.
 */
function unlockScreen(held = null, { notMine = false } = {}) {
  const note = h('p', { class: 'muted', id: 'remember-unlock' });
  if (auth.labsOn()) rememberMode().then((e) => { note.textContent = auth.unlockNote(e); });
  const tapToo = hasPasskey();
  const line = lockedLine();
  if (notMine) { line.tabIndex = -1; line.dataset.autofocus = ''; }
  show(h('section', {},
    line,
    form(() => guarded(async () => {
      const pass = document.getElementById('pass').value, sealed = localStorage.getItem(LS.device);
      if (!passkey.needsPasskey(sealed)) {
        say('Unlocking...');
        engine = openDevice(pass);
      } else {
        // only the seal opens a device with a passkey, with a tap: a device state from an earlier version beside it is
        // never opened or moved here (that would seal v2 over the passkey); it goes after the tap (dropOldState)
        let t = heldTap;
        if (!t) {
          say('Tap your passkey...');
          t = await tapFor(sealed);
          if (!document.getElementById('btn-unlock')) { t.free(); return; } // another screen opened meanwhile
        }
        say('Unlocking...');
        // a wrong passphrase keeps the tap for the next try, TAP_TRIES times at most (and not in a hidden tab: holdTap)
        try { engine = Engine.unlockWithTap(sealed, pass, t); } catch (err) { if (t !== heldTap) holdTap(t); if (++tapMisses >= TAP_TRIES) dropTap(); throw err; }
        if (t === heldTap) dropTap(); else t.free();
        dropOldState(engine.recoveryToken());
      }
      // "Unlocking..." stays while the drive opens (its first sync waits for the node), so a disabled Unlock is explained
      await opened(true);
      if ($status.textContent === 'Unlocking...') say('');
    }),
      h('label', { for: 'pass' }, 'Passphrase'),
      h('input', { id: 'pass', type: 'password', autocomplete: 'current-password' }),
      tapToo ? h('p', { class: 'muted', id: 'passkey-unlock' }, passkey.ASKS) : '',
      auth.labsOn() ? note : '',
      h('div', {}, h('button', { id: 'btn-unlock', type: 'submit' }, 'Unlock'),
      h('button', { id: 'btn-forget', type: 'button', onclick: () => {
        const msg = mode === 'local'
          ? 'Remove this device\'s keys? The encrypted drive stays in this browser, but you will not be able to open it without the keys. Only do this if you have your Emergency Kit.'
          : 'Remove this device\'s keys? Your files stay on your storage server (node). If this device was ever lost or stolen, its keys may have been copied, and removing them here does not undo that: start a new drive and copy your files into it, because Drive cannot change the keys of an existing drive yet (no key rotation).';
        if (confirm(msg)) { forgetDevice().catch(() => {}); node = ''; welcomeScreen(); }
      } }, 'Remove this device'),
      showLogOut() ? h('button', { id: 'btn-logout-locked', type: 'button', onclick: () => guarded(logOut) }, 'Log out') : '')),
    tapToo ? lostLine() : ''));
  holdTap(held);
}

/** One tap: B of the stored seal, as a Tap kept in the engine's memory. */
async function tapFor(sealed) {
  const r = await passkey.tap(passkey.slots(sealed), location.hostname, aborter.signal, mode === 'local');
  try { return Tap.open(sealed, r.id, r.prf); }
  catch { throw new Error('That passkey does not open this device. Use one you added on this device, or your Emergency Kit.'); }
  finally { r.prf.fill(0); }
}
/** "Open with a tap instead of the passphrase": a tap record (P) is kept, so one tap opens Drive. */
function tapScreen() {
  show(h('section', {},
    lockedLine(),
    h('p', { id: 'passkey-tap' }, passkey.TAP),
    h('div', {}, h('button', { id: 'btn-passkey-tap', class: 'primary', onclick: () => guarded(tapOpen) }, 'Open Drive'),
      h('button', { id: 'btn-passkey-pass', onclick: () => unlockScreen() }, 'Use my passphrase'),
      showLogOut() ? h('button', { id: 'btn-logout-locked', onclick: () => guarded(logOut) }, 'Log out') : ''),
    lostLine()));
}
async function tapOpen() {
  const sealed = localStorage.getItem(LS.device);
  let account = '';
  try { account = JSON.parse(sealed).account; } catch { /* no keys: the record is refused */ }
  say('Tap your passkey...');
  const t0 = Date.now();
  const tap = await tapFor(sealed); // first, while the click still counts as the person's action
  let handed = false; // to the passphrase screen, which keeps it; else freed whatever happens
  try {
    const p = await auth.recall(account, await rememberMode());
    if (p) {
      try { engine = Engine.resumeWithTap(sealed, p, tap); } catch { await auth.forget(); } finally { p.fill(0); }
    }
    if (!engine) { handed = true; unlockScreen(tap); say('Type your passphrase to open Drive.'); return; } // the tap is kept for it
  } finally { if (!handed) tap.free(); }
  if (auth.lockedSince(t0)) { dropKeys(); unlockScreen(); return; } // a lock that landed meanwhile wins
  dropOldState(engine.recoveryToken());
  say('');
  await opened(false, t0, true); // the tap counts as use
}

function recoverScreen({ lost = false } = {}) {
  let account = '';
  if (lost) try { account = JSON.parse(localStorage.getItem(LS.device)).account; } catch { /* typed */ }
  show(h('section', {},
    h('h2', {}, lost ? 'Use your Emergency Kit' : 'Sign in with the Emergency Kit'),
    lost ? h('p', { id: 'passkey-kit-intro' }, 'Your files are safe; this device gets new keys. Type the long key from your Emergency Kit (its Secret Key) and the passphrase that goes with it.')
      : h('p', { class: 'muted', id: 'kit-intro' }, 'Type the account and the long key from your Emergency Kit (the page you saved when you made your drive), and your passphrase.'),
    form(() => guarded(async () => {
      await readNode();
      const acc = document.getElementById('rec-account').value.trim();
      const secret = document.getElementById('rec-secret').value;
      const pass = document.getElementById('rec-pass').value;
      say('Opening keyring...');
      // The node hands out the sealed keyring only against a token derived from the Secret Key; with codes on, also
      // against a grant for one keyring read and one device add, which a code buys (kitCode).
      const token = recoveryTokenFor(secret);
      const at = `${node} ${acc} ${token}`;
      if (!kitHeld || kitHeld.at !== at) kitHeld = { at, sealed: null, grant: '', code: null };
      const held = kitHeld;
      const kitHeaders = () => ({ 'x-evd-recovery': token, ...(held.grant ? { 'x-evd-grant': held.grant } : {}) });
      const kitCall = async (method, path, body) => {
        try { return await nodeCall(method, path, body, { signed: false, headers: kitHeaders() }); } catch (e) {
          if (!codeNeeded(e)) throw e;
          say('');
          const r = await kitCode(acc, token, secret);
          if (!r) { kitHeld = null; throw new Error('Your node asks for a code from your authenticator app before it lets a new device in.'); }
          held.grant = r.grant; held.code = r;
          return nodeCall(method, path, body, { signed: false, headers: kitHeaders() });
        }
      };
      // after a code, a mistyped passphrase does not cost another code: the keyring read is kept for the next try
      held.sealed = held.sealed || await kitCall('GET', `/v1/accounts/${acc}/keyring`, null);
      engine = Engine.recover(acc, JSON.stringify(held.sealed), pass, secret); openedAt = Date.now();
      const d = JSON.parse(engine.recoveredDeviceJson());
      await kitCall('POST', `/v1/accounts/${acc}/devices`, d);
      kitHeld = null;
      const old = passkey.slots(localStorage.getItem(LS.device)); // a seal with passkeys this replaces
      saveDevice(pass);
      forgetPasskeys(old);
      say('');
      await driveScreen();
      if (lost) say('Signed in with your Emergency Kit. This device has new keys: under Devices, revoke its old entry.');
      if (held.code) { afterCode(held.code); registerOut(); }
    }),
      nodeField(),
      h('label', { for: 'rec-account' }, term('Account', '(on your Emergency Kit)')), h('input', { id: 'rec-account', type: 'text', value: account }),
      h('label', { for: 'rec-secret' }, term('The long key on your Emergency Kit', '(Secret Key)')), h('input', { id: 'rec-secret', type: 'text', autocomplete: 'off', spellcheck: 'false' }),
      h('label', { for: 'rec-pass' }, 'Passphrase'), h('input', { id: 'rec-pass', type: 'password' }),
      h('div', {}, h('button', { id: 'btn-recover-go', type: 'submit' }, 'Sign in'), h('button', { id: 'btn-recover-back', type: 'button', onclick: () => { kitHeld = null; if (lost) unlockScreen(); else nodeScreen(); } }, 'Back')))));
}

/** A lost passkey on a browser-only drive: the Kit (Secret Key and passphrase) opens the keyring kept in this browser. */
function localKitScreen() {
  show(h('section', {},
    h('h2', {}, 'Use your Emergency Kit'),
    h('p', { id: 'passkey-kit-intro' }, 'Your files are safe; this device gets new keys. Type the long key from your Emergency Kit (its Secret Key) and your passphrase.'),
    form(() => guarded(async () => {
      const secret = document.getElementById('rec-secret').value, pass = document.getElementById('rec-pass').value;
      let acc = localStorage.getItem(LS.local) || '';
      if (!/^[0-9a-f]{64}$/.test(acc)) try { acc = JSON.parse(localStorage.getItem(LS.device)).account; } catch { /* below */ }
      if (!/^[0-9a-f]{64}$/.test(acc)) throw new Error('This browser does not know which drive to open.');
      say('Opening keyring...');
      const store = await LocalStore.open(acc);
      const reg = await store.registration();
      if (!reg || !reg.sealed_keyring) throw new Error('This browser holds no keyring for this drive, so the Emergency Kit cannot open it here.');
      const e = Engine.recover(acc, JSON.stringify(reg.sealed_keyring), pass, secret);
      // The new seal is stored first, then the registration "Move to a node" sends (it must name the device that signs).
      // If that write fails the seal from before is put back: this browser never holds keys its registration does not
      // name, nor names keys it does not hold, and the Kit can be used again.
      const before = localStorage.getItem(LS.device), old = passkey.slots(before);
      let s = null;
      try {
        s = e.sealDevice(pass);
        localStorage.setItem(LS.device, s);
        if (localStorage.getItem(LS.device) !== s) throw new Error('The browser did not keep the new keys.');
        const dev = JSON.parse(e.recoveredDeviceJson());
        await store.put('meta', 'registration', { ...reg, device_pub: dev.device_pub, cert: dev.cert });
      } catch (err) {
        if (s && before && localStorage.getItem(LS.device) === s) localStorage.setItem(LS.device, before);
        e.free(); throw err;
      }
      engine = e;
      local = store;
      saveDevice(pass, s);
      forgetPasskeys(old);
      say('');
      await opened(true);
      say('Signed in with your Emergency Kit. This device has new keys.');
    }),
      h('label', { for: 'rec-secret' }, term('The long key on your Emergency Kit', '(Secret Key)')), h('input', { id: 'rec-secret', type: 'text', autocomplete: 'off', spellcheck: 'false' }),
      h('label', { for: 'rec-pass' }, 'Passphrase'), h('input', { id: 'rec-pass', type: 'password', autocomplete: 'current-password' }),
      h('div', {}, h('button', { id: 'btn-recover-go', type: 'submit' }, 'Sign in'), h('button', { id: 'btn-recover-back', type: 'button', onclick: () => unlockScreen() }, 'Back')))));
}

// ---- passkeys (Labs; web/passkey.js, docs/DESIGN.md "Signing in") ----
// Writes a new seal only if the stored one is still the one it was made from (another tab may have changed it), reads it
// back, and only then has the engine take on its keys and keeps the sign-in again (the device key changes with the first
// and the last passkey, and with a new passphrase). A seal not stored changes nothing: the engine still holds the stored
// seal's keys. Another tab's write reaches this tab's copy of storage as a task, and a task already waiting can run after
// timers (seen in Chrome: a write made while this tab was busy stretching a passphrase was still not seen after a
// setTimeout 0), so it first waits until this tab is idle, all such tasks done (or 50 ms where the browser cannot say).
// No seal stored is the seal to replace only beside a v1 state (a device whose move to v2 did not finish); otherwise the
// device was removed. After the write it waits again and reads back: another tab may have written at the same moment,
// and the seal written last is the one kept. Remove this device in another tab just before the write leaves this seal
// behind: Remove deletes the node address (browser-only: the mode), which no seal write puts back, so its loss means the
// device was removed, and the seal this tab wrote goes too. The errors say which failed (`elsewhere`, `notKept`, `removed`).
const settled = () => new Promise((ok) => (typeof requestIdleCallback === 'function' ? requestIdleCallback(() => ok(), { timeout: 200 }) : setTimeout(ok, 50)));
const removed = () => !localStorage.getItem(LS.device) && !localStorage.getItem(LS.state); // Remove this device
async function storeSeal(next, from) {
  const ep = epoch;
  const changed = () => Object.assign(new Error('This device\'s keys were changed in another tab. Nothing was changed here: try again.'), { elsewhere: true });
  await settled();
  if (ep !== epoch) throw new Error('Locked.'); // guarded() says nothing for work a lock stopped
  if (localStorage.getItem(LS.device) !== from || removed()) throw changed();
  const mark = mode === 'local' ? LS.mode : LS.node, marked = localStorage.getItem(mark) !== null;
  localStorage.setItem(LS.device, next);
  if (localStorage.getItem(LS.device) !== next) throw Object.assign(new Error('The browser did not keep the new keys.'), { notKept: true });
  await settled();
  if (marked && localStorage.getItem(mark) === null) {
    if (localStorage.getItem(LS.device) === next) localStorage.removeItem(LS.device);
    removedElsewhere(); // now that no keys are left: the keys leave memory, and the start screen says so
    throw Object.assign(new Error('This device was removed.'), { removed: true });
  }
  if (ep !== epoch) throw Object.assign(new Error('Locked.'), { kept: localStorage.getItem(LS.device) === next }); // stored, not taken on
  if (localStorage.getItem(LS.device) !== next) throw changed(); // another tab's seal came after this one: it is kept
  engine.adoptSeal(next);
  if (auth.labsOn()) await keepSignIn(await rememberMode()).catch(() => {});
}
async function addPasskey() {
  if (localStorage.getItem(LS.secret)) throw new Error('This device\'s keys are still being moved to the new format. Lock Drive and unlock it once, then add a passkey.');
  const host = location.hostname;
  const first = !hasPasskey();
  if (first) {
    // the first passkey seals this device's keys under a new salt, so the passphrase is stretched again (core prepare_reseal)
    const pass = await passkey.askPassphrase(h, 'Adding a passkey locks this device\'s keys again, so Drive needs your passphrase once.');
    if (pass == null) return 'Nothing was changed.';
    say('Checking your passphrase (this takes a moment)...');
    engine.prepareReseal(localStorage.getItem(LS.device), pass);
  }
  say('Your browser asks for your passkey, maybe twice: once to make it, once to check it.');
  const r = await passkey.enrol(host, passkey.slots(localStorage.getItem(LS.device)), mode === 'local');
  const from = localStorage.getItem(LS.device); // read again after the taps
  let next;
  try { next = engine.addPasskeySlot(from, host, r.id, r.salt, r.prf, Date.now()); } finally { r.prf.fill(0); }
  if (first) tapOff(); // a choice left from before (an older seal put back) does not come back by itself
  await storeSeal(next, from);
  // the device state of an earlier version would open without the passkey once its Secret Key is typed: it goes now
  localStorage.removeItem(LS.state);
  const e = auth.labsOn() ? await rememberMode() : null;
  return passkey.added(mode === 'local', !e || e.unknown || !e.store ? '' : e.tap ? 'tap' : 'kept');
}
async function removePasskey(id) {
  const from = localStorage.getItem(LS.device);
  const list = passkey.slots(from);
  const last = list.length === 1;
  if (!confirm(last ? 'This device will open with the passphrase alone. Remove this passkey?' : 'Remove this passkey? It will no longer open Drive on this device.')) return;
  const idBytes = Uint8Array.from(id.match(/../g) || [], (x) => parseInt(x, 16));
  if (last) { // sealed again from the passphrase, under a new salt (core prepare_reseal)
    const pass = await passkey.askPassphrase(h, 'This device will open with the passphrase alone, so Drive checks it first.');
    if (pass == null) return;
    say('Checking your passphrase (this takes a moment)...');
    engine.prepareReseal(from, pass);
  }
  const next = engine.removePasskeySlot(from, idBytes);
  await storeSeal(next, from);
  if (last) tapOff(); // after the seal is stored: a seal that could not be stored leaves the setting as it was
  const told = await passkey.forget(list.find((s) => s.id === id).rp_id, id);
  return `Passkey removed. ${last ? 'This device opens with your passphrase alone.' : 'It no longer opens Drive on this device.'}${told ? '' : ' If your passkey manager still lists it, you can delete it there.'}`;
}
async function passkeySection() {
  const { kind, listed } = await auth.origin();
  // the screen is drawn again first (with the new list), then the outcome is said
  const act = (fn) => guarded(async () => { let msg; try { msg = await fn(); } finally { if (engine) await redraw(); } if (msg) say(msg); });
  return passkey.section({ h, kind, listed, local: mode === 'local', slots: passkey.slots(localStorage.getItem(LS.device)),
    add: () => act(addPasskey), remove: (id) => act(() => removePasskey(id)) });
}
// after a passkey change: the screen it was made on, drawn again
const redraw = () => (mode === 'local' ? signInScreen() : showDevices());

// The Emergency Kit sign-in in progress: { at (node, account, token), sealed keyring, grant, code reply }. Back drops it.
let kitHeld = null;
/** The code prompt of an Emergency Kit sign-in: resolves to the node's reply (with the grant), or null for Back. */
function kitCode(acc, token, secret) {
  return codes.askCode(h, { title: 'Your node asks for a code', intro: 'Codes are on for this drive. Type the 6-digit code from your authenticator app.', remember: true, cancel: 'Back', signal: aborter.signal,
    submit: (code, remember) => nodeCallOnce('POST', `/v2/accounts/${acc}/totp/verify`, { key: totpKeyFor(secret), code, remember }, { signed: false, headers: { 'x-evd-recovery': token } }) });
}

// ---- authenticator codes (Labs; web/codes.js, docs/DESIGN.md "Signing in") ----
// One code prompt per browser. Tabs share this device's keys and its mark on the node, so they tell each other
// (BroadcastChannel) when one asks for a code and when the node took it: a tab that meets "code required" while another
// asks waits for that answer, and a prompt already open closes once another tab's code was taken (its calls are then
// made again). Two tabs that start asking at once: the earlier keeps its prompt, the other closes its own and waits. A
// waiting tab offers "Type it here instead" (the asking tab may be closed, frozen or out of sight): its prompt then takes
// over, and one open elsewhere closes. A code typed in two tabs at once is taken once; the other tab sees the refusal
// right after the take and goes on.
const tabs = typeof BroadcastChannel === 'function' ? new BroadcastChannel('evd-codes') : null;
let askedElsewhere = 0; // when another tab last said it asks (0: none now)
let takenElsewhere = 0; // when another tab's code was last taken
let asking = null; // this tab's prompt: { at, id, take, yielded, close }
const tabWaiters = new Set(); // called with true (taken) or false (closed) at another tab's answer
if (tabs) tabs.onmessage = (ev) => {
  const m = ev.data || {};
  if (!engine || mode === 'local' || m.account !== engine.accountId()) return;
  if (m.t === 'asking') {
    askedElsewhere = Date.now();
    if (!asking || asking.yielded) return;
    const theirs = m.take ? 1 : 0, mine = asking.take ? 1 : 0; // a prompt that took over comes first
    if (theirs > mine || (theirs === mine && (m.at < asking.at || (m.at === asking.at && m.id < asking.id)))) {
      asking.yielded = true;
      tellTabs('closed');
      if (asking.close) asking.close();
    } else tellTabs('asking', { at: asking.at, id: asking.id, take: asking.take }); // a tab opened since did not hear this one ask
    return;
  }
  askedElsewhere = 0;
  if (m.t === 'taken') takenElsewhere = Date.now();
  for (const w of [...tabWaiters]) w(m.t === 'taken');
};
const tellTabs = (t, more = {}) => { if (tabs && engine) tabs.postMessage({ t, account: engine.accountId(), ...more }); };
addEventListener('pagehide', () => { if (asking && !asking.yielded) tellTabs('closed'); });
/**
 * Waits for the tab that asks for the code, in a dialog that says so: 'taken' when its code was taken, 'closed' when its
 * prompt closed (or after 10 minutes), 'here' for "Type it here instead"; rejects on a lock.
 */
function otherTab() {
  return new Promise((resolve, reject) => {
    const sig = aborter.signal;
    const shade = h('div', { class: 'shade', 'data-editing': true, id: 'code-elsewhere' });
    const end = (r) => { tabWaiters.delete(done); clearTimeout(timer); sig.removeEventListener('abort', locked); shade.remove(); return r; };
    const done = (taken) => resolve(end(taken ? 'taken' : 'closed'));
    const locked = () => { end(); reject(new Error('Locked.')); };
    const here = h('button', { type: 'button', id: 'btn-code-here', onclick: () => resolve(end('here')) }, 'Type it here instead');
    shade.append(h('div', { class: 'dialog', role: 'dialog', 'aria-modal': 'true' },
      h('p', { id: 'code-elsewhere-text' }, 'Type the code in the other Drive tab that asks for it.'),
      h('p', { class: 'muted' }, 'Closed that tab, or cannot find it? Type the code here instead.'),
      h('div', { class: 'dlg-actions' }, here)));
    document.body.append(shade);
    here.focus();
    const timer = setTimeout(() => done(false), 600000);
    tabWaiters.add(done);
    sig.addEventListener('abort', locked, { once: true });
  });
}

let codeAsk = null; // the code prompt open now: every call that meets "code required" waits for this one
function codeRequired() {
  codeAsk = codeAsk || askOnce().finally(() => { codeAsk = null; });
  return codeAsk;
}
async function askOnce() {
  for (;;) {
    let take = false;
    if (askedElsewhere && Date.now() - askedElsewhere < 600000) {
      const r = await otherTab();
      if (r === 'taken') return;
      take = r === 'here';
    }
    if (await promptCode(take) !== 'yielded') return;
  }
}
const totpPath = () => `/v2/accounts/${engine.accountId()}/totp`;
const verify = (body) => nodeCallOnce('POST', `${totpPath()}/verify`, { key: engine.totpKey(), ...body });
const ASKS = 'Your node asks this device for the code from your authenticator app before it syncs.';
/** The intro of the code prompt: which device turned codes on and when, if the node says (and it does to this device only). */
async function promptIntro() {
  try {
    const s = await nodeCallOnce('GET', totpPath());
    if (!s || s.marked !== false || typeof s.by !== 'string') return ASKS;
    let labels = {};
    try { labels = JSON.parse(engine.deviceLabels()); } catch { /* names not here yet */ }
    const name = s.by === engine.devicePub() ? 'this device' : deviceName(s.by, labels);
    return `${codes.turnedOn(s, name)} ${ASKS}`.trim();
  } catch { return ASKS; }
}
/** This tab's code prompt (`take`: it takes over from another tab's). Resolves once the node took a code (here or in
 * another tab), or 'yielded' when another tab's prompt comes first; rejects (and locks, for Lock) otherwise. */
async function promptCode(take = false) {
  const ep = epoch, opened = Date.now();
  const me = { at: opened, id: Math.random(), take, yielded: false, close: null };
  asking = me;
  tellTabs('asking', { at: me.at, id: me.id, take });
  try {
    const intro = await promptIntro();
    if (ep !== epoch) throw new Error('Locked.');
    if (me.yielded) return 'yielded';
    let unhook = () => {};
    let r = null;
    try {
      r = await codes.askCode(h, { title: 'Enter the 6-digit code', intro, remember: true, cancel: 'Lock', signal: aborter.signal,
        cancelNote: 'Lock closes Drive on this device until you type a code. Your files stay on your node.',
        elsewhere: (close) => { me.close = close; const w = (taken) => { if (taken) close(); }; tabWaiters.add(w); unhook = () => tabWaiters.delete(w); },
        submit: async (code, remember) => {
          try { return await verify({ code, remember }); }
          catch (e) {
            // the same code was just taken in another tab (the node takes each code once): this device is in
            if (e && e.status === 403 && takenElsewhere >= opened) return { elsewhere: true };
            throw e;
          }
        } });
    } catch (e) { tellTabs('closed'); throw e; } finally { unhook(); }
    if (me.yielded) return 'yielded';
    if (!r) {
      tellTabs('closed');
      if (ep === epoch) { if (auth.labsOn()) await lockNow(true); else { dropKeys(); unlockScreen(); } }
      throw new Error('Locked.');
    }
    if (r.elsewhere) return;
    askedElsewhere = 0;
    tellTabs('taken');
    afterCode(r);
    registerOut();
  } finally { if (asking === me) asking = null; }
}
/** After a code was taken: wrong codes typed since the last right one, and a used recovery code's next step. */
function afterCode(r) {
  if (r.failed || r.elsewhere) say(codes.failedNote(r.failed, r.elsewhere), true);
  if (!r.recovery) return;
  const text = `Recovery code used, ${r.codes_left ? r.codes_left : 'none'} left. Set up your new phone now.`;
  codes.notice(h, text, [{ id: 'btn-phone-later', label: 'Later' }, { id: 'btn-phone-now', label: 'Set up my new phone', primary: true }])
    .then((b) => { if (b === 'btn-phone-now' && engine) guarded(() => enrolCodes(true)); });
}
/**
 * Replacing or turning off codes needs this device to have typed a code in the last 10 minutes (the node's "fresh"):
 * if it has not, a code is asked for here first. `force`: ask even if the node said fresh (its answer just said no).
 */
async function ensureFresh(force = false) {
  const s = await nodeCall('GET', totpPath());
  if (s.fresh && !force) return;
  const r = await codes.askCode(h, { title: 'Enter the 6-digit code', intro: 'To change your codes, type the code your authenticator app shows now, or a recovery code.', signal: aborter.signal,
    submit: (code) => verify({ code, remember: s.remembered !== false }) });
  if (!r) throw new Error('Nothing was changed.');
  if (r.failed || r.elsewhere) say(codes.failedNote(r.failed, r.elsewhere), true);
}
async function withFresh(fn) {
  try { return await fn(); } catch (e) { if (!codeNeeded(e)) throw e; }
  await ensureFresh(true);
  return fn();
}
let otherNames = []; // the other devices' names, as the Devices screen last listed them (for "each will ask once")
async function enrolCodes(replacing) {
  if (replacing) await ensureFresh();
  const host = new URL(node).host;
  clearInterval(pollTimer);
  codes.enrolScreen({ h, show, say, guarded, host, replacing, setup: totpSetup(host), others: otherNames,
    send: (b) => withFresh(() => nodeCall('PUT', totpPath(), { key: engine.totpKey(), ...b }, { noCode: true })),
    done: (msg) => { if (msg) registerOut(); return showDevices().then(() => { if (msg) say(msg); }); } });
}
const codesApi = () => ({
  on: codes.labsOn, set: codes.setLabs,
  section: async (others = []) => {
    otherNames = others;
    const info = await probeNode(node);
    return codes.codesSection({ h, checks: !!(info && Array.isArray(info.auth) && info.auth.includes('totp-1')), others,
      status: () => nodeCall('GET', totpPath()),
      enrol: (replacing) => guarded(() => enrolCodes(replacing)),
      setAsk: (ask) => guarded(async () => {
        await ensureFresh();
        await withFresh(() => nodeCall('PUT', totpPath(), { key: engine.totpKey(), ask }, { noCode: true }));
        say('Saved.');
      }).then(() => showDevices()),
      signOutOthers: () => guarded(async () => {
        await nodeCall('POST', `/v2/accounts/${engine.accountId()}/sessions/end`, { others: true });
        await showDevices();
        say('Signed out. Your other devices ask for a code before they sync again.');
      }),
      turnOff: () => guarded(async () => {
        if (!confirm('Turn off codes? Your node stops asking for them, and your recovery codes stop working.')) return;
        await ensureFresh();
        await withFresh(() => nodeCall('DELETE', totpPath(), { key: engine.totpKey() }, { noCode: true }));
        await showDevices();
        say('Codes are off.');
      }) });
  },
  letIn: async (device, name) => {
    const r = await codes.askCode(h, { title: `Let ${name} in`, intro: 'Type the code your authenticator app shows now. That device can then sync without typing one.', signal: aborter.signal,
      submit: (code) => verify({ code, device }) });
    if (r) say(`${name} can sync now.`);
  },
});

// ---- pairing a new device (PAKE, see docs/DESIGN.md) ----
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const PAIR_FAIL = 'The code did not match, or the messages were changed on the way. Nothing was shared. Start again.';
// Pairing v3 adds ML-KEM; an app from before it speaks v2. v3 codes start with "3" (core pair::V3_MARK): with such a
// code a v2 message means something on the way removed the v3 fields, and nothing is offered. v2 needs an unmarked
// code and the person's choice, and ends after 30 June 2027.
const PAIR_RISK = 'Pairing with it hands over your keys under encryption that a future quantum computer could break: anyone who records this exchange, the node included, might open your whole drive years from now. Update that app (reload its page) and start again. Pair the older way only if you cannot, and only through a node and network you trust. This option ends on 30 June 2027.';
const PAIR_OLDER = `Warning: the other device runs an older Evolve Drive app. ${PAIR_RISK}`;
const PAIR_OLDER_OK = 'Pair with the older app anyway';
const PAIR_FOR_OLDER = `Only if the device that will approve this one runs an older Evolve Drive app. ${PAIR_RISK}`;
const PAIR_DOWNGRADED = 'Pairing stopped: this code was made for post-quantum pairing, but the other side\'s message arrived without it. Most likely your node removed it on the way, or the node is older. Nothing was shared. Update the node, or use one you trust, and start again.';
let pairRun = 0; // a newer pairing (or Cancel) stops the older polling loop

// older: the person chose a code for an approving device with an older app (no "3" mark, accepts a v2 answer)
async function pairNewDevice(older = false) {
  if (!older) await readNode(); // the older-app code is made from the pairing screen, with the node already read
  const me = ++pairRun;
  clearInterval(pollTimer);
  let p;
  for (let tries = 0; ; tries++) { // a taken code is rare (about 1 in 30,000 per live code): pick another
    p = older ? Pairing.forOlderApp(Date.now()) : new Pairing();
    try { await nodeCall('PUT', `/v2/pair/${p.nameplate()}`, JSON.parse(p.requestJson()), { signed: false, headers: { 'x-evd-pair-owner': p.ownerToken() } }); break; }
    catch (e) { if (e.status !== 409 || tries > 5) throw e; }
  }
  const np = p.nameplate();
  const fail = async (msg) => { pairRun++; try { await nodeCall('DELETE', `/v2/pair/${np}`, null, { signed: false, headers: { 'x-evd-pair-owner': p.ownerToken() } }); } catch { /* already gone */ } say(msg, true); nodeScreen(); };
  const cancel = () => { pairRun++; nodeCall('DELETE', `/v2/pair/${np}`, null, { signed: false, headers: { 'x-evd-pair-owner': p.ownerToken() } }).catch(() => {}); };
  const forOlder = () => document.getElementById('pair-confirm').replaceChildren(
    h('p', { class: 'warn', id: 'pair-older' }, PAIR_FOR_OLDER),
    h('div', {}, h('button', { id: 'btn-pair-older', onclick: () => { cancel(); guarded(() => pairNewDevice(true)); } }, 'Make a code for the older app'), h('button', { onclick: () => document.getElementById('pair-confirm').replaceChildren() }, 'Keep this code')));
  show(h('section', {},
    h('h2', {}, 'Add this device'),
    h('p', {}, 'On a device that is already signed in, choose "Add a device" and type this code. It works once and expires in 10 minutes.'),
    older ? [h('p', { class: 'warn', id: 'pair-older-code' }, `This code is for an approving device with an older app. ${PAIR_RISK}`)] : [],
    h('div', { id: 'pair-code', class: 'big' }, p.code()),
    h('p', { class: 'muted', id: 'pair-wait' }, 'Waiting for the other device...'),
    h('div', { id: 'pair-confirm' }),
    h('button', { id: 'btn-pair-cancel', onclick: () => { cancel(); nodeScreen(); } }, 'Cancel'),
    older ? [] : [h('button', { id: 'btn-pair-for-older', onclick: forOlder }, 'The other device has an older app')]));
  const deadline = Date.now() + 10 * 60 * 1000;
  // poll for a step: resolves with its JSON, null when the attempt is over
  const wait = async (path) => {
    while (pairRun === me) {
      if (Date.now() > deadline) { await fail('The code expired. Start again.'); return null; }
      try { return await nodeCall('GET', path, null, { signed: false }); }
      catch (e) { if (e.status === 410) { pairRun++; say('Pairing was cancelled or failed on the other device. Start again.', true); nodeScreen(); return null; } if (e.status !== 404) throw e; }
      await sleep(1500);
    }
    return null;
  };
  guarded(async () => {
    const resp = await wait(`/v2/pair/${np}/response`);
    if (!resp) return;
    let mac; // a v2 answer (no version) is accepted only with a code made for an older app
    try { mac = p.confirm(JSON.stringify(resp)); } catch { await fail(resp.v == null && !older ? PAIR_DOWNGRADED : PAIR_FAIL); return; }
    document.getElementById('pair-wait').textContent = 'Code accepted. Waiting for the other device to finish...';
    await nodeCall('PUT', `/v2/pair/${np}/confirm`, { mac }, { signed: false, headers: { 'x-evd-pair-owner': p.ownerToken() } });
    const grant = await wait(`/v2/pair/${np}/grant`);
    if (!grant) return;
    let e;
    try { e = p.accept(JSON.stringify(grant)); } catch { await fail(PAIR_FAIL); return; }
    pairRun++;
    document.getElementById('pair-wait').textContent = 'Paired. This device now has the keys.';
    document.getElementById('pair-confirm').replaceChildren(form(() => guarded(async () => {
      const pass = document.getElementById('pair-pass').value;
      if (pass.trim().length < 8) { say('Use at least 8 characters.', true); return; }
      engine = e; openedAt = Date.now();
      try { engine.setDeviceLabel(document.getElementById('pair-label').value); } catch { /* the name is optional */ }
      saveDevice(pass);
      await driveScreen();
    }),
      h('label', { for: 'pair-pass' }, 'Choose a passphrase for this device (8 or more characters)'),
      h('input', { id: 'pair-pass', type: 'password', autocomplete: 'new-password' }),
      h('label', { for: 'pair-label' }, 'Name for this device (shown in the Devices list of your other devices; kept inside your encrypted drive)'),
      h('input', { id: 'pair-label', type: 'text', autocomplete: 'off', maxlength: '60', value: defaultLabel() }),
      h('p', { class: 'muted', id: 'device-note' }, DEVICE_NOTE),
      h('div', {}, h('button', { id: 'btn-pair-confirm', type: 'submit' }, 'Finish'))));
  });
}

// ---- drive ----
function allFolders(parent = '', prefix = '', out = []) {
  for (const e of JSON.parse(engine.list(parent || undefined))) {
    if (e.kind !== 'folder') continue;
    out.push({ id: e.id, label: `${prefix}${e.name}` });
    allFolders(e.id, `${prefix}${e.name} / `, out);
  }
  return out;
}

// ---- routes: the address bar holds ids, never names ----
// The page is one static file, so routes live in the fragment (it never reaches a server or its logs):
//   #/            the drive            #/d/<folder id>   a folder
//   #/f/<file id> a file; for a spreadsheet the grid, with ?tab=<tab id>&range=A1 or A1:C9 for the view.
// The fragment is hostile input: a length cap and strict patterns come before anything reaches the core.
const ID_RE = /^\d{1,10}@\d{1,20}$/; // a tree id: counter@peer
const TAB_RE = /^[A-Za-z0-9]{1,32}$/;
const RANGE_RE = /^[A-Z]{1,3}[1-9]\d{0,6}(:[A-Z]{1,3}[1-9]\d{0,6})?$/;
export function parseRoute(hash) {
  const h0 = String(hash || '');
  if (h0.length > 200) return { kind: 'bad' };
  const m = /^#\/(d|f)\/([^?]*)(?:\?(.*))?$/.exec(h0);
  if (!m) return { kind: 'root' };
  if (!ID_RE.test(m[2])) return { kind: 'bad', what: m[1] === 'd' ? 'folder' : 'file' };
  const r = { kind: m[1] === 'd' ? 'folder' : 'file', id: m[2] };
  if (r.kind === 'file' && m[3]) {
    for (const part of m[3].split('&').slice(0, 4)) {
      const [k, v = ''] = part.split('=');
      if (k === 'tab' && TAB_RE.test(v)) r.tab = v;
      else if (k === 'range' && RANGE_RE.test(v)) r.range = v;
    }
  }
  return r;
}
const hashFor = (kind, id, tab, range) => (kind === 'root' ? '#/' : kind === 'folder' ? `#/d/${id}` : `#/f/${id}` + (tab ? `?tab=${tab}${range ? `&range=${range}` : ''}` : ''));
let missing = null; // { what } while the "not in your drive" screen is up
function pushRoute(hash) { if (location.hash !== hash) history.pushState(null, '', hash); }
let routeTimer = 0;
/** The open sheet reports its tab and selection: replaceState, never a history entry per cell move. */
function replaceRoute(id, tab, range) {
  clearTimeout(routeTimer);
  routeTimer = setTimeout(() => { const h2 = hashFor('file', id, tab, range); if (activeSheet && location.hash !== h2) history.replaceState(null, '', h2); }, 250);
}
function goFolder(id, { push = true } = {}) {
  closeSheet(); missing = null; cwd = id || '';
  if (push) pushRoute(hashFor(cwd ? 'folder' : 'root', cwd));
  render();
}
function showMissing(what) {
  closeSheet(); missing = { what };
  show(h('section', { class: 'missing', id: 'missing' },
    h('h2', {}, `This ${what} isn't in your drive (or was deleted)`),
    h('p', { class: 'muted' }, 'The link may be from another drive, or the item was removed or has not synced to this device yet.'),
    h('button', { id: 'btn-missing-back', class: 'primary', type: 'button', onclick: () => goFolder('') }, 'Back to your drive')));
}
function routeResolves() {
  const r = parseRoute(location.hash);
  if (r.kind !== 'file' && r.kind !== 'folder') return false;
  try { engine.get(r.id); return true; } catch { return false; }
}
/** Shows what the address says. Called at start, after unlocking and on Back and Forward. */
function showRoute() {
  const r = parseRoute(location.hash);
  if (r.kind === 'bad') return showMissing(r.what || 'file');
  if (r.kind === 'root') return goFolder('', { push: false });
  let e;
  try { e = JSON.parse(engine.get(r.id)); } catch { return showMissing(r.kind === 'folder' ? 'folder' : 'file'); }
  if (r.kind === 'folder') return e.kind === 'folder' ? goFolder(e.id, { push: false }) : showMissing('folder');
  if (e.kind === 'sheet') { missing = null; return openSheetEntry(e, { route: r }); }
  if (e.kind === 'folder') return goFolder(e.id, { push: false });
  goFolder(e.parent, { push: false }); // another kind of file: show where it is; the list downloads it
  say(`${e.name} is in this folder: open it from the list to download it.`);
}
addEventListener('popstate', () => { if (engine && !document.getElementById('ask-input')) guarded(async () => { showRoute(); startPoll(); }); });

async function driveScreen({ newSheet = false } = {}) {
  clearInterval(pollTimer);
  closeSheet();
  const here = sameScreen();
  await guarded(sync);
  if (!here()) return;
  if (newSheet) {
    // the first-run "New spreadsheet": land in a blank sheet; "Drive" in its bar goes to the list
    await guarded(async () => { const sid = engine.newSheet(undefined, 'Untitled spreadsheet'); await sync(); openSheetEntry(JSON.parse(engine.get(sid))); });
  }
  if (!activeSheet) showRoute();
  startPoll();
}
// The list is drawn again only when it shows an older sync position than the engine has (`drawnAt`): sync brought
// something, also in a sync that failed after applying a page. Not while a menu or dialog is open: then at the first
// tick after it closes.
let drawnAt = -1;
function startPoll() {
  clearInterval(pollTimer);
  pollTimer = setInterval(() => guarded(async () => {
    const here = sameScreen(); // clearInterval does not stop a tick already waiting for sync
    try { await sync(); } finally {
      if (here()) {
        if (activeSheet) activeSheet.refresh();
        else if (missing) { if (routeResolves()) showRoute(); } // the item may have synced since
        else if (engine.cursor() !== drawnAt && !document.querySelector('[data-editing], .menu')) render();
      }
    }
  }), pollMs());
}

function closeSheet() {
  clearTimeout(routeTimer);
  if (activeSheet) activeSheet.destroy();
  activeSheet = null;
  document.body.classList.remove('wide');
}

function openSheetEntry(e, { route = null } = {}) {
  closeSheet(); missing = null;
  if (!route) pushRoute(hashFor('file', e.id));
  cwd = e.parent || '';
  const ctx = { engine: () => engine, id: e.id, name: e.name, h, say, sync: () => sync(), mount: (root) => show(root), mode, initial: route || {},
    back: () => goFolder(cwd),
    setRoute: (tab, range) => replaceRoute(e.id, tab, range),
    link: () => location.origin + location.pathname + hashFor('file', e.id, ctx.tab, ctx.range), // never the query: only the route
    rename: async (n) => { engine.rename(e.id, n); await sync(); const cur = JSON.parse(engine.get(e.id)); ctx.name = cur.name; return cur.name; },
    currentName: () => { try { return JSON.parse(engine.get(e.id)).name; } catch { return ctx.name; } },
    newSheet: () => guarded(async () => { const sid = engine.newSheet(cwd || undefined, 'Untitled spreadsheet'); await sync(); openSheetEntry(JSON.parse(engine.get(sid))); }),
    showDevices: () => showDevices() };
  activeSheet = openSheet(ctx);
}

function crumbs() {
  const parts = [];
  for (let id = cwd; id;) { const e = JSON.parse(engine.get(id)); parts.unshift(e); id = e.parent; }
  const here = (id) => (id === (cwd || '') ? 'page' : null); // the folder shown
  return h('nav', { id: 'crumbs' }, h('a', { href: '#/', 'data-crumb': '', 'aria-current': here(''), onclick: (ev) => { ev.preventDefault(); goFolder(''); } }, 'Drive'),
    ...parts.flatMap((e) => [' / ', h('a', { href: hashFor('folder', e.id), 'data-crumb': e.id, 'aria-current': here(e.id), onclick: (ev) => { ev.preventDefault(); goFolder(e.id); } }, e.name)]));
}

/**
 * Before the drive screen is drawn again: what has the focus, to find it in the new one by its id, its row's data-id
 * (the Actions button or the name) or its crumb, and the scroll position. The returned function puts both back, the
 * focus without scrolling. A control that is gone (its row was deleted, or another folder opened) leaves the focus on
 * the list itself, never on another control, so the next Tab goes on from there.
 */
function keepFocus() {
  const el = document.activeElement, x = scrollX, y = scrollY;
  if (!el || el === document.body || !$app.contains(el) || !document.getElementById('listwrap')) return () => {};
  const row = el.closest('tr[data-id]');
  const find = () => {
    if (el.id) return document.getElementById(el.id);
    if (row) {
      const now = [...$app.querySelectorAll('tr[data-id]')].find((t) => t.dataset.id === row.dataset.id);
      return now && now.querySelector(el.classList.contains('rowmenu') ? '.rowmenu' : '.name');
    }
    if (el.dataset.crumb != null) return [...$app.querySelectorAll('[data-crumb]')].find((a) => a.dataset.crumb === el.dataset.crumb);
    return null;
  };
  return () => {
    if (el.isConnected) return;
    const now = find() || document.getElementById('listwrap');
    if (now) auth.withoutUse(() => now.focus({ preventScroll: true }));
    scrollTo(x, y);
  };
}

const fmtSize = (n) => (n < 1024 ? `${n} B` : n < 1048576 ? `${(n / 1024).toFixed(n < 10240 ? 1 : 0)} KB` : `${(n / 1048576).toFixed(1)} MB`);
const fmtDate = (ms) => (ms ? new Date(ms).toLocaleDateString(undefined, { year: 'numeric', month: 'short', day: 'numeric' }) : '');

const doRename = (e) => guarded(async () => {
  const n = await ask(`Rename ${e.kind === 'folder' ? 'folder' : 'item'}`, e.name, 'Rename');
  if (n == null || !n.trim() || n === e.name) return;
  engine.rename(e.id, n); await syncRender();
});
const doDelete = (e) => guarded(async () => { if (confirm(`Delete ${e.name}?`)) { engine.remove(e.id); await syncRender(); } });
// After a move the status line says where it went, with Undo (which moves it back): the row just leaves the list.
const placeName = (id) => (id ? (allFolders().find((f) => f.id === id) || { label: 'its folder' }).label : 'Drive');
const doMove = (e, to, undo = false) => guarded(async () => {
  const from = e.parent || '', here = sameScreen();
  engine.move(e.id, to || undefined);
  await syncRender();
  if (!here()) return; // another screen opened meanwhile: no Undo there
  say(`Moved ${e.name} ${undo ? 'back ' : ''}to ${placeName(to)}.`);
  if (undo) return;
  const ep = epoch; // a lock or another screen ends it (show() removes the button)
  $status.append(' ', h('button', { id: 'btn-undo-move', type: 'button', class: 'link', onclick: (ev) => {
    const b = ev.currentTarget;
    if (document.activeElement === b) document.getElementById('listwrap')?.focus({ preventScroll: true }); // not lost with it
    b.remove();
    if (ep === epoch) doMove({ ...e, parent: to || '' }, from, true);
  } }, 'Undo'));
});
const doOpen = (e) => { if (e.kind === 'folder') goFolder(e.id); else if (e.kind === 'sheet') openSheetEntry(e); else if (isCsv(e)) openCsv(e); else guarded(() => download(e)); };
// A .csv file opens as a new spreadsheet beside it, made by Grid's Import CSV; the file itself stays as it is.
const isCsv = (e) => e.kind === 'file' && /\.csv$/i.test(e.name);
const opening = new Set(); // ids of .csv files being opened: a double-click makes one spreadsheet, not two
function openCsv(e) {
  if (opening.has(e.id)) return;
  opening.add(e.id);
  guarded(async () => {
    const here = sameScreen();
    if (e.size > MAX_CSV_BYTES) throw new Error('That file is larger than 20 MB, too large to open as a spreadsheet.');
    say(`Opening ${e.name}...`);
    const text = await new Blob(await fileParts(e)).text();
    if (!here()) return;
    const name = e.name.replace(/\.csv$/i, '').trim() || 'Imported';
    const sid = engine.newSheet(e.parent || undefined, name); // beside the file, even if another folder opened meanwhile
    try {
      const blank = JSON.parse(engine.sheetTabs(sid))[0].id;
      const tab = importCsvText(engine, sid, e.name, text);
      engine.sheetDeleteTab(sid, blank); // the spreadsheet holds the file's rows only
      // the import named the tab "Sheet1 (2)" if the file is Sheet1.csv: with the blank tab gone it takes the file's name
      try { engine.sheetRenameTab(sid, tab, csvTabName(e.name)); } catch { /* the import's own name stays */ }
    } catch (err) { engine.remove(sid); throw err; }
    await sync();
    if (!here()) return;
    openSheetEntry(JSON.parse(engine.get(sid)));
    say(`Opened ${e.name} as a new spreadsheet, ${name}. The file itself stays as it was.`);
  }).finally(() => opening.delete(e.id));
}
const doNewFolder = () => guarded(async () => {
  const n = await ask('New folder', '', 'Create'); if (n == null) return;
  engine.mkdir(cwd || undefined, n); await syncRender();
});
const doNewSheet = () => guarded(async () => {
  const n = await ask('New spreadsheet', 'Untitled spreadsheet', 'Create'); if (n == null) return;
  const sid = engine.newSheet(cwd || undefined, n || 'Untitled spreadsheet');
  await sync(); openSheetEntry(JSON.parse(engine.get(sid)));
});
const doUpload = () => document.getElementById('file-input').click();

// the "new here" items, shared by the New button and the menu on empty space
const newItems = () => [
  { id: 'mi-newfolder', label: 'New folder', icon: 'folder', run: doNewFolder },
  { id: 'mi-newsheet', label: 'New spreadsheet', icon: 'sheet', run: doNewSheet },
  { id: 'mi-upload', label: 'Upload files', icon: 'upload', run: doUpload }];
function itemMenu(e) {
  const dests = [{ label: 'Drive (top level)', icon: 'folder', run: () => doMove(e, '') }, ...allFolders().filter((f) => f.id !== e.id).map((f) => ({ label: f.label, icon: 'folder', run: () => doMove(e, f.id) }))];
  return [
    isCsv(e) ? { id: 'mi-open-sheet', label: 'Open as spreadsheet', icon: 'sheet', run: () => openCsv(e) } : null,
    { id: 'mi-open', label: e.kind === 'file' ? 'Download' : 'Open', icon: e.kind === 'file' ? 'download' : e.kind === 'folder' ? 'folder' : 'sheet', run: () => (e.kind === 'file' ? guarded(() => download(e)) : doOpen(e)) },
    { id: 'mi-rename', label: 'Rename', icon: 'edit', hint: 'F2', run: () => doRename(e) },
    { id: 'mi-move', label: 'Move to...', icon: 'move', sub: dests },
    '-', ...newItems(), '-',
    { id: 'mi-delete', label: 'Delete', icon: 'trash', danger: true, hint: 'Del', run: () => doDelete(e) }];
}

function row(e) {
  const open = (ev) => { ev.preventDefault(); doOpen(e); };
  const cls = e.kind === 'folder' ? 'name' : e.kind === 'sheet' ? 'name sheet-link' : isCsv(e) ? 'name csv-link' : 'name';
  const nameCell = e.kind === 'file' && !isCsv(e) ? h('span', { class: cls }, e.name) : h('a', { href: hashFor(e.kind === 'folder' ? 'folder' : 'file', e.id), class: cls, onclick: open }, e.name);
  const more = h('button', { type: 'button', class: 'iconbtn rowmenu', title: `Actions for ${e.name}`, 'aria-label': `Actions for ${e.name}`, 'aria-haspopup': 'menu', onclick: () => openMenuAt(more, itemMenu(e)) }, icon('more'));
  // a .csv file also opens with a double-click anywhere on its row (its name is a link, like a spreadsheet's)
  return h('tr', { 'data-id': e.id, 'data-kind': e.kind, ondblclick: isCsv(e) ? (ev) => { if (!ev.target.closest('.rowmenu')) openCsv(e); } : null },
    h('td', { class: 'ic', title: e.kind === 'folder' ? 'Folder' : e.kind === 'sheet' ? 'Spreadsheet' : 'File' }, icon(e.kind === 'folder' ? 'folder' : e.kind === 'sheet' ? 'sheet' : 'file', `ico k-${e.kind}`)),
    h('td', { class: 'nm' }, nameCell),
    h('td', { class: 'sz muted' }, e.kind === 'file' ? fmtSize(e.size) : ''),
    h('td', { class: 'dt muted' }, e.kind === 'file' ? fmtDate(e.mtime) : ''),
    h('td', { class: 'ac', 'aria-label': e.name }, more)); // named after the file: "Actions for ..." is its button's name
}

async function syncRender() { const here = sameScreen(); await sync(); if (here()) render(); }

function render() {
  drawnAt = engine.cursor();
  const fresh = !document.getElementById('listwrap'), restore = keepFocus(); // fresh: from another screen
  const entries = JSON.parse(engine.list(cwd || undefined));
  const byId = (tr) => { const id = tr && tr.dataset.id; return id ? entries.find((x) => x.id === id) : null; };
  const wrap = h('div', { id: 'listwrap', tabindex: '-1' },
    entries.length
      ? h('table', { id: 'list' }, h('tbody', {}, entries.map(row)))
      : h('div', { id: 'empty', class: 'empty' }, icon('folder', 'ico big'), h('p', {}, cwd ? 'This folder is empty.' : 'Your drive is empty.'), h('p', { class: 'muted' }, 'Right-click, or use New, to add a folder, a spreadsheet or files.')));
  onContext(wrap, (ev) => { const e = byId(ev.target.closest && ev.target.closest('tr')); return e ? itemMenu(e) : newItems(); });
  wrap.addEventListener('keydown', (ev) => {
    const e = byId(ev.target.closest && ev.target.closest('tr'));
    if (isMenuKey(ev)) { ev.preventDefault(); const r = (ev.target.closest('tr') || ev.target).getBoundingClientRect(); openMenu(r.left + 24, r.bottom, e ? itemMenu(e) : newItems(), { returnTo: ev.target }); }
    else if (e && ev.key === 'F2') { ev.preventDefault(); doRename(e); }
  });
  const newBtn = h('button', { id: 'btn-new', type: 'button', class: 'primary', 'aria-haspopup': 'menu', onclick: () => openMenuAt(newBtn, newItems()) }, icon('plus'), 'New');
  $app.replaceChildren( // not show(): redrawing the list is not a new screen
    h('section', {},
      h('div', { class: 'dbar' }, crumbs(), newBtn),
      h('input', { type: 'file', id: 'file-input', multiple: true, hidden: true, onchange: (ev) => guarded(() => upload(ev.target.files)) }),
      wrap),
    h('section', { class: 'foot' },
      mode === 'local'
        ? [h('button', { id: 'btn-move', onclick: moveScreen }, 'Move to a node'), h('span', { class: 'muted', id: 'local-note' }, 'Other devices can only join through a node.'),
          auth.labsOn() || codes.labsOn() || passkeysShown() ? h('button', { id: 'btn-signin', onclick: signInScreen }, 'Sign-in') : '']
        : [h('button', { id: 'btn-add-device', onclick: approveScreen }, 'Add a device'), h('button', { id: 'btn-devices', onclick: showDevices }, 'Devices'),
          labsPass() ? h('button', { id: 'btn-change-pass', onclick: changePassScreen }, 'Change passphrase') : ''],
      h('button', { id: 'btn-sync', onclick: () => guarded(async () => { await syncRender(); say('Synced.'); }) }, 'Sync now'),
      h('button', { id: 'btn-lock', onclick: () => { if (auth.labsOn()) return guarded(() => lockNow(true)); dropKeys(); unlockScreen(); } }, 'Lock'),
      showLogOut() ? h('button', { id: 'btn-logout', onclick: () => guarded(logOut) }, 'Log out') : ''));
  restore();
  if (fresh) arrive();
}

async function upload(files) {
  const here = sameScreen();
  for (const f of files) {
    say(`Encrypting ${f.name}...`);
    const up = new Upload();
    for (let off = 0; off < f.size; off += CHUNK) {
      up.push(engine, new Uint8Array(await f.slice(off, off + CHUNK).arrayBuffer()));
      await flushBlobs();
    }
    up.finish(engine, cwd || undefined, f.name, f.lastModified);
    await sync();
  }
  say(`Uploaded ${files.length} file(s).`);
  if (here()) render();
}

/** A file's bytes, decrypted chunk by chunk. A lock stops it: a node's reads are aborted by it, but this browser's own
 *  storage answers anyway, so each chunk is checked against the lock epoch before it is decrypted. */
async function fileParts(e) {
  const ep = epoch;
  const dl = engine.openFile(e.manifest, await call('GET', `${acct()}/blobs/${e.manifest}`, null, { raw: true }));
  const parts = [];
  const ids = dl.chunkIds();
  for (let i = 0; i < ids.length; i++) {
    const chunk = await call('GET', `${acct()}/blobs/${ids[i]}`, null, { raw: true });
    if (ep !== epoch) throw new Error('Locked.'); // guarded() says nothing for work a lock stopped
    parts.push(dl.decryptChunk(i, chunk));
  }
  return parts;
}

async function download(e) {
  const ep = epoch;
  say(`Downloading ${e.name}...`);
  const parts = await fileParts(e);
  if (ep !== epoch) return; // locked meanwhile: nothing is saved or said
  const url = URL.createObjectURL(new Blob(parts, { type: 'application/octet-stream' }));
  const a = h('a', { href: url, download: fileName(e.name) });
  document.body.append(a); a.click(); a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 30000);
  say(`Downloaded ${e.name}.`);
}

// ---- devices ----
// A default human name for this device; the person can change it. Stored inside the encrypted drive.
function defaultLabel() {
  const p = (navigator.userAgentData && navigator.userAgentData.platform) || navigator.platform || '';
  return `Browser${p ? ` on ${String(p).slice(0, 30)}` : ''}`;
}
const renameThisDevice = () => guarded(async () => {
  const cur = JSON.parse(engine.deviceLabels())[engine.devicePub()] || defaultLabel();
  const n = await ask('Name this device', cur, 'Save');
  if (n == null) return;
  engine.setDeviceLabel(n); await sync(); say('Saved.');
});
function showDevices() {
  clearInterval(pollTimer);
  closeSheet();
  pushRoute('#/'); // Back in the browser returns to where you were
  return guarded(() => devicesScreen({ h, show, say, sameScreen, engine: () => engine, call, acct, sync, back: () => driveScreen(), rename: renameThisDevice,
    labs: { on: labsPass, set: (on) => (on ? localStorage.setItem(LS.labsPass, 'on') : localStorage.removeItem(LS.labsPass)) }, remember: rememberApi(), codes: codesApi(),
    passkey: { on: passkey.labsOn, set: passkey.setLabs, shown: passkeysShown, section: passkeySection } }));
}

// ---- change passphrase (Labs: shown only when ticked on the Devices screen; node mode only) ----
// The node's copy of the keyring is sealed under the passphrase that works with the Emergency Kit. This seals it again
// under a new one (same Secret Key and keys: core change_passphrase) and stores it with PUT .../keyring, which the node
// takes only as the version after the one it holds; then this device's own keys are sealed under the new one too.
// Not offered in "this browser" mode: "Move to a node" sends the keyring as it was first stored, so a move started
// before a change and resumed after it would leave the node with the copy under the old passphrase.
const labsPass = () => localStorage.getItem(LS.labsPass) === 'on';
const NOTHING = 'Nothing was changed.';
const WRONG_PASS = 'wrong passphrase or Secret Key'; // the core's error when a seal does not open (crates/core/src/keys.rs)
const RACED = 'Another device changed the passphrase at the same time; your node holds that change, not this one. This device still unlocks with its current passphrase.';
const LOST = 'Your node stopped answering while the change was being stored, so this app cannot tell whether it was. This device still unlocks with its current passphrase. When the node answers again, open Change passphrase again and type the same passphrases: it finishes the change if the node has it, or makes it.';
// After the node took the new passphrase, when this device's own keys could not be sealed under it too
const NOT_KEPT = 'Your node has the new passphrase, but this device could not store its keys under it, so it still unlocks with its current passphrase. Open Change passphrase again and type the same passphrases to finish.';
const CHANGED_ELSEWHERE = 'Your node has the new passphrase, but this device\'s keys were changed in another tab at the same time, so this device still unlocks with its current passphrase. Reload this page, then open Change passphrase again and type the same passphrases to finish.';
const REMOVED_MID = 'This device was removed in another tab during the passphrase change. Your node has the new passphrase: use it with your Emergency Kit from now on.';
const LOCKED_MID = 'Drive locked during the passphrase change. Your node has the new passphrase, but this device still unlocks with its current passphrase. Unlock it, then open Change passphrase again and type the same passphrases to finish.';
const STALE = 'this device\'s keys were changed in another tab: reload the page and try again'; // the core's error (crates/core/src/drive.rs)

function changePassScreen() {
  clearInterval(pollTimer);
  const field = (id, label, autocomplete) => [h('label', { for: id }, label), h('input', { id, type: 'password', autocomplete })];
  show(h('section', {},
    h('h2', {}, 'Change passphrase'),
    h('p', {}, 'The new passphrase opens your drive with your Emergency Kit on a new device, and unlocks this device. Your Secret Key and your files stay the same. Your other signed-in devices keep unlocking with their own passphrase.'),
    form(() => guarded(changePassphrase),
      field('cp-old', 'Current passphrase (the one that works with your Emergency Kit)', 'current-password'),
      field('cp-new', 'New passphrase (8 or more characters)', 'new-password'),
      field('cp-new2', 'New passphrase again', 'new-password'),
      h('p', { class: 'muted', id: 'device-note' }, DEVICE_NOTE),
      h('div', {}, h('button', { id: 'btn-cp-go', type: 'submit' }, 'Change passphrase'), h('button', { id: 'btn-cp-back', type: 'button', onclick: () => driveScreen() }, 'Back')))));
}

async function changePassphrase() {
  const inputs = ['cp-old', 'cp-new', 'cp-new2'].map((id) => document.getElementById(id));
  const [oldPass, newPass, again] = inputs.map((i) => i.value);
  for (const i of inputs) i.value = ''; // emptied at once, whatever happens next
  if (!oldPass) throw new Error(`Enter your current passphrase. ${NOTHING}`);
  if (newPass !== again) throw new Error(`The two new passphrases are not the same. ${NOTHING}`);
  if (newPass.trim().length < 8) throw new Error(`Use a new passphrase of at least 8 characters. ${NOTHING}`);
  if (newPass === oldPass) throw new Error(`The new passphrase is the same as the current one. ${NOTHING}`);
  say('Changing the passphrase (this takes a moment)...');
  const ep = epoch, token = engine.recoveryToken(); // a lock frees the engine
  const already = await replaceKeyring(oldPass, newPass);
  const done = already
    ? 'Your node already had the new passphrase (an earlier change reached it). This device now unlocks with it too.'
    : 'Passphrase changed. Use the new one with your Emergency Kit and to unlock this device.';
  try {
    await resealUnder(newPass);
    dropOldState(token); // stored and read back: a v1 state from before would still open with the old passphrase
    // Drive locked, or this device was removed, while the sign-in was kept again: the seal is stored all the same, and the
    // lock or start screen stays (said once the removal is heard)
    if (ep !== epoch) { await settled(); const gone = removed(); say(gone ? REMOVED_MID : done, gone); return; }
  } catch (e) {
    // another tab changed this device's keys: still changing them after the tries, or under a new device key (a first
    // passkey, the last one removed, another passphrase change), which this tab's keys no longer open until a reload
    const msg = String((e && e.message) || e);
    if ((e && e.removed) || removed()) {
      // said after the removal is heard (this tab then shows the start screen), so it is not replaced
      await settled();
      say(REMOVED_MID, true);
      return;
    }
    // Drive locked meanwhile, here or in another tab: the lock screen says whether this device took the new passphrase
    if (ep !== epoch) {
      if (e && e.kept) dropOldState(token); // stored, then locked before it was read back: it is this device's seal now
      say(e && e.kept ? done : LOCKED_MID, !(e && e.kept));
      return;
    }
    if (e && (e.elsewhere || msg === STALE)) throw new Error(CHANGED_ELSEWHERE);
    if (e && (e.notKept || e.name === 'QuotaExceededError')) throw new Error(NOT_KEPT);
    throw new Error(`Your node has the new passphrase, but this device could not seal its keys under it (${msg}), so it still unlocks with its current passphrase. Open Change passphrase again and type the same passphrases to finish.`);
  }
  say(done);
  await driveScreen();
}

// This device's keys sealed again under `newPass`, over the seal stored now (it keeps the passkeys that seal names), and
// stored only if that seal is still the one stored (storeSeal): another tab may add or remove a passkey while the new
// passphrase is stretched. Then the stored seal is read again and sealed over, a few times at most. Until a seal is
// stored the engine keeps the stored seal's keys (a retry works over it, and a tap record kept at Lock still opens it);
// storeSeal also keeps the sign-in again, which held the old seal's device key.
const RESEAL_TRIES = 3;
async function resealUnder(newPass) {
  for (let i = 1; ; i++) {
    const from = localStorage.getItem(LS.device);
    if (removed()) throw Object.assign(new Error('This device was removed.'), { removed: true });
    try { return await storeSeal(engine.resealDevice(newPass, from), from); }
    catch (e) { if (!e.elsewhere || i >= RESEAL_TRIES) throw e; }
  }
}

// The keyring the node holds and its version (response header), fetched with the recovery token as Emergency Kit
// sign-in does, never through a redirect (it would carry the token to another host). Null when the node does not answer.
async function readKeyring() {
  let res, sealed;
  try {
    const a = JSON.parse(engine.sign('GET', `${acct()}/keyring`, new Uint8Array(0), Math.floor(Date.now() / 1000)));
    const signedBy = { 'x-evd-account': a.account, 'x-evd-device': a.device, 'x-evd-time': a.time, 'x-evd-sig': a.sig };
    res = await fetch(`${node}${acct()}/keyring`, { headers: { 'x-evd-recovery': engine.recoveryToken(), ...signedBy }, redirect: 'error', cache: 'no-store', signal: aborter.signal });
    sealed = await res.text();
  } catch { return null; }
  if (!res.ok) throw new Error(`Your node did not send the keyring (${res.status}). ${NOTHING}`);
  const v = res.headers.get('x-evd-keyring-version');
  if (v === null) throw new Error(`Your node cannot change the passphrase yet: update it first. ${NOTHING}`);
  if (!/^\d{1,16}$/.test(v) || !Number.isSafeInteger(Number(v))) throw new Error(`Your node sent a reply this app does not understand. ${NOTHING}`);
  return { sealed, version: Number(v) };
}
const sameSeal = (sealedText, body) => {
  try { const a = JSON.parse(sealedText), b = JSON.parse(body).sealed_keyring; return a.salt === b.salt && a.ct === b.ct; } catch { return false; }
};

// Seals the node's keyring under `newPass` and stores it. Returns true when the node already held it under `newPass`
// (an earlier change whose answer was lost). Each error says whether anything changed.
async function replaceKeyring(oldPass, newPass) {
  for (let attempt = 0; attempt < 2; attempt++) {
    const cur = await readKeyring();
    if (!cur) throw new Error(`Could not reach your node. ${NOTHING}`);
    let body;
    try { body = engine.changePassphrase(cur.sealed, cur.version, oldPass, newPass); }
    catch (e) {
      if (engine.keyringOpensWith(cur.sealed, newPass)) return true;
      const msg = String((e && e.message) || e);
      if (msg !== WRONG_PASS) throw new Error(`Could not change the passphrase: ${msg}. ${NOTHING}`);
      throw new Error(attempt
        ? `Another device changed the passphrase just now, so the current passphrase you typed no longer opens your drive. ${NOTHING}`
        : `That is not the current passphrase of your drive (the one that works with your Emergency Kit). ${NOTHING}`);
    }
    try {
      await nodeCall('PUT', `${acct()}/keyring`, enc.encode(body));
      return false;
    } catch (e) {
      if (e.status === 409 && e.data && Number.isSafeInteger(e.data.version)) continue; // another device stored first: read again, try once more
      if (e.status && e.status < 500 && e.status !== 408) throw new Error(`Your node refused the change (${String(e.message).replace(/^node: /, '')}). ${NOTHING}`);
      // no answer, or an error from something in front of the node: see what the node holds now
      const now = await readKeyring().catch(() => null);
      if (!now) throw new Error(LOST);
      // the PUT may still reach the node after this read: not "nothing changed"
      if (now.version === cur.version) throw new Error('Your node does not show the change yet, but it may still arrive. This device still unlocks with its current passphrase. Open Change passphrase again and type the same passphrases: it finishes the change if the node has it, or makes it.');
      if (now.version === cur.version + 1 && sameSeal(now.sealed, body)) return false;
      throw new Error(RACED);
    }
  }
  throw new Error(`Another device changed the passphrase at the same time. ${NOTHING} Try again.`);
}

function approveScreen() {
  clearInterval(pollTimer);
  show(h('section', {},
    h('h2', {}, 'Add a device'),
    h('p', {}, 'On the new device choose "Use your storage server", then "Add this device with a code", and type the code it shows here. Only that code lets it in; it is checked on both devices before anything is shared.'),
    form(() => guarded(approveLookup),
      h('label', { for: 'approve-code' }, 'Code'), h('input', { id: 'approve-code', type: 'text', autocomplete: 'off', spellcheck: 'false', placeholder: 'ABCD-EFGH-JKLM' }),
      h('p', { class: 'muted', id: 'approve-lost' }, 'If a device you add is ever lost or stolen, it still holds the keys to your whole drive, and revoking it does not take them back. Then start a new drive and copy your files into it: Drive cannot change the keys of an existing drive yet (no key rotation).'),
      h('div', { id: 'approve-result' }),
      h('div', {}, h('button', { id: 'btn-approve-lookup', type: 'submit' }, 'Continue'), h('button', { type: 'button', onclick: () => driveScreen() }, 'Back')))));
}

async function approveLookup() {
  const code = document.getElementById('approve-code').value;
  const np = pairNameplate(code);
  const result = document.getElementById('approve-result');
  const req = await call('GET', `/v2/pair/${np}`, null, { signed: false });
  if (req.v == null && np.startsWith('3')) { // a v3 code: the v3 fields were removed on the way
    await call('DELETE', `/v2/pair/${np}`, null).catch(() => {});
    throw new Error(`${PAIR_DOWNGRADED} If the other device runs an older app, start again on it: its next code will most likely offer pairing with the older app.`);
  }
  if (req.v == null) { // an older app: nothing is answered unless chosen
    result.replaceChildren(h('p', { class: 'warn', id: 'approve-older' }, PAIR_OLDER),
      h('div', {}, h('button', { id: 'btn-approve-older', type: 'button', onclick: (ev) => {
        const b = ev.currentTarget, f = b.form || b; // in the Add a device form: Continue waits too
        oneAtATime(f, () => guarded(() => approveAnswer(code, np, req, true, result)), b, b.form && b.form.querySelector('button[type="submit"]'));
      } }, PAIR_OLDER_OK)));
    return;
  }
  await approveAnswer(code, np, req, false, result);
}

// `result`: the Add a device screen's result area, taken before any await (the screen may be gone by now).
async function approveAnswer(code, np, req, older, result) {
  const here = sameScreen();
  const approval = older ? engine.beginPairingOlder(code, JSON.stringify(req), Date.now()) : engine.beginPairing(code, JSON.stringify(req));
  await call('PUT', `/v2/pair/${np}/response`, JSON.parse(approval.responseJson()));
  result.replaceChildren(h('p', { id: 'approve-wait', class: 'muted' }, 'Checking the code with the new device...'));
  const burn = () => call('DELETE', `/v2/pair/${np}`, null).catch(() => {});
  for (const deadline = Date.now() + 90000; ;) {
    if (Date.now() > deadline) { await burn(); throw new Error('The new device did not answer. Start again.'); }
    try {
      const c = await call('GET', `/v2/pair/${np}/confirm`, null, { signed: false });
      let grant;
      try { grant = engine.completePairing(approval, c.mac); } catch { await burn(); throw new Error(PAIR_FAIL); }
      await call('PUT', `/v2/pair/${np}/grant`, JSON.parse(grant));
      break;
    } catch (e) {
      if (e.status === 410) throw new Error('The new device did not accept the code. Nothing was shared. Start again with a new code.');
      if (e.status !== 404) { await burn(); throw e; } // any other error burns the slot too: the new device stops at once
    }
    await sleep(1000);
  }
  say('Device added.');
  if (here()) await driveScreen();
}

// ---- move this browser's drive to a node ----
function moveScreen() {
  clearInterval(pollTimer);
  show(h('section', {},
    h('h2', {}, 'Move to a node'),
    h('p', {}, 'Copies this encrypted drive (keys sealed as before, every file and every change, in order) to your node, then uses the node from now on. Nothing is decrypted on the way.'),
    form(() => guarded(moveToNode),
      nodeField(),
      h('label', { for: 'setup-code' }, SETUP_LABEL()),
      h('input', { id: 'setup-code', type: 'text', autocomplete: 'off', spellcheck: 'false' }),
      h('p', { id: 'move-progress', class: 'muted' }),
      h('div', {}, h('button', { id: 'btn-move-go', type: 'submit' }, 'Move'), h('button', { type: 'button', onclick: () => driveScreen() }, 'Back')))));
}

async function moveToNode() {
  await readNode();
  const code = document.getElementById('setup-code').value.trim();
  if (!code) throw new Error('Enter the node\'s setup code (see its log).');
  const progress = document.getElementById('move-progress');
  const info = await probeNode(node);
  if (!info) throw new Error('No Evolve Drive node answers at that address.');
  await sync(); // everything pending is in the local store first
  const aid = engine.accountId();
  // A retry after a failure finds the account already there (409): the id is the hash of this drive's own
  // account key, and a signed request below proves this device is registered, so the upload resumes.
  let have = 0;
  try {
    await nodeCall('PUT', `/v1/accounts/${aid}`, await local.registration(), { headers: { 'x-evd-setup': code } });
  } catch (e) {
    if (e.status !== 409) {
      if (e.status === 403 && info.registration !== 'setup-code') throw new Error('This node is not accepting new drives (a personal node holds one account).');
      throw e;
    }
    try { have = (await nodeCall('GET', `/v1/accounts/${aid}/updates/head`, null)).seq; }
    catch { throw new Error('This node already has an account with this id that this device cannot use, so the move cannot continue.'); }
    progress.textContent = `Resuming: the node already has ${have} changes...`;
  }
  let n = 0;
  for await (const [id, bytes] of local.blobs()) { await nodeCall('PUT', `/v1/accounts/${aid}/blobs/${id}`, bytes); progress.textContent = `Copied ${++n} files and chunks...`; }
  let seq = 0;
  for await (const [key, bytes] of local.updates()) {
    if (key <= have) { seq = key; continue; } // already on the node
    const r = await nodeCall('POST', `/v1/accounts/${aid}/updates`, bytes);
    if (r.seq !== ++seq || r.seq !== key) throw new Error('The node numbered the changes differently; stopped. Your browser copy is untouched.');
    progress.textContent = `Copied ${n} files and ${seq} changes...`;
  }
  mode = 'node';
  local = null;
  localStorage.setItem(LS.node, node);
  localStorage.setItem(LS.mode, 'node');
  say('Moved. This device now uses your node. The copy in this browser is kept as a backup.');
  await driveScreen();
}

await init();
say('');
await start();
