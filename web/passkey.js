// Passkeys (Labs, off by default: "evd.labs.passkey"). docs/DESIGN.md "Signing in" (and its limits).
//
// With a passkey this device opens only with the passphrase and one tap: the device key comes from two shares, P from
// the passphrase and B, 32 random bytes kept in the device seal (v3) sealed under a key from each passkey's WebAuthn PRF
// output (the authenticator's HMAC-SHA-256 over a salt Drive chose). Drive uses no WebAuthn signature and checks no
// attestation: only the PRF output, which an authenticator gives to this host alone (the relying party id is the page's
// own host, so every page on that host, on any port, can ask for it), and only after user verification. Passkeys are
// offered only where Drive has its address to itself: elsewhere any script on the address could ask for the same output
// with one tap. Feature detection only, never the user agent. Page text is only ever set with textContent. app.js does
// the storage and the engine calls.
//
// Limits (the page says the first three): copies of the seal made before the first passkey open with the passphrase
// alone, and removing a passkey leaves it in older copies (B is not rotated); a platform passkey with "Open with a tap"
// makes the factor this computer and its PIN or fingerprint; the PRF output crosses classical ECDH (CTAP's PIN/UV
// protocol, the phone-passkey tunnel), so recorded traffic could give B to a future quantum computer, which is why B
// never opens anything alone.

export const LABS = 'evd.labs.passkey';
export const labsOn = () => localStorage.getItem(LABS) === 'on';
export const setLabs = (on) => (on ? localStorage.setItem(LABS, 'on') : localStorage.removeItem(LABS));

/** Whether this browser offers WebAuthn here at all (whether a passkey gives a PRF output shows only at enrolment). */
export const supported = () => typeof PublicKeyCredential === 'function' && !!navigator.credentials
  && typeof navigator.credentials.create === 'function' && window.isSecureContext === true;

/** What a passkey does here. `host`: the relying party, the whole host (any page on it can ask for the same tap). */
export const what = (host) => `With a passkey (a security key, or the passkeys on your phone or computer), this device opens only with your passphrase and a tap of your passkey. Someone who copies this browser's files from then on, or learns your passphrase, cannot open your drive here without it, and a fake page elsewhere cannot use it: a passkey answers only to pages on ${host}.`;
export const limits = (local) => `A passkey does not protect a device that is already unlocked, or one that stays signed in without "Open with a tap". Copies of this browser's files made before you added it still open with your passphrase alone, and removing a passkey does not take it out of such copies. If your passkey is this computer's own (opened with its PIN or fingerprint), "Open with a tap" lets this computer and that PIN or fingerprint open Drive. Your Emergency Kit and your passphrase still open your drive without it, so a lost passkey never loses your files${local ? '' : ' (on a new device; authenticator codes can stop that)'}. Your other devices keep their own way in.`;
/** After a passkey was added. `kept`: '' (nothing kept: the next unlock asks for both), 'kept' (a sign-in kept with the device key, until Drive locks) or 'tap' (Open with a tap). */
export const added = (local, kept = '') => `Passkey added. ${kept === 'tap' ? 'With "Open with a tap", one tap of it opens Drive on this device.' : kept ? 'This browser keeps you signed in until Drive locks; after that this device needs your passphrase and this passkey.' : 'This device now needs your passphrase and this passkey.'} Your Emergency Kit still opens your drive${local ? '' : ' on a new device'}.`;
export const refused = (local) => `This browser or passkey can't add a key to your unlock. Use ${local ? 'a longer passphrase' : 'authenticator codes, or a longer passphrase'}.`;
export const LOST = 'Lost your passkey? Use your Emergency Kit. Your files are safe; this device gets new keys.';
export const ASKS = 'This device also needs one of its passkeys: your browser asks for it after Unlock.';
export const TAP = 'Tap your passkey to open Drive.';
/** Why passkeys are not offered here. Names the host only when this copy lists one (as auth.sharedNote). */
export const sharedNote = (listed) => (listed.length
  ? `For your safety, passkeys are only offered at ${listed[0]}, which runs nothing but Drive.`
  : 'For your safety, passkeys are only offered at an address that runs nothing but Drive, such as your node\'s own address.');
export const UNKNOWN = 'Drive could not check this address just now, so it does not offer passkeys here yet.';

const unhex = (s) => Uint8Array.from(s.match(/../g) || [], (x) => parseInt(x, 16));
const b64u = (u8) => btoa(String.fromCharCode(...u8)).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
const random = (n) => crypto.getRandomValues(new Uint8Array(n));
const same = (a, b) => a.length === b.length && a.every((x, i) => x === b[i]);

/** Whether the stored seal needs a passkey (v3), whatever its slots look like. */
export function needsPasskey(sealJson) {
  try { const s = JSON.parse(sealJson); return !!s && s.v === 3; } catch { return false; }
}

/** The passkeys of the stored seal (v3), `{ id, rp_id, salt, added }` with hex id and salt, or [] (v2: none). */
export function slots(sealJson) {
  try {
    const s = JSON.parse(sealJson);
    return s && s.v === 3 && Array.isArray(s.slots) ? s.slots.filter((x) => x && typeof x.id === 'string' && typeof x.salt === 'string' && typeof x.rp_id === 'string') : [];
  } catch { return []; }
}

const fail = (msg, cause) => Object.assign(new Error(msg), { cause });
function said(e, local) {
  const n = e && e.name;
  if (n === 'NotAllowedError') return 'No passkey answered (cancelled, or it took too long). Nothing was changed.';
  if (n === 'InvalidStateError') return 'That passkey already opens this device. Nothing was changed.';
  if (n === 'AbortError') return 'Stopped. Nothing was changed.';
  if (n === 'SecurityError') return 'This address cannot use passkeys. Nothing was changed.';
  return `${refused(local)} Nothing was changed.`;
}

/** Tells the passkey manager a passkey is no longer used, where the browser can (true); otherwise the page says so. */
export async function forget(rpId, idHex) {
  try {
    if (typeof PublicKeyCredential.signalUnknownCredential !== 'function') return false;
    await PublicKeyCredential.signalUnknownCredential({ rpId, credentialId: b64u(unhex(idHex)) });
    return true;
  } catch { return false; }
}

/**
 * The PRF output of one of `list` (slots of this device for `rpId`), from one tap: `{ id, prf }` (bytes; the caller
 * zeroes prf). User verification is always required: hmac-secret answers differently with and without it.
 */
export async function tap(list, rpId, signal, local = false) {
  const mine = list.filter((s) => s.rp_id === rpId);
  if (!mine.length) throw fail(`This device's passkeys belong to ${list[0] ? list[0].rp_id : 'another address'}. Open Drive there, or use your Emergency Kit.`);
  let a;
  try {
    a = await navigator.credentials.get({ signal, publicKey: {
      rpId, challenge: random(32), userVerification: 'required', timeout: 120000,
      allowCredentials: mine.map((s) => ({ type: 'public-key', id: unhex(s.id) })),
      extensions: { prf: { evalByCredential: Object.fromEntries(mine.map((s) => [b64u(unhex(s.id)), { first: unhex(s.salt) }])) } },
    } });
  } catch (e) {
    if (e && e.name === 'NotAllowedError') throw fail('No passkey answered. Tap one of the passkeys you added on this device, or use your Emergency Kit.', e);
    throw fail(said(e, local), e);
  }
  // the authenticator must say it verified the person (flag UV, bit 2 of authenticatorData's flags byte), not only that the
  // page asked it to
  const ad = a && a.response && a.response.authenticatorData;
  if (!(ad instanceof ArrayBuffer) || ad.byteLength < 37 || !(new Uint8Array(ad)[32] & 0x04)) throw fail('That passkey did not check that it is you (no PIN or fingerprint), so it cannot open Drive here. Use your Emergency Kit.');
  const r = a.getClientExtensionResults().prf;
  if (!r || !r.results || !(r.results.first instanceof ArrayBuffer)) throw fail('That passkey gave no key, so it cannot open Drive here. Use your Emergency Kit.');
  return { id: new Uint8Array(a.rawId), prf: new Uint8Array(r.results.first) };
}

/**
 * Makes a passkey for this device and checks it gives a PRF output: create() asks for the output of a new random salt;
 * some authenticators answer it then, others only say they can (prf.enabled). Either way one get() with the same salt
 * follows, and its output must match the first one when there was one: at most two taps. An authenticator without PRF
 * is refused, and the passkey just made is reported unused where the browser can. `existing`: the slots already here
 * (the same authenticator is not added twice). Resolves to `{ id, salt, prf }` (bytes; the caller zeroes prf).
 */
export async function enrol(rpId, existing, local = false) {
  const salt = random(32);
  const day = new Date().toLocaleDateString(undefined, { year: 'numeric', month: 'short', day: 'numeric' });
  let cred;
  try {
    cred = await navigator.credentials.create({ publicKey: {
      rp: { id: rpId, name: 'Evolve Drive' },
      // A new random user id each time: a passkey manager never replaces one passkey of this device with another.
      user: { id: random(16), name: 'Evolve Drive', displayName: `Evolve Drive, added ${day}` },
      challenge: random(32),
      pubKeyCredParams: [-8, -7, -257].map((alg) => ({ type: 'public-key', alg })),
      // discouraged: a security key keeps no slot for it (allowCredentials is always sent); required: see tap()
      authenticatorSelection: { residentKey: 'discouraged', requireResidentKey: false, userVerification: 'required' },
      excludeCredentials: existing.map((s) => ({ type: 'public-key', id: unhex(s.id) })),
      attestation: 'none', timeout: 120000,
      extensions: { prf: { eval: { first: salt } } },
    } });
  } catch (e) { throw fail(said(e, local), e); }
  const id = new Uint8Array(cred.rawId);
  const idHex = Array.from(id, (b) => b.toString(16).padStart(2, '0')).join('');
  const ext = cred.getClientExtensionResults().prf;
  const first = ext && ext.results && ext.results.first instanceof ArrayBuffer ? new Uint8Array(ext.results.first) : null;
  const unused = async (msg) => {
    if (first) first.fill(0);
    const told = await forget(rpId, idHex);
    return fail(told ? msg : `${msg} If your passkey manager now lists a passkey for this address, delete it there.`);
  };
  if (!first && !(ext && ext.enabled === true)) throw await unused(refused(local));
  let got;
  try { got = await tap([{ id: idHex, salt: Array.from(salt, (b) => b.toString(16).padStart(2, '0')).join(''), rp_id: rpId }], rpId, undefined, local); }
  catch (e) { throw await unused(e.cause && e.cause.name === 'NotAllowedError' ? 'The second tap did not come, so the passkey was not added. Nothing was changed.' : refused(local)); }
  if (!same(got.id, id) || (first && !same(got.prf, first))) { got.prf.fill(0); throw await unused(`The passkey gave two different keys, so it was not added. ${refused(local)}`); }
  if (first) first.fill(0);
  return { id, salt, prf: got.prf };
}

const when = (ms) => new Date(ms).toLocaleString(undefined, { year: 'numeric', month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' });

/**
 * The "Passkeys" part of the Devices screen (or of the Sign-in screen of a browser-only drive). `api`: { h, kind and
 * listed (from auth.origin), local, slots, add(), remove(id) }.
 */
export function section(api) {
  const { h } = api;
  const wrap = (...kids) => h('div', { id: 'passkeys' }, h('h3', {}, 'Passkeys'), h('p', {}, what(location.hostname)), ...kids);
  const rows = api.slots.map((s, i) => h('tr', { class: 'pk', 'data-id': s.id },
    h('td', { class: 'pk-name' }, `Passkey ${i + 1}`, h('div', { class: 'muted' }, Number.isFinite(s.added) && s.added > 0 ? `Added ${when(s.added)}` : 'Added earlier')),
    h('td', { class: 'pk-actions' }, h('button', { class: 'pk-remove', onclick: () => api.remove(s.id) }, 'Remove'))));
  const list = rows.length ? h('table', { id: 'passkey-list' }, h('tbody', {}, rows)) : h('p', { class: 'muted', id: 'passkey-none' }, 'No passkey yet: this device opens with your passphrase alone.');
  if (api.kind !== 'dedicated') return wrap(h('p', { class: 'muted', id: 'passkey-shared' }, api.kind === 'unknown' ? UNKNOWN : sharedNote(api.listed)), rows.length ? list : '');
  if (!supported()) return wrap(h('p', { class: 'muted', id: 'passkey-unsupported' }, refused(api.local)), rows.length ? list : '');
  return wrap(list, h('div', {}, h('button', { id: 'btn-passkey-add', onclick: () => api.add() }, 'Add a passkey')),
    h('p', { class: 'muted', id: 'passkey-limits' }, limits(api.local)));
}

/** A passphrase dialog (adding the first passkey, removing the last one, or turning on "Open with a tap" after a sign-in kept without it). */
export function askPassphrase(h, intro) {
  return new Promise((resolve) => {
    const input = h('input', { id: 'pk-pass', type: 'password', autocomplete: 'current-password' });
    const fin = (v) => { input.value = ''; shade.remove(); resolve(v); };
    const ok = h('button', { type: 'button', id: 'pk-pass-ok', class: 'primary', onclick: () => fin(input.value) }, 'Continue');
    input.onkeydown = (ev) => { if (ev.key === 'Enter' && !ev.isComposing) { ev.preventDefault(); ok.click(); } };
    const shade = h('div', { class: 'shade', 'data-editing': true }, h('div', { class: 'dialog', role: 'dialog', 'aria-modal': 'true', 'aria-labelledby': 'pk-pass-title' },
      h('h2', { id: 'pk-pass-title' }, 'Type your passphrase'), h('p', { id: 'pk-pass-intro' }, intro),
      h('label', { for: 'pk-pass' }, 'Passphrase'), input,
      h('div', { class: 'dlg-actions' }, h('button', { type: 'button', id: 'pk-pass-cancel', onclick: () => fin(null) }, 'Cancel'), ok)));
    document.body.append(shade);
    input.focus();
  });
}
