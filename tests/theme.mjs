// Unit tests for web/theme.js (System / Light / Dark, kept per device), run in a small fake page. Run: node tests/theme.mjs
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { resolve, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import vm from 'node:vm';

const code = readFileSync(resolve(dirname(fileURLToPath(import.meta.url)), '..', 'web', 'theme.js'), 'utf8');
let n = 0;

/** A page with `stored` in localStorage and the device in light (`light`) or dark mode. */
function page({ stored = null, light = false, readyState = 'loading', storageThrows = false } = {}) {
  const store = new Map(stored === null ? [] : [['evd.theme', stored]]);
  const mqListeners = [], winListeners = {}, docListeners = {};
  const mq = { matches: light, addEventListener: (_, f) => mqListeners.push(f) };
  const pick = { value: '', listeners: [], addEventListener(_, f) { this.listeners.push(f); } };
  const html = { dataset: {} };
  const ctx = {
    localStorage: {
      getItem: (k) => { if (storageThrows) throw new Error('denied'); return store.has(k) ? store.get(k) : null; },
      setItem: (k, v) => { if (storageThrows) throw new Error('denied'); store.set(k, String(v)); },
      removeItem: (k) => store.delete(k),
    },
    matchMedia: () => mq,
    addEventListener: (t, f) => { (winListeners[t] ||= []).push(f); },
    document: { documentElement: html, readyState, getElementById: (x) => (x === 'theme-pick' && ctx.ready ? pick : null), addEventListener: (t, f) => { (docListeners[t] ||= []).push(f); } },
    ready: readyState !== 'loading',
  };
  ctx.globalThis = ctx;
  vm.runInNewContext(code, ctx);
  return {
    ctx, html, pick, store,
    load() { ctx.ready = true; for (const f of docListeners.DOMContentLoaded || []) f(); },
    deviceTurns(isLight) { mq.matches = isLight; for (const f of mqListeners) f(); },
    choose(v) { pick.value = v; for (const f of pick.listeners) f(); },
    otherTab(v) { if (v === null) store.delete('evd.theme'); else store.set('evd.theme', v); for (const f of winListeners.storage || []) f({ key: 'evd.theme' }); },
  };
}

// before the first paint: data-theme is set while the page is still loading
{ const p = page(); assert.equal(p.html.dataset.theme, 'dark'); assert.equal(p.ctx.evdTheme.get(), 'system'); n++; }
{ const p = page({ light: true }); assert.equal(p.html.dataset.theme, 'light'); n++; }
{ const p = page({ stored: 'dark', light: true }); assert.equal(p.html.dataset.theme, 'dark', 'a choice beats the device'); n++; }
{ const p = page({ stored: '<img src=x>' }); assert.equal(p.ctx.evdTheme.get(), 'system', 'an unknown stored value is ignored'); n++; }
{ const p = page({ storageThrows: true, light: true }); assert.equal(p.html.dataset.theme, 'light'); p.load(); p.choose('dark'); assert.equal(p.html.dataset.theme, 'dark', 'works without storage'); n++; }

// the select: shows the choice, a change is applied and kept on this device
{
  const p = page({ light: false });
  p.load();
  assert.equal(p.pick.value, 'system');
  p.choose('light');
  assert.equal(p.html.dataset.theme, 'light');
  assert.equal(p.store.get('evd.theme'), 'light');
  p.deviceTurns(false);
  assert.equal(p.html.dataset.theme, 'light', 'a fixed choice ignores the device');
  p.choose('system');
  assert.equal(p.store.has('evd.theme'), false, 'System is the default: nothing stored');
  p.deviceTurns(true);
  assert.equal(p.html.dataset.theme, 'light', 'System follows the device as it changes');
  p.deviceTurns(false);
  assert.equal(p.html.dataset.theme, 'dark');
  p.otherTab('light');
  assert.equal(p.html.dataset.theme, 'light', 'another tab chose');
  assert.equal(p.pick.value, 'light');
  const seen = [];
  const off = p.ctx.evdTheme.onChange((t) => seen.push(t));
  p.ctx.evdTheme.set('dark'); off(); p.ctx.evdTheme.set('light');
  assert.deepEqual(seen, ['dark']);
  n++;
}
// loaded after the page was parsed: wires the select at once
{ const p = page({ stored: 'light', readyState: 'complete' }); assert.equal(p.pick.value, 'light'); assert.equal(p.pick.listeners.length, 1); n++; }

console.log(`theme: ${n} tests ok`);
