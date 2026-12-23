#!/usr/bin/env python3
"""Check vendor/ against Cargo.toml, Cargo.lock and THIRD_PARTY.json.

python3 -I scripts/check_vendor.py              offline: every vendored crate is patched in, named by path in Cargo.lock,
                                                recorded in THIRD_PARTY.json with a permissive licence, and its files are
                                                exactly those in its .cargo-checksum.json, with those SHA-256s
python3 -I scripts/check_vendor.py --registry   also download each .crate from static.crates.io, check its SHA-256 against
                                                the record and the crates.io index, and compare it file by file

Standard library only (Python 3.11+). Also checks that every other package in Cargo.lock comes from crates.io with a
checksum (no git or other sources). The crates are unpacked as cargo vendor does: the .crate unchanged except that a
top-level .gitignore or .gitattributes is left out, plus a .cargo-checksum.json.
"""
import hashlib
import io
import json
import os
import sys
import tarfile
import tomllib
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
VENDOR = ROOT / 'vendor'
CRATES_IO = 'registry+https://github.com/rust-lang/crates.io-index'
LEFT_OUT = {'.gitignore', '.gitattributes'}
PERMISSIVE = {'Apache-2.0', 'MIT', 'BSD-2-Clause', 'BSD-3-Clause', 'ISC'}


def permissive(expr):
    """An OR expression needs one allowed alternative; an AND needs every part allowed."""
    return any(all(p.strip(' ()') in PERMISSIVE for p in alt.split(' AND ')) for alt in expr.replace('/', ' OR ').split(' OR '))


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def index_url(name):
    n = name.lower()
    prefix = {1: '1', 2: '2', 3: f'3/{n[0]}'}.get(len(n), f'{n[:2]}/{n[2:4]}')
    return f'https://index.crates.io/{prefix}/{n}'


def fetch(url):
    request = urllib.request.Request(url, headers={'User-Agent': 'check_vendor.py'})
    with urllib.request.urlopen(request, timeout=60) as response:
        return response.read()


def main():
    registry = '--registry' in sys.argv[1:]
    problems = []
    patches = tomllib.loads((ROOT / 'Cargo.toml').read_text()).get('patch', {}).get('crates-io', {})
    lock = tomllib.loads((ROOT / 'Cargo.lock').read_text())['package']
    items = json.loads((ROOT / 'THIRD_PARTY.json').read_text())['items']
    records = {f'{r["name"]}-{r["version"]}': r for r in items if r['path'].startswith('vendor/')}
    # files kept elsewhere (web/qr.js): the recorded SHA-256 (file_sha256 for a file changed from its artefact), the
    # licence notice in the file when the record names one, and a permissive licence
    for r in items:
        if r['path'].startswith('vendor/'):
            continue
        f = ROOT / r['path']
        if not f.is_file() or sha256(f.read_bytes()) != r.get('file_sha256', r.get('artefact_sha256')):
            problems.append(f'{r["path"]}: missing, or not the SHA-256 THIRD_PARTY.json records')
        elif r.get('notice_in_file') and r['notice_in_file'] not in f.read_text(encoding='utf-8'):
            problems.append(f'{r["path"]}: does not carry its licence notice ({r["notice_in_file"]!r})')
        if not permissive(r.get('licence', '')):
            problems.append(f'{r["path"]}: licence {r.get("licence")!r} is not Apache-2.0, MIT, BSD or ISC')
    vendored = {p.name for p in VENDOR.iterdir() if p.is_dir()}

    patched = {}
    for name, spec in patches.items():
        path = spec.get('path', '') if isinstance(spec, dict) else ''
        if not path.startswith('vendor/') or '/' in path.removeprefix('vendor/'):
            problems.append(f'[patch.crates-io] {name}: not a path into vendor/')
            continue
        patched[path.removeprefix('vendor/')] = name
    problems += [f'vendor/{d}: not in [patch.crates-io]' for d in sorted(vendored - set(patched))]
    problems += [f'[patch.crates-io] {patched[d]}: vendor/{d} is missing' for d in sorted(set(patched) - vendored)]
    problems += [f'vendor/{d}: not in THIRD_PARTY.json' for d in sorted(vendored - set(records))]
    problems += [f'THIRD_PARTY.json {k}: not in vendor/' for k in sorted(set(records) - vendored)]

    by_path = {}
    for p in lock:
        if 'source' not in p:
            by_path.setdefault(p['name'], []).append(p['version'])
        elif p['source'] != CRATES_IO or 'checksum' not in p:
            problems.append(f'Cargo.lock {p["name"]} {p["version"]}: from {p["source"]}, not crates.io with a checksum')

    for key in sorted(vendored & set(records)):
        record, folder = records[key], VENDOR / key
        manifest = tomllib.loads((folder / 'Cargo.toml').read_text())['package']
        name, version = manifest['name'], manifest['version']
        if f'{name}-{version}' != key or patched.get(key) != name:
            problems.append(f'vendor/{key}: holds {name} {version}, or is patched in under another name')
        if version not in by_path.get(name, []):
            problems.append(f'vendor/{key}: Cargo.lock does not build {name} {version} from its path (is the patch applied?)')
        if any(p['name'] == name and p['version'] == version and 'source' in p for p in lock):
            problems.append(f'vendor/{key}: Cargo.lock still takes {name} {version} from crates.io too')
        licence = manifest.get('license', '')
        if not permissive(licence):
            problems.append(f'vendor/{key}: licence {licence!r} is not Apache-2.0, MIT, BSD or ISC')
        if record.get('licence') != licence:
            problems.append(f'vendor/{key}: THIRD_PARTY.json says licence {record.get("licence")!r}, Cargo.toml {licence!r}')
        checksum = json.loads((folder / '.cargo-checksum.json').read_text())
        if checksum['package'] != record.get('artefact_sha256'):
            problems.append(f'vendor/{key}: .cargo-checksum.json and THIRD_PARTY.json name different .crate checksums')
        local = {p.relative_to(folder).as_posix(): p for p in folder.rglob('*') if p.is_file()}
        local.pop('.cargo-checksum.json', None)
        if set(local) != set(checksum['files']):
            problems.append(f'vendor/{key}: files differ from .cargo-checksum.json: '
                            f'extra {sorted(set(local) - set(checksum["files"]))[:5]}, missing {sorted(set(checksum["files"]) - set(local))[:5]}')
        problems += [f'vendor/{key}: {n} changed' for n in sorted(set(local) & set(checksum['files'])) if sha256(local[n].read_bytes()) != checksum['files'][n]]
        if not registry:
            continue
        index = [json.loads(line) for line in fetch(index_url(name)).decode().splitlines() if line.strip()]
        listed = [v for v in index if v['vers'] == version]
        if not listed or listed[0]['cksum'] != record['artefact_sha256'] or listed[0].get('yanked'):
            problems.append(f'vendor/{key}: the crates.io index does not list this checksum (or the version is yanked)')
        data = fetch(record['artefact'])
        if sha256(data) != record['artefact_sha256']:
            problems.append(f'vendor/{key}: {record["artefact"]} does not have the recorded SHA-256')
            continue
        upstream = {}
        with tarfile.open(fileobj=io.BytesIO(data), mode='r:gz') as tar:
            for member in tar.getmembers():
                if member.isfile():
                    upstream[member.name.split('/', 1)[1]] = tar.extractfile(member).read()
        for n in sorted(set(upstream) | set(local)):
            if n not in local and n in LEFT_OUT:
                continue
            if n not in local:
                problems.append(f'vendor/{key}: {n} is in the .crate but not vendored')
            elif n not in upstream:
                problems.append(f'vendor/{key}: {n} is vendored but not in the .crate')
            elif local[n].read_bytes() != upstream[n]:
                problems.append(f'vendor/{key}: {n} differs from the .crate')

    for problem in problems:
        print(f'::error::{problem}' if os.environ.get('GITHUB_ACTIONS') else problem, file=sys.stderr)
    if problems:
        sys.exit(1)
    size = sum(p.stat().st_size for p in VENDOR.rglob('*') if p.is_file())
    print(f'{len(vendored)} vendored crates ({size / 1e6:.1f} MB) and {len(items) - len(records)} vendored file(s) match Cargo.toml, Cargo.lock and THIRD_PARTY.json'
          + (', and their crates.io packages' if registry else ''))


main()
