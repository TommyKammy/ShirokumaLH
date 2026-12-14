#!/usr/bin/env bash
# 計画08【本番】: 本番の設定のエッジに、認証とMCPの流れ（test/production.test.ts）を流し、`wrangler tail` で
# 要求ごとのCPU時間を集める（docs/ops/production-08-auth.md）。
#
#   apps/edge/scripts/verify-auth.sh <label>            # 例: first
#
# 環境変数: ~/.config/shirokumalh/edge.env（deploy-auth.sh が作る）。任意: LIVE_REPEAT（既定3）、LIVE_CONCURRENCY（既定8）、
# NO_TAIL=1（tail を使わない。ローカルの予行）、SHIROKUMA_EDGE_ENV（edge.env の代わりのファイル。ローカルの予行）。結果は target/edge-auth/<UTCの時刻>-<label>-{report.json,tail.jsonl,cpu.json}。
# Accessのトークンは cloudflared から取る（表示しない）。秘密の値も表示しない。
set -euo pipefail
root="$(cd "$(dirname "$0")/../../.." && pwd)"
label="${1:?usage: verify-auth.sh <label>}"
[[ "$label" =~ ^[a-z0-9-]+$ ]] || { echo "the label must be [a-z0-9-]" >&2; exit 2; }
env_file="${SHIROKUMA_EDGE_ENV:-$HOME/.config/shirokumalh/edge.env}"
[[ -f "$env_file" ]] || { echo "$env_file is missing: run apps/edge/scripts/deploy-auth.sh first" >&2; exit 1; }
set -a
# shellcheck disable=SC1090
source "$env_file"
set +a
: "${SHIROKUMA_EDGE_URL:?set SHIROKUMA_EDGE_URL in $env_file}"
for k in SETUP_TOKEN SHIROKUMA_ADMIN_EMAIL SHIROKUMA_ADMIN_PASSWORD; do
  [[ -n "${!k:-}" ]] || { echo "$k is not in $env_file (deploy-auth.sh writes it)" >&2; exit 1; }
done

out="$root/target/edge-auth"
mkdir -p "$out"
prefix="$out/$(date -u +%Y%m%dT%H%M%SZ)-$label"

case "$SHIROKUMA_EDGE_URL" in
  http://localhost*|http://127.0.0.1*) export SHIROKUMA_ACCESS_TOKEN="" CF_ACCESS_CLIENT_ID="" CF_ACCESS_CLIENT_SECRET="" ;;
  *)
    if [[ -z "${SHIROKUMA_ACCESS_TOKEN:-}" && -z "${CF_ACCESS_CLIENT_ID:-}" && -z "${CF_ACCESS_CLIENT_SECRET:-}" ]]; then
      SHIROKUMA_ACCESS_TOKEN="$(cloudflared access token -app="$SHIROKUMA_EDGE_URL" 2>/dev/null || true)"
      export SHIROKUMA_ACCESS_TOKEN
      [[ -n "$SHIROKUMA_ACCESS_TOKEN" ]] || echo "warning: no Access token (run: cloudflared access login $SHIROKUMA_EDGE_URL)" >&2
    fi
    ;;
esac

tail_pid=""
cleanup() { [[ -n "$tail_pid" ]] && kill "$tail_pid" 2>/dev/null || true; }
trap cleanup EXIT
cd "$root/apps/edge"
if [[ "${NO_TAIL:-}" != "1" ]]; then
  # 要求ごとの記録（CPU時間・壁時計の時間・結果）。設定は deploy-auth.sh が作った写し（Worker の名前が分かればよい）。
  npx wrangler tail shirokumalh-edge --format json -c wrangler.auth.jsonc >"$prefix-tail.jsonl" 2>"$prefix-tail.err" &
  tail_pid=$!
  sleep 10
fi

status=0
SHIROKUMA_EDGE_PROD=1 LIVE_REPORT="$prefix-report.json" \
  npx vitest run test/production.test.ts --disableConsoleIntercept || status=$?

if [[ -n "$tail_pid" ]]; then
  sleep 10   # tail に最後の要求が届くのを待つ
  kill "$tail_pid" 2>/dev/null || true
  tail_pid=""
  python3 - "$prefix-tail.jsonl" "$prefix-cpu.json" <<'EOF'
import json, re, sys
from urllib.parse import urlparse
src, dst = sys.argv[1], sys.argv[2]
text = open(src).read()
# wrangler tail --format json は、要求ごとのJSONを（整形して）続けて出す。
dec, i, events = json.JSONDecoder(), 0, []
while True:
    m = re.compile(r"\S").search(text, i)
    if not m:
        break
    try:
        obj, i = dec.raw_decode(text, m.start())
    except json.JSONDecodeError:
        i = m.start() + 1
        continue
    events.append(obj)
def route(e):
    req = ((e.get("event") or {}).get("request") or {})
    url = urlparse(req.get("url", ""))
    path = url.path
    if path.startswith("/api/auth/"):
        path = "/api/auth/" + path[len("/api/auth/"):]
    return f"{req.get('method', '?')} {path}"
groups, outcomes, exceptions, missing = {}, {}, [], 0
for e in events:
    outcomes[e.get("outcome", "?")] = outcomes.get(e.get("outcome", "?"), 0) + 1
    for x in e.get("exceptions") or []:
        exceptions.append(f"{route(e)}: {x.get('name')}: {str(x.get('message'))[:200]}")
    cpu = e.get("cpuTime")
    if cpu is None:
        missing += 1
        continue
    g = groups.setdefault(route(e), {"cpu": [], "wall": []})
    g["cpu"].append(cpu)
    if e.get("wallTime") is not None:
        g["wall"].append(e["wallTime"])
def st(xs):
    s = sorted(xs)
    q = lambda p: s[min(len(s) - 1, int(p * len(s)))] if s else None
    return {"n": len(s), "p50": q(0.5), "p95": q(0.95), "max": s[-1] if s else None}
summary = {
    "events": len(events),
    "events_without_cpu_time": missing,
    "outcomes": outcomes,
    "exceptions": exceptions[:50],
    "routes": {k: {"cpu_ms": st(v["cpu"]), "wall_ms": st(v["wall"])} for k, v in sorted(groups.items())},
}
json.dump(summary, open(dst, "w"), indent=2, ensure_ascii=False)
print(f"tail: {len(events)} requests, outcomes {outcomes}, {len(exceptions)} exceptions")
for k, v in summary["routes"].items():
    c = v["cpu_ms"]
    print(f"  {k}: cpu p50={c['p50']} p95={c['p95']} max={c['max']} ms (n={c['n']})")
EOF
fi
echo "results: $prefix-*"
exit "$status"
