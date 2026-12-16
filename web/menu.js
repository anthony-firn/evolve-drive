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

let current = null; // { el, close }
export function closeMenu() { if (current) current.close(); }

/** Opens a menu at viewport point (x, y). Returns focus to `returnTo` on close. */
export function openMenu(x, y, items, { returnTo = document.activeElement } = {}) {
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
    if (returnTo && returnTo.isConnected && returnTo.focus) returnTo.focus();
  };
  const away = (ev) => { if (!el.contains(ev.target)) close(); };
  const act = (it) => {
    if (it.disabled) return;
    if (it.sub) { stack.push({ items: it.sub, title: it.label }); draw(0); return; }
    const keepFocus = returnTo;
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

/** Opens a menu below an element (for "..." buttons and keyboard use). */
export function openMenuAt(elm, items, where = 'below') {
  const r = elm.getBoundingClientRect();
  return openMenu(where === 'below' ? r.left : r.right, r.bottom + 2, items, { returnTo: elm });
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
    input.onkeydown = (ev) => { if (ev.key === 'Enter') { ev.preventDefault(); fin(input.value); } else if (ev.key === 'Escape') { ev.preventDefault(); fin(null); } };
    document.body.append(shade);
    input.focus(); input.select();
  });
}
