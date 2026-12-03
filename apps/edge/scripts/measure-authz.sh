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

# Accessのトークン。workers.dev を開け直した直後は、Access がまだ Worker を見つけず空を返す（2026-12-03 の朝の回は、
# 空のトークンですべて302になった）。空でなくなるまで待ち、以後は同じトークンを使う。
case "$SHIROKUMA_EDGE_URL" in
  http://localhost*|http://127.0.0.1*) export SHIROKUMA_ACCESS_TOKEN="" ;;
  *)
    if [[ -z "${SHIROKUMA_ACCESS_TOKEN:-}" ]]; then
      for _ in $(seq 1 30); do
        SHIROKUMA_ACCESS_TOKEN="$(cloudflared access token -app="$SHIROKUMA_EDGE_URL" 2>/dev/null || true)"
        [[ -n "$SHIROKUMA_ACCESS_TOKEN" ]] && break
        sleep 10
      done
      [[ -n "$SHIROKUMA_ACCESS_TOKEN" ]] || { echo "no Access token (run: cloudflared access login $SHIROKUMA_EDGE_URL)" >&2; exit 1; }
      export SHIROKUMA_ACCESS_TOKEN
    fi
    ;;
esac

# デプロイし直した直後は、旧版と新版の要求が混ざる。配置を変えると Account DO も変わるので、片方で開いたセッションが
# もう片方では「Session does not exist」になる（2026-12-03）。「セッション → USE ROLE」が5回続けて通るまで待つ。
ready=0
for _ in $(seq 1 60); do
  code="$(SHIROKUMA_EDGE_URL="$SHIROKUMA_EDGE_URL" python3 - <<'EOF'
import json, os, urllib.request
base, access = os.environ["SHIROKUMA_EDGE_URL"], os.environ.get("SHIROKUMA_ACCESS_TOKEN", "")
def post(path, body, token=None):
    # urllib の既定の User-Agent は Cloudflare に403で止められる（2026-12-04）。
    h = {"content-type": "application/json", "user-agent": "shirokumalh-measure"}
    if access: h["cf-access-token"] = access
    if token: h["authorization"] = f"Bearer {token}"
    req = urllib.request.Request(base + path, data=json.dumps(body).encode(), headers=h, method="POST")
    with urllib.request.urlopen(req, timeout=30) as r:
        return r.status, json.load(r)
try:
    _, s = post("/v1/sessions", {"user": "ADMIN"})
    print(post("/v1/sql", {"sql": "USE ROLE ACCOUNTADMIN"}, s["token"])[0])
except urllib.error.HTTPError as e:
    print(e.code)
except Exception:
    print("000")
EOF
)"
  if [[ "$code" == 200 ]]; then ready=$((ready + 1)); [[ $ready -ge 5 ]] && break; else ready=0; sleep 5; fi
done
[[ $ready -ge 5 ]] || { echo "the edge is not ready (last $code)" >&2; exit 1; }

echo "== $label alone"
"${probe[@]}" --label "$label-alone" --out "$out/$ts-$label-alone.json" >/dev/null
summary "$out/$ts-$label-alone.json"
echo "== $label with ${LOAD:-8} concurrent clients"
"${probe[@]}" --load "${LOAD:-8}" --label "$label-load" --out "$out/$ts-$label-load.json" >/dev/null
summary "$out/$ts-$label-load.json"
echo "results: $out/$ts-$label-*.json"
