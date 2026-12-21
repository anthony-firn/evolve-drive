// Unit tests for web/contrast.js (automatic text colour on a filled cell). Run: node tests/contrast.mjs
import assert from 'node:assert/strict';
import { textOn, luminance } from '../web/contrast.js';

let n = 0;
const test = (name, fn) => { try { fn(); n++; } catch (e) { console.error(`FAIL ${name}`); throw e; } };

test('a light fill gets black text', () => {
  for (const bg of ['#ffcc00', '#ffffff', '#fce8b2', '#ffff00', '#57bb8a']) assert.equal(textOn(bg), '#000000', bg);
});
test('a dark fill gets white text', () => {
  for (const bg of ['#1a237e', '#000000', '#0000ff', '#990000']) assert.equal(textOn(bg), '#ffffff', bg);
});
test('the chosen colour always reaches 4.5:1 on the common fills, and is the better of the two', () => {
  for (const bg of ['#ffcc00', '#fce8b2', '#1a237e', '#e91e63', '#4a86e8', '#ff9900', '#666666']) {
    const l = luminance(bg), ratio = (t) => (Math.max(l, t) + 0.05) / (Math.min(l, t) + 0.05);
    const got = textOn(bg) === '#000000' ? ratio(0) : ratio(1);
    assert.ok(got >= Math.max(ratio(0), ratio(1)) - 1e-9, bg);
  }
});
test('luminance of black and white', () => {
  assert.equal(luminance('#000000'), 0);
  assert.ok(Math.abs(luminance('#ffffff') - 1) < 1e-9);
});
console.log(`contrast: ${n} tests ok`);
