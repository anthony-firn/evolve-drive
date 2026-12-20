// Evolve Grid clipboard: what a copy puts on the clipboard and what a paste reads back. No DOM use here, so it is
// tested in Node (tests/clipboard.mjs).
//
// A copy writes three things: tab separated text (formulas as typed, as before), an HTML table with each cell's formats
// (other spreadsheets and documents keep them), and the block as JSON under GRID_TYPE, so a paste inside Grid carries
// formulas, formats and relative references exactly.
//
// Pasted HTML comes from any page or app and is untrusted. It is never given to the browser's HTML parser (that would
// also need a Trusted Types policy the page's Content-Security-Policy does not allow): tableFromHtml reads it with the
// small tokenizer below, which only splits text and tags. It keeps the text of the first table's cells and an
// allowlist of formats (bold, italic, underline, strikethrough, text and fill colours as exact #rrggbb, font size,
// alignment, a few number formats); URLs, images, scripts, styles, other attributes and event handlers never leave
// it. Sizes are capped (MAX_HTML_BYTES, MAX_CELLS) and so is the work (MAX_WORK steps, nesting, spans), so no paste
// can freeze the tab for more than about a second. The core checks every
// value again (crates/core/src/sheet/clip.rs).

export const GRID_TYPE = 'application/x-evolve-grid';
export const MAX_HTML_BYTES = 4 * 1024 * 1024;
export const MAX_GRID_BYTES = 32 * 1024 * 1024;
export const MAX_CELLS = 100000;
const MAX_CELL_CHARS = 50000;
const MAX_SPAN = 1000;
const MAX_DEPTH = 64; // nested inline elements whose formats count (deeper ones still give their text)
const MAX_WORK = 3e6; // steps one paste may take (tags, attributes, text pieces, classes, covered cells): about a second

// ---- copy ----

/** o[k] only for o's own keys: names from pasted HTML ("constructor", "__proto__") never reach Object.prototype. */
const own = (o, k) => (typeof k === 'string' && Object.hasOwn(o, k) ? o[k] : undefined);
const esc = (s) => String(s).replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[c]);
const HEX = /^#[0-9a-f]{6}$/;
const BORDER_CSS = { thin: '1px solid', medium: '2px solid', thick: '3px solid', dashed: '1px dashed', dotted: '1px dotted', double: '3px double' };
// number formats as other spreadsheets read them (Excel's mso-number-format)
const NF_OUT = { num: '#,##0.00', int: '#,##0', pct: '0.00%', cur: '"$"#,##0.00', acc: '"$"#,##0.00', sci: '0.00E+00', date: 'yyyy-mm-dd', time: 'hh:mm:ss', dt: 'yyyy-mm-dd hh:mm:ss', dur: '[h]:mm:ss', txt: '@' };

/** CSS for one cell's stored formats (`p`: { b, i, u, s, fc, bg, fs, ha, va, wr, nf, bt, br, bb, bl }). */
export function cssOf(p = {}) {
  const css = [];
  if (p.b === '1') css.push('font-weight:bold');
  if (p.i === '1') css.push('font-style:italic');
  const deco = [p.u === '1' && 'underline', p.s === '1' && 'line-through'].filter(Boolean);
  if (deco.length) css.push('text-decoration:' + deco.join(' '));
  if (HEX.test(p.fc || '')) css.push('color:' + p.fc);
  if (HEX.test(p.bg || '')) css.push('background-color:' + p.bg);
  if (/^\d{1,2}$/.test(p.fs || '')) css.push(`font-size:${p.fs}pt`);
  const ha = own({ l: 'left', c: 'center', r: 'right' }, p.ha), va = own({ t: 'top', m: 'middle', b: 'bottom' }, p.va);
  if (ha) css.push('text-align:' + ha);
  if (va) css.push('vertical-align:' + va);
  if (p.wr === 'w') css.push('white-space:pre-wrap');
  const nf = own(NF_OUT, p.nf) || (/^x:[\w #0,.%()@*?$"+\-/:[\];\\]{1,64}$/.test(p.nf || '') ? p.nf.slice(2) : '');
  if (nf) css.push(`mso-number-format:'${nf.replace(/'/g, '')}'`);
  for (const [k, side] of [['bt', 'top'], ['br', 'right'], ['bb', 'bottom'], ['bl', 'left']]) {
    const [st, c] = String(p[k] || '').split(':');
    if (own(BORDER_CSS, st) && HEX.test(c || '')) css.push(`border-${side}:${BORDER_CSS[st]} ${c}`);
  }
  return css.join(';');
}

/** The text a cell shows, for the HTML copy. */
const shownText = (c) => (c.d !== undefined ? c.d : (c.i || '').startsWith('=') ? (c.v || '') : (c.i || ''));

/** The HTML table of a block from the core's `sheetCopyBlock`. */
export function htmlFromBlock(block) {
  const rows = (block.cells || []).map((row) => '<tr>' + row.map((c) => {
    const css = cssOf(c.p);
    return `<td${css ? ` style="${esc(css)}"` : ''}>${esc(shownText(c)).replace(/\r?\n/g, '<br>')}</td>`;
  }).join('') + '</tr>');
  return `<meta charset="utf-8"><table data-evolve-grid="1" style="border-collapse:collapse">${rows.join('')}</table>`;
}

// ---- paste: which source wins ----

/** A block copied in Grid (the GRID_TYPE JSON), checked for shape; the core checks every value. */
export function blockFromGrid(json) {
  if (typeof json !== 'string' || !json || json.length > MAX_GRID_BYTES) return null;
  let b;
  try { b = JSON.parse(json); } catch { return null; }
  if (!b || !Array.isArray(b.cells) || !b.cells.every(Array.isArray)) return null;
  if (b.cells.reduce((n, r) => n + Math.max(1, r.length), 0) > MAX_CELLS) throw new Error('That is too much to paste at once (100,000 cells).');
  return { f: true, src: Array.isArray(b.src) ? b.src : undefined, cells: b.cells };
}

/** What to paste, from the clipboard's types: Grid's own block, else what this tab copied last (a menu copy can only
 *  write text and HTML), else another app's HTML table, else the text. `last`: { text, block } of the last copy here. */
export function readClipboard({ grid = '', html = '', text = '' } = {}, last = null) {
  const own = blockFromGrid(grid);
  if (own) return own;
  const norm = (t) => String(t).replace(/\r\n?/g, '\n').replace(/\n+$/, '');
  if (last && last.block && text && norm(last.text) === norm(text)) return last.block;
  if (html) { const t = tableFromHtml(html); if (t) return t; }
  return text ? { tsv: text } : null;
}

// ---- paste: reading another app's HTML ----

const NAMED = { amp: '&', lt: '<', gt: '>', quot: '"', apos: "'", nbsp: ' ', ensp: ' ', emsp: ' ', thinsp: ' ', ndash: '\u2013', mdash: '\u2014', lsquo: '\u2018', rsquo: '\u2019', ldquo: '\u201c', rdquo: '\u201d', hellip: '\u2026', euro: '\u20ac', pound: '\u00a3', yen: '\u00a5', copy: '\u00a9', reg: '\u00ae', deg: '\u00b0', times: '\u00d7', divide: '\u00f7', middot: '\u00b7' };
/** Character references to text (unknown names stay as written; no code point outside Unicode or a control). */
export function decodeEntities(s) {
  return s.replace(/&(#x[0-9a-f]{1,6}|#\d{1,7}|[a-z]{2,8});?/gi, (m, e) => {
    if (e[0] !== '#') return own(NAMED, e.toLowerCase()) ?? m;
    const n = e[1] === 'x' || e[1] === 'X' ? parseInt(e.slice(2), 16) : parseInt(e.slice(1), 10);
    if (!(n > 0 && n <= 0x10ffff) || (n >= 0xd800 && n <= 0xdfff) || (n < 32 && n !== 9 && n !== 10) || (n >= 0x7f && n < 0xa0)) return '';
    return String.fromCodePoint(n);
  });
}

const BASIC = { black: '#000000', white: '#ffffff', red: '#ff0000', green: '#008000', lime: '#00ff00', blue: '#0000ff', yellow: '#ffff00', orange: '#ffa500', purple: '#800080', gray: '#808080', grey: '#808080', silver: '#c0c0c0', maroon: '#800000', navy: '#000080', teal: '#008080', olive: '#808000', aqua: '#00ffff', cyan: '#00ffff', fuchsia: '#ff00ff', magenta: '#ff00ff' };
/** A CSS colour as #rrggbb: #rgb, #rrggbb, rgb()/rgba() with numbers, or a basic name. Anything else (url(), var(),
 *  transparent, ...) gives null. */
export function parseColor(v) {
  const s = String(v || '').trim().toLowerCase();
  if (own(BASIC, s)) return BASIC[s];
  let m = /^#([0-9a-f]{3}|[0-9a-f]{6})$/.exec(s);
  if (m) return '#' + (m[1].length === 3 ? [...m[1]].map((c) => c + c).join('') : m[1]);
  m = /^rgba?\(\s*(\d{1,3})\s*[, ]\s*(\d{1,3})\s*[, ]\s*(\d{1,3})\s*(?:[,/]\s*([\d.]+%?)\s*)?\)$/.exec(s);
  if (!m || (m[4] !== undefined && parseFloat(m[4]) === 0)) return null;
  const n = [m[1], m[2], m[3]].map(Number);
  return n.every((x) => x <= 255) ? '#' + n.map((x) => x.toString(16).padStart(2, '0')).join('') : null;
}

/** A number format pattern (Excel's mso-number-format, Google Sheets' data attribute) as one of Grid's codes. */
export function numberFormat(pattern) {
  const p = String(pattern || '').replace(/\\0022/g, '"').replace(/\\(.)/g, '$1').replace(/"[^"]*"/g, (q) => (/[$\u20ac\u00a3\u00a5]/.test(q) ? '$' : '')).trim();
  const lower = p.toLowerCase();
  if (!p || lower === 'general') return '';
  if (p === '@' || lower === 'text') return 'txt';
  if (p.includes('%') || lower === 'percent') return 'pct';
  if (/[$\u20ac\u00a3\u00a5]/.test(p) || lower === 'currency') return 'cur';
  const date = /short date|long date|medium date/.test(lower) || /(^|[^a-z])(y+|d+)([^a-z]|$)/.test(lower) || /m+[/-]d+|d+[/-]m+/.test(lower);
  const time = /time/.test(lower) || /h+:m+|m+:s+/.test(lower);
  if (/^\[h+\]/.test(lower)) return 'dur';
  if (date && time) return 'dt';
  if (date) return 'date';
  if (time) return 'time';
  if (/e[+-]/.test(lower) || lower === 'scientific') return 'sci';
  if (/0\.0|fixed|standard/.test(lower)) return 'num';
  if (/^#?,?#*0$|^#,##0$/.test(p)) return 'int';
  return '';
}

/** The allowlisted formats of a CSS declaration list, as stored values ({ b: '1', fc: '#rrggbb', ... }). */
export function styleOf(css) {
  const out = {};
  for (const decl of String(css || '').slice(0, 4000).split(';')) {
    const at = decl.indexOf(':');
    if (at < 0) continue;
    const prop = decl.slice(0, at).trim().toLowerCase(), v = decl.slice(at + 1).replace(/!important/i, '').trim();
    const lv = v.toLowerCase();
    if (prop === 'font-weight') out.b = /^(bold|bolder|[6-9]00)$/.test(lv) ? '1' : '0';
    else if (prop === 'font-style') out.i = /^(italic|oblique)/.test(lv) ? '1' : '0';
    else if (prop === 'text-decoration' || prop === 'text-decoration-line') { out.u = lv.includes('underline') ? '1' : '0'; out.s = lv.includes('line-through') ? '1' : '0'; }
    else if (prop === 'color') { const c = parseColor(v); if (c) out.fc = c; }
    else if (prop === 'background-color' || prop === 'background') { const c = parseColor(v); if (c) out.bg = c; else if (/^(none|transparent)$/.test(lv)) delete out.bg; }
    else if (prop === 'font-size') {
      const m = /^([\d.]+)(pt|px)$/.exec(lv);
      if (m) { const pt = Math.round(m[2] === 'px' ? parseFloat(m[1]) * 0.75 : parseFloat(m[1])); if (pt >= 6 && pt <= 96) out.fs = String(pt); }
    } else if (prop === 'text-align') { const a = own({ left: 'l', start: 'l', center: 'c', right: 'r', end: 'r' }, lv); if (a) out.ha = a; }
    else if (prop === 'vertical-align') { const a = own({ top: 't', middle: 'm', bottom: 'b' }, lv); if (a) out.va = a; }
    else if (prop === 'mso-number-format') { const nf = numberFormat(v.replace(/^['"]|['"]$/g, '')); if (nf) out.nf = nf; }
  }
  return out;
}

// elements whose content is never cell text
const RAW = new Set(['script', 'style', 'textarea', 'title', 'xmp', 'iframe', 'noembed', 'noframes', 'noscript', 'plaintext']);
const SKIP = new Set(['svg', 'math', 'template', 'object', 'select', 'button']);
const INLINE = { b: { b: '1' }, strong: { b: '1' }, i: { i: '1' }, em: { i: '1' }, u: { u: '1' }, ins: { u: '1' }, s: { s: '1' }, strike: { s: '1' }, del: { s: '1' } };
const TAG = /<([a-zA-Z][a-zA-Z0-9:-]*)/y;
// inside a tag cut at its first '>': a quoted value runs to its quote or the end, so no attempt rescans the tag
const ATTR = /[\s/]*([^\s"'/=]+)(?:\s*=\s*(?:"([^"]*)(?:"|$)|'([^']*)(?:'|$)|(\S+)))?/y;
const CLOSE = /<\/([a-zA-Z][a-zA-Z0-9:-]*)[^>]*>/y;
const TAG_START = /<[a-zA-Z/!?]/g;

/** Splits HTML into text and tags (calls on(kind, name, attrs | text)); never builds a document. Every search moves
 *  forward, so the time grows with the length only (a tag ends at its first '>'); `spend` counts the steps. */
function tokenize(html, on, spend) {
  // ASCII case folding only: toLowerCase() can change the length (U+0130), and positions found in `lower` are used in `html`
  const n = html.length, lower = html.replace(/[A-Z]+/g, (m) => m.toLowerCase()), lastGt = html.lastIndexOf('>');
  let i = 0, skip = null, depth = 0;
  while (i < n) {
    spend();
    const lt = html.indexOf('<', i);
    if (lt < 0 || lt > lastGt) { if (!skip) on('text', html.slice(i)); break; }
    if (lt > i && !skip) on('text', html.slice(i, lt));
    if (html.startsWith('<!--', lt)) { const e = html.indexOf('-->', lt + 4); i = e < 0 ? n : e + 3; continue; }
    if (html[lt + 1] === '!' || html[lt + 1] === '?') { const e = html.indexOf('>', lt); i = e < 0 ? n : e + 1; continue; }
    CLOSE.lastIndex = lt;
    let m = CLOSE.exec(html);
    if (m) {
      const name = m[1].toLowerCase();
      i = CLOSE.lastIndex;
      if (skip) { if (name === skip && --depth === 0) skip = null; continue; }
      on('close', name);
      continue;
    }
    TAG.lastIndex = lt;
    m = TAG.exec(html);
    if (!m) {
      // a '<' that starts no tag: text up to the next one that could
      TAG_START.lastIndex = lt + 1;
      const next = TAG_START.exec(html)?.index ?? n;
      if (!skip) on('text', html.slice(lt, next));
      i = next;
      continue;
    }
    const name = m[1].toLowerCase();
    const gt = html.indexOf('>', TAG.lastIndex);
    const inner = html.slice(TAG.lastIndex, gt);
    const attrs = {};
    for (let j = 0, k = 0; j < inner.length && k < 64; k++) {
      spend();
      ATTR.lastIndex = j;
      const a = ATTR.exec(inner);
      if (!a || a[0].length === 0) break;
      const key = a[1].toLowerCase();
      if (!(key in attrs)) attrs[key] = a[2] ?? a[3] ?? a[4] ?? '';
      j = ATTR.lastIndex;
    }
    i = gt + 1;
    if (skip) { if (name === skip) depth++; continue; }
    if (RAW.has(name)) {
      const end = lower.indexOf('</' + name, i);
      const body = html.slice(i, end < 0 ? n : end);
      if (name === 'style') on('style', name, body);
      const e = end < 0 ? -1 : html.indexOf('>', end);
      i = e < 0 ? n : e + 1;
      continue;
    }
    if (SKIP.has(name)) { if (!/\/\s*$/.test(inner)) { skip = name; depth = 1; } continue; }
    on('open', name, attrs);
  }
}

/** Class rules of a style sheet (`.xl65 { font-weight: 700 }`, `td.x { ... }`), as allowlisted formats by class. */
function classRules(css, into) {
  for (const part of css.slice(0, 200000).split('}')) {
    const o = part.indexOf('{');
    if (o < 0) continue;
    const f = styleOf(part.slice(o + 1));
    for (const sel of part.slice(0, o).split(',')) {
      const c = /^\s*(?:td|th)?\.([\w-]+)\s*$/i.exec(sel);
      if (c) into.set(c[1], { ...(into.get(c[1]) || {}), ...f });
    }
  }
}

/** A raw number another spreadsheet attached to a cell (more precise than its shown text), or null. */
function rawNumber(attrs) {
  let v = attrs['x:num'] ?? attrs.sdval;
  if (v === undefined && attrs['data-sheets-value']) {
    try { const j = JSON.parse(decodeEntities(attrs['data-sheets-value'].slice(0, 4000)).slice(0, 1000)); if (j && j['1'] === 3) v = j['3']; } catch { /* not a value */ }
  }
  if (v === undefined || v === '') return null;
  const n = Number(v);
  return Number.isFinite(n) ? String(n) : null;
}
function sheetsFormat(attrs) {
  if (!attrs['data-sheets-numberformat']) return '';
  try { const j = JSON.parse(decodeEntities(attrs['data-sheets-numberformat'].slice(0, 4000)).slice(0, 1000)); return typeof j?.['2'] === 'string' ? numberFormat(j['2']) : ''; } catch { return ''; }
}

/** The first table of another app's HTML as a block for the core: { f: true, cells: [[{ i, p }]] }, or null if there
 *  is no table. Throws if it is too large. A white fill, and black text on no fill, are taken as "automatic" (most
 *  pages and documents set them), so the text stays readable in the dark theme. */
export function tableFromHtml(html) {
  if (typeof html !== 'string' || !html.includes('<')) return null;
  if (html.length > MAX_HTML_BYTES) throw new Error('That is too much to paste with formats (4 MB of HTML): use Paste values only.');
  const classes = new Map();
  const rows = [];
  let depth = 0, row = null, cell = null, count = 0, seen = false, done = false, work = 0;
  const spend = (n = 1) => { if ((work += n) > MAX_WORK) throw new Error('That is too complicated to paste with formats: use Paste values only.'); };
  // columns still covered by a cell above (only those with a span), and the spans the current row starts
  const live = new Map();
  let born = [];
  // the formats of the open inline elements in a cell, each merged with the ones around it: text takes the last
  let stack = [{}], over = 0;
  const pushFmt = (f) => { if (stack.length > MAX_DEPTH) over++; else stack.push(Object.assign({}, stack[stack.length - 1], f)); };
  const popFmt = () => { if (over) over--; else if (stack.length > 1) stack.pop(); };
  const fmtOf = (name, attrs) => {
    const f = { ...(own(INLINE, name) || {}) };
    if (attrs.class && classes.size) for (const c of new Set(String(attrs.class).split(/\s+/))) { spend(); const x = classes.get(c); if (x) Object.assign(f, x); }
    if (name === 'font' && attrs.color) { const c = parseColor(attrs.color); if (c) f.fc = c; }
    if (attrs.bgcolor) { const c = parseColor(attrs.bgcolor); if (c) f.bg = c; }
    if (attrs.align) { const a = own({ left: 'l', center: 'c', right: 'r' }, attrs.align.toLowerCase()); if (a) f.ha = a; }
    if (attrs.style) Object.assign(f, styleOf(decodeEntities(attrs.style.slice(0, 8000))));
    return f;
  };
  // cell text; `last` is its last character that is not a space ('' while it has none)
  const addText = (t) => { cell.text += t; for (let k = t.length - 1; k >= 0; k--) if (t[k] !== ' ') { cell.last = t[k]; break; } };
  const pad = () => { row.push({ i: '' }); if (++count > MAX_CELLS) throw new Error('That is too much to paste at once (100,000 cells).'); };
  const skipSpans = () => { while (live.has(row.length)) pad(); };
  const finishCell = () => {
    if (!cell) return;
    let text = cell.text.replace(/ {2,}/g, ' ').replace(/ *\n */g, '\n').trim();
    if (text.length > MAX_CELL_CHARS) text = text.slice(0, MAX_CELL_CHARS);
    const p = { ...cell.fmt, ...(cell.common || {}) };
    if (p.bg === '#ffffff') delete p.bg;
    if (p.fc === '#000000' && !p.bg) delete p.fc;
    for (const k of Object.keys(p)) if (p[k] === '0') delete p[k];
    const raw = cell.raw;
    const nf = p.nf || cell.nf;
    if (nf) p.nf = nf;
    const { colspan, rowspan } = cell;
    cell = null; stack = [{}]; over = 0;
    row.push({ i: raw ?? text, p });
    if (++count > MAX_CELLS) throw new Error('That is too much to paste at once (100,000 cells).');
    for (let k = 1; k < colspan; k++) pad();
    if (rowspan > 1) for (let k = row.length - colspan; k < row.length; k++) born.push([k, rowspan - 1]);
  };
  const finishRow = () => {
    finishCell();
    if (!row) return;
    // every live span covers a cell of this row (padding the row out to it), then has one row fewer to go
    if (live.size) {
      const ks = [...live.keys()].sort((a, b) => a - b);
      spend(ks.length);
      for (const k of ks) { while (row.length <= k) pad(); const left = live.get(k) - 1; if (left > 0) live.set(k, left); else live.delete(k); }
    }
    for (const [k, left] of born) live.set(k, left);
    born = [];
    if (!row.length && ++count > MAX_CELLS) throw new Error('That is too much to paste at once (100,000 cells).');
    rows.push(row); row = null;
  };
  tokenize(html, (kind, name, a) => {
    if (done) return;
    if (kind === 'style') { classRules(a, classes); return; }
    if (kind === 'text') {
      if (!cell) return;
      const t = decodeEntities(name).replace(/[ \t\r\n\f]+/g, ' ');
      addText(t);
      if (/\S/.test(t)) {
        const f = stack[stack.length - 1];
        if (!cell.common) cell.common = { ...f };
        else for (const k of Object.keys(cell.common)) if (cell.common[k] !== f[k]) delete cell.common[k];
      }
      return;
    }
    if (kind === 'open') {
      if (name === 'table') { depth++; seen = true; if (depth > 1 && cell) addText(' '); return; }
      if (depth !== 1) { if (cell && (name === 'td' || name === 'th' || name === 'br')) addText(' '); return; }
      if (name === 'tr') { finishRow(); row = []; return; }
      if (name === 'td' || name === 'th') {
        if (!row) row = [];
        finishCell();
        skipSpans();
        const span = (v) => Math.max(1, Math.min(MAX_SPAN, parseInt(v, 10) || 1));
        cell = { text: '', last: '', fmt: fmtOf(name, a), common: null, raw: rawNumber(a), nf: sheetsFormat(a), colspan: span(a.colspan), rowspan: span(a.rowspan) };
        if (name === 'th' && cell.fmt.b === undefined) cell.fmt.b = '1';
        return;
      }
      if (!cell) return;
      if (name === 'br') { addText('\n'); return; }
      if ((name === 'p' || name === 'div' || name === 'li') && cell.last && cell.last !== '\n') addText('\n');
      if (name !== 'img' && name !== 'input' && name !== 'hr' && name !== 'wbr' && name !== 'meta' && name !== 'link') pushFmt(fmtOf(name, a));
      return;
    }
    // close
    if (name === 'table') { if (depth === 1) { finishRow(); done = true; } else if (cell) addText(' '); depth = Math.max(0, depth - 1); return; }
    if (depth !== 1) return;
    if (name === 'td' || name === 'th') { finishCell(); return; }
    if (name === 'tr') { finishRow(); return; }
    if (!cell) return;
    popFmt();
    if ((name === 'p' || name === 'div' || name === 'li') && cell.last !== '\n') addText('\n');
  }, spend);
  if (!done) finishRow();
  if (!seen || !rows.length || !rows.some((r) => r.length)) return null;
  return { f: true, cells: rows };
}
