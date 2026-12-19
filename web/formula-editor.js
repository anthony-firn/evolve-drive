// The formula editor of Evolve Grid: an expandable multi-line formula bar with syntax colours, function
// completion and an argument hint. Tokens and the function list come from the formula engine itself
// (wasm: formulaTokens, formulaFunctions), so what is coloured is what the engine reads.
//
// Highlighting uses the overlay technique: a real <textarea> with transparent text sits on top of a mirror
// <div> that holds the same text split into coloured <span>s (createElement and textContent only, no HTML
// strings). The textarea keeps the caret, selection, IME and screen reader text; the mirror is aria-hidden.
// CSP: no innerHTML, no style attributes; sizes go through the CSSOM (element.style).

import { formulaTokens, formulaFunctions } from './pkg/evolve_drive_wasm.js';
import { icon } from './menu.js';

const MAX_CHARS = 64 * 1024; // above this the text is shown plain (the engine refuses it too)
const REF_COLORS = 8;
const LS_KEY = 'evolve-grid.formula-bar'; // { open, h } per device
const LINE = 20; // px, one line of the bar at the default font size
const MIN_H = 32;
const OPT_LIMIT = 40;
let uid = 0;

const el = (tag, cls, text) => {
  const e = document.createElement(tag);
  if (cls) e.className = cls;
  if (text !== undefined) e.textContent = text;
  return e;
};

// ---- engine data, loaded once ----
let fnNames = null; // sorted upper case names
let help = {}; // NAME -> { a: 'arg1, [arg2, ...]', d: 'what it does' }
let helpLoad = null;
function engineFunctions() {
  if (!fnNames) {
    try { fnNames = JSON.parse(formulaFunctions()); } catch { fnNames = []; }
  }
  return fnNames;
}
function loadHelp() {
  if (!helpLoad) {
    helpLoad = fetch(new URL('./formula-help.json', import.meta.url)).then((r) => (r.ok ? r.json() : {})).then((j) => { help = j && typeof j === 'object' ? j : {}; }).catch(() => {});
  }
  return helpLoad;
}
/** { cap, t: [{k, s, e, d?, u?, r?, sh?}] } for a formula; plain text (no tokens) when it is not one or is too long. */
function tokensOf(text) {
  if (text.charAt(0) !== '=' || text.length > MAX_CHARS) return { cap: text.length > MAX_CHARS, t: [] };
  try {
    const j = JSON.parse(formulaTokens(text));
    return { cap: !!j.cap, t: Array.isArray(j.t) ? j.t : [] };
  } catch { return { cap: false, t: [] }; }
}

/** 'value1, [value2, ...]' -> nodes of text and arguments, and which arguments repeat. */
export function parseArgs(a) {
  const nodes = [];
  let depth = 0, cur = '', n = 0, groupStart = -1, lastGroup = null;
  const flush = () => { const t = cur.trim(); if (t) nodes.push(t === '...' ? { lit: '...' } : { arg: t, i: n++ }); cur = ''; };
  for (const ch of a) {
    if (ch === '[') { flush(); nodes.push({ lit: '[' }); depth++; if (depth === 1) groupStart = n; }
    else if (ch === ']') { flush(); nodes.push({ lit: ']' }); depth = Math.max(0, depth - 1); if (depth === 0) lastGroup = { from: groupStart, to: n, dots: nodes.some((x, j) => x.lit === '...' && j > 0) }; }
    else if (ch === ',') { flush(); nodes.push({ lit: ', ' }); }
    else cur += ch;
  }
  flush();
  const repeats = a.includes('...') && lastGroup ? lastGroup : null;
  return { nodes, count: n, repeat: repeats && repeats.to > repeats.from ? repeats : null };
}
/** Which argument (by index) is current when `idx` arguments have been typed before the caret. */
export function currentArg(parsed, idx) {
  if (idx < parsed.count) return idx;
  const r = parsed.repeat;
  return r ? r.from + ((idx - r.from) % (r.to - r.from)) : -1;
}

/** The innermost named function around `pos`, and how many arguments precede the caret: { name, arg } or null. */
export function callAt(toks, text, pos) {
  const stack = [];
  for (let i = 0; i < toks.length; i++) {
    const t = toks[i];
    if (t.e > pos) break;
    if (t.k === 'paren') {
      const ch = text.charAt(t.s);
      if (ch === '(' || ch === '{') {
        const prev = toks[i - 1];
        const name = ch === '(' && prev && (prev.k === 'fn') && prev.e === t.s ? text.slice(prev.s, prev.e).toUpperCase() : null;
        stack.push({ name, arg: 0, brace: ch === '{' });
      } else stack.pop();
    } else if (t.k === 'sep' && stack.length && !stack[stack.length - 1].brace) stack[stack.length - 1].arg++;
  }
  for (let i = stack.length - 1; i >= 0; i--) if (stack[i].name) return { name: stack[i].name, arg: stack[i].arg };
  return null;
}

// ---- the popup (completion list + argument hint), one per page ----
let floatEl = null, hintEl = null, listEl = null;
function floating() {
  if (!floatEl) {
    hintEl = el('div', 'fe-hint'); hintEl.hidden = true; hintEl.id = 'fe-hint';
    hintEl.setAttribute('role', 'tooltip');
    listEl = el('div', 'fe-list'); listEl.hidden = true; listEl.id = 'fe-list';
    listEl.setAttribute('role', 'listbox'); listEl.setAttribute('aria-label', 'Completions');
    floatEl = el('div', 'fe-float');
    floatEl.append(hintEl, listEl);
    // clicking in the list must not take focus from the text (that would commit the edit)
    floatEl.addEventListener('mousedown', (e) => e.preventDefault());
    document.body.append(floatEl);
  }
  return floatEl;
}

/**
 * Completion and the argument hint for a text area (the formula bar and the cell editor share it).
 * opts: { sheets: () => ['Sheet1', ...], anchor: () => DOMRect to place the popup under, tokens: () => {t} (optional) }
 */
export function attachCompletion(ta, opts = {}) {
  floating();
  loadHelp();
  const listId = 'fe-list';
  ta.setAttribute('role', 'combobox');
  ta.setAttribute('aria-autocomplete', 'list');
  ta.setAttribute('aria-haspopup', 'listbox');
  ta.setAttribute('aria-expanded', 'false');
  ta.setAttribute('aria-controls', listId);
  let items = [], sel = 0, word = null; // word: { from, to }
  const shown = () => items.length > 0 && !listEl.hidden && floatEl.dataset.owner === ta.id;

  function close() {
    if (floatEl.dataset.owner === ta.id) {
      items = []; listEl.hidden = true; hintEl.hidden = true; floatEl.classList.remove('on'); delete floatEl.dataset.owner;
    }
    ta.setAttribute('aria-expanded', 'false');
    ta.removeAttribute('aria-activedescendant');
    ta.removeAttribute('aria-describedby');
  }
  function place() {
    const r = (opts.anchor ? opts.anchor() : ta.getBoundingClientRect());
    floatEl.style.left = Math.max(4, Math.min(r.left, innerWidth - 280)) + 'px';
    floatEl.style.top = r.bottom + 4 + 'px';
    floatEl.style.maxHeight = Math.max(80, innerHeight - r.bottom - 12) + 'px';
  }
  function renderList() {
    const frag = document.createDocumentFragment();
    items.forEach((it, i) => {
      const o = el('div', 'fe-opt');
      o.id = `fe-opt-${i}`;
      o.setAttribute('role', 'option');
      o.setAttribute('aria-selected', String(i === sel));
      const sig = el('span', 'fe-sig');
      if (it.kind === 'fn') {
        const b = el('b', '', it.text.slice(0, it.typed)); sig.append(b, it.text.slice(it.typed));
        const h = help[it.text];
        sig.append(`(${h ? h.a : ''})`);
        o.append(sig);
        if (h) o.append(el('span', 'fe-desc', h.d));
      } else {
        sig.append(el('b', '', it.text.slice(0, it.typed)), it.text.slice(it.typed));
        o.append(sig, el('span', 'fe-tag', 'sheet'));
      }
      o.addEventListener('click', () => { sel = i; accept(); });
      frag.append(o);
    });
    listEl.replaceChildren(frag);
    listEl.hidden = items.length === 0;
    if (items.length) {
      ta.setAttribute('aria-activedescendant', `fe-opt-${sel}`);
      listEl.children[sel]?.scrollIntoView({ block: 'nearest' });
    }
  }
  function renderHint(call) {
    const h = call && help[call.name];
    if (!h) { hintEl.hidden = true; ta.removeAttribute('aria-describedby'); return; }
    const parsed = parseArgs(h.a), cur = currentArg(parsed, call.arg);
    const frag = document.createDocumentFragment();
    frag.append(call.name + '(');
    for (const n of parsed.nodes) {
      if (n.lit !== undefined) frag.append(n.lit);
      else frag.append(el('span', n.i === cur ? 'fe-cur' : 'fe-arg', n.arg));
    }
    frag.append(')', el('span', 'fe-desc', h.d));
    hintEl.replaceChildren(frag);
    hintEl.hidden = false;
    ta.setAttribute('aria-describedby', hintEl.id);
  }

  /** Words that may be completed: not inside a string, after '=' or an operator. */
  function context() {
    const text = ta.value, pos = ta.selectionStart;
    if (text.charAt(0) !== '=' || ta.selectionEnd !== pos || pos < 2) return null;
    let from = pos;
    while (from > 1 && /[A-Za-z0-9_.]/.test(text.charAt(from - 1))) from--;
    const w = text.slice(from, pos);
    if (!w || !/^[A-Za-z_]/.test(w)) return null;
    let b = from - 1;
    while (b > 0 && /\s/.test(text.charAt(b))) b--;
    const before = text.charAt(b);
    if (!(b === 0 || '=+-*/^&<>(,;{:'.includes(before))) return null;
    // inside a string or a quoted sheet name?
    const toks = (opts.tokens ? opts.tokens() : tokensOf(text)).t;
    for (const t of toks) {
      if (t.s >= pos || text.charAt(t.s) !== '"') continue;
      if ((t.k === 'str' && t.e > pos) || (t.k === 'error' && t.e >= pos)) return null; // an open or closed string around the caret
    }
    return { from, to: pos, w, toks };
  }

  function update() {
    if (document.activeElement !== ta) { close(); return; }
    const cx = context();
    const text = ta.value;
    let call = null;
    if (text.charAt(0) === '=') {
      const toks = cx ? cx.toks : (opts.tokens ? opts.tokens() : tokensOf(text)).t;
      call = callAt(toks, text, ta.selectionStart);
    }
    let found = [];
    if (cx) {
      const up = cx.w.toUpperCase();
      // the documented (common) functions first, shorter names before longer ones, then alphabetical
      const rank = (n) => (help[n] ? 0 : 1000) + n.length;
      found = engineFunctions().filter((n) => n.startsWith(up)).sort((x, y) => rank(x) - rank(y) || (x < y ? -1 : 1)).slice(0, OPT_LIMIT)
        .map((n) => ({ kind: 'fn', text: n, typed: up.length }));
      if (found.length < OPT_LIMIT) {
        for (const s of (opts.sheets ? opts.sheets() : [])) {
          if (s.toUpperCase().startsWith(up) && s.length > 0) found.push({ kind: 'sheet', text: s, typed: up.length });
        }
      }
      // a word that already is exactly one function and is followed by '(' needs no list
      if (found.length === 1 && found[0].kind === 'fn' && found[0].text === up && text.charAt(cx.to) === '(') found = [];
    }
    items = found; sel = Math.min(sel, Math.max(0, items.length - 1)); word = cx ? { from: cx.from, to: cx.to } : null;
    if (!items.length && !call) { close(); return; }
    floatEl.dataset.owner = ta.id;
    floatEl.classList.add('on');
    renderHint(items.length ? null : call);
    renderList();
    ta.setAttribute('aria-expanded', String(items.length > 0));
    place();
  }

  function insert(from, to, str) {
    ta.setSelectionRange(from, to);
    if (!document.execCommand || !document.execCommand('insertText', false, str)) {
      ta.setRangeText(str, from, to, 'end');
      ta.dispatchEvent(new Event('input', { bubbles: true }));
    }
  }
  function accept() {
    const it = items[sel];
    if (!it || !word) return;
    const text = ta.value;
    let str, caretAfter;
    if (it.kind === 'fn') {
      str = it.text + (text.charAt(word.to) === '(' ? '' : '(');
      caretAfter = word.from + it.text.length + 1;
    } else {
      str = (/^[A-Za-z_][A-Za-z0-9_.]*$/.test(it.text) ? it.text : `'${it.text.replace(/'/g, "''")}'`) + '!';
      caretAfter = word.from + str.length;
    }
    const { from, to } = word;
    close();
    insert(from, to, str);
    ta.setSelectionRange(caretAfter, caretAfter);
    update();
  }

  // Registered before the owner's own key handler (same element, same event): handled keys stop there.
  ta.addEventListener('keydown', (e) => {
    if (e.isComposing || e.keyCode === 229) return; // an input method is composing: its Enter picks a candidate
    // a new line inside the formula: Alt+Enter or Ctrl+Enter (plain Enter commits, as in any cell)
    if (e.key === 'Enter' && (e.altKey || e.ctrlKey)) {
      e.preventDefault(); e.stopImmediatePropagation();
      if (!document.execCommand || !document.execCommand('insertText', false, '\n')) {
        ta.setRangeText('\n', ta.selectionStart, ta.selectionEnd, 'end');
        ta.dispatchEvent(new Event('input', { bubbles: true }));
      }
      return;
    }
    if (shown()) {
      if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
        e.preventDefault(); e.stopImmediatePropagation();
        sel = (sel + (e.key === 'ArrowDown' ? 1 : items.length - 1)) % items.length;
        renderList();
        return;
      }
      if ((e.key === 'Tab' && !e.shiftKey) || (e.key === 'Enter' && !e.altKey && !e.ctrlKey && !e.shiftKey)) {
        e.preventDefault(); e.stopImmediatePropagation();
        accept();
        return;
      }
      if (e.key === 'Escape') { e.preventDefault(); e.stopImmediatePropagation(); close(); return; }
    } else if (e.key === 'Escape' && floatEl.dataset.owner === ta.id) {
      close(); // only the argument hint was open: Esc still cancels the edit
    }
  });
  ta.addEventListener('input', update);
  ta.addEventListener('keyup', (e) => { if (!['ArrowDown', 'ArrowUp', 'Tab', 'Enter', 'Escape', 'Shift', 'Control', 'Alt'].includes(e.key)) update(); });
  ta.addEventListener('click', update);
  ta.addEventListener('blur', close);
  ta.addEventListener('focus', () => { if (ta.value.charAt(0) === '=') update(); });
  // a value set from the outside (the other editor, a cancel) closes the list
  return { close, update };
}

// ---- the formula bar ----
const readPrefs = () => {
  try {
    const p = JSON.parse(localStorage.getItem(LS_KEY) || '{}');
    return { open: p.open === true, h: Number.isFinite(p.h) ? p.h : 8 * LINE + 12 };
  } catch { return { open: false, h: 8 * LINE + 12 }; }
};
const savePrefs = (p) => { try { localStorage.setItem(LS_KEY, JSON.stringify(p)); } catch { /* private mode: not kept */ } };

/**
 * Builds the formula bar field. Returns { field, toggle, input, refs }:
 *  - field: put it after the cell name; toggle: the chevron button, put it at the end of the row;
 *  - input: the <textarea> (set .value, listen to input and keydown like for an <input>);
 *  - opts.sheets(): sheet names for completion; opts.onRefs(list): the distinct ranges named in the formula,
 *    [{ i: colour index, sh, r: [r0, c0, r1, c1] }], called whenever the text changes.
 */
export function createFormulaBar(opts = {}) {
  const n = ++uid;
  const prefs = readPrefs();
  const ta = el('textarea', 'fe-ta');
  ta.id = 'formula';
  ta.rows = 1;
  ta.setAttribute('aria-label', opts.label || 'Formula bar');
  ta.setAttribute('autocomplete', 'off');
  ta.setAttribute('autocapitalize', 'off');
  ta.setAttribute('autocorrect', 'off');
  ta.setAttribute('spellcheck', 'false');
  const mirror = el('div', 'fe-mirror');
  mirror.setAttribute('aria-hidden', 'true');
  const grip = el('div', 'fe-grip');
  grip.id = `fe-grip-${n}`;
  grip.setAttribute('role', 'separator');
  grip.setAttribute('aria-orientation', 'horizontal');
  grip.setAttribute('aria-label', 'Resize the formula bar');
  grip.tabIndex = 0;
  const box = el('div', 'fe-box');
  box.append(mirror, ta, grip);
  const field = el('div', 'fe');
  field.id = `fe-${n}`;
  field.append(box);
  const toggle = el('button', 'fe-toggle');
  toggle.type = 'button';
  toggle.id = 'fe-toggle';
  toggle.append(icon('down', 'ico'));
  toggle.setAttribute('aria-controls', field.id);

  // ---- height ----
  const maxH = () => Math.max(MIN_H * 2, Math.floor(innerHeight * 0.5));
  const clampH = (v) => Math.max(MIN_H, Math.min(maxH(), Math.round(v)));
  let open = prefs.open, height = clampH(prefs.h);
  function applyHeight() {
    field.classList.toggle('open', open);
    ta.setAttribute('wrap', open ? 'soft' : 'off');
    if (open) height = clampH(height);
    box.style.height = open ? height + 'px' : '';
    toggle.setAttribute('aria-expanded', String(open));
    const label = open ? 'Collapse the formula bar' : 'Expand the formula bar';
    toggle.title = label; toggle.setAttribute('aria-label', label);
    grip.setAttribute('aria-valuemin', String(MIN_H)); grip.setAttribute('aria-valuemax', String(maxH()));
    grip.setAttribute('aria-valuenow', String(open ? height : MIN_H));
    syncScroll();
  }
  const persist = () => savePrefs({ open, h: height });
  function setOpen(v, keepFocus = true) {
    open = v; applyHeight(); persist();
    if (keepFocus && document.activeElement === ta) ta.focus();
  }
  // buttons and the grip must not take focus away from the text (a blur would end the edit)
  for (const e of [toggle, grip]) e.addEventListener('mousedown', (ev) => ev.preventDefault());
  toggle.addEventListener('click', () => setOpen(!open));
  let drag = null;
  grip.addEventListener('pointerdown', (e) => {
    if (e.button !== 0) return;
    e.preventDefault();
    grip.setPointerCapture(e.pointerId);
    drag = { y: e.clientY, h: open ? height : box.getBoundingClientRect().height, wasOpen: open };
    grip.classList.add('drag');
  });
  grip.addEventListener('pointermove', (e) => {
    if (!drag) return;
    const v = clampH(drag.h + e.clientY - drag.y);
    open = v > MIN_H + 4; height = Math.max(v, MIN_H);
    applyHeight();
  });
  const endDrag = () => { if (!drag) return; drag = null; grip.classList.remove('drag'); persist(); if (document.activeElement === document.body) ta.focus(); };
  grip.addEventListener('pointerup', endDrag);
  grip.addEventListener('pointercancel', endDrag);
  grip.addEventListener('keydown', (e) => {
    const d = e.key === 'ArrowDown' ? LINE : e.key === 'ArrowUp' ? -LINE : 0;
    if (!d) return;
    e.preventDefault();
    const v = clampH((open ? height : MIN_H) + d);
    open = v > MIN_H; height = Math.max(v, MIN_H); applyHeight(); persist();
  });
  const onResize = () => { if (field.isConnected) applyHeight(); };
  const onKey = (e) => { if (e.ctrlKey && e.shiftKey && !e.altKey && e.key.toLowerCase() === 'f' && field.isConnected) { e.preventDefault(); setOpen(!open); } };
  addEventListener('resize', onResize);
  document.addEventListener('keydown', onKey);

  // ---- the mirror ----
  let lastText = null, parenSpans = [], pairs = new Map(), matched = [], lastTokens = { cap: false, t: [] };
  function paint() {
    const text = ta.value;
    if (text === lastText) return;
    lastText = text;
    const tk = tokensOf(text);
    lastTokens = tk;
    const frag = document.createDocumentFragment();
    const refIx = new Map(), refList = [];
    parenSpans = []; pairs = new Map();
    const open = [];
    let at = 0;
    for (const t of tk.t) {
      if (t.s < at || t.e > text.length || t.e <= t.s) continue; // never trust offsets
      if (t.s > at) frag.append(text.slice(at, t.s));
      const sp = el('span', 'fe-' + t.k, text.slice(t.s, t.e));
      if (t.k === 'ref' || t.k === 'sheetref') {
        if (Array.isArray(t.r) && t.r.length === 4) {
          const key = (t.sh || '').toLowerCase() + '!' + t.r.join(',');
          if (!refIx.has(key)) { refIx.set(key, refList.length % REF_COLORS); refList.push({ i: refList.length % REF_COLORS, sh: t.sh || null, r: t.r }); }
          sp.classList.add('fe-r' + refIx.get(key));
        }
      } else if (t.k === 'paren') {
        sp.classList.add('fe-d' + ((t.d || 0) % 4));
        if (t.u) sp.classList.add('fe-bad');
        const ch = text.charAt(t.s);
        parenSpans.push({ sp, s: t.s, e: t.e });
        const idx = parenSpans.length - 1;
        if (ch === '(' || ch === '{') open.push({ idx, ch });
        else if (open.length && open[open.length - 1].ch === (ch === ')' ? '(' : '{')) { const o = open.pop(); pairs.set(o.idx, idx); pairs.set(idx, o.idx); }
      }
      frag.append(sp);
      at = t.e;
    }
    if (at < text.length) frag.append(text.slice(at));
    if (text.endsWith('\n') || text === '') frag.append('​'); // a last empty line keeps its height
    mirror.replaceChildren(frag);
    matched = [];
    syncScroll();
    markMatch();
    if (opts.onRefs) opts.onRefs(refList);
  }
  function markMatch() {
    for (const sp of matched) sp.classList.remove('fe-match');
    matched = [];
    if (document.activeElement !== ta || ta.selectionStart !== ta.selectionEnd) return;
    const pos = ta.selectionStart;
    // prefer the bracket just before the caret (like most editors), then the one after it
    const before = parenSpans.findIndex((p) => p.e === pos), after = parenSpans.findIndex((p) => p.s === pos);
    const pick = [before, after].find((i) => i >= 0 && pairs.has(i));
    if (pick === undefined) return;
    for (const i of [pick, pairs.get(pick)]) { parenSpans[i].sp.classList.add('fe-match'); matched.push(parenSpans[i].sp); }
  }
  function syncScroll() {
    mirror.scrollTop = ta.scrollTop;
    mirror.scrollLeft = ta.scrollLeft;
  }
  ta.addEventListener('scroll', syncScroll);
  ta.addEventListener('input', paint);
  const onSel = () => { if (document.activeElement === ta) markMatch(); };
  document.addEventListener('selectionchange', onSel);
  ta.addEventListener('blur', markMatch);
  ta.addEventListener('focus', markMatch);

  // a value set from code (selecting another cell, cancelling, the cell editor) repaints too
  const desc = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value');
  Object.defineProperty(ta, 'value', {
    configurable: true,
    get() { return desc.get.call(ta); },
    set(v) { desc.set.call(ta, v); paint(); if (floatEl && floatEl.dataset.owner === ta.id) completion.close(); },
  });

  const completion = attachCompletion(ta, { sheets: opts.sheets, anchor: () => box.getBoundingClientRect(), tokens: () => (paint(), lastTokens) });

  applyHeight();
  paint();
  const destroy = () => { removeEventListener('resize', onResize); document.removeEventListener('keydown', onKey); document.removeEventListener('selectionchange', onSel); completion.close(); };
  return { field, toggle, input: ta, refresh: paint, isOpen: () => open, setOpen, destroy };
}
