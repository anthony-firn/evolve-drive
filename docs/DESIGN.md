# Evolve Drive design

Phase 1 of a personal encrypted drive, with the spreadsheet screen of phase 2 described below. It is built from the ideas in the sibling project Evolve Health
(sealed keyring, signed storage nodes, padded ciphertext, mergeable logs) and rewritten in Rust so the same
core runs natively and in the browser as WebAssembly. Spreadsheets (phase 2) are one more document
type inside the drive, on the same keys, sync and node. This is a hobby project and has had no independent
security review.

## Threat model

The storage node and anyone who copies its disk or watches its traffic see:

- account and device public keys, the sealed keyring (useless without the passphrase and the Secret Key);
- opaque blobs and updates, with their **size bucket** (powers of two up to 1 MiB, then 1 MiB steps; chunks of
  big files are all 256 KiB), their number, and when and from which device they arrive.

They do not see file contents, file names, folder names, the tree shape, or the number of files in a folder.
They can delete or withhold data (denial of service) and can serve old data (rollback), an older sealed keyring
included (see Limits), but cannot alter it undetected: blobs are named by their hash and every update is authenticated.

Not covered: a compromised device or browser; someone who has your passphrase and the Secret Key; the web
page's own code, which comes from whoever serves it (serve it yourself or pin a release); traffic analysis
beyond sizes and timing; a revoked device that already holds the drive key (see Limits).

## Keys

- **Secret Key**: 128 random bits shown on the Emergency Kit. **Passphrase**: chosen by you.
- Argon2id (64 MiB, 3 passes) over the passphrase, then BLAKE3 key derivation mixed with the Secret Key, gives
  the key that seals the keyring (XChaCha20-Poly1305). The node cannot guess passphrases offline without the
  Secret Key. The node gives out the sealed keyring only against a token derived from the Secret Key.
- **Keyring** (shared by all devices): an Ed25519 signing key (its hash is the account id), an X25519 key
  (reserved for sharing between accounts, unused in phase 1) and a random 256-bit drive key. Everything else
  derives from the drive key with domain-separated BLAKE3: manifest key, update key.
- **Device keys** (one set per device, never shared): Ed25519 and X25519. The account key signs a certificate
  for each device key. The node keeps the certificates and accepts a request only if a certified device signed
  it (method, path, time, body hash). Requests expire after 5 minutes.
- A device stores its keys and the Secret Key in one seal, **device seal v2** (localStorage `evd.device`, JSON
  `{v: 2, account, kdf, salt, ct}`): Argon2id over the trimmed passphrase with a 16-byte salt, then BLAKE3
  `derive("evolve-drive v2 device key", ...)`, gives the device key D, which seals `{keyring, device, secret_key}` with
  XChaCha20-Poly1305 (AAD `evolve-drive/v2/device-state\n<account>`). The passphrase alone opens it: a copy of the
  browser's storage can still be attacked by guessing the passphrase offline, which is why the page asks for a strong
  one. Earlier versions kept the Secret Key in plain text (`evd.secretKey`) beside a v1 seal (`evd.sealedState`); see
  Signing in for the move. KDF settings read from the node or from
  storage are clamped (at most 256 MiB, 10 passes, 4 lanes) before use, so a hostile node cannot make the page hang.
  A new seal outside that range is refused before any work, so no keyring is sealed that could not be opened again.

## Pairing a new device

Pairing uses a password-authenticated key exchange (SPAKE2 on Ed25519, the RustCrypto `spake2` crate), as in
magic-wormhole, and seals what it hands over under a hybrid key: SPAKE2, X25519 and ML-KEM-1024 (FIPS 203, the
libcrux implementation, vendored). The node is only a mailbox and never learns anything that lets it test guesses of
the code. This is protocol version 3 (`evolve-drive/pair/v3`); the routes stay `/v2/pair/...`.

1. The new device makes device keys, a fresh ML-KEM-1024 key pair for this attempt only, and a code like
   `3BCD-EFGH-JKLM`: a 4-character public **nameplate** (the slot name on the node; in v3 it always starts with `3`,
   see below) and an 8-character secret **password** (40 bits). It posts its SPAKE2 message, its public keys, `v: 3` and the ML-KEM encapsulation key
   (`kem_pub`) to the slot, with a random owner token that only it can use to confirm or cancel the slot.
2. On an existing device you type the code. It checks the keys (the ML-KEM key with the FIPS 203 encapsulation key
   check), finishes SPAKE2 (the whole code, nameplate included, is the password) and posts its own message, `v: 3` and
   a **confirmation MAC** over the full transcript. The slot accepts one answer; a second one burns it.
3. The new device finishes SPAKE2 and checks that MAC. A wrong code, or any message changed or replayed on the way,
   fails here, and the device tells the node to burn the slot. It then posts its own MAC (different label).
4. Only after the existing device has checked that second MAC does it encapsulate to the **confirmed** ML-KEM key,
   agree an X25519 secret with the **confirmed** box key from a fresh ephemeral key, and seal the keyring and the
   Secret Key under the grant key below. The node registers the new device's certificate when that grant is posted,
   never before the confirmation exists.

The transcript is the length-prefixed (u32 little-endian) list: `evolve-drive/pair/v3`, nameplate, SPAKE2 message A,
new device signing key, box key, ML-KEM key, SPAKE2 message B, account id, approving device key (keys as the hex text
sent). `K` is BLAKE3 key derivation over the SPAKE2 output with the label `evolve-drive v3 pairing key`; the two MACs
are keyed BLAKE3 over the transcript under keys derived from `K` with `evolve-drive v3 pairing confirm: existing
device` and `... new device`. The grant:

```
lp(x) = u32 little-endian length of x, then x
T     = SHA-256( lp("evolve-drive/pair/v3 grant") || lp(transcript) || lp(box_pub) || lp(eph_pub)
                 || lp(kem_pub) || lp(kem_ct) )                       raw bytes: 32, 32, 1568, 1568
Kg    = HKDF-SHA-256( salt = 32 zero bytes, IKM = K || ss_x || ss_m,  each 32 bytes
                      info = "evolve-drive/pair/v3 grant key" || T, length 32 )
sealed = XChaCha20-Poly1305( Kg, random 24-byte nonce, keyring and Secret Key,
                             AAD = "evolve-drive/pair/v3 grant|" || T )
```

`ss_x` is X25519(eph, box_pub), refused if it is all zero (a low-order key); `ss_m` is the ML-KEM-1024 shared secret
for `kem_ct`. As in X-Wing, `T` binds both halves' public keys and ciphertexts (for X25519 the ephemeral key), and
through the transcript the version, the code's SPAKE2 run and the account. An attacker who records the pairing and
later breaks X25519 (a quantum computer) still needs `ss_m`; one who breaks ML-KEM still needs `ss_x`; neither
helps without `K`, which needs the code at the time. `crates/core/tests/vectors/pair-v3.json` has a worked example
computed independently with Python's standard library, and the ML-KEM code is checked against NIST's ACVP vectors
(`tests/mlkem_vectors.rs`). The grant carries `v: 3` and `kem_ct`; it is about 4.2 KB, the request about 3.4 KB.

**The version is in the code.** Every v3 code starts with `3` (`pair::V3_MARK`); the other three nameplate characters
are random (15 bits; the node keeps at most 1,000 slots and a taken name gets a new code). The nameplate is public, so
this costs no password entropy, and the node cannot change it: it is what the person reads and types, and it is in the
SPAKE2 password and the transcript. A device holding a code that starts with `3` refuses any message without the v3
fields outright, on both sides, with no choice to offer: "Pairing stopped: this code was made for post-quantum
pairing, but the other side's message arrived without it. Most likely your node removed it on the way, or the node is
older." So a node that strips `v` and `kem_pub` gets an error, not a downgrade, and so does a node from before v3
(update it).

**Older apps.** An app from before v3 ignores the new fields and answers in v2, whose grant key comes from `K` and
X25519 only: anyone who records that exchange, the node included, could open the keys once X25519 falls to a quantum
computer. v2 needs a code without the mark and the person's choice after a warning that says so. With an older app as
the new device, its random code lacks the mark 31 times in 32: the approving device warns ("Warning: the other device
runs an older Evolve Drive app. Pairing with it hands over your keys under encryption that a future quantum computer
could break...") and answers only after **Pair with the older app anyway**. Once in 32 the older app's code starts
with `3`: the approving device refuses as above and burns the slot, the older app shows "Pairing was cancelled or
failed on the other device. Start again.", and its next code most likely works. With an older app approving, the
person chooses **The other device has an older app** on the new device (MCP: `pair --older-app`) before the code is
made: after the same warning it makes a code without the mark, which accepts a v2 answer (a v3 approver still answers
it in v3). v2 ends after 30 June 2027 (`pair::V2_SUNSET_MS`): from then on the devices refuse it, and the node refuses
v2 requests and answers too. The version is also the first transcript field and in every key and MAC label, so adding
or removing the fields otherwise makes the MACs fail and the slot burn. Unknown or inconsistent versions are refused
("update this one" for a newer one).

What this gives: the node (or anyone on the path) gets one online guess per slot, because a failed confirmation
burns the slot, and never sees data for an offline attack. A hostile node that substitutes keys or messages cannot
obtain a grant it could open: it cannot produce the confirmation without the password, so the existing device
seals nothing. The user sees a clear failure on both screens. There are no digits to compare. The code is secret:
show it only to the device you are adding. The nameplate alone (what the node sees) is not.

The earlier comparison-code scheme is gone. Pairing requests live in node memory for 10 minutes. Without any device,
the Emergency Kit plus passphrase recovers the account and registers a new device.

## The native client's connection (CLI, MCP server)

The native client (`crates/node/src/client.rs`, used by `evolve-drive-mcp` and the tests) talks to a node over HTTPS
with rustls: TLS 1.3 only, the 256-bit cipher suites only (AES-256-GCM, ChaCha20-Poly1305; Go and so Caddy would
otherwise pick AES-128-GCM), certificates checked against the computer's trust store (`rustls-native-certs`), no
redirects. It offers the hybrid group **X25519MLKEM768** first (the post-quantum key exchange browsers and Caddy 2.10+
use), built here from the vendored ML-KEM-768 and x25519-dalek (`crates/node/src/tls.rs`), with X25519, P-256 and
P-384 as fallbacks for older servers. A classical fallback is not an error, but `pair`, `serve` (on start) and `status
--check` say it: "TLS 1.3, X25519 (classical only: the node's HTTPS server has no post-quantum key exchange; Caddy
2.10 or newer has it)". Plain `http://` is refused except to this computer (`localhost`, `127.0.0.1`, `[::1]`), with
an error that says why, and `localhost` resolves only to 127.0.0.1 and ::1, never through the hosts file or DNS.

The hybrid's shares and secret follow draft-ietf-tls-ecdhe-mlkem, ML-KEM first. A known-answer test pins them to bytes
from OpenSSL 3.5 (`crates/node/tests/vectors/x25519mlkem768.json`, made by `scripts/x25519mlkem768_vector.mjs`), and
`node tests/tls-interop.mjs` runs the real `evolve-drive-mcp` against OpenSSL 3.5 servers: one that accepts only
X25519MLKEM768 (the handshake works only if both sides agree on every byte), a classical one (warned), one that offers
only AES-128-GCM (refused) and an untrusted certificate. It skips, saying why, without Node built on OpenSSL 3.5+;
CI runs it on Node 24 with `TLS_INTEROP_REQUIRED=1`, which turns a skip into a failure.

Before this, the client had no TLS at all: an `https://` node failed with "cannot make HTTPS request because no TLS
backend is configured", and `http://` to any host was used as given, in clear.

Why ring and not aws-lc-rs (rustls' default, which has X25519MLKEM768 built in): aws-lc-sys is a 67 MB C and assembly
source tree (2,099 files, prebuilt Windows objects) built with a C toolchain, and cmake on some targets. ring is 7.7
MB, and ML-KEM is already vendored for pairing, so the hybrid costs about 200 lines of code.

## Changing the passphrase

Labs, off by default: the web app shows **Change passphrase** under the drive only after "Labs" is ticked on the
Devices screen (a setting kept in that browser), and only for a drive on a node. In "this browser" mode it is not
offered: "Move to a node" sends the keyring as it was first stored, so a move started before a change and resumed after
it would leave the node holding the copy under the old passphrase.

- The node keeps a **keyring version** with the sealed keyring (`keyring_version` in `account.json`; files written
  before it existed read as 0) and sends it in the `x-evd-keyring-version` header of `GET /v1/accounts/<id>/keyring`
  (also to pages allowed with `--origin`). The body of that reply is unchanged.
- The page asks for the current passphrase (the one that opens the drive with the Emergency Kit) and the new one twice.
  The core opens the node's keyring with the current one, checks that it is this device's keyring, and seals the same
  bytes again under the new passphrase with the same Secret Key (`Sealed` v1, the same trim-only rule): keys, account,
  Secret Key and recovery token stay the same. The page sends `PUT /v1/accounts/<id>/keyring` with
  `{"version": <stored + 1>, "sealed_keyring": {...}}`, signed by the device, then seals this device's own keys under the
  new passphrase. The engine takes on the new seal's keys only once the page has read back the seal it stored
  (`adopt_seal`): a seal the browser does not keep leaves this device on its stored seal (a kept sign-in or tap record
  still opens it), and a try with the same passphrases finishes the change. Other devices keep unlocking with their own
  passphrase.
- The node takes the PUT only from a registered device of that account (checked again under the account's lock, which
  a revoke also takes), once (a replayed signature is refused within its 5-minute window), at most 8 KiB (the route
  reads no more than that, after the rate check and before any parsing; a larger body is 413), as JSON objects with no unknown or repeated fields, `Sealed` v1 with key derivation settings clients open, a
  16-byte salt and a ciphertext at least a nonce and a tag long, and only when `version` is exactly the stored version
  plus one and at most 2^53 - 1. Any other version is 409 `{"error":"version must be the stored version plus 1",
  "version":<stored>}`. The version check and the write happen under the account's lock, so of two devices changing it
  at once exactly one is stored. The write is a temporary file, fsync, rename, then a sync of the folder. 20 such writes
  a minute per client. Paths below the route answer 404, never a redirect.
- On a 409 the page reads the keyring again and tries once more; if the current passphrase it was given no longer
  opens it, it says another device changed it and changes nothing. If the PUT gets no answer, the page reads the
  keyring again and reports stored, "may still arrive" (the version has not moved yet, but the PUT can land later) or
  "cannot tell" (no answer); after the last two, a try with the same passphrases finds the node's keyring opening with
  the new one and finishes on this device, or makes the change. Every message says whether anything changed, or that it
  may have.
- No call to the node follows a redirect: the web app's node calls and keyring reads use `redirect: 'error'` (they
  carry signatures, the setup code, the recovery token or encrypted data), and the Rust client follows none. Only the
  address check, a plain `GET /v1/health`, follows one.
- The Rust client (`crates/node/src/client.rs`) has the same calls (`fetch_keyring_versioned`, `replace_keyring`); no
  command uses them yet.

## Signing in

**The Secret Key leaves plain storage (always on).** A new device writes only the v2 seal (`evd.device`). A device set
up by an earlier version holds the v1 state (`evd.sealedState`) with the Secret Key in plain text beside it
(`evd.secretKey`), and moves at its next unlock. The order:

1. At start, the plain Secret Key is deleted only when no v1 state is beside it (it opens nothing). Otherwise it stays
   until an unlock has moved it, even if a v2 seal exists too: an older version may have written v1 after that seal (its
   "Remove this device" left `evd.device` behind), or a move was cut short.
2. At unlock, while v1 and the plain key are both here, v1 is opened first. If the passphrase does not open it, the v2
   seal is tried, and the plain key goes only if that seal holds the same Secret Key (same recovery token).
3. Having opened v1, the page seals v2 in memory and opens that seal again, checking account, device key and recovery
   token, before storing anything.
4. It stores the seal, reads it back and checks it is the same text.
5. Only then is `evd.secretKey` deleted.
6. On any failure the plain key stays (the next unlock tries again); a seal this unlock stored is taken back only if it
   is still the one stored, so a second tab moving at the same time keeps its seal.

Change passphrase writes v2 and deletes a plain key only if the new seal holds that same Secret Key. A device that is
never unlocked again keeps its plain copy, since the passphrase is needed to seal it.

With a passkey (a `v: 3` seal, see Passkeys) none of this runs: the unlock takes the passkey and never opens or moves v1,
since moving it would seal v2 over the passkey (and the core refuses to: a drive opened from v1 cannot open the v3 seal it
would replace). v1 and its plain key go once a tap unlock shows the seal holds the same Secret Key (same recovery token);
v1 holding another Secret Key stays. An older version can write v1 there; until it goes, that copy opens with the
passphrase alone in an older version or with offline tools (not in this one), which the page cannot prevent (see
Passkeys, Limits).

**Rolling back below this version is one-way.** The v1 state stays, but once the plain Secret Key is gone it no longer
opens: a version from before this one shows the lock screen and cannot unlock until it is updated again (or the device
signs in again with the Emergency Kit or another device). Moving Drive's storage to another address (the
www.evolvetech.dev to drive.evolvetech.dev move) must carry `evd.device`, `evd.sealedState` and `evd.secretKey`
together (whichever exist), with `evd.node`, `evd.mode` and `evd.localAccount`; it may carry `evd.remember`,
`evd.labs.remember`, `evd.labs.changePassphrase`, `evd.labs.codes`, `evd.labs.passkey`, `evd.endSession`, `evd.endToken`
and IndexedDB `evd-pending` (sealed unsent changes). A device seal with passkeys (`v: 3`) opens only on the address whose
host its passkeys were made for: carried to another address it asks for a passkey that cannot answer there, and the
Emergency Kit signs the device in again (the move need not carry it). It must never carry
IndexedDB `evd-session` or sessionStorage `evd.session` (a remembered sign-in); `evd.active` and `evd.lockedAt` need not
move.

**Staying signed in** (Labs, off by default: "stay signed in" on the Devices screen, kept in that browser). With it off
nothing below is stored, and Lock works as before except that it now also stops work in flight and frees the keys at
once. With it on, the Devices screen shows **Signing in on this device** (a browser-only drive: a **Sign-in** button),
and the drive and the lock screen show **Log out**. Choices, per browser, never synced (`evd.remember`):

- **Automatic** (default): "Until I log out" where Drive has its address to itself, "this tab only" elsewhere.
- **Until I log out**: signed in until Lock or Log out, also after the browser closes.
- **Lock after 1, 5, 10, 30 or 60 minutes without use**, in every tab.
- **Until I close the browser**.
- **Ask for my passphrase every time** (as with Labs off).

*Where.* Every app on one address can read Drive's storage and use its browser keys, so an address counts as Drive's own
("dedicated") only if it is `localhost`, its host is built in (`drive.evolvetech.dev`) or listed in `hosts.json` next to
the page (`scripts/publish-site.sh` writes `["drive.evolvetech.dev"]`; self-hosters on a static host add theirs), or a node
serves the page (same-origin `/v1/health` answers `evolve-drive-node`). `127.0.0.1` is not `localhost` here. If a check
cannot be made (no network, a 5xx answer) the address is "unknown": nothing is resumed, kept or deleted, and the page
says it will ask next time. Anywhere else ("shared", www.evolvetech.dev) "Until I log out" and "Until I close the
browser" are greyed, with "For your safety, staying signed in after this tab closes is only offered at
drive.evolvetech.dev, which runs nothing but Drive." (a copy whose `hosts.json` lists no host names none), and every
choice keeps the sign-in for this tab only (sessionStorage). Leaving Drive by a link on the page ends it; Back and the
address bar do not; reopening a closed tab or a restored session brings it back.

*Deployment preconditions.* These make the rule on where true, and are the operator's to keep:
- drive.evolvetech.dev serves nothing but Drive (no other app, page or script on that address), and serves `hosts.json`
  beside Drive's `index.html`, as `scripts/publish-site.sh` writes it.
- www.evolvetech.dev (and any address shared with other apps) never answers `/v1/health` with
  `"app": "evolve-drive-node"`, and does not list its own host in `hosts.json`.
- A self-hoster whose proxy sends `/v1/*` to a node on an address that other apps share makes that address "dedicated"
  (the node answers `/v1/health`): there, Drive's remembered sign-in is open to those apps. Serve Drive and its node on
  an address of their own.

*How.* At unlock the page makes, once, a non-extractable AES-256-GCM key W in IndexedDB `evd-session` (anything else
stored under that name is replaced) and keeps D wrapped under W (random 96-bit IV, AAD
`evd-session/v1\n<account>\n<mode>\n<marker>\n<time>`): in `evd-session` (key `rec`), or in sessionStorage `evd.session`
for this tab only. The record carries the time it was made. "Until I close the browser" also sets a session cookie
`evd_open` (with the page's port in its name, `evd_open_<port>`, as cookies ignore ports) holding a random marker the
record must match (SameSite=Strict, Secure on https; not secret). On load the record is refused and deleted if it was
made before the last lock (`evd.lockedAt`), the idle time is past, the marker is missing or different, or the account or
mode changed; otherwise D goes to the WASM engine as bytes (`Engine.resume`) and the page zeroes them. A lock that lands
while a tab resumes wins: the tab notes the time before it reads the record and drops the engine if a lock came after.
A lock time that is unreadable or more than 5 s ahead (the clock was set back) counts as a lock now, and is stored so,
which refuses older records and lets new ones work. `deviceKey` copies
D from the key's own memory straight into a JS array, so no Rust copy is left in freed memory.

*Idle.* Tabs write use (keys, pointer, wheel, focus; not sync) to localStorage `evd.active`, at most every 15 s. Each tab
checks every 30 s, when shown or hidden, at the first use after the limit, and on load before any resume. A stamp that
cannot be real (not a number, or ahead of now) counts as expired on load and is ignored by an open tab, whose own use
still counts (from now, if the clock was set back). The test hook `evd.idleMsTest` can only shorten the limit.

*Lock and Log out.* Lock, first: writes the time to `evd.lockedAt`, deletes this tab's record and the cookie, and tells
the other tabs (BroadcastChannel `evd-auth`, `{t: "lock"}`, no secrets; the change of `evd.lockedAt` reaches them too).
Then the tab stops its work (node requests are aborted), frees the engine and deletes the shared record. A tab that missed
the lock (frozen, discarded, kept for Back) locks when it is shown again, since it opened its keys before `evd.lockedAt`,
and a record it kept is refused. The seal and the settings stay, and W too on a dedicated address; elsewhere Lock deletes
W (records there live only in tabs, and one that missed the lock must not open even if another app removes
`evd.lockedAt`), and the next unlock makes a new one. An unlock posts `{t: "unlocked"}` and the other tabs
open from the new record (not for this tab only). Every tab listens from its start, so a tab opened before the switch
was ticked follows Lock, Log out and the idle limit too. With the switch off a tab ignores lock messages and lock times
(another app on a shared address could send them, and unsent changes would be lost). Log out: Lock, plus deleting `evd-session` (W included),
`evd.session`, the cookie and `evd.active`. It keeps the seal, node, mode, settings, Labs and browser-only drive data;
Remove this device takes the keys off the browser; with the switch on it also locks as Lock does. It always posts
`{t: "removed"}`; on it, or on seeing the keys go, the other tabs end their session once the keys are really gone. With the switch on, changes not
yet sent when Drive locks (by itself or by hand) are sealed by the core's cache (`export_cache`) before the engine is
freed, kept in IndexedDB `evd-pending`, one entry per tab, and carried on by the next unlock (`restore_cache`); an entry
is read and deleted in one step so only one engine continues it, and a failure there never stops an unlock.

*Limits.* Scripts on the same address can use W, hence the rule on where. W and the record are on disk in the browser
profile (Chrome writes sessionStorage to disk too): a copy of the profile opens the drive under every choice except
"Ask". After a browser closes while unlocked, an expired record stays on disk until Drive next opens. Browsers that
restore the last session keep session cookies, so "Until I close the browser" may not lock; the idle limit is the hard
bound. Another app on a shared address can still delete or replace Drive's `evd.*` storage (locking it, or making it ask
again). Log out tells the node only with authenticator codes (below).

### Passkeys

Labs, off by default ("passkey" on the Devices screen, kept in that browser as `evd.labs.passkey`). With it off nothing
below is shown, asked or stored, and no WebAuthn call is made; a device that already has a passkey still asks for it at
unlock (turning the switch off does not weaken it), and its Devices screen still lists it. Code: `web/passkey.js`,
`crates/core/src/drive.rs` (`DeviceSeal`, `PasskeySlot`).

**What a passkey does, in plain words.** With a passkey added, this device opens only with your passphrase **and** a tap
of your passkey (a security key such as a YubiKey, or the passkey in your phone or computer). Someone who copies this
computer's files, or learns your passphrase, cannot open your drive on it without the passkey. Your Emergency Kit
still opens your drive on any device without a passkey, so a lost passkey never loses your files. **What it does not
do:** it does not protect a device that is already unlocked, or a stay-signed-in sign-in kept without "Open with a
tap"; it does not protect copies of this device's keys made before the passkey was added (a backup, an older copy of
the browser's files): they still open with your passphrase alone; with "Open with a tap" and a passkey that is this
computer's own (Windows Hello, Touch ID, a phone's screen lock), this computer and its PIN or fingerprint open Drive,
with no passphrase; removing a passkey does not take it out of older copies of this device's keys (see Limits); it does
not stop someone who has your Emergency Kit and your passphrase (authenticator codes stand there); it adds nothing on
other devices (each device has its own passkeys); and it encrypts nothing your files were not already encrypted
with.

*Where.* Only where Drive has its address to itself (as for staying signed in: `localhost`, drive.evolvetech.dev, a host
in `hosts.json`, a page a node serves). Elsewhere the section says "For your safety, passkeys are only offered at
drive.evolvetech.dev, which runs nothing but Drive." (or names none) and calls nothing. The relying party id is the
page's own host, never a parent domain: with `evolvetech.dev` any page on any subdomain could ask for the same tap. It
is the whole host, not the address: any page served on that host, on any port, can ask for the same tap, so the page
says "pages on <host>", and the rule on where is about the host. A browser or passkey that cannot do the PRF extension
is refused at enrolment ("This browser or passkey can't add a key to your unlock. Use authenticator codes, or a longer
passphrase."; a browser-only drive: "Use a longer passphrase."), found at run time only: no user agent checks.

*Keys.* A = Argon2id(passphrase, salt) as before; P, the passphrase share, = derive("evolve-drive v3 passphrase share",
A); B, the passkey share, = 32 random bytes made with the first passkey. With a passkey the seal is `v: 3`: D =
derive("evolve-drive v3 device key: passphrase and passkey", P || B), AAD `evolve-drive/v3/device-state\n<account>`, and
the state holds B too. Each passkey adds a slot to the seal, `{id, rp_id,
salt, wrapped, added}`: the credential id, its relying party id, a 32-byte PRF input, and B sealed (XChaCha20-Poly1305)
under derive("evolve-drive v3 passkey slot", PRF output || credential id) with AAD
`evolve-drive/v3/passkey-slot\n<account>\n<rp_id>\n<id>\n<salt>`. At most 16 slots. `v: 3` makes an older version say
"unknown device seal format" rather than "wrong passphrase". A device without a passkey keeps its v2 seal byte for byte.

*Why P has its own context and salt.* "Open with a tap" keeps P on disk, so P must open nothing but the v3 seal, and that
only with B. P comes from A under its own context, never v2's ("evolve-drive v2 device key"), and the first passkey and
the last one's removal each seal under a new salt. So P opens no v2 seal of this device: not the one from before the
first passkey (a backup, or a copy of the profile made then), not the one after the last passkey went, not even one under
the v3 seal's salt; and v2's D (a sign-in kept from before the first passkey) taken as P opens nothing, even with a tap.
The cost: the first passkey and the last one's removal ask for the passphrase, since a new salt means stretching it
again (`prepare_reseal`: checked against the stored seal, then Argon2id under the new salt; two runs), even right after
an unlock, as the page keeps no passphrase.

*Adding one* (unlocked, Devices screen or a browser-only drive's Sign-in screen). `create()` with rp id = host, a random
user id per passkey, algorithms -8, -7, -257, resident key discouraged, user verification required (hmac-secret gives
other outputs without it), the device's passkeys excluded, attestation none, and the PRF input. Then always one `get()`
with the same input (two taps at most): if `create()` gave a PRF output and the `get()` gives another, it is refused,
and nothing is stored before both agree. Each get() must carry the UV flag (bit 2 of the flags byte of
`authenticatorData`): the authenticator verified the person, not only that the page asked. The first passkey asks for the
passphrase before the taps (see above), makes B and seals v3 under a new salt; the next ones add a slot and ask for no
passphrase. The message then says what opens the device: with nothing kept, the passphrase and the passkey; with a
sign-in kept without "Open with a tap", that sign-in until Drive locks; with "Open with a tap", one tap. A stale tab
cannot overwrite a newer seal: the stored seal must open with the keys in memory, and the page stores only if it is
still the one it read. The engine takes on a new seal's keys only once the page has stored it (`adopt_seal`), so a seal
the browser did not keep leaves the engine on the stored one, free to try again. A v1 device (plain Secret Key beside
it) moves to v2 first (unlock once).

*Unlocking.* The lock screen says "This device also needs one of its passkeys: your browser asks for it after Unlock."
The passkey is asked first (allowCredentials: the device's slots), then the passphrase is stretched; a wrong passphrase
keeps the tap's B in the tab, so the retry needs no second tap, but for 60 seconds and 3 wrong passphrases at most, and
not once the tab is hidden: then B is freed (its memory zeroed) and the next try asks for a tap again. A tap that
completes in a tab already hidden is used for that try only, never kept. "No passkey answered" and "That passkey does
not open this device" leave it locked.

*Removing one.* Removes its slot and rewrites the seal with the same B and sealed state (rotating B adds nothing: an old
copy was already open to that passkey and the passphrase), then tells the passkey manager where the browser can
(`signalUnknownCredential`), else asks the person to delete it there. Remove this device and the Emergency Kit sign-in
tell it the same for the passkeys of the seal they remove or replace. The last one: "This device will open with the
passphrase alone. Remove this passkey?", then the passphrase (always), then a v2 seal from the passphrase under a new
salt. With "Open with a tap" on, the setting goes off with it and the kept record becomes one of the new D (or none).

*Open with a tap* (with "stay signed in" and a passkey, where Drive has its address to itself; under Until I log out,
the idle limit and Until I close the browser). The kept record then holds P instead of D (`tap: true`, AAD
`...\n<time>\ntap`, `evd.remember` gets `tap: true`). P opens nothing without a tap, so the record outlives Lock, the
idle limit and the browser closing: open tabs lock as chosen, and each new load (refresh, new tab, restart, after Lock)
shows "Tap your passkey to open Drive." with **Open Drive** and **Use my passphrase**. The tab that locks writes the
record again after the lock time and tells the other tabs. A disk copy or a hostile script gets P only: with this
device's v3 seal nothing without the tap, and with any v2 copy of it nothing at all (see Keys). But P checks the
passphrase: whoever copies the browser profile (the record and W) can test passphrase guesses offline, stretching each
guess under the seal's salt and comparing, at the cost of one Argon2id run per guess, as with a v2 seal. A v3 seal with
no tap record does not allow this: checking a guess against it means opening the seal, which needs B too. Log out
deletes the record, and asks for the passphrase and a tap again.

*Lost passkey.* The lock screen says "Lost your passkey? Use your Emergency Kit. Your files are safe; this device gets
new keys." and opens the Kit sign-in with the account (and node) filled in. On a node: the Kit opens the keyring, this
device registers new keys and seals v2; the old entry stays in the device list to revoke. A browser-only drive: the
keyring kept in this browser, sealed under the Kit, opens with the Secret Key and the Kit passphrase, the device seals
v2 again, and the registration kept for "Move to a node" names the new device keys (the node takes only the device that
signs): the seal is stored first, and put back if the registration cannot be written. Either way "Open with a tap" is
turned off (new keys have no passkey; it would come back by itself with a later one).

*Limits.* A script on Drive's own address can ask for the tap while the person is there; the passkey proves a tap, not
which page asked, hence the rule on where. Nothing anchors the seal: whoever can write this browser's storage, or puts
back an old copy of it, can replace the v3 seal with an older v2 seal (from before the first passkey), and the device
then opens with the passphrase alone. A v1 state with its plain Secret Key put beside the v3 seal does not open in this
version (the unlock takes the passkey and never opens v1 there); with the passphrase alone it opens only if the v3 seal
is removed too, in an older version of the app, or with offline tools. Drive cannot detect that rollback: no counter or
record outside the browser says which seal is current. The PRF output reaches the page's memory as bytes the
page zeroes; it is never stored or logged. Platform authenticators synced to other devices (iCloud Keychain, Google
Password Manager) carry the passkey with the account they sync with: the factor is then that account plus the device. A
platform passkey on this same computer, with "Open with a tap", makes the second factor the computer itself plus its PIN
or fingerprint: P is on its disk and the passkey answers there.

The PRF output crosses classical key exchanges on its way to the page: CTAP's PIN/UV protocol encrypts it under ECDH on
P-256 (USB, NFC, Bluetooth), and a phone's passkey also travels through the hybrid tunnel, whose handshake is classical
too. Whoever records that traffic and later breaks P-256 (a quantum computer) learns the PRF output, and with a copy of
the seal, B. That is why B is never enough alone: D also needs P, which needs the passphrase (with "Open with a tap" P
is in the browser's files, so B and a copy of those files are enough). The project's rule of hybrid post-quantum key
exchange cannot reach inside the authenticator's protocol, so a passkey adds a factor here, not post-quantum protection.

B is not rotated when a passkey is removed (rotating it would need a tap of every remaining passkey). Whoever holds an
older copy of this device's seal with the removed passkey's slot, and that passkey, gets B; with the passphrase of that
copy they open it, and with the current passphrase this device's current seal too. Both hold the same keys, so a new B
alone would not take those keys back: only new keys would, and key rotation is not built (see Limits, Lost devices). The
Emergency Kit sign-in gives this device new device keys and a v2 seal; the drive key stays the same.

### Authenticator codes

Labs, off by default ("authenticator codes" on the Devices screen, kept in that browser), and only with a node started
with `--totp` (off by default; `/v1/health` then says `"auth": ["totp-1"]`). Without the flag the node serves none of
the routes below (they answer as any unknown path), checks nothing and stores nothing new; with it, an account that has
not turned codes on works exactly as before. With the Labs switch off the page looks as before, except that it always
answers a node that asks for a code (a device must not be locked out because codes were turned on elsewhere).
Answering one also registers a logout token with the node and writes `evd.endToken` in that browser, renewed at each
unlock while it is there; with the switch off nothing uses it (no Log out reaches the node), and Remove this device
clears it.

**What codes do, in plain words.** With codes on, your node asks for a 6-digit code from an authenticator app on your
phone (or a recovery code) before a new device, or one that logged out, can sync. They stop someone who has your
Emergency Kit and your passphrase, but not your phone, from downloading your keyring, adding a device or syncing, and
they make Log out end a device's access to the node. **What they do not do:** they encrypt nothing (your files already
are); they do not stop someone using a device that is already signed in, the person who runs the node (who could skip
the check), or a fake page that asks for a code and passes it on at once (passkeys resist that; codes do not). A drive
that lives only in a browser has no node to check them: its Sign-in screen says "Codes need a node. This drive lives
only in this browser, so nothing can check them. Move it to a node first to use them."

*Codes.* RFC 6238: a 32-byte secret, HMAC-SHA1, 6 digits, 30 seconds, as `otpauth://totp/Evolve%20Drive:<node host>?
secret=<base32>&issuer=Evolve%20Drive&algorithm=SHA1&digits=6&period=30` (the settings every app accepts; SHA-1 is only
the code's MAC, it encrypts nothing). SHA-1 and HMAC are a few lines in `crates/core/src/totp.rs`, checked against the
FIPS 180, RFC 2202, 4226 and 6238 vectors, rather than a new crate. The page shows a QR code (`web/qr.js`, drawn as SVG
with `createElementNS`, so the strict CSP and Trusted Types stay clean) and the secret as text.

*Storage on the node* (`accounts/<aid>/totp.json`, 0600, written whole under the account lock and `totp.lock`): the
secret sealed with XChaCha20-Poly1305 under totp_key = derive("evolve-drive v2 totp seal", Secret Key) with the account
in the AAD; the last step taken; for each device, and apart for the Emergency Kit path, the count of wrong codes and
the time its tries resume; the 10 recovery codes as derive("evolve-drive v2 recovery code", code) (128 random bits each
need no slow hash); how often to ask; and which device turned codes on, and when. Devices send totp_key with each code;
the node opens the secret, checks, and drops both. A copy of the node's disk alone cannot make codes. **But the Secret
Key gives totp_key: whoever has the Emergency Kit and a copy of the node's disk (a backup) can open the secret and make
codes, and with the passphrase too can then sign in without the phone.** Setting up a new phone makes a new secret but
does not change totp_key, so a later copy of the disk opens with the same Kit. So codes stand between the Kit and
passphrase and your drive, not between the Kit and a copy of the node's disk: keep backups of the node as safe as the
Kit. (A key held by the node alone would not help: it sits on the same disk.) The running node learns totp_key, but it
could skip the check anyway. Codes, keys and secrets in the node and the native programs are held in memory that is
wiped when dropped, where Drive owns that memory: request bodies are wiped where nothing else shares their bytes, but
the HTTP stack's and standard input's own buffers are not Drive's to wipe. In the page they are JS strings, which
cannot be wiped at all; the page drops them after use.

*Checking.* Steps T-1, T and T+1 are taken, each only above the last one taken (kept on disk), so a code works once and
a second device within the same 30 seconds waits for the next one. Only a registered device's signature or the recovery
token may try, 20 tries a minute per client. Wrong codes are counted per device that signs its tries, and apart for
tries with the recovery token (the Emergency Kit), kept on disk: 5 in a row block that device's (or the Kit's) tries for
15 minutes, doubling up to a day. Someone with the Kit, or a stolen device that logged out, therefore cannot lock the
owner's own devices out; a revoke drops the device's count. **The Kit's count is one for everyone who holds the Kit:**
the owner's own Kit sign-in on a new device shares it with anyone else who has a copy, so wrong codes typed with a
stolen Kit can block the owner's Kit sign-in for up to a day. The way back is a marked device (pair the new device from
it: a paired device's tries are its own, and the marked device can **Let in** it), or whoever runs the node
(`evolve-drive-node totp off`), or waiting until the block ends. A right code resets only its own count and tells the device
"N failed code attempts since you last signed in", and how many wrong codes were typed on other devices or with the Kit.
A wrong code, a right code with a wrong totp_key and a used code answer alike (403 `wrong code`), and a blocked device
or Kit path answers 429 with `retry_after`, without checking or counting. What is neither six digits nor a recovery code
(26 base32 letters, spaces and dashes ignored, 0, 1 and 8 read as O, I and B) is a typing slip: 400 `not a code`, not
counted; the page and `evolve-drive-mcp code` check the shape before sending.

*Turning on, replacing, turning off.* Before **Turn on codes** the Devices screen names the devices that will each ask
for a code once, AI assistants included. Setup is three steps, in this order: the QR code (any authenticator app, for
example Google Authenticator, Microsoft Authenticator or 2FAS); the 10 recovery codes, with "I saved them" ticked before
going on, and the advice to keep them **apart from the Emergency Kit** (a password manager, or a printout kept
elsewhere: Kit, passphrase and one recovery code together get in without the phone); then a code from the app, which
sends the setup. Nothing reaches the node before that last step. Turning on needs one right code for the new secret and
makes every other device type a code once (it may be one nobody remembers; the design said only new devices would ask);
their prompts say which device turned codes on, and when (the status route answers a device without a mark with that
only). Replacing the phone
(new secret and 10 new recovery codes) and turning off need a current code or a recovery code, or that this device typed
its own code in the last 10 minutes: after a recovery code ("Recovery code used, 9 left. Set up your new phone now.")
the new phone is set up without spending a second one. Every change also needs the right totp_key. Phone and every
recovery code lost: whoever runs the node runs `evolve-drive-node totp off <account>` (as the node's user; it works while
the node runs, takes the node's lock file and never makes one, like `roots remove`).

*After a code: a device mark.* Requests are already signed by the device key, so the node records
`accounts/<aid>/verified/<device>` (`{at, until, own}`): no token to steal or keep, bound to the device. "Remember this
device" (ticked by default) lasts until Log out, a revoke or **Sign out other devices**; unticked, 12 hours. The account
choice "Ask for a code" (once on each device, every 30 days, every day) is checked against the time of the code. With
codes on, every signed route answers 401 `{"error":"code required"}` to a device without a live mark, except the code
itself (`POST .../totp/verify`), Log out (`POST .../sessions/end`) and the status (`GET .../totp`, which tells a device
without a mark only who turned codes on and when). One list of routes in `crates/node/src/server.rs` (`ROUTES`, with
who may call each) builds the router, and `crates/node/tests/totp.rs` sends every signed route in it from a device
without a mark, so a new signed route cannot miss the gate. The page then shows one prompt for every call waiting,
sends the code and makes the calls again. **Lock** closes it and locks Drive on this device until a code is typed (the
prompt says so). One prompt per browser: tabs tell each other (BroadcastChannel) when one asks and when the node took
its code; another tab waits ("Type the code in the other Drive tab that asks for it.") and syncs once it is taken, and
of two tabs that start asking at once the earlier keeps its prompt. The waiting tab offers **Type it here instead**, for
an asking tab that was closed, frozen by the browser or cannot be found: its prompt then takes over, and a prompt still
open in another tab closes.
- *Emergency Kit sign-in.* The keyring read and the device add with the recovery token answer 401 too; a code with the
  recovery token returns a grant (32 random bytes, in node memory as their BLAKE3, 10 minutes, at most 256 in all and 4
  per account) for one keyring read and one device add (`x-evd-grant`), and the new device starts marked. The grant's
  place is held before the code is tried, so a code is never spent when no grant can be given (429). A new phone,
  turning codes off and **Sign out other devices** end the account's grants, and a grant only works under the codes it
  was given under. The page keeps the keyring it read, so a mistyped passphrase costs no second code; Back drops it,
  with the recovery token and the grant.
- *Let in.* A marked device can mark another with a code it types (`device` in the verify body): the Devices screen
  shows "Needs a code" and **Let in** beside a device the node will ask, and `evolve-drive-mcp code` or **Let in**
  answers for the AI device. A device let in this way did not type the code, so it cannot replace codes without one.
- *Pairing.* The mailbox is unchanged; answering and granting are signed routes, so the approving device must be marked,
  and the new device asks for a code at its first sync.
- *Keyring reads* (Change passphrase) are signed as well as carrying the recovery token, so a marked device can read it.
- *Log out* (shown with the codes switch on) sends `sessions/end`, which takes this device's mark away. On the lock
  screen the keys are closed, so it cannot be signed: at each unlock with codes on (and after a code) the page registers
  a logout token with the node (`PUT .../sessions/token`, signed; the node keeps its BLAKE3 hash in the mark) and keeps
  it in `evd.endToken`; Log out there sends `{device, token}` unsigned. The token can only end this device's session,
  the same as a click on Log out at the device, so it is kept in plain storage on purpose; asking for the passphrase
  instead would stop someone who does not have it from logging out. The node answers `{ok}` whether or not it ended a
  session (another token, no mark, no such device or account), after the same reads, so the answer does not tell who
  is signed in; so the page also keeps `evd.endSession` after it, and the next unlock sends the signed Log out too.
  Only 404 and 405 mean a node without codes; no answer, 408, 429, a 5xx or any other refusal leaves `evd.endSession`,
  and the next unlock sends it first (signed).
  `{"others": true}` (**Sign out other devices**, needs a marked device) takes every other mark away. A revoke takes the
  device's mark, turning codes off takes all of them.

Routes (`--totp` only; bodies at most 4 KiB, JSON objects with no unknown fields): `GET /v2/accounts/:aid/totp` (status:
`on`, `marked`, `ask`, `codes_left`, `failed` (every device and the Kit), `blocked_until` (this device), `fresh`,
`remembered`; without a mark only `on`, `marked`, `by`, `since`); `PUT` the same path `{key, secret?, code?, recovery?,
current?, ask?}` (turn on or replace: `secret`, `code` and the 10 `recovery` hashes together; or change `ask`); `DELETE`
it `{key, current?}`; `POST .../totp/verify {key, code, remember?, device?}` (reply `failed`, `elsewhere`, `codes_left`,
and `grant` for the Kit); `POST .../sessions/end {others?}` signed, or `{device, token}` unsigned (always `{ok}`); `PUT
.../sessions/token {token}`. The native client has `totp_enable`, `totp_verify` and `end_session`.

## Root slots (Evolve account records)

Off by default. Only a node started with `--roots` serves them; without it every `/v1/roots/...` path answers exactly as
any unknown path does (the app folder, or a plain 404). They hold the sealed root records of the Evolve account
(a separate project, spec section 4.4): one record per slot, named by its record id `rid` (32 lowercase hex
characters). The node never receives anything that opens a record.

Routes. Each checks in the order given, so a request without a valid token (for a claim: without the setup code or a
device signature) learns nothing about the body checks. Errors are `{"error":"<text>"}` with the texts quoted here.

- `POST /v1/roots/<rid>/claim`, body exactly `{"token_sha256":"<64 lowercase hex>"}`, byte for byte (no spaces, no other
  key). Rate; then who claims: when any device header (`x-evd-account`, `-device`, `-time`, `-sig`) is present, a device
  of an account on this node (the signed-request check every signed route uses: 400, 401 or 403 as there, and a
  signature already used is 409 `replayed request`; a body the route did not read whole cannot be checked and is 401
  `bad signature`); otherwise the setup code in `x-evd-setup`, compared as registration compares it (spaces and dashes
  removed, letters uppercased, BLAKE3 of both), 403 `wrong setup code` (also when the node has no setup code). Then the
  rid and the body, 400 `bad claim`; a slot for the rid, 409 `slot exists`; the owner's count, 409 `slot limit`; then
  200 `{"ok":true}`, an empty slot holding the hash.
- `PUT /v1/roots/<rid>` with `x-evr-token`, body the envelope. Rate; rid and token, 404 `not found`; size, 413
  `too large` over 65,536 bytes (the route reads no more than that); the envelope's form, 400 `bad envelope`; its `rid`
  equal to the path, 400 `rid mismatch`; its `version` greater than the stored one (any version in an empty slot), 409
  `version must increase` for an equal or lower one; then 200 `{"ok":true}`. The version check and the write happen
  under a lock, so of two PUTs with one version exactly one is stored.
- `GET /v1/roots/<rid>` with `x-evr-token`: the envelope bytes exactly as PUT, `Content-Type: application/json`,
  `Cache-Control: no-store`. A slot with no envelope yet is 404, like an unknown rid.
- `DELETE /v1/roots/<rid>` with `x-evr-token`: erases the envelope and the slot, 200 `{"ok":true}`.

The token: exactly one `x-evr-token` header of exactly 64 lowercase hex characters. The node decodes it and compares
SHA-256 of those 32 bytes (not of the hex text, unlike Drive's recovery hash) with the slot's hash in constant time. A
missing, repeated, malformed or wrong token, a malformed or unknown rid and a freed slot all get the same 404
`{"error":"not found"}`. Their response times can differ (an unknown rid answers without reading a slot file: tens of
microseconds on loopback), and whoever may claim learns from 409 `slot exists` whether a rid has a slot.

The envelope as the node checks it: a JSON object with exactly the keys `format`, `v`, `rid`, `version`, `kdf`, `norm`,
`aead`, `nonce`, `ct`, and in `kdf` exactly `alg`, `m`, `t`, `p`, `salt` (no key twice, no array in place of an object);
`format` `evolve-root`, `v` 1, `norm` `EVN1`, `aead` `A256GCM`, `alg` `argon2id`; `version` a whole number from 1 to
2^31 - 1 (the account page's ceiling); `m`, `t` and `p` inside the range record openers accept (19,456 to 131,072 KiB, 2
to 6 passes, 1 lane, `m` times `t` at most 393,216); `salt` 16 bytes, `nonce` 12 bytes and `ct` at least 16 bytes, each
as unpadded base64url. The node cannot check that an envelope opens.

Limits:

- At most 4 slots per account (claimed by its devices) and 4 claimed with the setup code, counted apart. A slot that
  has received no PUT is freed once 3,600 seconds or more have passed since its claim: from then on it answers as an
  unknown rid, counts for nothing and its rid can be claimed again (its file is erased at the next claim). A slot with
  an envelope never expires; only its token (DELETE) or the operator removes it.
- Per client, with the node's per-minute counters: 60 GETs, and 20 writes (claims, PUTs and DELETEs together), the first
  check each route makes, 429 over them (the body is read before it, up to the route's limit: 65,536 bytes for a PUT,
  1,024 for a claim). Behind a proxy that is not on the same machine or private network, every client counts as one (as
  for every limited route).
- One file per slot, `roots/<rid>` in the data folder (0600, folder 0700): the token's hash, the owner (an account id,
  or `setup`), the claim time, the version and the envelope. Every write replaces it whole (temporary file, fsync,
  rename, folder sync) under a lock, so a crash leaves the old slot or the new one, and a count and the claim it allows
  are one step. A file that is not a slot is kept: its rid answers 404 and cannot be claimed until the operator removes
  it. A slot file the node cannot read at all (permissions, too many open files) is an error, never a free place: every
  route on its rid, and every claim, answers 500 `storage error` until it can be read again. The lock is an advisory
  file lock (`flock`): on a file system without one, every claim, PUT and DELETE answers 500 `storage error` and reads
  still work.
- No redirect: with `--roots`, nothing under `/v1/roots` reaches the app folder. Paths below the routes answer the JSON
  404 above; other methods on the routes, 405. Pages of sites listed with `--origin` may call the routes (CORS).
- Nothing else: no history of a slot, no quota beyond the slot counts and the 65,536-byte envelope, and no way to repair
  or recover a slot over HTTP. The slot file holds the envelope as JSON text, so one file can reach about 131 KB on disk
  (line breaks and quotes take two bytes each): at most 4 per account plus 4 with the setup code. A version can be
  raised to 2^31 - 1 in one PUT, after which the slot takes no newer one.

Who can do what:

- The node operator, or anyone with a copy of the data folder, sees per slot the rid, the hash of its token, who claimed
  it (an account id, or `setup`) and when, the version, the envelope (ciphertext and its key derivation settings) and
  its size, and when requests come. Not the token, and nothing that opens an envelope without the Root Secret Key and
  the passphrase. The operator can delete or replace slot files, serve an older envelope, or store nothing (rollback,
  denial of service).
- Whoever has the setup code can claim up to 4 slots at a time and a device of an account on the node up to 4 for its
  account; each empty one is freed an hour after its claim. Claiming a rid first, with another hash, keeps its owner out
  of that rid on this node: for an hour if the claimer stores nothing, and until the operator removes the slot if the
  claimer stores an envelope with its own token (the node cannot tell that it does not open). The same way, whoever
  has the setup code, or one device of an account, can fill that owner's 4 slots for good. `roots list` shows such
  slots; `roots remove` frees them. Neither can read, replace or erase a slot without its token.
- Whoever has a slot's token can read it, replace its envelope with a higher version and erase it; no other slot.

Operator commands, local only: `evolve-drive-node roots list [--dir DIR]` prints each slot (rid, owner, claim time, and
the version and size, or the time an empty slot has left), never a token or hash; `evolve-drive-node roots remove RID
[--dir DIR]` erases one slot whatever it holds (for a slot whose token is lost). Both work while the node runs: `remove`
takes the slot folder's lock file, as the node's writes do; `list` takes no lock (slot files are only ever replaced
whole). `remove` never makes the lock file (run as another user, it would make one the node cannot open): with none, it
removes nothing and says so. Run both as the node's user.

## Files and folders

- A file is cut into **256 KiB chunks**. Each chunk is padded (last chunk only, to a power of two of at least 4 KiB),
  encrypted with XChaCha20-Poly1305 under a random per-file key (associated data: file id and chunk index) and
  stored under `BLAKE3(ciphertext)`. No cross-file deduplication, on purpose.
- The **manifest** (file id, size, file key, chunk ids) is padded and encrypted with the manifest subkey and stored
  the same way. The folder tree refers to it by id, so the node cannot swap one for another.
- The **folder tree** is a Loro movable-tree CRDT. Node metadata: kind, name, and for files size, mtime, manifest id.
  Rename sets `name` (last writer wins per field); move is a tree move (concurrent moves resolve, cycles are
  refused); delete moves to Loro's deleted root. Names may repeat; the UI sorts folders first, then by name.
- Why Loro: it has a movable tree that handles concurrent moves, which Automerge does not provide (it has
  maps and lists only, so moves would need a hand-made scheme); it is MIT-licensed and compiles to
  `wasm32-unknown-unknown`. Cost: it is most of the wasm size, and its dependency `imbl` is MPL-2.0 (see licences).
- **Encrypted updates**: each device exports the Loro ops it created since its last acknowledged upload, pads them
  to a size bucket and seals them with the update subkey. Re-sending after a failed upload is safe.

## Sync

The node keeps, per account, a blob store and an append-only update log numbered 1, 2, 3...

1. Upload queued blobs (`PUT /blobs/<hash>`; the node checks the hash), then the update (`POST /updates`).
2. Pull `GET /updates?after=<n>` until empty; import each into the local tree (any order, any number of times). A
   page whose `next` does not move past `<n>`, or more than 10,000 pages in one sync, stops the sync with an error
   (browser and native client alike), so a misbehaving node cannot keep a device fetching for ever.
3. To download, fetch the manifest and chunks by id, verify each hash, decrypt, check padding.

Phase 1 pulls the whole log on every start and polls every 5 seconds. **Phase 1.5**: direct device-to-device
WebRTC for large files and instant updates, using the node only for signalling (the same signed channel as
pairing). Nothing in the format changes; it is not built.

## Phase 2: spreadsheets (Evolve Grid)

A spreadsheet is a node of kind `sheet` in the folder tree (its name, folder and moves are tree data, like a file's).
Its content is its **own Loro document**, kept per node id and synced as encrypted updates for the same account,
through the same log, keys and node as the tree. The node still sees only ciphertext: an update is sealed with the
same update key; the plaintext is `EVSH`, one length byte, the sheet id and the Loro bytes, padded to a size bucket
like every update. Tree updates stay plain Loro bytes, so the node cannot tell a tree update from a sheet update, or
which sheet it belongs to. Local edits are exported as ops since the last acknowledged upload, in slices of at most
20,000 ops so a big import stays below the node's 2 MiB body limit.

### Document model (`crates/core/src/sheet.rs`)

```
tabs   movable list of tab ids (tab order)
t      map: tab id -> map {
         name   text
         rows   movable list of row ids   (the order is the order on screen)
         cols   movable list of column ids
         cells  map "<row id>.<col id>" -> input text ("12", "hello", "=SUM(A2:A9)")
         fmt    map "<row id>.<col id>" -> format tokens ("b", "i", "f:cur", ...)
         colw   map column id -> width in pixels }
```

- **Stable ids.** Rows and columns are random ids; position is only where the id sits in the list. Inserting, deleting
  or moving a row on one device never renames the cells another device is writing.
- **Cells** hold the user's input and, separately, a small format (bold, italic, number format), so a bold toggle on one
  device and a text edit on another both survive. The same cell or field written twice is last-writer-wins.
- **Formulas keep ids, not positions.** Typing `=SUM(A2:A9)` stores `=SUM(⟦row:col⟧:⟦row:col⟧)` (ids; `$` marks and
  other tabs, `⟦tab!row:col⟧`, are kept). The screen, the formula bar and IronCalc always see A1 text rebuilt from the
  current order. A row inserted on one device while another writes `=SUM(A2:A9)` therefore points at the same cells
  after merging (the range grows if the row falls inside it), and both devices evaluate the same text. References
  to a tab use the tab id, so renaming a tab leaves them intact.
- **Deleting rows or columns** rewrites the range ends that pointed into the deleted block to the nearest surviving
  line (Google Sheets does the same); a range with nothing left, or a single reference to a deleted line, shows
  `#REF!`. The cells of a deleted line stay in the document (orphans), which is what lets undo bring them back.
- **Evaluation** is a pure function of the document: IronCalc (`ironcalc_base`) gets a model built from the current
  order (one sheet per tab, one `set_user_input` per cell) and nothing about it is ever synced. It is rebuilt when the
  document's version changes (an import, undo, insert, delete) and updated in place for local edits of a few cells.
  Rebuilding is linear in the number of cells; 10,000 rows of three columns take well under a second.
- **Undo and redo** are local (Loro's `UndoManager`): they only undo this device's edits and never remove another
  device's. One command (paste, insert, import) is one step. The history is not kept across page loads.
- **Tab names** must be unique ignoring case for IronCalc; if two devices create the same name concurrently, the later
  one shows as `Name (2)`.

### Formula editor (`web/formula-editor.js`, `web/formula.css`, `core/src/formula.rs`)

The formula bar is a `<textarea>` over a mirror `<div>`: the textarea has transparent text and keeps the caret,
selection, IME and the text a screen reader reads; the mirror is `aria-hidden` and holds the same text in coloured
`<span>`s made with `createElement` and `textContent` (no HTML strings, no style attributes: CSP stays strict). The
tokens come from the engine: `core::formula::tokenize` runs IronCalc's own lexer and the wasm export `formulaTokens`
returns kind, UTF-16 span, bracket depth, and for references the range and sheet. Kinds: `fn`, `unknown` (a name the
engine does not have), `ref`, `sheetref`, `name`, `num`, `str`, `bool`, `error`, `op`, `paren`, `sep`. Input over
64 KB is not tokenized (plain text), at most 20,000 tokens are returned, and nothing in the module can panic (tested
with garbage, unbalanced quotes and brackets, and 64 KB inputs). Each distinct range gets one of eight colours, and
while a cell is edited the same ranges are outlined in the grid. `formulaFunctions` lists every function the engine
supports, which feeds completion; `web/formula-help.json` (data, not code) gives a signature and a sentence for the
common ones, and a test checks it only names engine functions. Completion (Tab or Enter accepts, arrows move, Esc
closes) works in the bar and in the in-cell editor; the argument hint shows the current argument in bold. The bar
expands with the chevron (Ctrl+Shift+F) or by dragging its lower edge; the height is kept in `localStorage`
(`evolve-grid.formula-bar`) and capped at half the window. Alt+Enter or Ctrl+Enter inserts a new line, which is stored
in the formula as typed. `tests/formula-contrast.mjs` checks every colour for 4.5:1 contrast in both themes.

### Screen (`web/sheet.js`)

Plain DOM, no framework. The grid is virtualised: a spacer gives the scrollbars the size of the whole sheet (24 px
rows, per column widths) and only the cells on screen exist in the page (a few hundred at any size). Mouse and
keys: click, drag and shift-click selection, whole row or column by its header, drag a header border to resize;
arrows, Ctrl+arrows, Tab, Enter, F2, Esc, Delete, Page Up and Down, Ctrl+A, Z, Y, B, I, D (fill down) and R (fill
right). A formula bar edits the same cell as the in-cell editor. Copy and paste carry formats by default (see Data
tools); Ctrl+Shift+V pastes values only. Dragging the selection by its border moves it (Ctrl, Alt or Option: copies
it), the square at its corner is the fill handle, and the header of selected whole rows or columns drags them to
another place. A click on the border or a header without a drag selects as before; Esc cancels a drag; touch
scrolling and the keyboard are unchanged.
CSV export writes the computed values of the tab; CSV import creates a new tab. Edits are sent a moment after they
are made and other devices' edits arrive with the 5 second sync poll.

### Header, menus, routes

The sheet screen has no app header: top left a home button (back to the folder), then the file name as the largest
text (click to rename in place; Enter or blur saves through the drive's rename, Esc cancels, the core's name rules
apply), the sync state ("Synced automatically", or "Saved in this browser" in this-browser mode; "Saving...";
"Offline: saved on this device, will sync when connected"), and a Share button on the right. Under the
name is a menu bar (File, Edit, View, Insert, Format, Data, Help; Tools and Scripts are left out of the bar until
they have real items), then the formatting toolbar and the formula bar. Menus are data (`BASE_MENUS` in
`web/sheet.js`); other code adds one with `registerMenu({ id, label, after, items })`, and registering items for
`scripts` puts that menu between Tools and Help. The menu bar is `role=menubar` with arrow keys, Esc and focus
return (`menubar` in `web/menu.js`). The page itself never scrolls on a sheet: header, menus, toolbar and formula
bar are fixed, the grid is the only scrolling area and fills the window edge to edge, and the sheet tabs are the
last row. Share has "Download a copy" (xlsx and CSV), "Your devices" (the Devices screen; in this-browser mode an
explanation) and "Copy link". Right of Share is the theme switch (System, Light, Dark; the same select sits at
the top right of the drive screens): a setting of this device (`localStorage` `evd.theme`, never synced), applied by
`web/theme.js`, a classic script in `<head>` that sets `data-theme` on `<html>` before the first paint (no inline
script or style, so the CSP stays strict). Every colour of the page is a CSS variable with a dark and a light value;
colours people give cells stay as they chose them, while default text, grid lines and the app's own colours follow
the theme. The link opens on your own devices (it needs an unlocked device of the same drive);
link sharing with other people is not built.

The address bar holds ids, never names (a hash route, so nothing reaches a server): `#/` the drive, `#/d/<folder id>`
a folder, `#/f/<file id>` a file, and for a sheet `?tab=<tab id>&range=A1` or `A1:C9`. The id is the entry's tree id
(`counter@peer`): it does not change on rename, move or sync (tested in `drive.rs`). Opening a folder or file pushes
a history entry, Back and Forward move between them; the tab and selection only `replaceState`, debounced. The hash
is hostile input: at most 200 characters, strict patterns, then the core looks the id up; anything unknown, deleted
or malformed shows "This file isn't in your drive (or was deleted)" with a way back. A route is kept through the
lock screen and onboarding (the hash is not touched until the drive is shown).

### Data tools (`crates/core/src/sheet/data.rs`)

- **Sort** (`sort_range`): one commit, so one undo step and one set of operations. Cells and their formats move
  within the range; blank cells always go last, numbers before text before booleans before errors, text ignores case,
  equal keys keep their order. A formula that refers to its own row without `$` on the row follows the row
  (`=B2*C2` in a moved row still multiplies that row's cells). Every other reference keeps pointing at the same
  address, so `=SUM(D2:D9)` still totals the range and `=A3` still reads A3, whatever is there after the sort (the
  address semantics of other spreadsheets). Ranges with merged cells are refused. Sort sheet uses the rows below the
  frozen ones; Sort range has a "header row" option. At most 300,000 cells per sort.
- **Filter** (`set_filter`, `set_filter_condition`): per column, either the values to show or a text condition
  (contains, does not contain, starts with, ends with, is exactly, is empty, is not empty). It hides rows in the view
  only. The filter and its conditions are stored in the layout map (`fl`, `fv.<column id>`) and therefore **sync**
  to every device that opens the sheet, as in other spreadsheets: there is one filter per tab, not a filter view per
  person, so a filter set on one device hides the same rows on the others. Each key is last writer wins: if two
  devices change the same column's condition at the same time, one of the two conditions stays. The hidden rows are
  computed from the data on every device and never stored, so they follow edits. The data rows run from the header
  row down to the first row that is empty in the filter's columns. A filter that would evaluate more than 300,000
  cells hides nothing and reports it.
- **Find and replace** (`find`, `replace`): match case, whole cell, search formulas (A1 text) instead of shown
  values; this tab or all tabs. Replace all is one commit (one undo step) and syncs like any edit. A match is found in
  the shown text but replaced in what was typed, so a match that is the result of a formula (unless formulas are
  searched), a match only in a number or date format, and a cell longer than 50,000 characters are left alone and
  counted in the message, never changed silently or cut. Bounds: 200 characters of query, 1,000,000 cells and 32 MB
  of text scanned, 10,000 matches (replace all refuses beyond that), 50,000 characters of a cell examined; a
  replacement may not make a cell longer than 50,000 characters or write more than 32 MB, and fails before writing
  anything if it would. Searching as you type stops at 100,000 cells or 4 MB of text and asks for Enter, which
  searches everything (the search runs on the page's thread).
- **Zoom**: 50 to 200 percent, a setting of this device (`localStorage`, never synced).
- **Copy and paste** (`core/src/sheet/clip.rs`, `web/clipboard.js`): a copy puts three things on the clipboard: tab
  separated text (inputs, as before), an HTML table with each cell's formats (other spreadsheets and documents keep
  bold, colours, alignment and number formats), and the block as JSON under `application/x-evolve-grid`, so a paste
  in Grid keeps formulas, formats and relative references exactly. A paste uses that block, else (from a menu, which
  can only read text and HTML) the last copy made on the page if the clipboard still holds its text, else another
  app's HTML table, else the text. Paste special (Edit menu and the cell menu): values only (typed values; text that
  would read as a number or formula stays text; the target keeps its formats except a date format, so dates stay
  dates), format only, and transposed. **Transposed formulas**: a relative reference swaps its row and column offsets,
  so it points at the same cell of the transposed block (`=A1+1` to the right of A1 becomes `=A1+1` below it); an
  absolute one (`$A$1`) stays; a mixed one (`$A1`, `A$1`) has no exact transposed form, so that cell's value is
  pasted instead. Each paste is one commit (one undo step); at most 100,000 cells counted as rows times columns (the
  same for text, every mode and transposed) and 50,000 characters per cell.
  **Pasted HTML is untrusted**: it is never given to the browser's HTML parser (no `innerHTML`, no `DOMParser`, which
  the Trusted Types policy would refuse anyway); a small tokenizer in `web/clipboard.js` only splits text and tags,
  keeps the text of the first table's cells and an allowlist of formats (bold, italic, underline, strikethrough,
  `#rrggbb` text and fill colours, font size, alignment, number format), and drops everything else (URLs, images,
  scripts, styles other than class rules, attributes, event handlers). It stops at 4 MB of HTML and 100,000 cells,
  and the core checks every value again. A white fill, and black text on no fill, count as automatic so pasted text
  stays readable in the dark theme. Cut works as before (the cells are cleared at once; the paste is a copy).
- **Move** (`move_block`): dragging a range moves its inputs and formats as cut and paste does: formulas anywhere (all
  tabs) that point into the moved range follow it, and formulas inside it keep pointing where they did, moved along
  when they pointed into the range. A range reference follows only when all of it is inside the moved block; one
  that is partly inside keeps its shape (`=SUM(A1:A10)` stays when A1:A2 moves), as in other spreadsheets.
  Conditional formatting rules whose range is all inside move with it (a custom formula's references follow like a
  cell's). What the move leaves behind is cleared. Formulas that pointed at the destination keep pointing there and
  read the moved cells (other spreadsheets show `#REF!`); merged areas do not move (a follow-up). One commit.
- **Fill handle** (`fill_to`): extends the selection down, up, right or left. A column (or row) of numbers continues
  its straight-line trend (one number repeats), ISO dates continue by their step (one date: a day), text ending in a
  number counts on with the same prefix and width (`Item 09`, `Item 10`); anything else, formulas included, repeats
  the block, and formulas shift as when pasted. Formats repeat. Double-clicking the handle fills down as far as the
  data in the column beside it goes. One commit.
- **Moving rows and columns** (`move_lines`): moves the ids in the movable list, so formulas, formats, merges and
  rules follow their cells. One commit.
- **Conditional formatting** (`core/src/sheet/cond.rs`, Format > Conditional formatting...): rules per range, in
  order, stored in the layout map as `cf.<id>` (JSON with the range as row and column ids, so it follows inserts,
  deletes and moves, and shrinks or goes with deleted lines) and therefore synced and encrypted like everything else;
  a file without rules is unchanged. A rule's range is cut to the sheet's current size (a rule never adds rows or
  columns). Conditions: empty, not empty, text contains, starts with, ends with, is exactly,
  number greater than, less than, between, equal to, date before, after, or a custom formula written for the range's
  top left cell (relative references move across the range). Format: text colour, fill, bold, italic,
  strikethrough, or a 2 or 3 colour scale. The first rule that matches a cell formats it. IronCalc evaluates the
  rules once per recalculation (with the values, so results follow edits) and the screen reads the result per
  visible cell as an overlay; the cell's own formats are never changed, and a copy carries them, not the rule's.
  Rules are checked when read (kind, `#rrggbb` colours, 4 KB per rule, 1,000 characters per value, the formula must
  parse) and anything else from another device is ignored. Limits per tab: 100 rules, 200,000 evaluated cells, and a
  work budget of 2,000,000 where a custom formula costs its cells times the cells it reads (whole columns at the tab's
  size, INDIRECT and OFFSET as everything), so `=COUNTIF($A$1:$A$100000,A1)>1` on A1:A100000 is left out. A rule past
  a limit is kept but not shown, and the panel says why ("too many cells", "too expensive"). A rule whose cells were
  deleted (an older app can leave one) is listed as "(no cells)" so it can be deleted, and does not count. Safe mode:
  the page marks a sheet in localStorage while drawing it (rules are evaluated then); if the mark is still there when
  the sheet opens, the last drawing never finished, so rules open paused (`sheetRulesOff`, not stored in the
  document) and the panel offers "Turn rules back on" after a rule is deleted or fixed. xlsx export includes the rules.

### Limits (phase 2)

- Concurrent edits of one cell: last writer wins (no merging of text). An edit in progress is not moved if another
  device inserts rows above it; it lands on the position it was typed at.
- References are rewritten on delete only as described above. A formula edited concurrently with a delete of its
  range end may show `#REF!`. Whole column and row references (`A:A`, `2:2`) are kept as text and are not id based.
- The undo history lives in the page. Deleted tabs, rows and columns are never purged from the document, and the
  update log is never compacted (as in phase 1).
- CSV export marks text that starts with `=`, `+`, `-` or `@` (not plain numbers) with a leading `'`; see Limits (phase 1).
- Functions: whatever IronCalc implements (it covers most common Google Sheets functions; not all, and no
  `QUERY`, `IMPORTRANGE`, `ARRAYFORMULA` and similar). Number formats are the eleven in the toolbar's list besides
  Automatic (number, integer, percent, currency, accounting, scientific, date, time, date time, duration, plain text).
  No charts or data validation; conditional formatting has the conditions above (no data bars or icon sets).
- Sizes: up to 100,000 rows and 702 columns (A to ZZ) per tab. A new tab has 1,000 rows and 26 columns; arrow-down
  at the end, a reference to a farther cell, a paste or an import make it grow.
- Everything is held in memory in the page (all sheets of the account are applied at start, as the tree is).

### xlsx

Import and export use the full `ironcalc` crate (MIT OR Apache-2.0; adds `zip` with the pure Rust deflate backend and
`quick-xml`), behind the cargo feature `xlsx` (on in `scripts/build-web.sh`; `FEATURES="" ./scripts/build-web.sh`
leaves it out). Export writes the whole spreadsheet: every tab with values, formulas, formats, borders, merged cells,
sizes, hidden lines and frozen panes (at most 2,000 distinct cell styles per file; cells past that lose their
formatting in the file, and the page says so). Import adds each sheet of the file as a new tab and keeps formulas,
including references between tabs, formats, borders, merged cells, column widths, row heights, hidden lines, frozen
panes and gridlines. What IronCalc cannot read
or write (charts, pivot tables, macros, styles beyond its own set) is dropped. Tested in Rust (`xlsx_round_trip`) and
in the browser test.

### Scripts (Google Apps Script compatible)

Scripts are bound to a spreadsheet like a container-bound Apps Script project. They live in the sheet's own Loro
document (root map `scripts`, file name to source: at most 20 files of 256 KB, validated on every read) and so sync
encrypted with it. Script edits carry the commit origin `script:` and are excluded from the sheet's undo stack.
xlsx and CSV import and export ignore scripts.

- Engine: Boa (`crates/script`, MIT OR Unlicense), a pure Rust JavaScript engine, without its Temporal and Intl
  features (no ICU data). It is its own wasm (`web/script-pkg`), fetched only when Scripts is opened or run, and runs in
  a dedicated module Web Worker (`web/script-worker.js`). Linear memory is capped at 512 MB (`build.rs`); loops stop
  after 20 million iterations each and calls after 400 levels; the page ends a run after 30 s or on Stop with
  `worker.terminate()`. The engine has no native functions at all: no network, DOM, storage or keys; Date and
  Math.random come from the host (the page passes the time and a seed).
- Reads: the worker gets only a JSON snapshot of every tab's used cells (values and formulas, at most 300,000 cells, the
  same cap as a format command) and the script text.
- Writes: recorded by the API (`crates/script/src/prelude.js`) with an overlay, so reads after writes see them, and
  returned as a list of operations (new tabs, blocks of cell inputs). `SheetDoc::apply_script_ops` validates the list
  again (known tabs, sheet limits, at most 300,000 cells, 50,000 blocks, 20 new tabs) and applies it all or nothing as
  ONE undo step (a Loro undo group). A run that errors or is stopped applies nothing. A script never runs by itself:
  the function list is found by parsing the text (Boa's parser, no evaluation), so opening or editing a script runs
  none of it; Run evaluates the file's top level and then the chosen function, as Apps Script does.
- Log: text lines only, at most 2,000 lines and 256 KB, then "[log truncated]"; an error text is cut to 2,000
  characters. The prelude counts as it logs, but it runs in the script's own realm, where a script can replace what it
  uses (`JSON.stringify`, array methods), so `run()` in Rust enforces the limits again on what the realm hands back.
  What it hands back must be text, and is refused unread if longer than 64 MB of writes plus the longest log.
- Content-Security-Policy: `new Worker(url)` is a Trusted Types sink, so `trusted-types 'none'` had to become
  `trusted-types evolve-script-worker`: one policy, created in `web/scripts.js`, that only accepts the URL of
  `script-worker.js`. Nothing else in the policy changed; the worker needs only the existing `worker-src 'self'` and
  `'wasm-unsafe-eval'`. **A static host (the public site) must send `trusted-types evolve-script-worker` in its
  Content-Security-Policy header** (in place of `trusted-types 'none'`) and serve `script-pkg/` with the wasm as
  `application/wasm`; without it Scripts says it cannot start on this page (the rest of the app is unaffected).
- Not yet: triggers (`onOpen`, `onEdit`), custom functions (`=MYFUNC()`), custom menus (`SpreadsheetApp.getUi()`),
  formatting calls, `Utilities`, and every Google service (they throw "not available in Evolve Grid").

### Size

Measured on the shipped page's wasm (core, tree CRDT, IronCalc, xlsx), all after `wasm-bindgen` and `wasm-opt -Oz`:

| Build | rustc output | wasm-bindgen | wasm-opt -Oz | gzip -9 |
|---|---|---|---|---|
| Phase 1 (drive only, `opt-level = "s"`) | 3.8 MB | 3.2 MB | 2.8 MB | 1.1 MB |
| Phase 2 without xlsx, `s` | 6.26 MB | 5.49 MB | 4.97 MB | 1.91 MB |
| Phase 2 with xlsx, `s` | 7.01 MB | 6.19 MB | 5.60 MB | 2.17 MB |
| **Phase 2 with xlsx, `opt-level = "z"` (shipped, `[profile.wasm]`)** | 6.06 MB | 5.25 MB | 4.67 MB | **1.81 MB** |

The page is loaded once and cached, so size matters less than speed after load; `z` costs some evaluation speed
(10,000 rows still draw in about 30 ms, and a 10,000 row CSV import takes about a second in headless Chrome).
Most of the size is Loro and IronCalc; the sheet code itself is small.

### Spike

`spikes/sheet` (not part of the workspace) first checked that `ironcalc_base` 0.9.1 is MIT OR Apache-2.0, builds for
`wasm32-unknown-unknown` and evaluates a model built from Loro data identically on two devices. Phase 2 replaced its
flat `row,col` map with the id based model above.

## Limits (phase 1)

- Single-user: one account, all devices equal. No sharing with other accounts, no per-folder access.
- **Revoking a device** removes it from the node, so it can no longer sync, but it keeps the drive key it already
  held. Real revocation needs key rotation; not built. Treat a lost device as a reason to move to a new account.
- The passphrase is only trimmed, not Unicode-normalized.
- **Old copies of the keyring still open with the old passphrase.** Changing the passphrase keeps the Secret Key and
  every key. Whoever has an older sealed keyring (a node backup, a copy of the node's disk, or a node that keeps or
  serves an older copy) can open it with the old passphrase and the Secret Key and gets the same keys as today. The
  version only stops the replace route from taking an older or equal copy; nothing stops a node from serving one.
  Devices already signed in keep their keys too, so a change does not lock out a lost device. After the passphrase and
  the Secret Key have both leaked, changing the passphrase is not enough: move to a new account.
- **The node cannot check that a replacement keyring opens.** It checks only the form (see Changing the passphrase).
  Any registered device can store, as the next version, a keyring that opens with no passphrase (well-formed random
  ciphertext) or an older keyring under an older, possibly leaked, passphrase. After that, Emergency Kit sign-in on a
  new device and every later passphrase change fail (or the old passphrase works again), while devices already signed in
  keep working from their own sealed keys. Revoking that device does not undo it, and no repair action exists yet.
- The update log is never compacted and the whole log is pulled at start. Fine for thousands of operations,
  not for years of heavy use. Nothing is cached locally except the sealed keys (and, with "stay signed in" on, sealed
  changes not yet sent when Drive locked).
- Whole files pass through browser memory on download (chunks are encrypted one at a time on upload).
- No garbage collection of blobs, no history UI, no search, no previews. The drive list has one undo: the Undo shown
  right after a move, which moves the item back (spreadsheets have their own undo, above).
- The node is for one person: **registration needs a setup code** (generated on first start into the data folder and
  printed in the log, or set by flag or environment) and a default of **one account**. Quota counts at least one 4 KiB
  block per stored object, there is a cap of 100,000 objects per account and a minimum update size, so tiny objects
  cannot exhaust disk or inodes. Unauthenticated endpoints (registration, pairing) are rate limited per client; each
  request has a timeout and the node limits concurrent requests.
- A signed write is accepted once: a replay of the same request within its 5-minute window is refused, so an observer
  of a plain-http node cannot refill the log. The node remembers the signature's bytes, not its hex text, so the same
  signature resent in other letter case is a replay too. Without HTTPS a network observer still sees sizes and timing (only
  ciphertext). A failed disk write no longer burns a sequence number (the log never has a gap).
- The data folder is private to the node's user on unix: folders are created 0700 and files 0600, and when the node
  starts it tightens anything in it (the folder, `setup-code`, `accounts/`) that other users could open, as data
  from earlier versions is. Each path is opened without following a link and changed through that handle; files
  with a second name (hard links), anything another user owns, and folders it could not make private are left as
  they are and not looked inside. Without it, another local user could copy the sealed keyring, recovery hash and
  all ciphertext.
- CORS is closed: the node answers cross-origin pages only if started with `--origin <site>` (repeatable), for example
  `--origin https://www.evolvetech.dev`. The pages it serves itself work without it.
- **Lost devices.** Revocation removes a device from the node but it keeps the keys it already held, and any device
  holding the keyring and Secret Key can re-register itself through the recovery path. Treat a lost or stolen device
  as compromising the whole account until key rotation exists (not built); the app says so where devices are removed.
- Importing an xlsx reads the zip directory first and refuses more than 100 MB uncompressed or 500 parts; CSV import
  is capped at 2 million cells. CSV export (not the clipboard) prefixes `'` to text that starts with `=`, `+`, `-`,
  `@`, tab or carriage return and is not a plain number, so other spreadsheet programs do not run it as a formula.
- The web build (`scripts/build-web.sh`, with `--locked`) rewrites local paths in the wasm with `--remap-path-prefix`
  (home folder, cargo registry, toolchain, workspace become `/build/...`): panic locations would otherwise publish the
  builder's home folder. `scripts/check-build-paths.sh` fails the build, and `scripts/publish-site.sh`, if a built
  file still contains a local path: `/home/`, `/Users/`, `/root/`, `/opt/`, `/var/`, `/tmp/`, macOS
  `/private/var|tmp|etc/`, Windows `\Users\`, `\.cargo\`, `\.rustup\` or a drive path (`C:\x`, `C:/x`).
  `tests/check-build-paths.sh` checks it catches each kind and passes URLs and remapped paths.
- The pages run under a strict policy (no inline script or style, Trusted Types required with one policy that only
  names the Scripts worker, `connect-src` limited to `'self'`, https and localhost); the node sends the same header
  for the pages it serves.
- "Try it in this browser" mode keeps the same encrypted data in IndexedDB instead of on a node (nothing leaves the
  browser). It has no other device, so no pairing; clearing the site's data deletes it. "Move to a node" uploads the
  account, the encrypted update log in order and every blob to a node, then switches; the browser copy is kept.

## Licences

Every crate that ships in a normal build of the workspace (348 with all features including `xlsx`, resolved for
`wasm32-unknown-unknown` and each platform the MCP server is released for) was checked with
`python3 -I scripts/licenses.py`, which fails on anything outside MIT, Apache-2.0, BSD, ISC, Zlib, CC0, Unlicense,
Unicode-3.0 or BSL-1.0, except the two reviewed exceptions below.

| Crate (used for) | Licence |
|---|---|
| loro (CRDT, movable tree) | MIT |
| imbl, imbl-sized-chunks (pulled in by loro) | **MPL-2.0+, weak copyleft** |
| chacha20poly1305 (XChaCha20-Poly1305) | Apache-2.0 OR MIT |
| blake3 | CC0-1.0 OR Apache-2.0 |
| ed25519-dalek, x25519-dalek | BSD-3-Clause |
| argon2 | MIT OR Apache-2.0 |
| spake2 (pairing, with hkdf, sha2, curve25519-dalek) | MIT OR Apache-2.0 |
| libcrux-ml-kem and libcrux-sha3, -intrinsics, -platform, -secrets, -traits (ML-KEM for pairing v3 and the TLS hybrid; vendored in `vendor/`) | Apache-2.0 |
| getrandom, rand_core, zeroize, hex, base64, serde, serde_json | MIT OR Apache-2.0 |
| wasm-bindgen | MIT OR Apache-2.0 |
| axum, tokio, tower, tower-http (node) | MIT |
| ureq (native client: MCP server, tests) | MIT OR Apache-2.0 |
| rustls (TLS for the native client), rustls-webpki, untrusted, rustls-pki-types | Apache-2.0 OR ISC OR MIT (webpki, untrusted: ISC; pki-types: MIT OR Apache-2.0) |
| ring (X25519, AES-GCM, ChaCha20-Poly1305, signatures inside TLS) | Apache-2.0 AND ISC |
| rustls-native-certs (the system's trust store), with openssl-probe, security-framework, core-foundation, schannel by platform | Apache-2.0 OR ISC OR MIT (the others MIT OR Apache-2.0; schannel: MIT) |
| tempfile (tests) | MIT OR Apache-2.0 |
| web/qr.js (QR code of the authenticator setup; ported from Project Nayuki's QR Code generator library, an older release, by way of Evolve Health; Nayuki's copyright and MIT notice at its top, and added to the site's THIRD-PARTY-LICENSES.txt by scripts/publish-site.sh; recorded in `THIRD_PARTY.json`) | MIT |
| ironcalc, ironcalc_base (spreadsheet formulas, xlsx); their dependencies bitcode, chrono, regex-lite, zip, quick-xml, itertools, thiserror, flate2 | MIT OR Apache-2.0 (zip, quick-xml: MIT) |
| zlib-rs (deflate for zip) | Zlib |
| statrs (statistics functions, via ironcalc_base) | MIT |
| csv (via ironcalc_base) | Unlicense OR MIT |
| ryu (via ironcalc_base) | Apache-2.0 OR BSL-1.0 |

All other crates in the tree are MIT, Apache-2.0, MIT OR Apache-2.0, BSD, Zlib, Unlicense, CC0 or Unicode-3.0 (the
latter for ICU data).

**Open point: imbl is MPL-2.0.** MPL is file-level: using the crate unmodified in an Apache-2.0 project is
allowed, and only changes to imbl's own files would have to be published. It is still not "MIT, Apache or
BSD-like", so it needs the owner's decision (accept, replace the tree CRDT with one written here, or use Automerge
and emulate moves).
