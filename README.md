# Evolve Drive

An encrypted drive for sharing files between your own devices, with a spreadsheet app (Evolve Grid) on the same
core. Rust compiled to WebAssembly for the browser, plus a small native storage node. Apache-2.0.

**Status: prototype, not independently audited.** Do not put anything you cannot lose in it yet.

Phase 1 (core, storage node, drive web page) and phase 2 (spreadsheets: a "New spreadsheet" in any folder,
formulas by IronCalc, edits merged between devices) work. See [docs/DESIGN.md](docs/DESIGN.md) for the design,
threat model and limits.

Two ways to use it, and nothing is hosted for you:

- **Start in this browser (no setup)**: the encrypted drive lives in your browser only. Good for trying it. No
  other device can join, and clearing the site's data deletes it. "Move to a node" copies it to a node later.
- **Connect to your node**: you run a small storage node (below) and use it from all your devices. The node only
  ever stores ciphertext.

```
crates/core   keys, sealed keyring, pairing, encryption, chunking, folder-tree CRDT, spreadsheet documents (native + wasm32)
crates/node   storage node: stores ciphertext, checks device signatures (axum)
crates/wasm   wasm-bindgen bindings used by web/
crates/mcp    evolve-drive-mcp: lets an AI assistant use your drive and spreadsheets over MCP (a paired device)
web/          static pages, no framework: app.js (drive), sheet.js (Evolve Grid spreadsheet screen)
```

## Evolve Grid at a glance

Formulas (IronCalc), formats (bold, italic, underline, strikethrough, colours, font size, alignment, wrapping,
borders, merged cells, number formats), freeze, hide, sort, filter, find and replace, CSV and xlsx import and export,
scripts, and edits merged between your devices. Also:

- **Copy and paste with formats** by default, inside Grid and with other spreadsheets and documents (pasted HTML is
  read as text plus a short list of formats, never run). **Paste special** in the Edit and cell menus: values only
  (Ctrl/Cmd+Shift+V), format only, transposed.
- **Drag**: drag the selection's border to move it (Ctrl or Alt/Option to copy); drag the square at its corner to fill
  a series or formulas (double-click it to fill down beside the data); select whole rows or columns and drag their
  header to move them. Formulas that point at moved cells follow them.
- **Conditional formatting** (Format menu): rules per range, in order, for empty, text, number, date or custom
  formula conditions, with text colour, fill, bold, italic, strikethrough or a colour scale.
- **Theme**: System, Light or Dark at the top right, kept per device.

Help > Keyboard shortcuts (Ctrl/Cmd+/) lists every shortcut.

## Run your own node

The node is one small program. It stores ciphertext for one person (one account by default) and, with `--app`,
serves the web app too. Pick one:

**Docker** (the easy way; builds the web app and the node, runs as a non-root user):

```sh
docker compose up -d                        # http://localhost:8787, bound to this computer only
docker compose logs evolve-drive            # the setup code is printed here (also kept in the data volume)
DOMAIN=drive.example.org docker compose --profile https up -d   # public: Caddy adds automatic HTTPS
```

**Cargo** (needs Rust; `./scripts/build-web.sh` also needs `rustup target add wasm32-unknown-unknown` and
`wasm-bindgen-cli` 0.2.130):

```sh
./scripts/build-web.sh                      # builds web/pkg; FEATURES="" leaves out xlsx (about 0.25 MB gzip less)
cargo run --release -p evolve-drive-node -- --app web   # http://127.0.0.1:8787, data in ./node-data
```

Then open the address, choose **Connect to your node**, enter the node's address and its **setup code**, and pick a
passphrase. Save the Emergency Kit: without it and the passphrase nobody can recover the drive.

- **Setup code.** Creating a drive needs it, so strangers cannot use your disk. It is generated on first start,
  printed in the node's log and kept in `<data dir>/setup-code`; or set your own with `--setup-code` or
  `EVD_SETUP_CODE`. A node holds one account by default (`--max-accounts N` to change).
- **Raspberry Pi or a cloud VM.** Any machine with Docker (or Rust) works; a Pi 4 is plenty. The first build
  compiles the web app's WebAssembly and takes a while; build on a bigger machine and copy the image if needed.
  Keep the node on `127.0.0.1` and put HTTPS in front (the `https` profile does it with Caddy; you need a domain
  pointing at the machine and ports 80 and 443 open). `--allow-public` is needed to bind anything but loopback, and
  browsers only allow the page's cryptography on `https://` or `http://localhost`.
- **Using the hosted page with your node.** The page at https://www.evolvetech.dev/play/evolve-drive/ can talk to
  your node if the node allows that site: start it with `--origin https://www.evolvetech.dev` (repeatable; or
  `EVD_ORIGINS` in compose). By default only pages served by the node itself may call it. The node must be `https://`
  (or `http://localhost` on the same computer; browsers block plain http to other machines). Remember that whoever
  serves the page can change its code: to avoid trusting the site, serve the page from your own node.
- **Who is calling (rate limits).** The node limits requests per client address. Behind a reverse proxy on
  the same machine or a private network (the Caddy in the compose file) it takes the address the proxy
  puts last in `X-Forwarded-For`; from any public peer that header is ignored, so nobody can pick their own
  address. With no proxy, Docker's published port hides the real address: every visitor then looks like the
  bridge gateway and shares one limit (20 pairing writes a minute for everyone). So put the node behind
  Caddy (`--profile https`) or another proxy that sets `X-Forwarded-For`, and do not publish port 8787 to
  the internet directly. IPv6 clients are counted by their /64.
- **Setup code.** A code you choose with `--setup-code` or `EVD_SETUP_CODE` needs at least 12 characters and
  cannot be a repeated pattern; the node refuses to start otherwise. The generated one is 80 bits.
- **`--app`.** The node refuses to start if the web app folder contains the data folder or sits inside it,
  because it would then serve the setup code over HTTP.
- **Backups.** Everything is in the data folder (`node-data`, or the `evolve-drive-data` Docker volume): copy it
  while the node is idle, or snapshot it. It is only ciphertext, so the backup needs no extra protection beyond
  your passphrase and Emergency Kit also being safe. Restore by putting it back before starting the node. On Linux
  and macOS the folder is private to the node's user (folders 0700, files 0600); at start the node also tightens
  data that other users could read, so a backup job must run as that user.
- **Limits.** 1 GiB per account (`--quota-mb`), at least 4 KiB charged per stored object, 100,000 objects.
- **Authenticator codes (`--totp`, off by default, still being tested).** With it, a drive can turn on codes from
  a phone app in the web app (Labs on the Devices screen); the node then asks for a code before a new device, or one
  that logged out, can sync. If someone loses the phone and every recovery code, run
  `evolve-drive-node totp off <account> --dir <data dir>` as the node's user (it works while the node runs). See
  docs/DESIGN.md, "Authenticator codes", for what codes do and do not protect.

## Use it with your AI

`evolve-drive-mcp` lets Claude Code, Claude Desktop, Codex or any other MCP client list and read your files and read
and edit your Evolve Grid spreadsheets. Because the drive is end-to-end encrypted it cannot be a hosted service: the
program runs on your computer and joins your drive as one more device, which you approve with a code in the web app.
It needs a drive on a node (a browser-only drive must first be moved to one; see the guide).

```sh
# download the archive for your computer from the latest "mcp-v..." release and check it against SHA256SUMS
# (steps for Linux, macOS and Windows: docs/mcp.md), or build it:
cargo install --git https://github.com/anthony-firn/evolve-drive --profile mcp evolve-drive-mcp
evolve-drive-mcp pair https://your-node.example.org     # prints a code; approve it with "Add a device" in the web app
claude mcp add evolve-drive -- evolve-drive-mcp --read-only          # Claude Code
codex mcp add evolve-drive -- evolve-drive-mcp --read-only           # Codex
```

Start with `--read-only` (no write tools at all) and add `--root /Folder` to confine it to one folder; deleting is off
unless you pass `--allow-delete`. These limits are kept by the program, not by the encryption: its device key can open
the whole drive, so guard `~/.config/evolve-drive-mcp/` like a password file (file modes are set on Linux and macOS only;
on Windows keep the folder inside your own profile), and remember that files and cells can contain text meant to trick
an AI. A node you do not run can withhold or replay old updates (your drive can look rolled back), replaced files stay
on the node as old encrypted data, and revoking a device does not rotate keys. The AI program appears in the web app's **Devices** screen as "AI assistant (computer name)" (the name is kept inside your encrypted drive, never on the node): press **Revoke** there, then **Yes, revoke**, to cut it off from anywhere. Claude Desktop setup, safety notes, unpairing and examples: [docs/mcp.md](docs/mcp.md).

## Tests

```sh
cargo test                       # core unit tests, node + two-device tests over real HTTP on 127.0.0.1
cargo test -p evolve-drive-core --features xlsx              # the same plus the xlsx round trip
cargo build -p evolve-drive-node && node tests/browser.mjs   # headless Chrome, needs web/pkg; SHOTS=docs/shots saves screenshots
                                 # runs under the production Content-Security-Policy and fails on any CSP or Trusted Types error
node tests/clipboard.mjs && node tests/contrast.mjs && node tests/theme.mjs && node tests/formula-contrast.mjs   # page unit tests (no browser)
python3 -I scripts/licenses.py   # checks every shipped crate's licence
```

Build on a small machine with `CARGO_BUILD_JOBS=2`; the first build of `loro` is the slow part.
