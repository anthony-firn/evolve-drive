#!/bin/sh
# Fails if built web files contain a local build path ("/home/" or "/Users/"), as panic locations of dependencies and
# of the standard library would without --remap-path-prefix (scripts/build-web.sh sets it). Read only.
# usage: scripts/check-build-paths.sh [file ...]   (default: every file in web/pkg and web/script-pkg)
set -eu
self="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")"
cd "$(dirname "$0")/.."
if [ $# -eq 0 ]; then exec find web/pkg web/script-pkg -type f -exec "$self" {} +; fi
bad=0
for f in "$@"; do
  if [ ! -f "$f" ]; then echo "check-build-paths: missing $f" >&2; bad=1; continue; fi
  for pat in /home/ /Users/; do
    n=$(LC_ALL=C grep -aoF -- "$pat" "$f" | wc -l | tr -d ' ')
    if [ "$n" -gt 0 ]; then
      echo "check-build-paths: $f contains \"$pat\" $n times, for example:" >&2
      LC_ALL=C grep -aoE -- "$pat[A-Za-z0-9._-]+/[A-Za-z0-9._-]+" "$f" | sort | uniq -c | sort -rn | head -3 >&2
      bad=1
    fi
  done
done
[ "$bad" -eq 0 ] && echo "check-build-paths: no local build paths in $# file(s)"
exit "$bad"
