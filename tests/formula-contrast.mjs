// Checks that every formula colour (web/formula.css) has at least 4.5:1 contrast against the backgrounds it is
// drawn on (the formula bar --panel, the completion list --raised, the grid --bg), in the dark and the light theme.
// Run: node tests/formula-contrast.mjs
import { readFileSync } from 'node:fs';
import { resolve, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
const web = resolve(dirname(fileURLToPath(import.meta.url)), '..', 'web');
const vars = (css, from = 0, to = css.length) => Object.fromEntries([...css.slice(from, to).matchAll(/(--[\w-]+):\s*(#[0-9a-fA-F]{6})\b/g)].map((m) => [m[1], m[2]]));
const split = (css) => { const i = css.indexOf('@media (prefers-color-scheme: light)'); const end = css.indexOf('\n}\n', i) + 3; return { dark: vars(css, 0, i), light: vars(css, i, end) }; };
const style = split(readFileSync(resolve(web, 'style.css'), 'utf8')), fe = split(readFileSync(resolve(web, 'formula.css'), 'utf8'));
const lum = (hex) => { const c = [1, 3, 5].map((i) => parseInt(hex.slice(i, i + 2), 16) / 255).map((v) => (v <= 0.03928 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4)); return 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]; };
const ratio = (a, b) => { const [x, y] = [lum(a), lum(b)].sort((p, q) => q - p); return (x + 0.05) / (y + 0.05); };
let bad = 0, n = 0;
for (const theme of ['dark', 'light']) {
  const t = { ...style.dark, ...style[theme] }; // light only overrides some of the dark values
  const colours = { ...fe.dark, ...fe[theme] };
  const fes = Object.entries(colours).filter(([k]) => k.startsWith('--fe-'));
  if (fes.length < 20) throw new Error(`only ${fes.length} formula colours found`);
  for (const [k, v] of fes) for (const bg of ['--panel', '--raised', '--bg']) {
    n++;
    const r = ratio(v, t[bg]);
    if (r < 4.5) { bad++; console.log(`${theme}: ${k} ${v} on ${bg} ${t[bg]} = ${r.toFixed(2)}`); }
  }
  for (const k of ['--text', '--muted']) for (const bg of ['--panel', '--raised']) { n++; const r = ratio(t[k], t[bg]); if (r < 4.5) { bad++; console.log(`${theme}: ${k} on ${bg} = ${r.toFixed(2)}`); } }
}
console.log(`${n} pairs checked, ${bad} below 4.5:1`);
process.exit(bad ? 1 : 0);
