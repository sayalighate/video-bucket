#!/bin/bash
# Moves the default route on v1nay.duckdns.org:
#   /          -> server status page (127.0.0.1:8097)
#   /shell/    -> the web terminal that used to be at / (127.0.0.1:8080)
#   /api/*     -> the web terminal API and websocket (it uses absolute /api paths)
# Run with: sudo bash install-shell-route.sh [Caddyfile]
# Backs up the Caddyfile, validates, reloads, checks both pages, and restores the backup on any failure.
set -euo pipefail
CF="${1:-/etc/caddy/Caddyfile}"
REAL=0; [ "$CF" = /etc/caddy/Caddyfile ] && REAL=1

if grep -q 'handle_path /shell/\*' "$CF"; then echo "already configured in $CF"; exit 0; fi
if [ "$REAL" = 1 ] && ! curl -sf -m 3 http://127.0.0.1:8097/healthz >/dev/null; then
  echo "server-status is not answering on 127.0.0.1:8097. Start it first:  systemctl --user start server-status" >&2
  exit 1
fi

BAK="$CF.bak-shell-route-$(date +%Y%m%d%H%M%S)"
cp -p "$CF" "$BAK"
python3 - "$CF" <<'PY'
import re, sys
cf = sys.argv[1]
lines = open(cf).read().split("\n")
start = next((i for i, l in enumerate(lines) if re.match(r"^v1nay\.duckdns\.org\s*\{", l)), None)
if start is None:
    sys.exit("v1nay.duckdns.org block not found")
idx = next((i for i in range(start + 1, len(lines)) if re.match(r"^\s*handle\s*\{\s*$", lines[i])), None)
if idx is None:
    sys.exit("catch-all 'handle {' not found in the v1nay.duckdns.org block")
depth, end = 0, None
for j in range(idx, len(lines)):
    depth += lines[j].count("{") - lines[j].count("}")
    if depth == 0:
        end = j
        break
if end is None:
    sys.exit("could not find the end of the catch-all block")
swapped = 0
for j in range(idx, end + 1):
    if "127.0.0.1:8080" in lines[j]:
        lines[j] = lines[j].replace("127.0.0.1:8080", "127.0.0.1:8097")
        swapped += 1
if swapped != 1:
    sys.exit("expected exactly one 127.0.0.1:8080 upstream in the catch-all block, found %d" % swapped)
new = """\t# Web terminal moved from / to /shell. Its API and websocket use absolute /api paths.
\thandle /shell {
\t\tredir * /shell/ permanent
\t}
\thandle_path /shell/* {
\t\treverse_proxy 127.0.0.1:8080
\t}
\thandle /api/* {
\t\treverse_proxy 127.0.0.1:8080
\t}
""".split("\n")
open(cf, "w").write("\n".join(lines[:idx] + new + lines[idx:]))
PY

if [ "$REAL" = 0 ]; then
  caddy validate --config "$CF" --adapter caddyfile >/dev/null 2>&1 && echo "validated test copy OK"
  exit 0
fi

rollback() { cp -p "$BAK" "$CF"; systemctl reload caddy || true; echo "$1; restored $BAK" >&2; exit 1; }
caddy validate --config "$CF" --adapter caddyfile >/dev/null 2>&1 || rollback "validation failed"
systemctl reload caddy || rollback "reload failed"
sleep 1
R="--resolve v1nay.duckdns.org:443:127.0.0.1"
curl -sf -m 8 $R https://v1nay.duckdns.org/healthz >/dev/null || rollback "status page not reachable through Caddy"
curl -sf -m 8 $R https://v1nay.duckdns.org/shell/ >/dev/null || rollback "/shell/ not reachable through Caddy"
echo "done: https://v1nay.duckdns.org/ (status) and https://v1nay.duckdns.org/shell/ (terminal)"