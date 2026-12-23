#!/usr/bin/env bash
# 両ターゲットの共通の契約テスト（段階0の計画09）。
#
# ネイティブ版のエンジン（crates/server）を1つ立て、Workers版のエッジ（wrangler dev。ENGINE_URL でエンジンへ）と
# ネイティブ版のエッジ（Node）を並べて、tests/contracts を両方に流す。最後に、手順ごとの結果（行・エラーコード・
# HTTPステータス）が2つのターゲットで同じかを突き合わせる。
#
# 前提: deploy/native/up.sh（Lakekeeper・SeaweedFS・PostgreSQL）が動いていること、pnpm install 済みであること。
# OIDCでのログイン（段階1Aの1A-01）は、手元の試験用のOIDCの発行者（tests/contracts/oidc-issuer.mjs）を立て、
# 両方のエッジの OIDC_ISSUER に与えて流す（tests/contracts/oidc.test.ts）。管理者の復旧（tests/contracts/admin.test.ts）は、
# 実行ごとに作るセットアップ用の資格情報（SETUP_TOKEN）で流す。
# ネイティブ版のエッジは、ウェアハウスとサイズの組ごとにエンジンのプロセスを起動する（共有のエンジンは Workers版が使う）。
# ポート: エンジン 18080、Workers版 8799、Node版 8798、OIDCの発行者 18090（SHIROKUMA_*_PORT で変えられる）。
# SHIROKUMA_CONTRACT_SAVE=<dir> を与えると、両ターゲットの結果（workers.json・native.json）をそこに残す
# （計画09【本番】で、本番の結果と突き合わせる。scripts/contracts-prod.sh）。
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

# all は全部、base は最後の GC 契約3本だけを省略する。未知の値は誤実行を避けるため失敗させる。
suite="${SHIROKUMA_CONTRACT_SUITE:-all}"
case "$suite" in
  all|base) ;;
  *)
    echo "NG: unknown SHIROKUMA_CONTRACT_SUITE: $suite (expected all or base)" >&2
    exit 2
    ;;
esac

engine_port="${SHIROKUMA_ENGINE_PORT:-18080}"
workers_port="${SHIROKUMA_WORKERS_PORT:-8799}"
node_port="${SHIROKUMA_NODE_PORT:-8798}"
oidc_port="${SHIROKUMA_OIDC_PORT:-18090}"
oidc_issuer="http://localhost:$oidc_port"
oidc_client="contracts"
work="$(mktemp -d)"
secret="$(openssl rand -hex 32)"
oidc_secret="$(openssl rand -hex 24)"
insert_key="$(openssl rand -hex 24)"
# 管理者の復旧（1A-01、tests/contracts/admin.test.ts）に使うセットアップ用の資格情報。一度だけ使えるので、実行ごとに作る。
setup_token="$(openssl rand -hex 32)"
# ウェアハウスの AUTO_SUSPEND の1秒の長さ（ミリ秒）。自動停止の契約テスト（仕様書 §6.3）で 60秒を 1.2秒に縮める。
second_ms="${SHIROKUMA_WAREHOUSE_SECOND_MS:-20}"
# 費用の上限（仕様書 §6.4）。両ターゲットに同じ値を渡す（ほかの手順を止めない大きさ）。
max_instances=16
daily_run_seconds=86400
storage_limit=10737418240
pids=()

cleanup() {
  for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done
  wait 2>/dev/null || true
}
trap cleanup EXIT

wait_for() {
  local url="$1" name="$2"
  for _ in $(seq 1 120); do
    if curl -fsS "$url" >/dev/null 2>&1; then return 0; fi
    sleep 1
  done
  echo "NG: $name did not become ready ($url)" >&2
  for log in "$work"/*.log; do echo "== $log" >&2; tail -50 "$log" >&2; done
  exit 1
}

echo "== build"
apps/edge/scripts/build-core.sh >/dev/null
pnpm --filter @shirokumalh/edge build:node >/dev/null
cargo build -p shirokuma-server --quiet

echo "== engine (crates/server) on :$engine_port"
(
  # shellcheck source=/dev/null
  source deploy/native/env.sh
  SHIROKUMA_LISTEN="127.0.0.1:$engine_port" exec ./target/debug/shirokuma-server
) >"$work/engine.log" 2>&1 &
pids+=($!)
wait_for "http://127.0.0.1:$engine_port/healthz" engine

echo "== test OIDC issuer on :$oidc_port"
node tests/contracts/oidc-issuer.mjs --port "$oidc_port" --client-id "$oidc_client" --client-secret "$oidc_secret" \
  >"$work/oidc.log" 2>&1 &
pids+=($!)
wait_for "$oidc_issuer/healthz" "test OIDC issuer"

check_row_ids() {
  (source deploy/native/env.sh
   python3 scripts/contracts-row-ids.py "$work" "$1"
   ROW_ID_CONTRACT_DIR="$work" ROW_ID_CONTRACT_PHASE="$1" cargo test -q -p shirokuma-engine --test dml row_id_contract::physical_row_ids_at_recovery_boundaries -- --ignored --exact --nocapture)
}

stop_edges() {
  kill "$workers_pid" "$node_pid"
  wait "$workers_pid" || true
  wait "$node_pid" || true
}

node_entry=dist/node-server.mjs
worker_args=()
start_edges() {
echo "== native edge (Node) on :$node_port"
(
  # ネイティブ版のエッジは、ウェアハウスとサイズの組ごとにエンジンのプロセスを起動・停止する（ENGINE_COMMAND。1A-03の
  # ステップ3）。プロセスにはカタログの変数を渡す。SHIROKUMA_NATIVE_SHARED_ENGINE=1 なら、共有のエンジン（ENGINE_URL）を使う。
  # shellcheck source=/dev/null
  source deploy/native/env.sh
  engine_command="$root/target/debug/shirokuma-server"
  if [ "${SHIROKUMA_NATIVE_SHARED_ENGINE:-0}" = "1" ]; then engine_command=""; fi
  cd apps/edge
  ENGINE_COMMAND="$engine_command" ENGINE_URL="http://127.0.0.1:$engine_port" PUBLIC_URL="http://localhost:$node_port" \
    SHIROKUMA_EDGE_LISTEN="127.0.0.1:$node_port" SHIROKUMA_EDGE_DATA="$work/node-data" \
    BETTER_AUTH_SECRET="$secret" ALLOW_SIGNUP=1 ALLOW_DEV_SESSIONS=1 FIRST_ADMIN=dev DEV_WAREHOUSE_SECOND_MS="$second_ms" \
    OIDC_ISSUER="$oidc_issuer" OIDC_CLIENT_ID="$oidc_client" OIDC_CLIENT_SECRET="$oidc_secret" SETUP_TOKEN="$setup_token" \
    MAX_RUNNING_INSTANCES="$max_instances" DAILY_RUN_SECONDS="$daily_run_seconds" STORAGE_LIMIT_BYTES="$storage_limit" \
    INSERT_CONTRACT_KEY="$insert_key" exec node "$node_entry"
) >"$work/node.log" 2>&1 &
node_pid=$!
pids+=("$node_pid")
wait_for "http://localhost:$node_port/healthz" "native edge"

echo "== Workers edge (wrangler dev) on :$workers_port"
(
  cd apps/edge
  npx wrangler d1 migrations apply shirokumalh-auth-dev --local --env dev --persist-to "$work/wrangler" >/dev/null
  exec node node_modules/wrangler/bin/wrangler.js dev ${worker_args[@]+"${worker_args[@]}"} --env dev --assets ../web/dist --port "$workers_port" --persist-to "$work/wrangler" \
    --var "ENGINE_URL:http://127.0.0.1:$engine_port" --var "PUBLIC_URL:http://localhost:$workers_port" \
    --var "BETTER_AUTH_SECRET:$secret" --var "OIDC_ISSUER:$oidc_issuer" --var "OIDC_CLIENT_ID:$oidc_client" \
    --var "OIDC_CLIENT_SECRET:$oidc_secret" --var "SETUP_TOKEN:$setup_token" --var "DEV_WAREHOUSE_SECOND_MS:$second_ms" \
    --var "MAX_RUNNING_INSTANCES:$max_instances" --var "DAILY_RUN_SECONDS:$daily_run_seconds" \
    --var "STORAGE_LIMIT_BYTES:$storage_limit" --var "INSERT_CONTRACT_KEY:$insert_key"
) >"$work/workers.log" 2>&1 &
workers_pid=$!
pids+=("$workers_pid")
wait_for "http://localhost:$workers_port/healthz" "Workers edge"

}

# 通常の契約試験の利用者や表、過去の操作がブラウザ試験と混ざらないよう保存先を分ける。
if [[ "${SHIROKUMA_BROWSER_TEST:-0}" == 1 ]]; then
  echo "== workbench and CLI on both edges"
  pnpm --filter @shirokumalh/cli build
  contract_work="$work"
  work="$work/browser"
  mkdir -p "$work"
  # 列変更のコミット応答だけを失った状態で止め、通常の公開エントリポイントから再照合する。
  node_entry=dist/insert-contract.mjs
  worker_args=(test/insert-contract/worker.ts)
  pnpm --dir apps/edge exec esbuild test/insert-contract/native.ts --bundle --platform=node --format=esm --packages=external --outfile="$node_entry"
  start_edges
  INSERT_CONTRACT_KEY="$insert_key" node apps/edge/test/insert-contract/probe.mjs age "$work" "$workers_port" "$node_port"
  stop_edges
  node_entry=dist/node-server.mjs
  worker_args=()
  start_edges
  SHIROKUMA_BROWSER_FIXTURES="$work" pnpm --dir apps/web run e2e "$workers_port" "$node_port"
  stop_edges
  work="$contract_work"
fi
start_edges

status=0
for target in workers:$workers_port native:$node_port; do
  name="${target%%:*}"
  port="${target##*:}"
  echo "== contracts on $name"
  if ! SHIROKUMA_CONTRACT_URL="http://localhost:$port" SHIROKUMA_CONTRACT_OUT="$work/$name.json" \
    SHIROKUMA_CONTRACT_OIDC_ISSUER="$oidc_issuer" SHIROKUMA_CONTRACT_OIDC_OUT="$work/$name-oidc.json" \
    SHIROKUMA_CONTRACT_SETUP_TOKEN="$setup_token" SHIROKUMA_CONTRACT_ADMIN_OUT="$work/$name-admin.json" \
    pnpm --filter @shirokumalh/contracts test; then
    status=1
  fi
  if ! node apps/edge/test/tag-contract.mjs "$port" "$name"; then
    status=1
  fi
done

if [[ $status -eq 0 ]]; then
  echo "== compare"
  if diff -u "$work/workers.json" "$work/native.json"; then
    echo "OK: both targets gave the same results ($(grep -c '"step"' "$work/native.json") steps)"
  else
    echo "NG: the targets differ" >&2
    status=1
  fi
  for part in oidc admin; do
    if diff -u "$work/workers-$part.json" "$work/native-$part.json"; then
      echo "OK: both targets gave the same $part results ($(grep -c '"step"' "$work/native-$part.json") steps)"
    else
      echo "NG: the targets differ in the $part contracts" >&2
      status=1
    fi
  done
fi
if [[ $status -eq 0 ]]; then
  echo "== recovery after durable intent and before catalog send"
  (source deploy/native/env.sh
   SHIROKUMA_RECOVERY_FIXTURES="$work/intents.json" cargo test -q -p shirokuma-engine --test recovery export_recovery_contract_intents -- --ignored --exact)
  python3 scripts/contracts-recovery.py setup "$work" "$workers_port" "$node_port"
  stop_edges
  python3 scripts/contracts-recovery.py seed "$work" "$workers_port" "$node_port"
  start_edges
  python3 scripts/contracts-recovery.py verify "$work" "$workers_port" "$node_port"
fi
if [[ $status -eq 0 ]]; then
  echo "== durable INSERT recovery on both edges"
  stop_edges
  node_entry=dist/insert-contract.mjs
  worker_args=(test/insert-contract/worker.ts)
  pnpm --dir apps/edge exec esbuild test/insert-contract/native.ts --bundle --platform=node --format=esm --packages=external --outfile="$node_entry"
  start_edges
  INSERT_CONTRACT_KEY="$insert_key" node apps/edge/test/insert-contract/probe.mjs age "$work" "$workers_port" "$node_port"
  stop_edges
  start_edges
  INSERT_CONTRACT_KEY="$insert_key" node apps/edge/test/insert-contract/probe.mjs stop "$work" "$workers_port" "$node_port"
  stop_edges
  check_row_ids stop
  python3 scripts/contracts-recovery.py audit-complete "$work" "$workers_port" "$node_port"
  start_edges
  INSERT_CONTRACT_KEY="$insert_key" node apps/edge/test/insert-contract/probe.mjs resume "$work" "$workers_port" "$node_port"
  pnpm --dir apps/edge exec esbuild test/insert-contract/select-mcp.mjs --bundle --platform=node --format=esm --packages=external --outfile=dist/select-mcp.mjs
  for port in "$workers_port" "$node_port"; do
    SHIROKUMA_EDGE_URL="http://localhost:$port" node apps/edge/dist/select-mcp.mjs
  done
  stop_edges
  check_row_ids resume
fi
if [[ "$suite" == all ]]; then
  if [[ $status -eq 0 ]]; then
    echo "== stream contracts on Workers and native edges (gc pipeline)"
    if ! LH_TEST=stream bash scripts/gc-contracts.sh; then
      status=1
    fi
  fi
  if [[ $status -eq 0 ]]; then
    echo "== task contracts on Workers and native edges (schedule, history, restart)"
    if ! LH_TEST=task bash scripts/gc-contracts.sh; then
      status=1
    fi
  fi
  if [[ $status -eq 0 ]]; then
    echo "== resource monitor contracts on Workers and native edges (notify, two-stage suspend, unassign)"
    if ! LH_TEST=resource-monitor bash scripts/gc-contracts.sh; then
      status=1
    fi
  fi
fi
if [[ -n "${SHIROKUMA_CONTRACT_SAVE:-}" ]]; then
  mkdir -p "$SHIROKUMA_CONTRACT_SAVE"
  cp "$work"/workers.json "$work"/native.json "$work"/workers-oidc.json "$work"/native-oidc.json \
    "$work"/workers-admin.json "$work"/native-admin.json \
    "$SHIROKUMA_CONTRACT_SAVE"/ 2>/dev/null || true
fi
if [[ $status -ne 0 ]]; then
  for log in "$work"/*.log; do echo "== $log" >&2; tail -80 "$log" >&2; done
fi
exit $status
