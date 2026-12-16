// "Try it in this browser": an IndexedDB store that answers the same endpoints as a node, so the app's
// api() needs no other change. Everything stored here is already ciphertext (the engine encrypts before
// any call), exactly as a node would see it. Only the endpoints the single local device needs exist.

const b64 = (u8) => { let s = ''; for (let i = 0; i < u8.length; i += 0x8000) s += String.fromCharCode(...u8.subarray(i, i + 0x8000)); return btoa(s); };
const req = (r) => new Promise((ok, fail) => { r.onsuccess = () => ok(r.result); r.onerror = () => fail(r.error); });

export class LocalStore {
  constructor(db) { this.db = db; }
  static async open(accountId) {
    const r = indexedDB.open(`evd-local-${accountId}`, 1);
    r.onupgradeneeded = () => { for (const n of ['meta', 'blobs']) r.result.createObjectStore(n); r.result.createObjectStore('updates', { autoIncrement: true }); };
    return new LocalStore(await req(r));
  }
  store(name, write = false) { return this.db.transaction(name, write ? 'readwrite' : 'readonly').objectStore(name); }
  get(name, key) { return req(this.store(name).get(key)); }
  put(name, key, value) { return req(this.store(name, true).put(value, key)); }

  /** The node API as far as one local device needs it. Returns what `fetch(...).json()` or raw bytes would. */
  async call(method, path, body, raw) {
    const [p, query = ''] = path.split('?');
    const m = p.match(/^\/v1\/accounts\/[0-9a-f]{64}(\/.*)?$/);
    if (!m) throw new Error('node: not available in this browser');
    const sub = m[1] || '';
    if (sub === '' && method === 'PUT') { await this.put('meta', 'registration', JSON.parse(new TextDecoder().decode(body))); return { ok: true }; }
    let b = sub.match(/^\/blobs\/([0-9a-f]{64})$/);
    if (b && method === 'PUT') { await this.put('blobs', b[1], body.slice()); return { ok: true }; }
    if (b && method === 'GET') { const v = await this.get('blobs', b[1]); if (!v) throw new Error('node: no such blob'); return raw ? new Uint8Array(v) : v; }
    if (sub === '/updates' && method === 'POST') { const seq = await req(this.store('updates', true).add(body.slice())); return { seq }; }
    if (sub === '/updates' && method === 'GET') {
      let seq = Number(new URLSearchParams(query).get('after')) || 0, bytes = 0;
      const out = [];
      const all = await req(this.store('updates').getAll(IDBKeyRange.lowerBound(seq, true)));
      for (const d of all) { if (bytes >= 4 << 20) break; seq += 1; bytes += d.length; out.push({ seq, data: b64(new Uint8Array(d)) }); }
      return { updates: out, next: seq };
    }
    throw new Error('node: not available in this browser');
  }

  /** What "Move to a node" uploads: the registration, then blobs, then updates in order. */
  registration() { return this.get('meta', 'registration'); }
  async *blobs() {
    const keys = await req(this.store('blobs').getAllKeys());
    for (const k of keys) yield [k, new Uint8Array(await this.get('blobs', k))];
  }
  async *updates() {
    const keys = await req(this.store('updates').getAllKeys());
    for (const k of keys) yield [k, new Uint8Array(await req(this.store('updates').get(k)))];
  }
}
