#!/bin/bash
# Mounts Video Bucket at /video-bucket/ on v1nay.duckdns.org. Run with: sudo bash install-caddy.sh [Caddyfile]
# Backs up the Caddyfile, validates the result, reloads Caddy, and restores the backup if anything fails.
set -euo pipefail
CF="${1:-/etc/caddy/Caddyfile}"
HERE="$(cd "$(dirname "$0")" && pwd)"
SNIPPET="$HERE/Caddyfile.snippet"

if grep -q '/video-bucket' "$CF"; then echo "already configured in $CF"; exit 0; fi
BAK="$CF.bak-video-bucket-$(date +%Y%m%d%H%M%S)"
cp -p "$CF" "$BAK"
python3 - "$CF" "$SNIPPET" <<'PY'
import re, sys
cf, sn = sys.argv[1], sys.argv[2]
lines = open(cf).read().split("\n")
snippet = [l for l in open(sn).read().split("\n") if not l.startswith("#")]
start = next((i for i, l in enumerate(lines) if re.match(r"^v1nay\.duckdns\.org\s*\{", l)), None)
if start is None:
    sys.exit("v1nay.duckdns.org block not found")
idx = next((i for i in range(start + 1, len(lines)) if re.match(r"^\s*handle\s*\{\s*$", lines[i])), None)
if idx is None:
    sys.exit("catch-all 'handle {' not found in the v1nay.duckdns.org block")
open(cf, "w").write("\n".join(lines[:idx] + snippet + lines[idx:]))
PY
if [ "$CF" = /etc/caddy/Caddyfile ]; then
  if caddy validate --config "$CF" --adapter caddyfile >/dev/null 2>&1 && systemctl reload caddy; then
    echo "done: https://v1nay.duckdns.org/video-bucket/"
  else
    cp -p "$BAK" "$CF"; systemctl reload caddy || true
    echo "failed, restored $BAK" >&2; exit 1
  fi
else
  caddy validate --config "$CF" --adapter caddyfile && echo "validated test copy OK"
fi