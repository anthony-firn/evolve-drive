#!/usr/bin/env python3
"""Lists the licence of every third-party crate that ships in a normal (non-dev) build.
Usage: python3 -I scripts/licenses.py [--all]   (prints a count per licence; --all lists crates)
Fails (exit 1) if any shipped crate has a licence outside the allow-list below."""
import json, subprocess, sys, collections

ALLOW = {"MIT", "Apache-2.0", "BSD-2-Clause", "BSD-3-Clause", "ISC", "CC0-1.0", "Unlicense", "Zlib",
         "Unicode-3.0", "Apache-2.0 WITH LLVM-exception", "BSL-1.0"}

# Reviewed exceptions (weak copyleft, file-level). Documented in docs/DESIGN.md.
EXCEPTIONS = {"imbl": "MPL-2.0+, pulled in by loro-internal", "imbl-sized-chunks": "MPL-2.0+, pulled in by imbl"}

def ok(expr):
    # an OR expression is fine if any alternative is allowed; an AND needs all allowed
    def alt(a):
        return all(p.strip(" ()") in ALLOW for p in a.split(" AND "))
    return any(alt(a) for a in expr.replace("/", " OR ").split(" OR "))

meta = json.loads(subprocess.check_output(
    ["cargo", "metadata", "--format-version", "1", "--locked", "--all-features", "--filter-platform", "wasm32-unknown-unknown"]))
nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
pk = {p["id"]: p for p in meta["packages"]}
members = set(meta["workspace_members"])
seen, stack = set(), list(members)
while stack:
    i = stack.pop()
    if i in seen: continue
    seen.add(i)
    for d in nodes[i]["deps"]:
        if any(k["kind"] in (None, "build") for k in d["dep_kinds"]):
            stack.append(d["pkg"])
rows = sorted((pk[i]["name"], pk[i]["version"], pk[i]["license"] or "UNKNOWN") for i in seen if i not in members)
bad = [r for r in rows if not ok(r[2]) and r[0] not in EXCEPTIONS]
for r in rows:
    if r[0] in EXCEPTIONS: print("exception:", r[0], r[1], r[2], "-", EXCEPTIONS[r[0]])
if "--all" in sys.argv:
    for r in rows: print(*r, sep="\t")
c = collections.Counter(r[2] for r in rows)
for lic, n in c.most_common(): print(f"{n:4d}  {lic}")
print(f"{len(rows)} crates")
if bad:
    print("NOT ALLOWED:", bad); sys.exit(1)
