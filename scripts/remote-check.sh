#!/bin/sh
# Sync this tree to the Windows PC and run the Windows gates there, in a folder separate from the
# installed host (%USERPROFILE%\Code\sill-windows-viewer). Usage: scripts/remote-check.sh [test|build|both|ver] ["extra cargo args"]
# Env: SILL_REMOTE (required: ssh target of the Windows test PC, e.g. user@my-pc). Exit code is cargo's.
set -e
SILL_REMOTE="${SILL_REMOTE:?set SILL_REMOTE to the ssh target of the Windows test PC}"
MODE="${1:-both}"; EXTRA="${2:-}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TAR="${TMPDIR:-/tmp}/sill-viewer-src.$$.tar.gz"
cd "$ROOT"
COPYFILE_DISABLE=1 tar --exclude=./target --exclude=./.git --exclude=./evidence --exclude=./.coord -czf "$TAR" .
scp -q "$TAR" "$SILL_REMOTE:sill-viewer-source.tar.gz"
scp -q scripts/remote-check.ps1 "$SILL_REMOTE:sill-viewer-check.ps1"
rm -f "$TAR"
set +e
OUT="${TMPDIR:-/tmp}/sill-viewer-check.$$.out"
ssh -o BatchMode=yes "$SILL_REMOTE" "powershell -NoProfile -ExecutionPolicy Bypass -File %USERPROFILE%\\sill-viewer-check.ps1 -Mode $MODE -Extra \"$EXTRA\"" > "$OUT" 2>&1
code=$?
grep -v "post-quantum\|store now, decrypt\|server may need to be upgraded" "$OUT"
if grep -q " FAILED$" "$OUT"; then
  NEW=$(grep -E "^test .* FAILED$" "$OUT" | sed 's/^test //; s/ \.\.\. FAILED//' | sort | comm -23 - "$ROOT/scripts/remote-baseline-failures.txt")
  echo "NOTE: unchanged main already fails $(wc -l < "$ROOT/scripts/remote-baseline-failures.txt" | tr -d ' ') host tests when run over ssh (non-interactive session 0; listed in scripts/remote-baseline-failures.txt). Do not try to fix those. Only NEW failures count:"
  if [ -n "$NEW" ]; then echo "$NEW"; else echo "(none new)"; if [ "$MODE" = test ] || grep -q "BUILD_EXIT=0" "$OUT"; then code=0; fi; fi
fi
rm -f "$OUT"
exit $code
