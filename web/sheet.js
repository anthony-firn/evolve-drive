// Evolve Grid: the spreadsheet screen. The grid is drawn here (virtualised: only the cells on screen exist
// in the page); all data, formulas and sync live in the WASM core. Cell text is only ever set with textContent.

import { icon, openMenu, openMenuAt, onContext, isMenuKey } from './menu.js';

const RH = 24; // row height
const HW = 52; // row header width
const HH = 24; // column header height
const MORE = 1000; // rows added at a time
const MAX_ZIP_BYTES = 100e6; // xlsx import: total uncompressed size, from the zip directory
const MAX_ZIP_ENTRIES = 500;
const MAX_CSV_CELLS = 2e6;
const FORMATS = [['', 'Automatic'], ['num', 'Number 1,234.50'], ['int', 'Integer 1,235'], ['pct', 'Percent 12.50%'], ['cur', 'Currency $1,234.50'], ['sci', 'Scientific 1.23E+3']];

export function colName(i) {
  let s = '';
  for (i += 1; i > 0; i = Math.floor((i - 1) / 26)) s = String.fromCharCode(65 + ((i - 1) % 26)) + s;
  return s;
}

/** ctx: { engine(), id, name, h, say, sync(), back() } */
export function openSheet(ctx) {
  const { h, say, id } = ctx;
  const E = () => ctx.engine();
  let tabs = [], tab = '';
  let size = { rows: 0, cols: 0, widths: [] };
  let offs = [0];
  let anchor = { r: 0, c: 0 }, focus = { r: 0, c: 0 };
  let editing = null; // { r, c, orig }
  let lastCopy = null; // { text, r, c } of the last copy made here
  let syncTimer = null, frame = 0, alive = true;

  const guard = (fn) => (...a) => { try { return fn(...a); } catch (e) { say(String(e && e.message ? e.message : e), true); console.error(e); } };

  // ---- page ----
  const btn = (idv, ic, title, fn) => h('button', { id: idv, type: 'button', title, 'aria-label': title, class: 'tb', onclick: guard(fn) }, icon(ic));
  const sep = () => h('span', { class: 'sep' });
  const fmtSelect = h('select', { id: 'fmt-select', title: 'Number format', 'aria-label': 'Number format', onchange: guard((ev) => { applyFormat('num:' + ev.target.value); $grid.focus(); }) },
    FORMATS.map(([v, l]) => h('option', { value: v }, l)));
  const csvInput = h('input', { type: 'file', id: 'csv-input', accept: '.csv,text/csv,text/plain', hidden: true, onchange: (ev) => importCsv(ev.target.files[0]).catch((e) => say(String(e.message || e), true)) });
  const xlsxInput = h('input', { type: 'file', id: 'xlsx-input', accept: '.xlsx,application/vnd.openxmlformats-officedocument.spreadsheetml.sheet', hidden: true, onchange: (ev) => importXlsx(ev.target.files[0]).catch((e) => say(String(e.message || e), true)) });
  const $name = h('span', { id: 'cellname', class: 'cellname' }, 'A1');
  const $bar = h('input', { id: 'formula', type: 'text', autocomplete: 'off', spellcheck: 'false', 'aria-label': 'Formula bar' });
  const $editor = h('input', { id: 'editor', type: 'text', class: 'editor', autocomplete: 'off', spellcheck: 'false', 'aria-label': 'Cell editor' });
  const $colhead = h('div', { class: 'colhead' });
  const $rowhead = h('div', { class: 'rowhead' });
  const $cells = h('div', { class: 'cells' });
  const $selrect = h('div', { class: 'selrect' });
  const $active = h('div', { class: 'cursor' });
  const $body = h('div', { class: 'gbody' }, $cells, $selrect, $active, $editor);
  const $corner = h('div', { class: 'corner' });
  const $vp = h('div', { id: 'vp', class: 'vp' }, $body, $colhead, $rowhead, $corner);
  const $spacer = h('div', { class: 'spacer' });
  const $grid = h('div', { id: 'grid', class: 'grid', tabindex: '0', role: 'grid', 'aria-label': 'Spreadsheet' }, $vp, $spacer);
  const $tabs = h('div', { id: 'tabs', class: 'tabsbar' });
  const $wait = h('p', { id: 'sheet-wait', class: 'muted' }, 'Waiting for this spreadsheet to sync...');

  const root = h('section', { id: 'sheet-root', class: 'sheet' },
    h('div', { class: 'gbar' },
      h('button', { id: 'btn-back', type: 'button', class: 'backbtn', title: 'Back to the drive', onclick: () => { destroy(); ctx.back(); } }, icon('back'), 'Drive'),
      h('strong', { class: 'brand' }, 'Evolve Grid'),
      h('span', { id: 'sheet-title', class: 'sheet-title' }, ctx.name),
      h('span', { class: 'muted hint' }, 'Synced automatically')),
    h('div', { class: 'toolbar', role: 'toolbar', 'aria-label': 'Formatting' },
      btn('btn-undo', 'undo', 'Undo (Ctrl+Z)', () => undoRedo(true)),
      btn('btn-redo', 'redo', 'Redo (Ctrl+Y)', () => undoRedo(false)),
      sep(),
      btn('btn-bold', 'bold', 'Bold (Ctrl+B)', () => applyFormat('toggle:b')),
      btn('btn-italic', 'italic', 'Italic (Ctrl+I)', () => applyFormat('toggle:i')),
      fmtSelect,
      h('span', { class: 'grow' }),
      csvInput, xlsxInput,
      h('button', { id: 'btn-file', type: 'button', class: 'tb', title: 'File: import, export and more', 'aria-label': 'File menu', 'aria-haspopup': 'menu', onclick: (ev) => openMenuAt(ev.currentTarget, fileItems(), 'below') }, icon('more'))),
    h('div', { class: 'fbar' }, $name, h('span', { class: 'fx', 'aria-hidden': 'true' }, 'fx'), $bar),
    $wait, $grid, $tabs);

  // ---- state ----
  function loadTabs() {
    tabs = JSON.parse(E().sheetTabs(id));
    if (!tabs.some((t) => t.id === tab)) tab = tabs.length ? tabs[0].id : '';
  }
  function loadSize() {
    if (!tab) return;
    size = JSON.parse(E().sheetTabSize(id, tab));
    offs = [0];
    for (let i = 0; i < size.cols; i++) offs.push(offs[i] + size.widths[i]);
  }
  const sel = () => ({ r0: Math.min(anchor.r, focus.r), r1: Math.max(anchor.r, focus.r), c0: Math.min(anchor.c, focus.c), c1: Math.max(anchor.c, focus.c) });
  const cell = (r, c) => JSON.parse(E().sheetView(id, tab, r, r + 1, c, c + 1))[0]?.[0] || { d: '', i: '', f: '', k: ' ' };
  const colAt = (x) => { let lo = 0, hi = size.cols - 1; while (lo < hi) { const m = (lo + hi + 1) >> 1; if (offs[m] <= x) lo = m; else hi = m - 1; } return lo; };
  const clampR = (r) => Math.max(0, Math.min(size.rows - 1, r));
  const clampC = (c) => Math.max(0, Math.min(size.cols - 1, c));

  function scheduleSync() {
    clearTimeout(syncTimer);
    syncTimer = setTimeout(() => { if (alive) ctx.sync().catch((e) => say(String(e.message || e), true)); }, 300);
  }
  /** After any change to the document: reload sizes and redraw. */
  function changed({ sync = true } = {}) {
    loadTabs(); loadSize();
    anchor = { r: clampR(anchor.r), c: clampC(anchor.c) };
    focus = { r: clampR(focus.r), c: clampC(focus.c) };
    renderAll();
    if (sync) scheduleSync();
  }

  // ---- drawing ----
  function renderAll() {
    $wait.hidden = !!tab;
    $grid.hidden = !tab;
    renderTabs();
    render();
    updateBar();
  }
  function renderTabs() {
    $tabs.replaceChildren(...tabs.map((t) => {
      const active = t.id === tab;
      const b = h('span', { role: 'tab', tabindex: '0', class: 'tab' + (active ? ' active' : ''), 'data-tab': t.id, 'aria-selected': String(active), onkeydown: (ev) => { if (ev.key === 'Enter' && ev.target === b) b.click(); else if (isMenuKey(ev)) { ev.preventDefault(); openMenuAt(b, tabMenu(t)); } }, onclick: guard(() => { if (editing) commit(); tab = t.id; anchor = focus = { r: 0, c: 0 }; $grid.scrollTop = 0; $grid.scrollLeft = 0; changed({ sync: false }); }), ondblclick: () => renameTab(t, b) }, t.name);
      if (!active) return b;
      const del = h('button', { type: 'button', class: 'tabdel', title: 'Delete this tab', 'aria-label': 'Delete tab', onclick: guard((ev) => {
        ev.stopPropagation();
        if (del.dataset.armed) { E().sheetDeleteTab(id, t.id); changed(); return; }
        del.dataset.armed = '1'; del.textContent = 'Delete?';
        setTimeout(() => { if (del.isConnected) { delete del.dataset.armed; del.textContent = '×'; } }, 3000);
      }) }, '×');
      return h('span', { class: 'tabgroup' }, b, tabs.length > 1 ? del : '');
    }), h('button', { id: 'btn-addtab', type: 'button', class: 'tabadd', title: 'Add a tab', onclick: guard(addTab) }, icon('plus')));
  }
  function renameTab(t, b) {
    const input = h('input', { type: 'text', class: 'tab-rename', value: t.name, 'aria-label': 'Tab name' });
    let done = false;
    const finish = guard((ok) => {
      if (done) return; done = true;
      if (ok && input.value.trim() !== t.name) E().sheetRenameTab(id, t.id, input.value);
      changed();
    });
    input.onkeydown = (e) => { if (e.key === 'Enter') { e.preventDefault(); finish(true); } else if (e.key === 'Escape') finish(false); };
    input.onblur = () => finish(true);
    b.replaceChildren(input); input.focus(); input.select();
  }

  function render() {
    if (!tab) return;
    const sl = $grid.scrollLeft, st = $grid.scrollTop, vw = $grid.clientWidth, vh = $grid.clientHeight;
    const bw = Math.max(0, vw - HW), bh = Math.max(0, vh - HH);
    $vp.style.width = vw + 'px'; $vp.style.height = vh + 'px';
    $spacer.style.width = HW + offs[size.cols] + 'px'; $spacer.style.height = HH + size.rows * RH + 'px'; $spacer.style.marginTop = -vh + 'px';
    for (const [e, l, t, w, hh] of [[$body, HW, HH, bw, bh], [$colhead, HW, 0, bw, HH], [$rowhead, 0, HH, HW, bh]]) {
      e.style.left = l + 'px'; e.style.top = t + 'px'; e.style.width = w + 'px'; e.style.height = hh + 'px';
    }
    const r0 = Math.min(size.rows - 1, Math.floor(st / RH)), r1 = Math.min(size.rows - 1, Math.floor((st + bh) / RH));
    const c0 = colAt(sl), c1 = colAt(sl + bw);
    const data = JSON.parse(E().sheetView(id, tab, r0, r1 + 1, c0, c1 + 1));
    const s = sel();
    const cf = document.createDocumentFragment(), chf = document.createDocumentFragment(), rhf = document.createDocumentFragment();
    for (let c = c0; c <= c1; c++) {
      const ch = h('div', { class: 'ch' + (c >= s.c0 && c <= s.c1 ? ' sel' : ''), 'data-col': c }, colName(c));
      ch.style.left = offs[c] - sl + 'px'; ch.style.width = size.widths[c] + 'px';
      chf.append(ch);
    }
    for (let r = r0; r <= r1; r++) {
      const rh = h('div', { class: 'rh' + (r >= s.r0 && r <= s.r1 ? ' sel' : ''), 'data-row': r }, String(r + 1));
      rh.style.top = r * RH - st + 'px';
      rhf.append(rh);
      const line = data[r - r0] || [];
      for (let c = c0; c <= c1; c++) {
        const v = line[c - c0];
        if (!v || (!v.d && !v.f)) continue;
        const e = document.createElement('div');
        e.className = 'c' + (v.k === 'n' ? ' num' : v.k === 'e' ? ' err' : v.k === 'b' ? ' bool' : '') + (/\bb\b/.test(v.f) ? ' bold' : '') + (/\bi\b/.test(v.f) ? ' ital' : '');
        e.textContent = v.d;
        e.style.left = offs[c] - sl + 'px'; e.style.top = r * RH - st + 'px'; e.style.width = size.widths[c] + 'px';
        e.dataset.r = r; e.dataset.c = c;
        cf.append(e);
      }
    }
    for (let c = c0; c <= c1; c++) {
      const vl = h('div', { class: 'vl' });
      vl.style.left = offs[c + 1] - sl - 1 + 'px';
      cf.prepend(vl);
    }
    $body.style.backgroundPositionY = -(st % RH) + 'px';
    $cells.replaceChildren(cf); $colhead.replaceChildren(chf); $rowhead.replaceChildren(rhf);
    place($selrect, s.r0, s.c0, s.r1, s.c1);
    place($active, focus.r, focus.c, focus.r, focus.c);
    if (editing) place($editor, editing.r, editing.c, editing.r, editing.c, true);
    $grid.dataset.rendered = String(cf.childNodes.length);
  }
  function place(e, r0, c0, r1, c1, editor = false) {
    const sl = $grid.scrollLeft, st = $grid.scrollTop;
    e.style.left = offs[c0] - sl + 'px'; e.style.top = r0 * RH - st + 'px';
    e.style.width = offs[c1 + 1] - offs[c0] + (editor ? 0 : 0) + 'px'; e.style.height = (r1 - r0 + 1) * RH + 'px';
  }
  const redraw = () => {
    if (frame) return;
    frame = 1;
    const run = () => { if (!frame) return; frame = 0; if (alive) guard(render)(); };
    requestAnimationFrame(run);
    setTimeout(run, 50); // rAF is paused in hidden tabs
  };

  function updateBar() {
    if (!tab) return;
    $name.textContent = colName(focus.c) + (focus.r + 1);
    const v = cell(focus.r, focus.c);
    if (!editing) $bar.value = v.i;
    document.getElementById('btn-bold')?.classList.toggle('on', /\bb\b/.test(v.f));
    document.getElementById('btn-italic')?.classList.toggle('on', /\bi\b/.test(v.f));
    const code = (v.f.match(/\bf:(\w+)/) || [])[1] || '';
    fmtSelect.value = code;
    const [cu, cr] = JSON.parse(E().sheetUndoState(id));
    document.getElementById('btn-undo').disabled = !cu;
    document.getElementById('btn-redo').disabled = !cr;
  }

  // ---- selection and movement ----
  function reveal(r, c) {
    const bw = $grid.clientWidth - HW, bh = $grid.clientHeight - HH;
    const top = r * RH, left = offs[c], right = offs[c + 1];
    if (top < $grid.scrollTop) $grid.scrollTop = top;
    else if (top + RH > $grid.scrollTop + bh) $grid.scrollTop = top + RH - bh;
    if (left < $grid.scrollLeft) $grid.scrollLeft = left;
    else if (right > $grid.scrollLeft + bw) $grid.scrollLeft = right - bw;
  }
  function select(r, c, extend = false) {
    if (r >= size.rows && r < 100000) { E().sheetEnsureSize(id, tab, Math.min(100000, size.rows + MORE), size.cols); loadSize(); scheduleSync(); }
    r = clampR(r); c = clampC(c);
    focus = { r, c };
    if (!extend) anchor = { r, c };
    reveal(r, c);
    render(); updateBar();
  }
  function jump(r, c, dr, dc, extend) {
    // like Ctrl+arrow: to the edge of a block of filled cells, or to the next filled cell
    const filled = (rr, cc) => cell(rr, cc).i !== '';
    const inb = (rr, cc) => rr >= 0 && rr < size.rows && cc >= 0 && cc < size.cols;
    if (!inb(r + dr, c + dc)) return select(r, c, extend);
    let rr = r + dr, cc = c + dc;
    if (filled(r, c) && filled(rr, cc)) {
      while (inb(rr + dr, cc + dc) && filled(rr + dr, cc + dc)) { rr += dr; cc += dc; }
    } else {
      while (!filled(rr, cc) && inb(rr + dr, cc + dc)) { rr += dr; cc += dc; }
    }
    select(rr, cc, extend);
  }

  // ---- editing ----
  function beginEdit(initial, focusBar = false) {
    if (editing) return;
    const v = cell(focus.r, focus.c);
    editing = { r: focus.r, c: focus.c, orig: v.i };
    $editor.value = initial ?? v.i;
    $bar.value = $editor.value;
    $editor.style.display = 'block';
    place($editor, editing.r, editing.c, editing.r, editing.c, true);
    if (!focusBar) { $editor.focus(); const n = $editor.value.length; $editor.setSelectionRange(n, n); }
  }
  function endEdit() {
    editing = null;
    $editor.style.display = 'none';
  }
  function commit() {
    if (!editing) return;
    const { r, c, orig } = editing;
    const text = $editor.value;
    endEdit();
    if (text !== orig) { E().sheetSet(id, tab, r, c, text); changed(); } else updateBar();
    $grid.focus();
  }
  function cancel() {
    if (!editing) return;
    endEdit(); updateBar(); $grid.focus();
  }
  function editKey(e) {
    if (e.key === 'Enter') { e.preventDefault(); const dr = e.shiftKey ? -1 : 1; guard(() => { commit(); select(focus.r + dr, focus.c); })(); }
    else if (e.key === 'Tab') { e.preventDefault(); const dc = e.shiftKey ? -1 : 1; guard(() => { commit(); select(focus.r, focus.c + dc); })(); }
    else if (e.key === 'Escape') { e.preventDefault(); guard(cancel)(); }
    else if (e.key === 'ArrowDown' || e.key === 'ArrowUp') { e.preventDefault(); const dr = e.key === 'ArrowDown' ? 1 : -1; guard(() => { commit(); select(focus.r + dr, focus.c); })(); }
  }
  $editor.onkeydown = editKey;
  $editor.oninput = () => { $bar.value = $editor.value; };
  $editor.onblur = (e) => { if (editing && e.relatedTarget !== $bar) guard(commit)(); };
  $bar.onkeydown = editKey;
  $bar.onfocus = () => guard(() => { if (!editing) beginEdit($bar.value, true); })();
  $bar.oninput = () => { if (editing) $editor.value = $bar.value; };
  $bar.onblur = (e) => { if (editing && e.relatedTarget !== $editor) guard(commit)(); };

  // ---- commands ----
  function applyFormat(op) {
    const s = sel();
    E().sheetFormat(id, tab, s.r0, s.c0, s.r1, s.c1, op);
    changed();
  }
  function undoRedo(undo) {
    if (editing) cancel();
    if (undo ? E().sheetUndo(id) : E().sheetRedo(id)) changed();
  }
  function insertLines(axis, after) {
    if (editing) commit();
    const s = sel();
    const n = axis === 'row' ? s.r1 - s.r0 + 1 : s.c1 - s.c0 + 1;
    const at = axis === 'row' ? (after ? s.r1 + 1 : s.r0) : (after ? s.c1 + 1 : s.c0);
    E().sheetInsert(id, tab, axis, at, n);
    if (after) { if (axis === 'row') { anchor = { r: s.r1 + 1, c: anchor.c }; focus = { r: s.r1 + n, c: focus.c }; } else { anchor = { r: anchor.r, c: s.c1 + 1 }; focus = { r: focus.r, c: s.c1 + n }; } }
    changed();
  }
  function deleteLines(axis) {
    if (editing) commit();
    const s = sel();
    const [at, n] = axis === 'row' ? [s.r0, s.r1 - s.r0 + 1] : [s.c0, s.c1 - s.c0 + 1];
    E().sheetDelete(id, tab, axis, at, n);
    focus = anchor = axis === 'row' ? { r: clampR(at), c: s.c0 } : { r: s.r0, c: clampC(at) };
    changed();
  }
  function clearSel() {
    const s = sel();
    E().sheetClear(id, tab, s.r0, s.c0, s.r1, s.c1);
    changed();
  }
  function fill(down) {
    const s = sel();
    if (down ? s.r1 === s.r0 : s.c1 === s.c0) return;
    E().sheetFill(id, tab, s.r0, s.c0, s.r1, s.c1, down);
    changed();
  }
  function selectAll() { anchor = { r: 0, c: 0 }; focus = { r: size.rows - 1, c: size.cols - 1 }; render(); updateBar(); }

  function download(name, data, type) {
    const url = URL.createObjectURL(new Blob([data], { type }));
    const a = h('a', { href: url, download: name });
    document.body.append(a); a.click(); a.remove();
    setTimeout(() => URL.revokeObjectURL(url), 30000);
  }
  function exportCsv() {
    const t = tabs.find((x) => x.id === tab);
    download(`${ctx.name} - ${t ? t.name : 'sheet'}.csv`.replace(/[\\/:*?"<>|]/g, '_'), E().sheetExportCsv(id, tab), 'text/csv');
    say('Exported CSV.');
  }
  function exportXlsx() {
    download(`${ctx.name}.xlsx`.replace(/[\\/:*?"<>|]/g, '_'), E().sheetExportXlsx(id), 'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet');
    say('Exported xlsx (values and formulas; formats are not included).');
  }
  // An xlsx is a zip. A small file can inflate to gigabytes and take the tab down (and unsynced edits
  // with it). This is only a cheap first pass; the real check is in Rust (core `check_xlsx_zip`), which
  // reads the directory with the same zip parser that does the import, so the two cannot disagree.
  function checkZip(bytes) {
    const v = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    const bad = (m) => { throw new Error(`This file cannot be imported: ${m}.`); };
    let eocd = -1;
    for (let i = bytes.length - 22; i >= Math.max(0, bytes.length - 22 - 65535); i--) if (v.getUint32(i, true) === 0x06054b50) { eocd = i; break; }
    if (eocd < 0) bad('it is not a valid xlsx (zip) file');
    const count = v.getUint16(eocd + 10, true), cdSize = v.getUint32(eocd + 12, true), cdOff = v.getUint32(eocd + 16, true);
    if (count === 0xffff || cdSize === 0xffffffff || cdOff === 0xffffffff) bad('zip64 files are not supported');
    if (count > MAX_ZIP_ENTRIES) bad(`it has ${count} parts (the limit is ${MAX_ZIP_ENTRIES})`);
    if (cdOff + cdSize > eocd) bad('its directory is damaged');
    let total = 0, p = cdOff;
    for (let n = 0; n < count; n++) {
      if (p + 46 > eocd || v.getUint32(p, true) !== 0x02014b50) bad('its directory is damaged');
      const size = v.getUint32(p + 24, true);
      if (size === 0xffffffff) bad('zip64 files are not supported');
      total += size;
      if (total > MAX_ZIP_BYTES) bad(`it would expand to more than ${MAX_ZIP_BYTES / 1e6} MB`);
      p += 46 + v.getUint16(p + 28, true) + v.getUint16(p + 30, true) + v.getUint16(p + 32, true);
    }
  }
  async function importXlsx(file) {
    if (!file) return;
    if (file.size > 20 * 1024 * 1024) throw new Error('That file is larger than 20 MB.');
    say(`Importing ${file.name}...`);
    const bytes = new Uint8Array(await file.arrayBuffer());
    checkZip(bytes);
    const ids = JSON.parse(E().sheetImportXlsx(id, file.name.replace(/\.[^.]*$/, '').slice(0, 31) || 'Imported', bytes));
    if (ids.length) tab = ids[0];
    anchor = focus = { r: 0, c: 0 };
    xlsxInput.value = '';
    changed();
    say(`Imported ${ids.length} sheet(s) from ${file.name}.`);
  }
  async function importCsv(file) {
    if (!file) return;
    if (file.size > 20 * 1024 * 1024) throw new Error('That file is larger than 20 MB.');
    say(`Importing ${file.name}...`);
    const text = await file.text();
    // delimiters plus line breaks: an upper bound of the cell count, cheap to compute
    let cells = 1;
    for (let i = 0; i < text.length; i++) { const ch = text.charCodeAt(i); if (ch === 44 || ch === 10) cells++; }
    if (cells > MAX_CSV_CELLS) throw new Error(`That CSV has about ${cells.toLocaleString()} cells; the limit is ${MAX_CSV_CELLS.toLocaleString()}.`);
    const name = file.name.replace(/\.[^.]*$/, '').slice(0, 31) || 'Imported';
    tab = E().sheetImportCsv(id, name, text);
    anchor = focus = { r: 0, c: 0 };
    csvInput.value = '';
    changed();
    say(`Imported ${file.name} into a new tab.`);
  }

  // ---- context menus (one component, menu.js) ----
  const mod = /Mac|iPhone|iPad/.test(navigator.platform) ? '⌘' : 'Ctrl+';
  const plural = (n, w) => (n === 1 ? `1 ${w}` : `${n} ${w}s`);
  async function copySel(cut) {
    const s = sel();
    const text = E().sheetCopy(id, tab, s.r0, s.c0, s.r1, s.c1);
    try { await navigator.clipboard.writeText(text); } catch { say(`The browser blocked the clipboard here: press ${mod}${cut ? 'X' : 'C'} instead.`, true); return; }
    lastCopy = { text, r: s.r0, c: s.c0 };
    if (cut) clearSel();
    say(cut ? 'Cut.' : 'Copied.');
  }
  async function pasteMenu() {
    let text = '';
    try { text = await navigator.clipboard.readText(); } catch { say(`The browser blocks reading the clipboard from a menu: press ${mod}V to paste.`, true); return; }
    doPaste(text);
  }
  function fitCols() {
    const s = sel(), g = document.createElement('canvas').getContext('2d');
    g.font = '600 14.4px system-ui, sans-serif';
    for (let c = s.c0; c <= s.c1; c++) {
      let w = 40;
      for (const line of JSON.parse(E().sheetView(id, tab, 0, Math.min(size.rows, 2000), c, c + 1))) if (line[0] && line[0].d) w = Math.max(w, g.measureText(line[0].d).width + 16);
      E().sheetColWidth(id, tab, c, Math.min(800, Math.ceil(w)));
    }
    changed();
  }
  const editItems = () => [
    { id: 'mi-cut', label: 'Cut', icon: 'cut', hint: mod + 'X', run: () => copySel(true) },
    { id: 'mi-copy', label: 'Copy', icon: 'copy', hint: mod + 'C', run: () => copySel(false) },
    { id: 'mi-paste', label: 'Paste', icon: 'paste', hint: mod + 'V', run: pasteMenu }];
  const clearItem = () => ({ id: 'mi-clear', label: 'Clear contents', icon: 'clear', hint: 'Del', run: clearSel });
  const styleItems = () => {
    const f = cell(focus.r, focus.c).f, code = (f.match(/\bf:(\w+)/) || [])[1] || '';
    return [
      { id: 'mi-bold', label: 'Bold', icon: 'bold', hint: mod + 'B', run: () => applyFormat('toggle:b') },
      { id: 'mi-italic', label: 'Italic', icon: 'italic', hint: mod + 'I', run: () => applyFormat('toggle:i') },
      { id: 'mi-format', label: 'Number format', icon: 'sheet', sub: FORMATS.map(([v, l]) => ({ label: (v === code ? '✓ ' : '') + l, run: () => applyFormat('num:' + v) })) }];
  };
  const lineItems = (axis, which = 'both') => {
    const s = sel(), n = axis === 'row' ? s.r1 - s.r0 + 1 : s.c1 - s.c0 + 1, w = plural(n, axis === 'row' ? 'row' : 'column');
    const [before, after] = axis === 'row' ? ['above', 'below'] : ['left', 'right'];
    const [ib, ia] = axis === 'row' ? ['row-above', 'row-below'] : ['col-left', 'col-right'];
    return [
      { id: 'mi-' + ib, label: `Insert ${w} ${before}`, icon: 'plus', run: () => insertLines(axis, false) },
      { id: 'mi-' + ia, label: `Insert ${w} ${after}`, icon: 'plus', run: () => insertLines(axis, true) },
      { id: `mi-${axis}-del`, label: `Delete ${w}`, icon: 'trash', danger: true, run: () => deleteLines(axis) }];
  };
  const fillItems = () => { const s = sel(); return [
    { id: 'mi-filldown', label: 'Fill down', hint: mod + 'D', disabled: s.r1 === s.r0, run: () => fill(true) },
    { id: 'mi-fillright', label: 'Fill right', hint: mod + 'R', disabled: s.c1 === s.c0, run: () => fill(false) }]; };
  const cellMenu = () => [...editItems(), clearItem(), '-', ...styleItems(), '-', ...lineItems('row'), ...lineItems('col'), '-', ...fillItems()];
  const rowMenu = () => [...editItems(), clearItem(), '-', ...styleItems(), '-', ...lineItems('row')];
  const colMenu = () => [...editItems(), clearItem(), '-', ...styleItems(), '-', ...lineItems('col'), { id: 'mi-fit', label: 'Fit width to data', icon: 'sheet', run: fitCols }];
  const addTab = () => { const t = E().sheetAddTab(id, `Sheet${tabs.length + 1}`); tab = t; anchor = focus = { r: 0, c: 0 }; changed(); };
  const tabMenu = (t) => [
    ...(t ? [{ id: 'mi-tab-rename', label: 'Rename', icon: 'edit', hint: 'Double-click', run: () => { const b = $tabs.querySelector(`.tab[data-tab="${CSS.escape(t.id)}"]`); if (b) renameTab(t, b); } }] : []),
    { id: 'mi-tab-add', label: 'Add tab', icon: 'plus', run: addTab },
    ...(t ? [{ id: 'mi-tab-del', label: 'Delete tab', icon: 'trash', danger: true, disabled: tabs.length < 2, run: () => { if (confirm(`Delete tab ${t.name}?`)) { E().sheetDeleteTab(id, t.id); changed(); } } }] : [])];
  const fileItems = () => [
    { id: 'mi-csv-import', label: 'Import CSV as a new tab', icon: 'upload', run: () => csvInput.click() },
    { id: 'btn-csv-export', label: 'Export this tab as CSV', icon: 'download', run: exportCsv },
    ...(E().hasXlsx() ? ['-',
      { id: 'mi-xlsx-import', label: 'Import xlsx', icon: 'upload', run: () => xlsxInput.click() },
      { id: 'btn-xlsx-export', label: 'Export all tabs as xlsx', icon: 'download', run: exportXlsx }] : []),
    '-', { id: 'btn-rows-more', label: `Add ${MORE} rows`, icon: 'plus', run: () => { E().sheetEnsureSize(id, tab, size.rows + MORE, size.cols); changed(); } }];

  // right-click or long-press: make the thing under the pointer the selection first (as spreadsheets do)
  const menuFor = guard((ev) => {
    const t = ev.target, within = (r, c) => { const s = sel(); return r >= s.r0 && r <= s.r1 && c >= s.c0 && c <= s.c1; };
    const rh = t.closest && t.closest('.rh'), ch = t.closest && t.closest('.ch');
    if (rh) { const r = Number(rh.dataset.row), s = sel(); if (!(s.c0 === 0 && s.c1 === size.cols - 1 && r >= s.r0 && r <= s.r1)) { anchor = { r, c: 0 }; focus = { r, c: size.cols - 1 }; render(); updateBar(); } return rowMenu(); }
    if (ch) { const c = Number(ch.dataset.col), s = sel(); if (!(s.r0 === 0 && s.r1 === size.rows - 1 && c >= s.c0 && c <= s.c1)) { anchor = { r: 0, c }; focus = { r: size.rows - 1, c }; render(); updateBar(); } return colMenu(); }
    if (t === $editor || !$body.contains(t)) return null;
    if (editing) commit();
    const p = cellAt(ev);
    if (!within(p.r, p.c)) select(p.r, p.c);
    return cellMenu();
  });
  onContext($vp, (ev) => menuFor(ev) || null);
  onContext($tabs, (ev) => {
    const b = ev.target.closest && ev.target.closest('.tab'), t = b && tabs.find((x) => x.id === b.dataset.tab);
    if (t && t.id !== tab) { tab = t.id; anchor = focus = { r: 0, c: 0 }; changed({ sync: false }); }
    return tabMenu(t);
  });

  // ---- mouse ----
  function cellAt(ev) {
    const rect = $body.getBoundingClientRect();
    const x = ev.clientX - rect.left + $grid.scrollLeft, y = ev.clientY - rect.top + $grid.scrollTop;
    return { r: clampR(Math.floor(y / RH)), c: colAt(Math.max(0, x)) };
  }
  let dragging = false;
  $body.addEventListener('mousedown', guard((ev) => {
    if (ev.target === $editor) return;
    if (ev.button !== 0) return;
    ev.preventDefault();
    if (editing) commit();
    const p = cellAt(ev);
    select(p.r, p.c, ev.shiftKey);
    $grid.focus();
    dragging = true;
  }));
  $body.addEventListener('dblclick', guard((ev) => { if (ev.target !== $editor) beginEdit(null); }));
  const onMove = guard((ev) => { if (dragging) { const p = cellAt(ev); if (p.r !== focus.r || p.c !== focus.c) select(p.r, p.c, true); } });
  const onUp = () => { dragging = false; };
  document.addEventListener('mousemove', onMove);
  document.addEventListener('mouseup', onUp);
  $rowhead.addEventListener('mousedown', guard((ev) => {
    const t = ev.target.closest('.rh'); if (!t || ev.button) return;
    ev.preventDefault(); if (editing) commit();
    const r = Number(t.dataset.row);
    anchor = ev.shiftKey ? anchor : { r, c: 0 }; focus = { r, c: size.cols - 1 }; if (!ev.shiftKey) anchor = { r, c: 0 };
    $grid.focus(); render(); updateBar();
  }));
  $colhead.addEventListener('mousedown', guard((ev) => {
    const t = ev.target.closest('.ch'); if (!t || ev.button) return;
    ev.preventDefault(); if (editing) commit();
    const c = Number(t.dataset.col);
    const rect = t.getBoundingClientRect();
    if (rect.right - ev.clientX <= 5) { startResize(c, ev.clientX); return; }
    if (!ev.shiftKey) anchor = { r: 0, c };
    focus = { r: size.rows - 1, c };
    $grid.focus(); render(); updateBar();
  }));
  $colhead.addEventListener('mousemove', (ev) => {
    const t = ev.target.closest('.ch');
    $colhead.style.cursor = t && t.getBoundingClientRect().right - ev.clientX <= 5 ? 'col-resize' : '';
  });
  function startResize(c, startX) {
    const w0 = size.widths[c];
    const move = (ev) => { size.widths[c] = Math.max(24, Math.min(800, w0 + ev.clientX - startX)); offs = [0]; for (let i = 0; i < size.cols; i++) offs.push(offs[i] + size.widths[i]); render(); };
    const up = guard(() => {
      document.removeEventListener('mousemove', move); document.removeEventListener('mouseup', up);
      E().sheetColWidth(id, tab, c, size.widths[c]);
      changed();
    });
    document.addEventListener('mousemove', move); document.addEventListener('mouseup', up);
  }
  $grid.addEventListener('scroll', redraw);
  const onResize = () => redraw();
  window.addEventListener('resize', onResize);

  // ---- keyboard ----
  $grid.addEventListener('keydown', guard((e) => {
    if (e.target !== $grid) return;
    if (isMenuKey(e)) { e.preventDefault(); const r = $active.getBoundingClientRect(); openMenu(Math.max(r.left, 8) + 8, Math.max(r.bottom, 40), cellMenu(), { returnTo: $grid }); return; }
    const mod = e.ctrlKey || e.metaKey;
    const page = Math.max(1, Math.floor(($grid.clientHeight - HH) / RH) - 1);
    const arrows = { ArrowUp: [-1, 0], ArrowDown: [1, 0], ArrowLeft: [0, -1], ArrowRight: [0, 1] };
    if (arrows[e.key]) {
      e.preventDefault();
      const [dr, dc] = arrows[e.key];
      if (mod) jump(focus.r, focus.c, dr, dc, e.shiftKey); else select(focus.r + dr, focus.c + dc, e.shiftKey);
    } else if (e.key === 'Tab') { e.preventDefault(); select(focus.r, focus.c + (e.shiftKey ? -1 : 1)); }
    else if (e.key === 'Enter') { e.preventDefault(); if (e.shiftKey) select(focus.r - 1, focus.c); else beginEdit(null); }
    else if (e.key === 'F2') { e.preventDefault(); beginEdit(null); }
    else if (e.key === 'Delete' || e.key === 'Backspace') { e.preventDefault(); clearSel(); }
    else if (e.key === 'Escape') { lastCopy = null; }
    else if (e.key === 'PageDown') { e.preventDefault(); select(focus.r + page, focus.c, e.shiftKey); }
    else if (e.key === 'PageUp') { e.preventDefault(); select(focus.r - page, focus.c, e.shiftKey); }
    else if (e.key === 'Home') { e.preventDefault(); select(mod ? 0 : focus.r, 0, e.shiftKey); }
    else if (e.key === 'End') { e.preventDefault(); select(mod ? size.rows - 1 : focus.r, size.cols - 1, e.shiftKey); }
    else if (mod && e.key.toLowerCase() === 'a') { e.preventDefault(); selectAll(); }
    else if (mod && e.key.toLowerCase() === 'z') { e.preventDefault(); undoRedo(!e.shiftKey); }
    else if (mod && e.key.toLowerCase() === 'y') { e.preventDefault(); undoRedo(false); }
    else if (mod && e.key.toLowerCase() === 'b') { e.preventDefault(); applyFormat('toggle:b'); }
    else if (mod && e.key.toLowerCase() === 'i') { e.preventDefault(); applyFormat('toggle:i'); }
    else if (mod && e.key.toLowerCase() === 'd') { e.preventDefault(); fill(true); }
    else if (mod && e.key.toLowerCase() === 'r') { e.preventDefault(); fill(false); }
    else if (!mod && !e.altKey && e.key.length === 1) { e.preventDefault(); beginEdit(e.key); }
  }));

  // ---- clipboard (TSV) ----
  const mine = () => alive && root.isConnected && (document.activeElement === $grid);
  const onCopy = guard((e, cut = false) => {
    if (!mine()) return;
    const s = sel();
    const text = E().sheetCopy(id, tab, s.r0, s.c0, s.r1, s.c1);
    e.clipboardData.setData('text/plain', text);
    e.preventDefault();
    lastCopy = { text, r: s.r0, c: s.c0 };
    if (cut) clearSel();
  });
  const onCut = (e) => onCopy(e, true);
  const onPaste = guard((e) => {
    if (!mine()) return;
    const text = e.clipboardData.getData('text/plain');
    if (!text) return;
    e.preventDefault();
    doPaste(text);
  });
  function doPaste(text) {
    if (!text) return;
    const s = sel();
    const from = lastCopy && lastCopy.text === text ? lastCopy : { r: -1, c: -1 };
    const res = JSON.parse(E().sheetPaste(id, tab, s.r0, s.c0, text.replace(/\n$/, ''), from.r, from.c));
    anchor = { r: s.r0, c: s.c0 };
    focus = { r: s.r0 + Math.max(0, res.rows - 1), c: s.c0 + Math.max(0, res.cols - 1) };
    changed();
  }
  document.addEventListener('copy', onCopy);
  document.addEventListener('cut', onCut);
  document.addEventListener('paste', onPaste);

  function destroy() {
    alive = false;
    frame = 0;
    clearTimeout(syncTimer);
    document.removeEventListener('mousemove', onMove);
    document.removeEventListener('mouseup', onUp);
    document.removeEventListener('copy', onCopy);
    document.removeEventListener('cut', onCut);
    document.removeEventListener('paste', onPaste);
    window.removeEventListener('resize', onResize);
    ctx.sync().catch(() => {});
  }

  // ---- start ----
  document.body.classList.add('wide');
  ctx.mount(root);
  guard(() => { loadTabs(); loadSize(); renderAll(); $grid.focus(); })();
  return {
    destroy,
    /** called after every sync: redraw if another device changed this sheet */
    refresh: guard(() => { if (E().sheetChanged(id)) { loadTabs(); loadSize(); renderAll(); } }),
  };
}
