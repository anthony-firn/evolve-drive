// Theme: System, Light or Dark, chosen at the top right and kept on this device (localStorage, never synced). A
// classic script loaded in <head>, before the style sheets apply to the body, so the first paint already has the right
// colours. It only sets data-theme="light" or "dark" on <html> (style.css and formula.css read it) and wires the
// #theme-pick select; nothing here touches the page's content. System follows the device as it changes.
(function () {
  const KEY = 'evd.theme', CHOICES = ['system', 'light', 'dark'];
  const doc = document.documentElement;
  const mq = typeof matchMedia === 'function' ? matchMedia('(prefers-color-scheme: light)') : null;
  const read = () => { try { const v = localStorage.getItem(KEY); return CHOICES.includes(v) ? v : 'system'; } catch { return 'system'; } };
  const effective = (c) => (c === 'system' ? (mq && mq.matches ? 'light' : 'dark') : c);
  const listeners = new Set();
  let choice = read();
  function apply() {
    doc.dataset.theme = effective(choice);
    const pick = document.getElementById('theme-pick');
    if (pick && pick.value !== choice) pick.value = choice;
    for (const f of listeners) f(doc.dataset.theme);
  }
  function set(v) {
    choice = CHOICES.includes(v) ? v : 'system';
    try { if (choice === 'system') localStorage.removeItem(KEY); else localStorage.setItem(KEY, choice); } catch { /* private mode: this page only */ }
    apply();
  }
  if (mq) mq.addEventListener('change', () => { if (choice === 'system') apply(); });
  addEventListener('storage', (e) => { if (e.key === KEY || e.key === null) { choice = read(); apply(); } }); // another tab chose
  function wire() {
    const pick = document.getElementById('theme-pick');
    if (!pick) return;
    pick.value = choice;
    pick.addEventListener('change', () => set(pick.value));
  }
  apply();
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', wire); else wire();
  globalThis.evdTheme = { KEY, CHOICES, get: () => choice, effective: () => doc.dataset.theme, set, onChange: (f) => { listeners.add(f); return () => listeners.delete(f); } };
})();
