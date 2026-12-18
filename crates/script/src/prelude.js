// The Google Apps Script style API of Evolve Grid (Spreadsheet-bound subset). Runs inside the sandboxed Boa engine:
// no network, no DOM, no storage, no keys. It reads a snapshot, records the writes, and `finish()` hands them back.
// The value of this file is the object { finish } (the host calls it once, after the user's function ended).
(function () {
  'use strict';
  const G = globalThis;
  const input = JSON.parse(G.__input);
  delete G.__input;
  const snapshot = JSON.parse(input.snapshot);
  const opts = input.options || {};

  const MAX_ROWS = 100000, MAX_COLS = 702, MAX_CELLS = 300000, MAX_OPS = 50000, MAX_NEW_TABS = 20, MAX_CELL_CHARS = 50000;
  const MAX_LOG_LINES = 2000, MAX_LOG_CHARS = 262144;
  const KEY = 1024; // key of a cell = row * KEY + col (zero based; columns stay below 1024)

  // ---- errors: GAS throws "Exception: ..." ----
  function fail(msg) { const e = new Error('Exception: ' + msg); e.name = 'Exception'; throw e; }
  const unavailable = (what) => fail(what + ' is not available in Evolve Grid (scripts run in a sandbox: no network, no Google account, no files).');
  const typeName = (v) => (v === null ? 'null' : Array.isArray(v) ? (v.length && Array.isArray(v[0]) ? typeof v[0][0] + '[][]' : (v.length ? typeof v[0] : 'object') + '[]') : v instanceof Date ? 'Date' : typeof v);
  const badArgs = (method, args) => fail("The parameters (" + args.map(typeName).join(',') + ") don't match the method signature for SpreadsheetApp." + method + '.');

  // ---- Math.random: deterministic from the host's seed (the engine has no entropy source of its own) ----
  let rs = (Number(opts.seed) >>> 0) || 0x9e3779b9;
  Math.random = function random() { rs ^= rs << 13; rs >>>= 0; rs ^= rs >>> 17; rs ^= rs << 5; rs >>>= 0; return rs / 4294967296; };

  // ---- log ----
  const logs = [];
  let logChars = 0, logCut = false;
  function emit(text) {
    if (logCut) return;
    if (logs.length >= MAX_LOG_LINES || logChars + text.length > MAX_LOG_CHARS) { logs.push('[log truncated]'); logCut = true; return; }
    logs.push(text); logChars += text.length;
  }
  function show(v) {
    if (typeof v === 'string') return v;
    if (v instanceof Error) return String(v.message || v);
    if (v === undefined) return 'undefined';
    if (typeof v === 'function') return '[function]';
    try { const j = JSON.stringify(v); return j === undefined ? String(v) : j; } catch (e) { return String(v); }
  }
  function format(args) {
    if (!args.length) return '';
    let [f, ...rest] = args;
    if (typeof f === 'string' && /%[sdj%]/.test(f)) {
      f = f.replace(/%([sdj%])/g, (m, k) => (k === '%' ? '%' : rest.length ? (k === 'j' ? show(rest.shift()) : k === 'd' ? String(Number(rest.shift())) : show(rest.shift())) : m));
    } else f = show(f);
    return [f, ...rest.map(show)].join(' ');
  }
  const Logger = { log(...a) { emit(format(a)); return Logger; }, getLog() { return logs.join('\n'); }, clear() { logs.length = 0; logChars = 0; } };
  const logTo = (...a) => emit(format(a));
  const consoleObj = { log: logTo, info: logTo, debug: logTo, warn: (...a) => emit('warning: ' + format(a)), error: (...a) => emit('error: ' + format(a)) };

  // ---- A1 notation ----
  function colLetters(c) { let s = ''; for (let n = c + 1; n > 0; n = Math.floor((n - 1) / 26)) s = String.fromCharCode(65 + ((n - 1) % 26)) + s; return s; }
  function colNumber(letters) { let n = 0; for (let i = 0; i < letters.length; i++) n = n * 26 + (letters.charCodeAt(i) & 31); return n; } // 1-based
  const OUTSIDE = 'The coordinates of the range are outside the dimensions of the sheet.';
  const A1 = /^\$?([A-Za-z]{1,3})\$?([0-9]{1,6})$/, COLS = /^\$?([A-Za-z]{1,3})$/, ROWS = /^\$?([0-9]{1,6})$/;
  // one end of a range: [row or 0, col or 0] (1-based; 0 = not given)
  function parseEnd(t) {
    let m;
    if ((m = A1.exec(t))) return [Number(m[2]), colNumber(m[1].toUpperCase())];
    if ((m = COLS.exec(t))) return [0, colNumber(m[1].toUpperCase())];
    if ((m = ROWS.exec(t))) return [Number(m[1]), 0];
    return null;
  }

  // ---- values <-> inputs ----
  const SERIAL_DAY = 86400000, SERIAL_EPOCH = 25569; // days from 1899-12-30 to 1970-01-01
  const toDate = (n) => new Date(Math.round((n - SERIAL_EPOCH) * SERIAL_DAY));
  const toSerial = (d) => d.getTime() / SERIAL_DAY + SERIAL_EPOCH;
  const NUM = /^[+-]?([0-9]+\.?[0-9]*|\.[0-9]+)([eE][+-]?[0-9]+)?$/;
  // the input text a written value becomes, and the value the cell then holds (as the spreadsheet would read it back)
  function toInput(v) {
    if (v === null || v === undefined) return '';
    if (typeof v === 'number') { if (!Number.isFinite(v)) fail('Cannot store ' + v + ' in a cell.'); return String(v); }
    if (typeof v === 'boolean') return v ? 'TRUE' : 'FALSE';
    if (v instanceof Date) { if (Number.isNaN(v.getTime())) fail('Cannot store an invalid Date in a cell.'); return String(toSerial(v)); }
    const t = String(v);
    if (t.length > MAX_CELL_CHARS) fail('The text is longer than ' + MAX_CELL_CHARS + ' characters, the limit of a cell.');
    return t;
  }
  function read(inp, wasDate) {
    if (inp === '') return { v: null, f: '', k: 0, i: '' };
    if (inp.charCodeAt(0) === 61 && inp.length > 1) return { v: null, f: inp, k: 0, i: inp }; // a formula: its result is not calculated here
    const t = inp.trim();
    if (NUM.test(t)) return { v: Number(t), f: '', k: wasDate ? 1 : 0, i: inp };
    if (t === 'TRUE') return { v: true, f: '', k: 0, i: inp };
    if (t === 'FALSE') return { v: false, f: '', k: 0, i: inp };
    return { v: inp, f: '', k: 0, i: inp };
  }

  // ---- sheets ----
  const sheets = [];
  let budget = 0; // cells written in this run
  let active = null;
  const nameKey = (n) => String(n).trim().toLowerCase();

  function makeSheetData(name, isNew) {
    return { name, isNew, cells: new Map(), dirty: new Set(), ext: null, api: null };
  }
  for (const t of snapshot.tabs || []) {
    const d = makeSheetData(String(t.name), false);
    for (const c of t.cells || []) {
      const [r, col, v, f, k] = c;
      d.cells.set(r * KEY + col, { v, f: f || '', k: k || 0, i: f ? f : v === null || v === undefined ? '' : String(v) });
    }
    sheets.push(d);
  }
  function extent(d) {
    if (!d.ext) { let r = 0, c = 0; for (const key of d.cells.keys()) { r = Math.max(r, Math.floor(key / KEY) + 1); c = Math.max(c, (key % KEY) + 1); } d.ext = { r, c }; }
    return d.ext;
  }
  function put(d, r, c, inp, wasDate) {
    const key = r * KEY + c;
    if (inp === '') {
      if (d.cells.delete(key)) { d.dirty.add(key); d.ext = null; }
      return;
    }
    if (!d.dirty.has(key)) { if (++budget > MAX_CELLS) fail('The script wrote more than ' + MAX_CELLS + ' cells; that is the limit.'); }
    d.cells.set(key, read(inp, wasDate));
    d.dirty.add(key);
    if (d.ext) { d.ext.r = Math.max(d.ext.r, r + 1); d.ext.c = Math.max(d.ext.c, c + 1); }
  }
  const valueOf = (cell) => (!cell ? '' : cell.v === null ? '' : cell.k === 1 ? toDate(cell.v) : cell.v);

  // ---- Range ----
  const rangeData = new WeakMap();
  function checkBox(r0, c0, nr, nc) {
    if (!Number.isInteger(r0) || !Number.isInteger(c0) || r0 < 1 || c0 < 1) fail(OUTSIDE);
    if (!Number.isInteger(nr) || nr < 1) fail('The number of rows in the range must be at least 1.');
    if (!Number.isInteger(nc) || nc < 1) fail('The number of columns in the range must be at least 1.');
    if (r0 + nr - 1 > MAX_ROWS || c0 + nc - 1 > MAX_COLS) fail(OUTSIDE);
    if (nr * nc > MAX_CELLS) fail('The range is larger than ' + MAX_CELLS + ' cells; that is the limit for scripts.');
  }
  function newRange(d, r0, c0, nr, nc) { // 1-based
    checkBox(r0, c0, nr, nc);
    const r = new Range();
    rangeData.set(r, { d, r0, c0, nr, nc });
    return r;
  }
  const me = (r) => rangeData.get(r) || fail('This is not a range.');
  const each = (m, fn) => { const out = []; for (let i = 0; i < m.nr; i++) { const row = []; for (let j = 0; j < m.nc; j++) row.push(fn(m.d.cells.get((m.r0 - 1 + i) * KEY + (m.c0 - 1 + j)), i, j)); out.push(row); } return out; };
  function matrix(name, data, m, formulas) {
    if (!Array.isArray(data) || !data.every(Array.isArray) || !data.length) return badArgs('Range.' + name, [data]);
    if (data.length !== m.nr) fail('The number of rows in the data does not match the number of rows in the range. The data has ' + data.length + ' but the range has ' + m.nr + '.');
    for (const row of data) if (row.length !== m.nc) fail('The number of columns in the data does not match the number of columns in the range. The data has ' + row.length + ' but the range has ' + m.nc + '.');
    return data;
  }
  function write(m, getInput) {
    for (let i = 0; i < m.nr; i++) for (let j = 0; j < m.nc; j++) { const [inp, wd] = getInput(i, j); put(m.d, m.r0 - 1 + i, m.c0 - 1 + j, inp, wd); }
  }
  class Range {
    getValue() { const m = me(this); return valueOf(m.d.cells.get((m.r0 - 1) * KEY + (m.c0 - 1))); }
    getValues() { return each(me(this), valueOf); }
    getDisplayValue() { const v = this.getValue(); return v instanceof Date ? v.toISOString() : String(v); }
    getDisplayValues() { return this.getValues().map((r) => r.map((v) => (v instanceof Date ? v.toISOString() : String(v)))); }
    getFormula() { const m = me(this); const c = m.d.cells.get((m.r0 - 1) * KEY + (m.c0 - 1)); return c ? c.f : ''; }
    getFormulas() { return each(me(this), (c) => (c ? c.f : '')); }
    setValue(v) { const m = me(this); const t = toInput(v); write(m, () => [t, v instanceof Date]); return this; }
    setValues(data) {
      const m = me(this); matrix('setValues', data, m);
      const text = data.map((row) => row.map(toInput)); // checks every value before anything is written
      write(m, (i, j) => [text[i][j], data[i][j] instanceof Date]);
      return this;
    }
    setFormula(f) { const m = me(this); f = String(f); if (f.charCodeAt(0) !== 61) f = toInput(f); const t = f; write(m, () => [t, false]); return this; }
    setFormulas(data) {
      const m = me(this); matrix('setFormulas', data, m);
      const text = data.map((row) => row.map((f) => toInput(f)));
      write(m, (i, j) => [text[i][j], false]);
      return this;
    }
    clear() { const m = me(this); write(m, () => ['', false]); return this; }
    clearContent() { return this.clear(); }
    getA1Notation() {
      const m = me(this), a = colLetters(m.c0 - 1) + m.r0;
      return m.nr === 1 && m.nc === 1 ? a : a + ':' + colLetters(m.c0 + m.nc - 2) + (m.r0 + m.nr - 1);
    }
    getNumRows() { return me(this).nr; }
    getNumColumns() { return me(this).nc; }
    getRow() { return me(this).r0; }
    getColumn() { return me(this).c0; }
    getLastRow() { const m = me(this); return m.r0 + m.nr - 1; }
    getLastColumn() { const m = me(this); return m.c0 + m.nc - 1; }
    getSheet() { return me(this).d.api; }
    offset(rowOffset, columnOffset, numRows, numColumns) {
      const m = me(this);
      if (!Number.isInteger(rowOffset) || !Number.isInteger(columnOffset)) return badArgs('Range.offset', [...arguments]);
      return newRange(m.d, m.r0 + rowOffset, m.c0 + columnOffset, numRows === undefined ? m.nr : numRows, numColumns === undefined ? m.nc : numColumns);
    }
  }
  const noRange = ['setBackground', 'setBackgrounds', 'setFontWeight', 'setFontColor', 'setFontSize', 'setFontStyle', 'setNumberFormat', 'setNumberFormats', 'setHorizontalAlignment', 'setVerticalAlignment',
    'setWrap', 'setBorder', 'setNote', 'setNotes', 'merge', 'mergeAcross', 'breakApart', 'sort', 'createFilter', 'setDataValidation', 'getDataValidation', 'insertCheckboxes', 'protect',
    'copyTo', 'moveTo', 'autoFill', 'activate', 'setFormulaR1C1', 'getBackground', 'getBackgrounds', 'getFontWeight', 'getNumberFormat', 'getNote', 'getValuesByColumn', 'getRichTextValue', 'setRichTextValue',
    'setFontFamily', 'setTextRotation', 'removeDuplicates', 'trimWhitespace', 'randomize', 'check', 'uncheck', 'canEdit', 'isBlank', 'getFontColor'];
  for (const n of noRange) Object.defineProperty(Range.prototype, n, { value: function () { return unavailable('Range.' + n); }, writable: true, configurable: true });

  // ---- Sheet ----
  const sheetData = new WeakMap();
  class Sheet {
    getName() { return sdata(this).name; }
    getSheetName() { return this.getName(); }
    getRange(a, b, c, d) {
      const s = sdata(this);
      if (typeof a === 'string' && b === undefined) {
        if (a.length > 80) return fail(OUTSIDE);
        let ref = a, d0 = s;
        const bang = a.lastIndexOf('!');
        if (bang >= 0) {
          let n = a.slice(0, bang); if (n.length > 1 && n[0] === "'" && n[n.length - 1] === "'") n = n.slice(1, -1).replace(/''/g, "'");
          d0 = sheets.find((x) => x.name === n); if (!d0) fail("Range not found; the sheet '" + n + "' does not exist.");
          ref = a.slice(bang + 1);
        }
        const parts = ref.split(':');
        if (parts.length > 2) fail("The range reference '" + a + "' is not valid.");
        const p = parseEnd(parts[0]), q = parts.length === 2 ? parseEnd(parts[1]) : p;
        if (!p || !q || (parts.length === 1 && (p[0] === 0 || p[1] === 0))) fail("The range reference '" + a + "' is not valid.");
        const e = extent(d0);
        // whole columns and rows cover the used area (at least one row or column)
        const r1 = Math.min(p[0] || 1, q[0] || 1), r2 = p[0] && q[0] ? Math.max(p[0], q[0]) : Math.max(e.r, 1);
        const c1 = Math.min(p[1] || 1, q[1] || 1), c2 = p[1] && q[1] ? Math.max(p[1], q[1]) : Math.max(e.c, 1);
        return newRange(d0, r1, c1, r2 - r1 + 1, c2 - c1 + 1);
      }
      if (typeof a === 'number' && typeof b === 'number' && (c === undefined || typeof c === 'number') && (d === undefined || typeof d === 'number'))
        return newRange(s, a, b, c === undefined ? 1 : c, d === undefined ? 1 : d);
      return badArgs('Sheet.getRange', [...arguments]);
    }
    getDataRange() { const s = sdata(this), e = extent(s); return newRange(s, 1, 1, Math.max(e.r, 1), Math.max(e.c, 1)); }
    getLastRow() { return extent(sdata(this)).r; }
    getLastColumn() { return extent(sdata(this)).c; }
    appendRow(row) {
      const s = sdata(this);
      if (!Array.isArray(row) || row.some(Array.isArray)) return badArgs('Sheet.appendRow', [row]);
      if (!row.length) fail('Cannot append an empty row.');
      const r = extent(s).r + 1, text = row.map(toInput);
      if (r > MAX_ROWS || row.length > MAX_COLS) fail(OUTSIDE);
      for (let j = 0; j < row.length; j++) put(s, r - 1, j, text[j], row[j] instanceof Date);
      return this;
    }
    clear() { const s = sdata(this); for (const key of [...s.cells.keys()]) put(s, Math.floor(key / KEY), key % KEY, '', false); return this; }
    clearContents() { return this.clear(); }
    getParent() { return spreadsheet; }
  }
  for (const n of ['deleteRows', 'deleteColumns', 'insertRows', 'insertColumns', 'insertRowAfter', 'insertRowBefore', 'setFrozenRows', 'setFrozenColumns', 'sort', 'setName', 'hideSheet', 'showSheet',
    'getMaxRows', 'getMaxColumns', 'setColumnWidth', 'setRowHeight', 'autoResizeColumn', 'activate', 'protect', 'getFilter', 'getCharts', 'newChart', 'getSheetId', 'copyTo', 'setTabColor'])
    Object.defineProperty(Sheet.prototype, n, { value: function () { return unavailable('Sheet.' + n); }, writable: true, configurable: true });
  const sdata = (s) => sheetData.get(s) || fail('This is not a sheet.');
  function apiOf(d) { if (!d.api) { d.api = new Sheet(); sheetData.set(d.api, d); } return d.api; }

  // ---- Spreadsheet ----
  class Spreadsheet {
    getName() { return String(opts.name || 'Spreadsheet'); }
    getActiveSheet() { return apiOf(active); }
    getSheets() { return sheets.map(apiOf); }
    getSheetByName(name) { const d = sheets.find((x) => x.name === String(name)); return d ? apiOf(d) : null; }
    getNumSheets() { return sheets.length; }
    setActiveSheet(sheet) { active = sdata(sheet); return sheet; }
    insertSheet(name) {
      if (sheets.filter((s) => s.isNew).length >= MAX_NEW_TABS) fail('A script may add at most ' + MAX_NEW_TABS + ' sheets per run.');
      let n;
      if (name === undefined) { let i = sheets.length + 1; while (sheets.some((s) => nameKey(s.name) === nameKey('Sheet' + i))) i++; n = 'Sheet' + i; } else n = String(name);
      if (!n.trim() || n.length > 31 || /[\[\]:*?\/\\]/.test(n) || /[\u0000-\u001f]/.test(n) || n.trim() !== n) fail("The sheet name '" + n + "' is not valid: 1 to 31 characters, none of []:*?/\\.");
      if (sheets.some((s) => nameKey(s.name) === nameKey(n))) fail("A sheet with the name '" + n + "' already exists. Please enter another name.");
      const d = makeSheetData(n, true); sheets.push(d); active = d;
      return apiOf(d);
    }
    getSpreadsheetTimeZone() { return 'Etc/UTC'; }
    getId() { return ''; }
    getUrl() { return ''; }
    getLastRow() { return this.getActiveSheet().getLastRow(); }
    getLastColumn() { return this.getActiveSheet().getLastColumn(); }
    getRange(a) { return this.getActiveSheet().getRange(...arguments); }
    getDataRange() { return this.getActiveSheet().getDataRange(); }
    appendRow(r) { return this.getActiveSheet().appendRow(r); }
    flush() {}
  }
  for (const n of ['deleteSheet', 'duplicateActiveSheet', 'copy', 'rename', 'addEditor', 'addViewer', 'getEditors', 'getViewers', 'toast', 'setSpreadsheetTimeZone', 'getSheetId', 'moveActiveSheet', 'getNamedRanges', 'setNamedRange', 'insertSheetWithData'])
    Object.defineProperty(Spreadsheet.prototype, n, { value: function () { return unavailable('Spreadsheet.' + n); }, writable: true, configurable: true });
  const spreadsheet = new Spreadsheet();
  if (!sheets.length) { const d = makeSheetData('Sheet1', false); sheets.push(d); }
  active = sheets.find((s) => s.name === snapshot.active) || sheets[0];

  const SpreadsheetApp = {
    getActiveSpreadsheet() { return spreadsheet; },
    getActive() { return spreadsheet; },
    getActiveSheet() { return spreadsheet.getActiveSheet(); },
    getActiveRange() { return fail('SpreadsheetApp.getActiveRange is not available in Evolve Grid: scripts do not see the selection. Use getRange.'); },
    flush() {},
  };
  for (const n of ['openById', 'openByUrl', 'create', 'getUi', 'newDataValidation', 'newConditionalFormatRule', 'newRichTextValue', 'getSelection', 'getCurrentCell'])
    SpreadsheetApp[n] = function () { return unavailable('SpreadsheetApp.' + n); };

  // ---- services that cannot exist here: every call says so (the throw happens in a call, so its line number is the script's) ----
  const gone = (name) => new Proxy({}, { get(_, p) { if (p === Symbol.toPrimitive || p === 'toString' || p === 'then' || typeof p === 'symbol') return undefined; return function () { return unavailable(name + '.' + String(p)); }; }, set() { return unavailable(name); } });
  const SERVICES = ['UrlFetchApp', 'GmailApp', 'MailApp', 'DriveApp', 'DocumentApp', 'SlidesApp', 'FormApp', 'CalendarApp', 'ContactsApp', 'PropertiesService', 'CacheService', 'LockService', 'ScriptApp',
    'HtmlService', 'ContentService', 'Session', 'Utilities', 'XmlService', 'Charts', 'DataStudioApp', 'CardService', 'ChartsService', 'LanguageApp', 'Maps', 'BigQuery', 'Sheets', 'Drive', 'Gmail', 'Calendar', 'JdbcService', 'UserProperties', 'ScriptProperties', 'ScriptDb', 'OAuth2', 'Browser', 'MimeType'];
  for (const n of SERVICES) G[n] = gone(n);
  // `Browser.msgBox` and friends are the old UI calls: also a clear refusal
  for (const [k, v] of Object.entries({ SpreadsheetApp, Logger, console: consoleObj })) G[k] = v;
  // no timers or scripted network or dynamic code beyond the language itself
  for (const n of ['setTimeout', 'setInterval', 'fetch', 'XMLHttpRequest', 'WebSocket', 'importScripts', 'postMessage']) G[n] = function () { return unavailable(n); };

  // ---- the end of a run: the writes as operations ----
  function ops() {
    const out = [];
    for (const d of sheets) if (d.isNew) out.push({ op: 'tab', name: d.name });
    let cells = 0;
    for (const d of sheets) {
      if (!d.dirty.size) continue;
      const keys = [...d.dirty].sort((a, b) => a - b);
      // runs of columns in a row, then equal runs in following rows join into one block
      const runs = [];
      for (let i = 0; i < keys.length;) {
        const r = Math.floor(keys[i] / KEY), c0 = keys[i] % KEY; let c1 = c0, j = i + 1;
        while (j < keys.length && keys[j] === keys[j - 1] + 1 && Math.floor(keys[j] / KEY) === r) { c1 = keys[j] % KEY; j++; }
        runs.push({ r, c0, c1 }); i = j;
      }
      for (let i = 0; i < runs.length;) {
        const a = runs[i]; let j = i + 1;
        while (j < runs.length && runs[j].r === runs[j - 1].r + 1 && runs[j].c0 === a.c0 && runs[j].c1 === a.c1) j++;
        const data = [];
        for (let r = a.r; r < a.r + (j - i); r++) { const row = []; for (let c = a.c0; c <= a.c1; c++) { const cell = d.cells.get(r * KEY + c); row.push(cell ? cell.i : ''); } data.push(row); }
        cells += (j - i) * (a.c1 - a.c0 + 1);
        out.push({ op: 'set', tab: d.name, r: a.r, c: a.c0, data });
        i = j;
      }
    }
    if (out.length > MAX_OPS) throw new Error('The script made too many separate changes (' + out.length + ').');
    if (cells > MAX_CELLS) throw new Error('The script wrote more than ' + MAX_CELLS + ' cells.');
    return out;
  }
  return {
    finish() {
      let error = null, o = [];
      try { o = ops(); } catch (e) { error = String((e && e.message) || e); }
      return JSON.stringify({ logs, ops: error ? [] : o, error });
    },
  };
})()
