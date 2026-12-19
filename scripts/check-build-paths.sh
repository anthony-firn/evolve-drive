#!/bin/sh
# Fails if built web files contain a local build path, as panic locations of dependencies and of the standard library
# would without --remap-path-prefix (scripts/build-web.sh sets it). Read only.
# Looked for: unix home and system folders (/home/, /Users/, /root/, /opt/, /var/, /tmp/, macOS /private/var|tmp|etc/)
# anywhere, Windows user and toolchain folders (\Users\, \.cargo\, \.rustup\) anywhere, and Windows drive paths
# (C:\x, C:/x) not preceded by a letter or digit ("http://" and "error:\n" are not paths). "/private/" alone is not
# looked for: crates have src/private/ folders.
# usage: scripts/check-build-paths.sh [file ...]   (default: every file in web/pkg and web/script-pkg)
# tests: tests/check-build-paths.sh
set -eu
self="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")"
cd "$(dirname "$0")/.."
if [ $# -eq 0 ]; then exec find web/pkg web/script-pkg -type f -exec "$self" {} +; fi
drive='(^|[^A-Za-z0-9])[A-Za-z]:(\\|/)[A-Za-z0-9._$ -]'
bad=0
for f in "$@"; do
  if [ ! -f "$f" ]; then echo "check-build-paths: missing $f" >&2; bad=1; continue; fi
  for pat in /home/ /Users/ /root/ /opt/ /var/ /tmp/ /private/var/ /private/tmp/ /private/etc/ '\Users\' '\.cargo\' '\.rustup\' drive; do
    if [ "$pat" = drive ]; then re="$drive"; n=$(LC_ALL=C grep -aoE -- "$re" "$f" | wc -l | tr -d ' ')
    else re="$(printf '%s' "$pat" | sed 's/[.\\]/\\&/g')"; n=$(LC_ALL=C grep -aoF -- "$pat" "$f" | wc -l | tr -d ' '); fi
    if [ "$n" -gt 0 ]; then
      echo "check-build-paths: $f contains $([ "$pat" = drive ] && echo 'a Windows drive path' || echo "\"$pat\"") $n times, for example:" >&2
      LC_ALL=C grep -aoE -- "$re[A-Za-z0-9._\\/-]{0,40}" "$f" | sort | uniq -c | sort -rn | head -3 >&2
      bad=1
    fi
  done
done
[ "$bad" -eq 0 ] && echo "check-build-paths: no local build paths in $# file(s)"
exit "$bad"
