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

/**
 * Draws the screen. `api`: { h, show, say, engine(), call(method, path), acct(), sync(), back(), rename(), labs }.
 * `rename(label)` asks for and stores this device's own label. `labs`: { on(), set(on) } for the "Change passphrase"
 * test feature, kept on this device only.
 */
export async function devicesScreen(api) {
  const { h, show, say } = api;
  let confirming = null; // the key whose Revoke is waiting for a second click
  const draw = async () => {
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
        actions.push(h('button', { class: 'dev-revoke', onclick: () => { confirming = d.device; draw(); } }, 'Revoke'));
      }
      return h('tr', { class: 'dev', 'data-device': d.device },
        h('td', { class: 'dev-name' }, h('span', { class: 'dev-label' }, name), mine ? h('span', { class: 'badge' }, 'This device') : [],
          h('div', { class: 'muted' }, `Key ${fingerprint(d.device)}`)),
        h('td', { class: 'dev-times muted' }, `Added ${d.added ? day(d.added) : 'unknown'}`, h('br'), `Last used ${ago(d.last_seen)}`),
        h('td', { class: 'dev-actions' }, actions));
    });
    show(h('section', {},
      h('h2', {}, 'Devices'),
      h('p', {}, 'These devices can open your drive. Names are kept inside your encrypted drive; the node only knows each device by its key.'),
      h('table', { id: 'devices' }, h('tbody', {}, rows)),
      h('p', { class: 'muted' }, 'Revoking a device stops it syncing. Anything it already holds, including the keys, stays with it, so revoke a lost or untrusted device and treat what it could open as exposed. An AI assistant added with evolve-drive-mcp shows up here as "AI assistant (computer name)".'),
      api.labs ? h('p', { class: 'muted' }, h('label', {}, h('input', { type: 'checkbox', id: 'labs-change-pass', checked: api.labs.on(), onchange: (ev) => api.labs.set(ev.target.checked) }),
        ' Labs: show "Change passphrase" under your drive (still being tested; this device only)')) : '',
      h('div', {}, h('button', { id: 'btn-devices-back', onclick: () => api.back() }, 'Back'))));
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
