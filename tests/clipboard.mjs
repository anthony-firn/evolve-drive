// Unit tests for web/clipboard.js: the HTML a copy writes, and how pasted HTML (untrusted) is read. Run: node tests/clipboard.mjs
import assert from 'node:assert/strict';
import { cssOf, htmlFromBlock, tableFromHtml, readClipboard, blockFromGrid, parseColor, numberFormat, styleOf, decodeEntities, MAX_CELLS, MAX_HTML_BYTES } from '../web/clipboard.js';

let n = 0;
const test = (name, fn) => { try { fn(); n++; } catch (e) { console.error(`FAIL ${name}`); throw e; } };
const cells = (html) => tableFromHtml(html).cells;

test('a copy writes each cell with its formats, escaped', () => {
  const html = htmlFromBlock({ cells: [[{ i: '=A1*2', v: '6', d: '6', p: { b: '1', bg: '#ffcc00', ha: 'r', nf: 'pct' } }, { i: '<b>&"x"</b>\nline 2' }]] });
  assert.match(html, /^<meta charset="utf-8"><table/);
  assert.match(html, /<td style="font-weight:bold;background-color:#ffcc00;text-align:right;mso-number-format:&#39;0.00%&#39;">6<\/td>/);
  assert.match(html, /<td>&lt;b&gt;&amp;&quot;x&quot;&lt;\/b&gt;<br>line 2<\/td>/);
  assert.equal(cssOf({ fc: 'red', bg: 'url(x)', fs: '999', bt: 'thin:#000000', bb: 'thin:javascript' }), 'border-top:1px solid #000000');
});

test('our own HTML reads back with the same formats', () => {
  const block = { cells: [[{ i: 'a', p: { b: '1', i: '1', u: '1', s: '1', fc: '#112233', bg: '#ffeedd', fs: '14', ha: 'c', va: 't', nf: 'cur' } }]] };
  const back = cells(htmlFromBlock(block))[0][0];
  assert.deepEqual(back, { i: 'a', p: { b: '1', i: '1', u: '1', s: '1', fc: '#112233', bg: '#ffeedd', fs: '14', ha: 'c', va: 't', nf: 'cur' } });
});

test('tables from other spreadsheets: classes, inline tags, spans, raw numbers', () => {
  const excel = `<html><head><style>
    .xl65 { font-weight: 700; color: #FF0000; mso-number-format: "0\\.00%"; }
    td.xl66 { background: yellow; text-align: center }
  </style></head><body><table><col width=64>
    <tr><td class=xl65 x:num="0.125">13%</td><td class="xl66">mid</td></tr>
    <tr><td colspan=2 rowspan=2>wide</td><td>c</td></tr>
    <tr><td>d</td></tr>
  </table></body></html>`;
  const t = cells(excel);
  assert.deepEqual(t[0], [{ i: '0.125', p: { b: '1', fc: '#ff0000', nf: 'pct' } }, { i: 'mid', p: { bg: '#ffff00', ha: 'c' } }]);
  assert.deepEqual(t[1].map((c) => c.i), ['wide', '', 'c']);
  assert.deepEqual(t[2].map((c) => c.i), ['', '', 'd']);
  const sheets = '<google-sheets-html-origin><table><tr><td data-sheets-value="{&quot;1&quot;:3,&quot;3&quot;:1234.5}" data-sheets-numberformat="{&quot;1&quot;:2,&quot;2&quot;:&quot;yyyy-mm-dd&quot;}"><span style="font-style:italic">1,234.50</span></td></tr></table>';
  assert.deepEqual(cells(sheets)[0][0], { i: '1234.5', p: { i: '1', nf: 'date' } });
  const doc = '<table><tr><th>Head</th><td><p><b>x</b></p><p>y&nbsp;&amp;&#32;z</p></td><td><font color="#00f">blue</font> text</td></tr></table>';
  assert.deepEqual(cells(doc)[0], [{ i: 'Head', p: { b: '1' } }, { i: 'x\ny & z', p: {} }, { i: 'blue text', p: {} }]);
  assert.deepEqual(cells('<table><tr><td style="color:black;background:white">plain</td></tr></table>')[0][0].p, {}, 'black on white is automatic');
});

test('hostile HTML: only text and allowed formats come out', () => {
  const evil = `<table onmouseover="alert(1)"><tr>
    <td style="background:url(javascript:alert(1));color:expression(alert(2));font-size:99999px;width:9999px">a<script>alert(3)</script></td>
    <td><img src=x onerror=alert(4)>b<iframe src="https://example.com/">c</iframe><svg><text>d</text></svg></td>
    <td><a href="javascript:alert(5)">e</a><style>td{color:red}</style><!-- <td>no</td> --></td>
    <td style="color:var(--x);background-color:rgb(1,2,3,0)">f<object data=x>g</object></td>
    <td><textarea></td><td>h</td></textarea>i</td>
    <td>&#0;&#x110000;&#xD800;&#27;&lt;script&gt;</td>
  </tr></table>`;
  const t = cells(evil)[0];
  assert.deepEqual(t.map((c) => c.i), ['a', 'b', 'e', 'f', 'i', '<script>']);
  for (const c of t) assert.deepEqual(c.p, {});
  const json = JSON.stringify(t);
  for (const bad of ['alert', 'javascript', 'http', 'onerror', 'url(', 'expression']) assert.ok(!json.includes(bad), bad);
  // tags that never close, broken attributes, nested tables
  assert.deepEqual(cells('<table><tr><td title="unclosed>x</td></tr></table>'), [[{ i: 'x', p: {} }]], 'a tag ends at its first >');
  assert.deepEqual(cells('<table><tr><td>a<table><tr><td>inner</td></tr></table>b</td><td>c</td></tr></table>')[0].map((c) => c.i), ['a inner b', 'c']);
  // characters whose lower case is longer (U+0130) must not shift where a script or style is found to end
  const dotted = '\u0130'.repeat(40);
  assert.deepEqual(cells(`<table><tr><td>${dotted}</td><td><script>var s="</td><td>INJECTED</td>";</SCRIPT>after</td><td>next</td></tr></table>`)[0].map((c) => c.i), [dotted, 'after', 'next']);
  assert.deepEqual(cells(`<table><tr><td>${dotted}<STYLE>x{}</style>A</td><td>B</td><td>C</td></tr></table>`)[0].map((c) => c.i), [dotted + 'A', 'B', 'C']);
  assert.equal(tableFromHtml('<p>no table</p>'), null);
  assert.equal(tableFromHtml('just text'), null);
  assert.equal(tableFromHtml(42), null);
});

test('sizes are capped and odd input stays fast', () => {
  assert.throws(() => tableFromHtml('<table>' + ' '.repeat(MAX_HTML_BYTES) + '</table>'), /too much/);
  assert.throws(() => tableFromHtml('<table><tr>' + '<td>x</td>'.repeat(MAX_CELLS + 1) + '</tr></table>'), /100,000 cells/);
  assert.throws(() => tableFromHtml('<table>' + '<tr><td colspan=1000>x</td></tr>'.repeat(101) + '</table>'), /100,000 cells/);
  assert.deepEqual(cells('<table>' + '<tr><td rowspan=1000 colspan=1000>x</td></tr>'.repeat(3) + '</table>').map((r) => r.length), [1000, 2000, 3000], 'spans past the last row add nothing');
  assert.throws(() => tableFromHtml('<table>' + '<tr><td rowspan=1000 colspan=1000>x</td></tr>'.repeat(20) + '</table>'), /100,000 cells/);
  const t0 = Date.now();
  for (const bad of ['<'.repeat(500000), '<a ' + '"'.repeat(500000), '<table><tr><td ' + 'a='.repeat(200000), '<table><tr><td>' + '&'.repeat(500000), '<style>' + '{'.repeat(200000), '<table><tr><td>' + '<b>'.repeat(100000)]) tableFromHtml(bad);
  assert.ok(Date.now() - t0 < 3000, `took ${Date.now() - t0} ms`);
  assert.equal(cells('<table><tr><td>' + 'y'.repeat(60000) + '</td></tr></table>')[0][0].i.length, 50000);
  // each of these took seconds to minutes before: deep inline nesting, a span far right over many empty rows
  const timed = (name, ms, fn) => { const t = performance.now(); try { fn(); } catch (e) { if (!/too much|too complicated/.test(e.message)) throw e; } const took = performance.now() - t; if (process.env.VERBOSE) console.log(name, took.toFixed(0), "ms"); assert.ok(took < ms, `${name}: ${took.toFixed(0)} ms`); };
  timed('40,000 nested <b>', 500, () => assert.equal(cells('<table><tr><td>' + '<b>x'.repeat(40000))[0][0].i.length, 40000));
  timed('nested <b> to 4 MB', 2000, () => tableFromHtml('<table><tr><td>' + '<b>x'.repeat(Math.floor((MAX_HTML_BYTES - 20) / 4))));
  timed('a span at column 30,000 over 39,000 rows', 500, () => assert.equal(cells('<table><tr>' + '<td colspan=1000></td>'.repeat(30) + '<td rowspan=2>x</td></tr>' + '<tr>'.repeat(39000) + '</table>').length, 39001));
  timed('many spans', 2000, () => tableFromHtml('<table>' + '<tr><td rowspan=1000 colspan=50>x</td></tr>'.repeat(5000) + '</table>'));
  timed('4 MB of <', 2000, () => tableFromHtml('<table><tr><td>' + '<'.repeat(MAX_HTML_BYTES - 30) + '>'));
  timed('a tag with 64 attributes, many times', 2000, () => tableFromHtml('<table><tr>' + ('<td ' + 'a '.repeat(64) + '>').repeat(30000)));
  timed('4 MB of classes', 2000, () => tableFromHtml('<style>.a{font-weight:bold}</style><table><tr><td class="' + 'a '.repeat((MAX_HTML_BYTES - 100) / 2) + '">x</td></tr></table>'));
  const deep = cells('<table><tr><td>' + '<i>'.repeat(100) + '<b>deep</b>' + '</i>'.repeat(100) + '</td></tr></table>')[0][0];
  assert.deepEqual(deep, { i: 'deep', p: { i: '1' } }, 'formats past 64 nested elements are left out, the text is kept');
});

test('helpers', () => {
  for (const k of ['constructor', '__proto__', 'toString', 'hasOwnProperty', 'valueOf']) {
    assert.equal(parseColor(k), null, k);
    assert.deepEqual(styleOf(`color:${k};text-align:${k};vertical-align:${k}`), {}, k);
    assert.equal(cssOf({ ha: k, va: k, nf: k, bt: `${k}:#000000` }), '', k);
  }
  assert.deepEqual(cells('<table><tr><td bgcolor="constructor" align="__proto__" style="color:toString"><constructor>x</constructor></td></tr></table>')[0][0], { i: 'x', p: {} });
  assert.equal(decodeEntities('&valueof;&tostring;'), '&valueof;&tostring;');
  assert.equal(parseColor('#ABC'), '#aabbcc');
  assert.equal(parseColor('rgb(255, 0, 10)'), '#ff000a');
  assert.equal(parseColor('rgba(1,2,3,0.5)'), '#010203');
  for (const bad of ['rgba(1,2,3,0)', 'transparent', 'url(#x)', 'var(--a)', 'rgb(300,0,0)', '#12345', 'currentColor']) assert.equal(parseColor(bad), null, bad);
  assert.equal(numberFormat('0.00%'), 'pct');
  assert.equal(numberFormat('"$"#,##0.00'), 'cur');
  assert.equal(numberFormat('yyyy-mm-dd'), 'date');
  assert.equal(numberFormat('m/d/yyyy h:mm'), 'dt');
  assert.equal(numberFormat('h:mm:ss'), 'time');
  assert.equal(numberFormat('[h]:mm:ss'), 'dur');
  assert.equal(numberFormat('#,##0'), 'int');
  assert.equal(numberFormat('0.00E+00'), 'sci');
  assert.equal(numberFormat('General'), '');
  assert.equal(numberFormat('@'), 'txt');
  assert.deepEqual(styleOf('font-weight:400; text-decoration: underline line-through; font-size: 16px; vertical-align: middle'), { b: '0', u: '1', s: '1', fs: '12', va: 'm' });
  assert.equal(decodeEntities('&lt;&#x41;&#66;&bogus;&amp'), '<AB&bogus;&');
});

test('which clipboard source a paste uses', () => {
  const grid = JSON.stringify({ src: [1, 2], cells: [[{ i: '=A1' }]] });
  assert.deepEqual(readClipboard({ grid, html: '<table><tr><td>x</td></tr></table>', text: 'x' }), { f: true, src: [1, 2], cells: [[{ i: '=A1' }]] });
  const last = { text: 'a\tb\n', block: { f: true, cells: [[{ i: 'a' }, { i: 'b' }]] } };
  assert.equal(readClipboard({ text: 'a\tb\r\n' }, last), last.block, 'the menu copy made here, matched by its text');
  assert.deepEqual(readClipboard({ html: '<table><tr><td><b>x</b></td></tr></table>', text: 'x' }, last), { f: true, cells: [[{ i: 'x', p: { b: '1' } }]] });
  assert.deepEqual(readClipboard({ html: '<p>x</p>', text: 'x' }), { tsv: 'x' });
  assert.equal(readClipboard({}), null);
  assert.equal(blockFromGrid('{"cells":"no"}'), null);
  assert.equal(blockFromGrid('nonsense'), null);
  assert.throws(() => blockFromGrid(JSON.stringify({ cells: Array.from({ length: MAX_CELLS + 1 }, () => []) })), /100,000/);
});

console.log(`clipboard: ${n} tests ok`);
