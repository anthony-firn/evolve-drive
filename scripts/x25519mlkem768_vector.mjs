// Writes a known-answer test for the X25519MLKEM768 TLS group (crates/node/src/tls.rs) with OpenSSL's ML-KEM-768
// and X25519, through Node's crypto (Node 24+, OpenSSL 3.5+): a client key pair, a server reply, and the shared
// secret in the order of draft-ietf-tls-ecdhe-mlkem (ML-KEM first, in the shares and in the secret).
// Each run makes new random keys. Run: node scripts/x25519mlkem768_vector.mjs > crates/node/tests/vectors/x25519mlkem768.json
import crypto from 'node:crypto';

const raw = (key, type, len) => key.export({ format: 'der', type }).subarray(-len); // the key bytes end the DER
const kem = crypto.generateKeyPairSync('ml-kem-768');
const x = crypto.generateKeyPairSync('x25519');
const ek = raw(kem.publicKey, 'spki', 1184);
const clientShare = Buffer.concat([ek, raw(x.publicKey, 'spki', 32)]);
// The server: encapsulates to the client's ML-KEM key, and agrees X25519 with a key of its own.
const { ciphertext, sharedKey } = crypto.encapsulate(kem.publicKey);
const sx = crypto.generateKeyPairSync('x25519');
const ssX = crypto.diffieHellman({ privateKey: sx.privateKey, publicKey: x.publicKey });
const out = {
  about: `X25519MLKEM768 known answer from OpenSSL ${process.versions.openssl} (Node ${process.version}): client ML-KEM-768 seed (d || z, as OpenSSL stores it) and X25519 private key; client share = ek || x25519; server share = ciphertext || x25519; shared secret = ML-KEM secret || X25519 secret. Written by scripts/x25519mlkem768_vector.mjs.`,
  client_mlkem_seed: raw(kem.privateKey, 'pkcs8', 64).toString('hex'),
  client_x25519_private: raw(x.privateKey, 'pkcs8', 32).toString('hex'),
  client_share: clientShare.toString('hex'),
  server_share: Buffer.concat([ciphertext, raw(sx.publicKey, 'spki', 32)]).toString('hex'),
  shared_secret: Buffer.concat([sharedKey, ssX]).toString('hex'),
};
// The server side again, with OpenSSL decapsulating: the same ML-KEM secret.
const back = crypto.decapsulate(kem.privateKey, ciphertext);
if (!back.equals(sharedKey)) throw new Error('decapsulation differs');
console.log(JSON.stringify(out, null, 1));
