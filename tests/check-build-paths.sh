#!/bin/sh
# Tests scripts/check-build-paths.sh: every tests/build-paths/bad-*.txt (one kind of local path each) must fail it, and
# tests/build-paths/good.txt (URLs, remapped paths, a crate's src/private/ folder, escaped text) must pass. Read only.
set -u
cd "$(dirname "$0")/.."
fails=0
for f in tests/build-paths/bad-*.txt; do
  if scripts/check-build-paths.sh "$f" >/dev/null 2>&1; then echo "not caught: $f" >&2; fails=$((fails + 1)); fi
done
if ! scripts/check-build-paths.sh tests/build-paths/good.txt >/dev/null 2>&1; then
  scripts/check-build-paths.sh tests/build-paths/good.txt >&2; echo "false alarm: tests/build-paths/good.txt" >&2; fails=$((fails + 1))
fi
n=$(ls tests/build-paths/bad-*.txt | wc -l | tr -d ' ')
[ "$fails" -eq 0 ] && echo "check-build-paths tests: ok ($n kinds of local path caught, no false alarm)"
[ "$fails" -eq 0 ]
