// Scripts: Google Apps Script compatible scripts bound to a spreadsheet (see docs/DESIGN.md, "Scripts").
// The scripts live in the sheet's own document (they sync encrypted with it). They run only on an explicit Run, in a
// Web Worker that holds the engine (web/script-worker.js); the page applies the finished run's writes as ONE undo step.
// All text is set with textContent; nothing here parses HTML.
import { isComposing } from './menu.js';

export const limits = { timeoutMs: 30000 };

const FILE = 'Code.gs';
const STARTER = `// Scripts use the Google Apps Script API (spreadsheet-bound subset). Pick a function and press Run.
function sumRows() {
  const sheet = SpreadsheetApp.getActiveSheet();
  const rows = sheet.getRange('A1:B3').getValues();
  const sums = rows.map((r) => [Number(r[0]) + Number(r[1])]);
  sheet.getRange('C1:C3').setValues(sums);
  Logger.log('wrote ' + sums.length + ' sums');
}
`;
const WORKER_URL = new URL('./script-worker.js', import.meta.url);

let running = null; // { stop(reason) } while a script runs (one at a time in the page)
const listed = new Map(); // sheet id -> Map(file name -> { source, fns })
let lister = null; // the worker that lists functions (reused; replaced if it hangs)

// The page's policy forbids every Trusted Types policy except this one, which can only ever name the worker script of
// this app (same origin, this exact file): `trusted-types evolve-script-worker` is the one thing Scripts adds to it.
let policy = null;
function workerUrl() {
  const tt = globalThis.trustedTypes;
  if (!tt) return WORKER_URL.href;
  policy ||= tt.createPolicy('evolve-script-worker', { createScriptURL: (u) => { if (new URL(u, location.href).href !== WORKER_URL.href) throw new TypeError('not the script worker'); return u; } });
  return policy.createScriptURL(WORKER_URL.href);
}
function newWorker() { return new Worker(workerUrl(), { type: 'module' }); }
/** What to say when the page cannot start the engine (for example a host whose policy lacks the worker's policy name). */
function startError(e) {
  const m = String((e && e.message) || e);
  return 'Scripts cannot start on this page: ' + m + (/trusted/i.test(m) ? ' (the site must allow the Trusted Types policy evolve-script-worker).' : '');
}

let nextId = 1;
/** Sends one request to a worker and waits for its answer. `ms` ends it with an error; the worker is then terminated. */
function ask(worker, msg, ms) {
  const id = nextId++;
  return new Promise((resolve, reject) => {
    const done = () => { clearTimeout(t); worker.removeEventListener('message', onMsg); worker.removeEventListener('error', onErr); };
    const onMsg = (ev) => {
      if (!ev.data || ev.data.id !== id) return;
      done();
      if (ev.data.type === 'crash') reject(new Error('The script engine stopped: ' + ev.data.message));
      else resolve(JSON.parse(ev.data.out));
    };
    const onErr = (ev) => { done(); reject(new Error('The script engine stopped' + (ev && ev.message ? ': ' + ev.message : ' (out of memory?).'))); };
    const t = setTimeout(() => { done(); worker.terminate(); reject(Object.assign(new Error(`Script stopped: it ran longer than ${Math.round(ms / 1000)} seconds.`), { timeout: true })); }, ms);
    worker.addEventListener('message', onMsg); worker.addEventListener('error', onErr);
    worker.postMessage({ ...msg, id });
    ask.cancel = (why) => { done(); worker.terminate(); reject(Object.assign(new Error(why), { stopped: true })); };
  });
}

/** Top level function names of a script (private ones end in `_`), found by parsing it: nothing of it runs.
 *  Rejects only if the engine itself fails or cannot start. */
async function listFns(source) {
  if (!lister) { try { lister = newWorker(); } catch (e) { throw new Error(startError(e)); } }
  try { return await ask(lister, { type: 'list', source }, 5000); } catch (e) { lister.terminate(); lister = null; throw e; }
}

const files = (ctx) => JSON.parse(ctx.engine().sheetScripts(ctx.id));
const cacheOf = (ctx) => { let m = listed.get(ctx.id); if (!m) listed.set(ctx.id, (m = new Map())); return m; };

/** Runs `fn` of one script file. Resolves to `{ ok, error, line, logs, applied }`; never throws for script errors. */
export async function runScript(ctx, name, fn) {
  if (running) return { ok: false, error: 'A script is already running. Stop it first.', line: null, logs: [], applied: 0 };
  const file = files(ctx).find((f) => f.name === name);
  if (!file) return { ok: false, error: 'No such script.', line: null, logs: [], applied: 0 };
  let snapshot;
  try { snapshot = ctx.engine().sheetScriptSnapshot(ctx.id, ctx.tab()); } catch (e) { return { ok: false, error: String(e.message || e), line: null, logs: [], applied: 0 }; }
  let worker;
  try { worker = newWorker(); } catch (e) { return { ok: false, error: startError(e), line: null, logs: [], applied: 0 }; }
  const seed = crypto.getRandomValues(new Uint32Array(1))[0];
  let res;
  const wait = ask(worker, { type: 'run', snapshot, source: file.source, fn, options: { now: Date.now(), seed, name: ctx.name() } }, limits.timeoutMs);
  const cancel = ask.cancel;
  running = { stop: () => cancel('Script stopped.') };
  ctx.onRunState && ctx.onRunState(true);
  try { res = await wait; } catch (e) { res = { ok: false, error: e.message, line: null, logs: [], ops: [] }; } finally {
    running = null; worker.terminate(); ctx.onRunState && ctx.onRunState(false);
  }
  let applied = 0;
  if (res.ok && res.ops.length) {
    try { applied = JSON.parse(ctx.engine().sheetApplyScript(ctx.id, JSON.stringify(res.ops))).cells; ctx.changed(); } catch (e) { res = { ...res, ok: false, error: String(e.message || e) }; }
  }
  return { ok: res.ok, error: res.error, line: res.line, logs: res.logs || [], applied };
}

export function stopScript() { if (running) running.stop(); }
export const isRunning = () => !!running;

/** Menu items for the menu bar: open the editor, Run (the functions found so far) and Stop. */
export function scriptsMenu(ctx) {
  const fns = [];
  for (const f of files(ctx)) { const c = cacheOf(ctx).get(f.name); if (c && c.source === f.source) for (const n of c.fns) fns.push({ file: f.name, fn: n }); }
  const runItems = fns.length
    ? fns.map(({ file, fn }) => ({ id: `mi-run-${fn}`, label: fn, hint: file, run: () => openScripts(ctx, { run: { file, fn } }) }))
    : [{ id: 'mi-run-none', label: 'Open the editor to list functions', run: () => openScripts(ctx) }];
  return [
    { id: 'mi-scripts-open', label: 'Open script editor', icon: 'edit', run: () => openScripts(ctx) },
    { id: 'mi-scripts-run', label: 'Run', icon: 'next', sub: runItems },
    { id: 'mi-scripts-stop', label: 'Stop', disabled: !running, run: stopScript },
  ];
}

let open = null; // the one editor dialog

/** The editor: a file list, a code box, a function picker with Run and Stop, and the log. `opts.run` = { file, fn } runs at once. */
export function openScripts(ctx, opts = {}) {
  if (open) { open.focus(); if (opts.run) open.runNow(opts.run.file, opts.run.fn); return; }
  const { h } = ctx;
  const E = () => ctx.engine();
  let current = '';
  let saveTimer = null, listTimer = null;
  let trashed = null; // { name, source } of the last deleted file, for Undo

  const $list = h('div', { class: 'sc-files', role: 'listbox', 'aria-label': 'Script files' });
  const $name = h('input', { type: 'text', class: 'sc-name', 'aria-label': 'Script file name', maxlength: '64', hidden: true, autocomplete: 'off', spellcheck: 'false' });
  const $code = h('textarea', { id: 'script-code', class: 'sc-code', spellcheck: 'false', autocapitalize: 'off', autocomplete: 'off', wrap: 'off', 'aria-label': 'Script code' });
  const $fn = h('select', { id: 'script-fn', class: 'sc-fn', 'aria-label': 'Function to run' });
  const $run = h('button', { id: 'script-run', type: 'button', class: 'primary', onclick: () => go() }, 'Run');
  const $stop = h('button', { id: 'script-stop', type: 'button', disabled: true, onclick: () => stopScript() }, 'Stop');
  const $state = h('span', { id: 'script-state', class: 'sc-state', role: 'status' });
  const $log = h('div', { id: 'script-log', class: 'sc-log', role: 'log', 'aria-label': 'Log' });
  const $undo = h('button', { type: 'button', class: 'linklike', hidden: true, onclick: () => restore() }, 'Undo');
  const $note = h('span', { class: 'sc-note muted', role: 'status' }, $undo);

  const logLine = (text, cls = '') => { const d = h('div', { class: 'sc-line ' + cls }); d.textContent = text; $log.append(d); $log.scrollTop = $log.scrollHeight; return d; };
  const state = (t, bad = false) => { $state.textContent = t; $state.className = 'sc-state' + (bad ? ' error' : ''); };

  function save() {
    clearTimeout(saveTimer); saveTimer = null;
    if (!current) return;
    try { E().sheetScriptSet(ctx.id, current, $code.value); ctx.touched && ctx.touched(); } catch (e) { state(String(e.message || e), true); }
  }
  function renderList(select) {
    const fl = files(ctx);
    if (select !== undefined) current = select;
    if (!fl.some((f) => f.name === current)) current = fl.length ? fl[0].name : '';
    $list.replaceChildren(...fl.map((f) => h('button', { type: 'button', role: 'option', class: 'sc-file' + (f.name === current ? ' on' : ''), 'aria-selected': f.name === current ? 'true' : 'false', 'data-name': f.name, onclick: () => { save(); renderList(f.name); load(); } }, f.name)));
    $code.disabled = !current;
  }
  function load() {
    const f = files(ctx).find((x) => x.name === current);
    $code.value = f ? f.source : '';
    $code.disabled = !f;
    refreshFns();
  }
  async function refreshFns() {
    const f = files(ctx).find((x) => x.name === current);
    const keep = $fn.value;
    if (!f) { $fn.replaceChildren(); return; }
    try {
      const r = await listFns(f.source);
      if (f.name !== current || $code.value !== f.source) return; // edited meanwhile: the next change lists again
      if (r.ok) { cacheOf(ctx).set(f.name, { source: f.source, fns: r.functions }); }
      const names = r.ok ? r.functions : [];
      $fn.replaceChildren(...names.map((n) => h('option', { value: n }, n)));
      if (names.includes(keep)) $fn.value = keep;
      else if (names.includes('main')) $fn.value = 'main';
      state(r.ok ? (names.length ? '' : 'No functions yet.') : `Line ${r.line ?? '?'}: ${r.error}`, !r.ok);
    } catch (e) { state(String(e.message || e), true); }
  }
  function newFile() {
    save();
    const fl = files(ctx).map((f) => f.name);
    let n = fl.length ? 'Script' : FILE, i = 1;
    while (fl.includes(n.endsWith('.gs') ? n : n + '.gs')) n = `Script${++i}`;
    n = n.endsWith('.gs') ? n : n + '.gs';
    try { E().sheetScriptSet(ctx.id, n, fl.length ? 'function main() {\n  \n}\n' : STARTER); ctx.touched && ctx.touched(); } catch (e) { state(String(e.message || e), true); return; }
    renderList(n); load(); $code.focus();
  }
  function renameFile() {
    if (!current) return;
    save();
    $name.hidden = false; $name.value = current; $name.focus(); $name.select();
    const end = (ok) => {
      const v = $name.value; $name.hidden = true; $name.onblur = $name.onkeydown = null;
      if (ok && v && v !== current) { try { E().sheetScriptRename(ctx.id, current, v); ctx.touched && ctx.touched(); renderList(v); } catch (e) { state(String(e.message || e), true); } }
      $code.focus();
    };
    $name.onkeydown = (ev) => { if (isComposing(ev)) return; if (ev.key === 'Enter') { ev.preventDefault(); end(true); } else if (ev.key === 'Escape') { ev.stopPropagation(); end(false); } };
    $name.onblur = () => end(true);
  }
  function deleteFile() {
    if (!current) return;
    const f = files(ctx).find((x) => x.name === current);
    clearTimeout(saveTimer); saveTimer = null;
    trashed = f ? { name: f.name, source: f.source } : null;
    E().sheetScriptDelete(ctx.id, current); ctx.touched && ctx.touched();
    cacheOf(ctx).delete(current);
    current = ''; renderList(); load();
    $note.replaceChildren(trashed ? `Deleted ${trashed.name}. ` : '', $undo);
    $undo.hidden = !trashed;
  }
  function restore() {
    if (!trashed) return;
    let name = trashed.name;
    if (files(ctx).some((f) => f.name === name)) name = 'Restored ' + name;
    try { E().sheetScriptSet(ctx.id, name, trashed.source); ctx.touched && ctx.touched(); } catch (e) { state(String(e.message || e), true); return; }
    trashed = null; $undo.hidden = true; $note.replaceChildren($undo);
    renderList(name); load();
  }
  async function go(file = current, fn = $fn.value) {
    if (file === current) save();
    if (!fn) { state('Pick a function to run first (the script may have an error).', true); return; }
    $log.replaceChildren();
    state(`Running ${fn}...`);
    $run.disabled = true;
    try {
      const r = await runScript({ ...ctx, onRunState: (on) => { $stop.disabled = !on; $run.disabled = on; ctx.onRunState && ctx.onRunState(on); } }, file, fn);
      for (const l of r.logs) logLine(l);
      if (r.ok) { state(r.applied ? `Done. ${r.applied} cell${r.applied === 1 ? '' : 's'} written (Ctrl+Z undoes it).` : 'Done. Nothing was written.'); logLine('Execution completed', 'sc-ok'); }
      else {
        state(r.line ? `Line ${r.line}: ${r.error}` : r.error, true);
        const e = logLine((r.line ? `Line ${r.line}: ` : '') + r.error + ' (nothing was changed)', 'sc-err');
        if (r.line) { e.classList.add('jump'); e.onclick = () => gotoLine(r.line); }
      }
    } catch (e) { // never leave Run disabled without a word
      const m = String((e && e.message) || e);
      state(m, true); logLine(m + ' (nothing was changed)', 'sc-err');
    } finally { $run.disabled = false; $stop.disabled = true; }
  }
  function gotoLine(n) {
    const lines = $code.value.split('\n'); let at = 0;
    for (let i = 0; i < n - 1 && i < lines.length; i++) at += lines[i].length + 1;
    $code.focus(); $code.setSelectionRange(at, at + (lines[n - 1] || '').length);
  }

  $code.addEventListener('input', () => {
    clearTimeout(saveTimer); saveTimer = setTimeout(save, 400);
    clearTimeout(listTimer); listTimer = setTimeout(refreshFns, 700);
  });
  $code.addEventListener('keydown', (ev) => {
    if (ev.key === 'Tab' && !ev.ctrlKey && !ev.altKey && !ev.metaKey) {
      ev.preventDefault();
      const a = $code.selectionStart, b = $code.selectionEnd, v = $code.value;
      if (ev.shiftKey) { // outdent the lines of the selection by up to two spaces
        const s = v.lastIndexOf('\n', a - 1) + 1, block = v.slice(s, b), out = block.replace(/^( {1,2}|\t)/gm, '');
        $code.setRangeText(out, s, b, 'preserve'); $code.setSelectionRange(Math.max(s, a - (block.length - out.length > 0 ? Math.min(2, (block.match(/^( {1,2}|\t)/) || [''])[0].length) : 0)), b - (block.length - out.length));
      } else if (a !== b && v.slice(a, b).includes('\n')) { // indent every line of a multi line selection
        const s = v.lastIndexOf('\n', a - 1) + 1, block = v.slice(s, b), out = block.replace(/^/gm, '  ');
        $code.setRangeText(out, s, b, 'preserve'); $code.setSelectionRange(a + 2, b + (out.length - block.length));
      } else { $code.setRangeText('  ', a, b, 'end'); }
      $code.dispatchEvent(new Event('input'));
    } else if (ev.key === 'Enter' && (ev.ctrlKey || ev.metaKey)) { ev.preventDefault(); go(); }
  });

  const close = () => {
    save(); clearTimeout(listTimer);
    shade.remove(); open = null; document.removeEventListener('keydown', onKey, true);
    if (lister) { lister.terminate(); lister = null; }
    if (ctx.returnFocus) ctx.returnFocus();
  };
  const onKey = (ev) => { if (ev.key === 'Escape' && document.activeElement !== $name) { ev.stopPropagation(); close(); } };
  const dlg = h('div', { id: 'scripts-dialog', class: 'dialog scripts', role: 'dialog', 'aria-modal': 'true', 'aria-label': 'Scripts' },
    h('div', { class: 'sc-head' }, h('h2', {}, 'Scripts'), h('span', { class: 'muted' }, 'Google Apps Script compatible. Runs only when you press Run.'), h('span', { class: 'grow' }),
      h('button', { id: 'script-close', type: 'button', 'aria-label': 'Close the script editor', onclick: close }, 'Close')),
    h('div', { class: 'sc-main' },
      h('div', { class: 'sc-side' },
        h('div', { class: 'sc-sidebtns' },
          h('button', { id: 'script-new', type: 'button', onclick: newFile }, 'New'),
          h('button', { id: 'script-rename', type: 'button', onclick: renameFile }, 'Rename'),
          h('button', { id: 'script-delete', type: 'button', class: 'danger', onclick: deleteFile }, 'Delete')),
        $name, $list, $note),
      h('div', { class: 'sc-edit' },
        h('div', { class: 'sc-bar' }, $fn, $run, $stop, $state),
        $code,
        $log)));
  const shade = h('div', { class: 'shade scripts-shade', onmousedown: (ev) => { if (ev.target === shade) close(); } }, dlg);
  document.body.append(shade);
  document.addEventListener('keydown', onKey, true);

  const api = {
    focus: () => $code.focus(),
    runNow: async (file, fn) => { renderList(file); load(); await refreshFns(); $fn.value = fn; go(file, fn); },
  };
  open = api;
  if (!files(ctx).length) newFile(); else { renderList(); load(); }
  $code.focus();
  if (opts.run) api.runNow(opts.run.file, opts.run.fn);
}
