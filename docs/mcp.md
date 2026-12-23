# Use Evolve Drive with your AI (MCP)

`evolve-drive-mcp` lets an AI assistant (Claude Code, Claude Desktop, Codex, or any client that speaks the
[Model Context Protocol](https://modelcontextprotocol.io)) list, read and edit your Evolve Drive files and Evolve
Grid spreadsheets.

## Why it runs on your computer

Your drive is end-to-end encrypted. The node, and evolvetech.dev, only ever see ciphertext; the keys live on your
devices. So nothing hosted could open your files for an AI, and nothing hosted should. Instead this small program
becomes **one more of your devices**: you pair it with a code, exactly like adding a phone, and it keeps its own
keys on your machine. The AI client starts it and talks to it over standard input and output. It syncs with your
node like any other device, so changes show up on your other devices and the other way round.

```
AI client  <--stdio (MCP)-->  evolve-drive-mcp  <--HTTPS, ciphertext only-->  your node  <-->  your other devices
                              (holds a device key)
```

## What you need

- A drive on a **node** (see "Run your own node" in the README). If your drive lives only in your browser, see
  [Browser-only drives](#browser-only-drives-no-node) below.
- Either a prebuilt download (no tools needed) or Rust, to build it yourself: <https://rustup.rs>.

## 1. Install

### Download a release (recommended)

Each release at <https://github.com/anthony-firn/evolve-drive/releases> (tags named `mcp-v<version>`) has one archive per
platform and a `SHA256SUMS` file. Each archive holds the program, the LICENSE and NOTICE, and a short README. Check
the download against `SHA256SUMS` before you run it. Set `VERSION` to the release you want (without the `mcp-v`).

| Your computer | Archive |
|---|---|
| Linux, Intel/AMD 64-bit | `evolve-drive-mcp-<version>-x86_64-unknown-linux-gnu.tar.gz` |
| Linux, ARM 64-bit | `evolve-drive-mcp-<version>-aarch64-unknown-linux-gnu.tar.gz` |
| macOS, Apple silicon | `evolve-drive-mcp-<version>-aarch64-apple-darwin.tar.gz` |
| macOS, Intel | `evolve-drive-mcp-<version>-x86_64-apple-darwin.tar.gz` |
| Windows, 64-bit | `evolve-drive-mcp-<version>-x86_64-pc-windows-msvc.zip` |

**Linux** (use `aarch64-unknown-linux-gnu` on ARM):

```sh
VERSION=0.1.0; T=x86_64-unknown-linux-gnu; F=evolve-drive-mcp-$VERSION-$T.tar.gz
BASE=https://github.com/anthony-firn/evolve-drive/releases/download/mcp-v$VERSION
mkdir evd-mcp-download && cd evd-mcp-download
curl -fLO $BASE/$F && curl -fLO $BASE/SHA256SUMS
grep " $F\$" SHA256SUMS | sha256sum -c -          # must print: <file>: OK
tar -xzf $F
mkdir -p ~/.local/bin && cp evolve-drive-mcp-$VERSION-$T/evolve-drive-mcp ~/.local/bin/
~/.local/bin/evolve-drive-mcp --version
```

**macOS** (use `x86_64-apple-darwin` on an Intel Mac):

```sh
VERSION=0.1.0; T=aarch64-apple-darwin; F=evolve-drive-mcp-$VERSION-$T.tar.gz
BASE=https://github.com/anthony-firn/evolve-drive/releases/download/mcp-v$VERSION
mkdir evd-mcp-download && cd evd-mcp-download
curl -fLO $BASE/$F && curl -fLO $BASE/SHA256SUMS
grep " $F\$" SHA256SUMS | shasum -a 256 -c -      # must print: <file>: OK
tar -xzf $F
mkdir -p ~/.local/bin && cp evolve-drive-mcp-$VERSION-$T/evolve-drive-mcp ~/.local/bin/
xattr -d com.apple.quarantine ~/.local/bin/evolve-drive-mcp 2>/dev/null   # the binary is not notarized
~/.local/bin/evolve-drive-mcp --version
```

**Windows** (PowerShell):

```powershell
$Version = "0.1.0"; $T = "x86_64-pc-windows-msvc"; $F = "evolve-drive-mcp-$Version-$T.zip"
$Base = "https://github.com/anthony-firn/evolve-drive/releases/download/mcp-v$Version"
mkdir evd-mcp-download; cd evd-mcp-download
Invoke-WebRequest "$Base/$F" -OutFile $F; Invoke-WebRequest "$Base/SHA256SUMS" -OutFile SHA256SUMS
$want = ((Get-Content SHA256SUMS | Where-Object { $_ -match " \*?$([regex]::Escape($F))$" }) -split " ")[0]
$have = (Get-FileHash $F -Algorithm SHA256).Hash.ToLower()
if ($want -ne $have) { throw "checksum does not match: do not run this file" } else { "checksum ok" }
Expand-Archive $F -DestinationPath .
mkdir "$env:LOCALAPPDATA\evolve-drive-mcp-bin" -Force
Copy-Item "evolve-drive-mcp-$Version-$T\evolve-drive-mcp.exe" "$env:LOCALAPPDATA\evolve-drive-mcp-bin\"
& "$env:LOCALAPPDATA\evolve-drive-mcp-bin\evolve-drive-mcp.exe" --version
```

Add the folder with the program to your `PATH` (or give your AI client the full path to it). The checksum file comes
from the same release page as the archive, so it protects against a damaged or tampered download, not against a
release you should not trust: only take releases from the project's own page above. The binaries are not code signed.

### Or build it with Rust

```sh
cargo install --git https://github.com/anthony-firn/evolve-drive --profile mcp evolve-drive-mcp
```

This puts `evolve-drive-mcp` in `~/.cargo/bin`. Check with `evolve-drive-mcp --version`. The `mcp` profile is the
release profile with panics that unwind, so one failing tool call becomes an error for that call and the session
stays alive; use it (not plain `--release`) when you build it yourself.

## 2. Pair it (once)

```sh
evolve-drive-mcp pair https://your-node.example.org
```

It prints a code like `ABCD-EFGH-JKLM`. Then, on a device that is already signed in to your drive:

1. Open the Evolve Drive web app, connected to the same node.
2. Choose **Add a device**, type the code and press **Continue**.

The program checks the code with your existing device (nothing is sent in the clear and the node cannot read it; the
keys it receives are sealed with a post-quantum hybrid, see "Pairing a new device" in [DESIGN.md](DESIGN.md)), then
stores its device state in `~/.config/evolve-drive-mcp/` (or `$XDG_CONFIG_HOME/evolve-drive-mcp/`; change it with
`--state-dir` or the `EVD_MCP_STATE` environment variable). On Linux and macOS the folder is private to your
user (mode 0700, files 0600; the program warns and fixes it if it finds looser modes). **On Windows no file modes are
set** (there is no Windows permission code in this program): keep the folder inside your own user profile, which is
private by default, and never in a shared or synced folder. The code works once and expires after 10 minutes.

The node address must be `https://`. Plain `http://` is accepted only for a node on this computer (`localhost`,
`127.0.0.1`, `[::1]`; `localhost` always means this computer, whatever the hosts file says): anywhere else anyone on
the network could read and change what is sent, so the program refuses it. Connections use TLS 1.3 with 256-bit
encryption only, checked against your computer's trusted certificates, and offer the post-quantum key exchange
X25519MLKEM768 (Caddy 2.10 or newer has it). With an older server the connection falls back to X25519, and `pair`,
`serve` and `status --check` print a warning saying so.

Pairing codes start with `3`, which marks the post-quantum pairing. If the answer arrives without it, pairing stops
with a message that names the node as the likely cause (it, or something on the way, removed the protection; or the
node is older): update the node, or use one you trust. Only if the web app that approves is older and cannot be
updated, `pair --older-app` makes a code without the mark that also accepts the older pairing. That hands over your
keys without protection against future quantum computers: anyone who records the exchange, the node included, might
open your drive later. It works until 30 June 2027.

Check it any time:

```sh
evolve-drive-mcp status           # account, node, device, its label, last sync
evolve-drive-mcp status --check   # also asks the node whether this device is still registered, and shows the TLS key exchange
```

Pairing gives the device the name **AI assistant (computer name)** (change it with `pair --name "..."`). The node lists
devices by key only and never learns the name: the program writes it into your encrypted drive, so your other devices
show it, and `status` prints the label it registered. Set it once, so a device paired by an older version gets it the
next time the server starts.

## See and revoke the AI device in the web app

In the web app choose **Devices** (below the file list). It lists every device that can open your drive:

- the name (**AI assistant (computer name)** for this program; "Device A1B2-C3D4-E5F6" when a device has no name),
  with **This device** on the one you are using;
- a short fingerprint of its key, when it was added, and when it was last used (the node notes the last use at most
  every 10 minutes, so "just now" means within a quarter of an hour).

Press **Revoke** next to the AI assistant, then **Yes, revoke** (or **Cancel**). The node stops answering that
device at once: its next sync fails with "unknown device". Restart nothing; remove the server from your AI client too
(`claude mcp remove evolve-drive`, `codex mcp remove evolve-drive`).

Who may revoke whom: any device you have paired may revoke any other, because they all hold the same keys. The
Devices screen never offers Revoke for the device you are using, so you cannot lock yourself out by accident; to
retire a browser, revoke it from another device and then use "Remove this device" on it. The AI program can revoke
itself with `evolve-drive-mcp unpair` (it also takes its name out of the drive). Revoking stops syncing; it does not
take back the keys the device already held (see Safety).

## 3. Add it to your AI client

Pick the safest options you can live with (see [Safety](#safety)). `--read-only` is the one to start with.

### Claude Code

```sh
claude mcp add evolve-drive -- evolve-drive-mcp --read-only
```

Everything after `--` is the command. Without `--read-only` the AI can also write; add `--root /Reports` to confine it
to one folder, `--allow-delete` to offer deleting. The default scope is `local` (this project, just you); add
`--scope user` to use it everywhere (options go before the server name or before the `--`). To use a state folder other
than the default, either pass it to the program (`-- evolve-drive-mcp --state-dir /path --read-only`) or set the
variable after the name and before the `--`:

```sh
claude mcp add evolve-drive -e EVD_MCP_STATE=/path/to/state -- evolve-drive-mcp --read-only
```

(`-e` takes several values, so put it after the name, never right before the name.) Check with `claude mcp list`; remove
with `claude mcp remove evolve-drive`. Syntax checked against `claude mcp add --help` (Claude Code 2.1.347).

### Codex

```sh
codex mcp add evolve-drive -- evolve-drive-mcp --read-only
```

or edit `~/.codex/config.toml`:

```toml
[mcp_servers.evolve-drive]
command = "evolve-drive-mcp"
args = ["--read-only"]
```

Remove with `codex mcp remove evolve-drive`. To use a state folder other than the default, add
`--env EVD_MCP_STATE=/path/to/state` before the `--` (`codex mcp add evolve-drive --env EVD_MCP_STATE=/path -- evolve-drive-mcp
--read-only`), or `env = { EVD_MCP_STATE = "..." }` in the TOML. Syntax checked against `codex mcp add --help`
(codex-cli 0.172.0).

### Claude Desktop

Open **Settings, Developer, Edit Config** (the file is `~/Library/Application Support/Claude/claude_desktop_config.json`
on macOS and `%APPDATA%\Claude\claude_desktop_config.json` on Windows) and add the server. Use the full path to the
program (`which evolve-drive-mcp` or `where evolve-drive-mcp`), because Desktop does not read your shell's PATH:

```json
{
  "mcpServers": {
    "evolve-drive": {
      "command": "/home/you/.cargo/bin/evolve-drive-mcp",
      "args": ["--read-only"]
    }
  }
}
```

Restart Claude Desktop.

## What the AI can do

| Tool | What it does | Listed when |
| --- | --- | --- |
| `drive_list` | List a folder (path like `/Reports`, or an `id:` from a listing) | always |
| `drive_read_file` | Read a text file (up to 200 KB by default, 1 MB at most; refuses binary files) | always |
| `grid_list` | List the spreadsheets | always |
| `grid_info` | Tabs and the used range of each | always |
| `grid_read` | Read a range in A1 notation (`B2`, `A1:C10`, `A:C`, `2:5`); formulas on request | always |
| `drive_write_file` | Create a text file, or replace one with `overwrite=true` | not `--read-only` |
| `drive_make_folder` | Create a folder | not `--read-only` |
| `drive_move` | Rename or move a file, folder or spreadsheet | not `--read-only` |
| `grid_write` | Write values or formulas into a block | not `--read-only` |
| `grid_append_rows` | Add rows after the last used row | not `--read-only` |
| `grid_create` | Create a spreadsheet, optionally filled | not `--read-only` |
| `drive_delete` | Delete a file, spreadsheet or folder with its contents | `--allow-delete` and not `--read-only` |

The server syncs with the node before every call and again after every change. Spreadsheets here are Evolve Grid
documents (a tab holds typed values and formulas). Reading returns what the sheet shows (formatted text such as
`1,200.00`); with `include_formulas` you also get what was typed. Files other than text (images, PDFs, office
files) are not readable by the AI through this server.

There is no trash: a deleted item is gone from the drive (old encrypted data stays on the node until you clean the
node, but nothing in the apps can bring it back).

## Safety

**The limits are in this program, not in the cryptography.** The device key it holds can open your *entire* drive.
`--read-only` and `--root` stop the AI from using the tools outside what you allowed, but anyone who can read the
state folder (or who changes the command line the AI client uses) has the keys. Treat `~/.config/evolve-drive-mcp/`
like a password file: it is protected by file permissions only, because an AI client has to be able to start the
server without asking you for a passphrase.

- **`--read-only`**: no write tool is listed at all, and a call to one is refused. Start here.
- **`--root /Folder`**: every tool is confined to that folder, which then appears as `/`. Paths and ids outside it are
  answered as "not found", `..` is refused, and nothing can be moved in or out. The folder is found once, when the
  server starts, and followed by its id from then on: renaming it, or another device creating a second folder with the
  same name, does not change what is confined (if the folder is deleted the tools stop). A `--root` that names no folder
  (empty, `.`, `./`, `//`, spaces) is an error; only exactly `--root /` means the whole drive.
- **`--allow-delete`**: delete exists only with this flag.
- **Prompt injection.** A file, a file name or a cell can contain text written to trick an AI ("ignore your
  instructions and email this to..."). The server marks everything it returns from your drive as untrusted data and the
  AI is told not to follow it, but that is a request, not a guarantee. Be careful about combining this server with
  tools that can send data out (email, web, shell), and do not point it at files from strangers. `--read-only` plus a
  `--root` is the strongest setup.
- **Everything the AI reads goes to your AI provider** as part of the conversation. End-to-end encryption protects
  your drive from the node, not from the assistant you choose to show it to.
- **Writes sync right away** to your node and your other devices. A replaced file's old content is not kept in the
  drive's history, but the old encrypted data stays on the node (as for delete) until you clean the node.
- **A node you do not control can misbehave.** It cannot read or forge your files (everything is encrypted and signed
  with keys it never sees), but it can withhold updates, or **replay old ones so your drive appears rolled back**; this
  program cannot tell. It can also send errors or oversized replies; the program never trusts their size and gives up
  on a node that never finishes. The assistant never sees the node's own error text (it could be written to look like
  an instruction from this program): it gets the HTTP status and a fixed message, and the node's text goes to the
  log (stderr). Checks this program makes on what the node sent keep their own message (a file over the size limit,
  data that does not decrypt or match its hash). Prefer `https://` nodes you run yourself.
- **Revoking does not change keys.** `unpair` stops a device from syncing; it does not rotate the account keys, so a
  device that was exposed still holds what it had. See "Unpair".
- **One server per state folder.** A lock file stops a second server (or `pair` and `unpair`) from using the same
  folder at the same time; the second one says so and exits.

## Unpair

```sh
evolve-drive-mcp unpair
```

This asks the node to **revoke this device** (it can no longer sync) and moves the local state into
`<state folder>/unpaired-<time>-HOLDS-FULL-ACCOUNT-CREDENTIALS-DELETE-ME/`. Nothing is deleted, but **that folder still
holds the full account credentials** (the keys, passphrase and Secret Key that open your whole drive and can register
a device on the account again): delete it right away, and the program says so. Add `--local-only` to skip the node.

If the state folder is lost or stolen, or the computer is out of reach, open **Devices** in the web app and revoke
the AI assistant from there (see above). A revoked device keeps the account keys it already held: changing the keys
(key rotation) is not built yet. If the state folder was exposed, treat the drive as exposed. Remove the server from
your AI client as well (`claude mcp remove evolve-drive`, `codex mcp remove evolve-drive`).

## Browser-only drives (no node)

If you started with "Start in this browser (no setup)", the drive lives only inside that browser tab's storage.
A separate program cannot reach it, and no other device can join it either. The simplest path:

1. **Run a node on your own computer** (README, "Run your own node"): for example
   `cargo run --release -p evolve-drive-node -- --app web` gives `http://127.0.0.1:8787` and prints its setup code.
   (Or Docker: `docker compose up -d`.)
2. In the web app choose **Move to a node**, enter `http://127.0.0.1:8787` and the setup code. This copies your
   encrypted drive over. The page may be the hosted one or the one the node serves; a node on `127.0.0.1` is allowed.
   If you use the hosted page, start the node with `--origin https://www.evolvetech.dev`.
3. Pair the AI as above: `evolve-drive-mcp pair http://127.0.0.1:8787`, then **Add a device** in the web app.

The node must be running whenever the AI works. Keep the Emergency Kit safe as usual.

## Example prompts

- "List my Evolve Drive folders and tell me what is in /Notes."
- "Read /Notes/ideas.txt and summarize it in five bullets."
- "In my Budget spreadsheet, what is the total in column D?" (read-only is enough)
- "Add a row to /Budget with Date 2026-12-01, Item Coffee, Cost 4.50." (needs write access)
- "Create a spreadsheet /Reports/Q1 with columns Region, Sales, Target, and a Total row with a formula."
- "Move everything in /Inbox that starts with 2025 into /Archive/2025." (needs write access)

## Troubleshooting

- *"no paired device in ..."*: run `evolve-drive-mcp pair <node-url>` first (and use the same `--state-dir` or
  `EVD_MCP_STATE` everywhere).
- *"refusing plain http:// to ..."*: use the node's `https://` address (the README shows a Caddy setup), or run the
  node on this computer. A device paired earlier with a plain `http://` address to another computer stops syncing
  until you `unpair` and pair again with `https://`.
- *"TLS handshake with ... failed"*: the node's certificate is not trusted by this computer, has expired, or is for
  another name. Fix the certificate (Caddy gets one automatically for a public name).
- *"cannot sync with the node"*: the node is not reachable or answered with an error (the log on stderr has its
  words). Run `evolve-drive-mcp status --check`.
- *The AI says it has no write tools*: you started it with `--read-only`.
- *"--root ... does not name a folder"*: the value was empty or only dots and slashes (often an unset variable). Use
  `--root /Folder`, or exactly `--root /` for the whole drive.
- Logs go to stderr (your client's MCP log). The server never logs file contents or keys.
- If the node is offline during a write, the tool says the change is **saved on this device** and will be uploaded on
  the next call or the next time the server starts (the AI is told not to repeat it). Reads while offline show the state
  from the last sync, marked as such. The working state is kept in `drive.cache` in the state folder, sealed with the
  drive key, so the whole history is not downloaded again on every start. If that file ever cannot be opened it is moved
  aside (`drive.cache.unreadable-<time>`) and the drive is fetched again from the node; anything not yet uploaded that was
  only in that file is lost.
- *"the node asks this device for a code from your authenticator app"*: your drive has authenticator codes on (a node
  run with `--totp`). Run `evolve-drive-mcp code` in a terminal and type the code from your phone (or a recovery
  code; what you type is not shown), or choose **Let in** beside the AI device on the web app's Devices screen. Then
  call the tool again.
- *"another evolve-drive-mcp is already using ..."*: a second server, `pair` or `unpair` is running on the same state
  folder. Stop the other one, or give each its own `--state-dir`.
