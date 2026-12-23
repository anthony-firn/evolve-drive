// Interop of the native client's TLS (crates/node/src/tls.rs) with OpenSSL: the real evolve-drive-mcp binary pairs
// against HTTPS servers on Node's OpenSSL, which has X25519MLKEM768 from 3.5 on. A server that accepts only the
// hybrid can finish the handshake only if both sides compute the same shares and secret in the same order.
// Needs: Node 22+ built with OpenSSL 3.5+ (else it skips and says why) and the MCP binary
// (cargo build -p evolve-drive-mcp; or MCP=path). Run: node tests/tls-interop.mjs
// With TLS_INTEROP_REQUIRED=1 (CI) a missing requirement fails instead of skipping.
import { spawn } from 'node:child_process';
import { createServer } from 'node:https';
import { existsSync, mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import assert from 'node:assert/strict';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const skip = (why) => {
  if (process.env.TLS_INTEROP_REQUIRED === '1') { console.error(`tls interop: FAILED, ${why}`); process.exit(1); }
  console.log(`tls interop: skipped, ${why}`); process.exit(0);
};
const [major, minor] = process.versions.openssl.split('.').map(Number);
if (major < 3 || (major === 3 && minor < 5)) skip(`this Node uses OpenSSL ${process.versions.openssl} (X25519MLKEM768 needs 3.5 or newer; Node 22.20+ or 24 has it)`);
const mcp = process.env.MCP || join(root, 'target/debug/evolve-drive-mcp');
if (!existsSync(mcp)) skip(`no MCP binary at ${mcp} (cargo build -p evolve-drive-mcp)`);
const certs = join(root, 'crates/node/tests/tls');
const tmp = mkdtempSync(join(tmpdir(), 'evd-tls-interop-'));
process.on('exit', () => rmSync(tmp, { recursive: true, force: true }));

// An HTTPS server that accepts only `groups` (and the cipher suites `ciphers`, if given) and records each request.
const server = (groups, ciphers) => new Promise((ok) => {
  const seen = [];
  const s = createServer({ key: readFileSync(join(certs, 'node.key')), cert: readFileSync(join(certs, 'node.pem')), ecdhCurve: groups, minVersion: 'TLSv1.3', ...(ciphers ? { ciphers } : {}) }, (req, res) => {
    seen.push({ method: req.method, url: req.url, protocol: req.socket.getProtocol(), cipher: req.socket.getCipher().name });
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end('{}'); // not a pairing answer: the client stops after its first poll
  });
  s.on('tlsClientError', (e) => seen.push({ error: e.message }));
  s.listen(0, '127.0.0.1', () => ok({ url: `https://127.0.0.1:${s.address().port}`, seen, close: () => s.close() }));
});

// Runs `evolve-drive-mcp pair <url>` to its end; resolves with its output.
let n = 0;
const pair = (url, env = {}) => new Promise((ok) => {
  const p = spawn(mcp, ['pair', url, '--state-dir', join(tmp, `s${n++}`), '--timeout-secs', '3'], { env: { PATH: process.env.PATH, HOME: tmp, ...env } });
  let out = '';
  p.stdout.on('data', (d) => { out += d; }); p.stderr.on('data', (d) => { out += d; });
  const t = setTimeout(() => p.kill('SIGKILL'), 20000);
  p.on('exit', () => { clearTimeout(t); ok(out); });
});
const trusted = { SSL_CERT_FILE: join(certs, 'ca.pem') };

// 1. Only the hybrid: the handshake works, with a 256-bit suite, and no classical warning.
{ const s = await server('X25519MLKEM768');
  const out = await pair(s.url, trusted); s.close();
  assert.match(out, /Pairing code: /, out);
  assert.doesNotMatch(out, /classical only/, out);
  const reqs = s.seen.filter((r) => r.method);
  assert.ok(reqs.length >= 2 && reqs[0].method === 'PUT', JSON.stringify(s.seen));
  for (const r of reqs) { assert.equal(r.protocol, 'TLSv1.3'); assert.match(r.cipher, /^TLS_(AES_256_GCM_SHA384|CHACHA20_POLY1305_SHA256)$/); } }

// 2. A classical server still works, and pair says so.
{ const s = await server('X25519');
  const out = await pair(s.url, trusted); s.close();
  assert.match(out, /Warning: transport TLS 1\.3, X25519 \(classical only/, out);
  assert.ok(s.seen.some((r) => r.method === 'PUT'), JSON.stringify(s.seen)); }

// 3. A server that offers only AES-128-GCM gets no handshake.
{ const s = await server('X25519MLKEM768', 'TLS_AES_128_GCM_SHA256');
  const out = await pair(s.url, trusted); s.close();
  assert.match(out, /TLS handshake with 127\.0\.0\.1 failed/, out);
  assert.ok(!s.seen.some((r) => r.method), JSON.stringify(s.seen)); }

// 4. A certificate this computer does not trust.
{ const s = await server('X25519MLKEM768');
  const out = await pair(s.url); s.close();
  assert.match(out, /TLS handshake with 127\.0\.0\.1 failed: invalid peer certificate: UnknownIssuer/, out); }

// 5. Plain http to another computer is refused before anything is sent.
assert.match(await pair('http://192.168.1.20:8787'), /refusing plain http:\/\/ to 192\.168\.1\.20/);

console.log(`tls interop: ok with OpenSSL ${process.versions.openssl} (hybrid-only server, 256-bit suites, classical fallback warned, AES-128-only server refused, untrusted certificate, plain http refused)`);
