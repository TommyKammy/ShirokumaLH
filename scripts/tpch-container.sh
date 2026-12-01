#!/usr/bin/env bash
# 計画06c【本番】TPC-H SF10 を Containers の standard-4 で流す（docs/ops/production-06c-tpch.md）。
#
#   set -a; source ~/.config/shirokumalh/warehouse.env; set +a
#   scripts/tpch-container.sh          # 確認だけ（GET /v1/budget と要求・答えの有無。Containerを起動しない）
#   scripts/tpch-container.sh --yes    # standard-4 を起動して流し、止める（費用が発生する）
#
# 前提: deploy-measure.sh --catalog でデプロイ済み。SF10 を Basin に取り込み、要求を書き出し済み（手順書の2.）。
# 必要な環境変数: SHIROKUMA_WAREHOUSE_URL、SHIROKUMA_CONTROL_TOKEN。
# 任意: TPCH_REQUESTS（既定 target/tpch/sf10/requests-basin）、TPCH_DIR（既定 target/tpch/sf10）、
#       TPCH_WAREHOUSE（既定 TPCH）、TPCH_OUT（既定 target/tpch/sf10/container-<時刻>）、
#       ほかに tpch_replay.rs の SHIROKUMA_TPCH_* （クエリ・並行の数）。
# トークンは表示しない。Access のトークンは cloudflared から取る（containers-probe.sh と同じ）。
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"
: "${SHIROKUMA_WAREHOUSE_URL:?set SHIROKUMA_WAREHOUSE_URL}"
: "${SHIROKUMA_CONTROL_TOKEN:?set SHIROKUMA_CONTROL_TOKEN}"
base="${SHIROKUMA_WAREHOUSE_URL%/}"
wh="$(printf '%s' "${TPCH_WAREHOUSE:-TPCH}" | tr '[:lower:]' '[:upper:]')"
requests="${TPCH_REQUESTS:-$root/target/tpch/sf10/requests-basin}"
data="${TPCH_DIR:-$root/target/tpch/sf10}"
out="${TPCH_OUT:-$root/target/tpch/sf10/container-$(date -u +%Y%m%dT%H%M%SZ)}"
yes=0
[[ "${1:-}" == "--yes" ]] && yes=1

access="${SHIROKUMA_ACCESS_TOKEN:-}"
if [[ -z "$access" ]] && command -v cloudflared >/dev/null; then
  access="$(cloudflared access token -app="$base" 2>/dev/null || true)"
fi
call() { # METHOD PATH → 本文。HTTPステータスは $out/last に残す。
  { printf 'Authorization: Bearer %s\n' "$SHIROKUMA_CONTROL_TOKEN"
    [[ -z "$access" ]] || printf 'cf-access-token: %s\n' "$access"; } |
    curl -sS -H @- -X "$1" -o "$out/body" -w '%{http_code} %{time_total}' "$base$2" >"$out/last"
  cat "$out/body"
}
mkdir -p "$out"
chmod 700 "$out"

echo "== preflight"
call GET /v1/budget >/dev/null
[[ "$(cut -d' ' -f1 "$out/last")" == "200" ]] || { echo "NG: GET /v1/budget returned $(cat "$out/last")" >&2; exit 1; }
status="$(call GET "/v1/warehouses/$wh/status")"
python3 -c 'import json,sys; d=json.loads(sys.argv[1]); sys.exit(0 if d.get("catalog") else 1)' "$status" ||
  { echo "NG: the Worker has no catalog (deploy with deploy-measure.sh --catalog)" >&2; exit 1; }
for m in plain protected; do
  n="$(ls "$requests/$m"/q*.json 2>/dev/null | wc -l | tr -d ' ')"
  [[ "$n" == "22" ]] || { echo "NG: $requests/$m has $n requests (expected 22)" >&2; exit 1; }
done
[[ "$(ls "$data"/answers/q*.csv 2>/dev/null | wc -l | tr -d ' ')" == "22" ]] || { echo "NG: no answers in $data/answers" >&2; exit 1; }
echo "ok: catalog configured, 44 requests, 22 answers; results go to $out"
if [[ $yes -eq 0 ]]; then
  echo "dry run: no container was started (pass --yes to run standard-4)"
  exit 0
fi

# 起動の前にテストをビルドしておく。起動の後にビルドが60秒を超えると、要求が届く前にアイドル停止で止まる
# （止まったContainerへの転送は 409 になり、起動し直さない）。
echo "== build the replay test"
cargo test --release -p shirokuma-server --test tpch_replay --no-run

stop() { call POST "/v1/warehouses/$wh/stop" >/dev/null || true; }
trap stop EXIT

stop
echo "== start standard-4"
started_at="$(date -u +%FT%TZ)"
body="$(call POST "/v1/warehouses/$wh/start?size=standard-4")"
echo "$body" | tee "$out/start.json"
[[ "$(cut -d' ' -f1 "$out/last")" == "201" ]] || { echo "NG: start returned $(cat "$out/last")" >&2; exit 1; }
printf 'started_at\t%s\nstart_client\t%s\n' "$started_at" "$(cut -d' ' -f2 "$out/last")" >"$out/summary.tsv"

echo "== replay"
set +e
SHIROKUMA_TPCH_REPLAY="$requests" SHIROKUMA_TPCH_DIR="$data" \
  SHIROKUMA_ENGINE_URL="$base/v1/warehouses/$wh/engine" \
  SHIROKUMA_ACCESS_TOKEN="$access" SHIROKUMA_TPCH_REPORT="$out/replay.tsv" \
  cargo test --release -p shirokuma-server --test tpch_replay -- --nocapture 2>&1 | tee "$out/replay.log"
rc=${PIPESTATUS[0]}
set -e
call GET "/v1/warehouses/$wh/engine/v1/stats" >"$out/stats-after.json" || true
printf 'finished_at\t%s\nreplay_exit\t%s\n' "$(date -u +%FT%TZ)" "$rc" >>"$out/summary.tsv"

echo "== budget after"
stop
trap - EXIT
call GET /v1/budget | tee "$out/budget-after.json"
echo
echo "results: $out"
exit "$rc"
