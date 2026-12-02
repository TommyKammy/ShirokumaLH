#!/usr/bin/env bash
# 計画07【本番】: 1つの配置・1つの時間帯で、単独と並行負荷の2通りを測る（docs/ops/production-07-edge.md）。
#
#   apps/edge/scripts/measure-authz.sh <label>          # 例: near-morning
#
# 環境変数: SHIROKUMA_EDGE_URL（~/.config/shirokumalh/edge.env）。任意: PAIRS（既定1000）、WARMUP（既定100）、
# LOAD（並行負荷の本数、既定8）。結果は target/edge-authz/<UTCの時刻>-<label>-{alone,load}.json。
# Accessのトークンは authz-probe.mjs が cloudflared から取る（表示しない）。
set -euo pipefail
root="$(cd "$(dirname "$0")/../../.." && pwd)"
label="${1:?usage: measure-authz.sh <label>}"
[[ "$label" =~ ^[a-z0-9-]+$ ]] || { echo "the label must be [a-z0-9-]" >&2; exit 2; }
if [[ -z "${SHIROKUMA_EDGE_URL:-}" && -f "$HOME/.config/shirokumalh/edge.env" ]]; then
  SHIROKUMA_EDGE_URL="$(sed -n 's/^SHIROKUMA_EDGE_URL=//p' "$HOME/.config/shirokumalh/edge.env" | head -1)"
fi
: "${SHIROKUMA_EDGE_URL:?set SHIROKUMA_EDGE_URL}"
out="$root/target/edge-authz"
mkdir -p "$out"
ts="$(date -u +%Y%m%dT%H%M%SZ)"
probe=(node "$root/apps/edge/scripts/authz-probe.mjs" "$SHIROKUMA_EDGE_URL" --pairs "${PAIRS:-1000}" --warmup "${WARMUP:-100}")

summary() {
  python3 - "$1" <<'EOF'
import json, sys
r = json.load(open(sys.argv[1]))
p = r.get("placement") or {}
where = lambda k: (p.get(k) or {}).get("colo")
print(f"  placement: request={p.get('request_colo')} edge={where('edge')} account={where('account')} gate={where('gate')}"
      f"  cold: gate_first={r['cold_ms']['gate_first_probe']}ms second={r['cold_ms']['gate_second_probe']}ms")
for x in r["results"]:
    sv = x.get("server") or {}
    a = sv.get("added_ms") or {}
    c = x["added_ms"]
    print(f"  path {x['path']}: server added p50={a.get('p50')} p95={a.get('p95')} p99={a.get('p99')} ms"
          f" (with p50={(sv.get('with_ms') or {}).get('p50')}, without p50={(sv.get('without_ms') or {}).get('p50')})"
          f" | client added p50={c['p50']} p95={c['p95']} ({x['seconds']}s)")
print(f"  load: {r['load']} ({r['load_stats']['requests']} requests, {r['load_stats']['errors']} errors)")
EOF
}

echo "== $label alone"
"${probe[@]}" --label "$label-alone" --out "$out/$ts-$label-alone.json" >/dev/null
summary "$out/$ts-$label-alone.json"
echo "== $label with ${LOAD:-8} concurrent clients"
"${probe[@]}" --load "${LOAD:-8}" --label "$label-load" --out "$out/$ts-$label-load.json" >/dev/null
summary "$out/$ts-$label-load.json"
echo "results: $out/$ts-$label-*.json"
