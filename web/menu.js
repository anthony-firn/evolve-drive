// One small menu component used everywhere: right-click, Shift+F10 / menu key, long-press and the "..." buttons.
// Items: { label, hint, icon, id, run, disabled, danger, sub: [items] } or '-' for a separator.
// All text is set with textContent. Icons are static SVG path data below (no icon font, no downloads).

const ICONS = {
  undo: 'M9 14 4 9l5-5M4 9h10a6 6 0 0 1 0 12h-3', redo: 'm15 14 5-5-5-5M20 9H10a6 6 0 0 0 0 12h3',
  bold: 'M7 5h6a3.5 3.5 0 0 1 0 7H7zM7 12h7a3.5 3.5 0 0 1 0 7H7z', italic: 'M19 4h-9M14 20H5M15 4 9 20',
  more: 'M5 12h.01M12 12h.01M19 12h.01', back: 'M15 18l-6-6 6-6', next: 'm9 18 6-6-6-6',
  folder: 'M3 6a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v9a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z',
  file: 'M14 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8zM14 3v5h5',
  sheet: 'M4 5a1 1 0 0 1 1-1h14a1 1 0 0 1 1 1v14a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1zM4 10h16M4 15h16M10 4v16',
  plus: 'M12 5v14M5 12h14', trash: 'M4 7h16M10 11v6M14 11v6M6 7l1 13h10l1-13M9 7V4h6v3',
  edit: 'M4 20h4L19 9l-4-4L4 16zM13 7l4 4', download: 'M12 4v11m-5-4 5 5 5-5M5 20h14', upload: 'M12 16V5m-5 4 5-5 5 5M5 20h14',
  move: 'M5 12h14m-5-5 5 5-5 5', copy: 'M9 9h10v11H9zM5 15V4h10', cut: 'M6 6a3 3 0 1 0 0 .01M6 18a3 3 0 1 0 0 .01M8 8l12 12M8 16 20 4',
  paste: 'M9 4h6v3H9zM7 5H5v16h14V5h-2', clear: 'M5 5l14 14M19 5 5 19', file2: 'M14 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8z',
  tab: 'M3 7h18v12H3zM3 7l2-3h6l2 3', check: 'm5 12 5 5 9-10',
  underline: 'M7 4v7a5 5 0 0 0 10 0V4M5 20h14', strike: 'M5 12h14M16 7a4 3 0 0 0-4-2c-2.5 0-4 1.2-4 2.8 0 4 8 2.4 8 6.4 0 1.8-1.8 2.8-4 2.8a4.6 3.4 0 0 1-4.4-2.5',
  textcolor: 'M8 15 12 5l4 10M9.4 12h5.2M5 20h14', fillcolor: 'm5 12 7-7 7 7-6 6a2 2 0 0 1-2.8 0zM5 12h14M20 16c0 1.2-.8 2-1.5 2S17 17.2 17 16c.5-1 1-1.6 1.5-2.2.5.6 1.5 1.2 1.5 2.2',
  borders: 'M4 4h16v16H4zM12 4v16M4 12h16', merge: 'M4 4h16v16H4zM4 9h5m6 0h5M9 9v2M15 9v2M9 15h6m-3-3v6',
  alignleft: 'M4 6h16M4 10h10M4 14h16M4 18h10', aligncenter: 'M4 6h16M7 10h10M4 14h16M7 18h10', alignright: 'M4 6h16M10 10h10M4 14h16M10 18h10',
  valigntop: 'M4 4h16M12 20V8m-4 4 4-4 4 4', valignmid: 'M4 12h16M12 4v4m-3-2 3 2 3-2M12 20v-4m-3 2 3-2 3 2', valignbottom: 'M4 20h16M12 4v12m-4-4 4 4 4-4',
  wrap: 'M4 6h16M4 12h13a3 3 0 0 1 0 6h-4m2-2-2 2 2 2M4 18h5', paint: 'M6 4h10v5H6zM16 6.5h2.5v5H11v3M9.5 14.5h3V21h-3z',
  clearfmt: 'M6 5h12M12 5l-2 14M9 19h6M4 4l16 16', decless: 'M8 11h.01M15 2a3 4.5 0 0 1 0 9a3 4.5 0 0 1 0-9zM20 18H5m3-3-3 3 3 3', decmore: 'M3 11h.01M9 2a2.6 4.5 0 0 1 0 9a2.6 4.5 0 0 1 0-9zM17 2a2.6 4.5 0 0 1 0 9a2.6 4.5 0 0 1 0-9zM4 18h15m-3-3 3 3-3 3',
  down: 'm6 9 6 6 6-6', gridlines: 'M4 4h16v16H4zM4 9h16M4 15h16M9 4v16M15 4v16',
  hide: 'M3 12s3.5-6 9-6 9 6 9 6-3.5 6-9 6-9-6-9-6zM4 4l16 16', show: 'M3 12s3.5-6 9-6 9 6 9 6-3.5 6-9 6-9-6-9-6zM12 10a2 2 0 1 0 0 4 2 2 0 0 0 0-4',
  freeze: 'M4 4h16v16H4zM4 9h16M9 4v16',
  home: 'M3 11 12 4l9 7M5 10v9h5v-5h4v5h5v-9', share: 'M12 15V3M8 7l4-4 4 4M5 13v7h14v-7',
  search: 'M11 4a7 7 0 1 0 0 14 7 7 0 0 0 0-14zM21 21l-5-5', sort: 'M7 4v16m-3-3 3 3 3-3M17 20V4m-3 3 3-3 3 3',
  filter: 'M4 5h16l-6 8v6l-4-2v-4z', link: 'M10 14a4 4 0 0 0 5.7 0l3-3a4 4 0 0 0-5.7-5.7l-1 1M14 10a4 4 0 0 0-5.7 0l-3 3a4 4 0 0 0 5.7 5.7l1-1',
  devices: 'M4 5h12v9H4zM2 18h16M19 9h3v10h-3z', zoom: 'M11 4a7 7 0 1 0 0 14 7 7 0 0 0 0-14zM21 21l-5-5M8 11h6M11 8v6',
  help: 'M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18zM9.5 9.5a2.5 2.5 0 1 1 3.5 2.3c-.7.4-1 .9-1 1.7M12 17h.01',
  close: 'M6 6l12 12M18 6 6 18', up: 'm6 15 6-6 6 6',
};
export function icon(name, cls = 'ico') {
  // Built with createElementNS and setAttribute only: no HTML parsing, so it works under Trusted Types.
  const NS = 'http://www.w3.org/2000/svg';
  const svg = document.createElementNS(NS, 'svg');
  const attrs = { viewBox: '0 0 24 24', width: '16', height: '16', fill: 'none', stroke: 'currentColor', 'stroke-width': '1.8', 'stroke-linecap': 'round', 'stroke-linejoin': 'round', 'aria-hidden': 'true' };
  for (const [k, v] of Object.entries(attrs)) svg.setAttribute(k, v);
  svg.setAttribute('class', String(cls));
  const path = document.createElementNS(NS, 'path');
  path.setAttribute('d', ICONS[name] || '');
  svg.append(path);
  return svg;
}

// Border-place icons: a faint dotted 2 x 2 grid with the edges the command sets drawn solid, as in other spreadsheets.
const EDGE = { t: 'M3 3h14', b: 'M3 17h14', l: 'M3 3v14', r: 'M17 3v14', h: 'M3 10h14', v: 'M10 3v14' };
const BORDER_ON = { all: 'tblrhv', inner: 'hv', horizontal: 'h', vertical: 'v', outer: 'tblr', left: 'l', top: 't', right: 'r', bottom: 'b', clear: '' };
export function borderIcon(place) {
  const NS = 'http://www.w3.org/2000/svg';
  const svg = document.createElementNS(NS, 'svg');
  for (const [k, v] of Object.entries({ viewBox: '0 0 20 20', width: '20', height: '20', fill: 'none', 'aria-hidden': 'true', class: 'ico bi' })) svg.setAttribute(k, v);
  const line = (d, cls) => { const p = document.createElementNS(NS, 'path'); p.setAttribute('d', d); p.setAttribute('class', cls); svg.append(p); };
  line(Object.values(EDGE).join(''), 'bi-dim');
  const on = BORDER_ON[place] ?? '';
  for (const k of on) line(EDGE[k], 'bi-on');
  if (place === 'clear') line('M5 5l10 10M15 5 5 15', 'bi-on');
  return svg;
}

let current = null; // { el, close }
export function closeMenu() { if (current) current.close(); }
export const isMenuOpen = () => !!current;

/** Opens a menu at viewport point (x, y). Returns focus to `returnTo` on close. */
export function openMenu(x, y, items, { returnTo = document.activeElement, onEdge = null, runFocus = null, onClose = null } = {}) {
  closeMenu();
  let stack = [{ items, title: '' }];
  const el = document.createElement('div');
  el.className = 'menu'; el.setAttribute('role', 'menu'); el.tabIndex = -1;
  document.body.append(el);
  let idx = -1;
  const rows = () => [...el.querySelectorAll('[role=menuitem]')];
  const mark = (i) => {
    const r = rows(); if (!r.length) return;
    idx = (i + r.length) % r.length;
    for (const [j, b] of r.entries()) b.classList.toggle('hot', j === idx);
    r[idx].scrollIntoView({ block: 'nearest' });
  };
  const place = () => {
    const m = 6, w = el.offsetWidth, hh = el.offsetHeight;
    el.style.left = Math.max(m, Math.min(x, innerWidth - w - m)) + 'px';
    el.style.top = Math.max(m, Math.min(y, innerHeight - hh - m)) + 'px';
  };
  const close = () => {
    if (current && current.el === el) current = null;
    el.remove();
    document.removeEventListener('pointerdown', away, true);
    document.removeEventListener('keydown', onKey, true);
    removeEventListener('resize', close); removeEventListener('blur', close);
    if (onClose) onClose();
    // the page may have been drawn again while the menu was open: the control with the same id then gets the focus
    const back = returnTo && (returnTo.isConnected ? returnTo : returnTo.id ? document.getElementById(returnTo.id) : null);
    if (back && back.focus) back.focus();
  };
  const away = (ev) => { if (!el.contains(ev.target)) close(); };
  const act = (it) => {
    if (it.disabled) return;
    if (it.sub) { stack.push({ items: it.sub, title: it.label }); draw(1); return; } // on its first item, past the way back
    const keepFocus = (runFocus && runFocus()) || returnTo;
    close();
    if (it.run) { if (keepFocus && keepFocus.isConnected && keepFocus.focus) keepFocus.focus(); it.run(); }
  };
  function draw(first = -1) {
    const top = stack[stack.length - 1];
    const list = top.items.filter(Boolean);
    const kids = [];
    if (stack.length > 1) {
      kids.push(btn({ label: top.title, icon: 'back', run: () => { stack.pop(); draw(0); }, back: true }, true));
      kids.push(sepEl());
    }
    for (const it of list) kids.push(it === '-' ? sepEl() : btn(it));
    el.replaceChildren(...kids);
    el.classList.toggle('scroll', list.length > 12);
    place(); mark(first);
  }
  const sepEl = () => Object.assign(document.createElement('div'), { className: 'msep', role: 'separator' });
  function btn(it, isBack = false) {
    const b = document.createElement('button');
    b.type = 'button'; b.className = 'mi' + (it.danger ? ' danger' : '') + (isBack ? ' mback' : '');
    b.setAttribute('role', 'menuitem'); if (it.id) b.id = it.id;
    if (it.disabled) b.setAttribute('aria-disabled', 'true');
    b.tabIndex = -1;
    const ic = document.createElement('span'); ic.className = 'mic'; if (it.icon) ic.append(icon(it.icon));
    const lb = document.createElement('span'); lb.className = 'mlb'; lb.textContent = it.label;
    b.append(ic, lb);
    if (it.hint || it.sub) { const hn = document.createElement('span'); hn.className = 'mhint'; if (it.sub) hn.append(icon('next')); else hn.textContent = it.hint; b.append(hn); }
    b.onclick = () => act(it);
    b.onpointermove = () => { const i = rows().indexOf(b); if (i !== idx) mark(i); };
    return b;
  }
  function onKey(ev) {
    const k = ev.key;
    if (k === 'Escape' || k === 'Tab') { ev.preventDefault(); ev.stopPropagation(); close(); return; }
    const move = { ArrowDown: () => mark(idx + 1), ArrowUp: () => mark(idx < 0 ? -1 : idx - 1), Home: () => mark(0), End: () => mark(-1) }[k];
    if (move) { ev.preventDefault(); ev.stopPropagation(); move(); return; }
    // in a menu bar: Left and Right at the top level go to the neighbouring menu
    if (onEdge && stack.length === 1 && (k === 'ArrowLeft' || (k === 'ArrowRight' && !(rows()[idx] && rows()[idx].querySelector('.mhint svg'))))) {
      ev.preventDefault(); ev.stopPropagation(); onEdge(k === 'ArrowLeft' ? -1 : 1); return;
    }
    if (k === 'ArrowLeft' && stack.length > 1) { ev.preventDefault(); ev.stopPropagation(); stack.pop(); draw(0); return; }
    if (k === 'Enter' || k === ' ' || k === 'ArrowRight') {
      ev.preventDefault(); ev.stopPropagation();
      const b = rows()[idx]; if (!b) return;
      if (k === 'ArrowRight' && !b.querySelector('.mhint svg')) return;
      b.click();
    }
  }
  document.addEventListener('pointerdown', away, true);
  document.addEventListener('keydown', onKey, true);
  addEventListener('resize', close); addEventListener('blur', close);
  current = { el, close };
  draw(0);
  el.focus({ preventScroll: true });
  return el;
}

/** Wires right-click and long-press on `el`. build(ev) returns items (or null to leave the browser menu alone). */
export function onContext(el, build) {
  el.addEventListener('contextmenu', (ev) => {
    const items = build(ev); if (!items) return;
    ev.preventDefault(); openMenu(ev.clientX, ev.clientY, items, { returnTo: document.activeElement });
  });
  let timer = 0, sx = 0, sy = 0;
  const stop = () => { clearTimeout(timer); timer = 0; };
  el.addEventListener('touchstart', (ev) => {
    if (ev.touches.length !== 1) return stop();
    const t = ev.touches[0]; sx = t.clientX; sy = t.clientY;
    timer = setTimeout(() => { timer = 0; const items = build({ target: ev.target, clientX: sx, clientY: sy }); if (items) openMenu(sx, sy, items); }, 520);
  }, { passive: true });
  el.addEventListener('touchmove', (ev) => { const t = ev.touches[0]; if (Math.hypot(t.clientX - sx, t.clientY - sy) > 9) stop(); }, { passive: true });
  el.addEventListener('touchend', stop); el.addEventListener('touchcancel', stop);
}

/** True for the keys that mean "open the context menu here". */
export const isMenuKey = (ev) => ev.key === 'ContextMenu' || (ev.shiftKey && ev.key === 'F10');
// An input method is composing (or the legacy keyCode 229): its Enter picks a candidate, it must not commit anything.
export const isComposing = (ev) => ev.isComposing || ev.keyCode === 229;

/** Opens a menu below an element (for "..." buttons and keyboard use). */
export function openMenuAt(elm, items, where = 'below', extra = {}) {
  const r = elm.getBoundingClientRect();
  return openMenu(where === 'below' ? r.left : r.right, r.bottom + 2, items, { returnTo: elm, ...extra });
}

/**
 * A menu bar (File, Edit, ...). defs: [{ id, label, items: () => [menu items] }]; a def whose items() is empty is
 * left out. Arrow keys move between the menus, Down / Enter / Space opens one, Esc closes it and the focus goes back.
 * Returns the element (role=menubar); call .refresh(defs) to rebuild after the set of menus changes.
 */
export function menubar(defs, label = 'Menu', { focusAfter = null } = {}) {
  const bar = document.createElement('div');
  bar.className = 'menubar'; bar.setAttribute('role', 'menubar'); bar.setAttribute('aria-label', label);
  let list = [], active = 0, openFor = null, was = null;
  const buttons = () => [...bar.querySelectorAll('.mb')];
  const focusAt = (i) => { const b = buttons(); if (!b.length) return; active = (i + b.length) % b.length; b.forEach((x, j) => { x.tabIndex = j === active ? 0 : -1; }); b[active].focus(); };
  const show = (i) => {
    const b = buttons()[i]; if (!b) return;
    active = i; buttons().forEach((x, j) => { x.tabIndex = j === i ? 0 : -1; });
    const items = list[i].items();
    for (const x of buttons()) x.setAttribute('aria-expanded', String(x === b));
    openFor = b;
    openMenuAt(b, items, 'below', { runFocus: focusAfter, onEdge: (d) => { const n = (i + d + list.length) % list.length; show(n); },
      onClose: () => { if (openFor === b) { openFor = null; b.setAttribute('aria-expanded', 'false'); } } });
  };
  const build = () => {
    list = defs.filter((d) => d.items().length);
    bar.replaceChildren(...list.map((d, i) => {
      const b = document.createElement('button');
      b.type = 'button'; b.className = 'mb'; b.id = 'menu-' + d.id; b.textContent = d.label; b.tabIndex = i === active ? 0 : -1;
      b.setAttribute('role', 'menuitem'); b.setAttribute('aria-haspopup', 'menu'); b.setAttribute('aria-expanded', 'false');
      b.onpointerdown = () => { was = isMenuOpen() && openFor === b; };
      b.onclick = () => { if (was) { was = null; closeMenu(); return; } show(i); };
      b.onpointerenter = () => { if (isMenuOpen() && openFor && openFor !== b) show(i); };
      b.onkeydown = (ev) => {
        if (ev.key === 'ArrowRight') { ev.preventDefault(); focusAt(i + 1); }
        else if (ev.key === 'ArrowLeft') { ev.preventDefault(); focusAt(i - 1); }
        else if (ev.key === 'Home') { ev.preventDefault(); focusAt(0); }
        else if (ev.key === 'End') { ev.preventDefault(); focusAt(list.length - 1); }
        else if (ev.key === 'ArrowDown' || ev.key === 'ArrowUp' || ev.key === 'Enter' || ev.key === ' ') { ev.preventDefault(); show(i); }
      };
      return b;
    }));
  };
  bar.refresh = (next) => { if (next) defs = next; build(); };
  build();
  return bar;
}

/** A modal box with a title, content and buttons [{ id, label, primary, run }]. run returns false to keep it open. Esc and a click outside cancel. Returns close(). */
export function modal(title, content, buttons = [], { id = 'modal' } = {}) {
  const prev = document.activeElement;
  const close = () => { shade.remove(); if (prev && prev.isConnected && prev.focus) prev.focus(); };
  const bar = document.createElement('div'); bar.className = 'dlg-actions';
  for (const b of buttons) {
    const e = document.createElement('button');
    e.type = 'button'; e.textContent = b.label; if (b.id) e.id = b.id; if (b.primary) e.className = 'primary';
    e.onclick = () => { if (!b.run || b.run() !== false) close(); };
    bar.append(e);
  }
  const box = document.createElement('div'); box.className = 'dialog wide'; box.setAttribute('role', 'dialog'); box.setAttribute('aria-modal', 'true'); box.setAttribute('aria-label', title); box.id = id;
  const hd = document.createElement('h2'); hd.textContent = title;
  box.append(hd, content, bar);
  const shade = document.createElement('div'); shade.className = 'shade'; shade.setAttribute('data-editing', ''); shade.append(box);
  shade.onpointerdown = (ev) => { if (ev.target === shade) close(); };
  box.onkeydown = (ev) => { if (ev.key === 'Escape') { ev.preventDefault(); ev.stopPropagation(); close(); } };
  document.body.append(shade);
  const first = box.querySelector('input, select, button.primary, button');
  if (first) first.focus();
  return close;
}

/** Small modal asking for one line of text. Resolves to the string or null. */
export function ask(title, value = '', okLabel = 'OK') {
  return new Promise((done) => {
    const prev = document.activeElement;
    const input = Object.assign(document.createElement('input'), { type: 'text', id: 'ask-input', value, autocomplete: 'off' });
    input.setAttribute('aria-label', title);
    const fin = (v) => { shade.remove(); if (prev && prev.isConnected && prev.focus) prev.focus(); done(v); };
    const ok = Object.assign(document.createElement('button'), { type: 'button', id: 'ask-ok', className: 'primary', textContent: okLabel, onclick: () => fin(input.value) });
    const no = Object.assign(document.createElement('button'), { type: 'button', id: 'ask-cancel', textContent: 'Cancel', onclick: () => fin(null) });
    const box = document.createElement('div'); box.className = 'dialog'; box.setAttribute('role', 'dialog'); box.setAttribute('aria-label', title);
    const hd = document.createElement('h2'); hd.textContent = title;
    const row = document.createElement('div'); row.className = 'dlg-actions'; row.append(no, ok);
    box.append(hd, input, row);
    const shade = document.createElement('div'); shade.className = 'shade'; shade.setAttribute('data-editing', ''); shade.append(box);
    shade.onpointerdown = (ev) => { if (ev.target === shade) fin(null); };
    input.onkeydown = (ev) => { if (isComposing(ev)) return; if (ev.key === 'Enter') { ev.preventDefault(); fin(input.value); } else if (ev.key === 'Escape') { ev.preventDefault(); fin(null); } };
    document.body.append(shade);
    input.focus(); input.select();
  });
}

// ---- small popups: a panel under an element (colour palette, borders) ----
let panel = null;
export function closePanel() { if (panel) panel.close(); }

/** Opens `content` (an element) in a popup under `anchor`. Closes on Escape, on a click elsewhere and when asked to. */
export function openPanel(anchor, content, { returnTo = anchor } = {}) {
  closePanel(); closeMenu();
  const el = document.createElement('div');
  el.className = 'panel'; el.setAttribute('role', 'dialog'); el.tabIndex = -1;
  el.append(content);
  document.body.append(el);
  const r = anchor.getBoundingClientRect();
  const w = el.offsetWidth, hh = el.offsetHeight;
  el.style.left = Math.max(6, Math.min(r.left, innerWidth - w - 6)) + 'px';
  el.style.top = Math.max(6, Math.min(r.bottom + 2, innerHeight - hh - 6)) + 'px';
  const close = () => {
    if (panel && panel.el === el) panel = null;
    el.remove();
    document.removeEventListener('pointerdown', away, true);
    document.removeEventListener('keydown', onKey, true);
    removeEventListener('resize', close);
    if (returnTo && returnTo.isConnected && returnTo.focus) returnTo.focus();
  };
  const away = (ev) => { if (!el.contains(ev.target) && !(ev.target.closest && ev.target.closest('.panel'))) close(); };
  const onKey = (ev) => { if (ev.key === 'Escape') { ev.preventDefault(); ev.stopPropagation(); close(); } };
  document.addEventListener('pointerdown', away, true);
  document.addEventListener('keydown', onKey, true);
  addEventListener('resize', close);
  panel = { el, close };
  return panel;
}

const HEX = /^#[0-9a-f]{6}$/;
/** True for a colour exactly as the document stores it: #rrggbb in lower case. */
export const isColor = (c) => typeof c === 'string' && HEX.test(c);
const hues = ['#ff0000', '#ff9900', '#ffff00', '#00ff00', '#00ffff', '#4a86e8', '#0000ff', '#9900ff', '#ff00ff', '#e91e63'];
const greys = ['#000000', '#434343', '#666666', '#999999', '#b7b7b7', '#cccccc', '#d9d9d9', '#efefef', '#f3f3f3', '#ffffff'];
const mix = (c, t) => '#' + [1, 3, 5].map((i) => { const v = parseInt(c.slice(i, i + 2), 16); return Math.round(t >= 0 ? v + (255 - v) * t : v * (1 + t)).toString(16).padStart(2, '0'); }).join('');
/** The palette rows: greys, vivid colours, then three lighter and two darker shades of each. */
export const PALETTE = [greys, hues, ...[0.8, 0.6, 0.4].map((t) => hues.map((c) => mix(c, t))), ...[-0.25, -0.5].map((t) => hues.map((c) => mix(c, t)))];

/** A colour palette under `anchor`: a click on a swatch calls `onPick('#rrggbb')`; "Reset" calls `onPick('')`; "Custom" opens the browser's colour input. */
export function openPalette(anchor, { current = '', title = 'Colour', resetLabel = 'Reset', onPick }) {
  const box = document.createElement('div');
  box.className = 'palette'; box.setAttribute('aria-label', title);
  const pick = (c) => { closePanel(); onPick(c); };
  for (const row of PALETTE) {
    const line = document.createElement('div'); line.className = 'swrow';
    for (const c of row) {
      const b = document.createElement('button');
      b.type = 'button'; b.className = 'sw' + (c === current ? ' cur' : ''); b.dataset.color = c; b.title = c; b.setAttribute('aria-label', c);
      b.style.background = c;
      b.onclick = () => pick(c);
      line.append(b);
    }
    box.append(line);
  }
  const foot = document.createElement('div'); foot.className = 'palfoot';
  const reset = document.createElement('button'); reset.type = 'button'; reset.className = 'palbtn'; reset.id = 'pal-reset'; reset.textContent = resetLabel; reset.onclick = () => pick('');
  const lab = document.createElement('label'); lab.className = 'palbtn'; lab.textContent = 'Custom ';
  const inp = document.createElement('input'); inp.type = 'color'; inp.id = 'pal-custom'; inp.value = isColor(current) ? current : '#000000'; inp.setAttribute('aria-label', 'Custom colour');
  inp.onchange = () => { if (isColor(inp.value)) pick(inp.value); };
  lab.append(inp);
  foot.append(reset, lab);
  box.append(foot);
  return openPanel(anchor, box);
}
