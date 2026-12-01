#!/usr/bin/env bash
# 計画06b【本番】Containersの起動と待機の測定。デプロイ済みの apps/warehouse に要求を送る。
#
#   set -a; source ~/.config/shirokumalh/warehouse.env; set +a
#   scripts/containers-probe.sh          # 確認だけ（GET /v1/budget。Containerを起動しない）
#   scripts/containers-probe.sh --yes    # 起動して測る（lite だけ。費用が発生する）
#
# 必要な環境変数: SHIROKUMA_WAREHOUSE_URL（https://…workers.dev）、SHIROKUMA_CONTROL_TOKEN。
# workers.dev が Cloudflare Access で守られている場合は、先に `cloudflared access login <URL>` でログインしておく。
# トークン（SHIROKUMA_ACCESS_TOKEN、なければ cloudflared access token）を cf-access-token ヘッダーで送る。
# 任意: PROBE_ROUNDS（既定3）、PROBE_WAREHOUSE（既定 PROBE）、PROBE_IDLE_LIMIT（アイドル停止を待つ上限の秒、既定180）。
# トークンは表示しない（curl には標準入力のヘッダーとして渡す）。結果はTSVで標準出力に出す。
#
# 測るもの（docs/ops/production-06b-containers.md）:
#   cold      止まった状態からの起動（許可 → 起動 → /healthz が返るまで）。1回目はその拠点へのイメージの取得を含みうる
#   warm      動いているContainerへの要求（/engine/healthz）の往復
#   snapshot  動いているContainerのスナップショットの作成
#   restore   スナップショットからの起動（ファイルシステムだけが戻り、エンジンはもう一度起動する）
#   idle      要求を止めてから、アイドル停止（60秒）で止まるまで
set -euo pipefail
: "${SHIROKUMA_WAREHOUSE_URL:?set SHIROKUMA_WAREHOUSE_URL}"
: "${SHIROKUMA_CONTROL_TOKEN:?set SHIROKUMA_CONTROL_TOKEN}"
base="${SHIROKUMA_WAREHOUSE_URL%/}"
# Workerは名前を大文字にしてから使う（台帳にも大文字で残る）。台帳と比べるので、こちらでもそろえる。
access="${SHIROKUMA_ACCESS_TOKEN:-}"
if [[ -z "$access" ]] && command -v cloudflared >/dev/null; then
  access="$(cloudflared access token -app="$base" 2>/dev/null || true)"
fi
headers() {
  printf 'Authorization: Bearer %s\n' "$SHIROKUMA_CONTROL_TOKEN"
  [[ -z "$access" ]] || printf 'cf-access-token: %s\n' "$access"
}
wh="$(printf '%s' "${PROBE_WAREHOUSE:-PROBE}" | tr '[:lower:]' '[:upper:]')"
rounds="${PROBE_ROUNDS:-3}"
idle_limit="${PROBE_IDLE_LIMIT:-180}"
yes=0
[[ "${1:-}" == "--yes" ]] && yes=1

# call METHOD PATH → 本文を標準出力に出し、"HTTPステータス 秒" をファイルに残す（$(...) の中で呼ぶので変数には残らない）。
# 読むのは call の直後に stat を呼んでから。
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
call() {
  local out
  out="$(headers |
    curl -sS -H @- -X "$1" -w '\n%{http_code} %{time_total}' "$base$2")"
  printf '%s' "${out##*$'\n'}" >"$tmp/last"
  printf '%s' "${out%$'\n'*}"
}
last=""
stat() { last="$(cat "$tmp/last")"; }
field() { python3 -c 'import json,sys; v=json.loads(sys.argv[1]);
for k in sys.argv[2].split("."): v=(v or {}).get(k)
print("" if v is None else v)' "$1" "$2"; }
row() { printf '%s\t%s\t%s\t%s\t%s\n' "$@"; }

echo "== preflight"
budget="$(call GET /v1/budget)"
stat
echo "$budget"
[[ "${last%% *}" == "200" ]] || { echo "NG: GET /v1/budget returned ${last%% *}" >&2; exit 1; }
if [[ $yes -eq 0 ]]; then
  echo "dry run: no container was started (pass --yes to measure)"
  exit 0
fi

stop() { call POST "/v1/warehouses/$wh/stop" >/dev/null; }
trap 'stop; rm -rf "$tmp"' EXIT

row kind round http client_s server_ms
stop
for ((r = 1; r <= rounds; r++)); do
  body="$(call POST "/v1/warehouses/$wh/start?size=lite")"
  stat
  row cold "$r" "${last%% *}" "${last##* }" "$(field "$body" elapsedMs)"
  [[ "${last%% *}" == "201" ]] || { echo "$body" >&2; exit 1; }
  for i in 1 2 3 4 5; do
    call GET "/v1/warehouses/$wh/engine/healthz" >/dev/null
    stat
    row warm "$r.$i" "${last%% *}" "${last##* }" ""
  done
  body="$(call POST "/v1/warehouses/$wh/snapshot")"
  stat
  row snapshot "$r" "${last%% *}" "${last##* }" "$(field "$body" elapsedMs) size=$(field "$body" snapshot.size)"
  # 作れなかったら、前に作ったスナップショットからの起動を測ってしまうので、ここで止める。
  [[ "${last%% *}" == "201" ]] || { echo "$body" >&2; exit 1; }
  stop
  body="$(call POST "/v1/warehouses/$wh/start?size=lite&from=snapshot")"
  stat
  row restore "$r" "${last%% *}" "${last##* }" "$(field "$body" elapsedMs)"
  [[ "${last%% *}" == "201" ]] || { echo "$body" >&2; exit 1; }
  call GET "/v1/warehouses/$wh/engine/healthz" >/dev/null
  stat
  row warm "$r.restore" "${last%% *}" "${last##* }" ""
  stop
done

# アイドル停止: 起動して1回だけ要求し、その後はBudget DOの台帳（GET /v1/budget）だけを見る。
# ウェアハウスDOに要求を送るとDOが動き続け、アイドル停止（DOが動いていない時間で数える）が始まらない。
# 台帳の稼働が閉じるのは、ウェアハウスDOがContainerの終了を受け取ったとき（取りこぼすと次の報告、最大60秒後）。
body="$(call POST "/v1/warehouses/$wh/start?size=lite")"
stat
# 起動できなかったら測らない（台帳に稼働がないと、すぐ「止まった」と記録してしまう）。
[[ "${last%% *}" == "201" ]] || { row idle 1 "${last%% *}" "" "start failed"; echo "$body" >&2; exit 1; }
call GET "/v1/warehouses/$wh/engine/healthz" >/dev/null
stat
[[ "${last%% *}" == "200" ]] || { row idle 1 "${last%% *}" "" "healthz failed"; exit 1; }
t0=$(date +%s)
while :; do
  sleep 5
  active="$(call GET /v1/budget | python3 -c 'import json,sys; print(sum(1 for l in json.load(sys.stdin)["active"] if l["warehouse"]==sys.argv[1]))' "$wh")"
  waited=$(( $(date +%s) - t0 ))
  if [[ "$active" == "0" ]]; then row idle 1 stopped "$waited" ""; break; fi
  if (( waited > idle_limit )); then row idle 1 still_running "$waited" ""; break; fi
done

echo "== budget after"
call GET /v1/budget
stat
echo
