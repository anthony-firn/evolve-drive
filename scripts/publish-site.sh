#!/usr/bin/env bash
# Copy the web app into an evolvetech.dev checkout: scripts/publish-site.sh <site public dir>
# Writes <dir>/play/evolve-drive/ (index.html, *.js, *.css, formula-help.json, hosts.json, pkg/ runtime files) and BUILD.json.
# hosts.json names the host where Drive has its address to itself (drive.evolvetech.dev): only there may it keep you
# signed in after the tab closes (web/auth.js). The repo's own copy is empty; self-hosters add their host.
# Never deletes: files already in the target that the app no longer has are moved to
# <dir>/../.stale-evolve-drive/<timestamp>/ (outside public/). Afterwards, in the site checkout, run
# tools/build_legal.py (app bar, legal links, status/builds.json) before committing.
set -euo pipefail
[ $# -eq 1 ] && [ -d "$1" ] || { echo "usage: $0 <site public dir>" >&2; exit 2; }
repo="$(cd "$(dirname "$0")/.." && pwd)"
site="$(cd "$1" && pwd)"
dest="$site/play/evolve-drive"
mkdir -p "$dest/pkg" "$dest/script-pkg"

cd "$repo/web"
files=$(find . -maxdepth 1 -type f \( -name index.html -o -name style.css -o -name formula.css -o -name formula-help.json -o -name hosts.json -o -name '*.js' \) \
          ! -name '*.test.js' ! -name '*.spec.js' -printf '%P\n' | sort)
files="$files
$(find pkg script-pkg -type f \( -name '*.wasm' -o -name '*.js' \) ! -name '*.test.js' | sort)"
files="$(printf '%s\n' "$files" | sed '/^$/d')"
[ -f script-pkg/evolve_drive_script_bg.wasm ] || { echo "web/script-pkg is not built (run scripts/build-web.sh)" >&2; exit 1; }
[ -f pkg/evolve_drive_wasm_bg.wasm ] || { echo "web/pkg is not built (run scripts/build-web.sh)" >&2; exit 1; }
"$repo/scripts/check-build-paths.sh" || { echo "the built files contain local paths: rebuild with scripts/build-web.sh" >&2; exit 1; }
# The vendored crates compiled into the wasm (vendor/) must still be the crates.io packages THIRD_PARTY.json names.
python3 -I "$repo/scripts/check_vendor.py" --registry || { echo "vendor/ does not match crates.io: not publishing" >&2; exit 1; }

# Move aside anything published earlier that is no longer part of the app (the site's own licence notice stays).
stale="$site/../.stale-evolve-drive/$(date +%Y%m%d-%H%M%S)"
(cd "$dest" && find . -type f ! -name BUILD.json -printf '%P\n') | while read -r old; do
  printf '%s\n' "$files" | grep -qxF -- "$old" && continue
  [ "$old" = THIRD-PARTY-LICENSES.txt ] && continue # the site's own notice for the two wasm files (this script adds to it, below)
  mkdir -p "$stale/$(dirname "$old")"; mv "$dest/$old" "$stale/$old"; echo "moved aside: $old -> $stale"
done

printf '%s\n' "$files" | while read -r f; do
  mkdir -p "$dest/$(dirname "$f")"; cp "$f" "$dest/$f"
done
printf '["drive.evolvetech.dev"]\n' > "$dest/hosts.json"

# The site's licence notice also carries the notices of third-party code inside the app's own files (THIRD_PARTY.json
# records under web/, such as web/qr.js, which carries the notice at its top too): each added once, nothing removed.
python3 - "$repo/THIRD_PARTY.json" "$dest/THIRD-PARTY-LICENSES.txt" <<'PY'
import json, sys
from pathlib import Path
items = json.loads(Path(sys.argv[1]).read_text())['items']
out = Path(sys.argv[2])
text = out.read_text() if out.exists() else ''
add = [f"\n{r['path']}: {r['name']}, {r['licence']}\n{r['licence_notice']}\n" for r in items
       if r['path'].startswith('web/') and r.get('notice_in_file') and r['notice_in_file'] not in text]
if add:
    out.write_text(text + ''.join(add))
    print(f'added {len(add)} notice(s) to {out}')
PY

# The site copy names its canonical address and has a search description (as Evolve Health's build does);
# the repo's own index.html does not, so self-hosted copies stay unchanged.
python3 - "$dest/index.html" <<'PY'
import sys
from pathlib import Path
page = Path(sys.argv[1]); s = page.read_text()
add = ''
if 'rel="canonical"' not in s:
    add += '<link rel="canonical" href="https://www.evolvetech.dev/play/evolve-drive/">\n'
if 'name="description"' not in s:
    add += '<meta name="description" content="Your own end-to-end encrypted drive and spreadsheets, synced between your devices. Encrypted in your browser; run your own storage node or start in the browser alone.">\n'
page.write_text(s.replace('</head>', add + '</head>', 1) if add else s)
PY

python3 - "$repo" "$dest" "$files" <<'PY'
import hashlib, json, subprocess, sys
from pathlib import Path
repo, dest, files = Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3].split('\n')
def run(*a):
    r = subprocess.run(a, cwd=repo, capture_output=True, text=True)
    return r.stdout.strip() if r.returncode == 0 else None
commit = run('git', 'rev-parse', '--verify', '-q', 'HEAD')
dirty = bool(run('git', 'status', '--porcelain', '--', 'web', 'crates', 'Cargo.toml', 'Cargo.lock')) if commit else True
sha = lambda p: hashlib.sha256((dest / p).read_bytes()).hexdigest()
tree = hashlib.sha256(''.join(f'{f}  {sha(f)}\n' for f in sorted(files)).encode()).hexdigest()
build = {
    'source': 'https://github.com/anthony-firn/evolve-drive.git',
    'commit': commit,
    'modified': dirty,
    'working_tree_sha256': tree,
    'wasm_sha256': sha('pkg/evolve_drive_wasm_bg.wasm'),
    'script_wasm_sha256': sha('script-pkg/evolve_drive_script_bg.wasm'),
    'files_sha256': {f: sha(f) for f in sorted(files)},
}
(dest / 'BUILD.json').write_text(json.dumps(build, indent=2) + '\n')
print(f"wrote {dest/'BUILD.json'} ({len(files)} files)")
PY
