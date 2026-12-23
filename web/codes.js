// Authenticator codes (Labs, off by default; the node must run with --totp). docs/DESIGN.md "Signing in".
//
// With codes on, the node asks a device for a 6-digit code from an authenticator app (or a recovery code) before it
// lets it sync: a new device, one that logged out, or one whose mark ran out. The secret lives on the node sealed under
// a key derived from the Secret Key (totp_key): a copy of the node's disk alone cannot make codes, but the Emergency Kit
// (which holds the Secret Key) together with such a copy can, and setting up a new phone does not change totp_key.
// This file draws the code prompt, the setup screens and the Devices section; app.js does the node calls. Page text
// is only ever set with textContent, and the QR code is built with createElementNS (strict CSP, Trusted Types).

import { encodeQr } from './qr.js';

export const LABS = 'evd.labs.codes';
export const labsOn = () => localStorage.getItem(LABS) === 'on';
export const setLabs = (on) => (on ? localStorage.setItem(LABS, 'on') : localStorage.removeItem(LABS));

export const WHAT = 'With codes on, your node asks for a 6-digit code from an authenticator app on your phone before a new device, or one that logged out, can sync. Someone who has your Emergency Kit and passphrase but not your phone then cannot open your drive.';
export const LIMITS = 'Codes encrypt nothing (your files already are). They do not stop someone using a device that is already signed in, the person who runs your node, or a fake page that asks for a code and passes it on at once.';
export const BROWSER_ONLY = 'Codes need a node. This drive lives only in this browser, so nothing can check them. Move it to a node first to use them.';
export const NODE_TOO_OLD = 'Your node does not check codes. Whoever runs it can start it with --totp.';
export const APPS = 'Any authenticator app that shows 6-digit codes works, for example Google Authenticator, Microsoft Authenticator or 2FAS.';
// Not with the Kit: the Kit, the passphrase and one recovery code together get in without the phone.
export const APART = 'Keep them apart from your Emergency Kit (a password manager, or a printout kept elsewhere). Someone with both can get in without your phone.';

/**
 * 'code' (six digits), 'recovery' (26 base32 letters; 0, 1 and 8 read as O, I and B) or null: what the node would take
 * `typed` as, spaces and dashes ignored (core totp::well_formed). Anything else is not sent, and the node would not
 * count it either.
 */
export function codeShape(typed) {
  const t = String(typed).replace(/[\s-]/g, '');
  if (/^\d{6}$/.test(t)) return 'code';
  return /^[A-Z2-7]{26}$/.test(t.toUpperCase().replace(/0/g, 'O').replace(/1/g, 'I').replace(/8/g, 'B')) ? 'recovery' : null;
}

const SVG = 'http://www.w3.org/2000/svg';
function svg(tag, attrs) {
  const e = document.createElementNS(SVG, tag);
  for (const [k, v] of Object.entries(attrs)) e.setAttribute(k, String(v));
  return e;
}

/** The QR code of `text` as one SVG path, with the quiet zone the standard asks for. */
export function qrSvg(text, label) {
  const { size, modules } = encodeQr(text, { ecl: 'M' });
  const q = 4, n = size + 2 * q;
  let d = '';
  for (let y = 0; y < size; y++) {
    for (let x = 0; x < size; x++) {
      if (!modules[y][x]) continue;
      let run = 1;
      while (x + run < size && modules[y][x + run]) run++;
      d += `M${x + q} ${y + q}h${run}v1h-${run}z`;
      x += run - 1;
    }
  }
  const out = svg('svg', { viewBox: `0 0 ${n} ${n}`, class: 'qr', role: 'img', 'aria-label': label, 'shape-rendering': 'crispEdges' });
  out.append(svg('rect', { width: n, height: n, fill: '#fff' }), svg('path', { d, fill: '#000' }));
  return out;
}

/** "ABCD EFGH ...": the secret in groups of four, as authenticator apps show it. */
export const grouped = (text) => (text.match(/.{1,4}/g) || []).join(' ');

const plural = (n, word) => `${n} ${word}${n === 1 ? '' : 's'}`;
/** After a code: this device's wrong codes before it, and those typed elsewhere (other devices, the Emergency Kit). */
export const failedNote = (n, elsewhere = 0) => [n ? `${plural(n, 'failed code attempt')} since you last signed in.` : '',
  elsewhere ? `${elsewhere === 1 ? '1 wrong code was' : `${elsewhere} wrong codes were`} typed on another device or with your Emergency Kit. If that was not you, see Devices.` : ''].join(' ').trim();

/** "Codes were turned on from Laptop on 3 December 2026." for the prompt of a device without a mark. */
export function turnedOn(s, name) {
  if (!s || !s.by || !Number.isFinite(s.since)) return '';
  const when = new Date(s.since * 1000).toLocaleDateString(undefined, { year: 'numeric', month: 'long', day: 'numeric' });
  return `Codes were turned on from ${name} on ${when}.`;
}

/** What a refused code means, in words; null for an error the prompt does not handle. */
function refusal(e, recovery) {
  const err = e && e.data && e.data.error;
  if (e && e.status === 403 && err === 'wrong code') {
    return recovery ? 'That recovery code did not work, or it was used before. Check it and try again.' : 'That code did not work. Wait for the next code in the app and type it.';
  }
  if (e && e.status === 400 && err === 'not a code') return recovery ? 'That is not a recovery code. It has 26 letters and digits, in groups of five.' : 'That is not a code. Type the 6 digits your authenticator app shows.';
  if (e && e.status === 429 && err === 'too many Emergency Kit sign-ins at once') return 'Several sign-ins with your Emergency Kit are already under way. Try again in 10 minutes.';
  if (e && e.status === 429 && e.data && Number.isFinite(e.data.retry_after)) {
    const m = Math.max(1, Math.ceil(e.data.retry_after / 60));
    return `Too many wrong codes, so your node waits before it takes another. Try again in ${plural(m, 'minute')}.`;
  }
  if (e && e.status === 429) return 'Too many tries from here. Wait a minute and try again.';
  return null;
}

/**
 * The code prompt, a dialog over the page. `submit(code, remember)` sends the code; while it is refused (wrong, used,
 * too many tries) the dialog stays open and says why. Resolves to what `submit` returned (with `recovery` true when a
 * recovery code was used), or null when closed with the cancel button. Another error closes it and rejects. What is
 * neither six digits nor a recovery code is not sent (codeShape). `opts`: { title, intro, remember (show "Remember this
 * device"), cancel (label), cancelNote (what cancel does), signal (closes it), elsewhere(close) (gets a function that
 * closes it as answered, `{ elsewhere: true }`, when another tab's code was taken), submit }.
 */
export function askCode(h, opts) {
  return new Promise((resolve, reject) => {
    const prev = document.activeElement;
    let recovery = false, busy = false;
    const title = h('h2', { id: 'code-title' }, opts.title);
    const intro = h('p', { id: 'code-intro' }, opts.intro);
    const label = h('label', { for: 'code-input' }, 'Code');
    const input = h('input', { id: 'code-input', type: 'text', inputmode: 'numeric', autocomplete: 'one-time-code', spellcheck: 'false', maxlength: '64' });
    const error = h('p', { id: 'code-error', class: 'error', role: 'alert' });
    const keep = h('input', { type: 'checkbox', id: 'code-remember', checked: true });
    const remember = opts.remember ? h('p', { class: 'muted' }, h('label', {}, keep, ' Remember this device'), h('br'), 'Unticked, your node asks this device again after 12 hours.') : '';
    const none = h('p', { class: 'muted', id: 'code-none', hidden: true }, 'No recovery codes left? Whoever runs your node can turn codes off.');
    const cancelNote = opts.cancelNote ? h('p', { class: 'muted', id: 'code-cancel-note' }, opts.cancelNote) : '';
    const lost = h('button', { type: 'button', id: 'code-lost', class: 'link', onclick: () => {
      recovery = !recovery;
      title.textContent = recovery ? 'Use a recovery code' : opts.title;
      intro.textContent = recovery ? 'Type one of the recovery codes you saved when you turned codes on. Each works once.' : opts.intro;
      label.textContent = recovery ? 'Recovery code' : 'Code';
      input.inputMode = recovery ? 'text' : 'numeric';
      input.placeholder = recovery ? 'XXXXX-XXXXX-XXXXX-XXXXX-XXXXX-X' : '';
      lost.textContent = recovery ? 'Use the code from my phone instead' : 'Lost your phone? Use a recovery code.';
      none.hidden = !recovery;
      error.textContent = ''; input.value = ''; input.focus();
    } }, 'Lost your phone? Use a recovery code.');
    let open = true;
    const fin = (fn, v) => { if (!open) return; open = false; shade.remove(); if (prev && prev.isConnected && prev.focus) prev.focus(); fn(v); };
    const go = async () => {
      const code = input.value.trim();
      if (busy) return;
      if (!code) { error.textContent = recovery ? 'Type a recovery code.' : 'Type the 6-digit code from your authenticator app.'; return; }
      const shape = codeShape(code);
      if (!shape) { error.textContent = recovery ? 'That is not a recovery code. It has 26 letters and digits, in groups of five.' : 'Type the 6 digits your authenticator app shows (or use a recovery code).'; input.select(); return; }
      busy = true; ok.disabled = true; error.textContent = '';
      try {
        const r = await opts.submit(code, opts.remember ? keep.checked : true);
        fin(resolve, Object.assign({}, r, { recovery: shape === 'recovery' }));
      } catch (e) {
        const why = refusal(e, shape === 'recovery');
        if (!why) return fin(reject, e);
        error.textContent = why; input.select();
      } finally { busy = false; ok.disabled = false; }
    };
    const ok = h('button', { type: 'button', id: 'code-ok', class: 'primary', onclick: go }, 'Continue');
    const no = h('button', { type: 'button', id: 'code-cancel', onclick: () => fin(resolve, null) }, opts.cancel || 'Cancel');
    input.onkeydown = (ev) => { if (ev.key === 'Enter' && !ev.isComposing) { ev.preventDefault(); go(); } };
    const box = h('div', { class: 'dialog code-dialog', role: 'dialog', 'aria-modal': 'true', 'aria-labelledby': 'code-title' },
      title, intro, label, input, error, remember, h('p', {}, lost), none, h('div', { class: 'dlg-actions' }, no, ok), cancelNote);
    const shade = h('div', { class: 'shade', 'data-editing': true }, box);
    document.body.append(shade);
    if (opts.signal) opts.signal.addEventListener('abort', () => fin(reject, new Error('Locked.')), { once: true });
    if (opts.elsewhere) opts.elsewhere(() => fin(resolve, { elsewhere: true }));
    input.focus();
  });
}

/** A small dialog with a message and buttons: [{ id, label, primary }]. Resolves to the id clicked. */
export function notice(h, text, buttons) {
  return new Promise((resolve) => {
    const shade = h('div', { class: 'shade', 'data-editing': true });
    const btns = buttons.map((b) => h('button', { type: 'button', id: b.id, class: b.primary ? 'primary' : '', onclick: () => { shade.remove(); resolve(b.id); } }, b.label));
    shade.append(h('div', { class: 'dialog', role: 'dialog', 'aria-modal': 'true' }, h('p', { id: 'notice-text' }, text), h('div', { class: 'dlg-actions' }, btns)));
    document.body.append(shade);
    btns[btns.length - 1].focus();
  });
}

/** "Your other devices will each ask for a code once before they sync again: A, B." for turning codes on. */
export function askOnce(others) {
  if (!others || !others.length) return 'New devices will ask for a code before they sync.';
  return `Each of your other devices will ask for a code once before it syncs again: ${others.join(', ')}. An AI assistant gets its code with "evolve-drive-mcp code", or with Let in on this screen.`;
}

/**
 * Turning codes on, or a new phone, in three steps: the QR code; the recovery codes, saved before anything is sent; then
 * the first code, which sends the setup (the PUT). `api`: { h, show, say, guarded, setup (totpSetup JSON), host,
 * replacing, others (names of the other devices, which will each ask once), send(body) (the PUT; throws on refusal),
 * done(message) }.
 */
export function enrolScreen(api) {
  const { h, show, say } = api;
  const setup = JSON.parse(api.setup);
  const title = api.replacing ? 'Set up a new phone' : 'Turn on codes';
  const text = `Evolve Drive recovery codes\nNode: ${api.host}\n\n${setup.recovery.join('\n')}\n\nEach code works once, in place of a code from your authenticator app. ${APART}\n`;
  const url = URL.createObjectURL(new Blob([text], { type: 'text/plain' }));
  const done = (msg) => { URL.revokeObjectURL(url); api.done(msg); };
  const cancel = h('button', { id: 'btn-codes-cancel', onclick: () => done('') }, 'Cancel');
  const step = (n, what) => h('p', { class: 'muted', id: 'codes-step' }, `Step ${n} of 3: ${what}`);
  let saved = false;

  const scan = () => {
    show(h('section', { id: 'codes-enrol' },
      h('h2', {}, title), step(1, 'add Drive to your authenticator app'),
      h('p', {}, 'Scan this QR code with the authenticator app on your phone. ' + APPS),
      h('div', { class: 'qr-box' }, qrSvg(setup.uri, 'QR code for your authenticator app')),
      h('p', { class: 'muted' }, 'Cannot scan it? In the app, add an account by hand with this key (time based, 6 digits):'),
      h('p', {}, h('code', { id: 'codes-secret', class: 'big' }, grouped(setup.text))),
      h('div', {}, h('button', { id: 'btn-codes-next', class: 'primary', onclick: keep }, 'Next'), cancel)));
  };

  const keep = () => {
    const box = h('input', { type: 'checkbox', id: 'codes-saved', checked: saved, onchange: () => { saved = box.checked; } });
    show(h('section', { id: 'codes-recovery-screen' },
      h('h2', {}, 'Save these 10 recovery codes. Each works once.'), step(2, 'save your recovery codes'),
      h('p', {}, 'If you lose your phone, a recovery code lets you in instead of a code from the app. They are shown only now. ' + APART),
      h('div', { class: 'kit' }, h('ol', { id: 'codes-recovery' }, setup.recovery.map((c) => h('li', {}, h('code', {}, c))))),
      h('p', {}, h('a', { href: url, download: 'evolve-drive-recovery-codes.txt', id: 'codes-download' }, 'Download the codes')),
      h('label', {}, box, ' I saved them'),
      h('div', {}, h('button', { id: 'btn-codes-saved', class: 'primary', onclick: () => {
        if (!box.checked) return say('Tick the box once you have saved the recovery codes.', true);
        say(''); check();
      } }, 'Next'), h('button', { id: 'btn-codes-back', onclick: scan }, 'Back'), cancel)));
  };

  const check = () => {
    const input = h('input', { id: 'codes-first', type: 'text', inputmode: 'numeric', autocomplete: 'one-time-code', spellcheck: 'false', maxlength: '8' });
    const error = h('p', { id: 'codes-error', class: 'error', role: 'alert' });
    const go = async () => {
      const code = input.value.trim();
      if (codeShape(code) !== 'code') { error.textContent = 'Type the 6-digit code your authenticator app shows for Evolve Drive.'; return; }
      error.textContent = '';
      try { await api.send({ secret: setup.secret, code, recovery: setup.hashes }); }
      catch (e) {
        if (e && e.status === 403 && e.data && e.data.error === 'wrong code') { error.textContent = 'That code did not work. Check that the time on your phone is right, then type the code the app shows now.'; return; }
        throw e;
      }
      done(api.replacing ? 'Your new phone is set up. The old phone and the old recovery codes no longer work.' : 'Codes are on. New devices will ask for one, and so will each of your other devices, once.');
    };
    input.onkeydown = (ev) => { if (ev.key === 'Enter' && !ev.isComposing) { ev.preventDefault(); api.guarded(go); } };
    show(h('section', { id: 'codes-check-screen' },
      h('h2', {}, title), step(3, 'check a code'),
      h('label', { for: 'codes-first' }, 'Type the 6-digit code the app shows now'), input, error,
      h('p', { class: 'muted', id: 'codes-then' }, api.replacing ? 'The old phone and the old recovery codes stop working once this one is set up.' : askOnce(api.others)),
      h('div', {}, h('button', { id: 'btn-codes-check', class: 'primary', onclick: () => api.guarded(go) }, api.replacing ? 'Set up this phone' : 'Turn on codes'),
        h('button', { id: 'btn-codes-back', onclick: keep }, 'Back'), cancel)));
    input.focus();
  };

  scan();
}

/**
 * The "Authenticator codes" part of the Devices screen. `api`: { h, checks (the node runs with --totp), status()
 * (GET .../totp), others (names of the other devices), enrol(replacing), setAsk(value), signOutOthers(), turnOff() }.
 */
export async function codesSection(api) {
  const { h } = api;
  const wrap = (...kids) => h('div', { id: 'codes' }, h('h3', {}, 'Authenticator codes'), ...kids);
  if (!api.checks) return wrap(h('p', { class: 'muted', id: 'codes-node' }, NODE_TOO_OLD));
  const s = await api.status();
  if (!s.on) {
    return wrap(h('p', {}, WHAT), h('p', { class: 'muted' }, LIMITS),
      h('p', { id: 'codes-who-asks' }, askOnce(api.others)),
      h('div', {}, h('button', { id: 'btn-codes-on', onclick: () => api.enrol(false) }, 'Turn on codes')));
  }
  const status = [`Codes are on. ${plural(s.codes_left, 'recovery code')} left.`];
  if (s.failed) status.push(`${plural(s.failed, 'failed code attempt')} not yet followed by a right code, on any device or with your Emergency Kit.`);
  if (s.blocked_until) status.push('After too many wrong codes your node takes no code from this device for a while.');
  if (!s.codes_left) status.push('Set up your phone again to get new recovery codes.');
  const opt = (value, text) => h('option', { value, selected: s.ask === value }, text);
  const sel = h('select', { id: 'codes-ask', onchange: () => api.setAsk(sel.value) },
    opt('once', 'Once on each device'), opt('30d', 'Every 30 days'), opt('1d', 'Every day'));
  return wrap(
    h('p', { id: 'codes-status' }, status.join(' ')),
    h('label', { for: 'codes-ask' }, 'Ask for a code'), sel,
    h('div', {},
      h('button', { id: 'btn-codes-phone', onclick: () => api.enrol(true) }, 'Set up a new phone'),
      h('button', { id: 'btn-codes-others', onclick: () => api.signOutOthers() }, 'Sign out other devices'),
      h('button', { id: 'btn-codes-off', onclick: () => api.turnOff() }, 'Turn off codes')),
    h('p', { class: 'muted' }, 'Sign out other devices: each of them asks for a code before it syncs again, and Emergency Kit sign-ins under way end. Log out does that for this device. ' + LIMITS));
}
