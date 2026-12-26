// The Devices screen: the account's paired devices, with Revoke. Page text is only ever set with textContent.
//
// The node lists devices by key with two times (when added, when last used). Human names live inside the
// encrypted drive (engine.deviceLabels()), so the node never learns them. A device without a label shows as
// "Device <fingerprint>".
//
// Who may revoke whom: any paired device may revoke any other (they all hold the same keys, and the node
// checks only that the request is signed by a registered device). This screen never offers to revoke the device
// you are using, so it cannot be done by accident; to retire this device, revoke it from another one and then
// use "Remove this device". Revoking stops the device syncing; it keeps the keys it already held.
//
// With the Labs switch "stay signed in" on, the screen also has the Sign-in setting (signInSection, see web/auth.js).
// With the Labs switch "authenticator codes" on, it has the codes section (web/codes.js), and while codes are on a device
// the node will ask for a code shows "Needs a code" with "Let in" (this device types the code for it). With the Labs
// switch "passkey" on, it has the passkeys of this device (web/passkey.js).

import { labsOn as rememberOn, settings, effective, describe, origin, sharedNote, UNKNOWN, IDLE_MINUTES } from './auth.js';

/** "A1B2-C3D4-E5F6": the first 12 hex characters of the device key, for telling devices apart. */
export const fingerprint = (key) => (key.slice(0, 12).toUpperCase().match(/.{1,4}/g) || []).join('-');

export const deviceName = (key, labels) => labels[key] || `Device ${fingerprint(key)}`;

const day = (secs) => new Date(secs * 1000).toLocaleDateString(undefined, { year: 'numeric', month: 'short', day: 'numeric' });

/** "just now", "12 min ago", "3 h ago", "2 days ago", else a date. The node records it at most every 10 minutes. */
export function ago(secs, now = Date.now() / 1000) {
  if (!secs) return 'not recorded yet';
  const d = Math.max(0, now - secs);
  if (d < 900) return 'just now';
  if (d < 3600) return `${Math.round(d / 60)} min ago`;
  if (d < 86400) return `${Math.round(d / 3600)} h ago`;
  if (d < 14 * 86400) return `${Math.round(d / 86400)} days ago`;
  return day(secs);
}

let screens = 0; // Devices screens opened; Back counts too, as no Devices screen
/**
 * Draws the screen. `api`: { h, show, say, sameScreen(), engine(), call(method, path), acct(), sync(), back(), rename(), labs,
 * remember }.
 * `rename(label)` asks for and stores this device's own label. `labs`: { on(), set(on) } for the "Change passphrase"
 * test feature, kept on this device only. `remember`: { set(on), apply(settings) } for the "stay signed in" test feature.
 * `codes`: { on(), set(on), section(others), letIn(device, name) } for the "authenticator codes" test feature (`others`:
 * the other devices' names). `passkey`: { on(), set(on), shown(), section() } for the "passkey" test feature (shown:
 * the switch is on, or this device has a passkey).
 */
export async function devicesScreen(api) {
  const { h, show, say } = api;
  const self = ++screens;
  let confirming = null; // the key whose Revoke is waiting for a second click
  // Each drawing waits for the node and the sections first, and drawings can overlap (a switch, then Rename). Only the
  // newest drawing of the newest Devices screen is shown, whichever ends first, and only while that screen is still up:
  // the first drawing while the screen it started on is (Back, a lock or the drive list may come first), later ones
  // while this screen's last drawing is on the page. So a late drawing never brings Devices back.
  let drawing = 0, drawn = null;
  const draw = async () => {
    const n = ++drawing, here = api.sameScreen();
    await api.sync(); // labels arrive with the drive
    const eng = api.engine();
    const me = eng.devicePub();
    const labels = JSON.parse(eng.deviceLabels());
    const r = await api.call('GET', `${api.acct()}/devices`);
    const list = (r.info || []).slice().sort((a, b) => (a.device === me ? -1 : b.device === me ? 1 : (a.added || 0) - (b.added || 0)));
    const rows = list.map((d) => {
      const mine = d.device === me;
      const name = deviceName(d.device, labels);
      const actions = [];
      if (mine) {
        actions.push(h('button', { class: 'dev-rename', onclick: () => api.rename().then(draw) }, 'Rename'));
      } else if (confirming === d.device) {
        actions.push(
          h('span', { class: 'dev-confirm', role: 'alert' }, `Revoke ${name}? It stops syncing right away. Keys it already holds cannot be taken back.`),
          h('button', { class: 'dev-revoke-yes danger', onclick: () => doRevoke(d.device, name) }, 'Yes, revoke'),
          h('button', { class: 'dev-revoke-no', onclick: () => { confirming = null; draw(); } }, 'Cancel'));
      } else {
        if (d.marked === false) actions.push(h('button', { class: 'dev-letin', onclick: () => api.codes.letIn(d.device, name).then(draw, (e) => say(String(e.message || e), true)) }, 'Let in'));
        actions.push(h('button', { class: 'dev-revoke', onclick: () => { confirming = d.device; draw(); } }, 'Revoke'));
      }
      return h('tr', { class: 'dev', 'data-device': d.device },
        h('td', { class: 'dev-name' }, h('span', { class: 'dev-label' }, name), mine ? h('span', { class: 'badge' }, 'This device') : [],
          d.marked === false && !mine ? h('span', { class: 'badge needs-code' }, 'Needs a code') : [],
          h('div', { class: 'muted' }, `Key ${fingerprint(d.device)}`)),
        h('td', { class: 'dev-times muted' }, `Added ${d.added ? day(d.added) : 'unknown'}`, h('br'), `Last used ${ago(d.last_seen)}`),
        h('td', { class: 'dev-actions' }, actions));
    });
    const signIn = api.remember && rememberOn() ? await signInSection(api) : '';
    const codes = api.codes && api.codes.on() ? await api.codes.section(list.filter((d) => d.device !== me).map((d) => deviceName(d.device, labels))) : '';
    const keys = api.passkey && api.passkey.shown() ? await api.passkey.section() : '';
    if (self !== screens || n !== drawing || (drawn ? !drawn.isConnected : !here())) return;
    show(drawn = h('section', {},
      h('h2', {}, 'Devices'),
      h('p', {}, 'These devices can open your drive. Names are kept inside your encrypted drive; the node only knows each device by its key.'),
      h('table', { id: 'devices' }, h('tbody', {}, rows)),
      h('p', { class: 'muted' }, 'Revoking a device stops it syncing. Anything it already holds, including the keys, stays with it, so revoke a lost or untrusted device and treat what it could open as exposed. An AI assistant added with evolve-drive-mcp shows up here as "AI assistant (computer name)".'),
      signIn,
      keys,
      codes,
      api.labs ? h('p', { class: 'muted' }, h('label', {}, h('input', { type: 'checkbox', id: 'labs-change-pass', checked: api.labs.on(), onchange: (ev) => api.labs.set(ev.target.checked) }),
        ' Labs: show "Change passphrase" under your drive (still being tested; this device only)')) : '',
      api.remember ? h('p', { class: 'muted' }, h('label', {}, h('input', { type: 'checkbox', id: 'labs-remember', checked: rememberOn(),
        onchange: (ev) => api.remember.set(ev.target.checked).then(draw, (e) => say(String(e.message || e), true)) }),
        ' Labs: stay signed in on this device, and show "Log out" (still being tested; this browser only)')) : '',
      api.codes ? h('p', { class: 'muted' }, h('label', {}, h('input', { type: 'checkbox', id: 'labs-codes', checked: api.codes.on(),
        onchange: (ev) => { api.codes.set(ev.target.checked); draw().catch((e) => say(String(e.message || e), true)); } }),
        ' Labs: authenticator codes from your phone, and show "Log out" (still being tested; this device only; your node must run with --totp)')) : '',
      api.passkey ? h('p', { class: 'muted' }, h('label', {}, h('input', { type: 'checkbox', id: 'labs-passkey', checked: api.passkey.on(),
        onchange: (ev) => { api.passkey.set(ev.target.checked); draw().catch((e) => say(String(e.message || e), true)); } }),
        ' Labs: unlock with a passkey as well as your passphrase (still being tested; this browser only; a passkey you add keeps being asked for until you remove it)')) : '',
      h('div', {}, h('button', { id: 'btn-devices-back', onclick: () => { screens++; api.back(); } }, 'Back'))));
  };
  const doRevoke = async (key, name) => {
    confirming = null;
    try {
      try { await api.call('DELETE', `${api.acct()}/devices/${key}`); }
      catch (e) { if (e.status !== 404) throw e; } // already gone
      api.engine().forgetDeviceLabel(key);
      await api.sync();
      say(`Revoked ${name}.`);
    } catch (e) { say(String(e.message || e), true); }
    await draw();
  };
  await draw();
}

/**
 * The Sign-in setting: how long this browser keeps you signed in. `api`: { h, say, remember: { apply(settings) } }.
 * Where another app shares the address, the choices that outlive the tab are shown greyed.
 */
export async function signInSection(api) {
  const { h } = api;
  const { kind, listed } = await origin();
  const shared = kind !== 'dedicated';
  const s = settings();
  const cur = shared && (s.mode === 'never' || s.mode === 'close') ? 'auto' : s.mode === 'idle' ? `idle-${s.idle}` : s.mode;
  const opt = (value, label, off = false) => h('option', { value, selected: value === cur, disabled: off }, label);
  const note = h('p', { class: 'muted', id: 'remember-note' }, describe(effective(s, kind)));
  const sel = h('select', { id: 'remember-mode', onchange: () => {
    const [mode, n] = sel.value.split('-');
    const next = { mode, idle: n ? Number(n) : s.idle, tap: s.tap };
    s.mode = next.mode; s.idle = next.idle;
    note.textContent = describe(effective(next, kind));
    api.remember.apply(next).then(() => api.say('Saved.'), (e) => api.say(String(e.message || e), true));
  } },
  opt('auto', 'Automatic'),
  opt('never', 'Until I log out', shared),
  ...IDLE_MINUTES.map((m) => opt(`idle-${m}`, `Lock after ${m} minute${m === 1 ? '' : 's'} without use`)),
  opt('close', 'Until I close the browser', shared),
  opt('ask', 'Ask for my passphrase every time'));
  // "Open with a tap" (web/passkey.js): offered with a passkey on this device, where Drive has its address to itself
  const tap = kind === 'dedicated' && api.remember.tap && api.remember.tap()
    ? h('p', { id: 'remember-tap-row' }, h('label', {}, h('input', { type: 'checkbox', id: 'remember-tap', checked: s.tap, onchange: (ev) => {
      const next = { ...s, tap: ev.target.checked };
      api.remember.apply(next).then(() => { s.tap = next.tap; api.say('Saved.'); }, (e) => { ev.target.checked = s.tap; api.say(String(e.message || e), true); });
    } }), ' Open with a tap instead of the passphrase'), h('br'),
    h('span', { class: 'muted', id: 'remember-tap-note' }, 'Open tabs lock as chosen above. After that, in a new tab or after a restart, one tap of your passkey opens Drive, with no passphrase (not with "Ask for my passphrase every time"). What this keeps opens nothing without your passkey, so a copy of this browser\'s files cannot open your drive without it. But if your passkey is this computer\'s own, this computer and its PIN or fingerprint then open Drive. Log out asks for both again.'))
    : '';
  return h('div', { id: 'signin' },
    h('h3', {}, 'Signing in on this device'),
    h('label', { for: 'remember-mode' }, 'Stay signed in'), sel, note, tap,
    kind === 'unknown' ? h('p', { class: 'muted', id: 'remember-unknown' }, UNKNOWN) : shared ? h('p', { class: 'muted', id: 'remember-shared' }, sharedNote(listed)) : '',
    h('p', { class: 'muted', id: 'remember-lockout' }, 'Lock closes Drive in every tab. Log out does that too, and makes this browser forget that you signed in. Drive stays set up in this browser, protected by your passphrase. To take it off this browser completely, use Remove this device on the lock screen.'));
}
