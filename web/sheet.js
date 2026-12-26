// Evolve Grid: the spreadsheet screen. The grid is drawn here (virtualised: only the cells on screen exist
// in the page); all data, formulas and sync live in the WASM core. Cell text is only ever set with textContent.

import { createFormulaBar, attachCompletion } from './formula-editor.js';
import { icon, borderIcon, openMenu, openMenuAt, onContext, isMenuKey, isComposing, openPanel, closePanel, closeMenu, openPalette, isColor, menubar, modal } from './menu.js';
import { scriptsMenu } from './scripts.js';
import { textOn } from './contrast.js';
import { GRID_TYPE, htmlFromBlock, readClipboard } from './clipboard.js';

const RH = 24; // standard row height
const HW0 = 52; // row header width at 100%
const HH0 = 24; // column header height at 100%
const MIN_ZOOM = 50, MAX_ZOOM = 200; // percent; a view setting kept per device (never synced)
const ZOOM_KEY = 'evd.zoom';
const MAX_FILTER_VALUES = 1000;
const mod = /Mac|iPhone|iPad/.test(navigator.platform) ? '⌘' : 'Ctrl+';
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

const colIndex = (letters) => letters.split('').reduce((a, ch) => a * 26 + ch.charCodeAt(0) - 64, 0) - 1;
/** "A1" or "A1:C9" as { r0, c0, r1, c1 } (the route and the share link carry it), or null. */
export function parseRange(text) {
  const m = /^([A-Z]{1,3})([1-9]\d{0,6})(?::([A-Z]{1,3})([1-9]\d{0,6}))?$/.exec(String(text || ''));
  if (!m) return null;
  const [c0, r0] = [colIndex(m[1]), Number(m[2]) - 1];
  return { r0, c0, r1: m[4] ? Number(m[4]) - 1 : r0, c1: m[3] ? colIndex(m[3]) : c0 };
}

// Menus other parts of the app add: registerMenu({ id, label, after, items: (api) => [menu items] }). The "scripts" slot
// sits between Tools and Help and stays out of the bar until something registers items for it.
const EXTRA_MENUS = [];
export function registerMenu(def) { EXTRA_MENUS.push(def); }

// Keyboard shortcuts shown in Help (the menus show theirs next to each item).
// What was copied last on this page ({ text, block }): a menu paste (which can only read text and HTML) uses the block
// when the clipboard still holds that text, so formulas and formats come along between spreadsheets too.
let lastCopy = null;
// set to a sheet's id while it is drawn (conditional formatting is evaluated then): if it is still there when the sheet
// opens, the last drawing never finished (a rule hung the tab), so rules start paused and can be deleted or fixed
const DRAWING_KEY = 'evd.cf.opening';

const SHORTCUTS = [
  ['Move and select', [['Move the cursor', 'Arrow keys'], ['Jump to the edge of the data', mod + 'Arrow'], ['Extend the selection', 'Shift+Arrow'], ['Select all', mod + 'A'], ['Page up / down', 'PageUp / PageDown']]],
  ['Edit', [['Edit the cell', 'F2 or Enter'], ['Cancel an edit', 'Esc'], ['Undo / redo', mod + 'Z / ' + mod + 'Y'], ['Cut / copy / paste (with formats)', mod + 'X / C / V'], ['Paste values only', mod + 'Shift+V'], ['Clear the cells', 'Delete'], ['Fill down / right', mod + 'D / ' + mod + 'R'], ['Find / find and replace', mod + 'F / ' + mod + 'H']]],
  ['Drag', [['Move the selection', 'Drag its border'], ['Copy the selection', (mod === 'Ctrl+' ? 'Ctrl' : 'Option') + '+drag its border'], ['Fill a series or formulas', 'Drag the square at the corner'], ['Fill down beside the data', 'Double-click the square'], ['Move rows or columns', 'Select them, drag the header']]],
  ['Format', [['Bold / italic / underline', mod + 'B / I / U'], ['Strikethrough', mod + 'Shift+X'], ['Align left / centre / right', mod + 'Shift+L / E / R'], ['Clear formatting', mod + '\\']]],
  ['View', [['Zoom', mod + 'mouse wheel'], ['Context menu', 'Right-click or Shift+F10'], ['This list', mod + '/']]],
];

/** A synced name made safe as the name of a downloaded file: no control, text direction, zero-width, other invisible
 *  (soft hyphen, word joiner, invisible operators, Mongolian vowel separator) or line and paragraph separator
 *  characters (they can disguise an extension) and no path or reserved characters. */
export function fileName(name, ext = '') {
  const base = String(name).replace(/[\u0000-\u001f\u007f-\u009f\u00ad\u061c\u180e\u200b-\u200f\u2028-\u202e\u2060-\u2064\u2066-\u2069\ufeff]/g, '').replace(/[\\/:*?"<>|]/g, '_').trim();
  return (base || 'download') + ext;
}

export const MAX_CSV_BYTES = 20 * 1024 * 1024;
/** The tab a CSV file is imported into is named after the file: its first 31 characters (code points, as the core
 *  counts them, so a character outside the BMP such as an emoji is never cut in half). */
export const csvTabName = (name) => Array.from(name.replace(/\.[^.]*$/, '')).slice(0, 31).join('') || 'Imported';
/** Import CSV: `text`, from the file `name`, into a new tab of spreadsheet `id` named after the file. Returns the tab
 *  id. Also used to open a .csv file of the drive list as a spreadsheet (app.js). */
export function importCsvText(engine, id, name, text) {
  // delimiters plus line breaks: an upper bound of the cell count, cheap to compute
  let cells = 1;
  for (let i = 0; i < text.length; i++) { const ch = text.charCodeAt(i); if (ch === 44 || ch === 10) cells++; }
  if (cells > MAX_CSV_CELLS) throw new Error(`That CSV has about ${cells.toLocaleString()} cells; the limit is ${MAX_CSV_CELLS.toLocaleString()}.`);
  return engine.sheetImportCsv(id, csvTabName(name), text);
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
  let hidR = new Set(), hidC = new Set(); // rows hidden by hand or by the filter, hidden columns
  let uhR = new Set(), fhR = new Set(); // rows hidden by hand, rows hidden by the filter
  let zoom = Math.max(MIN_ZOOM, Math.min(MAX_ZOOM, Math.round(Number(localStorage.getItem(ZOOM_KEY)) / 5) * 5 || 100)); // percent
  let Z = zoom / 100, HW = HW0 * Z, HH = HH0 * Z;
  let titleEditing = false, routeTab = '';
  let FW = 0, FH = 0; // width of the frozen columns and height of the frozen rows
  let anchor = { r: 0, c: 0 }, focus = { r: 0, c: 0 };
  let editing = null; // { r, c, orig }
  let refList = [], refBoxes = []; // ranges named in the formula being edited, and their outlines in the grid
  let syncTimer = null, frame = 0, alive = true;
  let bdStyle = 'thin', bdColor = document.documentElement.dataset.theme === 'light' ? '#000000' : '#cccccc'; // what the Borders panel applies
  let textColor = '#000000', fillColor = '#ffff00'; // last colours picked, shown under the toolbar icons
  let painting = null; // { json, sticky } while the paint format brush is armed

  // Scripts (web/scripts.js): what the editor needs from this sheet
  const scriptCtx = { engine: () => E(), id, h, name: () => ctx.name, tab: () => tab, changed: () => changed(), touched: () => scheduleSync(), returnFocus: () => $grid.focus() };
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
  // the formula bar and the cell editor are text areas (formula text may hold new lines); formula-editor.js adds the colours and completion
  const FB = createFormulaBar({ sheets: () => tabs.map((t) => t.name), onRefs: (list) => { refList = list; drawRefs(); } });
  const $bar = FB.input;
  const $editor = h('textarea', { id: 'editor', class: 'editor fe-cell', rows: '1', wrap: 'off', autocomplete: 'off', spellcheck: 'false', 'aria-label': 'Cell editor' });
  attachCompletion($editor, { sheets: () => tabs.map((t) => t.name) });
  const $chF = h('div', { class: 'hzone' }), $chS = h('div', { class: 'hzone' });
  const $rhF = h('div', { class: 'hzone' }), $rhS = h('div', { class: 'hzone' });
  const $colhead = h('div', { class: 'colhead' }, $chS, $chF);
  const $rowhead = h('div', { class: 'rowhead' }, $rhS, $rhF);
  const $cells = h('div', { class: 'cells', 'aria-hidden': 'true' }); // read from the copy for assistive technology ($ax)
  const $selrect = h('div', { class: 'selrect' });
  const $fillh = h('div', { class: 'fillh', title: 'Drag to fill, double-click to fill down', 'aria-hidden': 'true' });
  const $ghost = h('div', { class: 'dragbox', 'aria-hidden': 'true' });
  $ghost.style.display = 'none';
  const $active = h('div', { class: 'cursor' });
  const $fzv = h('div', { class: 'fzline v' }), $fzh = h('div', { class: 'fzline h' });
  const $fbtns = h('div', { class: 'fbtns' });
  const $body = h('div', { class: 'gbody' }, $cells, $selrect, $active, $fzv, $fzh, $fbtns, $ghost, $fillh, $editor);
  const $corner = h('div', { class: 'corner' });
  const $vp = h('div', { id: 'vp', class: 'vp' }, $body, $colhead, $rowhead, $corner);
  const $spacer = h('div', { class: 'spacer' });
  // for assistive technology: the cells around the active cell again, as rows of cells under their column and row
  // headers (the cells above are drawn only where there is something to show, placed by position). Visually hidden. The
  // active cell is the grid's aria-activedescendant, named by its address and what it shows: "B2, 400", or "B2" when it
  // is empty; a range of cells is marked selected. Its words are in labels only, so find in page matches the drawn cells
  // and never this copy. See drawAx.
  const $ax = h('div', { class: 'axgrid' });
  const $grid = h('div', { id: 'grid', class: 'grid', tabindex: '0', role: 'grid', 'aria-label': 'Spreadsheet', 'aria-multiselectable': 'true', 'data-autofocus': true }, $vp, $spacer, $ax);
  const $tabs = h('div', { id: 'tabs', class: 'tabsbar' });
  const $wait = h('p', { id: 'sheet-wait', class: 'muted' }, 'Waiting for this spreadsheet to sync...');
  const B = {};
  B.bold = btn('btn-bold', 'bold', 'Bold (Ctrl+B)', () => applyFormat('toggle:b'));
  B.italic = btn('btn-italic', 'italic', 'Italic (Ctrl+I)', () => applyFormat('toggle:i'));
  B.underline = btn('btn-underline', 'underline', 'Underline (Ctrl+U)', () => applyFormat('toggle:u'));
  B.strike = btn('btn-strike', 'strike', 'Strikethrough (Ctrl+Shift+X)', () => applyFormat('toggle:s'));
  B.paint = btn('btn-paint', 'paint', 'Paint format (double-click to keep painting)', () => (painting ? endPaint() : startPaint(false)));
  B.paint.ondblclick = guard(() => startPaint(true));

  // ---- header: file name, sync state, Share; menu bar; formatting toolbar; formula bar ----
  const $title = h('button', { id: 'sheet-title', type: 'button', class: 'sheet-title', title: 'Rename', onclick: guard(() => startTitleEdit()) }, ctx.name);
  const $sync = h('span', { id: 'sync-state', class: 'syncstate', role: 'status' }, 'Synced automatically');
  const $share = h('button', { id: 'btn-share', type: 'button', class: 'primary sharebtn', 'aria-haspopup': 'dialog', title: 'Share', onclick: guard((ev) => sharePanel(ev.currentTarget)) }, icon('share'), h('span', { class: 'lbl' }, 'Share'));
  const $menubar = menubar([], 'Spreadsheet menu', { focusAfter: () => $grid });
  const root = h('section', { id: 'sheet-root', class: 'sheet' },
    h('div', { class: 'gbar' },
      h('button', { id: 'btn-back', type: 'button', class: 'homebtn', title: 'Back to your drive', 'aria-label': 'Back to your drive', onclick: () => { destroy(); ctx.back(); } }, icon('home')),
      h('div', { class: 'titlewrap' }, $title),
      $sync,
      h('span', { class: 'grow' }),
      $share),
    $menubar,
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
      csvInput, xlsxInput),
    h('div', { class: 'fbar' }, $name, h('span', { class: 'fx', 'aria-hidden': 'true' }, 'fx'), FB.field, FB.toggle),
    $wait, $grid, $tabs);

  // ---- state ----
  function loadTabs() {
    tabs = JSON.parse(E().sheetTabs(id));
    if (!tabs.some((t) => t.id === tab)) tab = tabs.length ? tabs[0].id : '';
  }
  function loadSize() {
    if (!tab) return;
    size = JSON.parse(E().sheetTabSize(id, tab));
    size.fh = size.fh || []; size.fcols = size.fcols || [];
    uhR = new Set(size.hr); fhR = new Set(size.fh); hidC = new Set(size.hc);
    hidR = new Set([...size.hr, ...size.fh]);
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

  const SYNC_TEXT = { saving: 'Saving...', ok: ctx.mode === 'local' ? 'Saved in this browser' : 'Synced automatically', off: 'Offline: saved on this device, will sync when connected' };
  function setSync(state) { $sync.textContent = SYNC_TEXT[state]; $sync.classList.toggle('err', state === 'off'); }
  function scheduleSync() {
    clearTimeout(syncTimer);
    setSync('saving');
    syncTimer = setTimeout(() => { if (alive) ctx.sync().then(() => { if (alive && !syncTimer) setSync('ok'); }, (e) => { if (alive) { setSync('off'); say(String(e.message || e), true); } }); syncTimer = 0; }, 300);
  }
  /** Runs fn (which draws, so evaluates conditional formatting) with this sheet marked as drawing. */
  function drawing(fn) {
    try { localStorage.setItem(DRAWING_KEY, id); } catch { /* storage off: no safe mode */ }
    try { return fn(); } finally { try { if (localStorage.getItem(DRAWING_KEY) === id) localStorage.removeItem(DRAWING_KEY); } catch { /* as above */ } }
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
  function renderAll() { drawing(renderAllNow); }
  function renderAllNow() {
    $wait.hidden = !!tab;
    $grid.hidden = !tab;
    renderTabs();
    axGen++; // values, size or tab may have changed: the copy for assistive technology is built again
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
    }), h('button', { id: 'btn-addtab', type: 'button', class: 'tabadd', title: 'Add a tab', onclick: guard(addTab) }, icon('plus')),
      h('span', { class: 'grow' }),
      h('button', { id: 'zoom-ind', type: 'button', class: 'zoomind', title: 'Zoom', 'aria-label': `Zoom ${zoom}%`, 'aria-haspopup': 'menu', onclick: (ev) => openMenuAt(ev.currentTarget, zoomItems(), 'below') }, `${zoom}%`));
  }
  function renameTab(t, b) {
    const input = h('input', { type: 'text', class: 'tab-rename', value: t.name, 'aria-label': 'Tab name' });
    let done = false;
    const finish = guard((ok) => {
      if (done) return; done = true;
      if (ok && input.value.trim() !== t.name) E().sheetRenameTab(id, t.id, input.value);
      changed();
    });
    input.onkeydown = (e) => { if (isComposing(e)) return; if (e.key === 'Enter') { e.preventDefault(); finish(true); } else if (e.key === 'Escape') finish(false); };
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
        const ch = h('div', { class: 'ch' + (c >= s.c0 && c <= s.c1 ? ' sel' : ''), 'data-col': c, 'aria-hidden': c > 0 && hidC.has(c - 1) ? null : 'true' }, colName(c));
        ch.style.left = bx(c) - zoneX + 'px'; ch.style.width = offs[c + 1] - offs[c] + 'px';
        if (c > 0 && hidC.has(c - 1)) ch.append(h('button', { type: 'button', class: 'unh l', title: 'Unhide columns', 'aria-label': 'Unhide columns', 'data-unhide': 'col', 'data-at': c }, icon('show', 'ico sm')));
        chf[fi].append(ch);
      }
    }
    for (const [list, zoneY, fi] of [[fRows, 0, 0], [sRows, fh, 1]]) {
      for (const r of list) {
        const rh = h('div', { class: 'rh' + (r >= s.r0 && r <= s.r1 ? ' sel' : ''), 'data-row': r, 'aria-hidden': r > 0 && uhR.has(r - 1) ? null : 'true' }, String(r + 1));
        rh.style.top = by(r) - zoneY + 'px'; rh.style.height = rowH(r) + 'px'; rh.style.lineHeight = Math.min(rowH(r), RH * Z) + 'px';
        if (r > 0 && uhR.has(r - 1)) rh.append(h('button', { type: 'button', class: 'unh t', title: 'Unhide rows', 'aria-label': 'Unhide rows', 'data-unhide': 'row', 'data-at': r }, icon('show', 'ico sm')));
        rhf[fi].append(rh);
      }
    }
    $cells.replaceChildren(zf);
    $chF.replaceChildren(chf[0]); $chS.replaceChildren(chf[1]); $rhF.replaceChildren(rhf[0]); $rhS.replaceChildren(rhf[1]);
    place($selrect, s.r0, s.c0, s.r1, s.c1);
    const sg = rectOf(s.r0, s.c0, s.r1, s.c1);
    $fillh.style.display = sg.W > 0 && sg.H > 0 && !editing ? '' : 'none';
    $fillh.style.left = sg.L + sg.W - 4 + 'px'; $fillh.style.top = sg.T + sg.H - 4 + 'px';
    const fm = mergeOf(focus.r, focus.c);
    if (fm) place($active, fm[0], fm[1], fm[2], fm[3]); else place($active, focus.r, focus.c, focus.r, focus.c);
    drawFilterButtons([...fCols, ...sCols], [...fRows, ...sRows]);
    drawAx();
    if (editing) placeEditor();
    drawRefs();
    $fzv.style.display = fc ? 'block' : 'none'; $fzv.style.left = fw - 1 + 'px'; $fzv.style.height = bh + 'px';
    $fzh.style.display = fr ? 'block' : 'none'; $fzh.style.top = fh - 1 + 'px'; $fzh.style.width = bw + 'px';
    $grid.dataset.rendered = String(count);
  }

  /** The copy for assistive technology ($ax): the active cell's block of AX_ROWS rows by AX_COLS columns and the block
   *  on each side of it, so a move inside it changes only the active descendant and scrolling changes nothing. Built
   *  again when the active cell enters another block or a hidden line (left out otherwise), or the tab, the size, the
   *  hidden lines or a value changed (axGen, from renderAllNow: values change only when the sheet is calculated again,
   *  after a change, so RAND and NOW are not stale either). Row and column indexes count the header row and column;
   *  their text is the sheet's own. */
  const AX_ROWS = 10, AX_COLS = 5;
  let axKey = '', axGen = 0, axSel = '', axWin = [0, 0, -1, -1];
  function drawAx() {
    const br = Math.floor(focus.r / AX_ROWS), bc = Math.floor(focus.c / AX_COLS);
    const key = [tab, axGen, br, bc, size.rows, size.cols, hidR.size, hidC.size, hidR.has(focus.r) && focus.r, hidC.has(focus.c) && focus.c].join(':');
    if (key !== axKey) { axKey = key; axSel = ''; buildAx(br, bc); }
    const want = `ax-${focus.r}-${focus.c}`;
    if ($grid.getAttribute('aria-activedescendant') !== want) $grid.setAttribute('aria-activedescendant', want);
    // a range is marked selected, the other cells not selected (one cell alone is not marked: it would be said on every
    // move); only the marks that change are set
    const s = sel(), k = s.r0 === s.r1 && s.c0 === s.c1 ? '' : [s.r0, s.c0, s.r1, s.c1].join(':');
    if (k === axSel) return;
    axSel = k;
    for (const e of $ax.querySelectorAll('[aria-selected=true]')) e.setAttribute('aria-selected', 'false');
    if (!k) return;
    const [r0, c0, r1, c1] = axWin;
    for (let r = Math.max(s.r0, r0); r <= Math.min(s.r1, r1); r++) {
      for (let c = Math.max(s.c0, c0); c <= Math.min(s.c1, c1); c++) document.getElementById(`ax-${r}-${c}`)?.setAttribute('aria-selected', 'true');
    }
  }
  function buildAx(br, bc) {
    const r0 = Math.max(0, (br - 1) * AX_ROWS), r1 = Math.min(size.rows, (br + 2) * AX_ROWS) - 1;
    const c0 = Math.max(0, (bc - 1) * AX_COLS), c1 = Math.min(size.cols, (bc + 2) * AX_COLS) - 1;
    axWin = [r0, c0, r1, c1];
    const data = r1 >= r0 && c1 >= c0 ? JSON.parse(E().sheetView(id, tab, r0, r1 + 1, c0, c1 + 1)) : [];
    const rows = [], cols = [];
    for (let r = r0; r <= r1; r++) if (!hidR.has(r) || r === focus.r) rows.push(r);
    for (let c = c0; c <= c1; c++) if (!hidC.has(c) || c === focus.c) cols.push(c);
    const el = (role, attrs) => {
      const e = document.createElement('div');
      e.setAttribute('role', role);
      for (const [k, v] of Object.entries(attrs)) e.setAttribute(k, v);
      return e;
    };
    const head = el('row', { 'aria-rowindex': 1 });
    head.append(el('columnheader', { 'aria-colindex': 1 }), ...cols.map((c) => el('columnheader', { 'aria-colindex': c + 2, 'aria-colindextext': colName(c), 'aria-label': colName(c) })));
    const out = [head];
    for (const r of rows) {
      const row = el('row', { 'aria-rowindex': r + 2, 'aria-rowindextext': String(r + 1) });
      row.append(el('rowheader', { 'aria-colindex': 1, 'aria-label': String(r + 1) }));
      for (const c of cols) {
        const v = (data[r - r0] || [])[c - c0];
        const shown = v && v.d ? String(v.d) : '', at = colName(c) + (r + 1);
        row.append(el('gridcell', { id: `ax-${r}-${c}`, 'aria-colindex': c + 2, 'aria-colindextext': colName(c), 'aria-label': shown ? `${at}, ${shown}` : at, 'aria-selected': 'false' }));
      }
      out.push(row);
    }
    $ax.replaceChildren(...out);
    $grid.setAttribute('aria-rowcount', size.rows + 1); $grid.setAttribute('aria-colcount', size.cols + 1);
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
        if (!v || (!v.d && !v.f && !v.p && !v.cf)) continue;
        const x = bx(c) - zx, y = by(r) - zy, w = offs[c + 1] - offs[c], hh = rowH(r);
        const p = v.p || {};
        if (v.d || v.f || p.bg || (v.cf && v.cf.bg)) {
          let sw = w;
          // text runs on into the empty cells beside it (left aligned, not wrapped or clipped), as in other spreadsheets
          if (v.k === 's' && v.d && (!p.wr || p.wr === 'o') && (!p.ha || p.ha === 'l') && v.d.length * 7.5 * Z * ((p.fs || DEFAULT_FS) / DEFAULT_FS) + 12 > w) {
            const need = v.d.length * 7.5 * Z * ((p.fs || DEFAULT_FS) / DEFAULT_FS) + 12;
            for (let cc = c + 1; cc <= cmax && sw < need; cc++) {
              if (hidC.has(cc)) continue;
              const nv = at(r, cc);
              if (!nv || nv.d || nv.f || nv.p || nv.cf || covered(r, cc)) break;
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
    const cf = v.cf || {}; // conditional formatting: drawn over the cell's own formats, which stay as they are
    const e = document.createElement('div');
    let cls = 'c' + (v.k === 'n' ? ' num' : v.k === 'e' ? ' err' : v.k === 'b' ? ' bool' : '');
    if (toggled(v.f, 'b') || cf.b) cls += ' bold';
    if (toggled(v.f, 'i') || cf.i) cls += ' ital';
    if (p.u) cls += ' ul';
    if (p.x || cf.x) cls += ' st';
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
    const fc = isColor(cf.fc) ? cf.fc : p.fc, bg = isColor(cf.bg) ? cf.bg : p.bg;
    if (isColor(fc)) e.style.color = fc;
    else if (isColor(bg)) e.style.color = textOn(bg); // automatic text on a fill: black or white, whichever reads better
    if (isColor(bg)) e.style.background = bg;
    if (okSize(p.fs)) e.style.fontSize = (p.fs * 4) / 3 * Z + 'px';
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
  // ranges named in the formula being edited, outlined in the colour they have in the formula bar
  function drawRefs() {
    for (const b of refBoxes) b.remove();
    refBoxes = [];
    if (!editing || !size.rows) return;
    const here = (tabs.find((t) => t.id === tab)?.name || '').toLowerCase();
    for (const f of refList.slice(0, 40)) {
      if (f.sh && f.sh.toLowerCase() !== here) continue;
      const [r0, c0] = f.r, r1 = Math.min(f.r[2], size.rows - 1), c1 = Math.min(f.r[3], size.cols - 1);
      if (r0 > r1 || c0 > c1) continue;
      const b = h('div', { class: 'refbox fe-r' + f.i });
      place(b, r0, c0, r1, c1);
      $body.append(b);
      refBoxes.push(b);
    }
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
    routeSync();
  }
  /** The address bar follows the tab and the selection (replaceState, debounced in the app). */
  function routeSync() {
    const s = sel(), a1 = (r, c) => colName(c) + (r + 1);
    const range = s.r0 === s.r1 && s.c0 === s.c1 ? a1(s.r0, s.c0) : `${a1(s.r0, s.c0)}:${a1(s.r1, s.c1)}`;
    ctx.tab = tab; ctx.range = range;
    ctx.setRoute(tab, range);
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
    tabFrom = null;
    if (r >= size.rows && r < 100000) { E().sheetEnsureSize(id, tab, Math.min(100000, size.rows + MORE), size.cols); loadSize(); scheduleSync(); }
    r = clampR(r); c = clampC(c);
    if (!extend) { const m = mergeOf(r, c); if (m) { r = m[0]; c = m[1]; } }
    focus = { r, c };
    if (!extend) anchor = { r, c };
    reveal(r, c);
    render(); updateBar();
  }
  // Tab, then Enter: the next row in the column where the row's entry started, as in other spreadsheets. `tabFrom` is
  // that cell, with the tab and the cell the last Tab left the cursor on; any other move (arrows, a click, Enter, another
  // tab, a command that selects) ends it.
  let tabFrom = null;
  const tabbing = () => tabFrom && tabFrom.tab === tab && tabFrom.at.r === focus.r && tabFrom.at.c === focus.c && anchor.r === focus.r && anchor.c === focus.c;
  function tabMove(dc) {
    const from = tabbing() ? tabFrom.from : { r: focus.r, c: focus.c };
    move(0, dc);
    tabFrom = { from, tab, at: { r: focus.r, c: focus.c } };
  }
  function enterMove(dr) {
    if (dr > 0 && tabbing()) focus = { r: focus.r, c: tabFrom.from.c };
    move(dr, 0);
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
    drawRefs();
    if (!focusBar) { $editor.focus(); const n = $editor.value.length; $editor.setSelectionRange(n, n); }
  }
  function endEdit() {
    editing = null;
    $editor.style.display = 'none';
    drawRefs();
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
    if (isComposing(e)) return;
    if (e.key === 'Enter') { e.preventDefault(); const dr = e.shiftKey ? -1 : 1; guard(() => { commit(); enterMove(dr); })(); }
    else if (e.key === 'Tab') { e.preventDefault(); const dc = e.shiftKey ? -1 : 1; guard(() => { commit(); tabMove(dc); })(); }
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
    const s = sel(), hid = axis === 'row' ? uhR : hidC, vis = axis === 'row' ? hidR : hidC;
    let a = axis === 'row' ? s.r0 : s.c0, b = axis === 'row' ? s.r1 : s.c1;
    if (!hidden) { while (a > 0 && hid.has(a - 1)) a--; while (hid.has(b + 1)) b++; }
    E().sheetHide(id, tab, axis, a, b - a + 1, hidden);
    if (hidden) {
      const lim = axis === 'row' ? size.rows : size.cols;
      let n = b + 1; while (n < lim && vis.has(n)) n++;
      if (n >= lim) { n = a - 1; while (n > 0 && vis.has(n)) n--; }
      n = Math.max(0, n);
      anchor = focus = axis === 'row' ? { r: n, c: focus.c } : { r: focus.r, c: n };
    }
    changed();
  }
  function unhideRun(axis, at) {
    const hid = axis === 'row' ? uhR : hidC;
    let a = at - 1; while (a > 0 && hid.has(a - 1)) a--;
    E().sheetHide(id, tab, axis, a, at - a, false);
    changed();
  }
  const aroundHidden = (axis) => { const s = sel(), hid = axis === 'row' ? uhR : hidC, [a, b] = axis === 'row' ? [s.r0, s.r1] : [s.c0, s.c1]; for (let i = a - 1; i <= b + 1; i++) if (hid.has(i)) return true; return false; };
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
    download(fileName(`${ctx.name} - ${t ? t.name : 'sheet'}`, '.csv'), E().sheetExportCsv(id, tab), 'text/csv');
    say('Exported CSV.');
  }
  function exportXlsx() {
    download(fileName(ctx.name, '.xlsx'), E().sheetExportXlsx(id), 'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet');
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
    if (file.size > MAX_CSV_BYTES) throw new Error('That file is larger than 20 MB.');
    say(`Importing ${file.name}...`);
    tab = importCsvText(E(), id, file.name, await file.text());
    anchor = focus = { r: 0, c: 0 };
    csvInput.value = '';
    changed();
    say(`Imported ${file.name} into a new tab.`);
  }

  // ---- context menus (one component, menu.js) ----
  const plural = (n, w) => (n === 1 ? `1 ${w}` : `${n} ${w}s`);
  /** What a copy puts on the clipboard: the text (formulas as typed, as before), an HTML table with the formats for
   *  other apps, and Grid's own block (formulas, values and formats) for a paste in Grid. */
  function copyData() {
    const s = sel();
    const text = E().sheetCopy(id, tab, s.r0, s.c0, s.r1, s.c1);
    try {
      const grid = E().sheetCopyBlock(id, tab, s.r0, s.c0, s.r1, s.c1), b = JSON.parse(grid);
      return { text, grid, html: htmlFromBlock(b), block: { f: true, src: b.src, cells: b.cells } };
    } catch (e) {
      say(`Copied as text only: ${e.message || e}`, true);
      return { text, grid: '', html: '', block: null };
    }
  }
  async function copySel(cut) {
    const d = copyData();
    try {
      if (typeof ClipboardItem === 'function' && navigator.clipboard.write) {
        const item = { 'text/plain': new Blob([d.text], { type: 'text/plain' }) };
        if (d.html) item['text/html'] = new Blob([d.html], { type: 'text/html' });
        await navigator.clipboard.write([new ClipboardItem(item)]);
      } else await navigator.clipboard.writeText(d.text);
    } catch { say(`The browser blocked the clipboard here: press ${mod}${cut ? 'X' : 'C'} instead.`, true); return; }
    lastCopy = { text: d.text, block: d.block };
    if (cut) clearSel();
    say(cut ? 'Cut.' : 'Copied.');
  }
  /** Paste from a menu: `mode` all, values or formats; `transpose` swaps rows and columns. */
  async function pasteMenu(mode = 'all', transpose = false) {
    let src = null;
    try {
      if (navigator.clipboard.read) {
        src = {};
        for (const item of await navigator.clipboard.read()) {
          if (!src.html && item.types.includes('text/html')) src.html = await (await item.getType('text/html')).text();
          if (!src.text && item.types.includes('text/plain')) src.text = await (await item.getType('text/plain')).text();
        }
      } else src = { text: await navigator.clipboard.readText() };
    } catch {
      // reading was refused: what was copied on this page can still be pasted
      if (!lastCopy) { say(`The browser blocks reading the clipboard from a menu: press ${mod}V to paste${mode === 'values' ? ` (${mod}Shift+V for values only)` : ''}.`, true); return; }
      src = { text: lastCopy.text };
    }
    pasteFrom(src, mode, transpose);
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
    { id: 'mi-paste', label: 'Paste', icon: 'paste', hint: mod + 'V', run: () => pasteMenu() },
    { id: 'mi-paste-special', label: 'Paste special', icon: 'paste', sub: [
      { id: 'mi-paste-values', label: 'Paste values only', hint: mod + 'Shift+V', run: () => pasteMenu('values') },
      { id: 'mi-paste-formats', label: 'Paste format only', run: () => pasteMenu('formats') },
      { id: 'mi-paste-transposed', label: 'Paste transposed', run: () => pasteMenu('all', true) }] }];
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
      { id: 'mi-unhide-all-cols', label: 'Unhide all columns', icon: 'show', run: () => { if (editing) commit(); E().sheetHide(id, tab, 'col', 0, size.cols, false); changed(); } },
      '-',
      { id: 'mi-zoom', label: `Zoom (${zoom}%)`, icon: 'zoom', sub: zoomItems() }];
  };
  const zoomItems = () => [
    { id: 'mi-zoom-in', label: 'Zoom in', hint: mod + 'wheel up', run: () => setZoom(zoom + 10) },
    { id: 'mi-zoom-out', label: 'Zoom out', hint: mod + 'wheel down', run: () => setZoom(zoom - 10) },
    '-', ...[50, 75, 90, 100, 125, 150, 200].map((n) => ({ id: 'mi-zoom-' + n, label: tick(zoom === n, n + '%'), run: () => setZoom(n) }))];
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

  // ---- the menu bar: File, Edit, View, Insert, Format, Data, Tools, Scripts, Help (data, so more can be added) ----
  const lineOnly = (axis, from, to) => lineItems(axis).slice(from, to);
  const fileMenu = () => [
    { id: 'mi-new', label: 'New spreadsheet', icon: 'sheet', run: () => ctx.newSheet() },
    { id: 'mi-rename', label: 'Rename', icon: 'edit', run: () => startTitleEdit() },
    '-',
    { id: 'mi-csv-import', label: 'Import CSV as a new tab', icon: 'upload', run: () => csvInput.click() },
    ...(E().hasXlsx() ? [{ id: 'mi-xlsx-import', label: 'Import xlsx', icon: 'upload', run: () => xlsxInput.click() }] : []),
    '-',
    ...(E().hasXlsx() ? [{ id: 'btn-xlsx-export', label: 'Download all tabs as xlsx', icon: 'download', run: exportXlsx }] : []),
    { id: 'btn-csv-export', label: 'Download this tab as CSV', icon: 'download', run: exportCsv }];
  const editMenu = () => {
    const [cu, cr] = JSON.parse(E().sheetUndoState(id)), s = sel();
    return [
      { id: 'mi-undo', label: 'Undo', icon: 'undo', hint: mod + 'Z', disabled: !cu, run: () => undoRedo(true) },
      { id: 'mi-redo', label: 'Redo', icon: 'redo', hint: mod + 'Y', disabled: !cr, run: () => undoRedo(false) },
      '-', ...editItems(),
      { id: 'mi-selectall', label: 'Select all', hint: mod + 'A', run: selectAll },
      '-', clearItem(), ...fillItems(), ...lineOnly('row', 2, 3), ...lineOnly('col', 2, 3),
      '-', { id: 'mi-find', label: 'Find', icon: 'search', hint: mod + 'F', run: () => openFind(false) },
      { id: 'mi-replace', label: 'Find and replace', icon: 'search', hint: mod + 'H', run: () => openFind(true) }].filter(Boolean);
  };
  const insertMenu = () => [
    ...lineOnly('row', 0, 2), ...lineOnly('col', 0, 2), '-',
    { id: 'mi-tab-add', label: 'New sheet tab', icon: 'plus', run: addTab },
    { id: 'btn-rows-more', label: `Add ${MORE} more rows`, icon: 'plus', run: () => { E().sheetEnsureSize(id, tab, size.rows + MORE, size.cols); changed(); } }];
  const fontSizeItems = () => { const cur = (cell(focus.r, focus.c).p || {}).fs || DEFAULT_FS; return FONT_SIZES.map((n) => ({ id: 'mi-fs-' + n, label: tick(cur === n, String(n)), run: () => applyFormat('set:fs:' + n) })); };
  const formatMenu = () => [
    { id: 'mi-f-number', label: 'Number', icon: 'sheet', sub: numberItems() },
    { id: 'mi-f-text', label: 'Text', icon: 'bold', sub: textItems() },
    { id: 'mi-f-fontsize', label: 'Font size', icon: 'textcolor', sub: fontSizeItems() },
    '-',
    { id: 'mi-f-halign', label: 'Horizontal align', icon: 'alignleft', sub: hAlignItems() },
    { id: 'mi-f-valign', label: 'Vertical align', icon: 'valignmid', sub: vAlignItems() },
    { id: 'mi-f-wrap', label: 'Wrapping', icon: 'wrap', sub: wrapItems() },
    '-',
    { id: 'mi-f-merge', label: 'Merge cells', icon: 'merge', sub: mergeItems() },
    { id: 'mi-f-borders', label: 'Borders...', icon: 'borders', run: () => bordersPanel(document.getElementById('menu-format') || document.getElementById('btn-borders')) },
    { id: 'mi-f-cond', label: 'Conditional formatting...', icon: 'fillcolor', run: () => openCond() },
    '-', clearFmtItem()];
  const dataMenu = () => {
    const x = colName(focus.c);
    return [
      { id: 'mi-sort-az', label: `Sort sheet by column ${x}, A to Z`, icon: 'sort', run: () => sortSheet(true) },
      { id: 'mi-sort-za', label: `Sort sheet by column ${x}, Z to A`, icon: 'sort', run: () => sortSheet(false) },
      { id: 'mi-sort-range', label: 'Sort range...', icon: 'sort', run: sortDialog },
      '-',
      size.flt
        ? { id: 'mi-filter-remove', label: 'Remove filter', icon: 'filter', run: () => { E().sheetFilterClear(id, tab); changed(); } }
        : { id: 'mi-filter-create', label: 'Create a filter', icon: 'filter', run: createFilter }];
  };
  // A hosting page's link bars (evolvetech.dev adds two after the app) are hidden while a sheet is open (style.css):
  // their links are read from the page each time Help opens, one group per bar, so a self-hosted copy adds nothing.
  const pageLinks = () => ['.evolve-app-bar', '.evolve-legal-nav'].flatMap((bar) => {
    const links = [...document.querySelectorAll(bar + ' a[href]')];
    return links.length ? ['-', ...links.map((a) => ({ label: a.textContent.trim(), icon: 'link', run: () => a.click() }))] : [];
  });
  const helpMenu = () => [
    { id: 'mi-shortcuts', label: 'Keyboard shortcuts', icon: 'help', hint: mod + '/', run: shortcutsDialog },
    { id: 'mi-about', label: 'About Evolve Grid', icon: 'sheet', run: aboutDialog }, ...pageLinks()];
  const api = { id, tab: () => tab, sel: () => sel(), say, engine: E, changed: (o) => changed(o) };
  const BASE_MENUS = [
    { id: 'file', label: 'File', items: fileMenu }, { id: 'edit', label: 'Edit', items: editMenu }, { id: 'view', label: 'View', items: viewItems },
    { id: 'insert', label: 'Insert', items: insertMenu }, { id: 'format', label: 'Format', items: formatMenu }, { id: 'data', label: 'Data', items: dataMenu },
    { id: 'tools', label: 'Tools', items: () => [] }, // nothing real to put here yet: left out of the bar until there is
    { id: 'scripts', label: 'Scripts', items: () => scriptsMenu(scriptCtx) }, { id: 'help', label: 'Help', items: helpMenu }];
  function menuDefs() {
    const list = BASE_MENUS.map((m) => EXTRA_MENUS.find((x) => x.id === m.id) || m).map((m) => ({ id: m.id, label: m.label, items: () => m.items(api) }));
    for (const x of EXTRA_MENUS) {
      if (BASE_MENUS.some((m) => m.id === x.id)) continue;
      const at = list.findIndex((m) => m.id === (x.after || 'tools'));
      list.splice(at < 0 ? list.length : at + 1, 0, { id: x.id, label: x.label, items: () => x.items(api) });
    }
    return list;
  }

  // ---- file name: click to rename in place ----
  function startTitleEdit() {
    if (titleEditing) return;
    titleEditing = true;
    const input = h('input', { type: 'text', id: 'sheet-title-input', class: 'sheet-title', value: ctx.name, 'aria-label': 'Spreadsheet name', autocomplete: 'off', maxlength: '255' });
    let done = false;
    const finish = guard(async (ok) => {
      if (done) return; done = true;
      const v = input.value.trim();
      input.replaceWith($title); titleEditing = false;
      if (ok && v && v !== ctx.name) {
        try { ctx.name = await ctx.rename(v); say('Renamed.'); document.title = `${ctx.name} - Evolve Grid`; }
        catch (e) { say(/invalid name/.test(String(e.message || e)) ? 'That name is not allowed: use 1 to 255 characters and no slash.' : String(e.message || e), true); }
      }
      $title.textContent = ctx.name;
      if (alive) $grid.focus();
    });
    input.onkeydown = (ev) => { if (isComposing(ev)) return; if (ev.key === 'Enter') { ev.preventDefault(); finish(true); } else if (ev.key === 'Escape') { ev.preventDefault(); finish(false); } };
    input.onblur = () => finish(true);
    $title.replaceWith(input);
    input.focus(); input.select();
  }

  // ---- zoom: 50% to 200%, a view setting kept on this device only ----
  function setZoom(pct) {
    const next = Math.max(MIN_ZOOM, Math.min(MAX_ZOOM, Math.round(pct / 5) * 5));
    if (next === zoom) return;
    if (editing) commit();
    const k = next / zoom;
    zoom = next; Z = zoom / 100; HW = HW0 * Z; HH = HH0 * Z;
    localStorage.setItem(ZOOM_KEY, String(zoom));
    $grid.style.setProperty('--z', String(Z));
    relayout();
    $grid.scrollLeft *= k; $grid.scrollTop *= k;
    renderAll();
  }
  $grid.style.setProperty('--z', String(Z));
  $grid.addEventListener('wheel', (ev) => {
    if (!(ev.ctrlKey || ev.metaKey)) return;
    ev.preventDefault();
    setZoom(zoom + (ev.deltaY < 0 ? 10 : -10));
  }, { passive: false });

  // ---- sort ----
  const usedArea = () => JSON.parse(E().sheetUsed(id, tab));
  function doSort(r0, c0, r1, c1, key, asc, header) {
    if (editing) commit();
    const moved = E().sheetSort(id, tab, r0, c0, r1, c1, key, asc, header);
    changed();
    say(moved ? `Sorted ${plural(moved, 'row')} moved.` : 'Already in that order.');
  }
  /** Sort sheet by the column of the cursor; frozen rows are the header and stay put (as in other spreadsheets). */
  function sortSheet(asc) {
    const [nr, nc] = usedArea();
    if (!nr) { say('There is nothing to sort.', true); return; }
    if (size.fr >= nr) { say('Unfreeze the rows first: every row with data is frozen.', true); return; }
    if (focus.c >= nc) { say(`Column ${colName(focus.c)} has no data: click a column with data.`, true); return; }
    doSort(size.fr, 0, nr - 1, nc - 1, focus.c, asc, false);
  }
  function sortDialog() {
    const s = sel(), [nr, nc] = usedArea();
    const single = s.r0 === s.r1 && s.c0 === s.c1;
    const [r0, c0, r1, c1] = single ? [0, 0, Math.max(0, nr - 1), Math.max(0, nc - 1)] : [s.r0, s.c0, s.r1, s.c1];
    const key = h('select', { id: 'sort-col', 'aria-label': 'Sort by column' });
    const hdr = h('input', { type: 'checkbox', id: 'sort-header' });
    hdr.checked = size.fr > 0 && r0 === 0;
    const fill = () => {
      const head = hdr.checked ? JSON.parse(E().sheetView(id, tab, r0, r0 + 1, c0, c1 + 1))[0] || [] : [];
      key.replaceChildren(...Array.from({ length: c1 - c0 + 1 }, (_, i) => h('option', { value: String(c0 + i) }, `Column ${colName(c0 + i)}` + (head[i] && head[i].d ? ` - ${head[i].d.slice(0, 40)}` : ''))));
      key.value = String(focus.c >= c0 && focus.c <= c1 ? focus.c : c0);
    };
    hdr.onchange = fill; fill();
    const dir = (v, label, on) => h('label', {}, h('input', { type: 'radio', name: 'sort-dir', id: 'sort-' + v, value: v, checked: on }), label);
    const body = h('div', {},
      h('p', { class: 'muted' }, `Range ${colName(c0)}${r0 + 1}:${colName(c1)}${r1 + 1}. Cells move with their formats; blank cells go last.`),
      h('div', { class: 'row' }, h('label', {}, hdr, 'Data has a header row')),
      h('div', { class: 'row' }, h('label', { for: 'sort-col' }, 'Sort by'), key),
      h('div', { class: 'row' }, dir('az', 'A to Z', true), dir('za', 'Z to A', false)));
    modal('Sort range', body, [{ label: 'Cancel' }, { id: 'sort-go', label: 'Sort', primary: true, run: () => { guard(() => doSort(r0, c0, r1, c1, Number(key.value), body.querySelector('#sort-az').checked, hdr.checked))(); } }], { id: 'sort-dialog' });
  }

  // ---- filter: per-column conditions on a header row. It hides rows in the view only, and it syncs with the sheet. ----
  function createFilter() {
    const s = sel();
    let hdr = s.r0, a = s.c0, b = s.c1;
    if (s.r0 === s.r1 && s.c0 === s.c1) { const g = JSON.parse(E().sheetRegion(id, tab, focus.r, focus.c)); hdr = g[0]; a = g[1]; b = g[3]; }
    E().sheetFilterSet(id, tab, hdr, a, b);
    changed();
  }
  const COND_KINDS = [['', 'None'], ['em', 'Is empty'], ['nm', 'Is not empty'], ['ct', 'Text contains'], ['nc', 'Text does not contain'], ['bw', 'Text starts with'], ['ew', 'Text ends with'], ['eq', 'Text is exactly']];
  function filterPanel(col, anchorEl) {
    const info = JSON.parse(E().sheetFilterInfo(id, tab));
    if (!info) return;
    const cur = (info.conds.find((x) => x[0] === col) || [0, ''])[1];
    const [vals, more] = JSON.parse(E().sheetFilterValues(id, tab, col));
    let picked = null;
    if (cur.startsWith('in:')) { try { picked = new Set(JSON.parse(cur.slice(3))); } catch { picked = null; } }
    const kind = h('select', { id: 'flt-kind', 'aria-label': 'Filter by condition' }, COND_KINDS.map(([v, l]) => h('option', { value: v }, l)));
    const text = h('input', { type: 'text', id: 'flt-text', 'aria-label': 'Condition text', autocomplete: 'off' });
    const k0 = cur.split(':')[0];
    if (cur && k0 !== 'in') { kind.value = k0; text.value = cur.slice(k0.length + 1); }
    const boxes = vals.map(([v, n]) => {
      const cb = h('input', { type: 'checkbox', class: 'flt-val', 'data-v': v });
      cb.checked = picked ? picked.has(v) : true;
      return h('label', {}, cb, h('span', { class: 'v' }, v === '' ? '(Blanks)' : v), h('span', { class: 'n' }, String(n)));
    });
    const setAll = (on) => { for (const b of list.querySelectorAll('.flt-val')) b.checked = on; };
    const list = h('div', { class: 'vals', id: 'flt-vals', role: 'group', 'aria-label': 'Values' }, boxes);
    const apply = guard(() => {
      let c = '';
      if (kind.value) c = ['em', 'nm'].includes(kind.value) ? kind.value + ':' : (text.value ? `${kind.value}:${text.value}` : '');
      else {
        const all = [...list.querySelectorAll('.flt-val')];
        const on = all.filter((b) => b.checked).map((b) => b.dataset.v);
        if (on.length !== all.length || more) c = 'in:' + JSON.stringify(on);
        if (more && on.length === all.length) c = '';
      }
      closePanel();
      E().sheetFilterCondition(id, tab, col, c);
      changed();
    });
    const sortBy = (asc) => guard(() => { closePanel(); const g = JSON.parse(E().sheetRegion(id, tab, info.range[0], col)); doSort(g[0], info.range[1], g[2], info.range[2], col, asc, true); });
    const box = h('div', { class: 'filterbox', 'aria-label': `Filter column ${colName(col)}` },
      h('div', { class: 'row' }, h('button', { type: 'button', id: 'flt-az', onclick: sortBy(true) }, icon('sort'), 'Sort A to Z'), h('button', { type: 'button', id: 'flt-za', onclick: sortBy(false) }, 'Z to A')),
      h('div', { class: 'row' }, kind, text),
      h('div', { class: 'row' }, h('strong', {}, 'Values'), h('button', { type: 'button', id: 'flt-all', onclick: () => setAll(true) }, 'Select all'), h('button', { type: 'button', id: 'flt-none', onclick: () => setAll(false) }, 'Clear')),
      list,
      more ? h('p', { class: 'muted' }, `Showing the first ${MAX_FILTER_VALUES} values; use a condition for the rest.`) : '',
      h('div', { class: 'row' }, h('button', { type: 'button', id: 'flt-ok', class: 'primary', onclick: apply }, 'OK'), h('button', { type: 'button', id: 'flt-reset', onclick: guard(() => { closePanel(); E().sheetFilterCondition(id, tab, col, ''); changed(); }) }, 'Show all')));
    text.onkeydown = (ev) => { if (!isComposing(ev) && ev.key === 'Enter') { ev.preventDefault(); apply(); } };
    openPanel(anchorEl, box);
  }
  /** The filter buttons in the header row of the filter. */
  function drawFilterButtons(cols, rows) {
    $fbtns.replaceChildren();
    if (!size.flt) return;
    const [hr, a, b] = size.flt;
    if (hidR.has(hr) || !rows.includes(hr)) return;
    const frag = document.createDocumentFragment();
    for (const c of cols) {
      if (c < a || c > b) continue;
      const g = rectOf(hr, c, hr, c);
      if (g.W < 30 || g.H < 12) continue;
      const on = size.fcols.includes(c);
      const bt = h('button', { type: 'button', class: 'fbtn' + (on ? ' on' : ''), 'data-col': c, title: `Filter column ${colName(c)}`, 'aria-label': `Filter column ${colName(c)}`, 'aria-haspopup': 'dialog', onclick: guard((ev) => filterPanel(c, ev.currentTarget)) }, icon('filter', 'ico sm'));
      bt.style.left = g.L + g.W - 22 + 'px'; bt.style.top = g.T + Math.max(1, (g.H - 18) / 2) + 'px';
      frag.append(bt);
    }
    $fbtns.append(frag);
  }

  // ---- find and replace ----
  let findBox = null;
  function openFind(withReplace) {
    if (findBox) { (withReplace ? findBox.r : findBox.q).focus(); (withReplace ? findBox.r : findBox.q).select(); return; }
    if (condBox) condBox.close();
    closePanel(); closeMenu();
    const q = h('input', { type: 'text', id: 'find-q', 'aria-label': 'Find', autocomplete: 'off', spellcheck: 'false' });
    const r = h('input', { type: 'text', id: 'find-r', 'aria-label': 'Replace with', autocomplete: 'off', spellcheck: 'false' });
    const chk = (idv, label) => h('label', {}, h('input', { type: 'checkbox', id: idv }), label);
    const scope = h('select', { id: 'find-scope', 'aria-label': 'Search in' }, h('option', { value: 'tab' }, 'This tab'), h('option', { value: 'all' }, 'All tabs'));
    const count = h('span', { id: 'find-count', class: 'count', role: 'status' });
    const $ = (sel) => el.querySelector(sel);
    // `quick`: a search as you type, which gives up on a large sheet (Enter, Next and Previous search everything)
    const opts = (quick = false) => JSON.stringify({ case: $('#find-case').checked, whole: $('#find-whole').checked, formulas: $('#find-formulas').checked, quick });
    const scopeTab = () => (scope.value === 'all' ? '' : tab);
    const note = (t, bad = false) => { count.textContent = t; count.classList.toggle('err', bad); };
    const search = (quick = false) => {
      try { return JSON.parse(E().sheetFind(id, scopeTab(), q.value, opts(quick))); } catch (e) { note(String(e.message || e), true); return null; }
    };
    const order = (t, rr, cc) => [tabs.findIndex((x) => x.id === t), rr, cc];
    const before = (a, b) => a[0] - b[0] || a[1] - b[1] || a[2] - b[2];
    function go(hit) {
      if (editing) commit();
      if (hit.tab !== tab) { tab = hit.tab; $grid.scrollTop = 0; $grid.scrollLeft = 0; loadSize(); renderAll(); }
      select(hit.r, hit.c);
    }
    /** Moves to the next (or previous) match after the cursor; `inclusive`: a match under the cursor counts. */
    function step(dir, inclusive = false, quick = false) {
      if (!q.value) { note(''); return; }
      const res = search(quick); if (!res) return;
      if (res.large) { note('Large sheet: press Enter to search'); return; }
      const n = res.hits.length, more = res.more ? '+' : '';
      if (!n) { note('No matches'); return; }
      const here = order(tab, focus.r, focus.c), keyed = res.hits.map((x) => order(x.tab, x.r, x.c));
      let at;
      if (dir > 0) { at = keyed.findIndex((k) => (inclusive ? before(k, here) >= 0 : before(k, here) > 0)); if (at < 0) at = 0; }
      else { at = -1; keyed.forEach((k, i) => { if (before(k, here) < 0) at = i; }); if (at < 0) at = n - 1; }
      go(res.hits[at]);
      note(`${at + 1} of ${n}${more}`);
    }
    // what a replacement left alone, and why (never silently: see `replace` in core/src/sheet/data.rs)
    const leftAlone = (out) => [
      out.skipped && `${out.skipped} formula result${out.skipped === 1 ? '' : 's'} (tick "Search within formulas")`,
      out.shown && `${out.shown} match${out.shown === 1 ? '' : 'es'} only in a number or date format`,
      out.long && `${out.long} cell${out.long === 1 ? '' : 's'} over 50,000 characters`].filter(Boolean).join('; ');
    const replace = guard((all) => {
      if (!q.value) return;
      if (all) {
        const out = JSON.parse(E().sheetReplace(id, scopeTab(), q.value, r.value, opts(), '', 0, 0));
        changed();
        const left = leftAlone(out);
        note(out.replaced ? `Replaced ${out.replaced}` + (left ? `; left alone: ${left}` : '') : (left ? `Nothing replaced; left alone: ${left}` : 'No matches'), !out.replaced && !!left);
        return;
      }
      const res = search(); if (!res) return;
      const hit = res.hits.find((x) => x.tab === tab && x.r === focus.r && x.c === focus.c);
      if (!hit) { step(1, true); return; }
      const out = JSON.parse(E().sheetReplace(id, scopeTab(), q.value, r.value, opts(), tab, hit.r, hit.c));
      changed();
      step(1);
      if (!out.replaced) note((count.textContent ? count.textContent + '. ' : '') + (leftAlone(out) ? `Left alone: ${leftAlone(out)}` : 'Nothing to replace'), true);
    });
    let timer = 0;
    q.oninput = () => { clearTimeout(timer); timer = setTimeout(() => guard(step)(1, true, true), 200); };
    const close = () => { clearTimeout(timer); el.remove(); findBox = null; document.removeEventListener('keydown', onEsc, true); if (alive) $grid.focus(); };
    const onEsc = (ev) => { if (ev.key === 'Escape' && el.contains(document.activeElement)) { ev.preventDefault(); ev.stopPropagation(); close(); } };
    for (const i of [q, r]) i.onkeydown = (ev) => { if (!isComposing(ev) && ev.key === 'Enter') { ev.preventDefault(); if (i === q) guard(step)(ev.shiftKey ? -1 : 1); else replace(false); } };
    const b = (idv, label, fn) => h('button', { type: 'button', id: idv, onclick: guard(fn) }, label);
    const el = h('div', { id: 'findbox', class: 'findbox', role: 'dialog', 'aria-label': 'Find and replace' },
      h('div', { class: 'ttl' }, h('span', {}, 'Find and replace'), h('button', { type: 'button', id: 'find-close', class: 'iconbtn', title: 'Close (Esc)', 'aria-label': 'Close', onclick: close }, icon('close'))),
      h('div', { class: 'row' }, q), h('div', { class: 'row' }, r),
      h('div', { class: 'row' }, scope),
      h('div', { class: 'row' }, chk('find-case', 'Match case'), chk('find-whole', 'Match entire cell'), chk('find-formulas', 'Search within formulas')),
      h('div', { class: 'row' }, b('find-prev', 'Previous', () => step(-1)), b('find-next', 'Next', () => step(1)), count),
      h('div', { class: 'row' }, b('find-replace', 'Replace', () => replace(false)), b('find-replace-all', 'Replace all', () => replace(true))));
    for (const x of el.querySelectorAll('input[type=checkbox], select')) x.onchange = () => guard(step)(1, true, true);
    document.addEventListener('keydown', onEsc, true);
    findBox = { el, q, r, close };
    root.append(el);
    q.focus();
    if (withReplace) r.focus();
  }

  // ---- conditional formatting: rules per range, in order; the first that matches a cell formats it ----
  // [kind, label, values it takes, placeholder]
  // why a rule is not shown (cond.rs plan())
  const CF_WHY = { cells: 'not shown: too many cells', cost: 'not shown: too expensive', many: 'not shown: over 100 rules', gone: 'its cells were deleted', paused: 'paused' };
  const CF_KINDS = [['em', 'Is empty', 0], ['ne', 'Is not empty', 0], ['tc', 'Text contains', 1, 'text'], ['tb', 'Text starts with', 1, 'text'],
    ['te', 'Text ends with', 1, 'text'], ['tq', 'Text is exactly', 1, 'text'], ['gt', 'Greater than', 1, 'number'], ['lt', 'Less than', 1, 'number'],
    ['bt', 'Between', 2, 'number'], ['eq', 'Equal to', 1, 'number'], ['db', 'Date is before', 1, 'YYYY-MM-DD'], ['da', 'Date is after', 1, 'YYYY-MM-DD'],
    ['fx', 'Custom formula is', 1, 'e.g. =$B1>0 (written for the top left cell)'], ['cs', 'Colour scale', 0]];
  let condBox = null;
  function openCond() {
    if (condBox) { condBox.el.querySelector('button')?.focus(); return; }
    if (findBox) findBox.close();
    closePanel(); closeMenu();
    if (editing) commit();
    const el = h('div', { id: 'condbox', class: 'findbox condbox', role: 'dialog', 'aria-label': 'Conditional formatting' });
    const close = () => { el.remove(); condBox = null; document.removeEventListener('keydown', onEsc, true); if (alive) $grid.focus(); };
    // Esc closes an open colour palette first (it is registered later, so this runs first and sees it)
    const onEsc = (ev) => { if (ev.key === 'Escape' && el.contains(document.activeElement) && !document.querySelector('.panel')) { ev.preventDefault(); ev.stopPropagation(); close(); } };
    const head = (title) => h('div', { class: 'ttl' }, h('span', {}, title), h('button', { type: 'button', id: 'cf-close', class: 'iconbtn', title: 'Close (Esc)', 'aria-label': 'Close', onclick: close }, icon('close')));
    const b = (idv, label, fn, extra = {}) => h('button', { type: 'button', id: idv, onclick: guard(fn), ...extra }, label);
    const kindOf = (k) => CF_KINDS.find((x) => x[0] === k) || CF_KINDS[0];
    const describe = (r) => { const k = kindOf(r.k); return k[0] === 'bt' ? `${k[1]} ${r.a} and ${r.b}` : k[2] ? `${k[1]} ${r.a}` : k[1]; };
    const preview = (r) => {
      const e = h('span', { class: 'cfprev', 'aria-hidden': 'true' }, r.k === 'cs' ? '' : 'Aa');
      const cs = (r.cs || []).filter(isColor);
      if (r.k === 'cs' && cs.length >= 2) e.style.backgroundImage = `linear-gradient(90deg, ${cs.join(', ')})`;
      if (isColor(r.bg)) e.style.background = r.bg;
      if (isColor(r.fc)) e.style.color = r.fc;
      else if (isColor(r.bg)) e.style.color = textOn(r.bg);
      if (r.fb) e.style.fontWeight = '700';
      if (r.fi) e.style.fontStyle = 'italic';
      if (r.st) e.style.textDecoration = 'line-through';
      return e;
    };
    const after = () => { changed(); showList(); };
    function showList() {
      const rules = JSON.parse(E().sheetCondRules(id, tab));
      const list = rules.map((r, i) => h('div', { class: 'cfrule', 'data-id': r.id },
        preview(r),
        h('button', { type: 'button', class: 'cfdesc', title: r.range ? 'Edit this rule' : 'Its cells were deleted: give it a new range or delete it', onclick: guard(() => showForm(r)) }, h('b', {}, r.range || '(no cells)'), ' ', describe(r), CF_WHY[r.why] ? ` (${CF_WHY[r.why]})` : ''),
        h('button', { type: 'button', class: 'iconbtn', title: 'Move up', 'aria-label': 'Move up', disabled: i === 0, onclick: guard(() => { E().sheetCondMove(id, tab, r.id, true); after(); }) }, icon('up')),
        h('button', { type: 'button', class: 'iconbtn', title: 'Move down', 'aria-label': 'Move down', disabled: i === rules.length - 1, onclick: guard(() => { E().sheetCondMove(id, tab, r.id, false); after(); }) }, icon('down')),
        h('button', { type: 'button', class: 'iconbtn', title: 'Delete this rule', 'aria-label': 'Delete this rule', onclick: guard(() => { E().sheetCondDelete(id, tab, r.id); after(); }) }, icon('trash'))));
      el.replaceChildren(head('Conditional formatting'),
        rulesPaused ? h('div', { class: 'cfpaused' }, h('p', {}, 'Rules are paused: this sheet did not finish opening last time. Delete or fix the rule that is too slow, then turn them back on.'),
          b('cf-resume', 'Turn rules back on', () => { rulesPaused = false; E().sheetRulesOff(id, false); after(); })) : '',
        rules.length ? h('div', { class: 'cflist' }, list) : h('p', { class: 'muted' }, 'No rules on this tab yet.'),
        rules.length > 1 ? h('p', { class: 'muted small' }, 'The first rule that matches a cell formats it.') : '',
        h('div', { class: 'row' }, b('cf-add', 'Add a rule', () => showForm(null), { class: 'primary' })));
      el.querySelector('#cf-add').focus();
    }
    function showForm(r) {
      const s = sel(), a1 = (rr, cc) => colName(cc) + (rr + 1);
      const rule = r ? { ...r, cs: [...(r.cs || [])] } : { range: s.r0 === s.r1 && s.c0 === s.c1 ? a1(s.r0, s.c0) : `${a1(s.r0, s.c0)}:${a1(s.r1, s.c1)}`, k: 'gt', a: '', b: '', fc: '', bg: '#fce8b2', fb: false, fi: false, st: false, cs: [] };
      if (rule.cs.length < 2) rule.cs = ['#ffffff', '#57bb8a'];
      const input = (idv, label, value) => h('input', { type: 'text', id: idv, 'aria-label': label, value: value || '', autocomplete: 'off', spellcheck: 'false' });
      const range = input('cf-range', 'Apply to range', rule.range);
      const kind = h('select', { id: 'cf-kind', 'aria-label': 'Condition' }, CF_KINDS.map(([k, l]) => h('option', { value: k }, l)));
      kind.value = rule.k;
      const va = input('cf-a', 'Value', rule.a), vb = input('cf-b', 'Second value', rule.b);
      const colour = (idv, label, reset, get, set) => {
        const sw = h('span', { class: 'swatch' });
        const paint = () => { sw.style.background = get() || ''; sw.classList.toggle('none', !get()); };
        const btn2 = h('button', { type: 'button', id: idv, class: 'palbtn', onclick: guard(() => openPalette(btn2, { title: label, current: get(), resetLabel: reset, onPick: (c) => { set(c); paint(); } })) }, label + ' ', sw);
        paint();
        return btn2;
      };
      const flag = (idv, label, on) => { const c = h('input', { type: 'checkbox', id: idv }); c.checked = !!on; return [c, h('label', {}, c, label)]; };
      const [fb, fbL] = flag('cf-bold', 'Bold', rule.fb), [fi, fiL] = flag('cf-italic', 'Italic', rule.fi), [st, stL] = flag('cf-strike', 'Strikethrough', rule.st);
      const [mid, midL] = flag('cf-mid', 'Middle colour', rule.cs.length === 3);
      const lo = rule.cs[0], md = rule.cs.length === 3 ? rule.cs[1] : '#ffd666', hi = rule.cs[rule.cs.length - 1];
      const scale = { lo, md, hi };
      const fmtRow = h('div', { class: 'row' }, colour('cf-fc', 'Text', 'Automatic', () => rule.fc, (c) => { rule.fc = c; }), colour('cf-bg', 'Fill', 'No fill', () => rule.bg, (c) => { rule.bg = c; }));
      const flagRow = h('div', { class: 'row' }, fbL, fiL, stL);
      const scaleRow = h('div', { class: 'row' }, colour('cf-lo', 'Lowest', 'White', () => scale.lo, (c) => { scale.lo = c || '#ffffff'; }),
        colour('cf-md', 'Middle', 'Yellow', () => scale.md, (c) => { scale.md = c || '#ffd666'; }), colour('cf-hi', 'Highest', 'Green', () => scale.hi, (c) => { scale.hi = c || '#57bb8a'; }), midL);
      const sync = () => {
        const k = kindOf(kind.value);
        va.hidden = k[2] < 1; vb.hidden = k[2] < 2;
        va.placeholder = k[3] || ''; vb.placeholder = k[3] || '';
        const cs = k[0] === 'cs';
        fmtRow.hidden = cs; flagRow.hidden = cs; scaleRow.hidden = !cs;
        scaleRow.querySelector('#cf-md').hidden = !mid.checked;
      };
      kind.onchange = sync; mid.onchange = sync;
      const save = guard(() => {
        const k = kindOf(kind.value);
        const out = { id: r ? r.id : '', range: range.value.trim(), k: k[0] };
        if (k[2] >= 1) out.a = va.value.trim();
        if (k[2] >= 2) out.b = vb.value.trim();
        if (k[0] === 'cs') out.cs = mid.checked ? [scale.lo, scale.md, scale.hi] : [scale.lo, scale.hi];
        else Object.assign(out, { fc: rule.fc || null, bg: rule.bg || null, fb: fb.checked, fi: fi.checked, st: st.checked });
        E().sheetCondSet(id, tab, JSON.stringify(out));
        after();
      });
      for (const i of [range, va, vb]) i.onkeydown = (ev) => { if (!isComposing(ev) && ev.key === 'Enter') { ev.preventDefault(); save(); } };
      el.replaceChildren(head(r ? 'Edit rule' : 'New rule'),
        h('label', { class: 'cflab', for: 'cf-range' }, 'Apply to range'), h('div', { class: 'row' }, range),
        h('label', { class: 'cflab', for: 'cf-kind' }, 'Format cells if'), h('div', { class: 'row' }, kind), h('div', { class: 'row' }, va, vb),
        h('label', { class: 'cflab' }, 'Formatting'), fmtRow, flagRow, scaleRow,
        h('div', { class: 'row' }, b('cf-save', 'Save', save, { class: 'primary' }), b('cf-cancel', 'Cancel', showList)));
      sync();
      range.focus(); range.select();
    }
    document.addEventListener('keydown', onEsc, true);
    condBox = { el, close };
    root.append(el);
    showList();
  }

  // ---- Share, shortcuts, about ----
  function copyLink() {
    const url = ctx.link();
    const fallback = () => {
      const t = h('input', { type: 'text', id: 'share-link', value: url, readonly: true, 'aria-label': 'Link to this spreadsheet' });
      document.querySelector('.sharebox').append(t); t.focus(); t.select();
      let ok = false; try { ok = document.execCommand('copy'); } catch { ok = false; }
      say(ok ? 'Link copied.' : 'Copy the selected link.');
    };
    if (navigator.clipboard && navigator.clipboard.writeText) navigator.clipboard.writeText(url).then(() => say('Link copied.'), fallback);
    else fallback();
  }
  function sharePanel(anchorEl) {
    const hasX = E().hasXlsx();
    const where = ctx.mode === 'local' ? 'opens in this browser' : 'opens on your own devices';
    const box = h('div', { class: 'sharebox', 'aria-label': 'Share' },
      h('h3', {}, 'Download a copy'),
      h('div', { class: 'pair' },
        hasX ? h('button', { type: 'button', id: 'share-xlsx', onclick: guard(() => { closePanel(); exportXlsx(); }) }, icon('download'), 'Excel (.xlsx)') : '',
        h('button', { type: 'button', id: 'share-csv', onclick: guard(() => { closePanel(); exportCsv(); }) }, icon('download'), 'CSV (this tab)')),
      h('h3', {}, 'Your devices'),
      ctx.mode === 'local'
        ? h('p', { id: 'share-local-note', class: 'muted' }, 'This spreadsheet is only in this browser. To open it on other devices you need a node: use "Move to a node" in your drive first.')
        : h('button', { type: 'button', id: 'share-devices', onclick: guard(() => { closePanel(); destroy(); ctx.showDevices(); }) }, icon('devices'), 'Manage your devices'),
      h('h3', {}, 'Link'),
      h('button', { type: 'button', id: 'share-copylink', onclick: guard(copyLink) }, icon('link'), `Copy link - ${where}`));
    openPanel(anchorEl, box);
  }
  function shortcutsDialog() {
    const body = h('div', { class: 'keys-wrap' }, SHORTCUTS.map(([g, rows]) => [h('div', { class: 'shortcut-group' }, g), h('table', { class: 'keys' }, h('tbody', {}, rows.map(([a, k]) => h('tr', {}, h('td', {}, a), h('td', {}, h('kbd', {}, k))))))]));
    modal('Keyboard shortcuts', body, [{ id: 'keys-close', label: 'Close', primary: true }], { id: 'shortcuts-dialog' });
  }
  function aboutDialog() {
    modal('About Evolve Grid', h('div', {}, h('p', {}, 'Evolve Grid is the spreadsheet in Evolve Drive.'), h('p', { class: 'muted' }, 'Your spreadsheets are encrypted on your own devices before they sync; a node only stores what it cannot read. Open source under the Apache-2.0 licence.')),
      [{ id: 'about-close', label: 'Close', primary: true }], { id: 'about-dialog' });
  }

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
  // dragging the selection by its border moves it (Ctrl, Alt or Option: copies it); the square at its corner fills
  let drag = null; // { kind: 'move' | 'fill', s, x0, y0, moved, to, ... }
  /** Is the pointer on the inner edge of the selection (3 pixels inside it)? Never outside it, so a drag that starts in
   *  a neighbouring cell always selects. */
  function onBorder(ev) {
    if (editing || painting || ev.shiftKey) return false;
    const s = sel(), g = rectOf(s.r0, s.c0, s.r1, s.c1);
    if (!(g.W > 0 && g.H > 0)) return false;
    const b = $body.getBoundingClientRect(), x = ev.clientX - b.left, y = ev.clientY - b.top, k = 3;
    if (x < g.L || x >= g.L + g.W || y < g.T || y >= g.T + g.H) return false;
    const p = cellAt(ev);
    if (p.r < s.r0 || p.r > s.r1 || p.c < s.c0 || p.c > s.c1) return false;
    return x - g.L < k || g.L + g.W - x <= k || y - g.T < k || g.T + g.H - y <= k;
  }
  const showGhost = (t, copy = false) => {
    $ghost.classList.toggle('copy', copy);
    if (t) place($ghost, t.r0, t.c0, t.r1, t.c1); else $ghost.style.display = 'none';
  };
  function dragMove(ev) {
    if (!drag.moved && Math.hypot(ev.clientX - drag.x0, ev.clientY - drag.y0) < 4) return;
    drag.moved = true;
    const p = cellAt(ev), s = drag.s;
    if (drag.kind === 'move') {
      const hh = s.r1 - s.r0, w = s.c1 - s.c0;
      const r0 = Math.max(0, Math.min(size.rows - 1 - hh, p.r - drag.gr)), c0 = Math.max(0, Math.min(size.cols - 1 - w, p.c - drag.gc));
      drag.to = { r0, c0, r1: r0 + hh, c1: c0 + w };
      drag.copy = ev.ctrlKey || ev.altKey || ev.metaKey;
      showGhost(drag.to, drag.copy);
      return;
    }
    // fill: the way the pointer is furthest outside the selection
    const g = rectOf(s.r0, s.c0, s.r1, s.c1), b = $body.getBoundingClientRect(), x = ev.clientX - b.left, y = ev.clientY - b.top;
    const out = [[y - g.T - g.H, 'down'], [g.T - y, 'up'], [x - g.L - g.W, 'right'], [g.L - x, 'left']].sort((a1, a2) => a2[0] - a1[0])[0];
    const t = out[0] <= 0 ? null : { down: { ...s, r1: Math.max(s.r1, p.r) }, up: { ...s, r0: Math.min(s.r0, p.r) }, right: { ...s, c1: Math.max(s.c1, p.c) }, left: { ...s, c0: Math.min(s.c0, p.c) } }[out[1]];
    drag.to = t && (t.r0 !== s.r0 || t.r1 !== s.r1 || t.c0 !== s.c0 || t.c1 !== s.c1) ? t : null;
    showGhost(drag.to);
  }
  function dragEnd(ev) {
    const d = drag;
    drag = null;
    showGhost(null);
    const s = d.s, t = d.to;
    if (!d.moved) { if (d.kind === 'move') { const p = cellAt(ev); select(p.r, p.c); } return; } // a click on the border selects as usual
    if (!t) return;
    if (d.kind === 'move') {
      if (t.r0 === s.r0 && t.c0 === s.c0) return;
      if (ev.ctrlKey || ev.altKey || ev.metaKey) {
        const b = JSON.parse(E().sheetCopyBlock(id, tab, s.r0, s.c0, s.r1, s.c1));
        E().sheetPasteBlock(id, tab, t.r0, t.c0, JSON.stringify({ f: true, src: b.src, cells: b.cells }), 'all', false);
      } else E().sheetMoveBlock(id, tab, s.r0, s.c0, s.r1, s.c1, t.r0, t.c0);
    } else E().sheetFillTo(id, tab, s.r0, s.c0, s.r1, s.c1, t.r0, t.c0, t.r1, t.c1);
    anchor = { r: t.r0, c: t.c0 }; focus = { r: t.r1, c: t.c1 };
    changed();
  }
  /** Double-click on the fill square: fill down as far as the data in the column beside it goes. */
  function fillDownToData() {
    if (editing) commit();
    const s = sel();
    let last = s.r1;
    for (const c of [s.c0 - 1, s.c1 + 1]) {
      if (c < 0 || c >= size.cols || last > s.r1) continue;
      const below = JSON.parse(E().sheetView(id, tab, s.r1 + 1, Math.min(size.rows, s.r1 + 1 + 10000), c, c + 1));
      let r = s.r1;
      for (const line of below) { if (!line[0] || line[0].i === '') break; r++; }
      last = r;
    }
    if (last === s.r1) { say('There is no data beside it to fill down to.'); return; }
    E().sheetFillTo(id, tab, s.r0, s.c0, s.r1, s.c1, s.r0, s.c0, last, s.c1);
    anchor = { r: s.r0, c: s.c0 }; focus = { r: last, c: s.c1 };
    changed();
  }
  $fillh.addEventListener('mousedown', guard((ev) => {
    if (ev.button !== 0) return;
    ev.preventDefault(); ev.stopPropagation();
    if (editing) commit();
    drag = { kind: 'fill', s: sel(), x0: ev.clientX, y0: ev.clientY, moved: false, to: null };
    $grid.focus();
  }));
  $fillh.addEventListener('dblclick', guard((ev) => { ev.stopPropagation(); fillDownToData(); }));
  $body.addEventListener('mousedown', guard((ev) => {
    if (ev.target === $editor || ev.target === $fillh) return;
    if (ev.button !== 0) return;
    ev.preventDefault();
    if (editing) commit();
    const p = cellAt(ev);
    if (onBorder(ev)) {
      const s = sel();
      drag = { kind: 'move', s, x0: ev.clientX, y0: ev.clientY, moved: false, to: null, gr: Math.max(0, Math.min(p.r, s.r1) - s.r0), gc: Math.max(0, Math.min(p.c, s.c1) - s.c0) };
      $grid.focus();
      return;
    }
    select(p.r, p.c, ev.shiftKey);
    $grid.focus();
    dragging = true;
  }));
  $body.addEventListener('mousemove', (ev) => { if (!drag && !dragging) $body.style.cursor = onBorder(ev) ? 'move' : ''; });
  $body.addEventListener('dblclick', guard((ev) => { if (ev.target !== $editor && ev.target !== $fillh) beginEdit(null); }));
  const onMove = guard((ev) => {
    if (drag) { dragMove(ev); return; }
    if (dragging) { const p = cellAt(ev); if (p.r !== focus.r || p.c !== focus.c) select(p.r, p.c, true); }
  });
  const onUp = guard((ev) => {
    if (drag) { dragEnd(ev); return; }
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
    const s = sel();
    if (!ev.shiftKey && s.c0 === 0 && s.c1 === size.cols - 1 && r >= s.r0 && r <= s.r1) { startLineDrag('row', s.r0, s.r1, r, ev); return; }
    anchor = ev.shiftKey ? anchor : { r, c: 0 }; focus = { r, c: size.cols - 1 }; if (!ev.shiftKey) anchor = { r, c: 0 };
    $grid.focus(); render(); updateBar();
  }));
  $colhead.addEventListener('mousedown', guard((ev) => {
    const t = ev.target.closest('.ch'); if (!t || ev.button || ev.target.closest('.unh')) return;
    ev.preventDefault(); if (editing) commit();
    const c = Number(t.dataset.col);
    const rect = t.getBoundingClientRect();
    if (rect.right - ev.clientX <= 5) { startResize(c, ev.clientX); return; }
    const s = sel();
    if (!ev.shiftKey && s.r0 === 0 && s.r1 === size.rows - 1 && c >= s.c0 && c <= s.c1) { startLineDrag('col', s.c0, s.c1, c, ev); return; }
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
    for (let i = 0; i < size.cols; i++) offs.push(offs[i] + (hidC.has(i) ? 0 : size.widths[i] * Z));
    for (let i = 0; i < size.rows; i++) roff.push(roff[i] + (hidR.has(i) ? 0 : (custom.get(i) ?? RH) * Z));
    FW = offs[size.fc]; FH = roff[size.fr];
  }
  /** Dragging the header of selected whole rows (or columns) moves them; a line shows where they go. A click without a
   *  drag selects just the line under the pointer, as before. */
  function startLineDrag(axis, a, b, at, ev0) {
    const row = axis === 'row', n = b - a + 1, total = row ? size.rows : size.cols;
    let gap = -1, moved = false;
    const move = guard((ev) => {
      if (!moved && Math.abs(row ? ev.clientY - ev0.clientY : ev.clientX - ev0.clientX) < 4) return;
      moved = true;
      const p = cellAt(ev), k = row ? p.r : p.c, box = $body.getBoundingClientRect();
      const start = row ? by(k) : bx(k), len = row ? rowH(k) : offs[k + 1] - offs[k], pos = row ? ev.clientY - box.top : ev.clientX - box.left;
      const g = pos - start > len / 2 ? k + 1 : k;
      gap = g >= a && g <= b + 1 ? -1 : g;
      if (gap < 0) { showGhost(null); return; }
      const edgeAt = gap < total ? (row ? by(gap) : bx(gap)) : (row ? by(total - 1) + rowH(total - 1) : bx(total - 1) + offs[total] - offs[total - 1]);
      $ghost.classList.remove('copy');
      if (row) setBox($ghost, 0, edgeAt - 1, $body.clientWidth, 3); else setBox($ghost, edgeAt - 1, 0, 3, $body.clientHeight);
      $ghost.style.display = '';
    });
    const up = guard(() => {
      document.removeEventListener('mousemove', move); document.removeEventListener('mouseup', up);
      showGhost(null);
      if (!moved) {
        if (row) { anchor = { r: at, c: 0 }; focus = { r: at, c: size.cols - 1 }; } else { anchor = { r: 0, c: at }; focus = { r: size.rows - 1, c: at }; }
        $grid.focus(); render(); updateBar();
        return;
      }
      if (gap < 0) return;
      const dest = gap > b ? gap - n : gap;
      E().sheetMoveLines(id, tab, axis, a, n, dest);
      if (row) { anchor = { r: dest, c: 0 }; focus = { r: dest + n - 1, c: size.cols - 1 }; } else { anchor = { r: 0, c: dest }; focus = { r: size.rows - 1, c: dest + n - 1 }; }
      changed();
    });
    $grid.focus();
    document.addEventListener('mousemove', move); document.addEventListener('mouseup', up);
  }
  function startResize(c, startX) {
    const w0 = size.widths[c];
    let moved = false;
    const move = (ev) => { moved = true; size.widths[c] = Math.max(24, Math.min(800, w0 + (ev.clientX - startX) / Z)); relayout(); render(); };
    const up = guard(() => {
      document.removeEventListener('mousemove', move); document.removeEventListener('mouseup', up);
      if (!moved) return;
      E().sheetColWidth(id, tab, c, size.widths[c]);
      changed();
    });
    document.addEventListener('mousemove', move); document.addEventListener('mouseup', up);
  }
  function startRowResize(r, startY) {
    const h0 = rowH(r) / Z;
    let moved = false, hNow = h0;
    const move = (ev) => {
      moved = true; hNow = Math.max(8, Math.min(400, h0 + (ev.clientY - startY) / Z));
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
  // the grid also changes size without a window resize (the formula bar expands, is dragged or collapses): draw the rows
  // that come into view then too
  const gridSize = new ResizeObserver(onResize);
  gridSize.observe($grid);

  // ---- keyboard ----
  $grid.addEventListener('keydown', guard((e) => {
    if (e.target !== $grid) return;
    if (isMenuKey(e)) { e.preventDefault(); const r = $active.getBoundingClientRect(); openMenu(Math.max(r.left, 8) + 8, Math.max(r.bottom, 40), cellMenu(), { returnTo: $grid }); return; }
    const mod = e.ctrlKey || e.metaKey;
    const key = e.key.toLowerCase();
    const page = Math.max(1, Math.floor(($grid.clientHeight - HH) / (RH * Z)) - 1);
    const arrows = { ArrowUp: [-1, 0], ArrowDown: [1, 0], ArrowLeft: [0, -1], ArrowRight: [0, 1] };
    if (arrows[e.key]) {
      e.preventDefault();
      const [dr, dc] = arrows[e.key];
      if (mod) jump(focus.r, focus.c, dr, dc, e.shiftKey); else move(dr, dc, e.shiftKey);
    } else if (e.key === 'Tab') { e.preventDefault(); tabMove(e.shiftKey ? -1 : 1); }
    else if (e.key === 'Enter') { e.preventDefault(); if (e.shiftKey) move(-1, 0); else beginEdit(null); }
    else if (e.key === 'F2') { e.preventDefault(); beginEdit(null); }
    else if (e.key === 'Delete' || e.key === 'Backspace') { e.preventDefault(); clearSel(); }
    else if (e.key === 'Escape') { lastCopy = null; if (painting) endPaint(); if (drag) { drag = null; showGhost(null); } }
    else if (e.key === 'PageDown') { e.preventDefault(); select(focus.r + page, focus.c, e.shiftKey); }
    else if (e.key === 'PageUp') { e.preventDefault(); select(focus.r - page, focus.c, e.shiftKey); }
    else if (e.key === 'Home') { e.preventDefault(); select(mod ? 0 : focus.r, 0, e.shiftKey); }
    else if (e.key === 'End') { e.preventDefault(); select(mod ? size.rows - 1 : focus.r, size.cols - 1, e.shiftKey); }
    else if (mod && key === '/') { e.preventDefault(); shortcutsDialog(); }
    else if (mod && e.shiftKey && key === 'v') { valuesUntil = performance.now() + 1500; } // the browser's paste follows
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

  // ---- clipboard: text, an HTML table with formats, and Grid's own block (web/clipboard.js) ----
  const mine = () => alive && root.isConnected && (document.activeElement === $grid);
  let valuesUntil = 0; // set by Ctrl+Shift+V: the paste event that follows pastes values only
  const onCopy = guard((e, cut = false) => {
    if (!mine()) return;
    const d = copyData();
    e.clipboardData.setData('text/plain', d.text);
    if (d.html) e.clipboardData.setData('text/html', d.html);
    if (d.grid) e.clipboardData.setData(GRID_TYPE, d.grid);
    e.preventDefault();
    lastCopy = { text: d.text, block: d.block };
    if (cut) clearSel();
  });
  const onCut = (e) => onCopy(e, true);
  const onPaste = guard((e) => {
    if (!mine()) return;
    const dt = e.clipboardData;
    const src = { grid: dt.getData(GRID_TYPE), html: dt.getData('text/html'), text: dt.getData('text/plain') };
    if (!src.grid && !src.html && !src.text) return;
    e.preventDefault();
    const values = performance.now() < valuesUntil;
    valuesUntil = 0;
    pasteFrom(src, values ? 'values' : 'all');
  });
  /** Pastes at the selection's top left: Grid's own block, else another app's HTML table, else text. One undo step. */
  function pasteFrom(src, mode = 'all', transpose = false) {
    if (editing) commit();
    const block = readClipboard(src, lastCopy);
    if (!block) return;
    const s = sel();
    const res = JSON.parse(E().sheetPasteBlock(id, tab, s.r0, s.c0, JSON.stringify(block), mode, transpose));
    if (!res.rows) return;
    anchor = { r: s.r0, c: s.c0 };
    focus = { r: s.r0 + Math.max(0, res.rows - 1), c: s.c0 + Math.max(0, res.cols - 1) };
    changed();
  }
  document.addEventListener('copy', onCopy);
  document.addEventListener('cut', onCut);
  document.addEventListener('paste', onPaste);

  // Find and replace work wherever the focus is on this screen (and replace the browser's own find)
  const onDocKey = (e) => {
    if (!alive || !(e.ctrlKey || e.metaKey) || e.altKey || document.querySelector('.shade')) return;
    const k = e.key.toLowerCase();
    if (k === 'f' || k === 'h') { e.preventDefault(); guard(openFind)(k === 'h'); }
  };
  document.addEventListener('keydown', onDocKey);

  function destroy() {
    alive = false;
    document.removeEventListener('keydown', onDocKey);
    if (findBox) findBox.close();
    document.title = 'Evolve Drive';
    clearTimeout(syncTimer);
    frame = 0;
    closePanel();
    document.removeEventListener('mousemove', onMove);
    document.removeEventListener('mouseup', onUp);
    document.removeEventListener('copy', onCopy);
    document.removeEventListener('cut', onCut);
    document.removeEventListener('paste', onPaste);
    window.removeEventListener('resize', onResize);
    gridSize.disconnect();
    FB.destroy();
    if (condBox) condBox.close();
    lastCopy = null;
    if ($theme && themeHome) themeHome.append($theme);
    ctx.sync().catch(() => {});
  }

  // ---- start ----
  // the theme switch (index.html, web/theme.js) sits at the right of this screen's header while it is open
  const $theme = document.getElementById('theme-pick'), themeHome = $theme && $theme.parentNode;
  if ($theme) root.querySelector('.gbar').append($theme);
  document.body.classList.add('wide');
  document.title = `${ctx.name} - Evolve Grid`;
  ctx.mount(root);
  let rulesPaused = false;
  try { rulesPaused = localStorage.getItem(DRAWING_KEY) === id; } catch { /* storage off */ }
  guard(() => {
    E().sheetRulesOff(id, rulesPaused);
    if (rulesPaused) say('This sheet did not finish opening last time, so its conditional formatting is paused. Format > Conditional formatting lists the rules.', true);
    loadTabs();
    // a link can name the tab and the selection (ids and cell names only, checked before use)
    const want = ctx.initial && ctx.initial.tab;
    if (want && tabs.some((t) => t.id === want)) tab = want;
    loadSize();
    const rg = parseRange(ctx.initial && ctx.initial.range);
    if (rg) { anchor = { r: clampR(rg.r0), c: clampC(rg.c0) }; focus = { r: clampR(rg.r1), c: clampC(rg.c1) }; }
    renderAll();
    if (rg) { reveal(focus.r, focus.c); render(); }
    $menubar.refresh(menuDefs());
    $grid.focus();
  })();
  return {
    destroy,
    /** called after every sync: redraw if another device changed this sheet */
    refresh: guard(() => {
      const n = ctx.currentName ? ctx.currentName() : ctx.name;
      if (n !== ctx.name && !titleEditing) { ctx.name = n; $title.textContent = n; document.title = `${n} - Evolve Grid`; }
      if (E().sheetChanged(id)) { loadTabs(); loadSize(); renderAll(); }
    }),
  };
}
