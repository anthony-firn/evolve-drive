// Evolve Grid: the spreadsheet screen. The grid is drawn here (virtualised: only the cells on screen exist
// in the page); all data, formulas and sync live in the WASM core. Cell text is only ever set with textContent.

import { icon, borderIcon, openMenu, openMenuAt, onContext, isMenuKey, openPanel, closePanel, openPalette, isColor } from './menu.js';

const RH = 24; // standard row height
const HW = 52; // row header width
const HH = 24; // column header height
const MORE = 1000; // rows added at a time
const MAX_ZIP_BYTES = 100e6; // xlsx import: total uncompressed size, from the zip directory
const MAX_ZIP_ENTRIES = 500;
const MAX_CSV_CELLS = 2e6;
const FORMATS = [['', 'Automatic'], ['num', 'Number 1,234.50'], ['int', 'Integer 1,235'], ['pct', 'Percent 12.50%'], ['cur', 'Currency $1,234.50'], ['acc', 'Accounting $ 1,234.50'],
  ['sci', 'Scientific 1.23E+3'], ['date', 'Date 2023-03-15'], ['time', 'Time 12:00:00'], ['dt', 'Date time'], ['dur', 'Duration 24:00:00'], ['txt', 'Plain text']];
const FONT_SIZES = [6, 7, 8, 9, 10, 11, 12, 14, 18, 24, 36];
const DEFAULT_FS = 11;
// border styles: line width in pixels and the CSS line style (a "double" line needs 3 pixels to show as two)
const BORDER_STYLES = [['thin', 'Thin', 1, 'solid'], ['medium', 'Medium', 2, 'solid'], ['thick', 'Thick', 3, 'solid'], ['dashed', 'Dashed', 1, 'dashed'], ['dotted', 'Dotted', 1, 'dotted'], ['double', 'Double', 3, 'double']];
const BORDER_PLACES = [['all', 'All borders'], ['inner', 'Inner borders'], ['horizontal', 'Horizontal borders'], ['vertical', 'Vertical borders'],
  ['outer', 'Outer borders'], ['left', 'Left border'], ['top', 'Top border'], ['right', 'Right border'], ['bottom', 'Bottom border'], ['clear', 'Clear borders']];

// What comes from the document is checked again before it is applied: colours exactly #rrggbb, sizes and styles from a list.
const okSize = (n) => Number.isInteger(n) && n >= 6 && n <= 96;
function parseBorder(v) {
  if (typeof v !== 'string') return null;
  const [st, c] = v.split(':');
  const def = BORDER_STYLES.find((b) => b[0] === st);
  return def && isColor(c) ? { w: def[2], css: def[3], c } : null;
}
/** Index i of the last entry of the ascending offsets `arr` (length n + 1) that is at most x. */
function idxAt(arr, x) {
  let lo = 0, hi = arr.length - 2;
  while (lo < hi) { const m = (lo + hi + 1) >> 1; if (arr[m] <= x) lo = m; else hi = m - 1; }
  return Math.max(0, lo);
}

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
  let size = { rows: 0, cols: 0, widths: [], rh: [], hr: [], hc: [], mg: [], fr: 0, fc: 0, gl: true };
  let offs = [0], roff = [0]; // left edge of every column and top edge of every row, in sheet pixels (hidden ones are 0 wide)
  let hidR = new Set(), hidC = new Set();
  let FW = 0, FH = 0; // width of the frozen columns and height of the frozen rows
  let anchor = { r: 0, c: 0 }, focus = { r: 0, c: 0 };
  let editing = null; // { r, c, orig }
  let lastCopy = null; // { text, r, c } of the last copy made here
  let syncTimer = null, frame = 0, alive = true;
  let bdStyle = 'thin', bdColor = matchMedia('(prefers-color-scheme: dark)').matches ? '#cccccc' : '#000000'; // what the Borders panel applies
  let textColor = '#000000', fillColor = '#ffff00'; // last colours picked, shown under the toolbar icons
  let painting = null; // { json, sticky } while the paint format brush is armed

  const guard = (fn) => (...a) => { try { return fn(...a); } catch (e) { say(String(e && e.message ? e.message : e), true); console.error(e); } };

  // ---- page ----
  const btn = (idv, ic, title, fn) => h('button', { id: idv, type: 'button', title, 'aria-label': title, class: 'tb', onclick: guard(fn) }, icon(ic));
  const dd = (idv, ic, title, fn) => h('button', { id: idv, type: 'button', title, 'aria-label': title, 'aria-haspopup': 'menu', class: 'tb dd', onclick: guard((ev) => fn(ev.currentTarget)) }, icon(ic), icon('down', 'ico chev'));
  const sep = () => h('span', { class: 'sep' });
  const grp = (...kids) => h('span', { class: 'tgroup' }, ...kids);
  const fmtSelect = h('select', { id: 'fmt-select', title: 'Number format', 'aria-label': 'Number format', onchange: guard((ev) => { applyFormat('num:' + ev.target.value); $grid.focus(); }) },
    FORMATS.map(([v, l]) => h('option', { value: v }, l)));
  const fsSelect = h('select', { id: 'fs-select', title: 'Font size', 'aria-label': 'Font size', class: 'fs', onchange: guard((ev) => { applyFormat('set:fs:' + ev.target.value); $grid.focus(); }) },
    FONT_SIZES.map((n) => h('option', { value: String(n) }, String(n))));
  const colorBtn = (idv, ic, title, get, fn) => {
    const bar = h('span', { class: 'cbar' });
    bar.style.background = get();
    const b = h('button', { id: idv, type: 'button', title, 'aria-label': title, 'aria-haspopup': 'dialog', class: 'tb colorbtn', onclick: guard(() => fn(b, bar)) }, icon(ic), bar);
    return b;
  };
  const csvInput = h('input', { type: 'file', id: 'csv-input', accept: '.csv,text/csv,text/plain', hidden: true, onchange: (ev) => importCsv(ev.target.files[0]).catch((e) => say(String(e.message || e), true)) });
  const xlsxInput = h('input', { type: 'file', id: 'xlsx-input', accept: '.xlsx,application/vnd.openxmlformats-officedocument.spreadsheetml.sheet', hidden: true, onchange: (ev) => importXlsx(ev.target.files[0]).catch((e) => say(String(e.message || e), true)) });
  const $name = h('span', { id: 'cellname', class: 'cellname' }, 'A1');
  const $bar = h('input', { id: 'formula', type: 'text', autocomplete: 'off', spellcheck: 'false', 'aria-label': 'Formula bar' });
  const $editor = h('input', { id: 'editor', type: 'text', class: 'editor', autocomplete: 'off', spellcheck: 'false', 'aria-label': 'Cell editor' });
  const $chF = h('div', { class: 'hzone' }), $chS = h('div', { class: 'hzone' });
  const $rhF = h('div', { class: 'hzone' }), $rhS = h('div', { class: 'hzone' });
  const $colhead = h('div', { class: 'colhead' }, $chS, $chF);
  const $rowhead = h('div', { class: 'rowhead' }, $rhS, $rhF);
  const $cells = h('div', { class: 'cells' });
  const $selrect = h('div', { class: 'selrect' });
  const $active = h('div', { class: 'cursor' });
  const $fzv = h('div', { class: 'fzline v' }), $fzh = h('div', { class: 'fzline h' });
  const $body = h('div', { class: 'gbody' }, $cells, $selrect, $active, $fzv, $fzh, $editor);
  const $corner = h('div', { class: 'corner' });
  const $vp = h('div', { id: 'vp', class: 'vp' }, $body, $colhead, $rowhead, $corner);
  const $spacer = h('div', { class: 'spacer' });
  const $grid = h('div', { id: 'grid', class: 'grid', tabindex: '0', role: 'grid', 'aria-label': 'Spreadsheet' }, $vp, $spacer);
  const $tabs = h('div', { id: 'tabs', class: 'tabsbar' });
  const $wait = h('p', { id: 'sheet-wait', class: 'muted' }, 'Waiting for this spreadsheet to sync...');
  const B = {};
  B.bold = btn('btn-bold', 'bold', 'Bold (Ctrl+B)', () => applyFormat('toggle:b'));
  B.italic = btn('btn-italic', 'italic', 'Italic (Ctrl+I)', () => applyFormat('toggle:i'));
  B.underline = btn('btn-underline', 'underline', 'Underline (Ctrl+U)', () => applyFormat('toggle:u'));
  B.strike = btn('btn-strike', 'strike', 'Strikethrough (Ctrl+Shift+X)', () => applyFormat('toggle:s'));
  B.paint = btn('btn-paint', 'paint', 'Paint format (double-click to keep painting)', () => (painting ? endPaint() : startPaint(false)));
  B.paint.ondblclick = guard(() => startPaint(true));

  const root = h('section', { id: 'sheet-root', class: 'sheet' },
    h('div', { class: 'gbar' },
      h('button', { id: 'btn-back', type: 'button', class: 'backbtn', title: 'Back to the drive', onclick: () => { destroy(); ctx.back(); } }, icon('back'), 'Drive'),
      h('strong', { class: 'brand' }, 'Evolve Grid'),
      h('span', { id: 'sheet-title', class: 'sheet-title' }, ctx.name),
      h('span', { class: 'muted hint' }, 'Synced automatically')),
    h('div', { class: 'toolbar', role: 'toolbar', 'aria-label': 'Formatting' },
      grp(btn('btn-undo', 'undo', 'Undo (Ctrl+Z)', () => undoRedo(true)),
        btn('btn-redo', 'redo', 'Redo (Ctrl+Y)', () => undoRedo(false)),
        B.paint),
      sep(),
      grp(fmtSelect,
        btn('btn-dec', 'decless', 'Decrease decimal places', () => decimals(-1)),
        btn('btn-inc', 'decmore', 'Increase decimal places', () => decimals(1))),
      sep(),
      grp(fsSelect),
      sep(),
      grp(B.bold, B.italic, B.underline, B.strike,
        colorBtn('btn-textcolor', 'textcolor', 'Text colour', () => textColor, (b, bar) => pickColor(b, 'fc', 'Text colour', 'Automatic', (c) => { if (c) { textColor = c; bar.style.background = c; } }))),
      sep(),
      grp(colorBtn('btn-fillcolor', 'fillcolor', 'Fill colour', () => fillColor, (b, bar) => pickColor(b, 'bg', 'Fill colour', 'No fill', (c) => { if (c) { fillColor = c; bar.style.background = c; } })),
        btn('btn-borders', 'borders', 'Borders', () => bordersPanel(document.getElementById('btn-borders'))),
        dd('btn-merge', 'merge', 'Merge cells', (b) => openMenuAt(b, mergeItems(), 'below'))),
      sep(),
      grp(dd('btn-halign', 'alignleft', 'Horizontal align', (b) => openMenuAt(b, hAlignItems(), 'below')),
        dd('btn-valign', 'valignbottom', 'Vertical align', (b) => openMenuAt(b, vAlignItems(), 'below')),
        dd('btn-wrap', 'wrap', 'Text wrapping', (b) => openMenuAt(b, wrapItems(), 'below'))),
      h('span', { class: 'grow' }),
      csvInput, xlsxInput,
      h('button', { id: 'btn-format', type: 'button', class: 'tb txt', title: 'Format', 'aria-haspopup': 'menu', onclick: (ev) => openMenuAt(ev.currentTarget, formatItems(), 'below') }, 'Format'),
      h('button', { id: 'btn-view', type: 'button', class: 'tb txt', title: 'View', 'aria-haspopup': 'menu', onclick: (ev) => openMenuAt(ev.currentTarget, viewItems(), 'below') }, 'View'),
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
    hidR = new Set(size.hr); hidC = new Set(size.hc);
    relayout();
  }
  const rowH = (r) => roff[r + 1] - roff[r];
  const mergeOf = (r, c) => size.mg.find((m) => r >= m[0] && r <= m[2] && c >= m[1] && c <= m[3]) || null;
  const sel = () => {
    let r0 = Math.min(anchor.r, focus.r), r1 = Math.max(anchor.r, focus.r), c0 = Math.min(anchor.c, focus.c), c1 = Math.max(anchor.c, focus.c);
    // a selection takes in whole merged areas
    for (let again = size.mg.length > 0; again;) {
      again = false;
      for (const m of size.mg) {
        if (m[0] <= r1 && m[2] >= r0 && m[1] <= c1 && m[3] >= c0 && (m[0] < r0 || m[2] > r1 || m[1] < c0 || m[3] > c1)) { r0 = Math.min(r0, m[0]); r1 = Math.max(r1, m[2]); c0 = Math.min(c0, m[1]); c1 = Math.max(c1, m[3]); again = true; }
      }
    }
    return { r0, r1, c0, c1 };
  };
  const EMPTY = { d: '', i: '', f: '', k: ' ' };
  const cell = (r, c) => JSON.parse(E().sheetView(id, tab, r, r + 1, c, c + 1))[0]?.[0] || EMPTY;
  const clampR = (r) => Math.max(0, Math.min(size.rows - 1, r));
  const clampC = (c) => Math.max(0, Math.min(size.cols - 1, c));
  const toggled = (f, t) => new RegExp(`(^| )${t}( |$)`).test(f);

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

  // screen position, in the body, of a column's left edge and of a row's top edge (frozen ones do not scroll)
  const bx = (c) => (c < size.fc ? offs[c] : offs[c] - $grid.scrollLeft);
  const by = (r) => (r < size.fr ? roff[r] : roff[r] - $grid.scrollTop);
  // the visible lines from..to; at most `limit` of them, and (when `size` is given) stopping once they fill `room` pixels
  const visList = (from, to, hid, sizeOf, room) => {
    const o = []; let used = 0;
    for (let i = Math.max(0, from); i <= to && o.length < 400; i++) {
      if (hid.has(i)) continue;
      o.push(i);
      if (sizeOf) { used += sizeOf(i); if (used >= room) break; }
    }
    return o;
  };
  // groups of nearby lines as [first, last]: a long hidden stretch splits a list, so the core is never asked for it
  const spans = (list) => {
    const o = [];
    for (const i of list) { const l = o[o.length - 1]; if (l && i - l[1] <= 32) l[1] = i; else o.push([i, i]); }
    return o;
  };
  const setBox = (e, l, t, w, hh) => { e.style.left = l + 'px'; e.style.top = t + 'px'; e.style.width = Math.max(0, w) + 'px'; e.style.height = Math.max(0, hh) + 'px'; };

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
    const { fr, fc } = size;
    const fw = Math.min(FW, bw), fh = Math.min(FH, bh);
    $vp.style.width = vw + 'px'; $vp.style.height = vh + 'px';
    $spacer.style.width = HW + offs[size.cols] + 'px'; $spacer.style.height = HH + roff[size.rows] + 'px'; $spacer.style.marginTop = -vh + 'px';
    for (const [e, l, t, w, hh] of [[$body, HW, HH, bw, bh], [$colhead, HW, 0, bw, HH], [$rowhead, 0, HH, HW, bh]]) setBox(e, l, t, w, hh);
    setBox($chF, 0, 0, fw, HH); setBox($chS, fw, 0, bw - fw, HH); setBox($rhF, 0, 0, HW, fh); setBox($rhS, 0, fh, HW, bh - fh);
    const fRows = visList(0, fr - 1, hidR, rowH, bh), sRows = visList(Math.max(fr, idxAt(roff, st + FH)), idxAt(roff, st + bh), hidR);
    const fCols = visList(0, fc - 1, hidC, (c) => offs[c + 1] - offs[c], bw), sCols = visList(Math.max(fc, idxAt(offs, sl + FW)), idxAt(offs, sl + bw), hidC);
    const zones = [[sRows, sCols, fw, fh, bw - fw, bh - fh], [fRows, sCols, fw, 0, bw - fw, fh], [sRows, fCols, 0, fh, fw, bh - fh], [fRows, fCols, 0, 0, fw, fh]]
      .filter(([rows, cols, , , zw, zh]) => rows.length && cols.length && zw > 0 && zh > 0);
    const cache = new Map();
    for (const [rows, cols] of zones) {
      for (const [r0, r1] of spans(rows)) {
        for (const [c0, c1] of spans(cols)) {
          const data = JSON.parse(E().sheetView(id, tab, r0, r1 + 1, c0, c1 + 1));
          for (let i = 0; i < data.length; i++) for (let j = 0; j < data[i].length; j++) cache.set((r0 + i) * 1024 + c0 + j, data[i][j]);
        }
      }
    }
    const s = sel();
    const zf = document.createDocumentFragment();
    let count = 0;
    for (const z of zones) count += drawZone(zf, ...z, cache);
    const chf = [document.createDocumentFragment(), document.createDocumentFragment()], rhf = [document.createDocumentFragment(), document.createDocumentFragment()];
    for (const [list, zoneX, fi] of [[fCols, 0, 0], [sCols, fw, 1]]) {
      for (const c of list) {
        const ch = h('div', { class: 'ch' + (c >= s.c0 && c <= s.c1 ? ' sel' : ''), 'data-col': c }, colName(c));
        ch.style.left = bx(c) - zoneX + 'px'; ch.style.width = offs[c + 1] - offs[c] + 'px';
        if (c > 0 && hidC.has(c - 1)) ch.append(h('button', { type: 'button', class: 'unh l', title: 'Unhide columns', 'aria-label': 'Unhide columns', 'data-unhide': 'col', 'data-at': c }, icon('show', 'ico sm')));
        chf[fi].append(ch);
      }
    }
    for (const [list, zoneY, fi] of [[fRows, 0, 0], [sRows, fh, 1]]) {
      for (const r of list) {
        const rh = h('div', { class: 'rh' + (r >= s.r0 && r <= s.r1 ? ' sel' : ''), 'data-row': r }, String(r + 1));
        rh.style.top = by(r) - zoneY + 'px'; rh.style.height = rowH(r) + 'px'; rh.style.lineHeight = Math.min(rowH(r), RH) + 'px';
        if (r > 0 && hidR.has(r - 1)) rh.append(h('button', { type: 'button', class: 'unh t', title: 'Unhide rows', 'aria-label': 'Unhide rows', 'data-unhide': 'row', 'data-at': r }, icon('show', 'ico sm')));
        rhf[fi].append(rh);
      }
    }
    $cells.replaceChildren(zf);
    $chF.replaceChildren(chf[0]); $chS.replaceChildren(chf[1]); $rhF.replaceChildren(rhf[0]); $rhS.replaceChildren(rhf[1]);
    place($selrect, s.r0, s.c0, s.r1, s.c1);
    const fm = mergeOf(focus.r, focus.c);
    if (fm) place($active, fm[0], fm[1], fm[2], fm[3]); else place($active, focus.r, focus.c, focus.r, focus.c);
    if (editing) placeEditor();
    $fzv.style.display = fc ? 'block' : 'none'; $fzv.style.left = fw - 1 + 'px'; $fzv.style.height = bh + 'px';
    $fzh.style.display = fr ? 'block' : 'none'; $fzh.style.top = fh - 1 + 'px'; $fzh.style.width = bw + 'px';
    $grid.dataset.rendered = String(count);
  }

  /** One of up to four regions of the grid (frozen rows and columns do not scroll): lines, cells and borders. */
  function drawZone(parent, rows, cols, zx, zy, zw, zh, cache) {
    const z = document.createElement('div');
    z.className = 'zone';
    setBox(z, zx, zy, zw, zh);
    const rmin = rows[0], rmax = rows[rows.length - 1], cmin = cols[0], cmax = cols[cols.length - 1];
    const zm = size.mg.filter((m) => m[0] <= rmax && m[2] >= rmin && m[1] <= cmax && m[3] >= cmin);
    const covered = (r, c) => zm.some((m) => r >= m[0] && r <= m[2] && c >= m[1] && c <= m[3]);
    const line = (cls, x, y, w, hh) => { const e = document.createElement('div'); e.className = cls; setBox(e, x, y, w, hh); z.append(e); };
    if (size.gl) {
      for (const r of rows) line('gl', 0, by(r) + rowH(r) - 1 - zy, zw, 1);
      for (const c of cols) line('gl', bx(c) + offs[c + 1] - offs[c] - 1 - zx, 0, 1, zh);
    }
    let n = 0;
    const at = (r, c) => cache.get(r * 1024 + c);
    // merged areas: one element each, with the anchor's content
    for (const m of zm) {
      const v = at(m[0], m[1]) || cell(m[0], m[1]);
      const x = bx(m[1]) - zx, y = by(m[0]) - zy, w = offs[m[3] + 1] - offs[m[1]], hh = roff[m[2] + 1] - roff[m[0]];
      z.append(cellEl(v, m[0], m[1], x, y, w, hh, true)); n++;
      // the area's own edges: from the cells along its sides
      const side = (list, prop) => { for (const [rr, cc] of list) { const b = parseBorder(((at(rr, cc) || EMPTY).p || {})[prop]); if (b) return b; } return null; };
      const ranges = (a, b) => Array.from({ length: Math.max(0, b - a + 1) }, (_, i) => a + i);
      const bt = side(ranges(m[1], m[3]).map((cc) => [m[0], cc]), 'bt'), bb = side(ranges(m[1], m[3]).map((cc) => [m[2], cc]), 'bb');
      const bl = side(ranges(m[0], m[2]).map((rr) => [rr, m[1]]), 'bl'), br = side(ranges(m[0], m[2]).map((rr) => [rr, m[3]]), 'br');
      for (const [b, k] of [[bt, 't'], [bb, 'b'], [bl, 'l'], [br, 'r']]) if (b) edge(z, k, x, y, w, hh, b);
    }
    for (const r of rows) {
      for (const c of cols) {
        if (zm.length && covered(r, c)) continue;
        const v = at(r, c);
        if (!v || (!v.d && !v.f && !v.p)) continue;
        const x = bx(c) - zx, y = by(r) - zy, w = offs[c + 1] - offs[c], hh = rowH(r);
        const p = v.p || {};
        if (v.d || v.f || p.bg) {
          let sw = w;
          // text runs on into the empty cells beside it (left aligned, not wrapped or clipped), as in other spreadsheets
          if (v.k === 's' && v.d && (!p.wr || p.wr === 'o') && (!p.ha || p.ha === 'l') && v.d.length * 7.5 * ((p.fs || DEFAULT_FS) / DEFAULT_FS) + 12 > w) {
            const need = v.d.length * 7.5 * ((p.fs || DEFAULT_FS) / DEFAULT_FS) + 12;
            for (let cc = c + 1; cc <= cmax && sw < need; cc++) {
              if (hidC.has(cc)) continue;
              const nv = at(r, cc);
              if (!nv || nv.d || nv.f || nv.p || covered(r, cc)) break;
              sw += offs[cc + 1] - offs[cc];
            }
          }
          z.append(cellEl(v, r, c, x, y, sw, hh, sw > w)); n++;
        }
        if (v.p) {
          const up = at(r - 1, c), left = at(r, c - 1);
          const edges = [[v.p.br, 'r'], [v.p.bb, 'b'], [v.p.bt, 't', up && up.p && up.p.bb], [v.p.bl, 'l', left && left.p && left.p.br]];
          for (const [spec, k, shared] of edges) { const b = !shared && parseBorder(spec); if (b) edge(z, k, x, y, w, hh, b); }
        }
      }
    }
    parent.append(z);
    return n;
  }

  /** A border line along one side of a box, drawn inside it (a neighbour's line on the same side is not drawn twice). */
  function edge(z, side, x, y, w, hh, b) {
    const e = document.createElement('div');
    e.className = 'bd';
    const line = `${b.w}px ${b.css} ${b.c}`;
    if (side === 'l' || side === 'r') { setBox(e, side === 'l' ? x : x + w - b.w, y, 0, hh); e.style.borderLeft = line; }
    else { setBox(e, x, side === 't' ? y : y + hh - b.w, w, 0); e.style.borderTop = line; }
    z.append(e);
  }

  function cellEl(v, r, c, x, y, w, hh, opaque) {
    const p = v.p || {};
    const e = document.createElement('div');
    let cls = 'c' + (v.k === 'n' ? ' num' : v.k === 'e' ? ' err' : v.k === 'b' ? ' bool' : '');
    if (toggled(v.f, 'b')) cls += ' bold';
    if (toggled(v.f, 'i')) cls += ' ital';
    if (p.u) cls += ' ul';
    if (p.x) cls += ' st';
    if (p.ha === 'l' || p.ha === 'c' || p.ha === 'r') cls += ' ha-' + p.ha;
    if (p.va === 't' || p.va === 'm' || p.va === 'b') cls += ' va-' + p.va;
    if (p.wr === 'w' || p.wr === 'c') cls += ' wr-' + p.wr;
    if (opaque) cls += ' opaque';
    e.className = cls;
    const t = document.createElement('span');
    t.className = 't';
    t.textContent = v.d;
    e.append(t);
    setBox(e, x, y, w, hh);
    if (isColor(p.fc)) e.style.color = p.fc;
    if (isColor(p.bg)) e.style.background = p.bg;
    if (okSize(p.fs)) e.style.fontSize = (p.fs * 4) / 3 + 'px';
    e.dataset.r = r; e.dataset.c = c;
    return e;
  }

  /** The box, in the body, covering rows r0..r1 and columns c0..c1 (cut at the frozen edge for scrolling ones). */
  function rectOf(r0, c0, r1, c1) {
    const sl = $grid.scrollLeft, st = $grid.scrollTop;
    let L = bx(c0), T = by(r0);
    const R = c1 + 1 <= size.fc ? offs[c1 + 1] : offs[c1 + 1] - sl, Bt = r1 + 1 <= size.fr ? roff[r1 + 1] : roff[r1 + 1] - st;
    if (c0 >= size.fc) L = Math.max(L, FW);
    if (r0 >= size.fr) T = Math.max(T, FH);
    return { L, T, W: Math.max(0, R - L), H: Math.max(0, Bt - T) };
  }
  function place(e, r0, c0, r1, c1) {
    const g = rectOf(r0, c0, r1, c1);
    setBox(e, g.L, g.T, g.W, g.H);
    e.style.display = g.W > 0 && g.H > 0 ? '' : 'none';
  }
  function placeEditor() {
    const m = mergeOf(editing.r, editing.c), g = m ? rectOf(m[0], m[1], m[2], m[3]) : rectOf(editing.r, editing.c, editing.r, editing.c);
    setBox($editor, g.L, g.T, g.W, g.H);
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
    const m = mergeOf(focus.r, focus.c);
    $name.textContent = colName(focus.c) + (focus.r + 1);
    const v = cell(focus.r, focus.c), p = v.p || {};
    if (!editing) $bar.value = v.i;
    B.bold.classList.toggle('on', toggled(v.f, 'b'));
    B.italic.classList.toggle('on', toggled(v.f, 'i'));
    B.underline.classList.toggle('on', !!p.u);
    B.strike.classList.toggle('on', !!p.x);
    document.getElementById('btn-merge')?.classList.toggle('on', !!m);
    document.getElementById('btn-wrap')?.classList.toggle('on', p.wr === 'w');
    const code = (v.f.match(/\bf:(\w+)/) || [])[1] || '';
    fmtSelect.value = code;
    fsSelect.value = String(okSize(p.fs) && FONT_SIZES.includes(p.fs) ? p.fs : DEFAULT_FS);
    const [cu, cr] = JSON.parse(E().sheetUndoState(id));
    document.getElementById('btn-undo').disabled = !cu;
    document.getElementById('btn-redo').disabled = !cr;
  }

  // ---- selection and movement ----
  function reveal(r, c) {
    const bw = $grid.clientWidth - HW, bh = $grid.clientHeight - HH;
    if (r >= size.fr) {
      const top = roff[r], bot = roff[r + 1];
      if (top - FH < $grid.scrollTop) $grid.scrollTop = top - FH;
      else if (bot > $grid.scrollTop + bh) $grid.scrollTop = bot - bh;
    }
    if (c >= size.fc) {
      const left = offs[c], right = offs[c + 1];
      if (left - FW < $grid.scrollLeft) $grid.scrollLeft = left - FW;
      else if (right > $grid.scrollLeft + bw) $grid.scrollLeft = right - bw;
    }
  }
  function select(r, c, extend = false) {
    if (r >= size.rows && r < 100000) { E().sheetEnsureSize(id, tab, Math.min(100000, size.rows + MORE), size.cols); loadSize(); scheduleSync(); }
    r = clampR(r); c = clampC(c);
    if (!extend) { const m = mergeOf(r, c); if (m) { r = m[0]; c = m[1]; } }
    focus = { r, c };
    if (!extend) anchor = { r, c };
    reveal(r, c);
    render(); updateBar();
  }
  /** Moves the cursor one visible cell: out of a merged area, over hidden lines. */
  function move(dr, dc, extend = false) {
    let { r, c } = focus;
    const m = extend ? null : mergeOf(r, c);
    if (m) { if (dr > 0) r = m[2]; else if (dr < 0) r = m[0]; if (dc > 0) c = m[3]; else if (dc < 0) c = m[1]; }
    r += dr; c += dc;
    while (dr && r >= 0 && r < size.rows && hidR.has(r)) r += dr;
    while (dc && c >= 0 && c < size.cols && hidC.has(c)) c += dc;
    if (r < 0 || c < 0 || c >= size.cols) return select(focus.r, focus.c, extend);
    select(r, c, extend);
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
    placeEditor();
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
    if (e.key === 'Enter') { e.preventDefault(); const dr = e.shiftKey ? -1 : 1; guard(() => { commit(); move(dr, 0); })(); }
    else if (e.key === 'Tab') { e.preventDefault(); const dc = e.shiftKey ? -1 : 1; guard(() => { commit(); move(0, dc); })(); }
    else if (e.key === 'Escape') { e.preventDefault(); guard(cancel)(); }
    else if (e.key === 'ArrowDown' || e.key === 'ArrowUp') { e.preventDefault(); const dr = e.key === 'ArrowDown' ? 1 : -1; guard(() => { commit(); move(dr, 0); })(); }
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
    if (op.startsWith('set:wr:')) fitWrapRows(s);
    changed();
  }
  /** Rows with wrapped text grow to show it, unless the row was given a height by hand. */
  function fitWrapRows(s) {
    const probe = document.createElement('div');
    probe.className = 'c probe wr-w';
    const t = document.createElement('span'); t.className = 't';
    probe.append(t);
    document.body.append(probe);
    try {
      const custom = new Map(size.rh);
      for (let r = s.r0; r <= s.r1 && r < s.r0 + 500; r++) {
        if (hidR.has(r) || custom.has(r)) continue;
        let need = 0;
        const row = JSON.parse(E().sheetView(id, tab, r, r + 1, s.c0, s.c1 + 1))[0] || [];
        row.forEach((v, j) => {
          if (v.p && v.p.wr === 'w' && v.d) {
            probe.style.width = size.widths[s.c0 + j] + 'px';
            probe.style.fontSize = okSize(v.p.fs) ? (v.p.fs * 4) / 3 + 'px' : '';
            t.textContent = v.d;
            need = Math.max(need, probe.scrollHeight);
          }
        });
        if (need > RH) E().sheetRowHeight(id, tab, r, Math.min(400, need + 2));
      }
    } finally { probe.remove(); }
  }
  function decimals(delta) {
    const v = cell(focus.r, focus.c);
    if (v.k !== 'n') { say('Select a number to change its decimal places.', true); return; }
    const m = v.d.match(/\.(\d+)/);
    applyFormat('dp:' + Math.max(0, Math.min(10, (m ? m[1].length : 0) + delta)));
  }
  function pickColor(anchorEl, prop, title, resetLabel, after) {
    const cur = (cell(focus.r, focus.c).p || {})[prop] || '';
    openPalette(anchorEl, { title, current: cur, resetLabel, onPick: guard((c) => { applyFormat(`set:${prop}:${c}`); after(c); $grid.focus(); }) });
  }
  function applyBorder(place) { applyFormat(place === 'clear' ? 'bd:clear' : `bd:${place}:${bdStyle}:${bdColor}`); }
  function bordersPanel(anchorEl) {
    const box = h('div', { class: 'bdpanel', 'aria-label': 'Borders' });
    const swatch = h('span', { class: 'cbar big' });
    swatch.style.background = bdColor;
    const styleBtns = BORDER_STYLES.map(([k, label, w, css]) => {
      const line = h('span', { class: 'bdline' });
      line.style.borderTop = `${w}px ${css} currentColor`;
      const b = h('button', { type: 'button', id: 'bd-style-' + k, class: 'bdstyle' + (k === bdStyle ? ' cur' : ''), title: label, 'aria-label': label, 'data-style': k, onclick: guard(() => { bdStyle = k; for (const x of styleBtns) x.classList.toggle('cur', x === b); }) }, line);
      return b;
    });
    box.append(
      h('div', { class: 'bdplaces' }, BORDER_PLACES.map(([k, label]) => h('button', { type: 'button', id: 'bd-' + k, class: 'tb', title: label, 'aria-label': label, onclick: guard(() => { closePanel(); applyBorder(k); $grid.focus(); }) }, borderIcon(k)))),
      h('div', { class: 'bdopts' },
        h('button', { type: 'button', id: 'bd-color', class: 'palbtn', title: 'Border colour', onclick: guard(() => openPalette(anchorEl, { title: 'Border colour', current: bdColor, resetLabel: 'Black', onPick: (c) => { bdColor = c || '#000000'; bordersPanel(anchorEl); } })) }, 'Colour ', swatch),
        h('span', { class: 'bdstyles' }, styleBtns)));
    openPanel(anchorEl, box);
  }
  function doMerge(mode) {
    const s = sel();
    if (mode !== 'unmerge' && s.r0 === s.r1 && s.c0 === s.c1) { say('Select more than one cell to merge them.', true); return; }
    E().sheetMerge(id, tab, s.r0, s.c0, s.r1, s.c1, mode);
    if (mode !== 'unmerge') { anchor = focus = { r: s.r0, c: s.c0 }; }
    changed();
  }
  function hideSel(axis, hidden) {
    if (editing) commit();
    const s = sel(), hid = axis === 'row' ? hidR : hidC;
    let a = axis === 'row' ? s.r0 : s.c0, b = axis === 'row' ? s.r1 : s.c1;
    if (!hidden) { while (a > 0 && hid.has(a - 1)) a--; while (hid.has(b + 1)) b++; }
    E().sheetHide(id, tab, axis, a, b - a + 1, hidden);
    if (hidden) {
      const lim = axis === 'row' ? size.rows : size.cols;
      let n = b + 1; while (n < lim && hid.has(n)) n++;
      if (n >= lim) { n = a - 1; while (n > 0 && hid.has(n)) n--; }
      n = Math.max(0, n);
      anchor = focus = axis === 'row' ? { r: n, c: focus.c } : { r: focus.r, c: n };
    }
    changed();
  }
  function unhideRun(axis, at) {
    const hid = axis === 'row' ? hidR : hidC;
    let a = at - 1; while (a > 0 && hid.has(a - 1)) a--;
    E().sheetHide(id, tab, axis, a, at - a, false);
    changed();
  }
  const aroundHidden = (axis) => { const s = sel(), hid = axis === 'row' ? hidR : hidC, [a, b] = axis === 'row' ? [s.r0, s.r1] : [s.c0, s.c1]; for (let i = a - 1; i <= b + 1; i++) if (hid.has(i)) return true; return false; };
  function freezeTo(rows, cols) { if (editing) commit(); E().sheetFreeze(id, tab, rows, cols); changed(); }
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

  // ---- paint format ----
  function startPaint(sticky) {
    const s = sel();
    painting = { json: E().sheetCopyFormat(id, tab, s.r0, s.c0, s.r1, s.c1), sticky };
    $grid.classList.add('painting'); B.paint.classList.add('on');
    say(sticky ? 'Paint format: select cells to paint; Esc to stop.' : 'Paint format: select the cells to paint.');
  }
  function endPaint() { painting = null; $grid.classList.remove('painting'); B.paint.classList.remove('on'); }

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
    const notes = JSON.parse(E().sheetTakeWarnings(id));
    say('Exported xlsx (values, formulas and formats).' + (notes.length ? ' ' + notes.join('. ') + '.' : ''));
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
    const notes = JSON.parse(E().sheetTakeWarnings(id));
    say(`Imported ${ids.length} sheet(s) from ${file.name}.` + (notes.length ? ' ' + notes.join('. ') + '.' : ''), notes.length > 0);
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
  /** Width that fits the text of a column (the first 2000 rows), by measuring it in a canvas. */
  function fitWidth(c) {
    const g = document.createElement('canvas').getContext('2d');
    let w = 40;
    for (const line of JSON.parse(E().sheetView(id, tab, 0, Math.min(size.rows, 2000), c, c + 1))) {
      const v = line[0];
      if (!v || !v.d) continue;
      const p = v.p || {};
      g.font = `${toggled(v.f, 'b') ? 700 : 400} ${okSize(p.fs) ? (p.fs * 4) / 3 : 14.4}px system-ui, sans-serif`;
      w = Math.max(w, g.measureText(v.d).width + 16);
    }
    return Math.min(800, Math.ceil(w));
  }
  function fitCols(c) {
    const s = sel();
    const list = c !== undefined && !(c >= s.c0 && c <= s.c1 && s.r0 === 0 && s.r1 === size.rows - 1) ? [c] : Array.from({ length: s.c1 - s.c0 + 1 }, (_, i) => s.c0 + i);
    for (const x of list) E().sheetColWidth(id, tab, x, fitWidth(x));
    changed();
  }
  function fitRows(r) {
    E().sheetRowHeight(id, tab, r, 0);
    loadSize();
    fitWrapRows({ r0: r, r1: r, c0: 0, c1: size.cols - 1 });
    changed();
  }
  const editItems = () => [
    { id: 'mi-cut', label: 'Cut', icon: 'cut', hint: mod + 'X', run: () => copySel(true) },
    { id: 'mi-copy', label: 'Copy', icon: 'copy', hint: mod + 'C', run: () => copySel(false) },
    { id: 'mi-paste', label: 'Paste', icon: 'paste', hint: mod + 'V', run: pasteMenu }];
  const clearItem = () => ({ id: 'mi-clear', label: 'Clear contents', icon: 'clear', hint: 'Del', run: clearSel });
  const tick = (on, label) => (on ? '✓ ' : '') + label;
  const numberItems = () => { const code = (cell(focus.r, focus.c).f.match(/\bf:(\w+)/) || [])[1] || ''; return FORMATS.map(([v, l]) => ({ id: 'mi-num-' + (v || 'auto'), label: tick(v === code, l), run: () => applyFormat('num:' + v) })); };
  const hAlignItems = () => { const cur = (cell(focus.r, focus.c).p || {}).ha || ''; return [['l', 'Left', 'alignleft', 'L'], ['c', 'Center', 'aligncenter', 'E'], ['r', 'Right', 'alignright', 'R']].map(([k, l, ic, key]) => ({ id: 'mi-ha-' + k, label: tick(cur === k, l), icon: ic, hint: `${mod}Shift+${key}`, run: () => applyFormat('set:ha:' + k) })); };
  const vAlignItems = () => { const cur = (cell(focus.r, focus.c).p || {}).va || ''; return [['t', 'Top', 'valigntop'], ['m', 'Middle', 'valignmid'], ['b', 'Bottom', 'valignbottom']].map(([k, l, ic]) => ({ id: 'mi-va-' + k, label: tick(cur === k, l), icon: ic, run: () => applyFormat('set:va:' + k) })); };
  const wrapItems = () => { const cur = (cell(focus.r, focus.c).p || {}).wr || 'o'; return [['o', 'Overflow'], ['w', 'Wrap'], ['c', 'Clip']].map(([k, l]) => ({ id: 'mi-wr-' + k, label: tick(cur === k, l), icon: 'wrap', run: () => applyFormat('set:wr:' + (k === 'o' ? '' : k)) })); };
  const mergeItems = () => [
    { id: 'mi-merge-all', label: 'Merge all', icon: 'merge', run: () => doMerge('all') },
    { id: 'mi-merge-h', label: 'Merge horizontally', icon: 'merge', run: () => doMerge('h') },
    { id: 'mi-merge-v', label: 'Merge vertically', icon: 'merge', run: () => doMerge('v') },
    { id: 'mi-unmerge', label: 'Unmerge', icon: 'merge', disabled: !size.mg.some((m) => { const s = sel(); return m[0] <= s.r1 && m[2] >= s.r0 && m[1] <= s.c1 && m[3] >= s.c0; }), run: () => doMerge('unmerge') }];
  const textItems = () => { const v = cell(focus.r, focus.c), p = v.p || {}; return [
    { id: 'mi-bold', label: tick(toggled(v.f, 'b'), 'Bold'), icon: 'bold', hint: mod + 'B', run: () => applyFormat('toggle:b') },
    { id: 'mi-italic', label: tick(toggled(v.f, 'i'), 'Italic'), icon: 'italic', hint: mod + 'I', run: () => applyFormat('toggle:i') },
    { id: 'mi-underline', label: tick(!!p.u, 'Underline'), icon: 'underline', hint: mod + 'U', run: () => applyFormat('toggle:u') },
    { id: 'mi-strike', label: tick(!!p.x, 'Strikethrough'), icon: 'strike', hint: mod + 'Shift+X', run: () => applyFormat('toggle:s') }]; };
  const clearFmtItem = () => ({ id: 'mi-fmt-clear', label: 'Clear formatting', icon: 'clearfmt', hint: mod + '\\', run: () => applyFormat('clear') });
  const styleItems = () => [...textItems().slice(0, 2),
    { id: 'mi-format', label: 'Number format', icon: 'sheet', sub: numberItems() },
    { id: 'mi-merge', label: 'Merge cells', icon: 'merge', sub: mergeItems() },
    clearFmtItem()];
  const formatItems = () => [
    { id: 'mi-f-number', label: 'Number', icon: 'sheet', sub: numberItems() },
    { id: 'mi-f-text', label: 'Text', icon: 'bold', sub: textItems() },
    { id: 'mi-f-halign', label: 'Horizontal align', icon: 'alignleft', sub: hAlignItems() },
    { id: 'mi-f-valign', label: 'Vertical align', icon: 'valignmid', sub: vAlignItems() },
    { id: 'mi-f-wrap', label: 'Wrapping', icon: 'wrap', sub: wrapItems() },
    { id: 'mi-f-merge', label: 'Merge cells', icon: 'merge', sub: mergeItems() },
    '-', clearFmtItem()];
  const viewItems = () => {
    const s = sel(), f = size.fr, c = size.fc;
    return [
      { id: 'mi-gridlines', label: tick(size.gl, 'Show gridlines'), icon: 'gridlines', run: () => { E().sheetGridlines(id, tab, !size.gl); changed(); } },
      '-',
      { id: 'mi-freeze', label: 'Freeze', icon: 'freeze', sub: [
        { id: 'mi-freeze-r0', label: tick(f === 0, 'No rows'), run: () => freezeTo(0, c) },
        { id: 'mi-freeze-r1', label: tick(f === 1, '1 row'), run: () => freezeTo(1, c) },
        { id: 'mi-freeze-r2', label: tick(f === 2, '2 rows'), run: () => freezeTo(2, c) },
        { id: 'mi-freeze-rc', label: `Up to row ${s.r1 + 1}`, run: () => freezeTo(s.r1 + 1, c) },
        '-',
        { id: 'mi-freeze-c0', label: tick(c === 0, 'No columns'), run: () => freezeTo(f, 0) },
        { id: 'mi-freeze-c1', label: tick(c === 1, '1 column'), run: () => freezeTo(f, 1) },
        { id: 'mi-freeze-c2', label: tick(c === 2, '2 columns'), run: () => freezeTo(f, 2) },
        { id: 'mi-freeze-cc', label: `Up to column ${colName(s.c1)}`, run: () => freezeTo(f, s.c1 + 1) }] },
      '-',
      { id: 'mi-hide-rows', label: 'Hide selected rows', icon: 'hide', run: () => hideSel('row', true) },
      { id: 'mi-hide-cols', label: 'Hide selected columns', icon: 'hide', run: () => hideSel('col', true) },
      { id: 'mi-unhide-rows', label: 'Unhide rows', icon: 'show', disabled: !aroundHidden('row'), run: () => hideSel('row', false) },
      { id: 'mi-unhide-cols', label: 'Unhide columns', icon: 'show', disabled: !aroundHidden('col'), run: () => hideSel('col', false) },
      { id: 'mi-unhide-all-rows', label: 'Unhide all rows', icon: 'show', run: () => { if (editing) commit(); E().sheetHide(id, tab, 'row', 0, size.rows, false); changed(); } },
      { id: 'mi-unhide-all-cols', label: 'Unhide all columns', icon: 'show', run: () => { if (editing) commit(); E().sheetHide(id, tab, 'col', 0, size.cols, false); changed(); } }];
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
  const hideItems = (axis) => {
    const s = sel(), n = axis === 'row' ? s.r1 - s.r0 + 1 : s.c1 - s.c0 + 1, w = plural(n, axis === 'row' ? 'row' : 'column');
    return [
      { id: `mi-${axis}-hide`, label: `Hide ${w}`, icon: 'hide', run: () => hideSel(axis, true) },
      { id: `mi-${axis}-unhide`, label: `Unhide ${axis === 'row' ? 'rows' : 'columns'}`, icon: 'show', disabled: !aroundHidden(axis), run: () => hideSel(axis, false) },
      axis === 'row'
        ? { id: 'mi-row-freeze', label: `Freeze up to row ${s.r1 + 1}`, icon: 'freeze', run: () => freezeTo(s.r1 + 1, size.fc) }
        : { id: 'mi-col-freeze', label: `Freeze up to column ${colName(s.c1)}`, icon: 'freeze', run: () => freezeTo(size.fr, s.c1 + 1) }];
  };
  const fillItems = () => { const s = sel(); return [
    { id: 'mi-filldown', label: 'Fill down', hint: mod + 'D', disabled: s.r1 === s.r0, run: () => fill(true) },
    { id: 'mi-fillright', label: 'Fill right', hint: mod + 'R', disabled: s.c1 === s.c0, run: () => fill(false) }]; };
  const cellMenu = () => [...editItems(), clearItem(), '-', ...styleItems(), '-', ...lineItems('row'), ...lineItems('col'), '-', ...fillItems()];
  const rowMenu = () => [...editItems(), clearItem(), '-', ...styleItems(), '-', ...lineItems('row'), '-', ...hideItems('row'), { id: 'mi-fit-row', label: 'Fit height to data', icon: 'sheet', run: () => { const s = sel(); for (let r = s.r0; r <= s.r1 && r < s.r0 + 200; r++) { E().sheetRowHeight(id, tab, r, 0); } loadSize(); fitWrapRows(s); changed(); } }];
  const colMenu = () => [...editItems(), clearItem(), '-', ...styleItems(), '-', ...lineItems('col'), '-', ...hideItems('col'), { id: 'mi-fit', label: 'Fit width to data', icon: 'sheet', run: () => fitCols() }];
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
    const x = ev.clientX - rect.left, y = ev.clientY - rect.top;
    const cx = x < FW ? x : x + $grid.scrollLeft, cy = y < FH ? y : y + $grid.scrollTop;
    return { r: clampR(idxAt(roff, Math.max(0, cy))), c: clampC(idxAt(offs, Math.max(0, cx))) };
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
  const onUp = guard(() => {
    const was = dragging;
    dragging = false;
    if (was && painting) {
      const s = sel();
      E().sheetPasteFormat(id, tab, s.r0, s.c0, s.r1, s.c1, painting.json);
      if (!painting.sticky) endPaint();
      changed();
    }
  });
  document.addEventListener('mousemove', onMove);
  document.addEventListener('mouseup', onUp);
  $vp.addEventListener('click', guard((ev) => {
    const u = ev.target.closest && ev.target.closest('.unh');
    if (u) { ev.preventDefault(); unhideRun(u.dataset.unhide, Number(u.dataset.at)); }
  }));
  $rowhead.addEventListener('mousedown', guard((ev) => {
    const t = ev.target.closest('.rh'); if (!t || ev.button || ev.target.closest('.unh')) return;
    ev.preventDefault(); if (editing) commit();
    const r = Number(t.dataset.row);
    if (t.getBoundingClientRect().bottom - ev.clientY <= 4) { startRowResize(r, ev.clientY); return; }
    anchor = ev.shiftKey ? anchor : { r, c: 0 }; focus = { r, c: size.cols - 1 }; if (!ev.shiftKey) anchor = { r, c: 0 };
    $grid.focus(); render(); updateBar();
  }));
  $colhead.addEventListener('mousedown', guard((ev) => {
    const t = ev.target.closest('.ch'); if (!t || ev.button || ev.target.closest('.unh')) return;
    ev.preventDefault(); if (editing) commit();
    const c = Number(t.dataset.col);
    const rect = t.getBoundingClientRect();
    if (rect.right - ev.clientX <= 5) { startResize(c, ev.clientX); return; }
    if (!ev.shiftKey) anchor = { r: 0, c };
    focus = { r: size.rows - 1, c };
    $grid.focus(); render(); updateBar();
  }));
  // double-click on a header border: fit to the data
  $colhead.addEventListener('dblclick', guard((ev) => { const t = ev.target.closest('.ch'); if (t && t.getBoundingClientRect().right - ev.clientX <= 5) fitCols(Number(t.dataset.col)); }));
  $rowhead.addEventListener('dblclick', guard((ev) => { const t = ev.target.closest('.rh'); if (t && t.getBoundingClientRect().bottom - ev.clientY <= 4) fitRows(Number(t.dataset.row)); }));
  $colhead.addEventListener('mousemove', (ev) => {
    const t = ev.target.closest('.ch');
    $colhead.style.cursor = t && t.getBoundingClientRect().right - ev.clientX <= 5 ? 'col-resize' : '';
  });
  $rowhead.addEventListener('mousemove', (ev) => {
    const t = ev.target.closest('.rh');
    $rowhead.style.cursor = t && t.getBoundingClientRect().bottom - ev.clientY <= 4 ? 'row-resize' : '';
  });
  function relayout() {
    offs = [0]; roff = [0];
    const custom = new Map(size.rh);
    for (let i = 0; i < size.cols; i++) offs.push(offs[i] + (hidC.has(i) ? 0 : size.widths[i]));
    for (let i = 0; i < size.rows; i++) roff.push(roff[i] + (hidR.has(i) ? 0 : (custom.get(i) ?? RH)));
    FW = offs[size.fc]; FH = roff[size.fr];
  }
  function startResize(c, startX) {
    const w0 = size.widths[c];
    let moved = false;
    const move = (ev) => { moved = true; size.widths[c] = Math.max(24, Math.min(800, w0 + ev.clientX - startX)); relayout(); render(); };
    const up = guard(() => {
      document.removeEventListener('mousemove', move); document.removeEventListener('mouseup', up);
      if (!moved) return;
      E().sheetColWidth(id, tab, c, size.widths[c]);
      changed();
    });
    document.addEventListener('mousemove', move); document.addEventListener('mouseup', up);
  }
  function startRowResize(r, startY) {
    const h0 = rowH(r);
    let moved = false, hNow = h0;
    const move = (ev) => {
      moved = true; hNow = Math.max(8, Math.min(400, h0 + ev.clientY - startY));
      size.rh = [...size.rh.filter((x) => x[0] !== r), [r, hNow]];
      relayout(); render();
    };
    const up = guard(() => {
      document.removeEventListener('mousemove', move); document.removeEventListener('mouseup', up);
      if (!moved) return;
      E().sheetRowHeight(id, tab, r, hNow);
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
    const key = e.key.toLowerCase();
    const page = Math.max(1, Math.floor(($grid.clientHeight - HH) / RH) - 1);
    const arrows = { ArrowUp: [-1, 0], ArrowDown: [1, 0], ArrowLeft: [0, -1], ArrowRight: [0, 1] };
    if (arrows[e.key]) {
      e.preventDefault();
      const [dr, dc] = arrows[e.key];
      if (mod) jump(focus.r, focus.c, dr, dc, e.shiftKey); else move(dr, dc, e.shiftKey);
    } else if (e.key === 'Tab') { e.preventDefault(); move(0, e.shiftKey ? -1 : 1); }
    else if (e.key === 'Enter') { e.preventDefault(); if (e.shiftKey) move(-1, 0); else beginEdit(null); }
    else if (e.key === 'F2') { e.preventDefault(); beginEdit(null); }
    else if (e.key === 'Delete' || e.key === 'Backspace') { e.preventDefault(); clearSel(); }
    else if (e.key === 'Escape') { lastCopy = null; if (painting) endPaint(); }
    else if (e.key === 'PageDown') { e.preventDefault(); select(focus.r + page, focus.c, e.shiftKey); }
    else if (e.key === 'PageUp') { e.preventDefault(); select(focus.r - page, focus.c, e.shiftKey); }
    else if (e.key === 'Home') { e.preventDefault(); select(mod ? 0 : focus.r, 0, e.shiftKey); }
    else if (e.key === 'End') { e.preventDefault(); select(mod ? size.rows - 1 : focus.r, size.cols - 1, e.shiftKey); }
    else if (mod && e.shiftKey && key === 'x') { e.preventDefault(); applyFormat('toggle:s'); }
    else if (mod && e.shiftKey && key === 'l') { e.preventDefault(); applyFormat('set:ha:l'); }
    else if (mod && e.shiftKey && key === 'e') { e.preventDefault(); applyFormat('set:ha:c'); }
    else if (mod && e.shiftKey && key === 'r') { e.preventDefault(); applyFormat('set:ha:r'); }
    else if (mod && e.key === '\\') { e.preventDefault(); applyFormat('clear'); }
    else if (mod && key === 'a') { e.preventDefault(); selectAll(); }
    else if (mod && key === 'z') { e.preventDefault(); undoRedo(!e.shiftKey); }
    else if (mod && key === 'y') { e.preventDefault(); undoRedo(false); }
    else if (mod && key === 'b') { e.preventDefault(); applyFormat('toggle:b'); }
    else if (mod && key === 'i') { e.preventDefault(); applyFormat('toggle:i'); }
    else if (mod && key === 'u') { e.preventDefault(); applyFormat('toggle:u'); }
    else if (mod && key === 'd') { e.preventDefault(); fill(true); }
    else if (mod && key === 'r') { e.preventDefault(); fill(false); }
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
    closePanel();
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
