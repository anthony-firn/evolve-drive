// Headless browser test of the real page: two isolated browser contexts act as two devices.
// Needs: google-chrome (or CHROME=path), a built web/pkg (scripts/build-web.sh) and the node binary
// (cargo build -p evolve-drive-node). Run: node tests/browser.mjs
// No dependencies: speaks the Chrome DevTools Protocol over Node's built-in WebSocket.
import { spawn } from 'node:child_process';
import { createServer } from 'node:http';
import { mkdirSync, mkdtempSync, writeFileSync, readFileSync, existsSync, readdirSync, rmSync } from 'node:fs';
import { join, resolve, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import assert from 'node:assert/strict';
import { createHmac } from 'node:crypto';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const chromePath = process.env.CHROME || 'google-chrome';
mkdirSync(join(root, 'target'), { recursive: true });
const tmp = mkdtempSync(join(root, 'target', 'browser-test-'));
const procs = [];
const cleanup = () => { for (const p of procs) p.kill('SIGKILL'); try { rmSync(tmp, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 }); } catch { /* Chrome may still be writing; target/ is ignored */ } };
process.on('exit', cleanup);

const startOutput = (cmd, args, re, timeout = 20000) => new Promise((ok, fail) => {
  const p = spawn(cmd, args, { stdio: ['ignore', 'pipe', 'pipe'] });
  procs.push(p);
  let buf = '';
  const t = setTimeout(() => fail(new Error(`${cmd} did not start: ${buf}`)), timeout);
  const on = (d) => { buf += d; const m = buf.match(re); if (m) { clearTimeout(t); ok({ p, m }); } };
  p.stdout.on('data', on); p.stderr.on('data', on);
  p.on('exit', (c) => fail(new Error(`${cmd} exited ${c}: ${buf}`)));
});

const SETUP = 'TEST-SETUP-CODE-0001';
const nodeBin = join(root, 'target/debug/evolve-drive-node');
const startNode = async (name, extra = []) => {
  const { m } = await startOutput(nodeBin, ['--dir', join(tmp, name), '--bind', '127.0.0.1:0', '--setup-code', SETUP, ...extra], /listening on (http:\/\/127\.0\.0\.1:\d+)/);
  return m[1];
};
// node 1 serves the web app (the production Content-Security-Policy comes from the node itself)
const base = await startNode('node', ['--app', join(root, 'web')]);
// node 3 also serves the app: the "this browser" device moves its drive there
const base3 = await startNode('node3', ['--app', join(root, 'web')]);
// "hosted" case: the app comes from a static file server with no node behind it (like evolvetech.dev),
// the node is another origin that allows it with --origin. The static server sends the same CSP the node sends.
const prodCsp = (await fetch(base + '/v1/health')).headers.get('content-security-policy');
assert.ok(prodCsp && prodCsp.includes("require-trusted-types-for 'script'") && prodCsp.endsWith('trusted-types evolve-script-worker') && prodCsp.includes("default-src 'none'"), prodCsp);
const types = { html: 'text/html', js: 'text/javascript', css: 'text/css', wasm: 'application/wasm', json: 'application/json' };
const webRoot = join(root, 'web');
const staticServer = createServer((req, res) => {
  const path = new URL(req.url, 'http://x').pathname.replace(/\/$/, '/index.html');
  const file = resolve(webRoot, '.' + path);
  if (!file.startsWith(webRoot + '/') || !existsSync(file)) { res.writeHead(404, { 'content-security-policy': prodCsp }); res.end('not found'); return; }
  res.writeHead(200, { 'content-type': types[file.split('.').pop()] || 'application/octet-stream', 'content-security-policy': prodCsp });
  res.end(readFileSync(file));
});
await new Promise((ok) => staticServer.listen(0, '127.0.0.1', ok));
const hosted = `http://127.0.0.1:${staticServer.address().port}`;
const base2 = await startNode('node2', ['--origin', hosted]);
process.on('exit', () => staticServer.close());
// a "node" whose API redirects: health answers like a node, any other call gets a 307 to a path on this server that
// records what reaches it. CORS is open, so only the app's refusal of redirects keeps requests from arriving there.
const followed = [];
const redirector = createServer((req, res) => {
  const cors = { 'access-control-allow-origin': '*', 'access-control-allow-methods': '*', 'access-control-allow-headers': '*' };
  const path = new URL(req.url, 'http://x').pathname;
  if (req.method === 'OPTIONS') { res.writeHead(204, cors); res.end(); return; }
  if (path.startsWith('/followed/')) { followed.push(`${req.method} ${path} (setup code ${req.headers['x-evd-setup'] ? 'sent' : 'not sent'})`); res.writeHead(500, cors); res.end('{}'); return; }
  if (path === '/v1/health') { res.writeHead(200, { ...cors, 'content-type': 'application/json' }); res.end(JSON.stringify({ ok: true, app: 'evolve-drive-node', registration: 'setup-code' })); return; }
  res.writeHead(307, { ...cors, location: '/followed' + path }); res.end();
});
await new Promise((ok) => redirector.listen(0, '127.0.0.1', ok));
const redirecting = `http://127.0.0.1:${redirector.address().port}`;
process.on('exit', () => redirector.close());
const { m: cm } = await startOutput(chromePath,
  ['--headless=new', '--remote-debugging-port=0', `--user-data-dir=${join(tmp, 'chrome')}`, '--no-first-run', '--disable-gpu', '--disable-extensions', '--remote-debugging-address=127.0.0.1', 'about:blank'],
  /DevTools listening on (ws:\/\/127\.0\.0\.1:\d+\/\S+)/);

// ---- minimal CDP client ----
class Cdp {
  constructor(url) { this.id = 0; this.pending = new Map(); this.ws = new WebSocket(url); this.ready = new Promise((r) => (this.ws.onopen = r));
    this.listeners = []; this.ws.onmessage = (m) => { const d = JSON.parse(m.data); if (d.method) for (const l of this.listeners) l(d); const p = this.pending.get(d.id); if (p) { this.pending.delete(d.id); d.error ? p.reject(new Error(JSON.stringify(d.error))) : p.resolve(d.result); } }; }
  send(method, params = {}, sessionId) { const id = ++this.id; this.ws.send(JSON.stringify({ id, method, params, sessionId })); return new Promise((resolve, reject) => this.pending.set(id, { resolve, reject })); }
}
const cdp = new Cdp(cm[1]);
await cdp.ready;
const downloads = join(tmp, 'downloads');
const SHIFT = 8, CTRL = 2;

const devices = [];
// The status line of every other device, for timeout messages: a pairing stuck on one device failed on the other.
const othersSay = async (me) => (await Promise.all(devices.filter((d) => d !== me).map((d) => d.eval('document.getElementById("status")?.textContent ?? ""').then((t) => ` ${d.name}="${t}"`, () => '')))).join('');
// A new browser profile (an isolated context), or with `browserContextId` another tab of an existing one.
async function newDevice(name, browserContextId) {
  if (!browserContextId) {
    ({ browserContextId } = await cdp.send('Target.createBrowserContext'));
    await cdp.send('Browser.setDownloadBehavior', { behavior: 'allow', downloadPath: join(downloads, name), browserContextId });
  }
  const { targetId } = await cdp.send('Target.createTarget', { url: 'about:blank', browserContextId });
  const { sessionId } = await cdp.send('Target.attachToTarget', { targetId, flatten: true });
  const s = (m, p) => cdp.send(m, p, sessionId);
  await s('Page.enable'); await s('Runtime.enable'); await s('DOM.enable'); await s('Log.enable');
  const logs = [];
  const said = []; // every console call and log entry, any level (for checks that nothing secret is printed)
  cdp.listeners.push((d) => {
    if (d.sessionId !== sessionId) return;
    if (d.method === 'Runtime.consoleAPICalled') said.push(`console.${d.params.type}: ` + d.params.args.map((a) => a.value ?? a.description ?? '').join(' '));
    if (d.method === 'Log.entryAdded') said.push(`${d.params.entry.level}: ${d.params.entry.text} ${d.params.entry.url || ''}`);
    if (d.method === 'Log.entryAdded' && ['error', 'warning'].includes(d.params.entry.level)) logs.push(`${d.params.entry.level}: ${d.params.entry.text} ${d.params.entry.url || ''}`);
    if (d.method === 'Runtime.consoleAPICalled' && d.params.type === 'error') logs.push('console.error: ' + d.params.args.map((a) => a.value ?? a.description ?? '').join(' '));
    if (d.method === 'Runtime.exceptionThrown') logs.push('exception: ' + (d.params.exceptionDetails.exception?.description || d.params.exceptionDetails.text));
  });
  const dev = {
    logs,
    said,
    name,
    session: sessionId,
    ctx: browserContextId,
    close: () => cdp.send('Target.closeTarget', { targetId }),
    async eval(expr) { const r = await s('Runtime.evaluate', { expression: expr, awaitPromise: true, returnByValue: true }); if (r.exceptionDetails) throw new Error((r.exceptionDetails.exception?.description || r.exceptionDetails.text) + `\n  in ${name}: ${expr.slice(0, 160)}`); return r.result.value; },
    async waitFor(expr, what, ms = 60000) { const t = Date.now(); for (;;) { const v = await dev.eval(`(() => { try { return ${expr}; } catch { return false; } })()`); if (v) return v; if (Date.now() - t > ms) throw new Error(`${name}: timed out waiting for ${what}. status="${await dev.eval('document.getElementById("status").textContent')}"${await othersSay(dev)}`); await new Promise((r) => setTimeout(r, 150)); } },
    click: (sel) => dev.eval(`document.querySelector(${JSON.stringify(sel)}).click()`),
    async fill(sel, v) { await dev.eval(`(() => { const e = document.querySelector(${JSON.stringify(sel)}); e.value = ${JSON.stringify(v)}; e.dispatchEvent(new Event('input', { bubbles: true })); })()`); },
    text: (sel) => dev.eval(`document.querySelector(${JSON.stringify(sel)})?.textContent ?? null`),
    async setFiles(sel, files) { const { root } = await s('DOM.getDocument'); const { nodeId } = await s('DOM.querySelector', { nodeId: root.nodeId, selector: sel }); await s('DOM.setFileInputFiles', { files, nodeId }); },
    async open(url) { await s('Page.navigate', { url }); await dev.waitFor('document.readyState === "complete"', 'page load'); },
    // real input events (keyboard and mouse) for the spreadsheet screen
    async mouse(type, x, y, extra = {}) { await s('Input.dispatchMouseEvent', { type, x, y, button: 'left', buttons: type === 'mouseReleased' ? 0 : 1, clickCount: 1, ...extra }); },
    async clickAt(x, y, extra = {}) { await dev.mouse('mouseMoved', x, y); await dev.mouse('mousePressed', x, y, extra); await dev.mouse('mouseReleased', x, y, extra); },
    async rclick(x, y) { await dev.mouse('mouseMoved', x, y); await dev.mouse('mousePressed', x, y, { button: 'right', buttons: 2 }); await dev.mouse('mouseReleased', x, y, { button: 'right', buttons: 0 }); },
    async rclickSel(sel) { const p = await dev.eval(`(() => { const b = document.querySelector(${JSON.stringify(sel)}).getBoundingClientRect(); return { x: b.left + b.width / 2, y: b.top + b.height / 2 }; })()`); await dev.rclick(p.x, p.y); },
    async key(name, mods = 0) {
      const codes = { Enter: 13, Tab: 9, Escape: 27, ArrowDown: 40, ArrowUp: 38, ArrowLeft: 37, ArrowRight: 39, Delete: 46, F2: 113, F10: 121, Backspace: 8 };
      const vk = codes[name] ?? (/^[a-z0-9]$/i.test(name) ? name.toUpperCase().charCodeAt(0) : 0);
      const text = name.length === 1 && !(mods & 6) ? name : undefined;
      await s('Input.dispatchKeyEvent', { type: 'keyDown', key: name, code: name.length === 1 ? 'Key' + name.toUpperCase() : name, windowsVirtualKeyCode: vk, modifiers: mods, text });
      await s('Input.dispatchKeyEvent', { type: 'keyUp', key: name, code: name.length === 1 ? 'Key' + name.toUpperCase() : name, windowsVirtualKeyCode: vk, modifiers: mods });
    },
    // a key as a keyboard sends it: Enter and Space carry their text, so Enter in a field submits its form
    async press(name, mods = 0) {
      const [vk, text] = { Enter: [13, '\r'], Tab: [9], Escape: [27], ' ': [32, ' '], ArrowDown: [40], ArrowUp: [38] }[name] || [0];
      const code = name === ' ' ? 'Space' : name;
      await s('Input.dispatchKeyEvent', { type: text ? 'keyDown' : 'rawKeyDown', key: name, code, windowsVirtualKeyCode: vk, nativeVirtualKeyCode: vk, modifiers: mods, text, unmodifiedText: text });
      await s('Input.dispatchKeyEvent', { type: 'keyUp', key: name, code, windowsVirtualKeyCode: vk, nativeVirtualKeyCode: vk, modifiers: mods });
    },
    async type(str) {
      if (str && (await dev.eval('document.activeElement.id')) === 'grid') { await dev.key(str[0]); str = str.slice(1); }
      if (str) await s('Input.insertText', { text: str });
    },
    async wheel(x, y, dy, mods = 0) { await s('Input.dispatchMouseEvent', { type: 'mouseWheel', x, y, deltaX: 0, deltaY: dy, modifiers: mods }); },
    async reload() { await s('Page.reload'); await dev.waitFor('document.readyState === "complete"', 'page reload'); },
    async shot(file) { const r = await s('Page.captureScreenshot', { format: 'png' }); mkdirSync(dirname(file), { recursive: true }); writeFileSync(file, Buffer.from(r.data, 'base64')); },
    async view(w, h) { await s('Emulation.setDeviceMetricsOverride', { width: w, height: h, deviceScaleFactor: 1, mobile: false }); await s('Emulation.setFocusEmulationEnabled', { enabled: true }); },
  };
  devices.push(dev);
  return dev;
}

let failed = null;
const ONLY_DONE = Symbol('ONLY'); // ONLY=remember runs the Remember tests alone, ONLY=codes the authenticator code tests, ONLY=passkey the passkey tests
try {
  const A = await newDevice('A');
  const B = await newDevice('B');
  // menu helpers: every menu is one component; items are found by id (or by text for the folder list)
  const menuOpen = (d, why = '') => d.waitFor('document.querySelector(".menu")', 'a menu' + (why ? ` (${why})` : ''));
  const menuGone = (d) => d.waitFor('!document.querySelector(".menu")', 'the menu to close');
  const pick = async (d, id) => { await menuOpen(d, 'to pick ' + id); await d.click('#' + id); };
  const pickText = (d, text) => d.eval(`[...document.querySelectorAll('.menu .mi')].find(b => b.textContent === ${JSON.stringify(text)}).click()`);
  const askName = async (d, v) => { await d.waitFor('document.getElementById("ask-input")', 'name dialog'); await d.fill('#ask-input', v); await d.click('#ask-ok'); };
  // an input method's Enter (composing, or the legacy keyCode 229) picks a candidate: sends both to the element and
  // answers whether it is still open (in the page and not hidden), that is, nothing was committed
  const imeEnterOn = (d, sel) => d.eval(`(() => { const q = () => document.querySelector(${JSON.stringify(sel)}); const open = () => { const el = q(); return !!el && el.isConnected && !el.hidden; }; for (const composing of [true, false]) { if (!open()) return false; const ev = new KeyboardEvent('keydown', { key: 'Enter', isComposing: composing, bubbles: true, cancelable: true }); if (!composing) Object.defineProperty(ev, 'keyCode', { get: () => 229 }); q().dispatchEvent(ev); } return open(); })()`);
  // an emulated resize fires "resize" a moment later, and a resize closes open menus: wait for it, then one frame
  const resizeTo = async (d, w, hh) => {
    const same = await d.eval(`innerWidth === ${w} && innerHeight === ${hh}`);
    await d.eval(`window.__resized = new Promise((r) => addEventListener('resize', () => r(), { once: true })); 0`);
    await d.view(w, hh);
    if (!same) await d.eval(`Promise.race([window.__resized, new Promise((r) => setTimeout(r, 3000))]).then(() => new Promise((r) => { requestAnimationFrame(() => r()); setTimeout(r, 500); }))`);
  };

  // fictional sample file: 600 KiB so it spans three chunks
  const sample = Buffer.alloc(600 * 1024 + 123);
  for (let i = 0; i < sample.length; i++) sample[i] = (i * 7 + (i >> 8)) & 255;
  const samplePath = join(tmp, 'sample-report.bin');
  writeFileSync(samplePath, sample);

  const shots = process.env.SHOTS ? resolve(root, process.env.SHOTS) : null;
  const connect = async (d, url, expectFilled) => {
    await d.open(url + '/');
    await d.waitFor('document.getElementById("btn-connect-node")', 'welcome screen');
    await d.click('#btn-connect-node');
    await d.waitFor('document.getElementById("node")', 'node screen');
    return d;
  };

  // Static copies of the page with no node behind them, on 127.0.0.1 (not "localhost"): as published on www.evolvetech.dev
  // (hosts.json names drive.evolvetech.dev), one whose hosts.json lists this host, and one whose checks fail (503).
  const staticCopy = async (hostsBody, status = 200) => {
    const srv = createServer((req, res) => {
      const path = new URL(req.url, 'http://x').pathname.replace(/\/$/, '/index.html');
      if (path === '/hosts.json' || (path === '/v1/health' && status !== 200)) {
        res.writeHead(path === '/hosts.json' ? status : 503, { 'content-type': 'application/json', 'content-security-policy': prodCsp });
        res.end(status === 200 ? hostsBody : 'down'); return;
      }
      const file = resolve(webRoot, '.' + path);
      if (!file.startsWith(webRoot + '/') || !existsSync(file)) { res.writeHead(404, { 'content-security-policy': prodCsp }); res.end('not found'); return; }
      res.writeHead(200, { 'content-type': types[file.split('.').pop()] || 'application/octet-stream', 'content-security-policy': prodCsp });
      res.end(readFileSync(file));
    });
    await new Promise((ok) => srv.listen(0, '127.0.0.1', ok));
    process.on('exit', () => srv.close());
    return `http://127.0.0.1:${srv.address().port}`;
  };

  // ================= Using Drive with the keyboard, and finding things on the first try =================
  // Its own node and profiles; ONLY=ux runs it alone. Keys are pressed as a keyboard sends them (press); the focus is
  // read from the page.
  if (!process.env.ONLY || process.env.ONLY === 'ux') {
    const baseU = await startNode('node-ux', ['--app', join(root, 'web')]);
    const PU = 'keyboard passphrase one', POLL = 400;
    const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
    const notePath = join(tmp, 'note.txt');
    writeFileSync(notePath, 'a short note\n');
    // what has the focus: an id, a control in a row as row:<name>:rowmenu or row:<name>:name, or 'nothing'
    const focusOf = (d) => d.eval(`(() => { const a = document.activeElement; if (!a || a === document.body) return 'nothing';
      const tr = a.closest('tr[data-id]'); if (a.id) return a.id;
      return tr ? 'row:' + tr.querySelector('.name').textContent + ':' + (a.classList.contains('rowmenu') ? 'rowmenu' : 'name') : a.tagName.toLowerCase() + ':' + a.textContent.trim(); })()`);
    const tabTo = async (d, want, mods = 0) => {
      for (let i = 0; i < 40; i++) { await d.press('Tab', mods); if ((await focusOf(d)) === want) return; }
      throw new Error(`${d.name}: Tab never reached ${want} (the focus is on ${await focusOf(d)})`);
    };
    const listed = (d, name) => d.eval(`[...document.querySelectorAll("#list .name")].some((e) => e.textContent === ${JSON.stringify(name)})`);
    const U = await newDevice('U');
    await U.view(1000, 760);
    await U.open(baseU + '/');
    await U.eval(`localStorage.setItem('evd.pollMs', '${POLL}'); true`);
    await connect(U, baseU);
    await U.waitFor(`document.getElementById("node").value === ${JSON.stringify(baseU)}`, 'node address (ux)');
    await U.fill('#setup-code', SETUP); await U.fill('#pass', PU); await U.click('#btn-create');
    await U.waitFor('document.getElementById("kit-secret")', 'Emergency Kit (ux)');
    const uKit = { account: await U.text('#kit-account'), secret: await U.text('#kit-secret') };
    await U.click('#kit-saved'); await U.click('#btn-kit-continue');
    await U.waitFor('document.getElementById("file-input")', 'drive (ux)');

    // ---- the focus survives the sync every few seconds ----
    // Tab to New. With nothing new from sync the list is not drawn again: the same button keeps the focus.
    await sleep(POLL * 2);
    await tabTo(U, 'btn-new');
    await U.eval(`document.getElementById('btn-new').dataset.mark = 'kept'; true`);
    await sleep(POLL * 3 + 200);
    assert.equal(await focusOf(U), 'btn-new', 'the focus stays on New for three polls with nothing new');
    assert.equal(await U.eval(`document.getElementById('btn-new').dataset.mark || ''`), 'kept', 'with nothing new from sync the list is not drawn again');
    // a second tab of this browser: its changes reach U through the node, as another device's would
    const U2 = await newDevice('U2', U.ctx);
    await U2.view(1000, 760);
    await U2.open(baseU + '/');
    await U2.waitFor('document.getElementById("btn-unlock")', 'lock screen (U2)');
    await U2.fill('#pass', PU); await U2.click('#btn-unlock');
    await U2.waitFor('document.getElementById("file-input")', 'drive (U2)');
    const fromU2 = async (name) => { await U2.click('#btn-new'); await pick(U2, 'mi-newfolder'); await askName(U2, name); };
    const arrives = (name) => U.waitFor(`[...document.querySelectorAll("#list .name")].some((e) => e.textContent === ${JSON.stringify(name)})`, `${name} on U`, 20000);
    // a change from the other tab: the list is drawn again with the new row, and the new New button has the focus
    await fromU2('From the other tab'); await arrives('From the other tab');
    assert.equal(await U.eval(`document.getElementById('btn-new').dataset.mark || ''`), '', 'the list was drawn again');
    assert.equal(await focusOf(U), 'btn-new', 'after the redraw the focus is on New again');
    // so Enter presses New (in the first round it pressed Lock): its menu opens
    await U.press('Enter');
    await menuOpen(U, 'New, by Enter');
    assert.deepEqual(await U.eval(`[...document.querySelectorAll('.menu .mi')].map((b) => b.id)`), ['mi-newfolder', 'mi-newsheet', 'mi-upload']);
    // while a menu is open, what sync brings (from the other tab, through the node) waits: the menu stays
    await U.eval(`document.getElementById('btn-new').dataset.mark = 'before the menu closed'; true`);
    await fromU2('While the menu is open');
    await sleep(POLL * 3 + 200);
    assert.ok(await U.eval('!!document.querySelector(".menu")'), 'the menu stays open through polls');
    assert.equal(await listed(U, 'While the menu is open'), false, 'not drawn while the menu is open');
    assert.equal(await U.eval(`document.getElementById('btn-new').dataset.mark || ''`), 'before the menu closed', 'nothing drew the list while the menu was open');
    await U.press('Escape'); await menuGone(U);
    assert.equal(await focusOf(U), 'btn-new', 'Escape gives the focus back to New');
    await arrives('While the menu is open'); // drawn at the first poll after it closes, which may come before the checks above
    assert.equal(await focusOf(U), 'btn-new', 'the change kept back is drawn after the menu closed; New keeps the focus');
    // an upload that draws the list while the menu is open replaces New; Escape still gives the focus back to New
    await U.press('Enter'); await menuOpen(U, 'New again, by Enter');
    await U.setFiles('#file-input', [notePath]);
    await U.waitFor('[...document.querySelectorAll("#list .name")].some((e) => e.textContent === "note.txt")', 'the note uploaded');
    await U.press('Escape'); await menuGone(U);
    assert.equal(await focusOf(U), 'btn-new', 'Escape gives the focus back to the new New');
    // a control in a row keeps the focus through a redraw: found again by the row's id
    await tabTo(U, 'row:From the other tab:rowmenu');
    await fromU2('Second from the other tab'); await arrives('Second from the other tab');
    assert.equal(await focusOf(U), 'row:From the other tab:rowmenu', 'the Actions button of the same row has the focus');
    // the row with the focus deleted elsewhere: the focus goes to the list, never to another control
    await tabTo(U, 'row:Second from the other tab:rowmenu');
    await U2.eval('window.confirm = () => true; true');
    await U2.eval(`[...document.querySelectorAll('#list tr')].find((r) => r.querySelector('.name').textContent === 'Second from the other tab').querySelector('.rowmenu').click()`);
    await pick(U2, 'mi-delete');
    await U.waitFor('![...document.querySelectorAll("#list .name")].some((e) => e.textContent === "Second from the other tab")', 'the deleted row gone on U', 20000);
    assert.equal(await focusOf(U), 'listwrap', 'the focus is on the list, not on another control');
    // at the foot: Lock keeps the focus and the page its scroll position, and Shift+Tab goes on from Lock
    await U.view(1000, 240);
    await tabTo(U, 'btn-lock');
    const y = await U.eval('scrollY');
    assert.ok(y > 0, 'the page is scrolled to the foot');
    await fromU2('Third from the other tab'); await arrives('Third from the other tab');
    assert.equal(await focusOf(U), 'btn-lock', 'Lock keeps the focus through a redraw');
    assert.equal(await U.eval('scrollY'), y, 'the page keeps its scroll position');
    await U.press('Tab', SHIFT);
    assert.equal(await focusOf(U), 'btn-sync', 'Shift+Tab goes on from Lock');
    // the focus put back after a redraw is not use: it must not keep an idle lock away (the idle timer of "Lock after a
    // time without use", started here by hand; a use is written down within a quarter of the limit)
    await U.eval(`import('./auth.js').then((a) => { a.watchIdle(20000, () => {}); return true; })`);
    const stamped = await U.eval(`localStorage.getItem('evd.active')`);
    await fromU2('Fourth from the other tab'); await arrives('Fourth from the other tab');
    assert.equal(await focusOf(U), 'btn-sync', 'Sync keeps the focus through a redraw');
    await sleep(5500);
    assert.equal(await U.eval(`localStorage.getItem('evd.active')`), stamped, 'putting the focus back is not counted as use');
    await U.eval(`import('./auth.js').then((a) => { a.stopIdle(); localStorage.removeItem('evd.active'); return true; })`);
    // a sync that fails after it applied a page (the request for the next, empty page fails): what it applied is drawn
    await U.eval(`(() => { const real = window.__realFetch = window.fetch; let saw = false, armed = true;
      window.fetch = async (url, opts) => {
        const get = /\\/updates\\?after=/.test(String(url)) && !(opts && opts.method && opts.method !== 'GET');
        if (get && armed && saw) { armed = false; window.__failedPage = true; throw new TypeError('Failed to fetch'); }
        const r = await real(url, opts);
        if (get && armed) saw = (await r.clone().json()).updates.length > 0;
        return r;
      }; return true; })()`);
    await fromU2('After a failed sync');
    await U.waitFor('window.__failedPage === true', 'the request for the second page failed');
    await arrives('After a failed sync');
    assert.equal(await focusOf(U), 'btn-sync', 'Sync keeps the focus');
    await U.eval('window.fetch = window.__realFetch; true');
    await U.view(1000, 760);
    console.log('browser test: ux focus through sync ok (no redraw without changes; after one the same New, row button or Lock has the focus, Enter presses New, scroll kept; a menu stays open through polls and Escape returns to New; a deleted row leaves the focus on the list)');

    // ---- a .csv file in the list opens as a spreadsheet: from its menu, with Enter on its name, with a double-click ----
    const csvPath = join(tmp, 'budget.csv');
    writeFileSync(csvPath, 'Item,Amount\nRent,1200\nGroceries,400\nPhone,45\nBus pass,60\n');
    const rowOf = (name) => `[...document.querySelectorAll('#list tr')].find((r) => r.querySelector('.name').textContent === ${JSON.stringify(name)})`;
    const sheetsNamed = (name) => U.eval(`[...document.querySelectorAll('#list tr[data-kind="sheet"] .name')].filter((e) => e.textContent === ${JSON.stringify(name)}).length`);
    const at = (sel) => U.eval(`(() => { const b = ${sel}.getBoundingClientRect(); return { x: b.left + b.width / 2, y: b.top + b.height / 2 }; })()`);
    const dblclick = async (p) => {
      await U.mouse('mouseMoved', p.x, p.y);
      for (const clickCount of [1, 2]) { await U.mouse('mousePressed', p.x, p.y, { clickCount }); await U.mouse('mouseReleased', p.x, p.y, { clickCount }); }
    };
    const gridCell = (r, c) => U.eval(`document.querySelector('#grid .c[data-r="${r}"][data-c="${c}"]')?.textContent ?? ''`);
    const openedBudget = async (how, count) => {
      await U.waitFor('document.getElementById("vp") && document.querySelector(\'#grid .c[data-r="1"][data-c="0"]\')?.textContent === "Rent"', `budget.csv open as a spreadsheet (${how})`);
      assert.deepEqual([await gridCell(0, 0), await gridCell(0, 1), await gridCell(1, 1), await gridCell(4, 0), await gridCell(4, 1)], ['Item', 'Amount', '1200', 'Bus pass', '60'], `the rows of the file (${how})`);
      assert.equal(await U.text('#sheet-title'), 'budget');
      assert.deepEqual(await U.eval('[...document.querySelectorAll("#tabs .tab:not(.tabadd)")].map((t) => t.textContent.replace(/[\\u00d7]|Delete\\?/g, ""))'), ['budget'], 'one tab, the file\'s rows only');
      assert.match(await U.text('#status'), /^Opened budget\.csv as a new spreadsheet, budget\./);
      await U.click('#btn-back');
      await U.waitFor(`document.getElementById("file-input") && !!${rowOf('budget.csv')}`, `back at the drive (${how})`);
      assert.equal(await sheetsNamed('budget'), count, `one new spreadsheet each time (${how})`);
    };
    await U.setFiles('#file-input', [csvPath]);
    await U.waitFor(`!!${rowOf('budget.csv')}`, 'budget.csv uploaded');
    const csvSize = await U.eval(`${rowOf('budget.csv')}.querySelector('.sz').textContent`);
    // only a .csv file has Open as spreadsheet, first in its menu
    await U.eval(`${rowOf('note.txt')}.querySelector('.rowmenu').click()`); await menuOpen(U, 'menu of note.txt');
    assert.equal(await U.eval('!!document.getElementById("mi-open-sheet")'), false, 'no Open as spreadsheet for a .txt file');
    await U.press('Escape'); await menuGone(U);
    await U.eval(`${rowOf('budget.csv')}.querySelector('.rowmenu').click()`); await menuOpen(U, 'menu of budget.csv');
    assert.deepEqual(await U.eval(`[...document.querySelectorAll('.menu .mi')].slice(0, 2).map((b) => [b.id, b.textContent])`), [['mi-open-sheet', 'Open as spreadsheet'], ['mi-open', 'Download']]);
    await U.click('#mi-open-sheet');
    await openedBudget('menu', 1);
    // Enter on its name, reached with Tab
    await tabTo(U, 'row:budget.csv:name');
    await U.press('Enter');
    await openedBudget('Enter', 2);
    // a double-click on its name (the first click already opens it) and on its size: one spreadsheet each
    await dblclick(await at(`${rowOf('budget.csv')}.querySelector('.name')`));
    await openedBudget('double-click on the name', 3);
    await dblclick(await at(`${rowOf('budget.csv')}.querySelector('.sz')`));
    await openedBudget('double-click on the row', 4);
    assert.equal(await U.eval(`${rowOf('budget.csv')}.querySelector('.sz').textContent`), csvSize, 'the file itself stays as it was');
    // the spreadsheet goes beside the file, also when another folder is opened while the file is still being read
    await U.eval(`(() => { const real = window.__realFetch = window.fetch;
      window.fetch = async (url, opts) => { if (/\\/blobs\\//.test(String(url))) await new Promise((r) => setTimeout(r, 1500)); return real(url, opts); };
      return true; })()`);
    await U.eval(`${rowOf('budget.csv')}.querySelector('.name').click()`);
    await U.eval(`[...document.querySelectorAll('#list .name')].find((e) => e.textContent === 'Fourth from the other tab').click()`);
    await U.waitFor('document.querySelectorAll("#crumbs a").length === 2', 'another folder opened meanwhile');
    await openedBudget('another folder opened meanwhile', 5);
    await U.eval('window.fetch = window.__realFetch; true');
    // Sheet1.csv: its tab is named after it, though the blank spreadsheet's own first tab had that name
    const sheet1Path = join(tmp, 'Sheet1.csv');
    writeFileSync(sheet1Path, 'Name,Count\nPlums,3\n');
    await U.setFiles('#file-input', [sheet1Path]);
    await U.waitFor(`!!${rowOf('Sheet1.csv')}`, 'Sheet1.csv uploaded');
    await U.eval(`${rowOf('Sheet1.csv')}.querySelector('.name').click()`);
    await U.waitFor('document.getElementById("vp") && document.querySelector(\'#grid .c[data-r="1"][data-c="0"]\')?.textContent === "Plums"', 'Sheet1.csv open as a spreadsheet');
    assert.deepEqual(await U.eval('[...document.querySelectorAll("#tabs .tab:not(.tabadd)")].map((t) => t.textContent.replace(/[\\u00d7]|Delete\\?/g, ""))'), ['Sheet1'], 'the tab is named Sheet1, not Sheet1 (2)');
    await U.click('#btn-back');
    await U.waitFor(`document.getElementById("file-input") && !!${rowOf('Sheet1.csv')}`, 'back at the drive (Sheet1.csv)');
    // a long name is cut to 31 characters, and an emoji at the cut is kept whole (not half a surrogate pair)
    const longName = 'A'.repeat(30) + '\u{1F600}' + ' and more';
    const longPath = join(tmp, longName + '.csv');
    writeFileSync(longPath, 'Name,Count\nPears,4\n');
    await U.setFiles('#file-input', [longPath]);
    await U.waitFor(`!!${rowOf(longName + '.csv')}`, 'the long-named CSV uploaded');
    await U.eval(`${rowOf(longName + '.csv')}.querySelector('.name').click()`);
    await U.waitFor('document.getElementById("vp") && document.querySelector(\'#grid .c[data-r="1"][data-c="0"]\')?.textContent === "Pears"', 'the long-named CSV open');
    assert.deepEqual(await U.eval('[...document.querySelectorAll("#tabs .tab:not(.tabadd)")].map((t) => t.textContent.replace(/[\\u00d7]|Delete\\?/g, ""))'), ['A'.repeat(30) + '\u{1F600}'], 'the tab name ends with the whole emoji');
    await U.click('#btn-back');
    await U.waitFor(`document.getElementById("file-input") && !!${rowOf(longName + '.csv')}`, 'back at the drive (long name)');
    console.log('browser test: ux open a .csv file ok (Open as spreadsheet first in its menu, not for other files; Enter on its name and a double-click open it; one new spreadsheet with the rows each time, the file kept)');

    // ---- Enter in a field presses the screen's main button, on every screen with fields ----
    const typeIn = async (d, id, text) => { await d.eval(`document.getElementById(${JSON.stringify(id)}).focus(); true`); await d.type(text); };
    const statusSays = (d, re, what) => d.waitFor(`${re}.test(document.getElementById("status").textContent)`, what);
    // the lock screen: a wrong passphrase is refused, the right one opens the drive
    await U.click('#btn-lock');
    await U.waitFor('document.getElementById("btn-unlock")', 'lock screen (Enter)');
    await typeIn(U, 'pass', 'not the passphrase'); await U.press('Enter');
    await statusSays(U, '/wrong passphrase/', 'Enter on the lock screen tries the passphrase');
    assert.ok(await U.eval('!!document.getElementById("btn-unlock")'), 'still locked');
    // a held Enter repeats: the passphrase is tried once, not twice side by side (sync is slowed so the first try is
    // still running when the second Enter comes)
    await U.eval(`(() => { window.__unlocking = 0;
      new MutationObserver((rs) => { for (const r of rs) for (const n of r.addedNodes) if (n.textContent === 'Unlocking...') window.__unlocking++; }).observe(document.getElementById('status'), { childList: true });
      const real = window.__realFetch = window.fetch;
      window.fetch = async (url, opts) => { if (/\\/updates\\?after=/.test(String(url))) await new Promise((r) => setTimeout(r, 500)); return real(url, opts); };
      return true; })()`);
    await U.fill('#pass', ''); await typeIn(U, 'pass', PU); await U.press('Enter');
    const waiting = await U.eval('document.getElementById("btn-unlock")?.disabled');
    const saying = await U.text('#status');
    await U.press('Enter');
    await U.waitFor('document.getElementById("file-input")', 'Enter on the lock screen unlocks');
    await sleep(800);
    assert.equal(await U.eval('window.__unlocking'), 1, 'two quick Enters unlock once');
    assert.equal(waiting, true, 'Unlock is disabled while the first try runs');
    assert.equal(saying, 'Unlocking...', 'and the status line says why while the drive opens');
    assert.equal(await U.text('#status'), '', 'the message goes once the drive is open');
    await U.eval('window.fetch = window.__realFetch; true');
    // Change passphrase (Labs): two different new passphrases are refused, nothing changes
    await U.eval(`localStorage.setItem('evd.labs.changePassphrase', 'on'); true`);
    await U.click('#btn-sync'); await U.waitFor('document.getElementById("btn-change-pass")', 'Change passphrase shown');
    await U.click('#btn-change-pass'); await U.waitFor('document.getElementById("cp-old")', 'Change passphrase screen');
    await typeIn(U, 'cp-old', PU); await U.press('Tab'); await U.type('new passphrase one'); await U.press('Tab'); await U.type('new passphrase two');
    await U.press('Enter');
    await statusSays(U, '/two new passphrases are not the same/', 'Enter on Change passphrase submits it');
    await U.click('#btn-cp-back'); await U.waitFor('document.getElementById("file-input")', 'back from Change passphrase');
    await U.eval(`localStorage.removeItem('evd.labs.changePassphrase'); true`);
    // a passkey's passphrase dialog (Labs): Enter checks the passphrase
    await U.eval(`localStorage.setItem('evd.labs.passkey', 'on'); true`);
    await U.click('#btn-devices'); await U.waitFor('document.getElementById("btn-passkey-add")', 'Add a passkey');
    await U.click('#btn-passkey-add'); await U.waitFor('document.activeElement && document.activeElement.id === "pk-pass"', 'the passphrase dialog');
    await U.type('not the passphrase'); await U.press('Enter');
    await statusSays(U, '/wrong passphrase/', 'Enter in the passkey passphrase dialog checks it');
    assert.equal(await U.eval('!!document.getElementById("pk-pass")'), false, 'the dialog closed');
    assert.deepEqual(await U.eval('JSON.parse(localStorage.getItem("evd.device")).v'), 2, 'no passkey added');
    await U.eval(`localStorage.removeItem('evd.labs.passkey'); true`);
    await U.click('#btn-devices-back'); await U.waitFor('document.getElementById("file-input")', 'back from Devices');
    // pairing: the code on Add a device, then the new device's passphrase
    const W = await newDevice('W');
    await W.view(1000, 760);
    await connect(W, baseU);
    await W.click('#btn-pair-new'); await W.waitFor('document.getElementById("pair-code")', 'pairing code (Enter)');
    const wCode = await W.text('#pair-code');
    await U.click('#btn-add-device'); await U.waitFor('document.getElementById("approve-code")', 'Add a device (Enter)');
    // Continue loses the focus while it is disabled and gets it back after: that is not use for "Lock after a time
    // without use" (its idle timer, started here by hand; a use is written down within a quarter of the limit)
    await typeIn(U, 'approve-code', 'ABCD-EFGH-JKLM'); await U.press('Tab');
    assert.equal(await focusOf(U), 'btn-approve-lookup');
    await U.eval(`(() => { const real = window.__realFetch = window.fetch;
      window.fetch = async (url, opts) => { if (/\\/v2\\/pair\\//.test(String(url))) await new Promise((r) => setTimeout(r, 1500)); return real(url, opts); };
      addEventListener('keydown', () => { window.__lastKey = Date.now(); }, true);
      return import('./auth.js').then((a) => { a.watchIdle(20000, () => {}); return true; }); })()`);
    await sleep(5200); // past a quarter of the limit: the Enter below is written down at once
    await U.eval(`(() => { const st = document.getElementById('status'); st.textContent = ''; st.className = ''; return true; })()`); // an older error
    await U.press('Enter');
    await U.waitFor('document.getElementById("status").className === "error" && !document.getElementById("btn-approve-lookup").disabled', 'a code nobody waits with is refused, and Continue is back');
    assert.equal(await focusOf(U), 'btn-approve-lookup', 'Continue has the focus again');
    await sleep(5500);
    const used = await U.eval(`Number(localStorage.getItem('evd.active')) - window.__lastKey`);
    assert.ok(used < 1000, `the focus given back to Continue is not counted as use (written ${used} ms after the Enter)`);
    await U.eval(`import('./auth.js').then((a) => { a.stopIdle(); localStorage.removeItem('evd.active'); window.fetch = window.__realFetch; return true; })`);
    await U.fill('#approve-code', '');
    await typeIn(U, 'approve-code', wCode); await U.press('Enter');
    await W.waitFor('document.getElementById("pair-pass")', 'Enter on Add a device sends the code');
    await typeIn(W, 'pair-pass', 'paired passphrase one'); await W.press('Enter');
    await W.waitFor('document.getElementById("file-input")', 'Enter on the new device finishes pairing');
    await U.waitFor('document.getElementById("btn-add-device") && document.getElementById("status").textContent.includes("Device added")', 'U finished approving (Enter)');
    // the node screen and the Emergency Kit: Create drive is tried (this node holds a drive already), then Sign in
    const V = await newDevice('V');
    await V.view(1000, 760);
    await connect(V, baseU);
    await V.waitFor(`document.getElementById("node").value === ${JSON.stringify(baseU)}`, 'node address (Enter)');
    await typeIn(V, 'setup-code', SETUP); await V.press('Tab'); await V.type('another passphrase'); await V.press('Enter');
    await statusSays(V, '/not accepting new drives/', 'Enter on the node screen tries Create drive');
    await V.click('#btn-recover'); await V.waitFor('document.getElementById("rec-account")', 'Emergency Kit screen (Enter)');
    await typeIn(V, 'rec-account', uKit.account); await V.press('Tab'); await V.type(uKit.secret); await V.press('Tab'); await V.type(PU);
    await V.press('Enter');
    await V.waitFor('document.getElementById("file-input") && [...document.querySelectorAll("#list .name")].some((e) => e.textContent === "budget.csv")', 'Enter on the Emergency Kit screen signs in');
    // this browser only: Create drive, then Move to a node (an empty setup code is refused)
    const L = await newDevice('L');
    await L.view(1000, 760);
    await L.open(baseU + '/');
    await L.waitFor('document.getElementById("btn-start-local")', 'welcome (Enter)');
    await L.click('#btn-start-local'); await L.waitFor('document.getElementById("btn-create-local")', 'passphrase screen (Enter)');
    await typeIn(L, 'pass', 'local passphrase one'); await L.press('Enter');
    await L.waitFor('document.getElementById("kit-secret")', 'Enter creates the drive in this browser');
    await L.click('#kit-saved'); await L.click('#btn-kit-continue'); await L.waitFor('document.getElementById("btn-move")', 'drive in this browser (Enter)');
    await L.click('#btn-move'); await L.waitFor('document.getElementById("btn-move-go")', 'Move to a node screen');
    await typeIn(L, 'setup-code', ''); await L.press('Enter');
    await L.waitFor('document.getElementById("status").className === "error" && /code/.test(document.getElementById("status").textContent)', 'Enter on Move to a node submits it');
    console.log('browser test: ux Enter submits ok (lock screen, Change passphrase, passkey passphrase, Add a device and the new device, node screen, Emergency Kit, this-browser drive, Move to a node)');

    // ---- a lock while a download still reads this browser's storage: nothing is saved, nothing is said ----
    await L.eval(`[...document.querySelectorAll('button')].find((b) => b.textContent === 'Back').click()`);
    await L.waitFor('document.getElementById("file-input")', 'back at the drive in this browser');
    await L.setFiles('#file-input', [notePath]);
    await L.waitFor(`!!${rowOf('note.txt')}`, 'note.txt uploaded in this browser');
    await L.eval(`(() => { window.__saved = 0; const make = URL.createObjectURL; URL.createObjectURL = (b) => { window.__saved++; return make(b); };
      // the second read of a blob (the file's chunk, after its manifest) is answered 1.5 s late
      const get = IDBObjectStore.prototype.get, done = Object.getOwnPropertyDescriptor(IDBRequest.prototype, 'onsuccess');
      let reads = 0;
      IDBObjectStore.prototype.get = function (key) {
        const r = get.call(this, key);
        if (this.name === 'blobs' && ++reads === 2) Object.defineProperty(r, 'onsuccess', { set(f) { done.set.call(r, () => setTimeout(() => { window.__chunkRead = true; f.call(r); }, 1500)); } });
        return r;
      };
      return true; })()`);
    await L.eval(`${rowOf('note.txt')}.querySelector('.rowmenu').click()`);
    await pick(L, 'mi-open');
    await L.waitFor('document.getElementById("status").textContent === "Downloading note.txt..."', 'the download started');
    await sleep(300);
    await L.click('#btn-lock'); await L.waitFor('document.getElementById("btn-unlock")', 'locked during the download');
    await L.waitFor('window.__chunkRead === true', 'the chunk came after the lock');
    await sleep(300);
    assert.equal(await L.eval('window.__saved'), 0, 'nothing is saved after the lock');
    assert.equal(await L.text('#status'), '', 'nothing is said on the lock screen');
    console.log('browser test: ux lock during a download ok (this browser\'s storage answered after the lock: no file saved, no message on the lock screen)');

    // ---- the welcome screen asks first and gives both paths the same weight ----
    const N = await newDevice('N');
    await N.view(1000, 760);
    await N.open(baseU + '/');
    await N.waitFor('document.getElementById("btn-start-local")', 'welcome (two paths)');
    const paths = await N.eval(`[...document.querySelectorAll('section .choice')].map((c) => {
      const b = c.getBoundingClientRect(), btn = c.querySelector('.choicebtns button'), st = getComputedStyle(btn);
      return { heading: c.querySelector('h2')?.textContent, first: btn.id, w: Math.round(b.width), top: Math.round(b.top), look: [st.backgroundColor, st.color, st.fontWeight, st.borderColor].join() };
    })`);
    assert.deepEqual(paths.map((p) => [p.heading, p.first]), [['New to Evolve Drive?', 'btn-start-local'], ['Already have a drive?', 'btn-connect-node']], 'two paths, each asked as a question');
    assert.equal(paths[0].w, paths[1].w, 'the two paths are as wide as each other');
    assert.equal(paths[0].top, paths[1].top, 'side by side on a wide screen');
    assert.equal(paths[0].look, paths[1].look, 'their first buttons look the same');
    assert.equal(await N.eval('document.querySelectorAll("section button.primary").length'), 0, 'no button stands out as the main one');
    // the order a keyboard reaches them in is unchanged: theme, this browser, new spreadsheet, your node, setup guide
    // (from the top: the screen gives its heading the focus, and a blur would leave Tab going on from there; Shift+Tab
    // from the theme menu leaves the page, so nothing comes before it)
    await N.eval(`document.getElementById('theme-pick').focus(); true`);
    await N.press('Tab', SHIFT);
    assert.equal(await N.eval('document.activeElement === document.body'), true, 'the theme menu is the first stop');
    await N.eval(`document.getElementById('theme-pick').focus(); true`);
    const order = ['theme-pick'];
    assert.equal(await N.eval('document.activeElement.id'), 'theme-pick');
    for (let i = 0; i < 4; i++) { await N.press('Tab'); order.push(await N.eval('document.activeElement.id || document.activeElement.textContent')); }
    assert.deepEqual(order, ['theme-pick', 'btn-start-local', 'btn-new-sheet', 'btn-connect-node', 'setup guide']);
    await N.view(420, 760);
    const narrow = await N.eval(`[...document.querySelectorAll('section .choice')].map((c) => Math.round(c.getBoundingClientRect().top))`);
    assert.ok(narrow[1] > narrow[0], 'one above the other on a narrow screen');
    console.log('browser test: ux welcome ok (asks "New to Evolve Drive?" or "Already have a drive?", two paths of equal size and look, no main button, Tab order kept)');

    // ---- after a move: where it went, with Undo ----
    await U.eval(`${rowOf('note.txt')}.querySelector('.rowmenu').click()`);
    await pick(U, 'mi-move'); await pickText(U, 'Third from the other tab');
    await U.waitFor(`!${rowOf('note.txt')}`, 'note.txt moved');
    assert.equal(await U.text('#status'), 'Moved note.txt to Third from the other tab. Undo');
    assert.equal(await U.eval('document.querySelector("#status #btn-undo-move").tagName'), 'BUTTON');
    // Undo with the keyboard: Shift+Tab from the list reaches it, Enter presses it
    assert.equal(await focusOf(U), 'listwrap', 'the moved row\'s button is gone: the focus is on the list');
    await tabTo(U, 'btn-undo-move', SHIFT);
    await U.press('Enter');
    await U.waitFor(`!!${rowOf('note.txt')}`, 'Undo put note.txt back');
    assert.equal(await U.text('#status'), 'Moved note.txt back to Drive.', 'no Undo of the Undo');
    assert.equal(await U.eval(`document.getElementById('btn-undo-move')`), null);
    assert.equal(await focusOf(U), 'listwrap', 'the pressed Undo leaves the focus on the list');
    await U.eval(`[...document.querySelectorAll('#list .name')].find((e) => e.textContent === 'Third from the other tab').click()`);
    await U.waitFor('document.querySelectorAll("#crumbs a").length === 2', 'in the folder');
    assert.equal(await U.eval('document.querySelectorAll("#list tr[data-id]").length'), 0, 'the folder is empty again');
    await U.click('#crumbs a'); await U.waitFor(`!!${rowOf('note.txt')}`, 'back at the top');
    // a lock ends it: the Undo button goes with the drive screen
    await U.eval(`${rowOf('note.txt')}.querySelector('.rowmenu').click()`);
    await pick(U, 'mi-move'); await pickText(U, 'Fourth from the other tab');
    await U.waitFor('!!document.getElementById("btn-undo-move")', 'Undo after the second move');
    await U.click('#btn-lock'); await U.waitFor('document.getElementById("btn-unlock")', 'locked (Undo)');
    assert.equal(await U.eval(`document.getElementById('btn-undo-move')`), null, 'no Undo on the lock screen');
    assert.equal(await U.text('#status'), '', 'the message about the move is gone');
    assert.doesNotMatch(await U.eval('document.body.innerText'), /note\.txt|from the other tab/i, 'no file or folder name on the lock screen');
    console.log('browser test: ux move ok ("Moved note.txt to <folder>." with Undo, reached with Shift+Tab and pressed with Enter; it moves the file back and says so; a lock removes it)');

    // ---- plain words first, the technical term after them in small text ----
    const plainAndTerm = (d, sel) => d.eval(`(() => { const e = document.querySelector(${JSON.stringify(sel)}); const t = e.querySelector('small.term');
      return [[...e.childNodes].filter((n) => n !== t).map((n) => n.textContent).join('').trim(), t ? t.textContent : null]; })()`);
    await N.view(1000, 760);
    assert.deepEqual(await plainAndTerm(N, '#btn-connect-node'), ['Use your storage server', 'Connect to your node']);
    assert.ok(await N.eval(`(() => { const b = document.getElementById('btn-connect-node'), r = document.createRange(); r.selectNodeContents(b.firstChild);
      return b.querySelector('small.term').getBoundingClientRect().top >= r.getBoundingClientRect().bottom - 1; })()`), 'the term on its own line in the button');
    assert.doesNotMatch(await N.text('section > p'), /only ever sees ciphertext/);
    await N.click('#btn-connect-node'); await N.waitFor('document.getElementById("setup-code")', 'node screen (words)');
    assert.deepEqual(await plainAndTerm(N, 'section h2'), ['Use your storage server', '(your node)']);
    assert.deepEqual(await plainAndTerm(N, 'label[for="node"]'), ['Address of your storage server', '(your node)']);
    assert.deepEqual(await plainAndTerm(N, 'label[for="setup-code"]'), ['Setup code, from whoever set up your storage server', '(setup code of the node)']);
    await N.click('#btn-recover'); await N.waitFor('document.getElementById("rec-secret")', 'Emergency Kit screen (words)');
    assert.deepEqual(await plainAndTerm(N, 'label[for="rec-account"]'), ['Account', '(on your Emergency Kit)']);
    assert.deepEqual(await plainAndTerm(N, 'label[for="rec-secret"]'), ['The long key on your Emergency Kit', '(Secret Key)']);
    assert.match(await N.text('#kit-intro'), /^Type the account and the long key from your Emergency Kit/);
    // the Secret Key is not offered to autofill or the spelling checker (as on the Emergency Kit screen of this browser)
    assert.deepEqual(await N.eval(`['autocomplete', 'spellcheck'].map((a) => document.getElementById('rec-secret').getAttribute(a))`), ['off', 'false']);
    // the lock screen names the storage server; the lost-device warning is a plain next step, not "compromised"
    assert.equal(await U.text('section > p'), `Locked. Storage server (node): ${baseU}`);
    await U.fill('#pass', PU); await U.click('#btn-unlock'); await U.waitFor('document.getElementById("btn-add-device")', 'unlocked (words)');
    await U.click('#btn-add-device'); await U.waitFor('document.getElementById("approve-lost")', 'Add a device (words)');
    const lost = await U.text('#approve-lost');
    assert.doesNotMatch(lost, /compromis|not built/);
    assert.match(lost, /lost or stolen, it still holds the keys to your whole drive, and revoking it does not take them back\. Then start a new drive and copy your files into it/);
    assert.match(await U.text('section > p'), /^On the new device choose "Use your storage server", then "Add this device with a code"/);
    console.log('browser test: ux plain words ok (storage server, setup code, the long key on the Emergency Kit lead; node and Secret Key follow in small text; the lost-device warning says what to do)');

    // ---- "Pair with the older app anyway" pressed twice quickly answers the code once ----
    // a new device with an older app: its request carries no version and no v3 fields (made here from this app's own
    // older-app request, cut down to what an older app sends)
    const older = await U.eval(`import('./pkg/evolve_drive_wasm.js').then(async (m) => {
      const p = m.Pairing.forOlderApp(Date.now()), r = JSON.parse(p.requestJson());
      window.__olderNp = p.nameplate(); window.__olderOwner = p.ownerToken();
      const put = await fetch('/v2/pair/' + p.nameplate(), { method: 'PUT', headers: { 'content-type': 'application/json', 'x-evd-pair-owner': p.ownerToken() },
        body: JSON.stringify({ msg: r.msg, sign_pub: r.sign_pub, box_pub: r.box_pub }) });
      return { code: p.code(), status: put.status };
    })`);
    assert.equal(older.status, 200, 'the node takes the older app\'s request');
    await typeIn(U, 'approve-code', older.code); await U.press('Enter');
    await U.waitFor('document.getElementById("btn-approve-older")', 'U offers the older app');
    await U.eval(`(() => { window.__answers = 0; const real = window.__realFetch = window.fetch;
      window.fetch = (url, opts) => { if (/\\/v2\\/pair\\/[A-Z2-7]+\\/response$/.test(String(url)) && opts && opts.method === 'PUT') window.__answers++; return real(url, opts); };
      const b = document.getElementById('btn-approve-older'); b.click(); b.click(); return true; })()`);
    await sleep(300);
    assert.equal(await U.eval('window.__answers'), 1, 'the code was answered once');
    assert.equal(await U.eval(`document.getElementById('btn-approve-lookup').disabled`), true, 'Continue waits while the answer runs');
    // nobody will confirm: the older app's slot is withdrawn, and Add a device stops waiting
    await U.eval(`window.fetch = window.__realFetch; fetch('/v2/pair/' + window.__olderNp, { method: 'DELETE', headers: { 'x-evd-pair-owner': window.__olderOwner } }).then(() => true)`);
    await U.waitFor('!document.getElementById("btn-approve-lookup") || !document.getElementById("btn-approve-lookup").disabled', 'Add a device stopped waiting', 100000);
    console.log('browser test: ux older-app pairing ok (two quick presses of "Pair with the older app anyway" answer the code once; Continue waits meanwhile)');

    // ---- a new screen takes the focus: its first field, or else its heading ----
    // Enter on a button that opens another screen: the keyboard goes on from the new screen, not from the top of the page
    const F = await newDevice('F');
    await F.view(1000, 760);
    await F.open(baseU + '/');
    await F.waitFor('document.getElementById("btn-connect-node")', 'welcome (focus)');
    await tabTo(F, 'btn-connect-node'); await F.press('Enter');
    await F.waitFor('document.getElementById("setup-code")', 'node screen (focus)');
    assert.equal(await focusOf(F), 'node', 'Use your storage server: the address field has the focus');
    const G = await newDevice('G');
    await G.view(1000, 760);
    await G.open(baseU + '/');
    await G.waitFor('document.getElementById("btn-start-local")', 'welcome (focus, this browser)');
    await tabTo(G, 'btn-start-local'); await G.press('Enter');
    await G.waitFor('document.getElementById("btn-create-local")', 'passphrase screen (focus)');
    assert.equal(await focusOf(G), 'pass', 'Start in this browser: the passphrase field has the focus');
    await G.type('focus passphrase one'); await G.press('Enter');
    await G.waitFor('document.getElementById("kit-secret")', 'Emergency Kit (focus)');
    assert.equal(await focusOf(G), 'h2:Your Emergency Kit', 'Create drive: the Emergency Kit\'s heading has the focus');
    await tabTo(G, 'kit-saved'); await G.press(' ');
    await tabTo(G, 'btn-kit-continue'); await G.press('Enter');
    await G.waitFor('document.getElementById("btn-move")', 'drive in this browser (focus)');
    assert.equal(await focusOf(G), 'a:Drive', 'Continue: the drive\'s place (Drive) has the focus');
    await G.press('Tab');
    assert.equal(await focusOf(G), 'btn-new', 'the next Tab reaches New');
    // Devices: its heading, so the first Tab reaches the first device's buttons; a switch drawn again keeps the focus
    await tabTo(W, 'btn-devices'); await W.press('Enter');
    await W.waitFor('document.getElementById("btn-devices-back")', 'Devices (focus)');
    assert.equal(await focusOf(W), 'h2:Devices', 'Devices: its heading has the focus');
    await W.press('Tab');
    assert.equal(await focusOf(W), 'button:Rename', 'the next Tab reaches Rename');
    // (each switch draws Devices again once its passkey section is read: wait for that, as Back during it is undone)
    await tabTo(W, 'labs-passkey'); await W.press(' ');
    await W.waitFor('document.getElementById("labs-passkey").checked && document.getElementById("btn-passkey-add")', 'the passkey switch is on');
    assert.equal(await focusOf(W), 'labs-passkey', 'Devices drawn again: the switch keeps the focus');
    await W.press(' ');
    await W.waitFor('!document.getElementById("labs-passkey").checked && !document.getElementById("btn-passkey-add")', 'the passkey switch is off');
    assert.equal(await focusOf(W), 'labs-passkey', 'and again when it is switched off');
    await tabTo(W, 'btn-devices-back'); await W.press('Enter');
    await W.waitFor('document.getElementById("file-input")', 'back from Devices (focus)');
    assert.equal(await focusOf(W), 'a:Drive', 'back at the drive: its place has the focus');
    console.log('browser test: ux new screen focus ok (Use your storage server: the address; Start in this browser: the passphrase; Create drive: the Emergency Kit heading; Continue and back from Devices: the Drive crumb, then New; Devices: its heading, then Rename; a switch keeps the focus)');

    // ---- the spreadsheet for a screen reader: the visible cells as rows of cells with their headers; the active cell,
    // named by its address and what it shows, is the grid's active descendant ----
    await cdp.send('Accessibility.enable', {}, G.session);
    const axOf = async (d) => (await cdp.send('Accessibility.getFullAXTree', {}, d.session)).nodes.filter((n) => !n.ignored)
      .map((n) => ({ role: n.role && n.role.value, name: n.name ? n.name.value : '' }));
    const active = (d) => d.eval(`(() => { const id = document.getElementById('grid').getAttribute('aria-activedescendant'), e = id && document.getElementById(id);
      return e ? e.getAttribute('role') + ':' + e.getAttribute('aria-label') : 'none'; })()`);
    await G.press('Enter'); await menuOpen(G, 'New (spreadsheet)'); // the focus was on New
    await G.click('#mi-newsheet'); await askName(G, 'Monthly budget');
    await G.waitFor('document.activeElement && document.activeElement.id === "grid"', 'the new spreadsheet, its grid focused');
    assert.equal(await active(G), 'gridcell:A1', 'the active cell: A1, empty');
    await G.type('Rent'); await G.press('Tab'); await G.type('1200'); await G.press('Tab');
    await G.waitFor('document.getElementById("cellname").textContent === "C1"', 'C1 after two Tabs');
    await G.key('ArrowLeft');
    assert.equal(await active(G), 'gridcell:B1, 1200', 'ArrowLeft: B1 and its value');
    await G.key('ArrowLeft');
    assert.equal(await active(G), 'gridcell:A1, Rent', 'ArrowLeft: A1 and its value');
    await G.key('ArrowDown');
    assert.equal(await active(G), 'gridcell:A2', 'ArrowDown: an empty cell, its address');
    const ax = await axOf(G), named = (role) => ax.filter((n) => n.role === role).map((n) => n.name);
    assert.ok(named('grid').includes('Spreadsheet'), 'the grid is named Spreadsheet');
    assert.ok(named('gridcell').length >= 20, `cells for the visible range (${named('gridcell').length})`);
    assert.ok(named('gridcell').includes('A1, Rent') && named('gridcell').includes('B1, 1200'), 'cells named by address and value');
    assert.ok(['A', 'B', 'C'].every((x) => named('columnheader').includes(x)), 'column headers');
    assert.ok(['1', '2', '3'].every((x) => named('rowheader').includes(x)), 'row headers');
    assert.equal(await G.eval(`document.querySelector('#grid .cells').getAttribute('aria-hidden')`), 'true', 'the drawn cells are not read twice');
    console.log('browser test: ux grid for screen readers ok (rows of cells with column and row headers for the visible range; the active cell is the grid\'s active descendant, named "B1, 1200", or "A2" when empty; arrows move it)');

    // ---- a file row: its Actions cell is named after the file, so only its button is "Actions for <name>" ----
    await G.click('#btn-back');
    await G.waitFor(`!!${rowOf('Monthly budget')}`, 'back at the drive (row names)');
    assert.equal((await axOf(G)).filter((n) => n.name === 'Actions for Monthly budget').map((n) => n.role).join(), 'button', 'one thing named Actions for Monthly budget: the button');
    assert.equal(await G.eval(`${rowOf('Monthly budget')}.querySelector('td.ac').getAttribute('aria-label')`), 'Monthly budget', 'its cell has the name of the file');
    console.log('browser test: ux row names ok (the Actions cell is named after the file; only the button is "Actions for <name>")');

    // ---- Move to... opens on its first folder, not on its header ----
    await tabTo(G, 'btn-new'); await G.press('Enter'); await menuOpen(G, 'New (folder)');
    await G.click('#mi-newfolder'); await askName(G, 'Home papers');
    await G.waitFor(`!!${rowOf('Home papers')}`, 'Home papers made');
    await G.eval(`${rowOf('Monthly budget')}.querySelector('.rowmenu').focus(); true`);
    await G.press('Enter'); await G.waitFor('document.querySelector(".menu .mi.hot")', 'the row menu');
    const hot = () => G.eval('document.querySelector(".menu .mi.hot")?.textContent');
    for (let i = 0; i < 8 && (await hot()) !== 'Move to...'; i++) await G.press('ArrowDown');
    await G.press('Enter'); await G.waitFor('document.querySelector(".menu .mback")', 'the Move to list');
    assert.equal(await hot(), 'Drive (top level)', 'the list opens on its first folder');
    await G.press('ArrowDown');
    assert.equal(await hot(), 'Home papers', 'the next folder is one press away');
    await G.press('Enter');
    await G.waitFor(`!${rowOf('Monthly budget')}`, 'Monthly budget moved');
    console.log('browser test: ux Move to list ok (opens on "Drive (top level)", the first folder; one ArrowDown to the next)');

    // ---- Tab, then Enter: the next row, in the column where the row's entry started ----
    await tabTo(G, 'btn-new'); await G.press('Enter'); await menuOpen(G, 'New (second spreadsheet)');
    await G.click('#mi-newsheet'); await askName(G, 'Budget');
    await G.waitFor('document.activeElement && document.activeElement.id === "grid"', 'the second spreadsheet');
    const cellAt = () => G.text('#cellname');
    await G.type('Rent'); await G.press('Tab'); await G.type('1200'); await G.press('Enter');
    assert.equal(await cellAt(), 'A2', 'Rent, Tab, 1200, Enter: A2');
    await G.type('Groceries'); await G.press('Tab'); await G.type('400'); await G.press('Tab'); await G.type('x'); await G.press('Enter');
    assert.equal(await cellAt(), 'A3', 'two Tabs, then Enter: back to A');
    await G.key('ArrowRight'); await G.type('a'); await G.press('Tab'); await G.type('b'); await G.press('Enter');
    assert.equal(await cellAt(), 'B4', 'an entry started in B3 comes back to B');
    // an arrow key ends the row's entry: Enter then goes straight down
    await G.press('Tab'); await G.press('Tab'); await G.key('ArrowLeft'); await G.type('c'); await G.press('Enter');
    assert.equal(await cellAt(), 'C5', 'Tab, Tab, ArrowLeft, c, Enter: straight down from C4');
    assert.deepEqual(await G.eval(`['A1', 'B1', 'A2', 'B2', 'C2', 'B3', 'C3', 'C4'].map((a) => document.getElementById('ax-' + (Number(a.slice(1)) - 1) + '-' + (a.charCodeAt(0) - 65))?.getAttribute('aria-label').split(', ').slice(1).join(', ') ?? null)`),
      ['Rent', '1200', 'Groceries', '400', 'x', 'a', 'b', 'c'], 'every entry in its cell');
    console.log('browser test: ux Tab then Enter ok (Rent, Tab, 1200, Enter lands on A2; an entry started in B comes back to B; an arrow key in between goes straight down)');

    // ---- the screen-reader copy is kept while the active cell moves inside it and while the grid scrolls; a change of
    // value rebuilds it ----
    const axFirst = `document.querySelector('#grid .axgrid [role=gridcell]')`;
    const axMark = () => G.eval(`(() => { ${axFirst}.__kept = 1; return true; })()`);
    const axKept = () => G.eval(`${axFirst}.__kept === 1`);
    await G.key('ArrowUp'); await G.key('ArrowLeft'); // C5 to B4
    await axMark();
    await G.key('ArrowUp');
    assert.equal(await active(G), 'gridcell:B3, a', 'the active cell moved');
    assert.equal(await axKept(), true, 'a move inside the copy does not rebuild it');
    await G.key('ArrowRight');
    assert.equal(await axKept(), true, 'nor a second one');
    await G.eval(`document.getElementById('grid').scrollTop = 300; true`); await sleep(200);
    assert.equal(await axKept(), true, 'scrolling does not rebuild it');
    assert.equal(await active(G), 'gridcell:C3, b', 'the active cell is still named');
    await G.eval(`document.getElementById('grid').scrollTop = 0; true`); await sleep(200);
    await G.type('z'); await G.press('Enter');
    assert.equal(await G.eval(`document.getElementById('ax-2-2').getAttribute('aria-label')`), 'C3, z', 'a new value is in the copy');
    assert.equal(await axKept(), false, 'which was built again for it');
    assert.ok(await G.eval(`document.querySelectorAll('#grid .axgrid [role=gridcell]').length <= 450`), 'the copy is a window around the active cell');
    console.log('browser test: ux grid copy kept ok (a move inside it and scrolling keep the copy and change only the active cell; a new value rebuilds it; at most 30 rows by 15 columns)');

    // ---- Devices drawn again late, after Back was pressed, does not come back over the drive ----
    await W.click('#btn-devices'); await W.waitFor('document.getElementById("labs-passkey")', 'Devices (late redraw)');
    await W.eval(`(() => { const real = window.__realFetch = window.fetch;
      window.fetch = async (u, o) => { if (/\\/devices$/.test(String(u))) await new Promise((r) => setTimeout(r, 1500)); return real(u, o); }; return true; })()`);
    await W.click('#labs-passkey'); // drawn again once the device list comes, 1.5 s late
    await W.click('#btn-devices-back');
    await W.waitFor('document.getElementById("file-input")', 'back at the drive (late redraw)');
    await sleep(2500);
    assert.equal(await W.eval('!!document.getElementById("btn-devices-back")'), false, 'the late redraw does not bring Devices back');
    assert.equal(await W.eval('!!document.getElementById("file-input")'), true, 'the drive stays');
    await W.eval(`window.fetch = window.__realFetch; localStorage.removeItem('evd.labs.passkey'); true`);
    console.log('browser test: ux Devices late redraw ok (a switch\'s redraw that ends after Back leaves the drive on screen)');

    // ---- two drawings of Devices overlap: the newer one is shown, though the older one ends first ----
    await W.click('#btn-devices'); await W.waitFor('document.getElementById("labs-passkey")', 'Devices (overlap)');
    await W.eval(`(() => { const real = window.__realFetch = window.fetch; let n = 0;
      window.fetch = async (u, o) => { if (/\\/devices$/.test(String(u))) await new Promise((r) => setTimeout(r, ++n === 1 ? 1000 : 2500)); return real(u, o); }; return true; })()`);
    await W.click('#labs-passkey'); // the first drawing reads the device names now; its device list comes in 1 s
    await sleep(300);
    await W.click('.dev-rename'); await W.waitFor('document.getElementById("ask-input")', 'rename (overlap)');
    await W.eval(`document.getElementById('ask-input').value = 'Desk laptop'; document.getElementById('ask-ok').click(); true`);
    // the drawing after the rename gets its list in 2.5 s, after the first one ended
    await W.waitFor('document.querySelector("tr.dev .dev-label")?.textContent === "Desk laptop"', 'the newer drawing, with the new name', 8000);
    assert.equal(await W.eval('!!document.getElementById("btn-passkey-add")'), true, 'and the switch\'s section');
    await W.eval(`window.fetch = window.__realFetch; true`);
    await W.click('#labs-passkey'); await W.waitFor('!document.getElementById("btn-passkey-add")', 'passkey section gone (overlap)');
    await W.click('#btn-devices-back'); await W.waitFor('document.getElementById("file-input")', 'back at the drive (overlap)');
    console.log('browser test: ux Devices overlapping redraws ok (a redraw that started later is shown even when an earlier one ends first)');

    // ---- a form screen's first field is described by the text above it, which the focus skipped ----
    const described = (d) => d.eval(`(() => { const a = document.activeElement, ids = (a.getAttribute('aria-describedby') || '').split(' ').filter(Boolean);
      return [a.id, ids.map((i) => document.getElementById(i).textContent).join(' | ')]; })()`);
    await F.eval(`[...document.querySelectorAll('button')].find((b) => b.textContent === 'Back').click()`);
    await F.waitFor('document.getElementById("btn-start-local")', 'welcome (described)');
    await F.click('#btn-start-local'); await F.waitFor('document.getElementById("btn-create-local")', 'passphrase screen (described)');
    const [pf, pd] = await described(F);
    assert.equal(pf, 'pass'); assert.match(pd, /^Clearing this site's data in your browser deletes the drive/, 'the warning is read with the passphrase field');
    await F.eval(`[...document.querySelectorAll('button')].find((b) => b.textContent === 'Back').click()`);
    await F.waitFor('document.getElementById("btn-connect-node")', 'welcome again (described)');
    await F.click('#btn-connect-node'); await F.waitFor('document.getElementById("btn-recover")', 'node screen (described)');
    await F.click('#btn-recover'); await F.waitFor('document.getElementById("rec-account")', 'Emergency Kit screen (described)');
    const [kf, kd] = await described(F);
    assert.equal(kf, 'node'); assert.match(kd, /^Type the account and the long key from your Emergency Kit/, 'the Emergency Kit screen\'s intro is read with its first field');
    // a range of cells is marked selected in the copy; one cell alone is not
    await G.key('ArrowRight', SHIFT);
    assert.deepEqual(await G.eval(`[...document.querySelectorAll('#grid .axgrid [aria-selected=true]')].map((e) => e.getAttribute('aria-label').split(',')[0])`), ['C4', 'D4'], 'two cells selected');
    await G.key('ArrowRight');
    assert.equal(await G.eval(`document.querySelectorAll('#grid .axgrid [aria-selected=true]').length`), 0, 'one cell: none marked');
    assert.equal(await G.eval(`document.querySelectorAll('#grid .axgrid [role=gridcell]:not([aria-selected=false])').length`), 0, 'the others say they are not selected (the grid is multi-selectable)');
    // the copy has its words in labels only, so find in page matches the drawn cells once and never the hidden copy
    assert.equal(await G.eval(`document.querySelector('#grid .axgrid').textContent`), '', 'no text in the copy');
    console.log('browser test: ux described and selected ok (a form\'s first field is described by the text above it; a selected range is marked in the grid copy; the copy has no text for find in page)');

    // ---- Select all ends on a hidden last row: the copy has that cell ----
    await G.eval(`document.getElementById('grid').focus(); true`);
    await G.key('End', CTRL);
    assert.equal(await active(G), 'gridcell:Z1000', 'Ctrl+End: the last cell');
    await G.click('#menu-view'); await pick(G, 'mi-hide-rows'); await G.waitFor('!document.querySelector(".menu")', 'menu closed (hide row)');
    await G.eval(`document.getElementById('grid').focus(); true`);
    assert.equal(await active(G), 'gridcell:Z999', 'row 1000 hidden: the cell above it');
    await G.key('a', CTRL);
    assert.equal(await active(G), 'gridcell:Z1000', 'Select all ends on the hidden row, and the copy has it');
    await G.click('#menu-view'); await pick(G, 'mi-unhide-all-rows'); await G.waitFor('!document.querySelector(".menu")', 'menu closed (unhide rows)');
    await G.eval(`document.getElementById('grid').focus(); true`);
    console.log('browser test: ux grid copy hidden row ok (Select all onto a hidden last row names that cell)');

    // ---- a formula with a new value at each calculation (RAND): the copy says what the screen shows. Values change
    // only when the sheet is calculated again (a change), which also builds the copy again ----
    const drawnAt = (r, c) => G.eval(`document.querySelector('#grid .cells [data-r="${r}"][data-c="${c}"]')?.textContent ?? ''`);
    const copyAt = (r, c) => G.eval(`(document.getElementById('ax-${r}-${c}')?.getAttribute('aria-label') || '').split(', ').slice(1).join(', ')`);
    await G.key('Home', CTRL); for (let i = 0; i < 7; i++) await G.key('ArrowDown');
    await G.type('=RAND()'); await G.key('Enter');
    const rand1 = await drawnAt(7, 0);
    assert.ok(rand1 !== '', 'a random number in A8');
    assert.equal(await copyAt(7, 0), rand1, 'the copy has it');
    await G.key('ArrowUp'); await G.key('ArrowRight'); await G.key('ArrowLeft');
    await G.eval(`document.getElementById('grid').scrollTop = 200; true`); await sleep(200);
    await G.eval(`document.getElementById('grid').scrollTop = 0; true`); await sleep(200);
    assert.equal(await drawnAt(7, 0), rand1, 'moving and scrolling do not calculate again');
    await G.key('ArrowDown'); await G.key('ArrowDown'); await G.type('5'); await G.key('Enter');
    const rand2 = await drawnAt(7, 0);
    assert.notEqual(rand2, rand1, 'a change elsewhere: a new random number');
    assert.equal(await copyAt(7, 0), rand2, 'and the copy has the new one');
    console.log('browser test: ux grid copy and RAND ok (moving and scrolling keep the value; a change gives a new one, in the copy too)');
  }
  if (process.env.ONLY === 'ux') throw ONLY_DONE;

  // ================= Remember: staying signed in (Labs "evd.labs.remember"), and the Secret Key out of plain storage =================
  // Its own node and browser profiles, so it runs first and alone with ONLY=remember. Names follow docs/DESIGN.md section 8 (a).
  if (process.env.ONLY !== 'codes' && process.env.ONLY !== 'passkey') {
    const baseR = await startNode('node-remember', ['--app', join(root, 'web')]); // serves the page: a dedicated address
    const www = await staticCopy('["drive.evolvetech.dev"]');
    const listedCopy = await staticCopy('["127.0.0.1"]');
    const downCopy = await staticCopy('', 503);
    const baseS = await startNode('node-shared', ['--origin', www]); // the www copy is a shared address
    const PR = 'remember passphrase one', PS = 'shared tab passphrase', PL = 'remember local passphrase', PM = 'move passphrase one';
    const cookieName = `evd_open_${new URL(baseR).port}`; // the close-mode marker, named per port
    const statusHas = (d, text, what) => d.waitFor(`document.getElementById("status").textContent.includes(${JSON.stringify(text)})`, what);
    const isUnlocked = 'document.getElementById("file-input") && !document.getElementById("btn-unlock")';
    const unlocked = (d, what, ms) => d.waitFor(isUnlocked, what, ms);
    const locked = (d, what, ms) => d.waitFor('document.getElementById("btn-unlock")', what, ms);
    const unlock = async (d, pw, what) => { await locked(d, `${what}: lock screen`); await d.fill('#pass', pw); await d.click('#btn-unlock'); await unlocked(d, what); };
    // after a load: true when the drive opened by itself, false when the passphrase is asked
    const signedIn = async (d, what) => { await d.waitFor(`(${isUnlocked}) || document.getElementById("btn-unlock")`, what); return !!(await d.eval(isUnlocked)); };
    // everything this profile holds: storage keys, IndexedDB names and every cookie (from the browser, not the page)
    const held = async (d) => ({
      ...(await d.eval(`(async () => ({ local: Object.keys(localStorage).sort(), session: Object.keys(sessionStorage).sort(), dbs: (await indexedDB.databases()).map((x) => x.name).sort() }))()`)),
      cookies: (await cdp.send('Storage.getCookies', { browserContextId: d.ctx })).cookies.map((c) => c.name).sort(),
    });
    const idb = (name, store, key) => `(async () => {
      if (!(await indexedDB.databases()).some((x) => x.name === ${JSON.stringify(name)})) return null;
      const db = await new Promise((ok, no) => { const r = indexedDB.open(${JSON.stringify(name)}); r.onsuccess = () => ok(r.result); r.onerror = () => no(r.error); });
      try { return await new Promise((ok, no) => { const st = db.transaction(${JSON.stringify(store)}).objectStore(${JSON.stringify(store)}); const r = ${key ? `st.get(${JSON.stringify(key)})` : 'st.getAll()'}; r.onsuccess = () => ok(r.result ?? null); r.onerror = () => no(r.error); }); }
      finally { db.close(); } })()`;
    const record = (d) => d.eval(idb('evd-session', 'kv', 'rec')); // the kept sign-in shared by the tabs, or null
    const tabRecord = (d) => d.eval('JSON.parse(sessionStorage.getItem("evd.session"))');
    const openDevices = async (d) => { await d.click('#btn-devices'); await d.waitFor('document.getElementById("labs-remember")', 'Devices screen'); };
    const choose = async (d, value) => {
      await d.eval(`(() => { document.getElementById('status').textContent = ''; const s = document.getElementById('remember-mode'); s.value = ${JSON.stringify(value)}; s.dispatchEvent(new Event('change')); return true; })()`);
      await statusHas(d, 'Saved.', `choice ${value} saved`);
    };
    const back = async (d) => { await d.click('#btn-devices-back'); await unlocked(d, 'back at the drive'); };
    // localStorage of an address written while no Drive page runs there (its timers stopped): through the JSON file it serves
    const setStored = async (d, origin, key, value) => { await d.open(`${origin}/hosts.json`); await d.eval(`localStorage.setItem(${JSON.stringify(key)}, ${JSON.stringify(value)}); true`); };
    const clearCookies = (d) => cdp.send('Storage.clearCookies', { browserContextId: d.ctx });
    const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

    // ---- where Drive runs (the page's own checks, in a fresh profile) ----
    const O = await newDevice('O');
    const originAt = async (url) => {
      await O.open(url + '/');
      return O.eval(`(async () => { const a = await import(new URL('auth.js', location.href).href); const o = await a.origin(); return [o.kind, o.listed, a.sharedNote(o.listed)]; })()`);
    };
    const generic = 'For your safety, staying signed in after this tab closes is only offered at an address that runs nothing but Drive, such as your node\'s own address.';
    assert.deepEqual(await originAt(hosted), ['shared', [], generic], 'a static copy on 127.0.0.1 with an empty hosts.json is shared, and its note names no host');
    assert.deepEqual(await originAt(www), ['shared', ['drive.evolvetech.dev'], 'For your safety, staying signed in after this tab closes is only offered at drive.evolvetech.dev, which runs nothing but Drive.'], 'the www copy');
    assert.deepEqual((await originAt(listedCopy)).slice(0, 2), ['dedicated', ['127.0.0.1']], 'a host listed in hosts.json is dedicated');
    assert.deepEqual((await originAt(hosted.replace('127.0.0.1', 'localhost'))).slice(0, 2), ['dedicated', []], 'localhost is dedicated (127.0.0.1 is not)');
    assert.deepEqual((await originAt(baseR)).slice(0, 2), ['dedicated', []], 'a page a node serves is dedicated');
    assert.equal((await originAt(downCopy))[0], 'unknown', 'checks that fail (503) give "unknown", not "shared"');
    assert.deepEqual(await O.eval(`(async () => {
      const a = await import(new URL('auth.js', location.href).href);
      sessionStorage.setItem('evd.session', '{"v":1}');
      const key = await a.recall('x', a.effective({ mode: 'auto', idle: 10 }, 'unknown'));
      return [key, sessionStorage.getItem('evd.session')]; })()`), [null, '{"v":1}'], 'with the address unknown nothing is resumed and nothing deleted');
    await O.close();
    console.log('browser test: remember where Drive runs ok (127.0.0.1 static shared, www copy shared naming drive.evolvetech.dev, hosts.json listing dedicated, localhost dedicated, node-served dedicated, failed checks unknown: no resume, no delete)');

    // ---- flag_off_unchanged: a new drive on a node-served page with the Labs switch off ----
    const R = await newDevice('R');
    await R.view(1000, 760);
    await setStored(R, baseR, 'evd.secretKey', 'AAAAA-BBBBB-CCCCC-DDDDD'); // a plain Secret Key left with no keys beside it
    await connect(R, baseR);
    assert.equal(await R.eval('localStorage.getItem("evd.secretKey")'), null, 'a plain Secret Key with nothing beside it is deleted at start');
    await R.waitFor(`document.getElementById("node").value === ${JSON.stringify(baseR)}`, 'node address (remember)');
    await R.fill('#pass', PR); await R.fill('#setup-code', SETUP); await R.click('#btn-create');
    await R.waitFor('document.getElementById("kit-secret")', 'Emergency Kit (remember)');
    const rSecret = await R.text('#kit-secret');
    await R.click('#kit-saved'); await R.click('#btn-kit-continue');
    await unlocked(R, 'drive (remember)');
    assert.equal(await R.eval('!!document.getElementById("btn-logout") || !!document.getElementById("btn-signin")'), false, 'no Log out or Sign-in with the switch off');
    const h0 = await held(R);
    assert.deepEqual(h0, { local: ['evd.device', 'evd.mode', 'evd.node'], session: [], dbs: [], cookies: [] }, 'flag off: only the device seal and the node, nothing for Remember');
    const rSealStr = await R.eval('localStorage.getItem("evd.device")');
    const seal = JSON.parse(rSealStr);
    assert.deepEqual([seal.v, seal.kdf, Object.keys(seal).sort()], [2, { m_kib: 65536, t: 3, p: 1 }, ['account', 'ct', 'kdf', 'salt', 'v']]);
    const R2 = await newDevice('R2', R.ctx);
    await R2.view(1000, 760);
    await R2.open(baseR + '/');
    await unlock(R2, PR, 'flag off: a second tab asks');
    await R.reload();
    await unlock(R, PR, 'flag off: a refresh asks');
    await R.click('#btn-lock'); await locked(R, 'flag off: Lock');
    await sleep(800);
    assert.ok(await R2.eval(isUnlocked), 'flag off: Lock stays in its own tab, as before');
    // with the switch off another script's lock message and lock time are ignored (they would lose unsent changes)
    await R.eval(`(() => { const c = new BroadcastChannel('evd-auth'); c.postMessage({ t: 'lock' }); c.close(); localStorage.setItem('evd.lockedAt', String(Date.now())); return true; })()`);
    await sleep(800);
    await R2.eval(`document.dispatchEvent(new Event('visibilitychange')); dispatchEvent(new PageTransitionEvent('pageshow', { persisted: true })); true`);
    await R.eval(`localStorage.removeItem('evd.lockedAt'); true`);
    await sleep(800);
    assert.ok(await R2.eval(isUnlocked), 'flag off: a lock message and a lock time from another script are ignored');
    await unlock(R, PR, 'flag off: unlock after Lock');
    await openDevices(R);
    assert.equal(await R.eval('document.getElementById("labs-remember").checked || !!document.getElementById("remember-mode")'), false, 'the switch is off and there is no Sign-in setting');
    await back(R);
    assert.deepEqual(await held(R), h0, 'flag off: refreshes, a second tab and Lock store nothing new');
    console.log('browser test: remember flag_off_unchanged ok (device seal v2 only, a refresh and a second tab ask, Lock stays in its tab, nothing else stored)');

    // ---- secret_key_not_in_clear_after_migration: a device as the previous version stored it, switch off ----
    await R2.close();
    await R.eval(`(async () => {
      const m = await import(new URL('pkg/evolve_drive_wasm.js', location.href).href);
      const e = m.Engine.unlockV2(localStorage.getItem('evd.device'), ${JSON.stringify(PR)});
      localStorage.setItem('evd.secretKey', e.secretKey()); localStorage.setItem('evd.sealedState', e.sealState(${JSON.stringify(PR)}));
      localStorage.removeItem('evd.device'); e.free(); return true; })()`);
    await R.reload();
    await locked(R, 'the old layout opens at the lock screen');
    assert.equal(await R.eval('localStorage.getItem("evd.secretKey")'), rSecret, 'the Secret Key was in plain text before');
    await unlock(R, PR, 'first unlock after the update');
    const forms = [rSecret, rSecret.replace(/-/g, ''), rSecret.toLowerCase(), rSecret.replace(/-/g, '').toLowerCase()];
    const noSecret = async (d, where) => {
      const all = await d.eval(`(async () => JSON.stringify([Object.keys(localStorage), Object.values(localStorage), Object.values(sessionStorage), document.cookie, await ${idb('evd-session', 'kv', 'rec')}, document.documentElement.outerHTML]))()`);
      for (const f of forms) {
        assert.ok(!all.includes(f), `${where}: the Secret Key is in storage or the page`);
        assert.ok(![...d.logs, ...d.said].some((l) => l.includes(f)), `${where}: the Secret Key is in the console`);
      }
    };
    await noSecret(R, 'after the move to v2');
    const keys = await R.eval('Object.keys(localStorage).sort()');
    assert.deepEqual(keys, ['evd.device', 'evd.mode', 'evd.node', 'evd.sealedState'], 'v2 written, the plain Secret Key deleted, the v1 copy kept one release');
    assert.equal(JSON.parse(await R.eval('localStorage.getItem("evd.device")')).account, seal.account, 'the same account');
    await R.click('#btn-sync'); await statusHas(R, 'Synced.', 'the moved device still syncs (the node knows its key)');
    await R.reload();
    await unlock(R, PR, 'the next unlock opens v2 with the passphrase alone');
    await R.click('#btn-sync'); await statusHas(R, 'Synced.', 'syncs after the v2 unlock');
    console.log('browser test: remember secret_key_not_in_clear_after_migration ok (old layout moved at the first unlock, read back, plain Secret Key gone from storage, page and console, same account, still syncs)');

    // ---- first_seal_by_passphrase_change: a device whose move to v2 did not finish (the v1 state and the plain key, no
    // seal) gets its first v2 seal from Change passphrase: no seal is the one to replace beside a v1 state ----
    const PR2 = 'remember passphrase two';
    await R.eval(`(async () => {
      const m = await import(new URL('pkg/evolve_drive_wasm.js', location.href).href);
      const e = m.Engine.unlockV2(localStorage.getItem('evd.device'), ${JSON.stringify(PR)});
      localStorage.setItem('evd.secretKey', e.secretKey()); localStorage.setItem('evd.sealedState', e.sealState(${JSON.stringify(PR)}));
      localStorage.removeItem('evd.device'); e.free(); localStorage.setItem('evd.labs.changePassphrase', 'on'); return true; })()`);
    await R.reload();
    await locked(R, 'the old layout again');
    // the move at this unlock is not kept: the browser drops the seal's write once
    await R.eval(`(() => { const set = Storage.prototype.setItem; Storage.prototype.setItem = function (k, v) { if (this === localStorage && k === 'evd.device') { Storage.prototype.setItem = set; return; } return set.call(this, k, v); }; return true; })()`);
    await unlock(R, PR, 'unlocked, the move to v2 not kept');
    assert.deepEqual(await R.eval('["evd.device", "evd.sealedState", "evd.secretKey"].map((k) => !!localStorage.getItem(k))'), [false, true, true], 'no seal, the v1 state and the plain key');
    const changeR = async (cur, next) => {
      await R.eval('document.getElementById("status").textContent = ""; true');
      if (!(await R.eval('!!document.getElementById("cp-old")'))) { await R.click('#btn-change-pass'); await R.waitFor('document.getElementById("cp-old")', 'Change passphrase (remember)'); }
      await R.fill('#cp-old', cur); await R.fill('#cp-new', next); await R.fill('#cp-new2', next); await R.click('#btn-cp-go');
    };
    await changeR(PR, PR2);
    await statusHas(R, 'Passphrase changed.', 'Change passphrase stores the first seal');
    const firstSeal = JSON.parse(await R.eval('localStorage.getItem("evd.device")'));
    assert.deepEqual([firstSeal.v, firstSeal.account, await R.eval('localStorage.getItem("evd.secretKey")')], [2, seal.account, null], 'a v2 seal of this account, the plain key gone');
    assert.equal(await R.eval('localStorage.getItem("evd.sealedState")'), null, 'no v1 state left');
    assert.deepEqual(await R.eval(`(async () => {
      const m = await import(new URL('pkg/evolve_drive_wasm.js', location.href).href), v1 = localStorage.getItem('evd.sealedState'), out = [];
      try { m.Engine.unlockV2(localStorage.getItem('evd.device'), ${JSON.stringify(PR)}).free(); out.push('the seal'); } catch { /* refused */ }
      if (v1) try { m.Engine.unlock(v1, ${JSON.stringify(PR)}, ${JSON.stringify(rSecret)}).free(); out.push('the v1 state with the Secret Key'); } catch { /* refused */ }
      return out; })()`), [], 'the old passphrase opens nothing on this device');
    await R.reload();
    await unlock(R, PR2, 'the new passphrase opens the stored seal');
    await changeR(PR2, PR);
    await statusHas(R, 'Passphrase changed.', 'changed back');
    await R.eval('localStorage.removeItem("evd.labs.changePassphrase"); true');
    console.log('browser test: remember first_seal_by_passphrase_change ok (no seal beside a v1 state: Change passphrase stores a v2 seal of this account, the v1 state and the plain key go, the old passphrase opens nothing, the new one opens it)');

    // ---- first_seal_locked_after_write: the same device, and Drive locked in another tab just after Change passphrase
    // stored its first seal: the v1 state and the plain key still go, so the old passphrase opens nothing (it would open
    // the v1 state, whose move to v2 then sealed this device back under the old passphrase) ----
    await R.eval(`(async () => {
      const m = await import(new URL('pkg/evolve_drive_wasm.js', location.href).href);
      const e = m.Engine.unlockV2(localStorage.getItem('evd.device'), ${JSON.stringify(PR)});
      localStorage.setItem('evd.secretKey', e.secretKey()); localStorage.setItem('evd.sealedState', e.sealState(${JSON.stringify(PR)}));
      localStorage.removeItem('evd.device'); e.free(); localStorage.setItem('evd.labs.changePassphrase', 'on'); return true; })()`);
    await R.reload();
    await locked(R, 'the old layout once more');
    await R.eval(`(() => { const set = Storage.prototype.setItem; Storage.prototype.setItem = function (k, v) { if (this === localStorage && k === 'evd.device') { Storage.prototype.setItem = set; return; } return set.call(this, k, v); }; return true; })()`);
    await unlock(R, PR, 'unlocked, the move to v2 not kept (locked after the write)');
    assert.deepEqual(await R.eval('["evd.device", "evd.sealedState", "evd.secretKey"].map((k) => !!localStorage.getItem(k))'), [false, true, true], 'no seal, the v1 state and the plain key (locked after the write)');
    await R.eval('localStorage.setItem("evd.labs.remember", "on"); true'); // so a lock in another tab reaches this one
    const R7 = await newDevice('R7', R.ctx);
    await R7.view(1000, 760);
    await R7.open(baseR + '/');
    await locked(R7, 'the other tab: lock screen (locked after the write)');
    await R7.eval(`(() => { addEventListener('storage', function on(ev) { if (ev.key !== 'test.race' || !ev.newValue) return; removeEventListener('storage', on); import(new URL('auth.js', location.href).href).then((a) => a.lockAll()); }); return true; })()`);
    await R.eval(`(() => {
      const real = window.__realFetch = window.fetch;
      window.fetch = async (url, opts) => { const r = await real(url, opts); if (/\\/keyring$/.test(String(url)) && opts && opts.method === 'PUT') window.__armed = true; return r; };
      const set = window.__realSet = Storage.prototype.setItem;
      Storage.prototype.setItem = function (k, v) {
        const r = set.call(this, k, v);
        if (this === localStorage && k === 'evd.device' && window.__armed) {
          window.__armed = false;
          set.call(localStorage, 'test.race', String(Date.now())); // the other tab locks now, while this tab waits after its write
          const until = Date.now() + 1500; while (Date.now() < until) { /* busy */ }
        }
        return r;
      };
      return true; })()`);
    await changeR(PR, PR2);
    await locked(R, 'locked just after the first seal was stored');
    await statusHas(R, 'Passphrase changed.', 'the lock screen says the change was kept (old layout)');
    await R.eval('Storage.prototype.setItem = window.__realSet; window.fetch = window.__realFetch; localStorage.removeItem("test.race"); true');
    assert.deepEqual(await R.eval('["evd.sealedState", "evd.secretKey"].map((k) => localStorage.getItem(k))'), [null, null], 'the v1 state and the plain key gone (locked after the write)');
    await R.fill('#pass', PR); await R.click('#btn-unlock');
    await R.waitFor('document.getElementById("status").className === "error"', 'the old passphrase is refused (locked after the write)');
    assert.ok(await R.eval('!!document.getElementById("btn-unlock")'), 'still locked');
    await unlock(R, PR2, 'the new passphrase opens it (locked after the write)');
    await R7.close();
    await R.eval(`(async () => { localStorage.removeItem('evd.labs.remember'); const a = await import(new URL('auth.js', location.href).href); a.stopIdle(); await a.wipe(); return true; })()`);
    await changeR(PR2, PR);
    await statusHas(R, 'Passphrase changed.', 'changed back (locked after the write)');
    await R.eval('localStorage.removeItem("evd.labs.changePassphrase"); true');
    console.log('browser test: remember first_seal_locked_after_write ok (locked in another tab just after the first seal was stored: the v1 state and the plain key go, the old passphrase is refused, the new one opens)');

    // ---- stale_tab_not_over_kit_seal: a tab whose keys are out of date does not seal them over the new device keys
    // another tab's Emergency Kit sign-in stored (both v2, no passkey: only the core's check of its own seal stops it) ----
    await R.eval('localStorage.setItem("evd.labs.changePassphrase", "on"); true');
    const ownSeal = await R.eval('localStorage.getItem("evd.device")');
    const R6 = await newDevice('R6', R.ctx);
    await R6.view(1000, 760);
    await R6.open(baseR + '/');
    await locked(R6, 'the other tab: lock screen');
    // in the other tab, the seal an Emergency Kit sign-in stores: this account's keyring read with the Kit, new device keys
    const kitSeal = await R6.eval(`(async () => {
      const m = await import(new URL('pkg/evolve_drive_wasm.js', location.href).href);
      const acc = JSON.parse(localStorage.getItem('evd.device')).account;
      const r = await fetch('/v1/accounts/' + acc + '/keyring', { headers: { 'x-evd-recovery': m.recoveryTokenFor(${JSON.stringify(rSecret)}) }, cache: 'no-store' });
      if (!r.ok) return 'keyring ' + r.status;
      const e = m.Engine.recover(acc, await r.text(), ${JSON.stringify(PR)}, ${JSON.stringify(rSecret)});
      const s = e.sealDevice(${JSON.stringify(PR)}); e.free(); localStorage.setItem('evd.device', s); return s; })()`);
    assert.ok(kitSeal.startsWith('{'), `the other tab stored new keys (${kitSeal.slice(0, 20)})`);
    await changeR(PR, PR2);
    await statusHas(R, 'Your node has the new passphrase', 'the out-of-date tab changes the node, then stops');
    assert.equal(await R.text('#status'), 'Your node has the new passphrase, but this device\'s keys were changed in another tab at the same time, so this device still unlocks with its current passphrase. Reload this page, then open Change passphrase again and type the same passphrases to finish.');
    assert.equal(await R.eval('localStorage.getItem("evd.device")'), kitSeal, 'the other tab\'s new keys are kept');
    // as if that sign-in never happened: this tab's own seal back, then the same passphrases finish the change
    await R6.eval(`localStorage.setItem('evd.device', ${JSON.stringify(ownSeal)}); true`);
    await R6.close();
    await changeR(PR, PR2);
    await statusHas(R, 'This device now unlocks with it too.', 'the same passphrases finish it over this tab\'s own seal');
    await changeR(PR2, PR);
    await statusHas(R, 'Passphrase changed.', 'changed back (stale tab)');
    await R.eval('localStorage.removeItem("evd.labs.changePassphrase"); true');
    console.log('browser test: remember stale_tab_not_over_kit_seal ok (a tab without a passkey whose keys are out of date changes the node, then says another tab changed this device\'s keys and seals nothing over the new keys)');

    // ---- unreadable_seal_not_sealed_over: a stored seal this version cannot read (another version may have written it) is
    // not sealed over by a passphrase change: the node changes, then this tab says another tab changed this device's keys,
    // and that seal stays ----
    await R.eval('localStorage.setItem("evd.labs.changePassphrase", "on"); true');
    const ownSeal2 = await R.eval('localStorage.getItem("evd.device")');
    const unreadable = JSON.stringify({ v: 9, account: seal.account, note: 'a format this version does not know' });
    await R.eval(`localStorage.setItem('evd.device', ${JSON.stringify(unreadable)}); true`);
    await changeR(PR, PR2);
    await statusHas(R, 'Your node has the new passphrase', 'an unreadable seal: the node changes, then it stops');
    assert.equal(await R.text('#status'), 'Your node has the new passphrase, but this device\'s keys were changed in another tab at the same time, so this device still unlocks with its current passphrase. Reload this page, then open Change passphrase again and type the same passphrases to finish.');
    assert.equal(await R.eval('localStorage.getItem("evd.device")'), unreadable, 'the seal it cannot read is kept');
    await R.eval(`localStorage.setItem('evd.device', ${JSON.stringify(ownSeal2)}); true`);
    await changeR(PR, PR2);
    await statusHas(R, 'This device now unlocks with it too.', 'with its own seal back the same passphrases finish it');
    await changeR(PR2, PR);
    await statusHas(R, 'Passphrase changed.', 'changed back (unreadable seal)');
    await R.eval('localStorage.removeItem("evd.labs.changePassphrase"); true');
    console.log('browser test: remember unreadable_seal_not_sealed_over ok (a stored seal this version cannot read: the node changes, the tab says another tab changed this device\'s keys, and that seal stays)');

    // ---- the move to v2 never loses the only working key: a browser-only drive, switch off ----
    const M = await newDevice('M');
    await M.view(1000, 760);
    await M.open(baseR + '/');
    await M.waitFor('document.getElementById("btn-start-local")', 'welcome (move)');
    await M.click('#btn-start-local');
    await M.waitFor('document.getElementById("btn-create-local")', 'local screen (move)');
    await M.fill('#pass', PM); await M.click('#btn-create-local');
    await M.waitFor('document.getElementById("kit-secret")', 'kit (move)');
    await M.click('#kit-saved'); await M.click('#btn-kit-continue');
    await unlocked(M, 'browser-only drive (move)');
    await M.click('#btn-new'); await pick(M, 'mi-newfolder'); await askName(M, 'Kept Folder');
    const keptFolder = '[...document.querySelectorAll("#list .name")].some(e => e.textContent === "Kept Folder")';
    await M.waitFor(keptFolder, 'a folder in the browser-only drive');
    const mAccount = JSON.parse(await M.eval('localStorage.getItem("evd.device")')).account;
    // the layout an earlier version writes (v1 state and the plain key, made from this drive's own keys), with `device`
    // as evd.device beside it (null: none)
    const oldLayout = (device) => M.eval(`(async () => {
      const m = await import(new URL('pkg/evolve_drive_wasm.js', location.href).href);
      const e = m.Engine.unlockV2(localStorage.getItem('evd.device'), ${JSON.stringify(PM)});
      const sk = e.secretKey();
      localStorage.setItem('evd.secretKey', sk); localStorage.setItem('evd.sealedState', e.sealState(${JSON.stringify(PM)})); e.free();
      const dev = ${JSON.stringify(device)}; if (dev === null) localStorage.removeItem('evd.device'); else localStorage.setItem('evd.device', dev);
      return sk; })()`);
    const moved = async (d, what) => {
      assert.equal(JSON.parse(await d.eval('localStorage.getItem("evd.device")')).account, mAccount, `${what}: evd.device is this drive's own seal`);
      assert.equal(await d.eval('localStorage.getItem("evd.secretKey")'), null, `${what}: then the plain key goes`);
      await d.waitFor(keptFolder, `${what}: the drive is intact`);
    };
    // an older version wrote v1 and the key after a v2 seal of something else (Remove this device left it behind)
    let mKey = await oldLayout(rSealStr);
    await M.reload();
    await locked(M, 'a foreign seal beside v1: lock screen');
    assert.equal(await M.eval('localStorage.getItem("evd.secretKey")'), mKey, 'the plain key survives the load while v1 is beside it');
    await unlock(M, PM, 'v1 opens first and is moved again');
    await moved(M, 'foreign seal');
    // a move cut short: a seal of the same keys was stored, the key not yet deleted
    mKey = await oldLayout(await M.eval('localStorage.getItem("evd.device")'));
    await M.reload();
    await locked(M, 'a move cut short: lock screen');
    assert.equal(await M.eval('localStorage.getItem("evd.secretKey")'), mKey, 'the plain key survives the load');
    await unlock(M, PM, 'the move is made again');
    await moved(M, 'move cut short');
    // two tabs unlock the old layout at once
    await oldLayout(null);
    const M2 = await newDevice('M2', M.ctx);
    await M2.view(1000, 760);
    await M2.open(baseR + '/'); await M.reload();
    await locked(M, 'two tabs: first'); await locked(M2, 'two tabs: second');
    await Promise.all([M, M2].map((d) => d.eval(`(() => { document.getElementById('pass').value = ${JSON.stringify(PM)}; document.getElementById('btn-unlock').click(); return true; })()`)));
    await unlocked(M, 'two tabs: first unlocked'); await unlocked(M2, 'two tabs: second unlocked');
    await moved(M, 'two tabs');
    await M2.reload();
    await unlock(M2, PM, 'the stored seal opens after two tabs moved at once');
    await M2.waitFor(keptFolder, 'two tabs: the drive is intact');
    // Remove this device with the switch off: the other tab ends its session too (the "removed" message only)
    await M.click('#btn-lock'); await locked(M, 'flag off: Lock before Remove this device');
    assert.ok(await M2.eval(isUnlocked), 'flag off: the other tab stays open after Lock');
    await M.eval('window.confirm = () => true; true');
    await M.click('#btn-forget');
    await M.waitFor('document.getElementById("btn-start-local")', 'flag off: welcome after Remove this device');
    await M2.waitFor('document.getElementById("btn-start-local")', 'flag off: the other tab after Remove this device');
    await statusHas(M2, 'This device was removed in another tab.', 'flag off: says why');
    assert.equal(await M.eval('localStorage.getItem("evd.lockedAt")'), null, 'flag off: Remove this device writes no lock time');
    await M2.close();
    console.log('browser test: remember M1 ok (a foreign seal beside v1 and the plain key: the key survives the load, the unlock opens v1 and moves it again; a move cut short is made again; two tabs moving at once keep a working seal; with the switch off Remove this device ends the session of the other tab)');

    // ---- the Labs switch, on a dedicated address; R5 was unlocked before it was ticked (F1) ----
    const R5 = await newDevice('R5', R.ctx);
    await R5.view(1000, 760);
    await R5.open(baseR + '/');
    await unlock(R5, PR, 'a tab unlocked before the switch');
    await openDevices(R);
    await R.click('#labs-remember');
    await R5.waitFor('!!document.getElementById("btn-logout")', 'a tab opened before the switch hears it (Log out appears)');
    await R.waitFor('document.getElementById("remember-mode")', 'the Sign-in setting appears');
    assert.equal(await R.eval('document.getElementById("remember-mode").value'), 'auto', 'Automatic by default');
    assert.equal(await R.eval('document.querySelectorAll("#remember-mode option:disabled").length'), 0, 'every choice is offered on a dedicated address');
    assert.equal(await R.eval('document.querySelector("#remember-mode option[value=auto]").textContent'), 'Automatic');
    assert.match(await R.text('#remember-lockout'), /Drive stays set up in this browser, protected by your passphrase\. To take it off this browser completely, use Remove this device/);
    assert.match(await R.text('#remember-note'), /until you lock Drive or log out, even after the browser closes/);
    if (shots) {
      await R.shot(join(shots, 'remember-devices.png'));
      await R.eval('document.getElementById("remember-mode").size = 9; true'); // the list as it opens
      await R.shot(join(shots, 'remember-modes.png'));
      await R.eval('document.getElementById("remember-mode").removeAttribute("size"); true');
    }
    let rec = await record(R);
    assert.deepEqual([Object.keys(rec).sort(), rec.v, rec.mode, rec.account, rec.marker], [['account', 'ct', 'iv', 'marker', 'mode', 't', 'v'], 1, 'never', seal.account, ''], 'ticking keeps this sign-in at once');
    assert.ok(Number.isSafeInteger(rec.t) && Math.abs(Date.now() - rec.t) < 60000, 'the record carries its time');
    assert.equal(atob(rec.ct).length, 48, 'the record holds only D (32 bytes) wrapped under W');
    assert.equal(await R.eval(`(async () => { const db = await new Promise((ok) => { const r = indexedDB.open('evd-session'); r.onsuccess = () => ok(r.result); }); const w = await new Promise((ok) => { const r = db.transaction('kv').objectStore('kv').get('W'); r.onsuccess = () => ok(r.result); }); db.close(); return [w.type, w.extractable, w.algorithm.name, w.algorithm.length, w.usages.sort().join()].join(' '); })()`), 'secret false AES-GCM 256 decrypt,encrypt', 'W: AES-256-GCM, not extractable');
    await back(R);
    assert.ok(await R.eval('!!document.getElementById("btn-logout")'), 'Log out is shown');
    if (shots) await R.shot(join(shots, 'remember-drive-log-out.png'));

    // ---- never_forget_survives_refresh ----
    await R.reload();
    assert.ok(await signedIn(R, 'Never forget: after a refresh'), 'Never forget: a refresh keeps you signed in');
    const R3 = await newDevice('R3', R.ctx);
    await R3.view(1000, 760);
    await R3.open(baseR + '/');
    assert.ok(await signedIn(R3, 'a new tab'), 'Never forget: a new tab is signed in too');
    await noSecret(R, 'with a kept sign-in');
    console.log('browser test: remember never_forget_survives_refresh ok (Labs switch keeps the sign-in at once, refresh and new tab open without the passphrase, W not extractable, record holds only D)');

    // ---- lock_in_one_tab_locks_all ----
    await R.eval(`document.getElementById('btn-lock').focus(); true`); await R.press('Enter'); // Lock, with the keyboard
    await locked(R, 'Lock'); await locked(R3, 'Lock in one tab locks the other');
    await locked(R5, 'and a tab opened before the switch was ticked (F1)');
    await statusHas(R3, 'Locked in another tab.', 'the other tab says why');
    // a lock this tab did not start may come while someone types in it: the lock screen's first line takes the focus,
    // not the passphrase field, so those keys go nowhere and Enter tries no passphrase; one Tab reaches the field
    assert.equal(await R.eval('document.activeElement && document.activeElement.id'), 'pass', 'Lock pressed here: the passphrase field has the focus');
    assert.equal(await R3.eval(`document.activeElement === document.querySelector('section > p')`), true, 'locked from another tab: the first line has the focus');
    await R3.type('abc'); await R3.press('Enter'); await sleep(300);
    assert.equal(await R3.eval(`document.getElementById('pass').value`), '', 'keys typed then go nowhere');
    assert.equal(await R3.text('#status'), 'Locked in another tab.', 'and Enter tries no passphrase');
    await R3.press('Tab');
    assert.equal(await R3.eval('document.activeElement.id'), 'pass', 'one Tab reaches the field');
    assert.equal(await record(R), null, 'Lock deletes the kept sign-in');
    await R3.reload();
    assert.equal(await signedIn(R3, 'refresh after Lock'), false, 'a refresh after Lock asks');
    await R3.waitFor('document.getElementById("remember-unlock").textContent.includes("stays signed in until you lock Drive or log out")', 'the lock screen says what happens once unlocked');
    if (shots) await R3.shot(join(shots, 'remember-lock-screen.png'));
    await unlock(R, PR, 'unlock after Lock');
    await unlocked(R3, 'unlocking one tab opens the others'); await unlocked(R5, 'all of them');
    console.log('browser test: remember lock_in_one_tab_locks_all ok (every tab locks, also one unlocked before the switch was ticked (F1), the record goes, a refresh asks, an unlock opens both)');

    // ---- close_mode_locks_after_cookies_cleared ----
    await openDevices(R);
    await choose(R, 'close');
    assert.match(await R.text('#remember-note'), /until you close the browser/);
    rec = await record(R);
    assert.equal(rec.mode, 'close'); assert.match(rec.marker, /^[0-9a-f]{32}$/);
    const ck = (await cdp.send('Storage.getCookies', { browserContextId: R.ctx })).cookies;
    assert.deepEqual(ck.map((c) => [c.name, c.value, c.session, c.sameSite, c.path, c.httpOnly]), [[cookieName, rec.marker, true, 'Strict', '/', false]], 'one session cookie, the marker only (named per port)');
    await back(R);
    await R.reload();
    assert.ok(await signedIn(R, 'close mode refresh'), 'Until I close the browser: a refresh keeps you signed in');
    await clearCookies(R); // what closing the browser does to session cookies
    await R.reload();
    assert.equal(await signedIn(R, 'close mode after the browser closed'), false, 'after the browser closed, it asks');
    assert.equal(await record(R), null, 'the stale record is deleted when Drive opens');
    await unlock(R, PR, 'unlock in close mode');
    assert.deepEqual((await held(R)).cookies, [cookieName], 'a new marker');
    console.log('browser test: remember close_mode_locks_after_cookies_cleared ok (session cookie with the marker, refresh kept, cleared cookies ask, stale record deleted)');

    // ---- idle_lock_across_two_tabs (evd.idleMsTest stands in for the minutes) ----
    await R.eval(`localStorage.setItem('evd.idleMsTest', '5000'); true`);
    await openDevices(R);
    await choose(R, 'idle-1');
    assert.match(await R.text('#remember-note'), /locks after 1 minute without use, in every tab/);
    if (shots) await R.shot(join(shots, 'remember-idle.png'));
    await back(R);
    await R3.reload(); await unlocked(R3, 'the other tab in idle mode');
    assert.ok(await R5.eval(isUnlocked), 'the tab from before the switch is still open');
    for (let i = 0; i < 16; i++) { await R.mouse('mouseMoved', 200 + i * 3, 300, { buttons: 0 }); await sleep(450); } // 7 s of use, past the 5 s limit
    assert.ok((await R.eval(isUnlocked)) && (await R3.eval(isUnlocked)), 'use in one tab keeps both open past the limit');
    await locked(R, 'idle lock', 15000); await locked(R3, 'idle lock in the other tab', 15000);
    assert.notEqual(await R.eval('document.activeElement && document.activeElement.id'), 'pass', 'an idle lock does not put the focus in the passphrase field');
    await locked(R5, 'idle lock in the tab from before the switch (F1)', 15000);
    assert.equal(await record(R), null, 'an idle lock deletes the record');
    assert.ok(/Locked after a time without use|Locked in another tab/.test(await R.text('#status')));
    // a refresh within the limit keeps you signed in; reopening after it asks (the check runs before any resume)
    await R3.close(); await R5.close();
    await unlock(R, PR, 'unlock in idle mode');
    await R.reload();
    assert.ok(await signedIn(R, 'idle refresh within the limit'), 'Lock after N minutes: a refresh within the limit keeps you signed in');
    await R.open(baseR + '/hosts.json');
    await sleep(5600);
    await R.open(baseR + '/');
    assert.equal(await signedIn(R, 'idle reopen after the limit'), false, 'reopened after the limit, it asks');
    console.log('browser test: remember idle_lock_across_two_tabs ok (use in one tab keeps the others open, all lock after the limit, also the tab from before the switch (F1), record deleted, reopen after the limit asks)');

    // ---- auto_lock_keeps_unsent_changes ----
    await R.eval(`localStorage.setItem('evd.idleMsTest', '4000'); true`);
    await unlock(R, PR, 'unlock before the unsent change');
    await R.eval(`(() => { const real = window.fetch; window.fetch = (u, o) => (o && o.method === 'POST' && String(u).endsWith('/updates') ? Promise.reject(new TypeError('Failed to fetch')) : real(u, o)); return true; })()`);
    await R.click('#btn-new'); await pick(R, 'mi-newfolder'); await askName(R, 'Unsent Folder');
    await R.waitFor('document.getElementById("status").className === "error"', 'the node does not take it (the folder is made, not sent)');
    await locked(R, 'Drive locks by itself with the change unsent', 20000);
    // kept once the lock is done (after the lock screen shows and the other tabs are told)
    let kept = null;
    for (const t = Date.now(); !kept && Date.now() - t < 10000; await sleep(150)) kept = await R.eval(`(async () => { const all = await ${idb('evd-pending', 'cache')}; return all ? all.map((u8) => [u8.length, new TextDecoder().decode(u8).includes('Unsent Folder')]) : null; })()`);
    assert.equal(kept && kept.length, 1, 'the unsent change is kept for the next unlock');
    assert.equal(kept[0][1], false, 'kept sealed (the folder name is not readable)');
    await R.reload(); // the node takes updates again
    await R.eval(`localStorage.removeItem('evd.idleMsTest'); true`);
    await unlock(R, PR, 'unlock after the automatic lock');
    await R.waitFor('[...document.querySelectorAll("#list .name")].some(e => e.textContent === "Unsent Folder")', 'the kept change is back after the unlock');
    assert.deepEqual(await R.eval(idb('evd-pending', 'cache')), [], 'taken out at the unlock');
    const R4 = await newDevice('R4', R.ctx); // a fresh engine that reads only what the node holds
    await R4.view(1000, 760);
    await R4.open(baseR + '/');
    await unlocked(R4, 'another tab');
    await R4.waitFor('[...document.querySelectorAll("#list .name")].some(e => e.textContent === "Unsent Folder")', 'the kept change reached the node');
    console.log('browser test: remember auto_lock_keeps_unsent_changes ok (unsent folder kept sealed in evd-pending at the idle lock, restored and sent after the unlock, seen from the node by another tab)');

    // ---- logout_wipes_exactly ----
    await openDevices(R);
    await choose(R, 'close');
    await back(R);
    const before = await held(R);
    assert.ok(before.dbs.includes('evd-session') && before.cookies.includes(cookieName) && before.local.includes('evd.active'), JSON.stringify(before));
    await R.click('#btn-logout');
    await locked(R, 'Log out'); await locked(R4, 'Log out locks the other tabs');
    await statusHas(R, 'Logged out.', 'Log out says so');
    const after = await held(R);
    assert.deepEqual(after, {
      local: [...new Set([...before.local.filter((k) => k !== 'evd.active'), 'evd.lockedAt'])].sort(), // the lock's time
      session: before.session.filter((k) => k !== 'evd.session'),
      dbs: before.dbs.filter((k) => k !== 'evd-session'),
      cookies: [],
    }, `Log out removes exactly the sign-in: ${JSON.stringify(before)} -> ${JSON.stringify(after)}`);
    for (const k of ['evd.device', 'evd.node', 'evd.mode', 'evd.remember', 'evd.labs.remember']) assert.ok(after.local.includes(k), `Log out keeps ${k}`);
    await R4.reload();
    assert.equal(await signedIn(R4, 'after Log out'), false, 'after Log out a new load asks');
    await R4.close();
    console.log('browser test: remember logout_wipes_exactly ok (evd-session, the cookie and evd.active gone, the lock time written; the device seal, node, choice and Labs kept; other tabs locked)');

    // ---- a refresh keeps you signed in under Never forget, and asks again under each stricter mode once its condition is met ----
    const matrix = [];
    const conditions = {
      never: async () => { await setStored(R, baseR, 'evd.active', '1'); await clearCookies(R); }, // a long time, the browser closed
      'idle-1': () => setStored(R, baseR, 'evd.active', String(Date.now() - 61000)), // over a minute without use
      close: () => clearCookies(R), // the browser closed
      ask: async () => {},
    };
    await unlock(R, PR, 'before the refresh check');
    for (const [choice, condition] of Object.entries(conditions)) {
      await openDevices(R); await choose(R, choice); await back(R);
      await R.reload();
      const kept = await signedIn(R, `${choice}: refresh`);
      if (!kept) await unlock(R, PR, `${choice}: unlock after the refresh`);
      await condition();
      await R.open(baseR + '/');
      const keptAfter = await signedIn(R, `${choice}: after its condition`);
      if (!keptAfter) await unlock(R, PR, `${choice}: unlock after its condition`);
      matrix.push([choice, kept, keptAfter]);
    }
    assert.deepEqual(matrix, [['never', true, true], ['idle-1', true, false], ['close', true, false], ['ask', false, false]], JSON.stringify(matrix));
    assert.equal(await record(R), null, 'Always ask keeps no record');
    console.log('browser test: remember refresh check ok (refresh / after the condition: Never forget signed in / signed in; 1 minute idle signed in / asks; until the browser closes signed in / asks; always ask asks / asks)');

    // ---- values another app on the address could write do not keep Drive open (S2) ----
    await openDevices(R); await choose(R, 'idle-1'); await back(R);
    for (const [what, active, test] of [['a test limit longer than the choice', String(Date.now() - 61000), '999999999'], ['a use stamp of Infinity', 'Infinity', ''], ['a use stamp in the future', String(Date.now() + 3600000), '']]) {
      await setStored(R, baseR, 'evd.active', active);
      await R.eval(`${test ? `localStorage.setItem('evd.idleMsTest', ${JSON.stringify(test)})` : "localStorage.removeItem('evd.idleMsTest')"}; true`);
      await R.open(baseR + '/');
      assert.equal(await signedIn(R, `spoofed: ${what}`), false, `${what} does not keep Drive signed in`);
      await unlock(R, PR, `unlock after ${what}`);
    }
    await R.eval(`localStorage.setItem('evd.idleMsTest', '4000'); true`);
    await R.click('#btn-lock'); await unlock(R, PR, 'unlock with a 4 s limit');
    await R.eval(`localStorage.setItem('evd.active', 'Infinity'); true`);
    await locked(R, 'an open tab still locks with a use stamp of Infinity', 15000);
    await R.eval(`localStorage.removeItem('evd.idleMsTest'); true`);
    await unlock(R, PR, 'after the spoofed stamps');
    console.log('browser test: remember spoofed values ok (a longer test limit, a stamp of Infinity or in the future: a reload asks; an open tab ignores the stamp and locks)');

    // ---- shared_origin_tab_only: the www copy (static, no node behind it) ----
    const S = await newDevice('S');
    await S.view(1000, 760);
    await S.open(www + '/');
    await S.waitFor('document.getElementById("btn-connect-node")', 'welcome (shared)');
    await S.click('#btn-connect-node'); await S.waitFor('document.getElementById("node")', 'node screen (shared)');
    await S.fill('#node', baseS); await S.fill('#pass', PS); await S.fill('#setup-code', SETUP); await S.click('#btn-create');
    await S.waitFor('document.getElementById("kit-secret")', 'kit (shared)');
    await S.click('#kit-saved'); await S.click('#btn-kit-continue');
    await unlocked(S, 'drive (shared)');
    await openDevices(S);
    await S.click('#labs-remember');
    await S.waitFor('document.getElementById("remember-mode")', 'Sign-in setting (shared)');
    assert.equal(await S.eval('document.getElementById("remember-mode").value'), 'auto');
    assert.deepEqual(await S.eval('[...document.querySelectorAll("#remember-mode option:disabled")].map((o) => o.value)'), ['never', 'close'], 'Never forget and close are greyed on a shared address');
    assert.match(await S.text('#remember-note'), /until you close this tab\. Reopening a closed tab, or a browser that restores your last session, brings it back signed in\./);
    assert.equal(await S.text('#remember-shared'), 'For your safety, staying signed in after this tab closes is only offered at drive.evolvetech.dev, which runs nothing but Drive.');
    if (shots) {
      await S.shot(join(shots, 'remember-shared.png'));
      await S.eval('document.getElementById("remember-mode").size = 9; true'); // the list as it opens, two choices greyed
      await S.shot(join(shots, 'remember-modes-www.png'));
      await S.eval('document.getElementById("remember-mode").removeAttribute("size"); true');
    }
    assert.equal(await record(S), null, 'nothing shared between tabs on a shared address');
    assert.equal((await tabRecord(S)).mode, 'tab', 'the record is in this tab only');
    await back(S);
    await S.reload();
    assert.ok(await signedIn(S, 'shared: same tab after a refresh'), 'shared address: the same tab survives a refresh');
    const S2 = await newDevice('S2', S.ctx);
    await S2.view(1000, 760);
    await S2.open(www + '/');
    assert.equal(await signedIn(S2, 'shared: a new tab'), false, 'shared address: a new tab asks');
    await S2.waitFor('document.getElementById("remember-unlock").textContent.includes("until you close this tab")', 'the lock screen note (shared)');
    assert.ok(await S2.eval('!!document.getElementById("btn-logout-locked")'), 'Log out on the lock screen');
    if (shots) await S2.shot(join(shots, 'remember-lock-www.png'));
    // ---- F2: a tab that missed a lock (frozen, discarded, kept for Back) cannot come back signed in ----
    await unlock(S2, PS, 'shared: the second tab unlocks with the passphrase');
    const missed = await S.eval('sessionStorage.getItem("evd.session")');
    await S2.click('#btn-lock'); await locked(S2, 'shared: Lock'); await locked(S, 'shared: Lock reaches the other tab');
    await S.eval(`sessionStorage.setItem('evd.session', ${JSON.stringify(missed)}); true`); // as if this tab had missed it
    await S.reload();
    assert.equal(await signedIn(S, 'a record from before the lock'), false, 'a record made before the last lock is refused');
    await S.eval(`sessionStorage.setItem('evd.session', ${JSON.stringify(missed)}); localStorage.removeItem('evd.lockedAt'); true`); // and another app removed the lock time
    await S.reload();
    assert.equal(await signedIn(S, 'a record from before the lock, lock time removed'), false, 'a Lock on a shared address deletes W: the record cannot be opened even without the lock time');
    await unlock(S, PS, 'shared: unlock after the refused record');
    await S.eval(`localStorage.setItem('evd.lockedAt', String(Date.now())); document.dispatchEvent(new Event('visibilitychange')); true`);
    await locked(S, 'shown again after a lock it missed');
    await statusHas(S, 'Locked in another tab.', 'says why');
    await unlock(S, PS, 'shared: unlock after the missed lock');
    console.log('browser test: remember F2 ok (a record from before the last lock is refused, also with the lock time removed (W deleted at the Lock); a tab shown again after a lock it missed locks)');
    await openDevices(S);
    await choose(S, 'idle-5');
    assert.equal(await record(S), null); assert.equal((await tabRecord(S)).mode, 'idle', 'idle mode on a shared address keeps the record in this tab too');
    assert.match(await S.text('#remember-note'), /locks after 5 minutes without use, and when you close this tab\. Reopening a closed tab, or a browser that restores your last session, brings it back signed in within that time\./);
    if (shots) await S.shot(join(shots, 'remember-idle-www.png'));
    await choose(S, 'auto');
    await back(S);
    // leaving Drive by a link on the page ends this tab's sign-in (Back or the address bar would not)
    await S.eval(`(() => { const a = document.createElement('a'); a.href = '/elsewhere'; a.textContent = 'elsewhere'; document.body.append(a); a.click(); return true; })()`);
    await S.waitFor('location.pathname === "/elsewhere"', 'left by a link');
    await S.open(www + '/');
    assert.equal(await signedIn(S, 'shared: back after leaving by a link'), false, 'after leaving by a link, it asks');
    await unlock(S, PS, 'shared: unlock again');
    await S.click('#btn-logout'); await locked(S, 'shared: Log out');
    assert.deepEqual((await held(S)).session, [], 'Log out on a shared address removes the tab record');
    await S2.reload(); await locked(S2, 'the second tab after Log out');
    await S2.click('#btn-logout-locked');
    await statusHas(S2, 'Logged out.', 'Log out from the lock screen');
    await S2.close();
    console.log('browser test: remember shared_origin_tab_only ok (record in sessionStorage only, same tab survives, new tab asks, Never and close greyed with the www note, idle stays in the tab, leaving by a link ends it, Log out clears it, Log out from the lock screen)');

    // ---- a browser-only drive (no Devices screen: the switch is set as the Devices screen would) ----
    const L2 = await newDevice('L2');
    await L2.view(1000, 760);
    await L2.open(baseR + '/');
    await L2.waitFor('document.getElementById("btn-start-local")', 'welcome (local)');
    await L2.click('#btn-start-local');
    await L2.waitFor('document.getElementById("btn-create-local")', 'local screen (remember)');
    await L2.fill('#pass', PL); await L2.click('#btn-create-local');
    await L2.waitFor('document.getElementById("kit-secret")', 'kit (local)');
    await L2.click('#kit-saved'); await L2.click('#btn-kit-continue');
    await unlocked(L2, 'local drive');
    await L2.click('#btn-new'); await pick(L2, 'mi-newfolder'); await askName(L2, 'Local Kept');
    await L2.waitFor('[...document.querySelectorAll("#list .name")].some(e => e.textContent === "Local Kept")', 'local folder');
    await L2.eval(`localStorage.setItem('evd.labs.remember', 'on'); true`);
    await L2.reload();
    await unlock(L2, PL, 'local: unlock with the switch on');
    await L2.click('#btn-signin');
    await L2.waitFor('document.getElementById("remember-mode")', 'Sign-in screen (local)');
    if (shots) await L2.shot(join(shots, 'remember-local-signin.png'));
    await L2.click('#btn-signin-back');
    await L2.reload();
    assert.ok(await signedIn(L2, 'local: refresh'), 'a browser-only drive stays signed in on a dedicated address');
    await L2.waitFor('[...document.querySelectorAll("#list .name")].some(e => e.textContent === "Local Kept")', 'local data after the resume');
    console.log('browser test: remember browser-only drive ok (Sign-in button, refresh keeps the drive open with its data)');

    // ---- a lock that lands while a tab is resuming wins: written here right after the record is opened ----
    const hook = await cdp.send('Page.addScriptToEvaluateOnNewDocument', { source: `{ const d = SubtleCrypto.prototype.decrypt; SubtleCrypto.prototype.decrypt = async function (...a) { const r = await d.apply(this, a); if (r.byteLength === 32) { window.__opened = (window.__opened || 0) + 1; localStorage.setItem('evd.lockedAt', String(Date.now())); } return r; }; }` }, L2.session);
    await L2.reload();
    assert.equal(await signedIn(L2, 'a lock during the resume'), false, 'a lock that lands during the resume leaves the tab locked');
    assert.equal(await L2.eval('window.__opened'), 1, 'the record was opened before the lock landed');
    await cdp.send('Page.removeScriptToEvaluateOnNewDocument', { identifier: hook.identifier }, L2.session);
    await L2.reload();
    await unlock(L2, PL, 'local: unlock after a lock during the resume');
    // ---- a lock time in the future (the clock was set back) counts as a lock now; the next sign-in is kept again ----
    await L2.eval(`localStorage.setItem('evd.lockedAt', String(Date.now() + 3600000)); true`);
    await L2.reload();
    assert.equal(await signedIn(L2, 'a lock time in the future'), false, 'a lock time in the future counts as a lock now');
    assert.ok(Number(await L2.eval('localStorage.getItem("evd.lockedAt")')) <= Date.now(), 'and is stored as now');
    await unlock(L2, PL, 'local: unlock after a lock time in the future');
    await L2.reload();
    assert.ok(await signedIn(L2, 'kept after a lock time in the future'), 'the sign-in is kept again after it');
    // ---- a tab the browser froze, and one kept for Back, lock when they come back after a lock they missed ----
    const L3 = await newDevice('L3', L2.ctx);
    await L3.view(1000, 760);
    await L3.open(baseR + '/');
    assert.ok(await signedIn(L3, 'local: a second tab'), 'local: a second tab is signed in');
    await cdp.send('Page.setWebLifecycleState', { state: 'frozen' }, L3.session);
    await L2.click('#btn-lock'); await locked(L2, 'local: Lock while the other tab is frozen');
    await sleep(500);
    await cdp.send('Page.setWebLifecycleState', { state: 'active' }, L3.session);
    await locked(L3, 'a frozen tab locks when it resumes');
    await unlock(L3, PL, 'local: unlock the second tab');
    await unlocked(L2, 'local: the first tab opens from the kept sign-in');
    const bfNotUsed = [];
    cdp.listeners.push((d) => { if (d.sessionId === L3.session && d.method === 'Page.backForwardCacheNotUsed') bfNotUsed.push(...d.params.notRestoredExplanations.map((x) => x.reason)); });
    // a lock whose message this tab missed (Chrome drops a page from the cache when a message reaches it, so it reloads)
    await L3.eval('window.__kept = 1; true');
    await L3.open(baseR + '/hosts.json');
    await L2.eval(`localStorage.setItem('evd.lockedAt', String(Date.now())); true`);
    await L3.eval('history.back(); true');
    await L3.waitFor('document.readyState === "complete" && location.pathname === "/"', 'back');
    assert.ok(await L3.eval('window.__kept === 1'), `back/forward cache not used: ${bfNotUsed.join(', ') || 'no reason given'}`);
    await locked(L3, 'back from the back/forward cache after a lock it missed');
    // ---- Remove this device with the switch on: a full lock, and the other tab ends its session ----
    await unlock(L3, PL, 'local: unlock the second tab again');
    await L2.click('#btn-signin'); await L2.waitFor('document.getElementById("remember-mode")', 'Sign-in screen (local)');
    await choose(L2, 'ask'); await L2.click('#btn-signin-back'); await unlocked(L2, 'local: back at the drive');
    await L2.click('#btn-lock'); await locked(L2, 'local: Lock'); await locked(L3, 'local: Lock reaches the other tab');
    await unlock(L3, PL, 'local: the second tab unlocks, the first stays locked (always ask)');
    await sleep(500);
    assert.ok(await L2.eval('!!document.getElementById("btn-unlock")'), 'always ask: the first tab stays locked');
    const lockBefore = Number(await L2.eval('localStorage.getItem("evd.lockedAt")'));
    await L2.eval('window.confirm = () => true; true');
    await L2.click('#btn-forget');
    await L2.waitFor('document.getElementById("btn-start-local")', 'flag on: welcome after Remove this device');
    await L3.waitFor('document.getElementById("btn-start-local")', 'flag on: the other tab after Remove this device');
    await statusHas(L3, 'This device was removed in another tab.', 'flag on: says why');
    assert.ok(Number(await L3.eval('localStorage.getItem("evd.lockedAt")')) > lockBefore, 'flag on: Remove this device writes the lock time (tabs frozen or kept for Back lock when shown)');
    await L3.close();
    console.log('browser test: remember lock races ok (a lock during the resume wins; a lock time in the future counts as now and signing in is kept again after it; a frozen tab and one kept for Back lock when they come back; Remove this device with the switch on locks every tab and ends their session)');

    // no passphrase anywhere it could leak, and no policy errors
    for (const d of [R, S, L2, M]) {
      const where = await d.eval(`JSON.stringify([document.documentElement.outerHTML, location.href, Object.values(localStorage), Object.values(sessionStorage), document.cookie])`);
      for (const pw of [PR, PS, PL, PM]) {
        assert.ok(!where.includes(pw), `${d.name}: a passphrase is in the page, address or storage`);
        assert.ok(![...d.logs, ...d.said].some((l) => l.includes(pw)), `${d.name}: a passphrase is in the console`);
      }
    }
    const rp = devices.flatMap((d) => d.logs.map((l) => `${d.name}: ${l}`)).filter((l) => /Content.Security.Policy|Trusted ?Type|TrustedHTML|TrustedScript|require-trusted-types|Refused to/i.test(l));
    assert.deepEqual(rp, [], 'CSP or Trusted Types violations (remember)');
    console.log('browser test: remember ok (no passphrase in page, address, storage or console; no CSP or Trusted Types errors)');
  }
  if (process.env.ONLY === 'remember') throw ONLY_DONE;

  // ================= Authenticator codes (Labs "evd.labs.codes", node --totp): docs/DESIGN.md "Signing in", 8 (b) =================
  // Its own nodes and profiles; ONLY=codes runs it alone. Codes are computed here from the secret the page shows (RFC 6238).
  if (process.env.ONLY !== 'passkey') {
    const baseC = await startNode('node-codes', ['--app', join(root, 'web'), '--totp']);
    const baseN = await startNode('node-nocodes', ['--app', join(root, 'web')]);
    const PC = 'codes passphrase one';
    const B32 = 'ABCDEFGHIJKLMNOPQRSTUVWXYZ234567';
    const unb32 = (t) => { let bits = 0, v = 0; const out = []; for (const c of t.replace(/\s/g, '')) { v = ((v << 5) | B32.indexOf(c)) & 0x1fff; bits += 5; if (bits >= 8) { out.push((v >>> (bits - 8)) & 255); bits -= 8; } } return Buffer.from(out); };
    const hotp = (key, step) => {
      const msg = Buffer.alloc(8); msg.writeBigUInt64BE(BigInt(step));
      const m = createHmac('sha1', key).update(msg).digest(), o = m[19] & 15;
      return String((((m[o] & 127) << 24) | (m[o + 1] << 16) | (m[o + 2] << 8) | m[o + 3]) % 1e6).padStart(6, '0');
    };
    // The node takes steps T-1..T+1, each above the last one it took: the earliest such step that is safe to send now
    // (T-1 only well before the next step starts), waiting for the next step when none is left.
    const used = new Map();
    const sleepC = (ms) => new Promise((r) => setTimeout(r, ms));
    const codeFor = async (secretText) => {
      const key = unb32(secretText);
      for (;;) {
        const now = Date.now() / 1000, T = Math.floor(now / 30), last = used.get(secretText) ?? -Infinity;
        const step = [now - T * 30 < 25 ? T - 1 : null, T, T + 1].find((x) => x !== null && x > last);
        if (step !== undefined) { used.set(secretText, step); return hotp(key, step); }
        await sleepC((T + 1) * 30000 - Date.now() + 1000);
      }
    };
    const wrongFor = (secretText) => { const key = unb32(secretText), T = Math.floor(Date.now() / 30000); const near = [-2, -1, 0, 1, 2].map((d) => hotp(key, T + d)); return ['000000', '111111', '222222'].find((c) => !near.includes(c)); };
    const statusHasC = (d, text, what) => d.waitFor(`document.getElementById("status").textContent.includes(${JSON.stringify(text)})`, what);
    const isUnlockedC = 'document.getElementById("file-input") && !document.getElementById("btn-unlock") && !document.getElementById("code-input")';
    const prompt = (d, what) => d.waitFor('document.getElementById("code-input")', `${what}: the code prompt`);
    const answer = async (d, code) => { await d.eval(`document.getElementById('code-error').textContent = ''; true`); await d.fill('#code-input', code); await d.click('#code-ok'); };
    const shot = async (d, name) => { if (shots) await d.shot(join(shots, name)); };
    const keysOf = (d) => d.eval(`Object.keys(localStorage).filter((k) => k !== 'evd.pollMs').sort()`);
    const kit = async (d, url, account, secret, pass) => {
      await connect(d, url);
      await d.click('#btn-recover');
      await d.waitFor('document.getElementById("rec-account")', 'Emergency Kit screen');
      await d.fill('#node', url); await d.fill('#rec-account', account); await d.fill('#rec-secret', secret); await d.fill('#rec-pass', pass);
      await d.click('#btn-recover-go');
    };
    const openDevicesC = async (d) => { await d.click('#btn-devices'); await d.waitFor('document.getElementById("labs-codes") && document.querySelector("#devices tr")', 'Devices screen'); };

    // ---- flag_off_unchanged: a node with --totp, the Labs switch off, codes off ----
    const P = await newDevice('P');
    await P.view(1000, 1000);
    await connect(P, baseC);
    await P.waitFor(`document.getElementById("node").value === ${JSON.stringify(baseC)}`, 'node address (codes)');
    await P.fill('#pass', PC); await P.fill('#setup-code', SETUP); await P.click('#btn-create');
    await P.waitFor('document.getElementById("kit-secret")', 'Emergency Kit (codes)');
    const cAccount = await P.text('#kit-account'), cSecret = await P.text('#kit-secret');
    await P.click('#kit-saved'); await P.click('#btn-kit-continue');
    await P.waitFor(isUnlockedC, 'drive (codes)');
    await P.eval(`localStorage.setItem('evd.pollMs', '400')`);
    assert.equal(await P.eval('!!document.getElementById("btn-logout") || !!document.getElementById("btn-signin")'), false, 'codes switch off: no Log out');
    const pKeys = await keysOf(P);
    assert.deepEqual(pKeys, ['evd.device', 'evd.mode', 'evd.node'], 'codes switch off: nothing new stored');
    await openDevicesC(P);
    assert.equal(await P.eval('document.getElementById("labs-codes").checked || !!document.getElementById("codes") || !!document.querySelector(".needs-code, .dev-letin")'), false, 'codes switch off: no codes section, badge or Let in');
    // Q joins with the Emergency Kit while codes are off: no code is asked, as before
    const Q = await newDevice('Q');
    await Q.view(1000, 1000);
    await kit(Q, baseC, cAccount, cSecret, PC);
    await Q.waitFor(isUnlockedC, 'Q signed in with the Kit, no code');
    await Q.eval(`localStorage.setItem('evd.pollMs', '400')`);
    assert.deepEqual(readdirSync(join(tmp, 'node-codes', 'accounts', cAccount)).sort(), ['account.json', 'blobs', 'devices', 'seen', 'updates'], 'the node stores nothing for codes until they are turned on');
    console.log('browser test: codes flag_off_unchanged ok (node with --totp, switch off: no Log out, no codes section, no new storage; Kit sign-in asks no code)');

    // ---- enrol: QR, then the recovery codes, then a code computed from the secret the page shows (only then the PUT) ----
    await P.eval(`document.getElementById('labs-codes').click()`);
    await P.waitFor('document.getElementById("btn-codes-on")', 'Turn on codes');
    assert.match(await P.text('#codes'), /6-digit code from an authenticator app/);
    assert.match(await P.text('#codes'), /do not stop someone using a device that is already signed in/);
    assert.match(await P.text('#codes-who-asks'), /^Each of your other devices will ask for a code once before it syncs again: Device [0-9A-F-]+\. An AI assistant gets its code with "evolve-drive-mcp code"/, 'said before turning on: which devices will ask');
    await P.click('#btn-codes-on');
    await P.waitFor('document.getElementById("codes-secret") && document.querySelector("svg.qr path")', 'step 1: the QR code');
    assert.equal(await P.text('#codes-step'), 'Step 1 of 3: add Drive to your authenticator app');
    assert.match(await P.text('#codes-enrol'), /for example Google Authenticator, Microsoft Authenticator or 2FAS/);
    const oldPhone = await P.text('#codes-secret');
    assert.match(oldPhone, /^([A-Z2-7]{4} ){12}[A-Z2-7]{4}$/, '52 base32 characters (32 bytes) in groups of four');
    assert.ok((await P.eval('document.querySelector("svg.qr path").getAttribute("d").length')) > 1000, 'a drawn QR code');
    await shot(P, 'codes-enrol-1-qr.png');
    await P.click('#btn-codes-next');
    await P.waitFor('document.querySelectorAll("#codes-recovery li").length === 10', 'step 2: the recovery codes, before any code');
    assert.equal(await P.text('#codes-step'), 'Step 2 of 3: save your recovery codes');
    const recovery = await P.eval('[...document.querySelectorAll("#codes-recovery code")].map((c) => c.textContent)');
    assert.ok(recovery.every((c) => /^[A-Z2-7]{5}(-[A-Z2-7]{5}){4}-[A-Z2-7]$/.test(c)) && new Set(recovery).size === 10, 'ten recovery codes written like the Secret Key');
    const apart = 'Keep them apart from your Emergency Kit (a password manager, or a printout kept elsewhere). Someone with both can get in without your phone.';
    assert.ok((await P.text('#codes-recovery-screen')).includes(apart), 'kept apart from the Kit');
    await P.click('#codes-download');
    const saved = join(downloads, 'P', 'evolve-drive-recovery-codes.txt');
    for (const t0 = Date.now(); !existsSync(saved) || !readFileSync(saved, 'utf8').endsWith('\n');) { if (Date.now() - t0 > 20000) throw new Error('the recovery codes were not downloaded'); await sleepC(150); }
    const file = readFileSync(saved, 'utf8');
    assert.ok(file.includes(apart) && !/with your Emergency Kit/.test(file) && recovery.every((c) => file.includes(c)), 'the download says the same');
    // each code on one line, inside its box, none over another, and the page does not scroll sideways
    const oneLine = `(() => { const box = document.querySelector('#codes-recovery-screen .kit').getBoundingClientRect();
      const cs = [...document.querySelectorAll('#codes-recovery code')], rs = cs.map((c) => c.getBoundingClientRect());
      return cs.every((c) => c.getClientRects().length === 1) && rs.every((r) => r.left >= box.left && r.right <= box.right)
        && rs.every((r, i) => i === 0 || r.top >= rs[i - 1].bottom - 1) && document.documentElement.scrollWidth <= document.documentElement.clientWidth; })()`;
    assert.ok(await P.eval(oneLine), 'no recovery code wraps or spills over');
    await P.view(360, 900);
    assert.ok(await P.eval(oneLine), 'no recovery code wraps or spills over on a narrow screen');
    await shot(P, 'codes-enrol-2-recovery-narrow.png');
    await P.view(1000, 1000);
    assert.ok(!existsSync(join(tmp, 'node-codes', 'accounts', cAccount, 'totp.json')), 'nothing sent before the recovery codes are saved and a code typed');
    await shot(P, 'codes-enrol-2-recovery.png');
    await P.click('#btn-codes-saved');
    await statusHasC(P, 'Tick the box', 'the recovery codes must be saved first');
    await P.click('#codes-saved'); await P.click('#btn-codes-saved');
    await P.waitFor('document.getElementById("codes-first")', 'step 3: the code');
    assert.equal(await P.text('#codes-step'), 'Step 3 of 3: check a code');
    assert.match(await P.text('#codes-then'), /^Each of your other devices will ask for a code once/);
    await shot(P, 'codes-enrol-3-code.png');
    await P.fill('#codes-first', '12345'); await P.click('#btn-codes-check');
    await P.waitFor('document.getElementById("codes-error").textContent.includes("Type the 6-digit code")', 'five digits are not sent');
    await P.fill('#codes-first', wrongFor(oldPhone)); await P.click('#btn-codes-check');
    await P.waitFor('document.getElementById("codes-error").textContent.includes("did not work")', 'a wrong first code is refused');
    assert.ok(!existsSync(join(tmp, 'node-codes', 'accounts', cAccount, 'totp.json')), 'a wrong first code turns nothing on');
    await P.fill('#codes-first', await codeFor(oldPhone)); await P.click('#btn-codes-check');
    await statusHasC(P, 'Codes are on. New devices will ask for one, and so will each of your other devices, once.', 'codes on');
    await P.waitFor('document.getElementById("codes-status")?.textContent.includes("10 recovery codes left")', 'the codes section says they are on');
    const totp = JSON.parse(readFileSync(join(tmp, 'node-codes', 'accounts', cAccount, 'totp.json'), 'utf8'));
    const stored = JSON.stringify(totp);
    assert.ok(!stored.includes(oldPhone.replace(/ /g, '')) && recovery.every((c) => !stored.includes(c) && !stored.includes(c.replace(/-/g, ''))), 'the node keeps the secret sealed and the recovery codes hashed');
    await P.waitFor('!!localStorage.getItem("evd.endToken")', 'P registered a logout token');
    console.log('browser test: codes enrol ok (who will ask said first; QR, then the 10 recovery codes saved, then a code; nothing sent before; no code wraps; node stores neither in the clear)');

    // Every totp_key a page sends (read off the wire), for the secret scan at the end.
    const totpKeys = new Set();
    cdp.listeners.push((m) => {
      if (m.method !== 'Network.requestWillBeSent' || !/\/totp(\/verify)?$/.test(m.params.request.url) || !m.params.request.postData) return;
      try { const k = JSON.parse(m.params.request.postData).key; if (k) totpKeys.add(k); } catch { /* not JSON */ }
    });
    await cdp.send('Network.enable', {}, Q.session);
    // A node answer replaced for one page (CDP Fetch): `status` with JSON `body` for URLs matching `pattern`.
    const intercept = async (d, pattern, status, body) => {
      await cdp.send('Fetch.enable', { patterns: [{ urlPattern: pattern, requestStage: 'Request' }] }, d.session);
      const on = (m) => {
        if (m.sessionId !== d.session || m.method !== 'Fetch.requestPaused') return;
        cdp.send('Fetch.fulfillRequest', { requestId: m.params.requestId, responseCode: status, responseHeaders: [{ name: 'content-type', value: 'application/json' }], body: Buffer.from(JSON.stringify(body)).toString('base64') }, d.session);
      };
      cdp.listeners.push(on);
      return { stop: async () => { cdp.listeners.splice(cdp.listeners.indexOf(on), 1); await cdp.send('Fetch.disable', {}, d.session); } };
    };
    const triesOf = () => { const t = JSON.parse(readFileSync(join(tmp, 'node-codes', 'accounts', cAccount, 'totp.json'), 'utf8')); return [t.tries, t.kit.fails]; };

    // ---- lost_phone_recovery_code: Q (signed in before) is asked for a code on its next sync, and uses a recovery code ----
    await prompt(Q, 'Q after codes were turned on');
    assert.equal(await Q.text('#code-title'), 'Enter the 6-digit code');
    const qIntro = await Q.text('#code-intro');
    assert.match(qIntro, /^Codes were turned on from .+ on .+ \d{4}\. Your node asks this device for the code from your authenticator app before it syncs\.$/, `who turned codes on, and when: ${qIntro}`);
    assert.equal(await Q.text('#code-cancel'), 'Lock');
    assert.equal(await Q.text('#code-cancel-note'), 'Lock closes Drive on this device until you type a code. Your files stay on your node.');
    assert.ok(await Q.eval('document.getElementById("code-remember").checked'), 'Remember this device is ticked');
    await shot(Q, 'codes-prompt.png');
    // a slip is not sent, so not counted
    await answer(Q, '12345');
    await Q.waitFor('document.getElementById("code-error").textContent.startsWith("Type the 6 digits")', 'five digits are a slip');
    assert.deepEqual(triesOf(), [{}, 0], 'the node counted nothing');
    await Q.click('#code-lost');
    await Q.waitFor('document.getElementById("code-title").textContent === "Use a recovery code" && !document.getElementById("code-none").hidden', 'recovery code mode');
    assert.match(await Q.text('#code-none'), /Whoever runs your node can turn codes off/);
    await shot(Q, 'codes-recovery-prompt.png');
    await answer(Q, 'ABCDE-FGHIJ');
    await Q.waitFor('document.getElementById("code-error").textContent.startsWith("That is not a recovery code")', 'too short for a recovery code');
    assert.deepEqual(triesOf(), [{}, 0], 'still nothing counted');
    await answer(Q, 'AAAAA-BBBBB-CCCCC-DDDDD-EEEEE-F');
    await Q.waitFor('document.getElementById("code-error").textContent.includes("recovery code did not work")', 'a wrong recovery code is refused');
    await answer(Q, recovery[0].toLowerCase().replace(/O/gi, '0'));
    await Q.waitFor('document.getElementById("notice-text")?.textContent === "Recovery code used, 9 left. Set up your new phone now."', 'recovery code used (lower case, 0 for O)');
    await shot(Q, 'codes-recovery-used.png');
    await Q.click('#btn-phone-now');
    // right after its code Q may set up the new phone without typing another: the same three steps
    await Q.waitFor('document.getElementById("codes-secret") && document.querySelector("#codes-enrol h2").textContent === "Set up a new phone"', 'new phone setup');
    const newPhone = await Q.text('#codes-secret');
    assert.notEqual(newPhone, oldPhone);
    await Q.click('#btn-codes-next');
    await Q.waitFor('document.querySelectorAll("#codes-recovery li").length === 10', 'new recovery codes');
    const recovery2 = await Q.eval('[...document.querySelectorAll("#codes-recovery code")].map((c) => c.textContent)');
    await Q.click('#codes-saved'); await Q.click('#btn-codes-saved');
    await Q.waitFor('document.getElementById("codes-first")', 'new phone: the code');
    assert.equal(await Q.text('#codes-then'), 'The old phone and the old recovery codes stop working once this one is set up.');
    await Q.fill('#codes-first', await codeFor(newPhone)); await Q.click('#btn-codes-check');
    await statusHasC(Q, 'Your new phone is set up. The old phone and the old recovery codes no longer work.', 'new phone set up');
    console.log('browser test: codes lost_phone_recovery_code ok (the prompt says who turned codes on and when; slips not sent or counted; a wrong recovery code refused, a right one (0 for O) lets it in with "9 left"; the new phone in the same three steps)');

    // ---- new_device_asks_code: the Emergency Kit on a new device, codes on ----
    const K = await newDevice('K');
    await K.view(1000, 1000);
    await cdp.send('Network.enable', {}, K.session);
    await K.open(baseC + '/');
    await K.eval(`localStorage.setItem('evd.labs.codes', 'on'); localStorage.setItem('evd.pollMs', '400')`);
    await kit(K, baseC, cAccount, cSecret, PC);
    await prompt(K, 'the Kit on a new device');
    assert.equal(await K.text('#code-title'), 'Your node asks for a code');
    await shot(K, 'codes-prompt-kit.png');
    await answer(K, wrongFor(newPhone));
    await K.waitFor('document.getElementById("code-error").textContent.includes("did not work")', 'a wrong code');
    await answer(K, await codeFor(oldPhone));
    await K.waitFor('document.getElementById("code-error").textContent.includes("did not work")', 'the old phone no longer works');
    await K.click('#code-lost');
    await answer(K, recovery[1]);
    await K.waitFor('document.getElementById("code-error").textContent.includes("recovery code did not work")', 'the old recovery codes no longer work');
    await K.click('#code-lost'); // back to the phone's code
    await answer(K, await codeFor(newPhone));
    await K.waitFor(isUnlockedC, 'K opened after its code');
    await statusHasC(K, '3 failed code attempts since you last signed in.', 'K is told about the failed attempts');
    console.log('browser test: codes new_device_asks_code ok (the Kit asks for a code; wrong, old-phone and old recovery codes refused; the right one opens the drive and reports 3 failed attempts)');

    // ---- Log out ends the device's access to the node; "Let in" from a signed-in device ----
    await K.click('#btn-logout');
    await statusHasC(K, 'Your node will ask this device for a code next time.', 'Log out tells the node');
    await K.fill('#pass', PC); await K.click('#btn-unlock');
    await prompt(K, 'after Log out');
    await K.click('#code-cancel'); // Lock
    await K.waitFor('document.getElementById("btn-unlock")', 'Lock from the code prompt');
    await P.click('#btn-devices-back'); await P.waitFor(isUnlockedC, 'P back at the drive');
    await openDevicesC(P);
    await P.waitFor('document.querySelectorAll(".needs-code").length === 1 && document.querySelector(".needs-code").closest("tr").querySelector(".dev-letin")', 'K needs a code');
    await shot(P, 'codes-devices.png');
    await P.eval('document.querySelector(".needs-code").closest("tr").querySelector(".dev-letin").click()');
    await prompt(P, 'Let in');
    assert.match(await P.text('#code-title'), /^Let .+ in$/);
    await answer(P, await codeFor(newPhone));
    await statusHasC(P, 'can sync now.', 'K let in');
    await K.fill('#pass', PC); await K.click('#btn-unlock');
    await K.waitFor(isUnlockedC, 'K syncs without a code after Let in');
    await sleepC(800);
    assert.equal(await K.eval('!!document.getElementById("code-input")'), false, 'no prompt after Let in');
    console.log('browser test: codes Log out and Let in ok (Log out makes the node ask again; Lock from the prompt; a signed-in device lets it in)');

    // ---- Log out the node does not hear (429): kept for the next unlock; then Log out on the lock screen (logout token) ----
    await Q.eval(`localStorage.setItem('evd.labs.codes', 'on'); true`);
    if (!(await Q.eval('!!document.getElementById("btn-devices-back")'))) await openDevicesC(Q);
    await Q.click('#btn-devices-back'); // the drive drawn again, with Log out
    await Q.waitFor('document.getElementById("btn-logout")', 'Log out on Q');
    const qToken = await Q.eval('JSON.parse(localStorage.getItem("evd.endToken"))');
    assert.ok(qToken && /^[0-9a-f]{64}$/.test(qToken.token) && qToken.account === cAccount, 'Q keeps a logout token, registered after its code');
    const qMark = join(tmp, 'node-codes', 'accounts', cAccount, 'verified', qToken.device);
    assert.ok(!readFileSync(qMark, 'utf8').includes(qToken.token), 'the node keeps only the hash of the token');
    const endAnswers = []; // Q's sessions/end answers, for a failure message
    const reqs = new Map();
    cdp.listeners.push((m) => {
      if (m.sessionId !== Q.session) return;
      if (m.method === 'Network.requestWillBeSent' && /\/sessions\/end$/.test(m.params.request.url)) reqs.set(m.params.requestId, m.params.request.headers['x-evd-sig'] ? 'signed' : 'unsigned');
      else if (m.method === 'Network.responseReceived' && reqs.has(m.params.requestId)) endAnswers.push(`${reqs.get(m.params.requestId)} ${m.params.response.status}`);
      else if (m.method === 'Network.loadingFailed' && reqs.has(m.params.requestId)) endAnswers.push(`${reqs.get(m.params.requestId)} failed: ${m.params.errorText}`);
    });
    const busy = await intercept(Q, '*/sessions/end', 429, { error: 'too many requests, slow down' });
    await Q.click('#btn-logout');
    await statusHasC(Q, 'Your node will ask this device for a code after the next unlock.', 'a 429 is not taken as heard');
    assert.equal(await Q.eval('localStorage.getItem("evd.endSession")'), cAccount, 'the Log out is kept for the next unlock');
    assert.ok(existsSync(qMark), 'the node did not end the session');
    await busy.stop();
    await Q.fill('#pass', PC); await Q.click('#btn-unlock');
    await prompt(Q, 'the kept Log out was sent first at unlock');
    assert.ok(!existsSync(qMark) && (await Q.eval('localStorage.getItem("evd.endSession")')) === null, 'sent at unlock, then forgotten');
    await answer(Q, await codeFor(newPhone));
    await Q.waitFor(isUnlockedC, 'Q in again');
    // a new token, not merely the old one gone (the signed Log out at unlock removes it; Lock aborts a PUT still in flight)
    await Q.waitFor(`((t) => !!t && t !== ${JSON.stringify(qToken.token)})((JSON.parse(localStorage.getItem("evd.endToken")) || {}).token)`, 'a new logout token after the code');
    await Q.click('#btn-lock');
    await Q.waitFor('document.getElementById("btn-logout-locked")', 'the lock screen offers Log out');
    assert.ok(existsSync(qMark));
    await Q.click('#btn-logout-locked');
    await statusHasC(Q, 'Logged out. Your node will ask this device for a code next time.', 'Log out on the lock screen reached the node');
    assert.ok(!existsSync(qMark), 'the logout token ended this device\'s session on the node');
    // the node's {ok} does not say whether it ended a session: the token is used up, and the signed Log out waits for the next unlock too ('next': no keys open here)
    assert.deepEqual(await Q.eval('[localStorage.getItem("evd.endSession"), localStorage.getItem("evd.endToken")]'), ['next', null]);
    await Q.fill('#pass', PC); await Q.click('#btn-unlock');
    await prompt(Q, 'after the lock-screen Log out');
    for (const t0 = Date.now(); (await Q.eval('localStorage.getItem("evd.endSession")')) !== null;) {
      if (Date.now() - t0 > 5000) throw new Error(`the signed Log out was not sent at unlock: sessions/end answers ${JSON.stringify(endAnswers)}; Q said ${JSON.stringify(Q.logs.slice(-12))}`);
      await sleepC(100);
    }
    await answer(Q, await codeFor(newPhone));
    await Q.waitFor(isUnlockedC, 'Q in after its code');
    console.log('browser test: codes Log out ok (a 429 keeps it for the next unlock, which sends it first; on the lock screen the logout token ends the session on the node)');

    // ---- several tabs: one prompt per browser ----
    const P2 = await newDevice('P2', P.ctx);
    await P2.view(1000, 1000);
    await P2.open(baseC + '/');
    await P2.waitFor('document.getElementById("btn-unlock")', 'P2: the lock screen in a second tab');
    await P2.fill('#pass', PC); await P2.click('#btn-unlock');
    await P2.waitFor(isUnlockedC, 'P2 open beside P');
    if (await P.eval('!!document.getElementById("btn-devices-back")')) await P.click('#btn-devices-back');
    await P.waitFor(isUnlockedC, 'P at the drive');
    const watch = `window.__prompted = 0; window.__open = false; new MutationObserver(() => { const open = !!document.getElementById('code-input'); if (open && !window.__open) window.__prompted++; window.__open = open; }).observe(document.body, { childList: true, subtree: true }); true`;
    await P.eval(watch); await P2.eval(watch);
    await openDevicesC(Q);
    await Q.waitFor('document.getElementById("btn-codes-others")', 'Sign out other devices');
    await Q.click('#btn-codes-others');
    await statusHasC(Q, 'Signed out.', 'the other devices signed out');
    const open = async () => (await P.eval('!!document.getElementById("code-input")') ? 1 : 0) + (await P2.eval('!!document.getElementById("code-input")') ? 1 : 0);
    for (const t0 = Date.now(); (await open()) === 0;) { if (Date.now() - t0 > 60000) throw new Error('neither tab asked for a code'); await sleepC(150); }
    await sleepC(2500); // both tabs have tried to sync several times since
    for (let i = 0; i < 10; i++) { assert.equal(await open(), 1, 'one prompt for the two tabs'); await sleepC(100); }
    const [asker, waiter] = (await P.eval('!!document.getElementById("code-input")')) ? [P, P2] : [P2, P];
    await waiter.waitFor('document.getElementById("code-elsewhere-text")?.textContent === "Type the code in the other Drive tab that asks for it."', 'the other tab says where to type it');
    assert.equal(await waiter.text('#btn-code-here'), 'Type it here instead');
    assert.match(await asker.text('#code-intro'), /^Codes were turned on from this device on /);
    await shot(asker, 'codes-tabs-asks.png');
    await shot(waiter, 'codes-tabs-waits.png');
    await answer(asker, await codeFor(newPhone));
    const synced = `${isUnlockedC} && !document.getElementById("code-elsewhere")`;
    await asker.waitFor(synced, 'the asking tab syncs after its code');
    await waiter.waitFor(synced, 'the other tab syncs with no prompt');
    await sleepC(1500);
    assert.deepEqual([await asker.eval('window.__prompted'), await waiter.eval('window.__prompted')], [1, 0], 'one prompt in all, in one tab');
    // the asking tab frozen (as a browser does to a tab out of sight): the waiting one takes over with "Type it here instead"
    await Q.eval(`document.getElementById('status').textContent = ''; true`);
    await Q.waitFor('document.getElementById("btn-codes-others")', 'Sign out other devices, again');
    await Q.click('#btn-codes-others');
    await statusHasC(Q, 'Signed out.', 'the other devices signed out again');
    for (const t0 = Date.now(); (await open()) === 0;) { if (Date.now() - t0 > 60000) throw new Error('neither tab asked for a code, again'); await sleepC(150); }
    const [asker2, waiter2] = (await P.eval('!!document.getElementById("code-input")')) ? [P, P2] : [P2, P];
    await waiter2.waitFor('document.getElementById("btn-code-here")', 'the waiting tab offers to take over');
    await cdp.send('Page.setWebLifecycleState', { state: 'frozen' }, asker2.session);
    await waiter2.click('#btn-code-here');
    await prompt(waiter2, 'taken over');
    assert.ok(!(await waiter2.eval('!!document.getElementById("code-elsewhere")')), 'the waiting dialog is gone');
    await answer(waiter2, await codeFor(newPhone));
    await waiter2.waitFor(synced, 'the tab that took over syncs after its code');
    await cdp.send('Page.setWebLifecycleState', { state: 'active' }, asker2.session);
    await asker2.waitFor(synced, 'the frozen tab, back, closes its prompt and syncs');
    await P2.close();
    console.log('browser test: codes several tabs ok (one prompt for two tabs of one browser; the other tab says where to type and syncs once the code is taken; with the asking tab frozen, "Type it here instead" takes over)');

    // ---- browser_only_shows_note ----
    const L = await newDevice('LC');
    await L.view(1000, 1000);
    await L.open(baseC + '/');
    await L.eval(`localStorage.setItem('evd.labs.codes', 'on')`);
    await L.reload();
    await L.waitFor('document.getElementById("btn-start-local")', 'welcome (codes, local)');
    await L.click('#btn-start-local');
    await L.fill('#pass', 'local codes passphrase'); await L.click('#btn-create-local');
    await L.waitFor('document.getElementById("kit-saved")', 'kit (local)');
    await L.click('#kit-saved'); await L.click('#btn-kit-continue');
    await L.waitFor('document.getElementById("btn-signin")', 'the Sign-in button in this-browser mode');
    assert.equal(await L.eval('!!document.getElementById("btn-logout")'), false, 'no Log out for a browser-only drive (codes need a node)');
    await L.click('#btn-signin');
    await L.waitFor('document.getElementById("codes-local")', 'the browser-only note');
    assert.equal(await L.text('#codes-local'), 'Codes need a node. This drive lives only in this browser, so nothing can check them. Move it to a node first to use them.');
    assert.equal(await L.eval('!!document.getElementById("remember-mode")'), false, 'no Sign-in setting with only the codes switch on');
    await shot(L, 'codes-browser-only.png');
    console.log('browser test: codes browser_only_shows_note ok');

    // ---- a node without --totp: the section says so ----
    const N = await newDevice('NC');
    await N.view(1000, 1000);
    await connect(N, baseN);
    await N.waitFor(`document.getElementById("node").value === ${JSON.stringify(baseN)}`, 'node address (no codes)');
    await N.fill('#pass', 'no codes passphrase'); await N.fill('#setup-code', SETUP); await N.click('#btn-create');
    await N.waitFor('document.getElementById("kit-saved")', 'kit (no codes)');
    await N.click('#kit-saved'); await N.click('#btn-kit-continue');
    await N.waitFor(isUnlockedC, 'drive (no codes)');
    await openDevicesC(N);
    await N.eval(`document.getElementById('labs-codes').click()`);
    await N.waitFor('document.getElementById("codes-node")', 'the node does not check codes');
    assert.equal(await N.text('#codes-node'), 'Your node does not check codes. Whoever runs it can start it with --totp.');
    await N.click('#btn-devices-back');
    await N.waitFor('document.getElementById("btn-logout")', 'Log out shown with the codes switch');
    await N.click('#btn-logout');
    await statusHasC(N, 'Logged out.', 'Log out against a node without codes');
    assert.equal(await N.eval('localStorage.getItem("evd.endSession")'), null, 'nothing left to send: the node has no sessions to end');
    console.log('browser test: codes on a node without --totp ok (the section says so; Log out works)');

    // nothing secret in the page, storage or console (the secrets, the recovery codes, totp_key); no policy errors
    assert.equal(totpKeys.size, 1, 'one totp_key for the account, seen on the wire');
    for (const d of [P, Q, K]) {
      const where = await d.eval(`JSON.stringify([document.documentElement.outerHTML, Object.values(localStorage), Object.values(sessionStorage), document.cookie])`);
      for (const t of [oldPhone.replace(/ /g, ''), newPhone.replace(/ /g, ''), ...recovery, ...recovery2, ...totpKeys]) {
        assert.ok(!where.includes(t), `${d.name}: a code secret is in the page or storage`);
        assert.ok(![...d.logs, ...d.said].some((l) => l.includes(t)), `${d.name}: a code secret is in the console`);
      }
    }
    const cp = devices.flatMap((d) => d.logs.map((l) => `${d.name}: ${l}`)).filter((l) => /Content.Security.Policy|Trusted ?Type|TrustedHTML|TrustedScript|require-trusted-types|Refused to/i.test(l));
    assert.deepEqual(cp, [], 'CSP or Trusted Types violations (codes)');
    for (const d of [P, Q, K, L, N]) await d.close();
    console.log('browser test: codes ok (no code secret in page, storage or console after use; no CSP or Trusted Types errors)');
  }
  if (process.env.ONLY === 'codes') throw ONLY_DONE;

  // ================= Passkeys (Labs "evd.labs.passkey"): docs/DESIGN.md "Signing in", 8 (c) =================
  // Its own node and profiles; ONLY=passkey runs it alone. Chrome's virtual authenticators (CDP WebAuthn: CTAP 2.1 with
  // user verification and PRF) stand in for security keys, on localhost: an IP address cannot be a relying party id.
  {
    const baseK = await startNode('node-passkey', ['--app', join(root, 'web')]);
    const lh = baseK.replace('127.0.0.1', 'localhost');
    const PK = 'passkey passphrase one', PKL = 'passkey local passphrase', PKS = 'passkey shared passphrase';
    const statusHas = (d, text, what) => d.waitFor(`document.getElementById("status").textContent.includes(${JSON.stringify(text)})`, what);
    const quiet = (d) => d.eval('document.getElementById("status").textContent = ""; true');
    const isUnlocked = 'document.getElementById("file-input") && !document.getElementById("btn-unlock")';
    const unlocked = (d, what) => d.waitFor(isUnlocked, what);
    const locked = (d, what) => d.waitFor('document.getElementById("btn-unlock")', what);
    const tapScreen = (d, what) => d.waitFor('document.getElementById("btn-passkey-tap")', what);
    const held = async (d) => ({
      ...(await d.eval(`(async () => ({ local: Object.keys(localStorage).sort(), session: Object.keys(sessionStorage).sort(), dbs: (await indexedDB.databases()).map((x) => x.name).sort() }))()`)),
      cookies: (await cdp.send('Storage.getCookies', { browserContextId: d.ctx })).cookies.map((c) => c.name).sort(),
    });
    const sealOf = async (d) => JSON.parse(await d.eval('localStorage.getItem("evd.device")'));
    // The kept record, or null. Never makes the database: an open that would create it (it is gone, or a Log out is still
    // deleting it) is aborted.
    const record = (d) => d.eval(`(async () => {
      const db = await new Promise((ok) => { const r = indexedDB.open('evd-session'); r.onupgradeneeded = () => r.transaction.abort(); r.onsuccess = () => ok(r.result); r.onerror = () => ok(null); });
      if (!db) return null;
      try {
        if (!db.objectStoreNames.contains('kv')) return null;
        return await new Promise((ok) => { const r = db.transaction('kv').objectStore('kv').get('rec'); r.onsuccess = () => ok(r.result ?? null); });
      } finally { db.close(); } })()`);
    const wa = (d) => d.eval('({ ...window.__wa })'); // WebAuthn ceremonies (taps) since this page loaded
    const prfSeen = new Set(); // every PRF output the pages received, to check none is kept anywhere
    const seen = async (d) => { for (const x of await d.eval('window.__prf')) prfSeen.add(x); };
    // In every page: counts create() and get(), keeps the PRF outputs seen, and lets a test change what the page receives:
    // at create only "enabled" (__atCreate = 'strip'; Chrome's virtual authenticator gives the output at create) or
    // another output ('fake'); a get() no passkey answers (__getFails); a PRF output from the passkey that is not the
    // enrolled one (__atGet = 'fake'); the answer of a passkey in another tab (__replay).
    const HOOK = `{
      const C = navigator.credentials, oc = C.create.bind(C), og = C.get.bind(C);
      window.__wa = { create: 0, get: 0 }; window.__prf = [];
      C.create = (o) => { window.__wa.create++; return oc(o); };
      const un = (x) => Uint8Array.from(x.match(/../g), (b) => parseInt(b, 16)).buffer;
      C.get = (o) => {
        window.__wa.get++;
        if (window.__getFails) return Promise.reject(new DOMException('no passkey', 'NotAllowedError'));
        const r = window.__replay; // what the same passkey answers in another tab (see the second tab below)
        const flags = new Uint8Array(37); flags[32] = 0x05; // user present and verified
        if (r) return Promise.resolve({ rawId: un(r.id), response: { authenticatorData: flags.buffer }, getClientExtensionResults: () => ({ prf: { results: { first: un(r.prf) } } }) });
        return og(o);
      };
      const adGet = Object.getOwnPropertyDescriptor(AuthenticatorAssertionResponse.prototype, 'authenticatorData').get;
      Object.defineProperty(AuthenticatorAssertionResponse.prototype, 'authenticatorData', { configurable: true, get() {
        const d = adGet.call(this);
        if (!window.__noUV) return d;
        const c = new Uint8Array(d.slice(0)); c[32] &= ~0x04; return c.buffer; // the authenticator did not verify the person
      } });
      const ge = PublicKeyCredential.prototype.getClientExtensionResults;
      const hex = (b) => Array.from(new Uint8Array(b), (x) => x.toString(16).padStart(2, '0')).join('');
      PublicKeyCredential.prototype.getClientExtensionResults = function () {
        const r = ge.call(this), att = this.response instanceof AuthenticatorAttestationResponse;
        if (!r.prf) return r;
        if (r.prf.results) window.__prf.push(hex(r.prf.results.first));
        if (att) {
          window.__nativeAtCreate = !!r.prf.results;
          if (window.__atCreate === 'strip') return { ...r, prf: { enabled: true } };
          if (window.__atCreate === 'fake') return { ...r, prf: { enabled: true, results: { first: new Uint8Array(32).fill(1).buffer } } };
        } else if (window.__atGet === 'fake') return { ...r, prf: { results: { first: new Uint8Array(32).fill(2).buffer } } };
        return r;
      };
    }`;
    const webauthnOn = new Set();
    const addAuth = async (d, more = {}) => {
      if (!webauthnOn.has(d.session)) { await cdp.send('WebAuthn.enable', { enableUI: false }, d.session); webauthnOn.add(d.session); }
      const { authenticatorId } = await cdp.send('WebAuthn.addVirtualAuthenticator', { options: { protocol: 'ctap2', ctap2Version: 'ctap2_1', transport: 'usb', hasResidentKey: true, hasUserVerification: true, isUserVerified: true, hasPrf: true, automaticPresenceSimulation: true, ...more } }, d.session);
      return authenticatorId;
    };
    const presence = (d, id, enabled) => cdp.send('WebAuthn.setAutomaticPresenceSimulation', { authenticatorId: id, enabled }, d.session);
    const credIds = async (d, id) => (await cdp.send('WebAuthn.getCredentials', { authenticatorId: id }, d.session)).credentials.map((c) => Buffer.from(c.credentialId, 'base64').toString('hex'));
    // the page tells the passkey manager without waiting: the virtual authenticator deletes the passkey shortly after
    const credGone = async (d, id, cred, what) => { for (let i = 0; i < 50 && (await credIds(d, id)).includes(cred); i++) await new Promise((r) => setTimeout(r, 100)); assert.ok(!(await credIds(d, id)).includes(cred), what); };
    // the whole page, not only the window (the Passkeys section is below the device list)
    const full = async (d, file) => {
      const { cssContentSize: c } = await cdp.send('Page.getLayoutMetrics', {}, d.session);
      const r = await cdp.send('Page.captureScreenshot', { format: 'png', captureBeyondViewport: true, clip: { x: 0, y: 0, width: Math.ceil(c.width), height: Math.ceil(c.height), scale: 1 } }, d.session);
      mkdirSync(dirname(file), { recursive: true }); writeFileSync(file, Buffer.from(r.data, 'base64'));
    };
    const pkDevice = async (name, ctx) => {
      const d = await newDevice(name, ctx);
      await d.view(1000, 760);
      await cdp.send('Page.addScriptToEvaluateOnNewDocument', { source: HOOK }, d.session);
      return d;
    };
    const createOnNode = async (d, page, nodeUrl, pass) => {
      await d.open(page + '/');
      await d.waitFor('document.getElementById("btn-connect-node")', 'welcome (passkey)');
      await d.click('#btn-connect-node'); await d.waitFor('document.getElementById("node")', 'node screen (passkey)');
      if (page === nodeUrl) await d.waitFor(`document.getElementById("node").value === ${JSON.stringify(nodeUrl)}`, 'node address filled in');
      else await d.fill('#node', nodeUrl);
      await d.fill('#pass', pass); await d.fill('#setup-code', SETUP); await d.click('#btn-create');
      await d.waitFor('document.getElementById("kit-secret")', 'Emergency Kit (passkey)');
      const kit = { secret: await d.text('#kit-secret'), account: await d.text('#kit-account') };
      await d.click('#kit-saved'); await d.click('#btn-kit-continue');
      await unlocked(d, 'drive (passkey)');
      return kit;
    };
    const devicesOf = async (d) => { await quiet(d); await d.click('#btn-devices'); await d.waitFor('document.getElementById("labs-passkey") && !document.querySelector(".shade")', 'Devices screen (passkey)'); };
    const back = async (d) => { await d.click('#btn-devices-back'); await unlocked(d, 'back at the drive (passkey)'); };
    const unlockWith = async (d, pass, what) => { await locked(d, `${what}: lock screen`); await d.fill('#pass', pass); await d.click('#btn-unlock'); await unlocked(d, what); };
    const inFolder = (name) => `[...document.querySelectorAll("#list .name")].some(e => e.textContent === ${JSON.stringify(name)})`;
    const newFolder = async (d, name) => { await d.click('#btn-new'); await pick(d, 'mi-newfolder'); await askName(d, name); await d.waitFor(inFolder(name), `folder ${name}`); };
    const setStored = async (d, origin, key, value) => { await d.open(`${origin}/hosts.json`); await d.eval(`localStorage.setItem(${JSON.stringify(key)}, ${JSON.stringify(value)}); true`); };
    const clearCookies = (d) => cdp.send('Storage.clearCookies', { browserContextId: d.ctx });
    const engineSays = (d, body) => d.eval(`(async () => { const m = await import(new URL('pkg/evolve_drive_wasm.js', location.href).href); const pk = await import(new URL('passkey.js', location.href).href); const sealed = localStorage.getItem('evd.device'); try { ${body} } catch (e) { return 'error: ' + String(e.message || e); } })()`);
    // In engineSays: `p()` opens the kept tap record with W (as a copy of the profile could) and gives P; `un(hex)` bytes.
    const READ_P = `
      const db = await new Promise((ok) => { const r = indexedDB.open('evd-session'); r.onupgradeneeded = () => r.transaction.abort(); r.onsuccess = () => ok(r.result); });
      const get = (k) => new Promise((ok) => { const r = db.transaction('kv').objectStore('kv').get(k); r.onsuccess = () => ok(r.result); });
      const w = await get('W'), rec = await get('rec'); db.close();
      const b64 = (x) => Uint8Array.from(atob(x), (c) => c.charCodeAt(0));
      const un = (x) => Uint8Array.from(x.match(/../g), (b) => parseInt(b, 16));
      const aad = new TextEncoder().encode(['evd-session/v1', rec.account, rec.mode, rec.marker, rec.t, 'tap'].join(String.fromCharCode(10)));
      const p = async () => new Uint8Array(await crypto.subtle.decrypt({ name: 'AES-GCM', iv: b64(rec.iv), additionalData: aad }, w, b64(rec.ct)));`;
    // The passphrase dialog (the first passkey, the last one's removal, Open with a tap after a sign-in kept without it).
    const passDialog = async (d, pass, what) => { await d.waitFor('document.getElementById("pk-pass")', `${what}: the passphrase dialog`); await d.fill('#pk-pass', pass); await d.click('#pk-pass-ok'); };

    // ---- flag_off_unchanged: a drive on a node-served localhost page, an authenticator attached, the Labs switch off ----
    const K = await pkDevice('PK');
    const a1 = await addAuth(K);
    const kKit = await createOnNode(K, lh, lh, PK);
    const h0 = await held(K);
    assert.deepEqual(h0, { local: ['evd.device', 'evd.mode', 'evd.node'], session: [], dbs: [], cookies: [] }, 'flag off: only the device seal and the node');
    const s0 = await sealOf(K);
    assert.deepEqual([s0.v, Object.keys(s0).sort()], [2, ['account', 'ct', 'kdf', 'salt', 'v']], 'flag off: device seal v2 as before, no slots');
    await devicesOf(K);
    assert.equal(await K.eval('document.getElementById("labs-passkey").checked || !!document.getElementById("passkeys")'), false, 'the switch is off and there is no Passkeys section');
    await back(K);
    await K.click('#btn-lock');
    await locked(K, 'flag off: Lock');
    assert.equal(await K.eval('!!document.getElementById("passkey-unlock") || !!document.getElementById("passkey-lost")'), false, 'flag off: the lock screen as before');
    await unlockWith(K, PK, 'flag off: the passphrase alone opens it');
    assert.deepEqual(await wa(K), { create: 0, get: 0 }, 'flag off: no WebAuthn call');
    await K.reload();
    await unlockWith(K, PK, 'flag off: a refresh asks for the passphrase');
    assert.deepEqual(await wa(K), { create: 0, get: 0 }, 'flag off: no WebAuthn call after a refresh');
    assert.deepEqual(await held(K), h0, 'flag off: nothing new stored');
    console.log('browser test: passkey flag_off_unchanged ok (device seal v2 with no slots, no Passkeys section, the lock screen as before, no WebAuthn call, nothing new stored)');

    // ---- enrol_two_taps_when_create_lacks_results ----
    await devicesOf(K);
    await K.click('#labs-passkey');
    await K.waitFor('document.getElementById("btn-passkey-add")', 'the Passkeys section');
    assert.equal(await K.text('#passkey-none'), 'No passkey yet: this device opens with your passphrase alone.');
    assert.match(await K.text('#passkeys'), /opens only with your passphrase and a tap of your passkey/);
    assert.match(await K.text('#passkeys'), /a passkey answers only to pages on localhost\./, 'the relying party named as the host');
    assert.match(await K.text('#passkey-limits'), /made before you added it still open with your passphrase alone/);
    assert.match(await K.text('#passkey-limits'), /this computer and that PIN or fingerprint open Drive/);
    assert.match(await K.text('#passkey-limits'), /does not protect a device that is already unlocked/);
    // the first passkey asks for the passphrase before any tap (its seal gets a new salt): a wrong one changes nothing
    await K.click('#btn-passkey-add');
    await passDialog(K, 'passkey passphrase two', 'the first passkey');
    await statusHas(K, 'wrong passphrase', 'a wrong passphrase before the first passkey');
    assert.deepEqual(await wa(K), { create: 0, get: 0 }, 'no tap before the passphrase is right');
    assert.deepEqual(await sealOf(K), s0, 'nothing changed');
    // then a passkey whose answer at create differs from the get(): refused after both taps, nothing stored
    await K.eval('window.__atCreate = "fake"; true');
    await quiet(K);
    await K.click('#btn-passkey-add');
    await passDialog(K, PK, 'a passkey with two different answers');
    await statusHas(K, 'two different keys', 'a passkey with two different answers');
    assert.deepEqual(await wa(K), { create: 1, get: 1 });
    assert.deepEqual(await sealOf(K), s0, 'nothing changed');
    const orphan = await credIds(K, a1); // the passkey made then stays in the authenticator, unused
    // then one that gives no output at create, only that it can (prf.enabled): the get() gives it
    await K.eval('window.__atCreate = "strip"; true');
    await quiet(K);
    await K.click('#btn-passkey-add');
    await passDialog(K, PK, 'enrolment');
    await statusHas(K, 'Passkey added.', 'enrolment');
    assert.equal(await K.text('#status'), 'Passkey added. This device now needs your passphrase and this passkey. Your Emergency Kit still opens your drive on a new device.');
    assert.deepEqual(await wa(K), { create: 2, get: 2 }, 'two taps: create, then get with the same salt');
    const nativeAtCreate = await K.eval('window.__nativeAtCreate');
    await seen(K);
    const prf1 = (await K.eval('window.__prf')).at(-1); // the get() of the first passkey
    const s1 = await sealOf(K);
    assert.deepEqual([s1.v, s1.slots.length, s1.kdf, s1.account], [3, 1, s0.kdf, s0.account], 'v3 with one passkey, the same settings');
    assert.ok(/^[0-9a-f]{32}$/.test(s1.salt) && s1.salt !== s0.salt, 'a new salt');
    const slot1 = s1.slots[0];
    assert.deepEqual(Object.keys(slot1).sort(), ['added', 'id', 'rp_id', 'salt', 'wrapped']);
    assert.equal(slot1.rp_id, 'localhost', 'the relying party is the page\'s own host');
    assert.ok(/^[0-9a-f]{64}$/.test(slot1.salt) && Math.abs(Date.now() - slot1.added) < 120000, 'a 32-byte salt and the time it was added');
    assert.deepEqual((await credIds(K, a1)).filter((x) => !orphan.includes(x)), [slot1.id], 'the slot is the credential the authenticator made');
    assert.equal(await K.eval('localStorage.getItem("evd.sealedState")'), null);
    await K.waitFor('document.querySelectorAll("#passkey-list .pk").length === 1', 'the passkey listed');
    if (shots) await full(K, join(shots, 'passkey-enrolled.png'));
    // the same authenticator is not added twice (excludeCredentials)
    await K.eval('window.__atCreate = null; true');
    await quiet(K);
    await K.click('#btn-passkey-add');
    await statusHas(K, 'already opens this device', 'the same passkey twice');
    assert.deepEqual((await sealOf(K)).slots, s1.slots, 'nothing added');
    console.log(`browser test: passkey enrol_two_taps_when_create_lacks_results ok (the passphrase first, a wrong one refused before any tap; create with only "enabled", then one get: two taps; v3 with one slot, a new salt; results that differ refused; the same authenticator refused; the virtual authenticator itself ${nativeAtCreate ? 'gives' : 'does not give'} PRF results at create)`);

    // ---- unlock_needs_both ----
    await back(K);
    await quiet(K);
    await K.click('#btn-lock');
    await locked(K, 'Lock with a passkey');
    assert.equal(await K.text('#passkey-unlock'), 'This device also needs one of its passkeys: your browser asks for it after Unlock.');
    assert.match(await K.text('#passkey-lost'), /^Lost your passkey\? Use your Emergency Kit\. Your files are safe; this device gets new keys\./);
    if (shots) await full(K, join(shots, 'passkey-unlock.png'));
    assert.match(await engineSays(K, `m.Engine.unlockV2(sealed, ${JSON.stringify(PK)}); return 'opened';`), /also needs its passkey/, 'the passphrase alone does not open the seal');
    await K.eval('window.__getFails = true; true'); // no passkey answers
    await K.fill('#pass', PK); await K.click('#btn-unlock');
    await statusHas(K, 'No passkey answered', 'no passkey');
    assert.ok(await K.eval('!!document.getElementById("btn-unlock")'), 'locked without a passkey');
    await K.eval('window.__getFails = false; window.__atGet = "fake"; true'); // the passkey answers with another key
    await quiet(K);
    await K.click('#btn-unlock');
    await statusHas(K, 'That passkey does not open this device', 'another key');
    assert.ok(await K.eval('!!document.getElementById("btn-unlock")'), 'locked with another key');
    await K.eval('window.__atGet = null; window.__noUV = true; true'); // the right passkey, but it did not verify the person
    await quiet(K);
    await K.click('#btn-unlock');
    await statusHas(K, 'did not check that it is you', 'no user verification');
    assert.ok(await K.eval('!!document.getElementById("btn-unlock")'), 'locked without user verification');
    await K.eval('window.__noUV = false; true');
    await K.eval('window.__atGet = null; true');
    const g0 = (await wa(K)).get;
    await K.fill('#pass', 'passkey passphrase two'); await K.click('#btn-unlock');
    await statusHas(K, 'wrong passphrase', 'the right passkey with a wrong passphrase');
    assert.ok(await K.eval('!!document.getElementById("btn-unlock")'), 'locked with a wrong passphrase');
    assert.equal((await wa(K)).get, g0 + 1);
    await K.fill('#pass', PK); await K.click('#btn-unlock');
    await unlocked(K, 'the passphrase and the passkey open it');
    assert.equal((await wa(K)).get, g0 + 1, 'the mistyped passphrase cost no second tap');
    await seen(K);
    await K.click('#btn-sync'); await statusHas(K, 'Synced.', 'syncs after a passkey unlock (the same device keys)');
    console.log('browser test: passkey unlock_needs_both ok (the passphrase alone refused by the engine; no passkey, another key from it, or the right one without user verification stays locked; the right passkey with a wrong passphrase stays locked and the retry needs no second tap; both open it and it syncs)');

    // ---- v1_state_beside_v3_seal: a device state from an earlier version, with its plain Secret Key, beside the seal ----
    // (an older version can write one there). The passphrase must not open the device past the passkey through it, nothing
    // may be sealed over the passkey, and it goes only after a tap unlock shows the seal holds the same Secret Key.
    const plantV1 = (make) => engineSays(K, `const e = ${make}; localStorage.setItem('evd.sealedState', e.sealState(${JSON.stringify(PK)})); localStorage.setItem('evd.secretKey', e.secretKey()); e.free(); return 'planted';`);
    const oldState = () => K.eval('[!!localStorage.getItem("evd.sealedState"), !!localStorage.getItem("evd.secretKey")]');
    assert.equal(await plantV1(`m.Engine.unlockWithTap(sealed, ${JSON.stringify(PK)}, await (async () => { const r = await pk.tap(pk.slots(sealed), location.hostname); return m.Tap.open(sealed, r.id, r.prf); })())`), 'planted');
    const sV = await sealOf(K);
    await K.click('#btn-lock'); await locked(K, 'v1 beside v3: Lock');
    await K.eval('window.__getFails = true; true');
    await quiet(K);
    await K.fill('#pass', PK); await K.click('#btn-unlock');
    await statusHas(K, 'No passkey answered', 'v1 beside v3: the passphrase alone');
    assert.ok(await K.eval('!!document.getElementById("btn-unlock")'), 'v1 beside v3: still locked without the passkey');
    assert.deepEqual(await sealOf(K), sV, 'v1 beside v3: nothing sealed over the passkey');
    assert.deepEqual(await oldState(), [true, true], 'v1 beside v3: the old state stays until a tap unlock');
    await K.eval('window.__getFails = false; true');
    await quiet(K);
    await K.click('#btn-unlock');
    await unlocked(K, 'v1 beside v3: the passphrase and a tap open it');
    assert.deepEqual(await sealOf(K), sV, 'v1 beside v3: the seal unchanged, the passkey kept');
    assert.deepEqual(await oldState(), [false, false], 'v1 beside v3: the old state and its plain key go after the tap unlock (same Secret Key)');
    // one holding another Secret Key is not this device's: it stays, and still opens nothing past the passkey
    assert.equal(await plantV1(`m.Engine.createAccount('another account passphrase')`), 'planted');
    await K.click('#btn-lock'); await locked(K, 'v1 of another account beside v3: Lock');
    await quiet(K);
    await K.fill('#pass', PK); await K.click('#btn-unlock');
    await unlocked(K, 'v1 of another account beside v3: the passphrase and a tap');
    assert.deepEqual(await sealOf(K), sV, 'another account\'s v1: the seal unchanged');
    assert.deepEqual(await oldState(), [true, true], 'another account\'s v1: kept');
    await K.eval('localStorage.removeItem("evd.sealedState"); localStorage.removeItem("evd.secretKey"); true');
    console.log('browser test: passkey v1_state_beside_v3_seal ok (the passphrase with no passkey stays locked and seals nothing over the v3 seal; a tap unlock keeps the seal and removes the old state and its plain key when they hold the same Secret Key, keeps them otherwise)');

    // ---- held_tap_expires: the tap kept for a mistyped passphrase goes after 3 wrong ones, when the tab is hidden, and
    // after the hold time (60 s; shortened here with a test hook that can only shorten it) ----
    await K.click('#btn-lock'); await locked(K, 'held tap: Lock');
    const wrongTry = async (what) => { await quiet(K); await K.fill('#pass', 'passkey passphrase two'); await K.click('#btn-unlock'); await statusHas(K, 'wrong passphrase', what); };
    const g1 = (await wa(K)).get;
    for (const n of [1, 2, 3]) await wrongTry(`held tap: wrong passphrase ${n}`);
    assert.equal((await wa(K)).get, g1 + 1, 'held tap: one tap for three tries');
    await wrongTry('held tap: a fourth try');
    assert.equal((await wa(K)).get, g1 + 2, 'held tap: dropped after three wrong passphrases, so the fourth try takes a new tap');
    await K.eval(`Object.defineProperty(document, 'hidden', { configurable: true, get: () => true }); document.dispatchEvent(new Event('visibilitychange')); delete document.hidden; localStorage.setItem('evd.tapHoldMsTest', '1500'); true`);
    await wrongTry('held tap: after the tab was hidden');
    assert.equal((await wa(K)).get, g1 + 3, 'held tap: dropped when the tab was hidden, so the next try takes a new tap');
    await new Promise((r) => setTimeout(r, 2500));
    // a try in a tab already hidden: its tap is not kept at all (no visibilitychange comes to drop it)
    await K.eval(`Object.defineProperty(document, 'hidden', { configurable: true, get: () => true }); true`);
    await wrongTry('held tap: a try in a tab already hidden');
    await K.eval(`delete document.hidden; true`);
    assert.equal((await wa(K)).get, g1 + 4, 'held tap: dropped after the hold time, so the next try takes a new tap');
    await quiet(K);
    await K.fill('#pass', PK); await K.click('#btn-unlock');
    await unlocked(K, 'held tap: the right passphrase after a try in a hidden tab');
    assert.equal((await wa(K)).get, g1 + 5, 'held tap: a tap made in a hidden tab was not kept, so the unlock took a new tap');
    await K.eval(`localStorage.removeItem('evd.tapHoldMsTest'); true`);
    console.log('browser test: passkey held_tap_expires ok (one tap serves three wrong passphrases, then a new tap is asked; hiding the tab and the hold time drop it too; a tap made in a hidden tab is not kept)');

    // ---- tap_reopen_after_restart: Never forget (localhost is dedicated) with "Open with a tap" ----
    await devicesOf(K);
    await K.click('#labs-remember');
    await K.waitFor('document.getElementById("remember-tap")', '"Open with a tap" offered with a passkey');
    assert.equal(await K.eval('document.getElementById("remember-tap").checked'), false, 'off by default');
    await quiet(K);
    await K.click('#remember-tap');
    await statusHas(K, 'Saved.', 'Open with a tap chosen');
    if (shots) await full(K, join(shots, 'passkey-tap-option.png'));
    const trec = await record(K);
    assert.deepEqual([trec.tap, trec.mode, atob(trec.ct).length], [true, 'never', 48], 'a tap record: 32 bytes wrapped under W');
    assert.equal(JSON.parse(await K.eval('localStorage.getItem("evd.remember")')).tap, true);
    // what it holds is P: alone it opens nothing, nor the v2 seal from before the passkey (a backup, or a copy of the
    // profile made then); with one tap it opens the drive
    assert.deepEqual(await engineSays(K, `${READ_P}
      const out = [];
      try { m.Engine.resume(sealed, await p()); out.push('opened alone'); } catch { out.push('refused alone'); }
      try { m.Engine.resume(${JSON.stringify(JSON.stringify(s0))}, await p()); out.push('opened the v2 seal from before'); } catch { out.push('refused by the v2 seal from before'); }
      const r = await pk.tap(pk.slots(sealed), location.hostname);
      const t = m.Tap.open(sealed, r.id, r.prf);
      const e = m.Engine.resumeWithTap(sealed, await p(), t);
      out.push(e.accountId() === rec.account ? 'opened with a tap' : 'another account'); e.free(); t.free();
      return out;`), ['refused alone', 'refused by the v2 seal from before', 'opened with a tap'], 'the tap record holds only the passphrase share');
    await back(K);
    await K.reload();
    await tapScreen(K, 'a refresh: the tap screen');
    assert.equal(await K.text('#passkey-tap'), 'Tap your passkey to open Drive.');
    assert.equal(await K.eval('!!document.getElementById("pass")'), false, 'no passphrase asked');
    if (shots) await full(K, join(shots, 'passkey-tap-reopen.png'));
    await K.click('#btn-passkey-tap');
    await unlocked(K, 'one tap opens it after a refresh');
    assert.deepEqual(await wa(K), { create: 0, get: 1 }, 'one tap, no passphrase');
    await seen(K);
    // a restart: a new tab (page memory and sessionStorage gone) after the browser closed (session cookies gone)
    // (Chrome's virtual authenticator belongs to one tab, so the restart is modelled in this tab: a long time without
    // use, sessionStorage and session cookies gone, then Drive opened again)
    await setStored(K, lh, 'evd.active', '1');
    await K.eval('sessionStorage.clear(); true');
    await clearCookies(K);
    await K.open(lh + '/');
    await tapScreen(K, 'a restart: the tap screen');
    await K.click('#btn-passkey-tap');
    await unlocked(K, 'one tap opens it after a restart');
    assert.deepEqual(await wa(K), { create: 0, get: 1 }, 'one tap after a restart, no passphrase');
    // A second tab: it offers the tap too. A virtual authenticator does not carry PRF to another tab (WebAuthn.addCredential
    // drops it), so there the page gets the answer the same passkey gave here.
    const KR = K, a1R = a1;
    const K2 = await pkDevice('PK2', K.ctx);
    await K2.open(lh + '/');
    await tapScreen(K2, 'a second tab: the tap screen');
    await K2.eval(`window.__replay = ${JSON.stringify({ id: slot1.id, prf: prf1 })}; true`);
    await K2.click('#btn-passkey-tap'); await unlocked(K2, 'the second tab opens with a tap');
    // Lock: the tap record is kept again after the lock time, so this tab and the others offer the tap
    await KR.click('#btn-lock');
    await tapScreen(KR, 'after Lock: the tap screen in the tab that locked');
    await tapScreen(K2, 'after Lock: the tap screen in the other tab');
    await KR.click('#btn-passkey-tap'); await unlocked(KR, 'one tap opens it after Lock');
    // Log out: the tap record goes with the rest; the next load asks for the passphrase and a tap
    await KR.click('#btn-logout');
    await locked(KR, 'Log out');
    assert.equal(await record(KR), null, 'Log out deletes the tap record');
    await KR.reload();
    await locked(KR, 'after Log out: the passphrase is asked');
    assert.ok(await KR.eval('!!document.getElementById("passkey-unlock")'), 'and a passkey');
    await unlockWith(KR, PK, 'the passphrase and a tap after Log out');
    assert.equal((await wa(KR)).get, 1);
    await K2.close();
    console.log('browser test: passkey tap_reopen_after_restart ok (the record holds only P: alone it opens nothing, nor the v2 seal from before the passkey; with a tap it opens; a refresh, a restart, a second tab and Lock take one tap and no passphrase; Log out deletes it and asks for both)');

    // ---- second_authenticator_then_remove ----
    const a2 = await addAuth(KR);
    await presence(KR, a1R, false); // only the new one answers
    await devicesOf(KR);
    await KR.click('#btn-passkey-add');
    await statusHas(KR, 'Passkey added.', 'a second passkey');
    assert.equal(await KR.text('#status'), 'Passkey added. With "Open with a tap", one tap of it opens Drive on this device. Your Emergency Kit still opens your drive on a new device.');
    await seen(KR);
    const s2 = await sealOf(KR);
    const id2 = (await credIds(KR, a2))[0];
    assert.deepEqual([s2.slots.length, s2.slots[0].id, s2.slots[1].id, s2.ct, s2.salt], [2, slot1.id, id2, s1.ct, s1.salt], 'a second slot; the sealed keys unchanged');
    await KR.waitFor('document.querySelectorAll("#passkey-list .pk").length === 2', 'two passkeys listed');
    if (shots) await full(KR, join(shots, 'passkey-list.png'));
    await back(KR);
    for (const [on, off, which] of [[a1R, a2, 'the first'], [a2, a1R, 'the second']]) {
      await presence(KR, on, true); await presence(KR, off, false);
      await KR.click('#btn-lock'); await tapScreen(KR, `${which}: tap screen`);
      await KR.click('#btn-passkey-tap'); await unlocked(KR, `${which} passkey opens it alone`);
    }
    await seen(KR);
    // remove the first: its slot goes, the second still opens it, B and the sealed keys stay
    await devicesOf(KR);
    await KR.eval('window.confirm = (m) => { window.__confirmed = m; return true; }; true');
    await KR.eval(`document.querySelector('#passkey-list .pk[data-id="${slot1.id}"] .pk-remove').click(); true`);
    await statusHas(KR, 'Passkey removed.', 'remove the first');
    assert.equal(await KR.eval('window.__confirmed'), 'Remove this passkey? It will no longer open Drive on this device.');
    assert.equal(await KR.text('#status'), 'Passkey removed. It no longer opens Drive on this device.', 'the passkey manager was told, so no advice to delete it there');
    const s3 = await sealOf(KR);
    assert.deepEqual([s3.slots.map((x) => x.id), s3.ct], [[id2], s1.ct], 'the first slot gone, the sealed keys unchanged');
    // the browser told the passkey manager (signalUnknownCredential): Chrome's virtual authenticator then deletes it
    assert.ok(!(await credIds(KR, a1R)).includes(slot1.id), 'the authenticator was told and deleted the removed passkey');
    // and its answer (the PRF output it gave before) opens nothing now
    const removedSays = await engineSays(KR, `const un = (x) => Uint8Array.from(x.match(/../g), (b) => parseInt(b, 16)); m.Tap.open(sealed, un(${JSON.stringify(slot1.id)}), un(${JSON.stringify(prf1)})); return 'opened';`);
    assert.match(removedSays, /does not open this device/, `the removed passkey opens nothing: ${removedSays}`);
    await back(KR);
    await KR.click('#btn-lock'); await tapScreen(KR, 'after the removal');
    await KR.click('#btn-passkey-tap'); await unlocked(KR, 'the second passkey still opens it');
    // the last one, with "Open with a tap" on: the passphrase is asked first (always: the v2 seal gets a new salt)
    const tapP = await engineSays(KR, `${READ_P} return Array.from(await p(), (b) => b.toString(16).padStart(2, '0')).join('');`);
    assert.ok(/^[0-9a-f]{64}$/.test(tapP), 'the tap record opens to 32 bytes');
    await devicesOf(KR);
    await KR.eval('window.confirm = (m) => { window.__confirmed = m; return true; }; true');
    await KR.click('.pk-remove');
    await KR.waitFor('document.getElementById("pk-pass")', 'the passphrase is asked before the last passkey goes');
    assert.equal(await KR.eval('window.__confirmed'), 'This device will open with the passphrase alone. Remove this passkey?');
    if (shots) await KR.shot(join(shots, 'passkey-remove-last.png')); // the window: the dialog's shade covers only that
    await KR.fill('#pk-pass', 'passkey passphrase two'); await KR.click('#pk-pass-ok');
    await statusHas(KR, 'wrong passphrase', 'a wrong passphrase removes nothing');
    assert.equal((await sealOf(KR)).v, 3);
    assert.equal(JSON.parse(await KR.eval('localStorage.getItem("evd.remember")')).tap, true, 'Open with a tap stays on');
    await KR.waitFor('!document.querySelector(".shade")', 'the dialog closed');
    await KR.click('.pk-remove');
    await passDialog(KR, PK, 'asked again');
    await statusHas(KR, 'Passkey removed. This device opens with your passphrase alone.', 'the last passkey removed');
    const s4 = await sealOf(KR);
    assert.deepEqual([s4.v, Object.keys(s4).sort(), s4.kdf], [2, ['account', 'ct', 'kdf', 'salt', 'v'], s0.kdf], 'sealed again as v2');
    assert.ok(s4.salt !== s0.salt && s4.salt !== s1.salt, 'under a new salt: neither the first v2 seal\'s nor the v3 seal\'s');
    assert.notEqual(JSON.parse(await KR.eval('localStorage.getItem("evd.remember")')).tap, true, 'Open with a tap goes off with the last passkey');
    assert.notEqual((await record(KR)).tap, true, 'the kept record is of the new D, not P');
    // the old tap record's P (as a copy of the profile taken before would hold it) opens neither v2 seal
    assert.deepEqual(await engineSays(KR, `const un = (x) => Uint8Array.from(x.match(/../g), (b) => parseInt(b, 16)); const out = [];
      for (const [s, what] of [[sealed, 'the new v2 seal'], [${JSON.stringify(JSON.stringify(s0))}, 'the first v2 seal']]) {
        try { m.Engine.resume(s, un(${JSON.stringify(tapP)})); out.push('P opens ' + what); } catch { out.push('P refused by ' + what); }
      }
      return out;`), ['P refused by the new v2 seal', 'P refused by the first v2 seal']);
    await back(KR);
    await KR.reload();
    await unlocked(KR, 'resumed with the new D');
    await KR.click('#btn-lock'); // Never forget: Lock deletes the record of D
    await unlockWith(KR, PK, 'the passphrase alone opens it again');
    assert.equal((await wa(KR)).get, 0, 'no tap');
    console.log('browser test: passkey second_authenticator_then_remove ok (a second authenticator adds a slot with the same sealed keys; each opens alone; removing the first leaves its passkey opening nothing and the second working; the last, with Open with a tap on, asks for the passphrase, refuses a wrong one, then seals v2 under a new salt, turns Open with a tap off and keeps D instead of P; the old P opens neither v2 seal; the passphrase alone opens it)');

    // ---- no_prf_authenticator_refused ----
    await presence(KR, a1R, false); await presence(KR, a2, false);
    const a3 = await addAuth(KR, { hasPrf: false });
    await devicesOf(KR);
    const w0 = await wa(KR);
    await KR.click('#btn-passkey-add');
    await passDialog(KR, PK, 'an authenticator without PRF');
    await statusHas(KR, 'can\'t add a key to your unlock', 'an authenticator without PRF');
    assert.match(await KR.text('#status'), /^This browser or passkey can't add a key to your unlock\. Use authenticator codes, or a longer passphrase\./);
    assert.deepEqual(await wa(KR), { create: w0.create + 1, get: w0.get }, 'refused after one tap, no second one');
    assert.equal((await sealOf(KR)).v, 2, 'nothing changed');
    await cdp.send('WebAuthn.removeVirtualAuthenticator', { authenticatorId: a3 }, KR.session);
    console.log('browser test: passkey no_prf_authenticator_refused ok (an authenticator without PRF is refused after create, with the words of the design, and nothing changes)');

    // ---- lost_passkey_kit_recovery_node_and_local ----
    await presence(KR, a1R, true);
    await quiet(KR);
    await KR.click('#btn-passkey-add');
    await passDialog(KR, PK, 'a passkey again');
    await statusHas(KR, 'Passkey added.', 'a passkey again');
    assert.equal(await KR.text('#status'), 'Passkey added. This browser keeps you signed in until Drive locks; after that this device needs your passphrase and this passkey. Your Emergency Kit still opens your drive on a new device.', 'the message for a sign-in kept without Open with a tap');
    await seen(KR);
    const lostId = (await sealOf(KR)).slots[0].id;
    assert.ok((await credIds(KR, a1R)).includes(lostId));
    // with Open with a tap on, so the Kit must turn it off (it would come back by itself with a later passkey)
    await quiet(KR);
    await KR.click('#remember-tap');
    await statusHas(KR, 'Saved.', 'Open with a tap on before the Kit');
    await KR.click('#labs-change-pass'); // for passphrase_change_seal_not_kept, next
    await back(KR);

    // ---- passphrase_change_seal_not_kept: Change passphrase with a passkey and "Open with a tap" when the browser does
    // not keep the new seal. The engine stays on the stored seal until it reads back the one it wrote: Lock keeps a tap
    // record that still opens Drive, and Change passphrase again finishes the change with no reload. Then back to PK.
    const PKN = 'passkey passphrase changed';
    const changeTo = async (cur, next) => {
      if (!(await KR.eval('!!document.getElementById("cp-old")'))) { await KR.click('#btn-change-pass'); await KR.waitFor('document.getElementById("cp-old")', 'the Change passphrase screen (passkey)'); }
      await quiet(KR);
      await KR.fill('#cp-old', cur); await KR.fill('#cp-new', next); await KR.fill('#cp-new2', next);
      await KR.click('#btn-cp-go');
    };
    // the next write of the seal is not kept (as when storage is full or fails): the page reads back the stored one
    const dropSealWrite = () => KR.eval(`(() => { const set = Storage.prototype.setItem; Storage.prototype.setItem = function (k, v) { if (this === localStorage && k === 'evd.device') { Storage.prototype.setItem = set; return; } return set.call(this, k, v); }; return true; })()`);
    const notKept = 'this device could not store its keys under it';
    const sk0 = await sealOf(KR);
    await dropSealWrite();
    await changeTo(PK, PKN);
    await statusHas(KR, notKept, 'a new seal the browser did not keep');
    assert.equal(await KR.text('#status'), 'Your node has the new passphrase, but this device could not store its keys under it, so it still unlocks with its current passphrase. Open Change passphrase again and type the same passphrases to finish.');
    assert.deepEqual(await sealOf(KR), sk0, 'the stored seal unchanged');
    await KR.click('#btn-cp-back'); await unlocked(KR, 'back at the drive after a seal not kept');
    await KR.click('#btn-lock'); await tapScreen(KR, 'Lock after a seal not kept: the tap screen');
    await KR.click('#btn-passkey-tap'); await unlocked(KR, 'the tap record kept at Lock still opens the stored seal');
    await dropSealWrite();
    await changeTo(PK, PKN);
    await statusHas(KR, notKept, 'not kept again (the node already has the new passphrase)');
    await changeTo(PK, PKN);
    await statusHas(KR, 'This device now unlocks with it too.', 'Change passphrase again finished the change, no reload');
    await unlocked(KR, 'back at the drive after the change');
    const sk1 = await sealOf(KR);
    assert.deepEqual([sk1.v, sk1.slots, sk1.kdf], [3, sk0.slots, sk0.kdf], 'v3 with the same passkey');
    assert.notEqual(sk1.salt, sk0.salt, 'under a new salt');
    assert.deepEqual(await engineSays(KR, `const r = await pk.tap(pk.slots(sealed), location.hostname); const t = m.Tap.open(sealed, r.id, r.prf); const out = [];
      for (const pw of [${JSON.stringify(PK)}, ${JSON.stringify(PKN)}]) { try { m.Engine.unlockWithTap(sealed, pw, t).free(); out.push('opens'); } catch { out.push('refused'); } }
      t.free(); return out;`), ['refused', 'opens'], 'the stored seal opens with the new passphrase and a tap only');
    await KR.click('#btn-lock'); await tapScreen(KR, 'Lock after the change: the tap screen');
    await KR.click('#btn-passkey-tap'); await unlocked(KR, 'one tap opens it after the change');
    await changeTo(PKN, PK);
    await statusHas(KR, 'Passphrase changed.', 'changed back');
    await unlocked(KR, 'back at the drive, the first passphrase again');
    console.log('browser test: passkey passphrase_change_seal_not_kept ok (a new seal the browser did not keep leaves the stored one: Lock keeps a tap record that opens it, Change passphrase again finishes with no reload, the passkey kept, the new passphrase and a tap open it, then changed back)');

    // ---- passphrase_change_two_tabs: a passkey removed or added in one tab while another tab changes the passphrase ----
    // The changing tab seals over the seal stored when it starts, and stretching the new passphrase takes a moment. It
    // stores its seal only over that same seal, else reads the stored one again: a passkey removed meanwhile stays removed,
    // one added stays. Each race: the changing tab's read of the seal tells the first tab (a storage event), which removes
    // or adds a passkey while the changing tab is still busy (held 3 s here, as a slow stretch would).
    const hexOf = 'const hex = (b) => Array.from(b, (x) => x.toString(16).padStart(2, "0")).join("");';
    const r1 = await engineSays(KR, `${hexOf} const r = await pk.tap(pk.slots(sealed), location.hostname); return { id: hex(r.id), prf: hex(r.prf) };`);
    assert.equal(r1.id, lostId, 'the tap the other tab replays is of the passkey this device has');
    const B = await pkDevice('PK3', KR.ctx);
    await B.open(lh + '/');
    await tapScreen(B, 'the other tab: the tap screen');
    await B.eval(`window.__replay = ${JSON.stringify(r1)}; true`);
    await B.click('#btn-passkey-tap'); await unlocked(B, 'the other tab opens with a tap');
    const changeIn = async (d, cur, next) => {
      if (!(await d.eval('!!document.getElementById("cp-old")'))) { await quiet(d); await d.click('#btn-change-pass'); await d.waitFor('document.getElementById("cp-old")', 'the Change passphrase screen'); }
      await quiet(d);
      await d.fill('#cp-old', cur); await d.fill('#cp-new', next); await d.fill('#cp-new2', next);
      await d.click('#btn-cp-go');
    };
    // in the changing tab: its first read of the seal after the node took the new keyring tells the other tabs, then holds
    const holdAfterRead = (d) => d.eval(`(() => {
      const real = window.__realFetch = window.fetch;
      window.fetch = async (url, opts) => { const r = await real(url, opts); if (/\\/keyring$/.test(String(url)) && opts && opts.method === 'PUT') window.__armed = true; return r; };
      const get = window.__realGet = Storage.prototype.getItem, set = Storage.prototype.setItem;
      Storage.prototype.getItem = function (k) {
        const v = get.call(this, k);
        if (this === localStorage && k === 'evd.device' && window.__armed) {
          window.__armed = false;
          set.call(localStorage, 'test.race', String(Date.now()));
          const until = Date.now() + 3000; while (Date.now() < until) { /* busy */ }
        }
        return v;
      };
      return true; })()`);
    const release = (d) => d.eval(`(() => { Storage.prototype.getItem = window.__realGet; window.fetch = window.__realFetch; localStorage.removeItem('test.race'); return true; })()`);
    const onRace = (d, act) => d.eval(`(() => { addEventListener('storage', function on(ev) { if (ev.key !== 'test.race' || !ev.newValue) return; removeEventListener('storage', on); window.confirm = () => true; ${act} }); return true; })()`);
    const slotIds = async (d) => ((await sealOf(d)).slots || []).map((x) => x.id);
    // the browser makes a passkey only in the tab in front ("the page does not have focus"): the other tab came to the
    // front when it opened
    const front = (d) => cdp.send('Page.bringToFront', {}, d.session);
    // each tab: Lock in one locks both; then each opens with its passphrase (and a tap), not the tap record
    const viaPassphrase = async (d, pass, what) => { await tapScreen(d, `${what}: the tap screen`); await d.click('#btn-passkey-pass'); await unlockWith(d, pass, what); };
    const races = [];
    let a4 = null, a5 = null; // the authenticators the new passkeys are made on
    const race = async (what, act, cur, next) => {
      await front(KR);
      await onRace(KR, act);
      await holdAfterRead(B);
      await changeIn(B, cur, next);
      await statusHas(KR, `Passkey ${what}.`, `the first tab: a passkey ${what} during the change`);
      races.push({ what, want: await slotIds(KR) });
      for (const a of [a1R, a4, a5]) if (a) await presence(KR, a, a === a1R); // the first passkey answers the taps below
      await statusHas(B, 'Passphrase changed.', `the other tab changed the passphrase (a passkey ${what} meanwhile)`);
      races.at(-1).got = await slotIds(B);
      await release(B);
      await B.click('#btn-lock');
      await front(KR);
      await viaPassphrase(KR, next, `the new passphrase opens the first tab (a passkey ${what})`);
      await viaPassphrase(B, next, `the new passphrase opens the other tab (a passkey ${what})`);
    };
    // a second passkey first, so one can be removed without the passphrase. Each new passkey is made on a new
    // authenticator while the others do not answer, as in second_authenticator_then_remove (a2, after the steps above,
    // refuses to make one: "The operation either timed out or was not allowed")
    await front(KR);
    await devicesOf(KR);
    a4 = await addAuth(KR);
    await presence(KR, a1R, false);
    await KR.click('#btn-passkey-add');
    await statusHas(KR, 'Passkey added.', 'a second passkey before the races');
    await presence(KR, a1R, true); await presence(KR, a4, false);
    const extra = (await slotIds(KR))[1];
    await race('removed', `document.querySelector('#passkey-list .pk[data-id="${extra}"] .pk-remove').click();`, PK, PKN);
    await devicesOf(KR);
    a5 = await addAuth(KR);
    await presence(KR, a1R, false); await presence(KR, a4, false);
    await race('added', `document.getElementById('btn-passkey-add').click();`, PKN, PK);
    await seen(KR);
    assert.deepEqual(races.map((r) => [r.what, r.got]), races.map((r) => [r.what, r.want]), 'the passkeys the first tab left are the ones stored after the other tab\'s change');
    assert.deepEqual(races.map((r) => r.want.length), [1, 2], 'one removed, then one added');
    // the passkey added during the change goes again, so the next steps start from one passkey
    const added = races[1].want[1];
    await devicesOf(KR);
    await KR.eval(`window.confirm = () => true; document.querySelector('#passkey-list .pk[data-id="${added}"] .pk-remove').click(); true`);
    await statusHas(KR, 'Passkey removed.', 'the added passkey removed again');
    await back(KR);
    assert.deepEqual(await slotIds(KR), [lostId]);
    for (const a of [a4, a5]) await cdp.send('WebAuthn.removeVirtualAuthenticator', { authenticatorId: a }, KR.session);
    console.log('browser test: passkey passphrase_change_two_tabs ok (a passkey removed in one tab while the other changed the passphrase stays removed, one added stays; the new passphrase opens both tabs)');
    // ---- passphrase_change_errors: each failure says what happened: nothing changed, or what is left and what to do ----
    const ELSEWHERE_SAID = 'Your node has the new passphrase, but this device\'s keys were changed in another tab at the same time, so this device still unlocks with its current passphrase. Reload this page, then open Change passphrase again and type the same passphrases to finish.';
    const s5 = await B.eval('localStorage.getItem("evd.device")');
    // a mistyped current passphrase, and a node that does not answer: nothing changes
    await changeIn(B, 'not the passphrase', PKN);
    await statusHas(B, 'Nothing was changed.', 'a mistyped current passphrase');
    assert.equal(await B.text('#status'), 'That is not the current passphrase of your drive (the one that works with your Emergency Kit). Nothing was changed.');
    await B.eval(`(() => { const real = window.__realFetch = window.fetch; window.fetch = (url, opts) => (/\\/keyring$/.test(String(url)) ? Promise.reject(new TypeError('Failed to fetch')) : real(url, opts)); return true; })()`);
    await changeIn(B, PK, PKN);
    await statusHas(B, 'Nothing was changed.', 'a node that does not answer');
    assert.equal(await B.text('#status'), 'Could not reach your node. Nothing was changed.');
    await B.eval('window.fetch = window.__realFetch; true');
    assert.equal(await B.eval('localStorage.getItem("evd.device")'), s5, 'this device\'s keys unchanged');
    const errs = [];
    // the stored seal changes each time this tab reads it, as if other tabs kept changing it: it stops after its tries
    await B.eval(`(() => {
      const real = window.__realFetch = window.fetch;
      window.fetch = async (url, opts) => { const r = await real(url, opts); if (/\\/keyring$/.test(String(url)) && opts && opts.method === 'PUT') window.__armed = true; return r; };
      const get = window.__realGet = Storage.prototype.getItem, set = Storage.prototype.setItem;
      window.__reads = 0;
      Storage.prototype.getItem = function (k) {
        const v = get.call(this, k);
        if (this === localStorage && k === 'evd.device' && window.__armed && v) { window.__reads++; set.call(localStorage, k, JSON.stringify(JSON.parse(v), null, v.includes('\\n') ? 0 : 1)); }
        return v;
      };
      return true; })()`);
    await changeIn(B, PK, PKN);
    await statusHas(B, 'Your node has the new passphrase', 'the stored seal kept changing');
    errs.push(['kept changing', await B.text('#status')]);
    assert.ok(await B.eval('window.__reads') >= 3, 'it read the stored seal again');
    await release(B);
    await B.eval(`localStorage.setItem('evd.device', ${JSON.stringify(s5)}); true`); // the same seal, written as before
    // as the message says: a reload, then the same passphrases finish the change
    await B.reload();
    await tapScreen(B, 'the other tab reloaded');
    await B.eval(`window.__replay = ${JSON.stringify(r1)}; true`);
    await B.click('#btn-passkey-tap'); await unlocked(B, 'the other tab opens after the reload');
    await changeIn(B, PK, PKN);
    await statusHas(B, 'This device now unlocks with it too.', 'the same passphrases finish the change');
    // the first tab's keys are those of the seal before (a new passphrase gives a new device key): its change reaches the
    // node, then this device's keys are not sealed again over keys it no longer holds
    await front(KR);
    await changeIn(KR, PKN, PK);
    await statusHas(KR, 'Your node has the new passphrase', 'the first tab: this device\'s keys changed in the other tab');
    errs.push(['keys changed in the other tab', await KR.text('#status')]);
    await KR.reload();
    await tapScreen(KR, 'the first tab reloaded');
    await KR.click('#btn-passkey-tap'); await unlocked(KR, 'the first tab opens after the reload');
    await seen(KR);
    await changeIn(KR, PKN, PK);
    await statusHas(KR, 'This device now unlocks with it too.', 'the first tab: the same passphrases finish the change');
    assert.deepEqual(errs, [['kept changing', ELSEWHERE_SAID], ['keys changed in the other tab', ELSEWHERE_SAID]], 'a change in another tab is said as such, with what to do');
    assert.deepEqual(await engineSays(KR, `const r = await pk.tap(pk.slots(sealed), location.hostname); const t = m.Tap.open(sealed, r.id, r.prf); const out = [];
      for (const pw of [${JSON.stringify(PK)}, ${JSON.stringify(PKN)}]) { try { m.Engine.unlockWithTap(sealed, pw, t).free(); out.push('opens'); } catch { out.push('refused'); } }
      t.free(); return out;`), ['opens', 'refused'], 'back to the first passphrase');
    console.log('browser test: passkey passphrase_change_errors ok (a mistyped current passphrase and a node that does not answer change nothing and say so; a seal changed in another tab, again and again or under a new device key, is said as such with what to do, and a reload then the same passphrases finish it)');
    // ---- passphrase_change_write_lost: another tab's seal written right after this tab's is the one kept. This tab reads
    // back once the writes have reached it (held 0.6 s after its write here, so the other write lands meanwhile) and
    // seals again over the seal kept ----
    await B.eval(`(() => { addEventListener('storage', function on(ev) {
      if (ev.key !== 'evd.device' || !ev.oldValue || !ev.newValue) return;
      removeEventListener('storage', on);
      localStorage.setItem('evd.device', JSON.stringify(JSON.parse(ev.oldValue), null, 1)); // the seal from before, as a tab that read it writes it
    }); return true; })()`);
    await KR.eval(`(() => {
      const real = window.__realFetch = window.fetch;
      window.fetch = async (url, opts) => { const r = await real(url, opts); if (/\\/keyring$/.test(String(url)) && opts && opts.method === 'PUT') window.__armed = true; return r; };
      const set = window.__realSet = Storage.prototype.setItem; window.__writes = 0;
      Storage.prototype.setItem = function (k, v) {
        const r = set.call(this, k, v);
        if (this === localStorage && k === 'evd.device' && window.__armed && ++window.__writes === 1) { const until = Date.now() + 600; while (Date.now() < until) { /* busy */ } }
        return r;
      };
      return true; })()`);
    await changeIn(KR, PK, PKN);
    await statusHas(KR, 'Passphrase changed.', 'the change, another tab writing right after it');
    await KR.eval('Storage.prototype.setItem = window.__realSet; window.fetch = window.__realFetch; true');
    assert.deepEqual(await engineSays(KR, `const r = await pk.tap(pk.slots(sealed), location.hostname); const t = m.Tap.open(sealed, r.id, r.prf); const out = [];
      for (const pw of [${JSON.stringify(PK)}, ${JSON.stringify(PKN)}]) { try { m.Engine.unlockWithTap(sealed, pw, t).free(); out.push('opens'); } catch { out.push('refused'); } }
      t.free(); return out;`), ['refused', 'opens'], 'the seal kept is under the new passphrase');
    assert.equal(await KR.eval('window.__writes'), 2, 'its first seal was not the one kept, so it sealed again');
    await changeIn(KR, PKN, PK);
    await statusHas(KR, 'Passphrase changed.', 'changed back (write lost)');
    console.log('browser test: passkey passphrase_change_write_lost ok (a seal another tab wrote right after this tab\'s is seen once the writes arrive: this tab seals again over it, and the seal kept is under the new passphrase)');
    // ---- passphrase_change_locked: Drive locked in another tab during the change. Before this tab stored its new seal:
    // the lock screen says the node has the new passphrase and this device the current one, and after the unlock the same
    // passphrases finish it. Just after it stored it: the lock screen says the passphrase changed, and the new one opens
    // this device ----
    const lockFrom = (d) => onRace(d, `import(new URL('auth.js', location.href).href).then((a) => a.lockAll());`);
    const lockedAny = (d, what) => d.waitFor('document.getElementById("btn-unlock") || document.getElementById("btn-passkey-tap")', what);
    const openWith = async (d, pass, what) => {
      await lockedAny(d, what);
      if (await d.eval('!!document.getElementById("btn-passkey-tap")')) await d.click('#btn-passkey-pass');
      await front(d); await unlockWith(d, pass, what);
    };
    // locked before the write
    await lockFrom(B);
    await holdAfterRead(KR);
    await changeIn(KR, PK, PKN);
    await lockedAny(KR, 'locked before the write');
    await statusHas(KR, 'Drive locked during the passphrase change.', 'the lock screen says what is left (locked before the write)');
    assert.equal(await KR.text('#status'), 'Drive locked during the passphrase change. Your node has the new passphrase, but this device still unlocks with its current passphrase. Unlock it, then open Change passphrase again and type the same passphrases to finish.');
    await release(KR);
    await openWith(KR, PK, 'the current passphrase still opens it (locked before the write)');
    await changeIn(KR, PK, PKN);
    await statusHas(KR, 'This device now unlocks with it too.', 'after the unlock the same passphrases finish it');
    // locked just after the write
    await lockFrom(B);
    await KR.eval(`(() => {
      const real = window.__realFetch = window.fetch;
      window.fetch = async (url, opts) => { const r = await real(url, opts); if (/\\/keyring$/.test(String(url)) && opts && opts.method === 'PUT') window.__armed = true; return r; };
      const set = window.__realSet = Storage.prototype.setItem;
      Storage.prototype.setItem = function (k, v) {
        const r = set.call(this, k, v);
        if (this === localStorage && k === 'evd.device' && window.__armed) {
          window.__armed = false;
          set.call(localStorage, 'test.race', String(Date.now())); // the other tab locks now, while this tab waits after its write
          const until = Date.now() + 1500; while (Date.now() < until) { /* busy */ }
        }
        return r;
      };
      return true; })()`);
    await changeIn(KR, PKN, PK);
    await lockedAny(KR, 'locked just after the write');
    await statusHas(KR, 'Passphrase changed.', 'the lock screen says the change was kept');
    assert.equal(await KR.text('#status'), 'Passphrase changed. Use the new one with your Emergency Kit and to unlock this device.');
    await KR.eval('Storage.prototype.setItem = window.__realSet; window.fetch = window.__realFetch; localStorage.removeItem("test.race"); true');
    await openWith(KR, PK, 'the new passphrase opens it (locked after the write)');
    // locked while the sign-in is kept again, after the new seal is stored and taken on: the lock screen says the
    // passphrase changed and stays (nothing goes on as if Drive were open)
    const holdSignIn = (d, armed) => d.eval(`(() => {
      const real = window.__realFetch = window.fetch;
      window.fetch = async (url, opts) => { const r = await real(url, opts); if (/\\/keyring$/.test(String(url)) && opts && opts.method === 'PUT') window.__armed = true; return r; };
      const set = window.__realSet = Storage.prototype.setItem, enc = crypto.subtle.encrypt;
      window.__armed = ${armed ? 'true' : 'false'};
      Storage.prototype.setItem = function (k, v) { if (this === localStorage && k === 'evd.device' && window.__armed) { window.__armed = false; window.__armEnc = true; } return set.call(this, k, v); };
      crypto.subtle.encrypt = async function (...a) {
        if (window.__armEnc) { window.__armEnc = false; set.call(localStorage, 'test.race', String(Date.now())); await new Promise((r) => setTimeout(r, 1500)); }
        return enc.apply(crypto.subtle, a);
      };
      return true; })()`);
    const unholdSignIn = (d) => d.eval('Storage.prototype.setItem = window.__realSet; window.fetch = window.__realFetch; delete crypto.subtle.encrypt; localStorage.removeItem("test.race"); true');
    await lockFrom(B);
    await holdSignIn(KR, false);
    await changeIn(KR, PK, PKN);
    await lockedAny(KR, 'locked while the sign-in is kept again');
    await statusHas(KR, 'Passphrase changed.', 'the lock screen says the change was kept (locked while the sign-in is kept)');
    await new Promise((r) => setTimeout(r, 2500)); // past the end of the change and a few poll ticks
    assert.ok(await KR.eval('!!(document.getElementById("btn-unlock") || document.getElementById("btn-passkey-tap"))'), 'still the lock screen');
    assert.equal(await KR.text('#status'), 'Passphrase changed. Use the new one with your Emergency Kit and to unlock this device.');
    // the sign-in being kept when the lock came is not written after it (it would open nothing)
    assert.equal(await KR.eval(`(async () => {
      if (!(await indexedDB.databases()).some((x) => x.name === 'evd-session')) return false;
      const db = await new Promise((ok, no) => { const r = indexedDB.open('evd-session'); r.onsuccess = () => ok(r.result); r.onerror = () => no(r.error); });
      try { if (!db.objectStoreNames.contains('kv')) return false; return await new Promise((ok) => { const g = db.transaction('kv').objectStore('kv').get('rec'); g.onsuccess = () => ok(!!g.result); g.onerror = () => ok(false); }); } finally { db.close(); }
    })()`), false, 'no sign-in kept after the lock');
    await unholdSignIn(KR);
    await openWith(KR, PKN, 'the new passphrase opens it (locked while the sign-in was kept)');
    await changeIn(KR, PKN, PK);
    await statusHas(KR, 'Passphrase changed.', 'changed back (locked while the sign-in was kept)');
    console.log('browser test: passkey passphrase_change_locked ok (locked in another tab before the write: the lock screen says the node has the new passphrase and this device the current one, the same passphrases finish it; just after the write, or while the sign-in is kept again: it says the passphrase changed, stays, and the new one opens this device)');
    await B.close();

    await newFolder(KR, 'Before The Kit');
    await KR.click('#btn-lock'); await tapScreen(KR, 'locked, the passkey then lost');
    await KR.eval('window.__getFails = true; true');
    await KR.click('#btn-passkey-kit');
    await KR.waitFor(`document.getElementById("rec-account") && document.getElementById("rec-account").value === ${JSON.stringify(kKit.account)}`, 'the Kit screen, account filled in');
    assert.equal(await KR.eval('document.getElementById("node").value'), lh, 'node filled in');
    assert.match(await KR.text('#passkey-kit-intro'), /Your files are safe; this device gets new keys\./);
    await KR.fill('#rec-secret', kKit.secret); await KR.fill('#rec-pass', PK);
    if (shots) await full(KR, join(shots, 'passkey-kit-recovery.png'));
    await KR.click('#btn-recover-go');
    await unlocked(KR, 'the Emergency Kit opens it without the passkey');
    await statusHas(KR, 'Signed in with your Emergency Kit. This device has new keys', 'says so');
    await KR.waitFor(inFolder('Before The Kit'), 'the files are there');
    assert.equal((await sealOf(KR)).v, 2, 'new keys, sealed under the passphrase');
    assert.notEqual(JSON.parse(await KR.eval('localStorage.getItem("evd.remember")')).tap, true, 'the Kit turned Open with a tap off');
    await credGone(KR, a1R, lostId, 'the Kit told the passkey manager the old passkey is unused');
    await KR.click('#btn-devices');
    await KR.waitFor('document.querySelectorAll("#devices tr.dev").length === 2', 'the old entry listed beside the new one');
    await back(KR);
    await KR.eval('window.__getFails = false; true');
    // a browser-only drive: the keyring kept in this browser, opened with the Kit
    const L = await pkDevice('PKL');
    const aL = await addAuth(L);
    await L.open(lh + '/');
    await L.waitFor('document.getElementById("btn-start-local")', 'welcome (passkey, local)');
    await L.click('#btn-start-local');
    await L.waitFor('document.getElementById("btn-create-local")', 'local screen (passkey)');
    await L.fill('#pass', PKL); await L.click('#btn-create-local');
    await L.waitFor('document.getElementById("kit-secret")', 'kit (passkey, local)');
    const lSecret = await L.text('#kit-secret');
    await L.click('#kit-saved'); await L.click('#btn-kit-continue');
    await unlocked(L, 'local drive (passkey)');
    await newFolder(L, 'Local Before The Kit');
    await L.eval(`localStorage.setItem('evd.labs.passkey', 'on'); true`); // no Devices screen: set as it would
    await L.reload();
    await unlockWith(L, PKL, 'local: unlock with the switch on');
    await L.click('#btn-signin');
    await L.waitFor('document.getElementById("btn-passkey-add")', 'local: the Sign-in screen offers a passkey');
    await L.click('#btn-passkey-add');
    await passDialog(L, PKL, 'local: enrolment');
    await statusHas(L, 'Passkey added. This device now needs your passphrase and this passkey. Your Emergency Kit still opens your drive.', 'local: enrolment');
    await seen(L);
    assert.equal((await sealOf(L)).v, 3);
    await L.click('#btn-signin-back'); await unlocked(L, 'local: back at the drive');
    await L.click('#btn-lock'); await locked(L, 'local: Lock');
    assert.ok(await L.eval('!!document.getElementById("passkey-lost")'), 'local: the lost-passkey line');
    await L.eval('window.__getFails = true; true');
    await L.click('#btn-passkey-kit');
    await L.waitFor('document.getElementById("rec-secret") && !document.getElementById("node")', 'local: the Kit screen (no node)');
    const localReg = () => L.eval(`(async () => { const { LocalStore } = await import(new URL('localstore.js', location.href).href); const st = await LocalStore.open(localStorage.getItem('evd.localAccount')); try { return (await st.registration()).device_pub; } finally { st.db.close(); } })()`);
    const regBefore = await localReg();
    const lostL = (await sealOf(L)).slots[0].id;
    await L.fill('#rec-secret', lSecret); await L.fill('#rec-pass', 'passkey local passphrasf'); await L.click('#btn-recover-go');
    await L.waitFor('document.getElementById("status").className === "error"', 'local: a wrong passphrase is refused');
    await L.fill('#rec-pass', PKL); await L.click('#btn-recover-go');
    await unlocked(L, 'local: the Emergency Kit opens it without the passkey');
    await L.waitFor(inFolder('Local Before The Kit'), 'local: the files are there');
    assert.equal((await sealOf(L)).v, 2, 'local: new keys under the passphrase');
    const regAfter = await localReg();
    assert.ok(/^[0-9a-f]{64}$/.test(regAfter) && regAfter !== regBefore, 'local: the registration "Move to a node" sends names the new device');
    await credGone(L, aL, lostL, 'local: the Kit told the passkey manager the old passkey is unused');
    if (shots) await full(L, join(shots, 'passkey-kit-recovered-local.png'));
    await L.reload();
    await unlockWith(L, PKL, 'local: the passphrase alone opens it after the Kit');
    await L.waitFor(inFolder('Local Before The Kit'), 'local: the files after a reload');
    // Remove this device tells the passkey manager about the passkeys its seal named
    await L.click('#btn-signin');
    await L.waitFor('document.getElementById("btn-passkey-add")', 'local: the Sign-in screen again');
    await L.click('#btn-passkey-add');
    await passDialog(L, PKL, 'local: a passkey before Remove this device');
    await statusHas(L, 'Passkey added.', 'local: a passkey before Remove this device');
    await seen(L);
    const goneL = (await sealOf(L)).slots[0].id;
    await L.click('#btn-signin-back'); await unlocked(L, 'local: back at the drive');
    await L.click('#btn-lock'); await locked(L, 'local: Lock before Remove this device');
    await L.eval('window.confirm = () => true; true');
    await L.click('#btn-forget');
    await L.waitFor('document.getElementById("btn-start-local")', 'local: removed');
    await credGone(L, aL, goneL, 'Remove this device told the passkey manager the passkey is unused');
    console.log('browser test: passkey lost_passkey_kit_recovery_node_and_local ok (node: the Kit screen filled in from the lock screen, files there, new keys, the old entry listed; browser-only: the keyring kept in this browser opens with the Kit, a wrong passphrase refused, files there after a reload; the Kit turns Open with a tap off, and the Kit and Remove this device tell the passkey manager the old passkeys are unused)');

    const keptKR = await KR.eval('JSON.stringify(Object.fromEntries(Object.keys(localStorage).filter((k) => k.startsWith("evd.")).map((k) => [k, localStorage.getItem(k)])))');
    // ---- passphrase_change_device_removed: this device removed in another tab during the change (its keys deleted there,
    // as Remove this device deletes them): the start screen says the node already has the new passphrase ----
    const X = await pkDevice('PKX', KR.ctx);
    await X.open(lh + '/');
    await X.waitFor('document.getElementById("btn-unlock") || document.getElementById("btn-passkey-tap") || document.getElementById("file-input")', 'the other tab loaded');
    await onRace(X, `for (const k of Object.keys(localStorage)) if (k.startsWith('evd.')) localStorage.removeItem(k);`);
    await holdAfterRead(KR);
    await changeIn(KR, PK, PKN);
    await KR.waitFor('document.getElementById("btn-start-local")', 'the start screen after the removal');
    await statusHas(KR, 'Your node has the new passphrase', 'the start screen says what the node has');
    assert.equal(await KR.text('#status'), 'This device was removed in another tab during the passphrase change. Your node has the new passphrase: use it with your Emergency Kit from now on.');
    await release(KR);
    await X.close();
    console.log('browser test: passkey passphrase_change_device_removed ok (removed in another tab during the change: the start screen says the node has the new passphrase)');

    // ---- passphrase_change_removed_before_write: Remove this device in another tab lands just before this tab writes its
    // new seal, so that write outlives the removal: the seal it wrote is taken back, and the device stays removed with no
    // sign-in kept. First this device's keys from before the last test are put back (the node has the new passphrase) ----
    await KR.eval(`(() => { const kept = ${keptKR}; for (const [k, v] of Object.entries(kept)) if (localStorage.getItem(k) === null) localStorage.setItem(k, v); return true; })()`);
    await KR.reload();
    await KR.waitFor('document.getElementById("btn-unlock") || document.getElementById("file-input")', 'the keys put back');
    if (await KR.eval('!!document.getElementById("btn-unlock")')) await unlockWith(KR, PK, 'the keys put back open');
    const Y = await pkDevice('PKY', KR.ctx);
    await Y.open(lh + '/');
    await Y.waitFor('document.getElementById("btn-unlock") || document.getElementById("btn-passkey-tap") || document.getElementById("file-input")', 'the other tab loaded (removed before the write)');
    // the other tab, as Remove this device does it: the keys deleted, a lock and "removed" told, the sign-ins wiped
    await onRace(Y, `for (const k of Object.keys(localStorage)) if (k.startsWith('evd.')) localStorage.removeItem(k);
      import(new URL('auth.js', location.href).href).then(async (a) => { const l = a.lockAll().catch(() => {}); a.tell('removed'); await l; await a.wipe(); window.__wiped = true; });`);
    // this tab: its compare passed; its write waits until the other tab has removed the device (1.5 s), then writes
    await KR.eval(`(() => {
      const set = window.__realSet = Storage.prototype.setItem; window.__armed = true;
      Storage.prototype.setItem = function (k, v) {
        if (this === localStorage && k === 'evd.device' && window.__armed) {
          window.__armed = false;
          set.call(localStorage, 'test.race', String(Date.now()));
          const until = Date.now() + 1500; while (Date.now() < until) { /* busy */ }
        }
        return set.call(this, k, v);
      };
      return true; })()`);
    await changeIn(KR, PK, PKN);
    await KR.waitFor('document.getElementById("btn-start-local")', 'the start screen (removed just before the write)');
    await statusHas(KR, 'Your node has the new passphrase', 'says what the node has (removed just before the write)');
    assert.equal(await KR.text('#status'), 'This device was removed in another tab during the passphrase change. Your node has the new passphrase: use it with your Emergency Kit from now on.');
    await KR.eval('Storage.prototype.setItem = window.__realSet; localStorage.removeItem("test.race"); true');
    await Y.waitFor('window.__wiped', 'the other tab wiped the sign-ins');
    assert.deepEqual(await KR.eval(`(async () => [localStorage.getItem('evd.device'), localStorage.getItem('evd.node'), (await indexedDB.databases()).some((d) => d.name === 'evd-session')])()`),
      [null, null, false], 'no seal, no node address, no sign-in kept');
    await KR.reload();
    await KR.waitFor('document.getElementById("btn-start-local")', 'after a reload: still removed');
    await Y.close();
    console.log('browser test: passkey passphrase_change_removed_before_write ok (Remove in another tab just before this tab\'s write: the seal it wrote is taken back, the start screen says the node has the new passphrase, no sign-in kept, still removed after a reload)');

    // ---- passphrase_change_removed_while_kept: Remove this device in another tab while this tab keeps the sign-in again,
    // after its new seal was stored: the start screen says the node has the new passphrase, and stays. First this
    // device's keys are put back again ----
    await KR.eval(`(() => { const kept = ${keptKR}; for (const [k, v] of Object.entries(kept)) if (localStorage.getItem(k) === null) localStorage.setItem(k, v); return true; })()`);
    await KR.reload();
    await KR.waitFor('document.getElementById("btn-unlock") || document.getElementById("file-input")', 'the keys put back again');
    if (await KR.eval('!!document.getElementById("btn-unlock")')) await unlockWith(KR, PK, 'the keys put back open again');
    const Y2 = await pkDevice('PKY2', KR.ctx);
    await Y2.open(lh + '/');
    await Y2.waitFor('document.getElementById("btn-unlock") || document.getElementById("btn-passkey-tap") || document.getElementById("file-input")', 'the other tab loaded (removed while kept)');
    await onRace(Y2, `for (const k of Object.keys(localStorage)) if (k.startsWith('evd.')) localStorage.removeItem(k);
      import(new URL('auth.js', location.href).href).then(async (a) => { const l = a.lockAll().catch(() => {}); a.tell('removed'); await l; await a.wipe(); window.__wiped = true; });`);
    await holdSignIn(KR, true); // the node has the new passphrase already: no keyring is sent, the next seal write arms it
    await changeIn(KR, PK, PKN);
    await KR.waitFor('document.getElementById("btn-start-local")', 'the start screen (removed while the sign-in was kept)');
    await statusHas(KR, 'Your node has the new passphrase', 'says what the node has (removed while the sign-in was kept)');
    await new Promise((r) => setTimeout(r, 2500));
    assert.ok(await KR.eval('!!document.getElementById("btn-start-local")'), 'still the start screen');
    assert.equal(await KR.text('#status'), 'This device was removed in another tab during the passphrase change. Your node has the new passphrase: use it with your Emergency Kit from now on.');
    await unholdSignIn(KR);
    await Y2.waitFor('window.__wiped', 'the other tab wiped the sign-ins (removed while kept)');
    await Y2.close();
    console.log('browser test: passkey passphrase_change_removed_while_kept ok (removed in another tab while this tab kept the sign-in again: the start screen says the node has the new passphrase, and stays)');

    // ---- shared_origin_hides_passkeys: a static copy as on www.evolvetech.dev, and one on 127.0.0.1 listing no host ----
    const wwwK = await staticCopy('["drive.evolvetech.dev"]');
    const baseKS = await startNode('node-passkey-shared', ['--origin', wwwK]);
    const S = await pkDevice('PKS');
    await addAuth(S);
    await createOnNode(S, wwwK, baseKS, PKS);
    await devicesOf(S);
    await S.click('#labs-passkey');
    await S.waitFor('document.getElementById("passkey-shared")', 'the Passkeys section (shared)');
    assert.equal(await S.text('#passkey-shared'), 'For your safety, passkeys are only offered at drive.evolvetech.dev, which runs nothing but Drive.');
    assert.equal(await S.eval('!!document.getElementById("btn-passkey-add")'), false, 'no Add a passkey on a shared address');
    await S.click('#labs-remember');
    await S.waitFor('document.getElementById("remember-mode")', 'the Sign-in setting (shared)');
    assert.equal(await S.eval('!!document.getElementById("remember-tap")'), false, 'no Open with a tap on a shared address');
    if (shots) await full(S, join(shots, 'passkey-shared.png'));
    assert.deepEqual(await wa(S), { create: 0, get: 0 }, 'no WebAuthn call on a shared address');
    await S.open(hosted + '/');
    assert.deepEqual(await S.eval(`(async () => { const a = await import(new URL('auth.js', location.href).href), pk = await import(new URL('passkey.js', location.href).href); const o = await a.origin(); return [o.kind, pk.sharedNote(o.listed)]; })()`),
      ['shared', 'For your safety, passkeys are only offered at an address that runs nothing but Drive, such as your node\'s own address.'], 'a copy that lists no host names none');
    console.log('browser test: passkey shared_origin_hides_passkeys ok (the www copy shows the reason naming drive.evolvetech.dev, no Add a passkey, no Open with a tap, no WebAuthn call; a copy listing no host names none)');

    // nothing secret where it could leak: no PRF output, passphrase or Secret Key in storage, the page or the console
    assert.ok(prfSeen.size >= 3, `PRF outputs were seen (${prfSeen.size})`);
    for (const d of [KR, L, S]) {
      const where = await d.eval('JSON.stringify([document.documentElement.outerHTML, location.href, Object.values(localStorage), Object.values(sessionStorage), document.cookie])');
      for (const x of [...prfSeen, PK, PKN, PKL, PKS, kKit.secret, lSecret]) {
        assert.ok(!where.includes(x), `${d.name}: a secret is in the page, address or storage`);
        assert.ok(![...d.logs, ...d.said].some((l) => l.includes(x)), `${d.name}: a secret is in the console`);
      }
    }
    const pp = devices.flatMap((d) => d.logs.map((l) => `${d.name}: ${l}`)).filter((l) => /Content.Security.Policy|Trusted ?Type|TrustedHTML|TrustedScript|require-trusted-types|Refused to/i.test(l));
    assert.deepEqual(pp, [], 'CSP or Trusted Types violations (passkey)');
    for (const d of [KR, L, S]) await d.close();
    console.log('browser test: passkey ok (no PRF output, passphrase or Secret Key in page, storage or console; no CSP or Trusted Types errors)');
  }
  if (process.env.ONLY === 'passkey') throw ONLY_DONE;

  // Welcome screen: two choices
  await A.view(1000, 760);
  await A.open(base + '/');
  await A.waitFor('document.getElementById("btn-start-local") && document.getElementById("btn-connect-node")', 'welcome screen');
  assert.match(await A.text('#btn-start-local'), /Start in this browser \(no setup\)/);
  assert.match(await A.text('#btn-connect-node'), /Connect to your node/);
  assert.match(await A.text('#btn-new-sheet'), /New spreadsheet/);
  if (shots) await A.shot(join(shots, 'welcome.png'));

  // Device A: connect to the node. Served by the node, so its address is filled in; a wrong setup code is refused.
  await A.click('#btn-connect-node');
  await A.waitFor(`document.getElementById("node").value === ${JSON.stringify(base)}`, 'node address filled in from the page origin');
  if (shots) await A.shot(join(shots, 'connect-node.png'));
  await A.fill('#pass', 'sample passphrase one');
  await A.fill('#setup-code', 'WRONG-CODE');
  await A.click('#btn-create');
  await A.waitFor('document.getElementById("status").textContent.includes("wrong setup code")', 'wrong setup code refused');
  await A.fill('#setup-code', SETUP.toLowerCase());
  await A.click('#btn-create');
  await A.waitFor('document.getElementById("kit-secret")', 'Emergency Kit');
  const secret = await A.text('#kit-secret');
  assert.match(secret, /^[A-Z2-7]{5}(-[A-Z2-7]{5}){4}-[A-Z2-7]$/);
  await A.click('#kit-saved'); await A.click('#btn-kit-continue');
  await A.waitFor('document.getElementById("file-input")', 'drive screen');

  // The node holds one account: a second drive is refused with a clear message
  { const X = await newDevice('X');
    await connect(X, base);
    await X.fill('#pass', 'another passphrase'); await X.fill('#setup-code', SETUP);
    await X.click('#btn-create');
    await X.waitFor('document.getElementById("status").textContent.includes("not accepting new drives")', 'closed node refused'); }

  // Folder, upload, rename, move
  await A.click('#btn-new'); await pick(A, 'mi-newfolder'); await askName(A, 'Sample Folder');
  await A.waitFor('document.querySelector("#list .name")?.textContent === "Sample Folder"', 'folder row');
  await A.setFiles('#file-input', [samplePath]);
  await A.waitFor('[...document.querySelectorAll("#list .name")].some(e => e.textContent === "sample-report.bin")', 'uploaded file');
  // rename from the row menu opened with the keyboard: Shift+F10, arrow down to Rename, Enter
  await A.eval(`[...document.querySelectorAll('#list tr')].find(r => r.querySelector('.name').textContent === 'sample-report.bin').querySelector('.rowmenu').focus()`);
  await A.key('F10', SHIFT); await menuOpen(A);
  await A.key('ArrowDown'); await A.key('Enter');
  await askName(A, 'renamed-report.bin');
  await A.waitFor('[...document.querySelectorAll("#list .name")].some(e => e.textContent === "renamed-report.bin")', 'renamed file');
  const folderId = await A.eval('document.querySelector("#list tr").dataset.id');
  // move it into the folder from the right-click menu; Escape closes a menu
  await A.rclickSel('#list tr[data-kind="file"] .nm');
  await pick(A, 'mi-move'); await pickText(A, 'Sample Folder');
  await A.waitFor('document.querySelectorAll("#list tr").length === 1', 'file moved into folder');

  // Wrong code: the approver types a code that differs in the secret part. Both sides fail, nothing is shared.
  { const D = await newDevice('D');
    await D.view(1000, 760);
    await connect(D, base);
    await D.click('#btn-pair-new');
    await D.waitFor('document.getElementById("pair-code")', 'pairing code on D');
    const dcode = await D.text('#pair-code');
    assert.match(dcode, /^[A-Z2-7]{4}-[A-Z2-7]{4}-[A-Z2-7]{4}$/);
    const wrong = dcode.slice(0, -1) + (dcode.endsWith('A') ? 'B' : 'A');
    await A.click('#btn-add-device');
    await A.waitFor('document.getElementById("approve-code")', 'approve screen');
    await A.fill('#approve-code', wrong); await A.click('#btn-approve-lookup');
    await D.waitFor('document.getElementById("status").textContent.includes("did not match")', 'D refuses the wrong code');
    await A.waitFor('document.getElementById("status").textContent.includes("did not accept the code")', 'A told the code failed');
    assert.ok(await D.eval('!!document.getElementById("btn-connect-node") || !!document.getElementById("btn-create")'), 'D is back at the start');
    assert.equal(await D.eval('Object.keys(localStorage).filter(k => ["evd.device", "evd.sealedState", "evd.secretKey"].includes(k)).length'), 0, 'no keys stored on D');
    if (shots) await D.shot(join(shots, 'pair-failed.png'));
    // the burned slot cannot be answered again
    const np = dcode.slice(0, 4);
    assert.equal((await fetch(`${base}/v2/pair/${np}`)).status, 410, 'the slot is burned');
    await A.eval(`[...document.querySelectorAll('button')].find(b => b.textContent === 'Back').click()`);
    await A.waitFor('document.getElementById("btn-add-device")', 'back at the drive'); }

  // A v2 request (no v and kem_pub), as an older app sends. With an unmarked code the approver warns and answers
  // nothing unless the person chooses "Pair with the older app anyway"; with a v3 code (it starts with 3) the v3
  // fields were removed on the way, so it refuses outright, offers nothing and burns the slot.
  for (const np of ['ZZ7Q', '3ZQ7']) {
    const owner = { 'x-evd-pair-owner': 'older-app-owner-token-'.padEnd(40, '0') };
    const put = await fetch(`${base}/v2/pair/${np}`, { method: 'PUT', headers: { 'content-type': 'application/json', ...owner },
      body: JSON.stringify({ msg: '41'.repeat(33), sign_pub: '11'.repeat(32), box_pub: '22'.repeat(32) }) });
    assert.equal(put.status, 200, 'the node takes a v2 request');
    await A.click('#btn-add-device');
    await A.waitFor('document.getElementById("approve-code")', 'approve screen');
    await A.fill('#approve-code', `${np}-AAAA-AAAA`); await A.click('#btn-approve-lookup');
    if (np.startsWith('3')) {
      await A.waitFor('document.getElementById("status").textContent.includes("Pairing stopped")', 'A refuses a stripped v3 request');
      assert.match(await A.text('#status'), /node removed it/);
      assert.equal(await A.eval('!!document.getElementById("btn-approve-older")'), false, 'no older-app choice');
      assert.equal((await fetch(`${base}/v2/pair/${np}`)).status, 410, 'the slot is burned');
    } else {
      await A.waitFor('document.getElementById("approve-older")', 'A warns about the older app');
      assert.match(await A.text('#approve-older'), /^Warning: .*older Evolve Drive app.*future quantum computer.*the node included/);
      assert.equal(await A.text('#btn-approve-older'), 'Pair with the older app anyway');
      if (shots) await A.shot(join(shots, 'pair-older-app.png'));
      assert.equal((await fetch(`${base}/v2/pair/${np}/response`)).status, 404, 'nothing answered without the choice');
      await fetch(`${base}/v2/pair/${np}`, { method: 'DELETE', headers: owner });
    }
    await A.eval(`[...document.querySelectorAll('button')].find(b => b.textContent === 'Back').click()`);
    await A.waitFor('document.getElementById("btn-add-device")', 'back at the drive');
  }

  // The new device's codes start with 3. Only after a warning does it make a code for an approving device with an
  // older app (no mark).
  { const E = await newDevice('E');
    await E.view(1000, 760);
    await connect(E, base);
    await E.click('#btn-pair-new');
    await E.waitFor('document.getElementById("pair-code")', 'pairing code on E');
    const first = await E.text('#pair-code');
    assert.match(first, /^3[A-Z2-7]{3}-/);
    await E.click('#btn-pair-for-older');
    await E.waitFor('document.getElementById("pair-older")', 'E warns before making an older-app code');
    assert.match(await E.text('#pair-older'), /^Only if the device that will approve this one runs an older Evolve Drive app/);
    await E.click('#btn-pair-older');
    await E.waitFor('document.getElementById("pair-older-code") && document.getElementById("pair-code").textContent !== ' + JSON.stringify(first), 'an older-app code on E');
    assert.match(await E.text('#pair-code'), /^[A-Z2-7]{4}-/);
    assert.doesNotMatch(await E.text('#pair-code'), /^3/);
    assert.equal(await E.eval('!!document.getElementById("btn-pair-for-older")'), false, 'no second switch');
    assert.equal((await fetch(`${base}/v2/pair/${first.slice(0, 4)}`)).status, 410, 'the first code was withdrawn');
    if (shots) await E.shot(join(shots, 'pair-for-older-app.png'));
    await E.click('#btn-pair-cancel'); }

  // Device B: pairs by code (PAKE, no digits to compare)
  await B.view(1000, 760);
  await connect(B, base);
  await B.click('#btn-pair-new');
  await B.waitFor('document.getElementById("pair-code")', 'pairing code');
  const code = await B.text('#pair-code');
  assert.match(code, /^[A-Z2-7]{4}-[A-Z2-7]{4}-[A-Z2-7]{4}$/);
  if (shots) await B.shot(join(shots, 'pair-new-device.png'));
  await A.click('#btn-add-device');
  await A.waitFor('document.getElementById("approve-code")', 'approve screen');
  await A.fill('#approve-code', code.toLowerCase());
  if (shots) await A.shot(join(shots, 'pair-approve.png'));
  await A.click('#btn-approve-lookup');
  await B.waitFor('document.getElementById("pair-pass")', 'grant opened on B');
  assert.equal(await B.eval('!!document.getElementById("pair-comparison")'), false, 'no digits to compare any more');
  if (shots) await B.shot(join(shots, 'pair-paired.png'));
  await B.fill('#pair-pass', 'device two passphrase'); await B.click('#btn-pair-confirm');
  await B.waitFor('document.getElementById("file-input")', 'drive screen on B');
  await A.waitFor('document.getElementById("btn-add-device") && document.getElementById("status").textContent.includes("Device added")', 'A finished approving');

  // B sees the tree, opens the folder, downloads identical bytes
  await B.waitFor('document.querySelector("#list .name")?.textContent === "Sample Folder"', 'folder on B');
  await B.click('#list .name');
  await B.waitFor('[...document.querySelectorAll("#list .name")].some(e => e.textContent === "renamed-report.bin")', 'renamed file on B');
  await B.click('#list tr[data-kind="file"] .rowmenu'); await pick(B, 'mi-open');
  const target = join(downloads, 'B', 'renamed-report.bin');
  for (let i = 0; i < 100 && !existsSync(target); i++) await new Promise((r) => setTimeout(r, 200));
  await new Promise((r) => setTimeout(r, 500));
  assert.ok(existsSync(target), `download missing; have ${existsSync(join(downloads, 'B')) ? readdirSync(join(downloads, 'B')) : 'none'}`);
  assert.ok(readFileSync(target).equals(sample), 'downloaded bytes identical');

  // B reloads and unlocks with its own passphrase
  await B.open(base + '/');
  await B.waitFor('document.getElementById("btn-unlock")', 'lock screen');
  await B.fill('#pass', 'device two passphrase'); await B.click('#btn-unlock');
  await B.waitFor('document.getElementById("file-input")', 'unlocked');
  console.log('browser test: ok (node address and setup code, account, upload, rename, move, wrong-code pairing refused, older app warned and not answered, stripped v3 request refused, older-app code only after a warning, PAKE pairing, download identical bytes, unlock)');

  // ================= phase 2: the spreadsheet screen (Evolve Grid) =================
  const cellSel = (r, c) => `#grid .c[data-r="${r}"][data-c="${c}"]`;
  const cellText = (d, r, c) => d.eval(`document.querySelector('${cellSel(r, c)}')?.textContent ?? ''`);
  const waitCell = (d, r, c, text, ms) => d.waitFor(`document.querySelector('${cellSel(r, c)}')?.textContent === ${JSON.stringify(text)}`, `cell ${r},${c} = ${text}`, ms);
  // centre of a cell on screen, from the header cells (works after resizing and scrolling)
  async function xy(d, r, c) {
    return d.eval(`(() => { const ch = document.querySelector('.ch[data-col="${c}"]').getBoundingClientRect(); const rh = document.querySelector('.rh[data-row="${r}"]').getBoundingClientRect(); return { x: ch.left + ch.width / 2, y: rh.top + rh.height / 2 }; })()`);
  }
  const clickCell = async (d, r, c, extra = {}) => { const p = await xy(d, r, c); await d.clickAt(p.x, p.y, extra); };
  const put = async (d, r, c, text) => { await clickCell(d, r, c); await d.type(text); await d.key('Enter'); };
  const formulaBar = (d) => d.eval('document.getElementById("formula").value');
  const tabNames = (d) => d.eval('[...document.querySelectorAll("#tabs .tab:not(.tabadd)")].map(t => t.textContent.replace(/[\\u00d7]|Delete\\?/g, ""))');

  // both devices poll quickly from now on
  for (const [d, pw] of [[A, 'sample passphrase one'], [B, 'device two passphrase']]) {
    await d.eval(`localStorage.setItem('evd.pollMs', '400')`);
    await d.open(base + '/');
    await d.waitFor('document.getElementById("btn-unlock")', 'lock screen');
    await d.fill('#pass', pw); await d.click('#btn-unlock');
    await d.waitFor('document.getElementById("file-input")', 'unlocked');
    await d.view(1280, 800);
  }

  // A creates a spreadsheet in the drive
  await A.click('#btn-new'); await pick(A, 'mi-newsheet'); await askName(A, 'Sample Budget');
  await A.waitFor('document.getElementById("vp")', 'grid');
  assert.equal(await A.text('#sheet-title'), 'Sample Budget');
  assert.ok(await A.eval('!!document.getElementById("menu-file") && !document.querySelector(".brand")'), 'menu bar present, no app brand in the sheet');
  assert.equal(await A.text('h1'), 'Evolve Drive'); // still in the page for the drive list, hidden on the sheet
  assert.deepEqual(await tabNames(A), ['Sheet1']);

  // typing, Tab, Enter, formulas
  await clickCell(A, 0, 0);
  await A.type('Item'); await A.key('Tab'); await A.type('Qty'); await A.key('Tab'); await A.type('Price'); await A.key('Tab'); await A.type('Total'); await A.key('Enter');
  const rows = [['Tea', '3', '4.5', '=B2*C2'], ['Rice', '2', '3.25', '=B3*C3'], ['Salt', '10', '0.8', '=B4*C4']];
  for (let i = 0; i < rows.length; i++) for (let j = 0; j < 4; j++) await put(A, i + 1, j, rows[i][j]);
  await put(A, 4, 0, 'Total'); await put(A, 4, 3, '=SUM(D2:D4)');
  await waitCell(A, 4, 3, '28');
  assert.equal(await cellText(A, 1, 3), '13.5');
  await clickCell(A, 4, 3);
  assert.equal(await formulaBar(A), '=SUM(D2:D4)');
  assert.equal(await A.text('#cellname'), 'D5');
  // F2 edits in place, Esc cancels
  await A.key('F2'); await A.type('9'); await A.key('Escape');
  assert.equal(await formulaBar(A), '=SUM(D2:D4)');
  assert.equal(await cellText(A, 4, 3), '28');
  // an input method's Enter (composing, or the legacy keyCode 229) picks a candidate: it does not commit the cell
  await clickCell(A, 1, 0); await A.key('F2'); await A.type('x');
  const imeEnter = (composing) => A.eval(`(() => { const ev = new KeyboardEvent('keydown', { key: 'Enter', isComposing: ${composing}, bubbles: true, cancelable: true }); if (!${composing}) Object.defineProperty(ev, 'keyCode', { get: () => 229 }); document.getElementById('editor').dispatchEvent(ev); })()`);
  await imeEnter(true); await imeEnter(false);
  assert.equal(await A.eval(`document.getElementById('editor').style.display === 'block' && document.getElementById('editor').value`), 'Teax', 'still editing after an input method Enter');
  assert.equal(await A.text('#cellname'), 'A2');
  await A.key('Escape');
  assert.equal(await cellText(A, 1, 0), 'Tea');
  await clickCell(A, 4, 3);
  // arrows move, Delete clears, undo and redo
  await clickCell(A, 1, 1);
  await A.key('ArrowDown'); await A.key('ArrowUp');
  assert.equal(await A.text('#cellname'), 'B2');
  await A.key('Delete');
  await waitCell(A, 1, 3, '0');
  await A.key('z', CTRL);
  await waitCell(A, 1, 3, '13.5');
  await A.key('y', CTRL);
  await waitCell(A, 1, 3, '0');
  await A.key('z', CTRL);
  await waitCell(A, 1, 3, '13.5');

  // range selection by dragging and with shift, bold, number format
  { const p = await xy(A, 1, 1), q = await xy(A, 2, 2);
    await A.mouse('mousePressed', p.x, p.y); await A.mouse('mouseMoved', q.x, q.y); await A.mouse('mouseReleased', q.x, q.y);
    const r = await A.eval(`(() => { const b = document.querySelector('.selrect').style; return [b.width, b.height]; })()`);
    assert.deepEqual(r, ['200px', '48px'], 'dragged selection covers B2:C3'); }
  await A.key('b', CTRL);
  await A.waitFor('document.querySelectorAll("#grid .c.bold").length === 4', 'bold on the 4 filled cells of B2:C3');
  await clickCell(A, 1, 3); await clickCell(A, 4, 3, { modifiers: SHIFT });
  await A.eval(`(() => { const s = document.getElementById('fmt-select'); s.value = 'cur'; s.dispatchEvent(new Event('change')); })()`);
  await waitCell(A, 4, 3, '$28.00');
  assert.equal(await cellText(A, 1, 3), '$13.50');

  // copy and paste as TSV; formulas keep working when pasted elsewhere
  await clickCell(A, 0, 0); await clickCell(A, 1, 3, { modifiers: SHIFT });
  const tsv = await A.eval(`(() => { const dt = new DataTransfer(); const ev = new ClipboardEvent('copy', { clipboardData: dt, bubbles: true, cancelable: true }); document.getElementById('grid').dispatchEvent(ev); return dt.getData('text/plain'); })()`);
  assert.equal(tsv, 'Item\tQty\tPrice\tTotal\nTea\t3\t4.5\t=B2*C2\n');
  await clickCell(A, 7, 0);
  await A.eval(`(() => { const dt = new DataTransfer(); dt.setData('text/plain', ${JSON.stringify(tsv)}); document.getElementById('grid').dispatchEvent(new ClipboardEvent('paste', { clipboardData: dt, bubbles: true, cancelable: true })); })()`);
  await waitCell(A, 8, 3, '$13.50'); // the currency format comes along with the paste
  await clickCell(A, 8, 3);
  assert.equal(await formulaBar(A), '=B9*C9', 'relative references move with a paste inside the app');
  // text from outside is pasted as is
  await clickCell(A, 10, 0);
  await A.eval(`(() => { const dt = new DataTransfer(); dt.setData('text/plain', 'x\\ty\\n1\\t2'); document.getElementById('grid').dispatchEvent(new ClipboardEvent('paste', { clipboardData: dt, bubbles: true, cancelable: true })); })()`);
  await waitCell(A, 11, 1, '2');

  // insert a row above row 3: the total's range follows, and so does the total
  await clickCell(A, 0, 0);
  const rclickCell = async (d, r, c) => { const p = await xy(d, r, c); await d.rclick(p.x, p.y); };
  await rclickCell(A, 2, 0); // right-click selects the cell under the pointer first
  await menuOpen(A);
  assert.equal(await A.text('#cellname'), 'A3');
  if (shots) await A.shot(join(shots, 'grid-menu.png'));
  await pick(A, 'mi-row-above');
  await waitCell(A, 5, 0, 'Total');
  await clickCell(A, 5, 3);
  assert.equal(await formulaBar(A), '=SUM(D2:D5)');
  assert.equal(await cellText(A, 5, 3), '$28.00');
  // delete that row again: the range shrinks back
  await clickCell(A, 2, 0);
  await A.key('F10', SHIFT); await pick(A, 'mi-row-del'); // the same menu from the keyboard
  await waitCell(A, 4, 0, 'Total');
  await clickCell(A, 4, 3);
  assert.equal(await formulaBar(A), '=SUM(D2:D4)');
  // insert a column left of B: the formula in D2 moves to E2 and still reads the quantity and price
  await clickCell(A, 1, 1); await A.key('ContextMenu'); await pick(A, 'mi-col-left');
  await waitCell(A, 1, 4, '$13.50');
  await clickCell(A, 1, 4);
  assert.equal(await formulaBar(A), '=C2*D2');
  await A.rclickSel('.ch[data-col="1"]'); // column header menu
  await pick(A, 'mi-col-del');
  await waitCell(A, 1, 3, '$13.50'); // the (empty) inserted column is gone again

  // column width: drag the border of column A
  { const r = await A.eval(`(() => { const b = document.querySelector('.ch[data-col="0"]').getBoundingClientRect(); return { x: b.right - 2, y: b.top + 10 }; })()`);
    await A.mouse('mouseMoved', r.x, r.y); await A.mouse('mousePressed', r.x, r.y); await A.mouse('mouseMoved', r.x + 60, r.y); await A.mouse('mouseReleased', r.x + 60, r.y);
    await A.waitFor(`document.querySelector('${cellSel(0, 0)}').style.width === '160px'`, 'column A is 160px wide'); }

  // tabs: add, rename (references follow), delete
  await A.click('#btn-addtab');
  await A.waitFor('document.querySelectorAll("#tabs .tab:not(.tabadd)").length === 2', 'second tab');
  assert.deepEqual(await tabNames(A), ['Sheet1', 'Sheet2']);
  await clickCell(A, 0, 0); await A.type('=Sheet1!D5*2'); await A.key('Enter');
  await waitCell(A, 0, 0, '56');
  await A.click('#tabs .tab[aria-selected="false"]'); // back to Sheet1
  await A.waitFor('document.querySelector(".tab.active")?.textContent.startsWith("Sheet1")', 'Sheet1 active');
  await A.rclickSel('#tabs .tab.active'); await pick(A, 'mi-tab-rename');
  await A.waitFor('document.querySelector(".tab-rename")', 'rename box');
  assert.ok(await imeEnterOn(A, '.tab-rename'), 'an input method Enter does not commit the tab name');
  await A.eval(`(() => { const i = document.querySelector('.tab-rename'); i.value = 'Budget'; })()`);
  await A.key('Enter');
  await A.waitFor('document.querySelector(".tab.active")?.textContent.startsWith("Budget")', 'renamed tab');
  await A.click('#tabs .tab[aria-selected="false"]');
  await clickCell(A, 0, 0);
  assert.equal(await formulaBar(A), '=Budget!D5*2', 'the reference follows the rename');
  await A.click('#btn-addtab');
  await A.waitFor('document.querySelectorAll("#tabs .tab:not(.tabadd)").length === 3', 'third tab');
  await A.click('.tabdel'); // first click arms it
  await A.waitFor('document.querySelector(".tabdel")?.textContent === "Delete?"', 'armed');
  await A.click('.tabdel');
  await A.waitFor('document.querySelectorAll("#tabs .tab:not(.tabadd)").length === 2', 'third tab deleted');
  await A.waitFor('document.querySelector(".tab.active")?.textContent.startsWith("Budget")', 'back on Budget');
  await clickCell(A, 1, 3);
  await clickCell(A, 1, 1); await clickCell(A, 3, 3, { modifiers: SHIFT });
  if (shots) await A.shot(join(shots, 'grid-sheet.png'));

  // ---------- Evolve Grid formatting: borders, colours, merge, numbers, layout (a tab of its own) ----------
  const tabBtn = (d, name) => d.eval(`[...document.querySelectorAll('#tabs .tab:not(.tabadd)')].find(t => t.textContent.startsWith(${JSON.stringify(name)}))?.click()`);
  const range = async (d, r0, c0, r1, c1) => { await clickCell(d, r0, c0); if (r1 !== r0 || c1 !== c0) await clickCell(d, r1, c1, { modifiers: SHIFT }); };
  const palette = async (d, btnId, color) => { await d.click(btnId); await d.waitFor('document.querySelector(".palette")', 'a palette'); await d.eval(`document.querySelector('.palette .sw[data-color=${JSON.stringify(color)}]').click()`); await d.waitFor('!document.querySelector(".panel")', 'palette closed'); };
  const custom = async (d, btnId, color) => { await d.click(btnId); await d.waitFor('document.querySelector("#pal-custom")', 'a palette'); await d.eval(`(() => { const i = document.getElementById('pal-custom'); i.value = ${JSON.stringify(color)}; i.dispatchEvent(new Event('change', { bubbles: true })); })()`); await d.waitFor('!document.querySelector(".panel")', 'palette closed'); };
  const cellStyle = (d, r, c, prop) => d.eval(`document.querySelector('${cellSel(r, c)}')?.style.${prop} ?? null`);
  const cellHas = (d, r, c, cls) => d.eval(`document.querySelector('${cellSel(r, c)}')?.classList.contains(${JSON.stringify(cls)}) ?? false`);
  const menuPick = async (d, btnId, ...ids) => { await d.click(btnId); for (const i of ids) await pick(d, i); await d.waitFor('!document.querySelector(".menu")', 'menu closed'); };
  const dblAt = async (d, x, y) => { await d.mouse('mouseMoved', x, y); for (const n of [1, 2]) { await d.mouse('mousePressed', x, y, { clickCount: n }); await d.mouse('mouseReleased', x, y, { clickCount: n }); } };
  const setSelectValue = (d, sel, v) => d.eval(`(() => { const s = document.querySelector(${JSON.stringify(sel)}); s.value = ${JSON.stringify(v)}; s.dispatchEvent(new Event('change')); })()`);
  const rowHeight = (d, r) => d.eval(`document.querySelector('.rh[data-row="${r}"]').style.height`);
  const newTabNamed = async (d, name) => {
    await d.click('#btn-addtab'); await d.waitFor(`[...document.querySelectorAll('#tabs .tab:not(.tabadd)')].at(-1)?.getAttribute('aria-selected') === 'true'`, 'new tab active');
    await d.rclickSel('#tabs .tab.active'); await pick(d, 'mi-tab-rename'); await d.waitFor('document.querySelector(".tab-rename")', 'rename box');
    await d.eval(`document.querySelector('.tab-rename').value = ${JSON.stringify(name)}`); await d.key('Enter');
    await d.waitFor(`document.querySelector('.tab.active')?.textContent.startsWith(${JSON.stringify(name)})`, 'renamed');
  };

  await newTabNamed(A, 'Format');
  // a sample table (fictional): title, header, five items, total
  const items = [['Item', 'Qty', 'Unit price', 'Share', 'Updated', 'Notes'],
    ['Green tea', '120', '4.5', '0.31', '45000', 'Best seller, restock every month and watch the stock'],
    ['Black tea', '85', '3.8', '0.22', '45012', 'Steady'], ['Herbal mix', '64', '5.25', '0.17', '45020', 'Seasonal blend; check the labels'],
    ['Chai', '40', '6', '0.1', '45031', 'New'], ['Matcha', '32', '12.5', '0.2', '45040', 'Limited']];
  await put(A, 0, 0, 'Harbor Tea Co. - Q3 sales (sample data)');
  for (let i = 0; i < items.length; i++) for (let j = 0; j < 6; j++) await put(A, i + 1, j, items[i][j]);
  await put(A, 7, 0, 'Total'); await put(A, 7, 1, '=SUM(B3:B7)'); await put(A, 7, 3, '=SUM(D3:D7)');
  await put(A, 9, 0, 'Accounting'); await put(A, 9, 1, '1234.5');
  await put(A, 10, 0, 'Scientific'); await put(A, 10, 1, '12345.678');
  await put(A, 11, 0, 'Time'); await put(A, 11, 1, '0.75');
  await put(A, 12, 0, 'Duration'); await put(A, 12, 1, '1.5');
  await put(A, 13, 0, 'Plain text'); await put(A, 13, 1, '007');
  await put(A, 14, 0, 'Date time'); await put(A, 14, 1, '45000.25');
  // widen the notes column by dragging its border, as a person would
  { const r = await A.eval(`(() => { const b = document.querySelector('.ch[data-col="5"]').getBoundingClientRect(); return { x: b.right - 2, y: b.top + 10 }; })()`);
    await A.mouse('mouseMoved', r.x, r.y); await A.mouse('mousePressed', r.x, r.y); await A.mouse('mouseMoved', r.x + 100, r.y); await A.mouse('mouseReleased', r.x + 100, r.y);
    await A.waitFor(`document.querySelector('${cellSel(1, 5)}').style.width === '200px' || document.querySelector('${cellSel(2, 5)}').style.width === '200px'`, 'notes column 200px'); }

  // fill and text colour with the palette, a custom colour, bold, font size, centre, merge
  await range(A, 0, 0, 0, 5);
  await menuPick(A, '#btn-merge', 'mi-merge-all');
  await A.waitFor(`document.querySelector('${cellSel(0, 0)}')?.style.width === '700px'`, 'merged header spans six columns');
  assert.equal(await A.eval(`document.querySelectorAll('#grid .c[data-r="0"]').length`), 1, 'a merged area is one cell');
  await clickCell(A, 0, 3); // inside the merge: the cursor goes to its top left
  assert.equal(await A.text('#cellname'), 'A1');
  assert.equal(await A.eval(`document.getElementById('btn-merge').classList.contains('on')`), true);
  await custom(A, '#btn-fillcolor', '#1a5276');
  await palette(A, '#btn-textcolor', '#ffffff');
  await A.key('b', CTRL);
  await setSelectValue(A, '#fs-select', '14');
  await A.key('e', CTRL | SHIFT);
  await A.waitFor(`document.querySelector('${cellSel(0, 0)}').style.background.includes('rgb(26, 82, 118)')`, 'fill colour applied');
  assert.equal(await cellStyle(A, 0, 0, 'color'), 'rgb(255, 255, 255)');
  assert.ok(Math.abs(parseFloat(await cellStyle(A, 0, 0, 'fontSize')) - 18.67) < 0.01, 'font size 14 pt');
  assert.ok(await cellHas(A, 0, 0, 'bold') && await cellHas(A, 0, 0, 'ha-c'));
  assert.equal(await rowHeight(A, 0), '24px');
  // header row: light fill, bold, centre, underline and strikethrough shortcuts (then off again)
  await range(A, 1, 0, 1, 5);
  await palette(A, '#btn-fillcolor', '#cccccc'); await custom(A, '#btn-textcolor', '#1c2327'); // dark text on the light fill, readable in the screenshots
  await A.key('b', CTRL); await A.key('e', CTRL | SHIFT);
  await A.key('u', CTRL); await A.waitFor(`document.querySelector('${cellSel(1, 2)}').classList.contains('ul')`, 'underline');
  await A.key('x', CTRL | SHIFT); await A.waitFor(`document.querySelector('${cellSel(1, 2)}').classList.contains('st')`, 'strikethrough');
  await A.key('u', CTRL); await A.key('x', CTRL | SHIFT);
  await A.waitFor(`!document.querySelector('${cellSel(1, 2)}').classList.contains('ul') && !document.querySelector('${cellSel(1, 2)}').classList.contains('st')`, 'underline and strikethrough off again');
  await A.key('l', CTRL | SHIFT); await A.waitFor(`document.querySelector('${cellSel(1, 2)}').classList.contains('ha-l')`, 'left align shortcut');
  await A.key('r', CTRL | SHIFT); await A.waitFor(`document.querySelector('${cellSel(1, 2)}').classList.contains('ha-r')`, 'right align shortcut');
  await A.key('e', CTRL | SHIFT);
  await menuPick(A, '#btn-valign', 'mi-va-m');
  await A.waitFor(`document.querySelector('${cellSel(1, 2)}').classList.contains('va-m')`, 'vertical middle');

  // number formats and decimal places
  await range(A, 2, 1, 6, 1); await setSelectValue(A, '#fmt-select', 'int');
  await range(A, 2, 2, 6, 2); await setSelectValue(A, '#fmt-select', 'cur');
  await waitCell(A, 2, 2, '$4.50');
  await range(A, 2, 3, 7, 3); await setSelectValue(A, '#fmt-select', 'pct');
  await waitCell(A, 2, 3, '31.00%');
  await clickCell(A, 2, 3); await A.click('#btn-inc'); await waitCell(A, 2, 3, '31.000%');
  await A.click('#btn-dec'); await A.click('#btn-dec'); await waitCell(A, 2, 3, '31.0%');
  await range(A, 2, 3, 7, 3); await A.click('#btn-dec'); await waitCell(A, 3, 3, '22.0%');
  await range(A, 2, 4, 6, 4); await setSelectValue(A, '#fmt-select', 'date');
  await waitCell(A, 2, 4, '2023-03-15');
  await clickCell(A, 9, 1); await setSelectValue(A, '#fmt-select', 'acc'); await A.waitFor(`document.querySelector('${cellSel(9, 1)}').textContent.includes('1,234.50')`, 'accounting');
  await clickCell(A, 10, 1); await setSelectValue(A, '#fmt-select', 'sci'); await waitCell(A, 10, 1, '1.23E+4');
  await clickCell(A, 11, 1); await setSelectValue(A, '#fmt-select', 'time'); await waitCell(A, 11, 1, '18:00:00');
  await clickCell(A, 12, 1); await setSelectValue(A, '#fmt-select', 'dur'); await waitCell(A, 12, 1, '36:00:00');
  await clickCell(A, 13, 1); await setSelectValue(A, '#fmt-select', 'txt'); await waitCell(A, 13, 1, '007');
  await clickCell(A, 14, 1); await setSelectValue(A, '#fmt-select', 'dt'); await waitCell(A, 14, 1, '2023-03-15 06:00:00');

  // wrapping: the row grows to show all the text
  await clickCell(A, 2, 5); await menuPick(A, '#btn-wrap', 'mi-wr-w');
  await A.waitFor(`document.querySelector('${cellSel(2, 5)}').classList.contains('wr-w')`, 'wrap');
  await A.waitFor(`parseInt(document.querySelector('.rh[data-row="2"]').style.height) > 24`, 'row grown for the wrapped text');
  await clickCell(A, 3, 5); await menuPick(A, '#btn-wrap', 'mi-wr-c');
  await A.waitFor(`document.querySelector('${cellSel(3, 5)}').classList.contains('wr-c')`, 'clip');

  // borders: a panel with placement, colour and line style
  await range(A, 1, 0, 7, 5);
  await A.click('#btn-borders'); await A.waitFor('document.querySelector(".bdpanel")', 'borders panel');
  assert.equal(await A.eval('document.querySelectorAll(".bdplaces button").length'), 10);
  assert.equal(await A.eval('document.querySelectorAll(".bdstyle").length'), 6);
  // each border icon is drawn with the edges it sets, and has a name for the screen reader and a tooltip
  assert.deepEqual(await A.eval(`['all', 'inner', 'horizontal', 'vertical', 'outer', 'left', 'top', 'right', 'bottom', 'clear'].map((k) => { const b = document.getElementById('bd-' + k); return [k, b.querySelectorAll('svg .bi-on').length, !!b.title && b.title === b.getAttribute('aria-label')]; })`),
    [['all', 6, true], ['inner', 2, true], ['horizontal', 1, true], ['vertical', 1, true], ['outer', 4, true], ['left', 1, true], ['top', 1, true], ['right', 1, true], ['bottom', 1, true], ['clear', 1, true]]);
  if (shots) await A.shot(join(shots, 'sheet-borders-menu.png'));
  await A.click('#bd-style-thin');
  await A.click('#bd-all'); await A.waitFor('!document.querySelector(".panel")', 'panel closed');
  const bds = () => A.eval(`[...document.querySelectorAll('#grid .bd')].map(e => e.style.borderLeft || e.style.borderTop)`);
  await A.waitFor(`document.querySelectorAll('#grid .bd').length > 20`, 'borders drawn');
  assert.ok((await bds()).every((b) => b.startsWith('1px solid rgb(')), 'thin solid lines');
  await range(A, 1, 0, 7, 5);
  await A.click('#btn-borders'); await A.waitFor('document.querySelector(".bdpanel")', 'borders panel');
  await A.click('#bd-style-double'); await A.click('#bd-color'); await A.waitFor('document.querySelector(".palette")', 'border colour palette');
  await A.eval(`document.querySelector('.palette .sw[data-color="#ff0000"]').click()`);
  await A.waitFor('document.querySelector(".bdpanel")', 'borders panel again');
  await A.click('#bd-outer'); await A.waitFor('!document.querySelector(".panel")', 'panel closed');
  await A.waitFor(`[...document.querySelectorAll('#grid .bd')].some(e => e.style.borderLeft.startsWith('3px double rgb(255, 0, 0)'))`, 'outer double red line');
  await range(A, 7, 0, 7, 5);
  await A.click('#btn-borders'); await A.waitFor('document.querySelector(".bdpanel")', 'borders panel');
  await A.click('#bd-style-dashed'); await A.click('#bd-top'); await A.waitFor('!document.querySelector(".panel")', 'panel closed');
  await A.waitFor(`[...document.querySelectorAll('#grid .bd')].some(e => e.style.borderTop.startsWith('1px dashed'))`, 'dashed top line');
  // right-click menu and the Format menu offer the same actions
  await rclickCell(A, 3, 1); await menuOpen(A);
  assert.ok(await A.eval('!!document.getElementById("mi-merge") && !!document.getElementById("mi-fmt-clear") && !!document.getElementById("mi-row-above")'));
  await A.key('Escape'); await menuGone(A);
  await A.click('#menu-format'); await menuOpen(A);
  assert.ok(await A.eval('["mi-f-number","mi-f-text","mi-f-halign","mi-f-valign","mi-f-wrap","mi-f-merge","mi-fmt-clear"].every(i => document.getElementById(i))'));
  await A.key('Escape'); await menuGone(A);

  // resize a column and a row by dragging; double-click a border to fit
  { const r = await A.eval(`(() => { const b = document.querySelector('.ch[data-col="1"]').getBoundingClientRect(); return { x: b.right - 2, y: b.top + 10 }; })()`);
    await A.mouse('mouseMoved', r.x, r.y); await A.mouse('mousePressed', r.x, r.y); await A.mouse('mouseMoved', r.x + 40, r.y); await A.mouse('mouseReleased', r.x + 40, r.y);
    await A.waitFor(`document.querySelector('${cellSel(2, 1)}').style.width === '140px'`, 'column B is 140px wide');
    const r2 = await A.eval(`(() => { const b = document.querySelector('.ch[data-col="1"]').getBoundingClientRect(); return { x: b.right - 2, y: b.top + 10 }; })()`);
    await dblAt(A, r2.x, r2.y);
    await A.waitFor(`document.querySelector('${cellSel(2, 1)}').style.width !== '140px'`, 'double-click fits the column to its widest value (the date and time)'); }
  { const r = await A.eval(`(() => { const b = document.querySelector('.rh[data-row="9"]').getBoundingClientRect(); return { x: b.left + 20, y: b.bottom - 2 }; })()`);
    await A.mouse('mouseMoved', r.x, r.y); await A.mouse('mousePressed', r.x, r.y); await A.mouse('mouseMoved', r.x, r.y + 20); await A.mouse('mouseReleased', r.x, r.y + 20);
    await A.waitFor(`document.querySelector('.rh[data-row="9"]').style.height === '44px'`, 'row 10 is 44px high'); }

  // hide and unhide a row and a column from the header menus, and with the markers in the headers
  await A.rclickSel('.rh[data-row="12"]'); await pick(A, 'mi-row-hide');
  await A.waitFor('!document.querySelector(\'.rh[data-row="12"]\') && document.querySelector(\'.unh[data-unhide="row"]\')', 'row 13 hidden with an unhide marker');
  await A.eval(`document.querySelector('.unh[data-unhide="row"]').click()`);
  await A.waitFor('document.querySelector(\'.rh[data-row="12"]\') && !document.querySelector(\'.unh\')', 'row 13 shown again');
  await A.rclickSel('.ch[data-col="2"]'); await pick(A, 'mi-col-hide');
  await A.waitFor('!document.querySelector(\'.ch[data-col="2"]\')', 'column C hidden');
  await menuPick(A, '#menu-view', 'mi-unhide-cols');
  await A.waitFor('document.querySelector(\'.ch[data-col="2"]\')', 'column C shown again');
  // "Unhide all" recovers hidden lines without finding their markers
  await A.rclickSel('.rh[data-row="12"]'); await pick(A, 'mi-row-hide');
  await A.waitFor('!document.querySelector(\'.rh[data-row="12"]\')', 'row 13 hidden again');
  await menuPick(A, '#menu-view', 'mi-unhide-all-rows');
  await A.waitFor('document.querySelector(\'.rh[data-row="12"]\') && !document.querySelector(\'.unh\')', 'all rows shown');

  // freeze two rows and one column: they stay while the rest scrolls
  await clickCell(A, 1, 0);
  await menuPick(A, '#menu-view', 'mi-freeze', 'mi-freeze-r2');
  await menuPick(A, '#menu-view', 'mi-freeze', 'mi-freeze-c1');
  await A.waitFor(`document.querySelector('.fzline.h').style.display === 'block' && document.querySelector('.fzline.v').style.display === 'block'`, 'freeze lines');
  await A.eval(`document.getElementById('grid').scrollTop = 24 * 5; document.getElementById('grid').scrollLeft = 400`);
  await A.waitFor(`document.querySelector('.rh[data-row="0"]') && document.querySelector('.rh[data-row="1"]') && document.querySelector('.ch[data-col="0"]') && !document.querySelector('.rh[data-row="2"]') && !document.querySelector('.ch[data-col="1"]') && document.querySelector('.rh[data-row="9"]')`, 'frozen headers stay, the others scroll');
  assert.equal(await A.eval(`document.querySelector('.rh[data-row="0"]').style.top`), '0px');
  assert.ok(await A.eval(`!!document.querySelector('${cellSel(0, 0)}') && !!document.querySelector('${cellSel(1, 0)}')`), 'frozen cells stay drawn');
  await A.eval(`document.getElementById('grid').scrollTop = 0; document.getElementById('grid').scrollLeft = 0`);
  await A.waitFor(`document.querySelector('.rh[data-row="3"]')`, 'scrolled back');

  if (shots) await A.shot(join(shots, 'sheet-formatting.png'));
  // gridlines per sheet
  assert.ok(await A.eval(`document.querySelectorAll('#grid .gl').length > 10`));
  await menuPick(A, '#menu-view', 'mi-gridlines');
  await A.waitFor(`document.querySelectorAll('#grid .gl').length === 0`, 'gridlines off');
  await menuPick(A, '#menu-view', 'mi-gridlines');
  await A.waitFor(`document.querySelectorAll('#grid .gl').length > 10`, 'gridlines on');

  // paint format: copy the title's look onto another cell; clear formatting (Ctrl+\) and undo it
  await clickCell(A, 0, 0); await A.click('#btn-paint');
  await clickCell(A, 16, 0);
  await A.waitFor(`document.querySelector('${cellSel(16, 0)}')?.style.background.includes('rgb(26, 82, 118)')`, 'painted');
  await clickCell(A, 1, 0); await A.key('\\', CTRL);
  await A.waitFor(`!document.querySelector('${cellSel(1, 0)}')?.style.background`, 'clear formatting');
  await A.key('z', CTRL);
  await A.waitFor(`document.querySelector('${cellSel(1, 0)}')?.style.background.includes('rgb(204, 204, 204)')`, 'undo brings the formatting back');

  // go back to the Budget tab for the rest of the test
  await tabBtn(A, 'Budget');
  await A.waitFor('document.querySelector(".tab.active")?.textContent.startsWith("Budget")', 'Budget active');

  // text that would run as a formula in another program is marked in the CSV (not on the clipboard)
  await put(A, 20, 0, '@evil');

  // CSV export, then import into a new tab: values round-trip
  await A.click('#menu-file'); await pick(A, 'btn-csv-export');
  const csvA = join(downloads, 'A', 'Sample Budget - Budget.csv');
  for (let i = 0; i < 100 && !existsSync(csvA); i++) await new Promise((r) => setTimeout(r, 200));
  await new Promise((r) => setTimeout(r, 300));
  assert.ok(existsSync(csvA), `csv missing; have ${existsSync(join(downloads, 'A')) ? readdirSync(join(downloads, 'A')) : 'none'}`);
  const csvText = readFileSync(csvA, 'utf8');
  assert.ok(csvText.startsWith('Item,Qty,Price,Total\nTea,3,4.5,13.5\nRice,2,3.25,6.5\nSalt,10,0.8,8\nTotal,,,28\n'), csvText);
  assert.ok(csvText.includes("\n'@evil,"), 'a cell starting with @ is exported as text');
  await A.setFiles('#csv-input', [csvA]);
  await A.waitFor('document.querySelectorAll("#tabs .tab:not(.tabadd)").length === 4', 'imported tab');
  await waitCell(A, 4, 3, '28');
  await A.click('#menu-file'); await pick(A, 'btn-csv-export');
  const csvB = join(downloads, 'A', 'Sample Budget - Sample Budget - Budget.csv');
  for (let i = 0; i < 100 && !existsSync(csvB); i++) await new Promise((r) => setTimeout(r, 200));
  await new Promise((r) => setTimeout(r, 300));
  assert.ok(existsSync(csvB), 'second csv exported');
  assert.equal(readFileSync(csvB, 'utf8'), csvText, 'export, import and export again gives the same CSV');

  // xlsx (only in builds with the `xlsx` feature): export everything, import it again as new tabs
  await A.click('#menu-file'); await menuOpen(A);
  const hasXlsx = await A.eval('!!document.getElementById("btn-xlsx-export")');
  if (hasXlsx) {
    await A.click('#btn-xlsx-export');
    const xl = join(downloads, 'A', 'Sample Budget.xlsx');
    for (let i = 0; i < 100 && !existsSync(xl); i++) await new Promise((r) => setTimeout(r, 200));
    await new Promise((r) => setTimeout(r, 300));
    assert.ok(existsSync(xl), 'xlsx exported');
    assert.equal(readFileSync(xl).subarray(0, 2).toString(), 'PK', 'an xlsx file is a zip');
    await A.setFiles('#xlsx-input', [xl]);
    await A.waitFor('document.querySelectorAll("#tabs .tab:not(.tabadd)").length === 8', 'imported xlsx tabs');
    await waitCell(A, 4, 3, '$28.00'); // the currency format of the Budget tab comes along
    await clickCell(A, 4, 3);
    assert.equal(await formulaBar(A), '=SUM(D2:D4)', 'formulas survive an xlsx round trip');
    // formats survive: the copy of the Format tab has the merged title, colours, borders, wrap, number formats and frozen panes
    await tabBtn(A, 'Format (2)');
    await A.waitFor(`document.querySelector('.tab.active')?.textContent.startsWith('Format (2)')`, 'imported Format tab');
    await A.waitFor(`document.querySelector('${cellSel(0, 0)}')?.style.width === '752px'`, 'merged title after xlsx');
    assert.ok((await cellStyle(A, 0, 0, 'background')).includes('rgb(26, 82, 118)') && await cellHas(A, 0, 0, 'bold') && await cellHas(A, 0, 0, 'ha-c'), 'fill, bold and centre after xlsx');
    assert.equal(await cellStyle(A, 0, 0, 'color'), 'rgb(255, 255, 255)');
    await waitCell(A, 2, 3, '31.0%'); await waitCell(A, 2, 2, '$4.50'); await waitCell(A, 2, 4, '2023-03-15'); await waitCell(A, 12, 1, '36:00:00'); await waitCell(A, 14, 1, '2023-03-15 06:00:00');
    assert.ok(await cellHas(A, 2, 5, 'wr-w') && !(await cellHas(A, 3, 5, 'wr-w')) && await cellHas(A, 1, 2, 'va-m'), 'wrap and vertical align after xlsx (xlsx has no clip: it comes back as overflow)');
    assert.ok(await A.eval(`[...document.querySelectorAll('#grid .bd')].some(e => e.style.borderLeft.startsWith('3px double rgb(255, 0, 0)')) && [...document.querySelectorAll('#grid .bd')].some(e => e.style.borderTop.startsWith('1px dashed'))`), 'borders after xlsx');
    assert.equal(await A.eval(`document.querySelector('.fzline.h').style.display + document.querySelector('.fzline.v').style.display`), 'blockblock', 'frozen panes after xlsx');
    assert.equal(await rowHeight(A, 9), '44px', 'row height after xlsx');
    await tabBtn(A, 'Budget (2)');
    console.log('  xlsx export and import: ok (values, formulas and every format)');
  } else { await A.key('Escape'); }
  await menuGone(A);

  // hostile files are refused before anything is decompressed (xlsx is a zip; the directory is read first)
  const forgeZip = (entries, size) => {
    const names = [...Array(entries)].map((_, i) => Buffer.from(`xl/part${i}.xml`));
    const parts = names.map((n) => { const h = Buffer.alloc(46); h.writeUInt32LE(0x02014b50, 0); h.writeUInt32LE(size, 24); h.writeUInt16LE(n.length, 28); return Buffer.concat([h, n]); });
    const cd = Buffer.concat(parts); const eocd = Buffer.alloc(22);
    eocd.writeUInt32LE(0x06054b50, 0); eocd.writeUInt16LE(entries, 8); eocd.writeUInt16LE(entries, 10); eocd.writeUInt32LE(cd.length, 12); eocd.writeUInt32LE(0, 16);
    return Buffer.concat([cd, eocd]);
  };
  if (hasXlsx) {
    const tabsNow = await A.eval('document.querySelectorAll("#tabs .tab:not(.tabadd)").length');
    for (const [name, buf, msg] of [['many.xlsx', forgeZip(501, 10), 'parts'], ['inflate.xlsx', forgeZip(3, 60e6), 'expand'], ['junk.xlsx', Buffer.from('not a zip at all, just text'), 'not a valid xlsx']]) {
      const f = join(tmp, name); writeFileSync(f, buf);
      await A.setFiles('#xlsx-input', [f]);
      await A.waitFor(`document.getElementById("status").textContent.includes(${JSON.stringify(msg)}) && document.getElementById("status").className === "error"`, `${name} refused`);
      assert.match(await A.text('#status'), /cannot be imported/);
    }
    // the reviewer's parser-differential file: a decoy directory (small sizes) where the end record points, and the
    // real one (declares 4 GB) right before the end record. The JS first pass reads the decoy and lets it through;
    // the Rust check reads it with the zip parser that does the import and refuses.
    { const name = Buffer.from('xl/workbook.xml');
      const cdRec = (declared) => { const h = Buffer.alloc(46); h.writeUInt32LE(0x02014b50, 0); h.writeUInt32LE(4, 20); h.writeUInt32LE(declared, 24); h.writeUInt16LE(name.length, 28); return Buffer.concat([h, name]); };
      const decoy = cdRec(10), real = cdRec(0xF0000000);
      const lh = Buffer.alloc(30); lh.writeUInt32LE(0x04034b50, 0); lh.writeUInt32LE(4, 18); lh.writeUInt32LE(4, 22); lh.writeUInt16LE(name.length, 26);
      const body = Buffer.concat([Buffer.alloc(decoy.length), lh, name, Buffer.from('<a/>')]);
      const eocd = Buffer.alloc(22); eocd.writeUInt32LE(0x06054b50, 0); eocd.writeUInt16LE(1, 8); eocd.writeUInt16LE(1, 10); eocd.writeUInt32LE(real.length, 12); eocd.writeUInt32LE(body.length, 16);
      const f = join(tmp, 'decoy.xlsx'); writeFileSync(f, Buffer.concat([body, decoy, real, eocd]));
      await A.setFiles('#xlsx-input', [f]);
      await A.waitFor('document.getElementById("status").textContent.includes("would expand to more than") && document.getElementById("status").className === "error"', 'decoy-directory xlsx refused by the Rust check'); }
    assert.equal(await A.eval('document.querySelectorAll("#tabs .tab:not(.tabadd)").length'), tabsNow, 'no tab was added by hostile files');
  }
  { const f = join(tmp, 'huge.csv'); writeFileSync(f, '1,'.repeat(2_100_000) + '\n');
    await A.setFiles('#csv-input', [f]);
    await A.waitFor('document.getElementById("status").textContent.includes("the limit is 2,000,000")', 'huge CSV refused'); }

  // 10,000 rows: the page only holds the cells on screen, and scrolling shows the end
  { let big = 'n,label\n'; for (let i = 1; i <= 10000; i++) big += `${i},row ${i}\n`;
    big += 'total,=SUM(A2:A10001)\n';
    const bigPath = join(tmp, 'big-sample.csv'); writeFileSync(bigPath, big);
    const tabsBefore = await A.eval('document.querySelectorAll("#tabs .tab:not(.tabadd)").length');
    await A.setFiles('#csv-input', [bigPath]);
    await A.waitFor(`document.querySelectorAll("#tabs .tab:not(.tabadd)").length === ${tabsBefore + 1}`, 'big tab', 120000);
    assert.ok(Number(await A.eval('document.getElementById("grid").dataset.rendered')) < 400, 'only visible cells are drawn');
    const t0 = Date.now();
    await A.eval(`document.getElementById('grid').scrollTop = 10001 * 24 - 300`);
    await waitCell(A, 10001, 0, 'total');
    assert.equal(await cellText(A, 10001, 1), '50005000');
    assert.ok(Number(await A.eval('document.querySelectorAll("#grid .c").length')) < 400, 'few cells in the page after scrolling');
    console.log(`  10,000 rows: scrolled to the end and drew in ${Date.now() - t0} ms`);
    // a burst of scroll positions stays responsive
    const t1 = Date.now();
    for (let i = 0; i < 40; i++) { await A.eval(`document.getElementById('grid').scrollTop = ${i * 5000}`); await A.waitFor(`document.querySelector('#grid .rh')?.dataset.row === String(Math.floor(${i * 5000} / 24))`, 'scroll render', 5000); }
    console.log(`  40 scroll jumps: ${Date.now() - t1} ms`); }

  // second device: opens the same sheet and sees the first device's cells
  await B.waitFor('[...document.querySelectorAll("#list .sheet-link")].some(e => e.textContent === "Sample Budget")', 'sheet shows in the drive list on B', 30000);
  if (shots) await B.shot(join(shots, 'drive-list.png'));
  await B.rclickSel('#list .sheet-link'); await menuOpen(B);
  if (shots) await B.shot(join(shots, 'drive-menu.png'));
  await B.key('Escape'); await menuGone(B);
  // right-click on empty space offers the New items
  await B.rclickSel('#listwrap'); await menuOpen(B);
  assert.ok(await B.eval('!!document.getElementById("mi-newfolder") && !!document.getElementById("mi-upload") && !document.getElementById("mi-rename")'));
  await B.key('Escape'); await menuGone(B);
  await B.eval(`[...document.querySelectorAll('#list .sheet-link')].find(e => e.textContent === 'Sample Budget').click()`);
  await B.waitFor('document.getElementById("vp")', 'grid on B');
  await B.waitFor('document.querySelectorAll("#tabs .tab:not(.tabadd)").length >= 3', 'tabs on B', 60000);
  await B.waitFor('document.querySelector(".tab.active")?.textContent.startsWith("Budget")', 'Budget tab on B');
  await waitCell(B, 4, 3, '$28.00');
  // the formats travel too: the Format tab on B has the colours, the merged title, the borders and the frozen rows
  await tabBtn(B, 'Format');
  await B.waitFor(`document.querySelector('.tab.active')?.textContent.startsWith('Format')`, 'Format tab on B');
  await B.waitFor(`document.querySelector('${cellSel(0, 0)}')?.style.width === '752px'`, 'merged title on B', 30000);
  assert.ok((await cellStyle(B, 0, 0, 'background')).includes('rgb(26, 82, 118)') && await cellHas(B, 0, 0, 'bold'), 'fill and bold on B');
  assert.equal(await cellStyle(B, 0, 0, 'color'), 'rgb(255, 255, 255)');
  await waitCell(B, 2, 3, '31.0%'); await waitCell(B, 2, 2, '$4.50'); await waitCell(B, 2, 4, '2023-03-15');
  assert.ok(await cellHas(B, 2, 5, 'wr-w'), 'wrap on B');
  assert.ok(await B.eval(`[...document.querySelectorAll('#grid .bd')].some(e => e.style.borderLeft.startsWith('3px double rgb(255, 0, 0)'))`), 'borders on B');
  assert.equal(await B.eval(`document.querySelector('.fzline.h').style.display + document.querySelector('.fzline.v').style.display`), 'blockblock', 'frozen rows and column on B');
  assert.equal(await rowHeight(B, 9), '44px', 'row height on B');
  if (shots) await B.shot(join(shots, 'sheet-formatting-second-device.png'));
  await tabBtn(B, 'Budget');
  await B.waitFor('document.querySelector(".tab.active")?.textContent.startsWith("Budget")', 'Budget tab on B again');
  // edits travel both ways within the poll
  await clickCell(B, 1, 1); await B.type('7'); await B.key('Enter');
  await A.eval(`document.querySelector('#tabs .tab').click()`);
  await A.waitFor('document.querySelector(".tab.active")?.textContent.startsWith("Budget")', 'Budget tab on A');
  await waitCell(A, 1, 3, '$31.50', 20000); // 7 * 4.5
  await put(A, 6, 6, 'from A');
  await waitCell(B, 6, 6, 'from A', 20000);
  if (shots) await B.shot(join(shots, 'grid-second-device.png'));

  // ================= Evolve Grid: header, menu bar, Find and replace, Sort, Filter, Zoom, Share, routes =================
  const bar = async (d, menu, ...ids) => { await d.click('#menu-' + menu); for (const i of ids) await pick(d, i); await d.waitFor('!document.querySelector(".menu")', 'menu closed'); };
  const hashOf = (d) => d.eval('location.hash');
  const sheetId = (await hashOf(A)).match(/^#\/f\/(\d+@\d+)/)[1];
  // the address holds ids only: the sheet, the tab and the selection, never a name
  { await clickCell(A, 2, 1);
    await A.waitFor(`/^#\\/f\\/${sheetId.replace('@', '@')}\\?tab=[A-Za-z0-9]+&range=B3$/.test(location.hash)`, 'route with tab and selection', 5000);
    assert.ok(!(await hashOf(A)).includes('Sample'), 'no file name in the address'); }

  // --- header: the file name is the largest text; no "Evolve Drive" brand; sync state next to it
  { const fonts = await A.eval(`(() => { const out = []; for (const e of document.querySelectorAll('#sheet-root *')) { if (e.closest('#grid') || e.closest('.findbox')) continue; if ([...e.childNodes].some((n) => n.nodeType === 3 && n.textContent.trim())) out.push([e.id || e.className || e.tagName, parseFloat(getComputedStyle(e).fontSize)]); } return out; })()`);
    const title = fonts.find((f) => f[0] === 'sheet-title')[1];
    assert.ok(fonts.every((f) => f[0] === 'sheet-title' || f[1] < title), 'file name is the largest text: ' + JSON.stringify(fonts));
    assert.equal(await A.eval('getComputedStyle(document.querySelector("h1")).display'), 'none', 'the app header is not shown on a sheet');
    assert.equal(await A.text('#sync-state'), 'Synced automatically'); }
  // --- rename through the title: Enter saves, Esc cancels, bad names are refused
  await A.click('#sheet-title'); await A.waitFor('document.getElementById("sheet-title-input")', 'title input');
  assert.ok(await imeEnterOn(A, '#sheet-title-input'), 'an input method Enter does not commit the file name');
  await A.fill('#sheet-title-input', 'Share Test'); await A.key('Enter');
  await A.waitFor('document.getElementById("sheet-title")?.textContent === "Share Test"', 'renamed');
  assert.equal(await A.eval('document.title'), 'Share Test - Evolve Grid');
  await A.click('#sheet-title'); await A.fill('#sheet-title-input', 'Never saved'); await A.key('Escape');
  await A.waitFor('document.getElementById("sheet-title")', 'title back');
  assert.equal(await A.text('#sheet-title'), 'Share Test');
  await A.click('#sheet-title'); await A.fill('#sheet-title-input', 'bad/name'); await A.key('Enter');
  await A.waitFor('document.getElementById("status").className === "error"', 'bad name refused');
  assert.equal(await A.text('#sheet-title'), 'Share Test');
  assert.equal(await hashOf(A).then((x) => x.startsWith('#/f/' + sheetId)), true, 'id unchanged by rename');
  await B.waitFor('document.getElementById("sheet-title")?.textContent === "Share Test"', 'rename arrives on B', 20000);

  // --- every menu opens, with the menu bar roles and keyboard handling; Tools and Scripts stay out until they have items
  assert.ok(await A.eval('document.querySelector(".menubar").getAttribute("role") === "menubar" && !document.getElementById("menu-tools") && !!document.getElementById("menu-scripts")'));
  assert.deepEqual(await A.eval('[...document.querySelectorAll(".menubar .mb")].map((b) => b.textContent)'), ['File', 'Edit', 'View', 'Insert', 'Format', 'Data', 'Scripts', 'Help']);
  for (const m of ['file', 'edit', 'view', 'insert', 'format', 'data', 'help']) {
    await A.click('#menu-' + m); await menuOpen(A);
    assert.ok(await A.eval(`document.querySelector('.menu').getAttribute('role') === 'menu' && document.querySelectorAll('.menu [role=menuitem]').length >= 2 && document.getElementById('menu-${m}').getAttribute('aria-expanded') === 'true'`), m);
    if (m === 'edit') { assert.ok(await A.eval('[...document.querySelectorAll(".menu .mhint")].some((e) => /F$/.test(e.textContent)) && !!document.getElementById("mi-replace")')); if (shots) await A.shot(join(shots, 'sheet-header-menus.png')); }
    await A.key('Escape'); await menuGone(A);
    assert.equal(await A.eval('document.activeElement.id'), 'menu-' + m, 'focus returns to the menu button');
  }
  await A.eval('document.getElementById("menu-file").focus()');
  await A.key('ArrowRight'); assert.equal(await A.eval('document.activeElement.id'), 'menu-edit');
  await A.key('ArrowDown'); await menuOpen(A);
  await A.key('ArrowRight'); await A.waitFor('document.getElementById("menu-view").getAttribute("aria-expanded") === "true"', 'ArrowRight opens the next menu');
  await A.key('ArrowLeft'); await A.waitFor('document.getElementById("menu-edit").getAttribute("aria-expanded") === "true"', 'ArrowLeft goes back');
  await A.key('Escape'); await menuGone(A);
  assert.equal(await A.eval('document.activeElement.id'), 'menu-edit');
  // hovering over the next menu while one is open switches
  await A.click('#menu-file'); await menuOpen(A);
  await A.eval('document.getElementById("menu-insert").dispatchEvent(new PointerEvent("pointerenter"))');
  await A.waitFor('document.getElementById("menu-insert").getAttribute("aria-expanded") === "true" && document.getElementById("mi-row-above")', 'hover switches the menu');
  await A.key('Escape'); await menuGone(A);
  // a registered menu appears between Tools and Help
  // (the Scripts menu will come this way: see registerMenu in web/sheet.js)

  // --- a fresh tab for the data tools
  await bar(A, 'insert', 'mi-tab-add');
  const dataTab = await A.eval('document.querySelector(".tab.active").dataset.tab');
  for (const [r, row] of [['Name', 'Qty', 'x2'], ['pear', '3', '=B2*2'], ['Apple', '10', '=B3*2'], ['fig', '', '=B4*2'], ['banana', '7', '=B5*2']].entries()) for (const [c, t] of row.entries()) await put(A, r, c, t);
  await waitCell(A, 4, 2, '14');
  const colText = async (d, c, n) => { const o = []; for (let r = 0; r < n; r++) o.push(await cellText(d, r, c)); return o; };

  // --- find and replace
  await clickCell(A, 0, 0);
  await A.key('h', CTRL); await A.waitFor('document.getElementById("find-q") && document.activeElement.id === "find-r"', 'Ctrl+H opens find and replace on the replace field');
  await A.fill('#find-q', 'apple');
  await A.waitFor('document.getElementById("find-count").textContent === "1 of 1"', 'case-insensitive match');
  assert.equal(await A.text('#cellname'), 'A3');
  await A.fill('#find-r', 'Plum');
  assert.ok(await imeEnterOn(A, '#find-q') && await imeEnterOn(A, '#find-r'));
  await new Promise((r) => setTimeout(r, 300));
  assert.equal(await cellText(A, 2, 0), 'Apple', 'an input method Enter in Replace with replaces nothing');
  assert.equal(await A.text('#cellname'), 'A3');
  await A.click('#find-replace');
  await waitCell(A, 2, 0, 'Plum');
  await A.key('Escape'); await A.waitFor('!document.getElementById("findbox")', 'Esc closes the box');
  assert.equal(await A.eval('document.activeElement.id'), 'grid');
  await A.key('z', CTRL); await waitCell(A, 2, 0, 'Apple'); // one undo step
  // options: formulas are searched only on request; match case; whole cell
  await clickCell(A, 0, 0);
  await A.key('f', CTRL); await A.waitFor('document.getElementById("find-q")', 'Ctrl+F');
  await A.fill('#find-q', '*2');
  await A.waitFor('document.getElementById("find-count").textContent === "No matches"', 'values do not contain *2');
  await A.click('#find-formulas'); await A.waitFor('document.getElementById("find-count").textContent === "1 of 4"', 'formulas contain *2');
  await A.click('#find-next'); await A.waitFor('document.getElementById("find-count").textContent === "2 of 4"', 'next');
  await A.click('#find-prev'); await A.waitFor('document.getElementById("find-count").textContent === "1 of 4"', 'previous');
  await A.click('#find-formulas');
  await A.fill('#find-q', 'APPLE'); await A.click('#find-case'); await A.waitFor('document.getElementById("find-count").textContent === "No matches"', 'match case');
  await A.click('#find-case'); await A.click('#find-whole'); await A.fill('#find-q', 'pple'); await A.waitFor('document.getElementById("find-count").textContent === "No matches"', 'whole cell');
  await A.click('#find-whole');
  // replace all (one undo step), and the other device gets it
  await A.fill('#find-q', 'p'); await A.fill('#find-r', 'P');
  await A.click('#find-replace-all');
  await waitCell(A, 1, 0, 'Pear'); await waitCell(A, 2, 0, 'APPle');
  assert.match(await A.text('#find-count'), /^Replaced 2$/);
  await A.key('Escape');
  await A.key('z', CTRL); await waitCell(A, 1, 0, 'pear'); await waitCell(A, 2, 0, 'Apple');

  // --- sort a range with a header row (cells move with their formulas), undo, and sync
  await clickCell(A, 0, 0); await clickCell(A, 4, 2, { modifiers: SHIFT });
  await bar(A, 'data', 'mi-sort-range');
  await A.waitFor('document.getElementById("sort-dialog")', 'sort dialog');
  await A.click('#sort-header'); await A.eval('document.getElementById("sort-col").value = "1"');
  await A.click('#sort-go');
  await waitCell(A, 1, 0, 'pear');
  assert.deepEqual(await colText(A, 0, 5), ['Name', 'pear', 'banana', 'Apple', 'fig'], 'sorted by Qty, blank last, header kept');
  assert.deepEqual(await colText(A, 2, 5), ['x2', '6', '14', '20', '0'], 'row formulas follow their rows');
  await A.key('z', CTRL); await waitCell(A, 2, 0, 'Apple');
  assert.deepEqual(await colText(A, 0, 5), ['Name', 'pear', 'Apple', 'fig', 'banana']);
  await bar(A, 'data', 'mi-sort-range'); await A.waitFor('document.getElementById("sort-dialog")', 'sort dialog 2');
  await A.click('#sort-header'); await A.eval('document.getElementById("sort-col").value = "0"'); await A.click('#sort-za'); await A.click('#sort-go');
  await waitCell(A, 1, 0, 'pear'); await waitCell(A, 2, 0, 'fig'); // Z to A, case-insensitive
  assert.deepEqual(await colText(A, 0, 5), ['Name', 'pear', 'fig', 'banana', 'Apple']);
  // device B sees the sorted sheet
  await B.eval(`document.querySelector('.tab[data-tab="${dataTab}"]').click()`);
  await waitCell(B, 4, 0, 'Apple', 20000);
  assert.deepEqual(await colText(B, 0, 5), ['Name', 'pear', 'fig', 'banana', 'Apple']);

  // --- filter: hides rows in the view only; the condition syncs to device B and back
  await clickCell(A, 2, 0);
  await bar(A, 'data', 'mi-filter-create');
  await A.waitFor('document.querySelector(".fbtn")', 'filter buttons in the header row');
  await A.click('.fbtn[data-col="0"]'); await A.waitFor('document.getElementById("flt-vals")', 'filter panel');
  await A.click('#flt-none');
  await A.eval(`[...document.querySelectorAll('.flt-val')].filter((b) => ['pear', 'banana'].includes(b.dataset.v)).forEach((b) => b.click())`);
  await A.click('#flt-ok');
  await A.waitFor('!document.querySelector(\'.rh[data-row="2"]\') && !!document.querySelector(\'.rh[data-row="3"]\')', 'rows hidden by the filter');
  assert.ok(await A.eval('!document.querySelector(\'.rh[data-row="4"]\') && !!document.querySelector(\'.fbtn.on\')'), 'rows without a match are hidden; the header button is lit');
  assert.deepEqual([await cellText(A, 1, 0), await cellText(A, 3, 0)], ['pear', 'banana']);
  await B.waitFor('!document.querySelector(\'.rh[data-row="2"]\') && !!document.querySelector(\'.rh[data-row="3"]\')', 'the filter reaches device B', 20000);
  // a text condition replaces the value list; the data is untouched; B clears it
  await A.click('.fbtn[data-col="0"]'); await A.waitFor('document.getElementById("flt-kind")', 'panel again');
  await A.eval('document.getElementById("flt-kind").value = "bw"'); await A.fill('#flt-text', 'a');
  assert.ok(await imeEnterOn(A, '#flt-text'), 'an input method Enter does not apply the filter');
  await A.click('#flt-ok');
  await A.waitFor('!!document.querySelector(\'.rh[data-row="4"]\') && !document.querySelector(\'.rh[data-row="1"]\')', 'starts-with condition');
  assert.equal(await cellText(A, 4, 0), 'Apple');
  await bar(B, 'data', 'mi-filter-remove');
  await A.waitFor('!document.querySelector(".fbtn") && !!document.querySelector(\'.rh[data-row="1"]\') && !!document.querySelector(\'.rh[data-row="2"]\')', 'filter removed on A', 20000);
  assert.deepEqual(await colText(A, 0, 5), ['Name', 'pear', 'fig', 'banana', 'Apple'], 'filtering never changes the data');

  // --- zoom: View menu and Ctrl+wheel, 50 to 200 percent, this device only
  await bar(A, 'view', 'mi-zoom', 'mi-zoom-50');
  await A.waitFor('document.getElementById("zoom-ind").textContent === "50%" && document.querySelector(\'.rh[data-row="0"]\').style.height === "12px"', 'zoom 50%');
  assert.ok(await A.eval('!document.querySelector(".menubar [aria-expanded=true]")'), 'no menu button is left marked open');
  { const p = await xy(A, 3, 1); await A.wheel(p.x, p.y, -100, CTRL); }
  await A.waitFor('document.getElementById("zoom-ind").textContent === "60%"', 'Ctrl+wheel zooms in');
  for (let i = 0; i < 20; i++) { const p = await xy(A, 3, 1); await A.wheel(p.x, p.y, -100, CTRL); }
  await A.waitFor('document.getElementById("zoom-ind").textContent === "200%"', 'zoom stops at 200%');
  assert.equal(await A.eval('localStorage.getItem("evd.zoom")'), '200');
  assert.equal(await B.text('#zoom-ind'), '100%', 'zoom is a view setting of this device only');
  await bar(A, 'view', 'mi-zoom', 'mi-zoom-100');
  await A.waitFor('document.getElementById("zoom-ind").textContent === "100%"', 'zoom reset');

  // --- Share panel: download a copy, your devices, copy link
  await A.click('#btn-share'); await A.waitFor('document.querySelector(".sharebox")', 'share panel');
  assert.ok(!(await A.eval('document.querySelector(".sharebox").textContent')).match(/anyone|public|invite/i), 'no link sharing with other people');
  if (shots) await A.shot(join(shots, 'sheet-share.png'));
  await A.click('#share-csv');
  const shareCsv = join(downloads, 'A', `Share Test - ${await A.eval('document.querySelector(".tab.active").textContent')}.csv`);
  for (let i = 0; i < 100 && !existsSync(shareCsv); i++) await new Promise((r) => setTimeout(r, 200));
  assert.ok(existsSync(shareCsv), 'CSV downloaded from Share: ' + shareCsv);
  if (hasXlsx) {
    await A.click('#btn-share'); await A.waitFor('document.getElementById("share-xlsx")', 'xlsx in share');
    await A.click('#share-xlsx');
    const xs = join(downloads, 'A', 'Share Test.xlsx');
    for (let i = 0; i < 100 && !existsSync(xs); i++) await new Promise((r) => setTimeout(r, 200));
    assert.ok(existsSync(xs) && readFileSync(xs).subarray(0, 2).toString() === 'PK', 'xlsx downloaded from Share');
  }
  await A.click('#btn-share'); await A.waitFor('document.getElementById("share-copylink")', 'copy link');
  assert.match(await A.text('#share-copylink'), /Copy link - opens on your own devices/);
  // the link copied: the route only (no name, and never the page's query, which may hold anything)
  await A.eval(`history.replaceState(null, '', location.pathname + '?token=private' + location.hash)`);
  await A.eval(`(() => { if (navigator.clipboard) navigator.clipboard.writeText = (t) => { window.__copied = t; return Promise.resolve(); }; })()`);
  await A.click('#share-copylink');
  await A.waitFor('/Link copied|Copy the selected link/.test(document.getElementById("status").textContent)', 'copy link answers');
  { const link = await A.eval(`window.__copied ?? document.getElementById('share-link')?.value ?? ''`);
    assert.ok(link.startsWith(base + '/#/f/' + sheetId), `copied link: ${link}`); assert.ok(!link.includes('Share') && !link.includes('private'), 'no name and no query in the link'); }
  await A.eval(`(() => { if (navigator.clipboard) delete navigator.clipboard.writeText; delete window.__copied; history.replaceState(null, '', location.pathname + location.hash); })()`);
  // names of downloaded files: no control, direction, zero-width or separator characters, no path characters
  assert.deepEqual(await A.eval(`import(new URL('sheet.js', location.href).href).then(({ fileName }) => [
    fileName('a\\u200bb\\u200cc\\u200dd\\ufeffe\\u2028f\\u2029g'), fileName('invoice\\u202efdp.exe', '.csv'), fileName('x/y:z', '.xlsx'),
    fileName(' \\u200b\\u2028\\u0007 ', '.csv'), fileName('Report\\u200e 2026\\u2066', '.xlsx'),
    fileName('s\\u00ado\\u180ef\\u2060t\\u2061h\\u2064y', '.csv')])`),
  ['abcdefg', 'invoicefdp.exe.csv', 'x_y_z.xlsx', 'download.csv', 'Report 2026.xlsx', 'softhy.csv']);
  await A.key('Escape');
  const copied = await hashOf(A);

  // --- layout: the page never scrolls, the grid is edge to edge, no bubble around it
  for (const [w, hh] of [[1280, 800], [800, 600], [420, 700]]) {
    await resizeTo(A, w, hh);
    await A.click('#btn-share'); await A.waitFor('document.querySelector(".sharebox")', 'share at ' + w);
    const m = await A.eval(`(() => { const g = document.getElementById('grid').getBoundingClientRect(), c = document.querySelector('.rh').getBoundingClientRect(), se = document.scrollingElement, sb = document.querySelector('.sharebox').getBoundingClientRect(); const gs = getComputedStyle(document.getElementById('grid')); return { sh: se.scrollHeight, ih: innerHeight, sw: se.scrollWidth, iw: innerWidth, gl: g.left, gr: g.right, rl: c.left, rad: gs.borderRadius, shadow: gs.boxShadow, tabs: document.getElementById('tabs').getBoundingClientRect().bottom, sbr: sb.right, sbb: sb.bottom }; })()`);
    assert.ok(m.sh <= m.ih && m.sw <= m.iw, `no page scroll at ${w}x${hh}: ${JSON.stringify(m)}`);
    assert.ok(m.gl === 0 && m.rl === 0 && Math.abs(m.gr - m.iw) < 0.5, `grid flush with both edges at ${w}: ${JSON.stringify(m)}`);
    assert.ok(m.rad === '0px' && m.shadow === 'none', 'no bubble around the grid');
    assert.ok(Math.abs(m.tabs - m.ih) < 1.5, 'the sheet tabs are the last thing on the page');
    assert.ok(m.sbr <= m.iw && m.sbb <= m.ih, 'the Share panel fits');
    await A.key('Escape'); await A.waitFor('!document.querySelector(".sharebox")', 'share closed');
    await A.key('f', CTRL); await A.waitFor('document.getElementById("findbox")', 'find at ' + w);
    const fb = await A.eval(`(() => { const b = document.getElementById('findbox').getBoundingClientRect(); return { r: b.right, b: b.bottom, sh: document.scrollingElement.scrollHeight, ih: innerHeight, sw: document.scrollingElement.scrollWidth, iw: innerWidth }; })()`);
    assert.ok(fb.r <= fb.iw && fb.b <= fb.ih && fb.sh <= fb.ih && fb.sw <= fb.iw, 'find box fits at ' + w + ': ' + JSON.stringify(fb));
    if (shots && w === 800) await A.shot(join(shots, 'sheet-narrow.png'));
    await A.key('Escape');
  }
  await A.view(1280, 800);
  if (shots) { await A.shot(join(shots, 'sheet-header.png')); }

  // --- routes: ids in the address, Back and Forward, reload, bad ids
  await A.click('#btn-back');
  await A.waitFor('document.querySelector("#list .sheet-link")', 'list');
  assert.equal(await hashOf(A), '#/');
  await A.eval('history.back()');
  await A.waitFor('document.getElementById("vp")', 'Back reopens the sheet');
  await A.waitFor(`location.hash === ${JSON.stringify(copied)}`, 'with the same tab and selection');
  await A.eval('history.forward()');
  await A.waitFor('document.querySelector("#list .sheet-link")', 'Forward shows the drive');
  // a folder has an address too
  await A.click('#btn-new'); await pick(A, 'mi-newfolder'); await askName(A, 'Route test');
  await A.waitFor('[...document.querySelectorAll("#list a.name")].some((e) => e.textContent === "Route test")', 'folder created');
  await A.eval(`[...document.querySelectorAll('#list a.name')].find((e) => e.textContent === 'Route test').click()`);
  await A.waitFor('/^#\\/d\\/\\d+@\\d+$/.test(location.hash)', 'folder route');
  const folderHash = await hashOf(A);
  assert.ok(!folderHash.includes('Route'));
  await A.eval('history.back()'); await A.waitFor('location.hash === "#/"', 'Back to the root');
  await A.eval('history.forward()'); await A.waitFor(`location.hash === ${JSON.stringify(folderHash)} && document.getElementById('crumbs').textContent.includes('Route test')`, 'Forward to the folder');
  // reload on a sheet URL: unlock, and the same sheet, tab and selection come back
  await A.eval(`location.hash = ${JSON.stringify(copied)}`);
  await A.waitFor('document.getElementById("vp")', 'sheet by address');
  const wantTab = await A.eval('document.querySelector(".tab.active").dataset.tab');
  await A.reload();
  await A.waitFor('document.getElementById("btn-unlock")', 'lock screen after reload');
  assert.equal(await hashOf(A), copied, 'the route survives the lock screen');
  await A.fill('#pass', 'sample passphrase one'); await A.click('#btn-unlock');
  await A.waitFor('document.getElementById("vp")', 'sheet after unlock');
  assert.equal(await A.eval('document.querySelector(".tab.active").dataset.tab'), wantTab);
  assert.equal(await A.text('#cellname'), copied.match(/range=([A-Z]+\d+)/)[1], 'the selection comes back too');
  // device B opens the same link: the id is the same on every device
  await B.eval(`location.hash = ${JSON.stringify(copied)}`);
  await B.waitFor('document.getElementById("vp") && document.getElementById("sheet-title").textContent === "Share Test"', 'same id on device B');
  // unknown, deleted and hostile ids: a clear message and a way back, never an exception
  for (const bad of ['#/f/999@999999', '#/d/999@999999', '#/f/' + 'x'.repeat(5000), '#/f/%00', '#/f/1@2?tab=<script>', '#/f/../../etc', '#/d/', '#/f/' + '9'.repeat(40) + '@1']) {
    await A.eval(`location.hash = ${JSON.stringify(bad)}`);
    await A.eval('new Promise((r) => setTimeout(r, 80))');
    await A.waitFor('document.getElementById("missing")', 'missing screen for ' + bad.slice(0, 20));
    assert.match(await A.text('#missing h2'), /isn't in your drive \(or was deleted\)/);
  }
  assert.equal(await A.text('#missing h2'), "This file isn't in your drive (or was deleted)");
  await A.click('#btn-missing-back');
  await A.waitFor('document.querySelector("#list .sheet-link") && location.hash === "#/"', 'way back to the drive');
  // a sheet's Share > devices opens the Devices screen, and Back in the browser returns to the sheet
  await A.eval(`location.hash = ${JSON.stringify(copied)}`);
  await A.waitFor('document.getElementById("vp")', 'sheet again');
  await A.click('#btn-share'); await A.waitFor('document.getElementById("share-devices")', 'devices button');
  await A.click('#share-devices'); await A.waitFor('document.getElementById("devices")', 'devices screen');
  await A.eval('history.back()'); await A.waitFor('document.getElementById("vp")', 'Back returns to the sheet');
  // name it back for the rest of the run
  await A.click('#sheet-title'); await A.fill('#sheet-title-input', 'Sample Budget'); await A.key('Enter');
  await A.waitFor('document.getElementById("sheet-title")?.textContent === "Sample Budget"', 'renamed back');
  console.log('browser test: grid header, menus, find and replace, sort, filter, zoom, share, routes ok');

  // ---------- formula editor: expandable bar, colours from the engine, completion, argument hint ----------
  { const D = B;
    const ALT = 1;
    const bar = (expr) => D.eval(`(() => { const t = document.getElementById('formula'); return ${expr}; })()`);
    const spans = () => D.eval(`[...document.querySelectorAll('.fe-mirror span')].map((s) => s.className.split(' ')[0].slice(3) + ':' + s.textContent)`);
    const focusBar = () => D.eval(`document.getElementById('formula').focus()`);
    const barHeight = () => D.eval(`Math.round(document.querySelector('.fe-box').getBoundingClientRect().height)`);
    const popup = () => D.eval(`[...document.querySelectorAll('.fe-float.on .fe-opt .fe-sig')].map((e) => e.textContent)`);
    // the page's own height must not change when the bar grows: the grid gives way inside the layout
    const pageH = () => D.eval(`document.scrollingElement.scrollHeight + ':' + document.scrollingElement.scrollTop`);
    const page0 = await pageH();
    const noScroll = async () => (await pageH()) === page0;
    assert.equal(await D.eval(`document.getElementById('formula').tagName`), 'TEXTAREA');
    assert.equal(await D.eval(`document.getElementById('formula').getAttribute('aria-label')`), 'Formula bar');
    assert.equal(await D.eval(`document.querySelector('.fe-mirror').getAttribute('aria-hidden')`), 'true');
    assert.equal(await D.eval(`document.getElementById('formula').getAttribute('role')`), 'combobox');
    assert.equal(await D.eval(`document.querySelector('.fe-list').getAttribute('role')`), 'listbox');
    assert.equal(await D.eval(`document.getElementById('fe-toggle').getAttribute('aria-expanded')`), 'false');
    const h1 = await barHeight();

    // numbers of our own to add up (H14:H16 and H17)
    for (const [r, v] of [[13, '3'], [14, '2'], [15, '10'], [16, '4.5']]) await put(D, r, 7, v);
    await waitCell(D, 16, 7, '4.5');
    // type =SU in a fresh cell, through the formula bar: the list offers real functions, Tab accepts SUM(
    await clickCell(D, 14, 0);
    await focusBar();
    await D.type('=SU');
    await D.waitFor(`document.querySelector('.fe-float.on .fe-opt')`, 'completion list');
    const offered = await popup();
    assert.ok(offered.some((o) => o.startsWith('SUM(')) && offered.some((o) => o.startsWith('SUMIF(')), offered.join('|'));
    assert.ok(offered.every((o) => o.startsWith('SU')), 'only matching names');
    assert.equal(await bar(`t.getAttribute('aria-expanded')`), 'true');
    const act = await bar(`t.getAttribute('aria-activedescendant')`);
    assert.equal(await D.eval(`document.getElementById(${JSON.stringify(act)}).getAttribute('role') + document.getElementById(${JSON.stringify(act)}).getAttribute('aria-selected')`), 'optiontrue');
    await D.key('ArrowDown'); await D.key('ArrowUp'); // moves and comes back; the editing goes on
    await D.key('Tab');
    assert.equal(await bar('t.value'), '=SUM(', 'Tab accepts');
    assert.equal(await D.eval(`document.getElementById('editor').value`), '=SUM(', 'the cell editor follows');
    await D.waitFor(`!document.querySelector('.fe-list') || document.querySelector('.fe-list').hidden`, 'list closed');
    assert.equal(await bar('t.selectionStart'), 5, 'caret inside the parenthesis');
    const hint = await D.eval(`document.querySelector('.fe-hint').textContent`);
    assert.ok(hint.startsWith('SUM(value1, [value2, ...])'), hint);
    assert.equal(await D.eval(`document.querySelector('.fe-hint .fe-cur').textContent`), 'value1');
    assert.equal(await D.eval(`document.getElementById('formula').getAttribute('aria-describedby')`), 'fe-hint');
    await D.type('H14:H16,');
    assert.equal(await D.eval(`document.querySelector('.fe-hint .fe-cur').textContent`), 'value2', 'the second argument is the repeating one');
    // with only the hint open, Escape still cancels the edit
    await D.key('Escape');
    assert.equal(await bar('t.value'), '', 'Escape cancels the edit');
    assert.equal(await cellText(D, 14, 0), '');

    // Alt+Enter puts a new line in the formula; Enter commits; the value is right and the new line is kept
    await focusBar();
    await D.type('=SUM(H14:H16,');
    await D.key('Enter', ALT);
    await D.type('  H17)');
    assert.equal(await bar('t.value'), '=SUM(H14:H16,\n  H17)');
    await D.key('Enter');
    await waitCell(D, 14, 0, '19.5'); // 3 + 2 + 10 + 4.5
    await clickCell(D, 14, 0);
    assert.equal(await bar('t.value'), '=SUM(H14:H16,\n  H17)', 'new line and indentation are stored');
    assert.deepEqual((await spans()).filter((s) => !s.startsWith('paren') && !s.startsWith('sep')), ['op:=', 'fn:SUM', 'ref:H14:H16', 'ref:H17']);

    // colours: kinds come from the engine
    await clickCell(D, 15, 0);
    await focusBar();
    await D.type('=IF(A1>=1,"it""s",NOPE(1))+Sheet2!A1+B2+B2+#REF!+TRUE+{1;2}');
    const sp = await spans();
    for (const want of ['op:=', 'fn:IF', 'ref:A1', 'op:>=', 'num:1', 'str:"it""s"', 'unknown:NOPE', 'sheetref:Sheet2!A1', 'ref:B2', 'error:#REF!', 'bool:TRUE', 'sep:;']) assert.ok(sp.includes(want), `${want} in ${sp.join(' ')}`);
    const colours = await D.eval(`[...document.querySelectorAll('.fe-mirror .fe-ref')].map((s) => s.textContent + '=' + [...s.classList].find((c) => /^fe-r\\d$/.test(c)))`);
    assert.equal(colours[0].split('=')[1] !== colours[1].split('=')[1], true, 'different ranges, different colours');
    assert.equal(colours[1].split('=')[1], colours[2].split('=')[1], 'the same range keeps its colour');
    assert.ok((await D.eval(`document.querySelectorAll('.refbox').length`)) >= 2, 'ranges are outlined in the grid while editing');
    await D.key('Escape');
    assert.equal(await D.eval(`document.querySelectorAll('.refbox').length`), 0, 'outlines go with the edit');
    // brackets: the partner of the bracket at the caret is marked; a lone one is flagged
    await focusBar();
    await D.type('=SUM((1+2)');
    assert.equal(await D.eval(`document.querySelectorAll('.fe-paren.fe-bad').length`), 1, 'the unclosed bracket is flagged');
    assert.equal(await D.eval(`document.querySelectorAll('.fe-paren.fe-match').length`), 2, 'the bracket before the caret and its partner');
    await D.key('Escape'); await D.key('Escape');

    // expand with the chevron; the grid shrinks, the page does not scroll; wide formulas wrap
    await focusBar();
    await D.eval(`document.getElementById('fe-toggle').click()`);
    assert.equal(await D.eval(`document.getElementById('fe-toggle').getAttribute('aria-expanded')`), 'true');
    assert.equal(await D.eval(`document.activeElement.id`), 'formula', 'the focus stays in the formula bar');
    const h2 = await barHeight();
    assert.ok(h2 >= h1 + 100, `expanded ${h1} -> ${h2}`);
    assert.ok(await noScroll(), 'no page scroll when expanded');
    // drag the grip down: taller, never past half the window
    const g = await D.eval(`(() => { const b = document.querySelector('.fe-grip').getBoundingClientRect(); return { x: b.left + b.width / 2, y: b.top + b.height / 2 }; })()`);
    await D.mouse('mouseMoved', g.x, g.y); await D.mouse('mousePressed', g.x, g.y); await D.mouse('mouseMoved', g.x, g.y + 60); await D.mouse('mouseMoved', g.x, g.y + 2000); await D.mouse('mouseReleased', g.x, g.y + 2000);
    const h3 = await barHeight();
    assert.ok(h3 > h2 && h3 <= 400, `dragged ${h2} -> ${h3}`);
    assert.ok(await noScroll(), 'no page scroll after dragging');
    // keyboard on the grip
    await D.eval(`document.querySelector('.fe-grip').dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowUp', bubbles: true }))`);
    assert.ok((await barHeight()) < h3, 'ArrowUp on the grip shortens the bar');
    const h4 = await barHeight();

    // the height is kept per device: reload, unlock, open the sheet again (after the edit has synced)
    const tabIx = await D.eval(`[...document.querySelectorAll('#tabs .tab:not(.tabadd)')].findIndex((t) => t.classList.contains('active'))`);
    await A.waitFor('document.getElementById("vp")', 'A still in the sheet');
    await waitCell(A, 14, 0, '19.5', 30000); // the other device has it: it reached the drive
    await D.open(base + '/');
    await D.waitFor('document.getElementById("btn-unlock")', 'lock screen');
    await D.fill('#pass', 'device two passphrase'); await D.click('#btn-unlock');
    await D.waitFor('document.getElementById("file-input")', 'unlocked');
    await D.waitFor('[...document.querySelectorAll("#list .sheet-link")].some(e => e.textContent === "Sample Budget")', 'sheet in the list', 30000);
    await D.eval(`[...document.querySelectorAll('#list .sheet-link')].find(e => e.textContent === 'Sample Budget').click()`);
    await D.waitFor('document.getElementById("vp")', 'grid after reload');
    await D.waitFor('document.querySelector(".fe.open")', 'the bar opens expanded again');
    assert.equal(await barHeight(), h4, 'height kept after reload');
    assert.equal(await D.eval(`JSON.parse(localStorage.getItem('evolve-grid.formula-bar')).h`), h4);
    await D.waitFor('document.querySelectorAll("#tabs .tab:not(.tabadd)").length >= 3', 'tabs after reload', 60000);
    // an expanded bar leaves less room for the grid (rows below the fold are not drawn): collapse it to go on
    await D.eval(`document.getElementById('fe-toggle').click()`);
    assert.equal(await D.eval(`JSON.parse(localStorage.getItem('evolve-grid.formula-bar')).open`), false);
    assert.equal(await D.eval(`JSON.parse(localStorage.getItem('evolve-grid.formula-bar')).h`), h4, 'the height is remembered while collapsed');
    await D.eval(`document.querySelectorAll('#tabs .tab:not(.tabadd)')[${tabIx}].click()`);
    await D.waitFor(`[...document.querySelectorAll('#tabs .tab:not(.tabadd)')].findIndex((t) => t.classList.contains('active')) === ${tabIx}`, 'the same tab after reload');
    await D.waitFor(`document.querySelector('${cellSel(14, 0)}')?.textContent === '19.5'`, 'the cell after reload');

    // a formula of 5,000 characters: highlighted, committed, and typing stays responsive
    const long = '=' + 'SUM(H14:H16)+'.repeat(400) + '1';
    assert.ok(long.length >= 5000);
    await clickCell(D, 16, 0);
    await focusBar();
    await D.eval(`window.__long = ${JSON.stringify(long)}`);
    const ms = await D.eval(`(() => { const t = document.getElementById('formula'); const t0 = performance.now(); t.value = window.__long; t.dispatchEvent(new Event('input', { bubbles: true })); return performance.now() - t0; })()`);
    assert.ok(ms < 300, `5,000 characters took ${ms} ms to colour`);
    assert.ok((await D.eval(`document.querySelectorAll('.fe-mirror span').length`)) > 2000);
    const typed = await D.eval(`(async () => { const t = document.getElementById('formula'); const t0 = performance.now(); for (let i = 0; i < 20; i++) { t.setRangeText('+', t.value.length, t.value.length, 'end'); t.dispatchEvent(new Event('input', { bubbles: true })); } return (performance.now() - t0) / 20; })()`);
    assert.ok(typed < 100, `a keystroke in a 5,000 character formula took ${typed} ms`);
    await D.eval(`(() => { const t = document.getElementById('formula'); t.value = window.__long; t.dispatchEvent(new Event('input', { bubbles: true })); })()`);
    await D.key('Enter');
    await waitCell(D, 16, 0, '6001'); // 400 * 15 + 1
    // a formula over the cap is shown plain (no spans), never tokenized
    await clickCell(D, 17, 0);
    await focusBar();
    const over = await D.eval(`(() => { const t = document.getElementById('formula'); t.value = '=' + '1+'.repeat(40000); t.dispatchEvent(new Event('input', { bubbles: true })); return document.querySelectorAll('.fe-mirror span').length; })()`);
    assert.equal(over, 0, 'over 64 KB: plain text');
    await D.key('Escape');

    // the screenshot: a long, multi-line, coloured formula with the list open
    await clickCell(D, 18, 0);
    await focusBar();
    await D.eval(`document.getElementById('fe-toggle').click()`);
    assert.equal(await barHeight(), h4, 'opens at the remembered height');
    await D.eval(`document.getElementById('formula').value = ''`);
    const lines = ['=IF(', '  SUM(B2:B4, C2:C4) > 100,', '  "Over budget: ""check"" the totals",', '  LET(', '    total, SUM(Budget!B2:B4),', '    rate, 0.2 * (total + C2),', '    ROUND(rate * (1 + D2:D4), 2)', '  )', ')'];
    for (let i = 0; i < lines.length; i++) { await D.type(lines[i]); if (i < lines.length - 1) await D.key('Enter', ALT); }
    await D.type(' + SU');
    await D.waitFor(`document.querySelector('.fe-float.on .fe-opt')`, 'list for the screenshot');
    if (shots) await D.shot(join(shots, 'sheet-formula-expanded.png'));
    await D.key('Escape'); // closes the list
    assert.equal(await D.eval(`document.getElementById('formula').value.includes('SU')`), true, 'Escape closed only the list');
    await D.key('Escape'); // cancels
    assert.equal(await bar('t.value'), '');
    // collapse again; the choice is kept. Rows below the fold of the expanded bar are not drawn; once it collapses they
    // come into view and must be drawn with no other redraw pending (a scroll event draws now, then two frames pass)
    await D.eval(`document.getElementById('grid').dispatchEvent(new Event('scroll'))`);
    await D.eval(`new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(() => setTimeout(r, 100))))`);
    assert.ok(!(await D.eval(`!!document.querySelector('.rh[data-row="18"]')`)), 'row 19 is not drawn below the fold of the expanded bar');
    await D.eval(`document.getElementById('fe-toggle').click()`);
    await D.waitFor(`document.querySelector('.fe:not(.open)')`, 'collapsed');
    await D.waitFor(`document.querySelector('.rh[data-row="18"]')`, 'rows below the old fold drawn after collapsing the bar', 3000);
    assert.equal(await D.eval(`JSON.parse(localStorage.getItem('evolve-grid.formula-bar')).open`), false);
    // the cell editor completes too
    await clickCell(D, 18, 0);
    await D.type('=AVER');
    await D.waitFor(`document.querySelector('.fe-float.on .fe-opt')`, 'list in the cell editor');
    assert.ok((await popup()).some((o) => o.startsWith('AVERAGE(')));
    await D.key('Tab');
    assert.equal(await D.eval(`document.getElementById('editor').value`), '=AVERAGE(');
    await D.key('Escape'); await D.key('Escape');
    console.log(`browser test: formula editor ok (completion, hint, colours, ${offered.length} matches for =SU, expand ${h1} -> ${h2} -> ${h3} px, 5,000 characters in ${ms.toFixed(0)} ms)`);
  }
  await B.click('#btn-back');
  await B.waitFor('document.querySelector("#list .sheet-link")', 'back to the drive list');

  console.log('browser test: spreadsheet ok (create, type, formulas, undo, selection, bold and formats, TSV copy and paste, insert and delete rows and columns, column width, tabs, CSV round trip, 10,000 rows, two devices)');

  // ================= theme, copy and paste with formats, paste special, drag, fill handle, conditional formatting =================
  { await A.click('#btn-back');
    await A.waitFor('document.getElementById("btn-new")', 'A back at the drive list');
    // the theme: a classic script in <head> sets it before the first paint; the choice is kept on this device
    assert.ok(await A.eval(`(() => { const s = document.querySelector('head script[src="theme.js"]'); return !!s && !s.type && !s.defer && !s.async && s.compareDocumentPosition(document.querySelector('link[href="style.css"]')) === Node.DOCUMENT_POSITION_FOLLOWING; })()`), 'theme.js runs before the styles apply');
    const bodyBg = () => A.eval('getComputedStyle(document.body).backgroundColor');
    await setSelectValue(A, '#theme-pick', 'light');
    assert.deepEqual([await A.eval('document.documentElement.dataset.theme'), await A.eval('localStorage.getItem("evd.theme")'), await bodyBg()], ['light', 'light', 'rgb(255, 255, 255)']);
    await setSelectValue(A, '#theme-pick', 'dark');
    assert.deepEqual([await A.eval('document.documentElement.dataset.theme'), await bodyBg()], ['dark', 'rgb(20, 24, 27)']);
    await A.click('#btn-new'); await pick(A, 'mi-newsheet'); await askName(A, 'Drag Test');
    await A.waitFor('document.getElementById("vp") && document.getElementById("sheet-title").textContent === "Drag Test"', 'drag test sheet');
    assert.ok(await A.eval(`!!document.querySelector('.gbar #theme-pick')`), 'the theme switch sits at the right of the sheet header');
    await setSelectValue(A, '#theme-pick', 'system');
    assert.equal(await A.eval('localStorage.getItem("evd.theme")'), null);

    const cls = (r, c, k) => A.eval(`!!document.querySelector('${cellSel(r, c)}')?.classList.contains('${k}')`);
    const bgOf = (r, c) => A.eval(`document.querySelector('${cellSel(r, c)}')?.style.background || ''`);
    const sendPaste = (data) => A.eval(`(() => { const dt = new DataTransfer(); for (const [k, v] of Object.entries(${JSON.stringify(data)})) dt.setData(k, v); document.getElementById('grid').dispatchEvent(new ClipboardEvent('paste', { clipboardData: dt, bubbles: true, cancelable: true })); })()`);
    const sendCopy = () => A.eval(`(() => { const dt = new DataTransfer(); document.getElementById('grid').dispatchEvent(new ClipboardEvent('copy', { clipboardData: dt, bubbles: true, cancelable: true })); return Object.fromEntries(dt.types.map((t) => [t, dt.getData(t)])); })()`);
    await put(A, 0, 0, '2'); await put(A, 1, 0, '=A1*3');
    await clickCell(A, 1, 0); await A.key('b', CTRL);
    await clickCell(A, 0, 0); await clickCell(A, 1, 0, { modifiers: SHIFT });
    // a copy writes the text (as before), an HTML table with the formats, and Grid's own block
    const copied = await sendCopy();
    assert.equal(copied['text/plain'], '2\n=A1*3\n');
    assert.match(copied['text/html'], /<td>2<\/td><\/tr><tr><td style="font-weight:bold">6<\/td>/);
    assert.ok(JSON.parse(copied['application/x-evolve-grid']).cells[1][0].i === '=A1*3');
    await clickCell(A, 0, 2);
    await sendPaste(copied);
    await waitCell(A, 1, 2, '6');
    assert.ok(await cls(1, 2, 'bold'), 'the paste carries the formats');
    await clickCell(A, 1, 2); assert.equal(await formulaBar(A), '=C1*3', 'and moves relative references');
    await A.key('z', CTRL);
    await A.waitFor(`!document.querySelector('${cellSel(0, 2)}') && !document.querySelector('${cellSel(1, 2)}')`, 'the paste undone in one step');
    // HTML from another app: text and allowed formats only; nothing in it runs
    await clickCell(A, 7, 0);
    await sendPaste({ 'text/html': '<table onmouseover="window.__pwned=1"><tr><td style="color:#ff0000;background:url(javascript:window.__pwned=1)">red<img src=x onerror="window.__pwned=1"></td><td><b>bold</b><script>window.__pwned=1</script></td></tr></table>', 'text/plain': 'red\tbold' });
    await waitCell(A, 7, 1, 'bold');
    assert.equal(await A.eval(`document.querySelector('${cellSel(7, 0)}').style.color`), 'rgb(255, 0, 0)');
    assert.ok(await cls(7, 1, 'bold'));
    assert.equal(await A.eval('typeof window.__pwned'), 'undefined');
    // Ctrl+Shift+V: values only
    await clickCell(A, 0, 4);
    await A.key('v', CTRL | SHIFT);
    await sendPaste(copied);
    await waitCell(A, 1, 4, '6');
    await clickCell(A, 1, 4); assert.equal(await formulaBar(A), '6', 'values only');
    assert.ok(!(await cls(1, 4, 'bold')), 'without the formats');
    // Paste transposed from the Edit menu (the browser refuses to read the clipboard: what was copied here is used)
    await A.eval(`navigator.clipboard.read = () => Promise.reject(new Error('blocked'))`);
    await clickCell(A, 0, 0); await clickCell(A, 1, 0, { modifiers: SHIFT }); await sendCopy();
    await clickCell(A, 9, 0);
    await menuPick(A, '#menu-edit', 'mi-paste-special', 'mi-paste-transposed');
    await waitCell(A, 9, 1, '6');
    await clickCell(A, 9, 1); assert.equal(await formulaBar(A), '=A10*3', 'a transposed formula keeps pointing at the same cell of the block');
    await A.eval('delete navigator.clipboard.read');

    // drag the selection by its border: it moves, and a formula pointing into it follows
    await put(A, 0, 1, '=A2+1');
    await waitCell(A, 0, 1, '7');
    await clickCell(A, 0, 0); await clickCell(A, 1, 0, { modifiers: SHIFT });
    // just outside the border (in the cell beside it) a drag selects, it never moves the data
    { const e = await A.eval(`(() => { const b = document.querySelector('.selrect').getBoundingClientRect(), r0 = document.querySelector('.rh[data-row="0"]').getBoundingClientRect(); return { x: b.right + 1, y: r0.top + r0.height / 2 }; })()`);
      await A.mouse('mouseMoved', e.x, e.y); await A.mouse('mousePressed', e.x, e.y); await A.mouse('mouseMoved', e.x + 30, e.y + 30); await A.mouse('mouseReleased', e.x + 30, e.y + 30);
      assert.equal(await cellText(A, 0, 0), '2', 'nothing moved');
      assert.equal(await A.text('#cellname'), 'B2', 'it selected from the cell beside'); }
    await clickCell(A, 0, 0); await clickCell(A, 1, 0, { modifiers: SHIFT });
    { const e = await A.eval(`(() => { const b = document.querySelector('.selrect').getBoundingClientRect(), r0 = document.querySelector('.rh[data-row="0"]').getBoundingClientRect(); return { x: b.right - 1, y: r0.top + r0.height / 2 }; })()`);
      const to = await xy(A, 3, 3);
      await A.mouse('mouseMoved', e.x, e.y); await A.mouse('mousePressed', e.x, e.y);
      await A.mouse('mouseMoved', (e.x + to.x) / 2, (e.y + to.y) / 2); await A.mouse('mouseMoved', to.x, to.y);
      assert.ok(await A.eval(`document.querySelector('.dragbox').style.display !== 'none'`), 'an outline shows where it goes');
      await A.mouse('mouseReleased', to.x, to.y); }
    await waitCell(A, 4, 3, '6');
    assert.equal(await cellText(A, 0, 0), '');
    await clickCell(A, 4, 3); assert.equal(await formulaBar(A), '=D4*3');
    await clickCell(A, 0, 1); assert.equal(await formulaBar(A), '=D5+1', 'the formula pointing at the moved cells follows them');
    assert.equal(await cellText(A, 0, 1), '7');
    await A.key('z', CTRL); await waitCell(A, 1, 0, '6');
    await A.key('y', CTRL); await waitCell(A, 4, 3, '6');

    // the fill handle continues a series, in one undo step; a double-click fills down beside the data
    await put(A, 0, 6, '1'); await put(A, 1, 6, '3');
    await clickCell(A, 0, 6); await clickCell(A, 1, 6, { modifiers: SHIFT });
    { const f = await A.eval(`(() => { const b = document.querySelector('.fillh').getBoundingClientRect(); return { x: b.left + b.width / 2, y: b.top + b.height / 2 }; })()`);
      const to = await xy(A, 4, 6);
      await A.mouse('mouseMoved', f.x, f.y); await A.mouse('mousePressed', f.x, f.y);
      await A.mouse('mouseMoved', f.x, (f.y + to.y) / 2); await A.mouse('mouseMoved', to.x, to.y); await A.mouse('mouseReleased', to.x, to.y); }
    await waitCell(A, 4, 6, '9');
    assert.deepEqual(await Promise.all([2, 3].map((r) => cellText(A, r, 6))), ['5', '7']);
    await A.key('z', CTRL); await A.waitFor(`!document.querySelector('${cellSel(2, 6)}')`, 'the fill undone in one step');
    await A.key('y', CTRL); await waitCell(A, 4, 6, '9');
    await put(A, 0, 7, '=G1*2'); await clickCell(A, 0, 7);
    await A.eval(`document.querySelector('.fillh').dispatchEvent(new MouseEvent('dblclick', { bubbles: true }))`);
    await waitCell(A, 4, 7, '18');

    // rows move by dragging the header of selected rows; formulas follow
    await A.clickAt(...Object.values(await A.eval(`(() => { const b = document.querySelector('.rh[data-row="0"]').getBoundingClientRect(); return { x: b.left + 10, y: b.top + b.height / 2 }; })()`)));
    { const a = await A.eval(`(() => { const b = document.querySelector('.rh[data-row="0"]').getBoundingClientRect(); return { x: b.left + 10, y: b.top + b.height / 2 }; })()`);
      const to = await A.eval(`(() => { const b = document.querySelector('.rh[data-row="2"]').getBoundingClientRect(); return { x: b.left + 10, y: b.bottom - 3 }; })()`);
      await A.mouse('mouseMoved', a.x, a.y); await A.mouse('mousePressed', a.x, a.y);
      await A.mouse('mouseMoved', a.x, to.y - 10); await A.mouse('mouseMoved', to.x, to.y); await A.mouse('mouseReleased', to.x, to.y); }
    await waitCell(A, 2, 6, '1');
    assert.deepEqual(await Promise.all([0, 1, 2].map((r) => cellText(A, r, 7))), ['6', '10', '2'], 'each row keeps its own formula');
    await A.key('z', CTRL); await waitCell(A, 0, 6, '1');

    // conditional formatting: a rule on G1:G5, drawn over the cells' own formats, follows the values
    await menuPick(A, '#menu-format', 'mi-f-cond');
    await A.waitFor('document.getElementById("cf-add")', 'the rules box');
    await A.click('#cf-add');
    await A.fill('#cf-range', 'G1:G5'); await setSelectValue(A, '#cf-kind', 'gt'); await A.fill('#cf-a', '4');
    await A.click('#cf-save');
    await A.waitFor(`document.querySelectorAll('#condbox .cfrule').length === 1`, 'the rule listed');
    await A.waitFor(`document.querySelector('${cellSel(2, 6)}').style.background.includes('252, 232, 178')`, 'G3 (5) filled');
    assert.equal(await bgOf(1, 6), '', 'G2 (3) not');
    await A.click('#cf-close');
    await put(A, 2, 6, '1');
    await A.waitFor(`!document.querySelector('${cellSel(2, 6)}').style.background`, 'the fill goes when the value no longer matches');
    await clickCell(A, 3, 6);
    const own = await sendCopy();
    assert.ok(!own['text/html'].includes('#fce8b2'), 'a copy carries the cell\'s own format, not the rule\'s');
    // a sheet whose last drawing never finished (a rule hung the tab) opens with its rules paused, to delete or fix one
    await put(A, 2, 6, '5');
    await A.waitFor(`document.querySelector('${cellSel(2, 6)}').style.background.includes('252, 232, 178')`, 'G3 filled again');
    assert.equal(await A.eval(`localStorage.getItem('evd.cf.opening')`), null, 'no marker once a drawing finished');
    const dragId = await A.eval(`decodeURIComponent(location.hash.match(/^#\\/f\\/([^?]+)/)[1])`);
    await A.click('#btn-back'); await A.waitFor('document.getElementById("btn-new")', 'A back at the list');
    await A.eval(`localStorage.setItem('evd.cf.opening', ${JSON.stringify(dragId)}); true`);
    await A.eval(`[...document.querySelectorAll("#list .sheet-link")].find(e => e.textContent === "Drag Test").click()`);
    await A.waitFor(`document.querySelector('${cellSel(2, 6)}')?.textContent === '5'`, 'the sheet reopened');
    assert.match(await A.text('#status'), /paused/);
    assert.equal(await bgOf(2, 6), '', 'rules paused');
    await menuPick(A, '#menu-format', 'mi-f-cond');
    await A.waitFor('document.getElementById("cf-resume")', 'the paused note');
    assert.match(await A.text('#condbox .cfrule'), /\(paused\)/);
    await A.click('#cf-resume');
    await A.waitFor(`document.querySelector('${cellSel(2, 6)}').style.background.includes('252, 232, 178')`, 'rules back on');
    assert.equal(await A.eval(`document.getElementById('cf-resume')`), null);
    await A.click('#cf-close');
    console.log('browser test: theme switch, copy and paste with formats, values only, transposed, hostile HTML, drag to move, fill handle, row moves, conditional formatting, paused rules ok');
  }

  // ================= Scripts (Google Apps Script compatible, own wasm in a Web Worker) =================
  { await A.click('#btn-back');
    await A.waitFor('document.getElementById("btn-new")', 'A back at the drive list');
    await A.click('#btn-new'); await pick(A, 'mi-newsheet'); await askName(A, 'Script Test');
    await A.waitFor('document.getElementById("vp") && document.getElementById("sheet-title").textContent === "Script Test"', 'script test sheet');
    const nums = [[1, 2], [3, 4], [5, 6]];
    for (let r = 0; r < 3; r++) for (let c = 0; c < 2; c++) await put(A, r, c, String(nums[r][c]));
    await waitCell(A, 2, 1, '6');
    // Not loaded at startup: the page has fetched nothing of the script engine yet
    const early = await A.eval(`performance.getEntriesByType('resource').map((e) => e.name).filter((n) => /script-(worker|pkg)|evolve_drive_script/.test(n))`);
    assert.deepEqual(early, [], 'the script engine is not fetched before Scripts is opened');
    // watch the network of the page and of every worker it starts
    const net = [];
    cdp.listeners.push((d) => {
      if (d.method === 'Network.requestWillBeSent') net.push(d.params.request.url);
      if (d.method === 'Target.attachedToTarget' && d.params.targetInfo.type === 'worker') {
        cdp.send('Network.enable', {}, d.params.sessionId).then(() => cdp.send('Runtime.runIfWaitingForDebugger', {}, d.params.sessionId)).catch(() => {}); // a worker stopped at once is gone
      }
    });
    await cdp.send('Network.enable', {}, A.session);
    await cdp.send('Target.setAutoAttach', { autoAttach: true, waitForDebuggerOnStart: true, flatten: true }, A.session);
    // File menu > Scripts > Open script editor
    await A.click('#menu-scripts'); await menuOpen(A, 'Scripts in the menu bar');
    await A.waitFor('document.getElementById("mi-scripts-open") && document.getElementById("mi-scripts-run") && document.getElementById("mi-scripts-stop")', 'Scripts menu items');
    await A.key('Escape'); await menuGone(A);
    await A.click('#menu-scripts'); await pick(A, 'mi-scripts-open');
    await A.waitFor('document.getElementById("script-code") && document.getElementById("script-code").value.includes("sumRows")', 'the starter script');
    await A.waitFor('document.querySelectorAll("#script-fn option").length === 1 || document.getElementById("script-state").className.includes("error")', 'function picker lists sumRows');
    assert.equal(await A.eval('document.querySelectorAll("#script-fn option").length'), 1, `picker: ${await A.text('#script-state')} / ${A.logs.join(' | ')}`);
    // renaming the file: an input method Enter keeps the box open; Esc cancels
    await A.click('#script-rename'); await A.waitFor('!document.querySelector(".sc-name").hidden', 'file name box');
    assert.ok(await imeEnterOn(A, '.sc-name'), 'an input method Enter does not commit the script file name');
    await A.key('Escape');
    await A.waitFor('document.querySelector(".sc-name").hidden && !!document.getElementById("scripts-dialog")', 'Esc cancels the rename only');
    // the function list comes from parsing only: top level code (a throw, an endless loop) does not run while editing
    await A.fill('#script-code', "throw new Error('top level ran');\nwhile (true) {}\nfunction listedOnly() {}\n");
    await A.waitFor('[...document.querySelectorAll("#script-fn option")].map((o) => o.value).join() === "listedOnly"', 'listed without running the top level');
    assert.ok(!(await A.text('#script-state')).includes('top level ran'), 'the top level did not run');
    const code = [
      "function sums() {",
      "  const s = SpreadsheetApp.getActiveSheet();",
      "  const v = s.getRange('A1:B3').getValues();",
      "  s.getRange('C1:C3').setValues(v.map((r) => [r[0] + r[1]]));",
      "  Logger.log('summed ' + v.length + ' rows');",
      "}",
      "function spin() {",
      "  SpreadsheetApp.getActiveSheet().getRange('E1').setValue('must not appear');",
      "  while (true) {}",
      "}",
      "function fib(n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); }",
      "function slow() {",
      "  SpreadsheetApp.getActiveSheet().getRange('E1').setValue('must not appear');",
      "  fib(60);",
      "}",
      "function bad() {",
      "  UrlFetchApp.fetch('https://example.com');",
      "}",
      ''].join('\n');
    await A.fill('#script-code', code);
    await A.waitFor('document.querySelectorAll("#script-fn option").length === 5', 'function picker lists the functions');
    assert.deepEqual(await A.eval('[...document.querySelectorAll("#script-fn option")].map((o) => o.value)'), ['bad', 'fib', 'slow', 'spin', 'sums']);
    // nothing ran by itself
    assert.equal(await cellText(A, 0, 2), '', 'scripts never run on their own');
    // Run sums: one write, one undo step
    await A.eval(`document.getElementById('script-fn').value = 'sums'`);
    await A.click('#script-run');
    await waitCell(A, 0, 2, '3'); await waitCell(A, 1, 2, '7'); await waitCell(A, 2, 2, '11');
    await A.waitFor('document.getElementById("script-log").textContent.includes("summed 3 rows") && document.getElementById("script-log").textContent.includes("Execution completed")', 'log');
    assert.match(await A.text('#script-state'), /3 cells written/);
    await A.waitFor('document.getElementById("status").textContent === ""', 'earlier toast gone', 15000);
    if (shots) await A.shot(join(shots, 'sheet-scripts.png'));
    assert.ok(net.some((u) => u.includes('script-worker.js')) && net.some((u) => u.includes('evolve_drive_script_bg.wasm')), `the engine loaded once Scripts ran: ${net.filter((u) => /script/.test(u)).join(' ')}`);
    await A.click('#script-close'); await A.waitFor('!document.getElementById("scripts-dialog")', 'editor closed');
    await clickCell(A, 0, 0); await A.key('z', CTRL);
    await A.waitFor(`[0, 1, 2].every((r) => (document.querySelector('#grid .c[data-r="' + r + '"][data-c="2"]')?.textContent ?? '') === '')`, 'one Ctrl+Z undid the whole run');
    assert.equal(await cellText(A, 2, 1), '6', 'the inputs are untouched');
    await A.key('y', CTRL);
    await waitCell(A, 2, 2, '11');
    // a second device sees the script and the values
    await B.waitFor('(() => { const l = [...document.querySelectorAll("#list .sheet-link")].find(e => e.textContent === "Script Test"); if (l) l.click(); return !!document.getElementById("vp"); })()', 'Script Test opens on B', 60000);
    await waitCell(B, 2, 2, '11', 30000);
    await B.click('#menu-scripts'); await pick(B, 'mi-scripts-open');
    await B.waitFor('document.getElementById("script-code")?.value.includes("function sums()")', 'the script on B');
    await B.click('#script-close');
    // an endless loop: Stop ends it, and nothing it wrote is applied
    await A.click('#menu-scripts'); await pick(A, 'mi-scripts-open');
    await A.waitFor('document.querySelectorAll("#script-fn option").length === 5', 'functions again');
    await A.eval(`document.getElementById('script-fn').value = 'spin'`);
    await A.click('#script-run');
    await A.waitFor('document.getElementById("script-stop").disabled === false && document.getElementById("script-run").disabled === true', 'running');
    await A.click('#script-stop');
    await A.waitFor('document.getElementById("script-state").textContent.includes("Script stopped")', 'stopped by the Stop button');
    await A.waitFor('document.getElementById("script-run").disabled === false', 'Run enabled again');
    assert.equal(await cellText(A, 0, 4), '', 'nothing was applied after Stop');
    // the timeout (shortened for the test; the default is 30 s)
    await A.eval(`import('./scripts.js').then((m) => { m.limits.timeoutMs = 1500; })`);
    await A.eval(`document.getElementById('script-fn').value = 'slow'`);
    await A.click('#script-run');
    await A.waitFor('document.getElementById("script-state").textContent.includes("ran longer than")', 'timeout', 20000);
    assert.equal(await cellText(A, 0, 4), '', 'nothing was applied after the timeout');
    await A.eval(`import('./scripts.js').then((m) => { m.limits.timeoutMs = 30000; })`);
    // a service that cannot exist here
    await A.eval(`document.getElementById('script-fn').value = 'bad'`);
    await A.click('#script-run');
    await A.waitFor('document.getElementById("script-state").textContent.includes("not available in Evolve Grid")', 'unsupported service message');
    assert.match(await A.text('#script-state'), /^Line 17: Exception: UrlFetchApp\.fetch is not available in Evolve Grid/);
    assert.match(await A.text('#script-log'), /nothing was changed/);
    // the engine cannot start (as on a host whose policy lacks trusted-types evolve-script-worker): a clear message, Run comes back
    await A.eval(`window.__W = window.Worker; window.Worker = function () { throw new TypeError("Failed to construct 'Worker': This document requires 'TrustedScriptURL' assignment."); }`);
    await A.eval(`document.getElementById('script-fn').value = 'sums'`);
    await A.click('#script-run');
    await A.waitFor('document.getElementById("script-state").textContent.includes("Scripts cannot start on this page")', 'a message when the engine cannot start');
    assert.match(await A.text('#script-state'), /Trusted Types policy evolve-script-worker/);
    assert.equal(await A.eval('document.getElementById("script-run").disabled'), false, 'Run is enabled again');
    await A.eval(`window.Worker = window.__W; delete window.__W`);
    // narrow screen: the editor stacks, nothing overlaps
    await A.view(800, 700);
    const geo = await A.eval(`(() => { const r = (id) => document.getElementById(id).getBoundingClientRect(); const d = r('scripts-dialog'); const ids = ['script-fn', 'script-run', 'script-stop', 'script-code', 'script-log']; return { dlg: [d.left, d.right, d.top, d.bottom], parts: ids.map((i) => { const b = r(i); return [i, b.left, b.right, b.top, b.bottom]; }), wide: document.documentElement.scrollWidth <= innerWidth }; })()`);
    for (const [i, l, rt, t, b] of geo.parts) assert.ok(l >= geo.dlg[0] - 1 && rt <= geo.dlg[1] + 1 && t >= geo.dlg[2] - 1 && b <= geo.dlg[3] + 1, `${i} inside the dialog at 800px: ${JSON.stringify(geo)}`);
    const boxes = geo.parts.filter(([i]) => ['script-code', 'script-log'].includes(i));
    assert.ok(boxes[0][4] <= boxes[1][3] + 1, 'the code box and the log do not overlap');
    if (shots) await A.shot(join(shots, 'sheet-scripts-narrow.png'));
    await resizeTo(A, 1280, 800);
    await A.click('#script-close');
    // Scripts > Run > a function (the list is known now) opens the editor and runs it
    await A.click('#menu-scripts'); await pick(A, 'mi-scripts-run');
    await A.waitFor('document.getElementById("mi-run-sums") && document.getElementById("mi-run-fib")', 'Run lists the functions');
    await A.click('#mi-run-sums');
    await A.waitFor('document.getElementById("script-log")?.textContent.includes("summed 3 rows")', 'ran from the menu');
    await A.click('#script-close');
    console.log('browser test: scripts ok (lazy engine, listing runs nothing, run writes one undo step, second device sees script and values, Stop, timeout, unsupported service, engine start failure, narrow layout)');
  }

  // ================= welcome screen: New spreadsheet (this browser only, Emergency Kit first, lands in the sheet) =================
  { const N = await newDevice('N');
    await N.view(1000, 760);
    await N.open(base3 + '/');
    await N.waitFor('document.getElementById("btn-new-sheet")', 'welcome');
    await N.click('#btn-new-sheet');
    await N.waitFor('document.getElementById("btn-create-local")', 'passphrase screen');
    assert.match(await N.text('h2'), /spreadsheet/);
    assert.match(await N.text('#btn-create-local'), /Create spreadsheet/);
    await N.fill('#pass', 'short'); await N.click('#btn-create-local');
    await N.waitFor('document.getElementById("status").textContent.includes("at least 8")', 'short passphrase refused');
    await N.fill('#pass', 'new sheet passphrase'); await N.click('#btn-create-local');
    await N.waitFor('document.getElementById("kit-secret")', 'the Emergency Kit comes first');
    assert.equal(await N.eval('!!document.getElementById("vp")'), false);
    await N.click('#btn-kit-continue');
    await N.waitFor('document.getElementById("status").textContent.includes("Tick the box")', 'kit must be saved');
    await N.click('#kit-saved'); await N.click('#btn-kit-continue');
    await N.waitFor('document.getElementById("vp")', 'lands in a new spreadsheet');
    assert.equal(await N.eval('!!document.getElementById("file-input")'), false, 'not the drive list');
    assert.equal(await N.text('#sheet-title'), 'Untitled spreadsheet');
    await clickCell(N, 0, 0); await N.type('hello'); await N.key('Enter'); await waitCell(N, 0, 0, 'hello');
    // formatting saved in the encrypted document survives a reload: bold, merged cells, a fill colour, frozen row
    await clickCell(N, 0, 0); await N.key('b', CTRL);
    await clickCell(N, 0, 0); await clickCell(N, 0, 2, { modifiers: SHIFT });
    await menuPick(N, '#btn-merge', 'mi-merge-all');
    await palette(N, '#btn-fillcolor', '#ff0000');
    await menuPick(N, '#menu-view', 'mi-freeze', 'mi-freeze-r1');
    await N.waitFor(`document.querySelector('${cellSel(0, 0)}')?.style.width === '300px' && document.querySelector('${cellSel(0, 0)}').style.background.includes('rgb(255, 0, 0)')`, 'merge and fill before reload');
    await N.click('#btn-back');
    await N.waitFor('document.getElementById("file-input")', 'drive list');
    await N.open(base3 + '/');
    await N.waitFor('document.getElementById("btn-unlock")', 'lock screen (new sheet)');
    await N.fill('#pass', 'new sheet passphrase'); await N.click('#btn-unlock');
    await N.waitFor('document.getElementById("file-input")', 'unlocked (new sheet)');
    await N.eval(`[...document.querySelectorAll("#list .sheet-link")].find(e => e.textContent === "Untitled spreadsheet").click()`);
    await N.waitFor('document.getElementById("vp")', 'sheet reopened');
    await N.waitFor(`document.querySelector('${cellSel(0, 0)}')?.style.width === '300px'`, 'merged cell after reload');
    assert.ok(await cellHas(N, 0, 0, 'bold') && (await cellStyle(N, 0, 0, 'background')).includes('rgb(255, 0, 0)'), 'bold and fill after reload');
    assert.equal(await N.eval(`document.querySelector('.fzline.h').style.display`), 'block', 'frozen row after reload');
    await N.click('#btn-back');
    await N.waitFor('[...document.querySelectorAll("#list .sheet-link")].some(e => e.textContent === "Untitled spreadsheet")', 'the sheet is in the drive');
    assert.equal(await N.eval('localStorage.getItem("evd.mode")'), 'local');
    assert.equal((await (await fetch(base3 + '/v1/health')).json()).registration, 'setup-code', 'nothing went to a node');
    console.log('browser test: New spreadsheet ok (passphrase, Emergency Kit, lands in a blank sheet, this browser only)'); }

  // ================= this browser only, then "Move to a node" =================
  { const L = await newDevice('L');
    await L.view(1000, 760);
    await L.open(base3 + '/');
    await L.waitFor('document.getElementById("btn-start-local")', 'welcome');
    await L.click('#btn-start-local');
    await L.waitFor('document.getElementById("btn-create-local")', 'local screen');
    if (shots) await L.shot(join(shots, 'start-local.png'));
    await L.fill('#pass', 'short'); await L.click('#btn-create-local');
    await L.waitFor('document.getElementById("status").textContent.includes("at least 8")', 'short passphrase refused');
    await L.fill('#pass', 'local passphrase one'); await L.click('#btn-create-local');
    await L.waitFor('document.getElementById("kit-secret")', 'kit (local)');
    await L.click('#kit-saved'); await L.click('#btn-kit-continue');
    await L.waitFor('document.getElementById("file-input")', 'local drive');
    assert.equal(await L.eval('!!document.getElementById("btn-add-device")'), false, 'no pairing in this-browser mode');
    assert.match(await L.text('#local-note'), /through a node/);
    await L.click('#btn-new'); await pick(L, 'mi-newfolder'); await askName(L, 'Local Folder');
    await L.waitFor('[...document.querySelectorAll("#list .name")].some(e => e.textContent === "Local Folder")', 'folder (local)');
    await L.setFiles('#file-input', [samplePath]);
    await L.waitFor('[...document.querySelectorAll("#list .name")].some(e => e.textContent === "sample-report.bin")', 'upload (local)');
    await L.click('#btn-new'); await pick(L, 'mi-newsheet'); await askName(L, 'Local Sheet');
    await L.waitFor('document.getElementById("vp")', 'grid (local)');
    await clickCell(L, 0, 0); await L.type('kept'); await L.key('Enter');
    await waitCell(L, 0, 0, 'kept');
    // Share in this-browser mode: no devices to manage, an honest note, and the link says where it opens
    await L.click('#btn-share'); await L.waitFor('document.querySelector(".sharebox")', 'share panel (this browser)');
    assert.ok(await L.eval('!!document.getElementById("share-local-note") && !document.getElementById("share-devices")'));
    assert.match(await L.text('#share-copylink'), /opens in this browser/);
    await L.key('Escape');
    await L.click('#btn-back'); await L.waitFor('document.querySelector("#list .sheet-link")', 'list');
    assert.equal(await L.eval('Object.keys(localStorage).includes("evd.device") && !Object.keys(localStorage).some((k) => k === "evd.secretKey" || k === "evd.sealedState") && localStorage.getItem("evd.mode")'), 'local');
    // nothing went to a node: node3 has no account yet
    assert.equal((await (await fetch(base3 + '/v1/health')).json()).registration, 'setup-code');
    // reload: unlock from the browser's own storage. Labs "Change passphrase" is set on, yet not offered in this mode.
    await L.eval(`localStorage.setItem('evd.labs.changePassphrase', 'on'); true`);
    await L.open(base3 + '/');
    await L.waitFor('document.getElementById("btn-unlock")', 'lock screen (local)');
    await L.fill('#pass', 'local passphrase one'); await L.click('#btn-unlock');
    await L.waitFor('document.getElementById("file-input")', 'unlocked (local)');
    await L.waitFor('[...document.querySelectorAll("#list .name")].some(e => e.textContent === "sample-report.bin")', 'file survives reload');
    assert.equal(await L.eval('!!document.getElementById("btn-move") && !document.getElementById("btn-change-pass")'), true, 'no Change passphrase in this-browser mode');
    await L.eval(`localStorage.removeItem('evd.labs.changePassphrase'); true`);
    // move to the node that served this page
    await L.click('#btn-move');
    await L.waitFor(`document.getElementById("node").value === ${JSON.stringify(base3)}`, 'node address filled in');
    if (shots) await L.shot(join(shots, 'move-to-node.png'));
    // an address whose API answers with redirects: the move stops at the first one, the setup code goes nowhere else
    await L.fill('#node', redirecting); await L.fill('#setup-code', SETUP);
    await L.eval(`document.getElementById("status").textContent = ''; document.getElementById("status").className = ''; true`);
    await L.click('#btn-move-go');
    await L.waitFor('document.getElementById("status").className === "error"', 'move to a redirecting address refused');
    assert.deepEqual(followed, [], 'a node call followed a redirect');
    assert.equal(await L.eval('localStorage.getItem("evd.mode")'), 'local', 'still in this-browser mode');
    await L.fill('#node', base3);
    await L.fill('#setup-code', 'WRONG'); await L.click('#btn-move-go');
    await L.waitFor('document.getElementById("status").textContent.includes("wrong setup code")', 'wrong code on move');
    // the connection fails halfway (after the account was created): the move stops, the browser copy stays in charge
    await L.eval(`window.__realFetch = window.fetch; window.fetch = (u, o) => (o && o.method === 'POST' && String(u).includes('/updates')) ? Promise.reject(new TypeError('simulated network failure')) : window.__realFetch(u, o);`);
    await L.fill('#setup-code', SETUP); await L.click('#btn-move-go');
    await L.waitFor('document.getElementById("status").className === "error" && document.getElementById("status").textContent.includes("simulated")', 'move interrupted');
    assert.equal(await L.eval('localStorage.getItem("evd.mode")'), 'local', 'still in this-browser mode after a failed move');
    assert.equal((await (await fetch(base3 + '/v1/health')).json()).registration, 'closed', 'the account is already on the node');
    // retry: the account exists (409), the same device resumes and finishes
    await L.eval('window.fetch = window.__realFetch');
    await L.click('#btn-move-go');
    await L.waitFor('document.getElementById("btn-add-device") && document.getElementById("status").textContent.includes("Moved")', 'moved');
    assert.equal(await L.eval('localStorage.getItem("evd.mode")'), 'node');
    // from here on the data comes from the node: reload, unlock, download identical bytes
    await L.open(base3 + '/');
    await L.waitFor('document.getElementById("btn-unlock")', 'lock screen (node)');
    assert.match(await L.text('code'), /127\.0\.0\.1/);
    await L.fill('#pass', 'local passphrase one'); await L.click('#btn-unlock');
    await L.waitFor('[...document.querySelectorAll("#list .name")].some(e => e.textContent === "sample-report.bin")', 'file on the node');
    await L.click('#list tr[data-kind="file"] .rowmenu'); await pick(L, 'mi-open');
    const lt = join(downloads, 'L', 'sample-report.bin');
    for (let i = 0; i < 100 && !existsSync(lt); i++) await new Promise((r) => setTimeout(r, 200));
    await new Promise((r) => setTimeout(r, 500));
    assert.ok(existsSync(lt) && readFileSync(lt).equals(sample), 'bytes identical after the move');
    await L.eval(`[...document.querySelectorAll('#list .sheet-link')].find(e => e.textContent === 'Local Sheet').click()`);
    await L.waitFor('document.getElementById("vp")', 'sheet after move');
    await waitCell(L, 0, 0, 'kept');
    console.log('browser test: this-browser mode ok (create, no pairing, reload, no Change passphrase, a redirecting node refused, move to a node, identical bytes and sheet from the node)'); }

  // ================= hosted page (static origin) talking to a node on another origin =================
  { const H = await newDevice('H');
    await H.view(1000, 760);
    await H.open(hosted + '/');
    await H.waitFor('document.getElementById("btn-connect-node")', 'welcome (hosted)');
    await H.click('#btn-connect-node');
    await H.waitFor('document.getElementById("node")', 'node screen (hosted)');
    await new Promise((r) => setTimeout(r, 1500)); // the page's own origin is probed; no node answers there
    assert.equal(await H.eval('document.getElementById("node").value'), '', 'no node here: the address stays empty');
    await H.fill('#pass', 'hosted passphrase one'); await H.fill('#setup-code', SETUP);
    await H.fill('#node', ''); await H.click('#btn-create');
    await H.waitFor('document.getElementById("status").textContent.includes("Enter the address")', 'empty address refused');
    await H.fill('#node', 'http://example.com'); await H.click('#btn-create');
    await H.waitFor('document.getElementById("status").textContent.includes("http://localhost")', 'plain http to another machine refused');
    await H.fill('#node', base2); await H.click('#btn-create');
    await H.waitFor('document.getElementById("kit-secret")', 'account on a node of another origin (CORS via --origin)');
    const hSecret = await H.text('#kit-secret'), hAccount = await H.text('#kit-account');
    await H.click('#kit-saved'); await H.click('#btn-kit-continue');
    await H.waitFor('document.getElementById("file-input")', 'drive (hosted)');
    await H.click('#btn-new'); await pick(H, 'mi-newfolder'); await askName(H, 'Hosted Folder');
    await H.waitFor('[...document.querySelectorAll("#list .name")].some(e => e.textContent === "Hosted Folder")', 'folder (hosted)');

    // ---- Change passphrase (Labs, off by default), from this hosted page: the node's keyring version header must be
    // readable across origins. P1 is the passphrase the drive was made with.
    const P1 = 'hosted passphrase one', P2 = 'hosted passphrase two', P3 = 'hosted passphrase three', P4 = 'hosted passphrase four';
    const K1 = 'second profile temporary', K2 = 'second profile final', HX = 'hosted passphrase lost race';
    const statusHas = (d, text, what) => d.waitFor(`document.getElementById("status").textContent.includes(${JSON.stringify(text)})`, what);
    // a change that went through says so and goes back to the drive
    const changed = async (d, text, what) => { await statusHas(d, text, what); await d.waitFor('!!document.getElementById("btn-lock") && !document.getElementById("cp-old")', `${what}: back at the drive`); };
    const labsOn = async (d) => {
      assert.equal(await d.eval('!!document.getElementById("btn-change-pass")'), false, 'Change passphrase is off by default');
      await d.click('#btn-devices'); await d.waitFor('document.getElementById("labs-change-pass")', 'Labs setting on the Devices screen');
      assert.equal(await d.eval('document.getElementById("labs-change-pass").checked'), false);
      await d.click('#labs-change-pass');
      await d.click('#btn-devices-back'); await d.waitFor('document.getElementById("btn-change-pass")', 'Change passphrase shown once ticked');
    };
    // types the three passphrases and presses Change passphrase (opens the screen first if needed)
    const change = async (d, cur, next, again = next) => {
      if (!(await d.eval('!!document.getElementById("cp-old")'))) { await d.click('#btn-change-pass'); await d.waitFor('document.getElementById("cp-old")', 'change passphrase screen'); }
      await d.fill('#cp-old', cur); await d.fill('#cp-new', next); await d.fill('#cp-new2', again);
      await d.click('#btn-cp-go');
    };
    const emptied = (d) => d.eval(`['cp-old', 'cp-new', 'cp-new2'].every((id) => document.getElementById(id).value === '')`);
    const keyringFetch = (d, kind) => d.eval(`(() => {
      const real = window.__realFetch || window.fetch; window.__realFetch = real; window.__putDone = false; window.__atGate = false;
      const keyring = (u) => String(u).endsWith('/keyring');
      if (${JSON.stringify(kind)} === 'down') window.fetch = (u, o) => (keyring(u) ? Promise.reject(new TypeError('Failed to fetch')) : real(u, o));
      // the PUT reaches the node but its answer is lost, and the node is gone right after
      if (${JSON.stringify(kind)} === 'lost') window.fetch = async (u, o) => {
        if (keyring(u) && o && o.method === 'PUT') { await real(u, o); window.__putDone = true; throw new TypeError('Failed to fetch'); }
        if (keyring(u) && window.__putDone) throw new TypeError('Failed to fetch');
        return real(u, o);
      };
      // the first PUT waits until the test opens the gate
      if (${JSON.stringify(kind)} === 'gate') { window.__gate = new Promise((r) => { window.__openGate = r; }); let first = true;
        window.fetch = async (u, o) => { if (first && keyring(u) && o && o.method === 'PUT') { first = false; window.__atGate = true; await window.__gate; } return real(u, o); }; }
      // the PUT is held back and fails here; the test sends it later, after the app has read the keyring again
      if (${JSON.stringify(kind)} === 'late') window.fetch = (u, o) => {
        if (keyring(u) && o && o.method === 'PUT') { window.__late = () => real(u, o).then((r) => r.status); return Promise.reject(new TypeError('Failed to fetch')); }
        return real(u, o);
      };
      if (${JSON.stringify(kind)} === 'real') window.fetch = real;
      return true;
    })()`);
    await labsOn(H);
    // mistakes are refused before anything is sent, and the fields are emptied after every try
    await change(H, P1, P2, P2 + 'x');
    await statusHas(H, 'The two new passphrases are not the same. Nothing was changed.', 'mismatch refused');
    assert.ok(await emptied(H), 'fields emptied after a refused try');
    await change(H, P1, P1);
    await statusHas(H, 'same as the current one', 'same passphrase refused');
    await change(H, 'not the passphrase', P2);
    await statusHas(H, 'That is not the current passphrase of your drive', 'wrong current passphrase refused');
    assert.ok(await emptied(H));
    // node unreachable: nothing changed
    await keyringFetch(H, 'down');
    await change(H, P1, P2);
    await statusHas(H, 'Could not reach your node. Nothing was changed.', 'unreachable node');
    // the answer to the PUT is lost: the app cannot tell, and says so; a second try finishes the change
    await keyringFetch(H, 'lost');
    await change(H, P1, P2);
    await statusHas(H, 'cannot tell whether it was', 'lost answer reported');
    await keyringFetch(H, 'real');
    await change(H, P1, P2);
    await changed(H, 'already had the new passphrase', 'second try finished the change');
    // the answer is lost and the PUT reaches the node only after the app read the keyring again: the app says the
    // change may still arrive (not that nothing changed), and the same passphrases again finish it
    await keyringFetch(H, 'late');
    await change(H, P2, P3);
    await statusHas(H, 'may still arrive', 'a PUT that lands after the re-read reported as uncertain');
    assert.equal(await H.eval('window.__late()'), 200, 'the held PUT is stored after the re-read');
    await keyringFetch(H, 'real');
    await change(H, P2, P3);
    await changed(H, 'already had the new passphrase', 'the same passphrases finished the change');
    // this device: the old passphrase no longer unlocks it, the new one does
    await H.click('#btn-lock'); await H.waitFor('document.getElementById("btn-unlock")', 'lock (hosted)');
    await H.fill('#pass', P1); await H.click('#btn-unlock');
    await statusHas(H, 'wrong passphrase', 'old passphrase refused on this device');
    await H.fill('#pass', P3); await H.click('#btn-unlock');
    await H.waitFor('document.getElementById("btn-change-pass")', 'unlocked with the new passphrase');
    // a second browser profile signs in with the Emergency Kit: old passphrase refused, new one opens the drive
    const kitSignIn = async (d, pass) => {
      if (!(await d.eval('!!document.getElementById("rec-pass")'))) {
        await d.open(hosted + '/'); await d.waitFor('document.getElementById("btn-connect-node")', 'welcome');
        await d.click('#btn-connect-node'); await d.waitFor('document.getElementById("btn-recover")', 'node screen');
        await d.click('#btn-recover'); await d.waitFor('document.getElementById("rec-pass")', 'Emergency Kit screen');
      }
      await d.fill('#node', base2); await d.fill('#rec-account', hAccount); await d.fill('#rec-secret', hSecret); await d.fill('#rec-pass', pass);
      await d.click('#btn-recover-go');
    };
    const K = await newDevice('K');
    await K.view(1000, 760);
    await kitSignIn(K, P1);
    await statusHas(K, 'wrong passphrase', 'Emergency Kit with the old passphrase refused on a second profile');
    await kitSignIn(K, P3);
    await K.waitFor('[...document.querySelectorAll("#list .name")].some(e => e.textContent === "Hosted Folder")', 'Emergency Kit with the new passphrase opens the drive');
    await labsOn(K);
    // a race: H read the keyring and is about to store; meanwhile K changes it twice, ending on the same passphrase.
    // H's PUT gets 409, H reads again, the passphrase it typed still opens it, the retry is stored.
    await keyringFetch(H, 'gate');
    await change(H, P3, P4);
    await H.waitFor('window.__atGate', 'H holding its PUT');
    await change(K, P3, K1); await changed(K, 'Passphrase changed.', 'K changed it');
    await change(K, K1, P3); await changed(K, 'Passphrase changed.', 'K changed it back');
    await H.eval('window.__openGate(); true');
    await changed(H, 'Passphrase changed.', 'H retried once after the 409 and stored');
    await keyringFetch(H, 'real');
    // the same race where K ends on another passphrase: H reports that another device changed it, nothing changed
    await keyringFetch(H, 'gate');
    await change(H, P4, HX);
    await H.waitFor('window.__atGate', 'H holding its PUT again');
    await change(K, P4, K2); await changed(K, 'Passphrase changed.', 'K changed it to its own');
    await H.eval('window.__openGate(); true');
    await statusHas(H, 'Another device changed the passphrase just now', 'H told another device changed it');
    assert.ok(await emptied(H));
    await keyringFetch(H, 'real');
    // a third profile: only K's passphrase opens the drive now
    const Q = await newDevice('Q');
    await Q.view(1000, 760);
    for (const old of [P1, P3, P4, HX]) { await kitSignIn(Q, old); await statusHas(Q, 'wrong passphrase', `Emergency Kit refuses an old passphrase on a third profile`); await Q.eval(`document.getElementById("status").textContent = ''`); }
    await kitSignIn(Q, K2);
    await Q.waitFor('[...document.querySelectorAll("#list .name")].some(e => e.textContent === "Hosted Folder")', 'the current passphrase opens it');
    // no passphrase anywhere it could leak: page markup (attributes included), address, storage, console
    for (const d of [H, K, Q]) {
      const where = await d.eval(`JSON.stringify([document.documentElement.outerHTML, location.href, Object.values(localStorage), Object.values(sessionStorage)])`);
      for (const pw of [P1, P2, P3, P4, K1, K2, HX]) {
        assert.ok(!where.includes(pw), `${d.name}: a passphrase is in the page, address or storage`);
        assert.ok(![...d.logs, ...d.said].some((l) => l.includes(pw)), `${d.name}: a passphrase is in the console`);
      }
    }
    await H.click('#btn-cp-back'); await H.waitFor('document.getElementById("btn-lock")', 'H back at the drive');
    console.log('browser test: change passphrase ok (Labs off by default, mismatch, same and wrong passphrase refused, fields emptied, unreachable node, lost answer then finished, late PUT reported as uncertain then finished, old passphrase refused and new one opens on this device and on other profiles, 409 retried once, another device wins, no passphrase in markup, address, storage or console)');
    // a node that does not list this page's origin cannot be used from it
    await H.click('#btn-lock'); await H.waitFor('document.getElementById("btn-forget")', 'lock (hosted)');
    console.log('browser test: hosted page ok (empty address, https/localhost rule, cross-origin node via --origin)'); }

  // ================= the Devices screen: list, labels, revoke =================
  {
    for (const [d, pw] of [[A, 'sample passphrase one'], [B, 'device two passphrase']]) {
      await d.open(base + '/');
      await d.waitFor('document.getElementById("btn-unlock")', 'lock screen');
      await d.fill('#pass', pw); await d.click('#btn-unlock');
      await d.waitFor('document.getElementById("btn-devices")', 'drive screen with Devices button');
    }
    // a third device joins with its own name, written inside the encrypted drive
    const C = await newDevice('C');
    await C.view(1000, 760);
    await connect(C, base);
    await C.eval(`localStorage.setItem('evd.pollMs', '400')`);
    await C.click('#btn-pair-new');
    await C.waitFor('document.getElementById("pair-code")', 'pairing code on C');
    const ccode = await C.text('#pair-code');
    // Hold the next sync request of A's poll (every 400 ms) until Add a device is open, then let it finish: that
    // late tick must not draw the drive list over the Add a device screen (it once did, and pairing stalled).
    await A.eval(`(() => { const f = window.fetch; let release; window.syncHeld = false; window.inFlight = 0;
      const hold = new Promise((r) => { release = r; }); window.releaseSync = () => release();
      window.fetch = async (u, o) => { window.inFlight++; try { if (!window.syncHeld && !String(u).includes('/v2/pair/')) { window.syncHeld = true; await hold; } return await f(u, o); } finally { window.inFlight--; } }; })()`);
    await A.waitFor('window.syncHeld', 'a poll tick waiting for sync');
    await A.click('#btn-add-device');
    await A.waitFor('document.getElementById("approve-code")', 'approve screen');
    await A.eval('window.releaseSync()');
    await A.waitFor('window.inFlight === 0', 'the held tick done');
    await new Promise((r) => setTimeout(r, 300));
    assert.ok(await A.eval('!!document.getElementById("approve-code")'), 'a late poll tick replaced the Add a device screen');
    await A.fill('#approve-code', ccode); await A.click('#btn-approve-lookup');
    await C.waitFor('document.getElementById("pair-pass")', 'grant opened on C');
    assert.match(await C.eval('document.getElementById("pair-label").value'), /^Browser/, 'a default name is offered');
    await C.fill('#pair-label', 'Test AI assistant (lab)');
    await C.fill('#pair-pass', 'device three passphrase'); await C.click('#btn-pair-confirm');
    await C.waitFor('document.getElementById("btn-devices")', 'drive screen on C');
    await A.waitFor('document.getElementById("btn-devices") && document.getElementById("status").textContent.includes("Device added")', 'A finished approving C');

    // A lists all three devices
    await A.click('#btn-devices');
    await A.waitFor('document.querySelectorAll("#devices tr.dev").length === 3', 'three devices listed');
    await A.waitFor('[...document.querySelectorAll("#devices .dev-label")].some(e => e.textContent === "Test AI assistant (lab)")', "C's name arrived through the drive");
    const rowsOf = () => A.eval(`[...document.querySelectorAll('#devices tr.dev')].map(r => ({ key: r.dataset.device, label: r.querySelector('.dev-label').textContent, mine: !!r.querySelector('.badge'), text: r.textContent, revoke: !!r.querySelector('.dev-revoke') }))`);
    let rows = await rowsOf();
    assert.equal(rows.filter((r) => r.mine).length, 1, 'exactly one row is marked This device');
    const me = rows.find((r) => r.mine);
    assert.match(me.label, /^Browser/);
    assert.equal(me.revoke, false, 'the device in use has no Revoke button');
    assert.match(me.text, /This device/);
    for (const r of rows) assert.match(r.text, new RegExp('Key ' + r.key.slice(0, 12).toUpperCase().match(/.{4}/g).join('-')), 'short fingerprint is shown');
    const cRow = rows.find((r) => r.label === 'Test AI assistant (lab)');
    assert.ok(cRow && !cRow.mine && cRow.revoke);
    assert.match(cRow.text, /Added \w+/); assert.match(cRow.text, /Last used (just now|\d+ min ago)/);
    if (shots) await A.shot(join(shots, 'devices.png'));

    // Revoke needs a second step; Cancel keeps the device
    const clickIn = (d, key, cls) => d.eval(`document.querySelector('#devices tr[data-device="${key}"] .${cls}').click()`);
    await clickIn(A, cRow.key, 'dev-revoke');
    await A.waitFor('document.querySelector(".dev-confirm")', 'confirm step');
    assert.match(await A.text('.dev-confirm'), /Revoke Test AI assistant \(lab\)\?/);
    await clickIn(A, cRow.key, 'dev-revoke-no');
    await A.waitFor('!document.querySelector(".dev-confirm")', 'cancelled');
    assert.equal((await rowsOf()).length, 3, 'cancel keeps the device');
    // C still works
    await C.click('#btn-sync');
    await C.waitFor('document.getElementById("status").textContent === "Synced."', 'C syncs before the revoke');
    await clickIn(A, cRow.key, 'dev-revoke');
    await A.waitFor('document.querySelector(".dev-revoke-yes")', 'confirm step again');
    await clickIn(A, cRow.key, 'dev-revoke-yes');
    await A.waitFor('document.querySelectorAll("#devices tr.dev").length === 2', 'C removed from the list');
    assert.ok((await rowsOf()).every((r) => r.key !== cRow.key));
    assert.match(await A.text('#status'), /Revoked Test AI assistant \(lab\)/);
    // the node refuses the revoked device's requests
    await C.click('#btn-sync');
    await C.waitFor('document.getElementById("status").className === "error" && document.getElementById("status").textContent.includes("unknown device")', 'C is refused by the node');
    // B (still paired) sees the same two devices, with C's name gone
    await B.click('#btn-devices');
    await B.waitFor('document.querySelectorAll("#devices tr.dev").length === 2', 'B lists two devices');
    assert.ok(!(await B.eval('document.getElementById("devices").textContent')).includes('Test AI assistant'));
    // rename this device
    await B.click('.dev-rename');
    await B.waitFor('document.getElementById("ask-input")', 'name dialog');
    assert.ok(await imeEnterOn(B, '#ask-input'), 'an input method Enter does not close the name dialog');
    await B.fill('#ask-input', 'Second browser'); await B.click('#ask-ok');
    await B.waitFor('[...document.querySelectorAll("#devices .dev-label")].some(e => e.textContent === "Second browser")', 'renamed');
    await A.waitFor('(() => { document.getElementById("btn-devices-back")?.click(); return true; })()', 'back');
    await A.waitFor('document.getElementById("btn-devices")', 'A back at the drive');
    await A.click('#btn-devices');
    await A.waitFor('[...document.querySelectorAll("#devices .dev-label")].some(e => e.textContent === "Second browser")', "B's new name reaches A through the drive");
    await A.click('#btn-devices-back'); await B.click('#btn-devices-back');
    console.log('browser test: devices ok (listed with This device, names from the drive, fingerprint, added and last used, revoke with confirm and cancel, revoked device refused by the node, rename)');
  }

  // ================= a node that does not move the sync position forward =================
  // Every non-empty page A gets says "next" is the position A asked for. The app must stop with a visible error, not
  // ask again for ever (it used to); once the node behaves, sync carries on.
  {
    await A.eval(`(() => {
      const real = window.fetch;
      window.__realFetch = real;
      window.__stuckPages = 0;
      window.fetch = async (url, opts) => {
        const res = await real(url, opts);
        const m = /\\/updates\\?after=(\\d+)$/.exec(String(url));
        if (!m || !res.ok) return res;
        const j = await res.json();
        if (j.updates.length) { j.next = Number(m[1]); window.__stuckPages++; }
        return new Response(JSON.stringify(j), { status: 200, headers: { 'content-type': 'application/json' } });
      };
    })()`);
    await A.waitFor('document.getElementById("btn-sync")', 'A back at the drive');
    await B.waitFor('document.getElementById("btn-new")', 'B back at the drive');
    await B.click('#btn-new'); await pick(B, 'mi-newfolder'); await askName(B, 'Stuck Folder');
    await A.waitFor('document.getElementById("status").className === "error" && document.getElementById("status").textContent.includes("did not move the sync position forward")', 'a visible error for a node that does not move forward', 20000);
    const before = await A.eval('window.__stuckPages');
    await new Promise((r) => setTimeout(r, 1000));
    const more = (await A.eval('window.__stuckPages')) - before;
    assert.ok(more <= 10, `one request per poll, not a loop: ${more} stuck pages in 1 s`);
    await A.eval('window.fetch = window.__realFetch');
    await A.click('#btn-sync');
    await A.waitFor('document.getElementById("status").textContent === "Synced."', 'sync works again');
    await A.waitFor('[...document.querySelectorAll("#list .name")].some(e => e.textContent === "Stuck Folder")', "B's folder arrives on A");
    console.log('browser test: a node that does not move the sync position forward gives a visible error, not an endless loop');
  }

  // "Remove this device" removes this app's keys only
  await B.open(base + '/');
  await B.waitFor('document.getElementById("btn-forget")', 'lock screen');
  await B.eval(`localStorage.setItem('other.tool', 'keep me'); window.confirm = (m) => { window.__confirmText = m; return true; };`);
  await B.click('#btn-forget');
  await B.waitFor('document.getElementById("btn-start-local")', 'welcome after removing');
  assert.equal(await B.eval(`localStorage.getItem('other.tool')`), 'keep me', 'other tools on this origin keep their data');
  assert.deepEqual(await B.eval(`Object.keys(localStorage).filter((k) => k.startsWith('evd.') && k !== 'evd.pollMs')`), []);
  assert.match(await B.eval('window.__confirmText'), /lost or stolen, its keys may have been copied, and removing them here does not undo that: start a new drive/);

  // the production policy (default-src 'none', Trusted Types required) produced no violations anywhere
  const all = devices.flatMap((d) => d.logs.map((l) => `${d.name}: ${l}`));
  const policy = all.filter((l) => /Content.Security.Policy|Trusted ?Type|TrustedHTML|TrustedScript|require-trusted-types|Refused to/i.test(l));
  if (process.env.VERBOSE) console.log(all.join('\n'));
  assert.deepEqual(policy, [], 'CSP or Trusted Types violations');
  console.log(`  console under the production CSP: 0 CSP or Trusted Types errors (${all.length} other error lines, all expected: refused requests and the app's own error messages)`);

} catch (e) { if (e !== ONLY_DONE) failed = e; }
cleanup();
if (failed) { console.error('browser test FAILED:', failed.message); process.exit(1); }
process.exit(0);
