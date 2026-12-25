#!/usr/bin/env bash
# Isolated local Workers, native edge and a temporary SeaweedFS bucket.
set -euo pipefail
umask 077
cd "$(dirname "$0")/.."
source deploy/native/env.sh
[[ "$SHIROKUMA_S3_ENDPOINT" == http://localhost:8333 ]]
# SHIROKUMA_GC_PREBUILT=1 はサーバー・Wasm・Node版の成果物だけを再利用し、CLIは毎回ビルドする。
prebuilt="${SHIROKUMA_GC_PREBUILT:-0}"
case "$prebuilt" in
  0|1) ;;
  *)
    echo "NG: invalid SHIROKUMA_GC_PREBUILT: $prebuilt (expected 0 or 1)" >&2
    exit 2
    ;;
esac
server="$PWD/target/debug/shirokuma-server"
if [[ "$prebuilt" == 1 ]]; then
  if [[ ! -x "$server" || ! -s apps/edge/wasm/core.wasm || ! -s apps/edge/dist/node-server.mjs ]]; then
    echo "NG: SHIROKUMA_GC_PREBUILT=1 requires executable target/debug/shirokuma-server, nonempty apps/edge/wasm/core.wasm and apps/edge/dist/node-server.mjs" >&2
    exit 1
  fi
else
  apps/edge/scripts/build-core.sh >/dev/null
  pnpm --dir apps/edge build:node >/dev/null
fi
pnpm --dir apps/cli build >/dev/null
work="$(mktemp -d)"
pids=()
cleanup() {
  for p in "${pids[@]}"; do kill "$p" 2>/dev/null || true; done
  wait || true
  rm -rf "$work"
}
trap cleanup EXIT
ready() {
  for _ in {1..60}; do
    if curl -fsS "http://localhost:$1/healthz" >/dev/null 2>&1; then return; fi
    sleep 1
  done
  echo "Not ready: $1" >&2
  exit 1
}
export STAGE_ENDPOINT="$SHIROKUMA_S3_ENDPOINT" STAGE_REGION="$SHIROKUMA_S3_REGION"
export STAGE_ACCESS_KEY_ID="$SHIROKUMA_S3_ACCESS_KEY_ID" STAGE_SECRET_ACCESS_KEY="$SHIROKUMA_S3_SECRET_ACCESS_KEY"
export STORAGE_INTEGRATION_ENDPOINT="$SHIROKUMA_S3_ENDPOINT" STORAGE_INTEGRATION_REGION="$SHIROKUMA_S3_REGION"
export STORAGE_INTEGRATION_ACCESS_KEY_ID="$SHIROKUMA_S3_ACCESS_KEY_ID" STORAGE_INTEGRATION_SECRET_ACCESS_KEY="$SHIROKUMA_S3_SECRET_ACCESS_KEY"
export STAGE_ENCRYPTION_KEY="$(openssl rand -hex 32)" BETTER_AUTH_SECRET="$(openssl rand -hex 32)"
export STAGE_BUCKET="stage-test-$(openssl rand -hex 10)"
probe=stage
engine=http://127.0.0.1:18388
if [[ "${LH_TEST:-}" == copy || "${LH_TEST:-}" == sf1 || "${LH_TEST:-}" == ingest ]]; then
  [[ "$SHIROKUMA_CATALOG_URI" == http://localhost:* ]]
  if [[ "$prebuilt" != 1 ]]; then
    cargo build --quiet -p shirokuma-server
  fi
  SHIROKUMA_LISTEN=127.0.0.1:18388 "$server" >"$work/engine" 2>&1 &
  pids+=($!)
  ready 18388
  probe="$LH_TEST"
  if [[ "$probe" == copy ]]; then engine=http://127.0.0.1:18389; fi
fi
cd apps/edge
node_modules/.bin/esbuild ../cli/src/state.ts --platform=node --bundle --format=esm --outfile="$work/state.mjs"
start_native() {
  local task_env=()
  if [[ "$probe" == ingest ]]; then
    task_env=(SHIROKUMA_TASK_COMMAND="$server" SHIROKUMA_TASK_INTERVAL_SECONDS=1 DEV_TASK_MINUTE_MS=1000)
  fi
  env SHIROKUMA_EDGE_DATA="$work/db" SHIROKUMA_EDGE_LISTEN=127.0.0.1:8938 PUBLIC_URL=http://localhost:8938 \
    ENGINE_URL="$engine" ALLOW_DEV_SESSIONS=1 FIRST_ADMIN=dev ${task_env[@]+"${task_env[@]}"} \
    node dist/node-server.mjs >>"$work/native" 2>&1 &
  native=$!
  pids+=("$native")
  ready 8938
}
start_native
node "test/$probe-contract.mjs" 8938 native "$work" &
test_pid=$!
pids+=("$test_pid")
if [[ "$probe" == copy ]]; then
  while kill -0 "$test_pid" 2>/dev/null; do
    if [[ -e "$work/committed" ]]; then
      kill -KILL "$native"
      wait "$native" 2>/dev/null || true
      start_native
      touch "$work/restarted"
      break
    fi
    sleep 0.1
  done
fi
wait "$test_pid"
(
  node node_modules/wrangler/bin/wrangler.js d1 migrations apply shirokumalh-auth-dev --local --env dev --persist-to "$work/wrangler" >/dev/null
  vars=()
  for key in STAGE_ENDPOINT STAGE_REGION STAGE_BUCKET STAGE_ACCESS_KEY_ID STAGE_SECRET_ACCESS_KEY STAGE_ENCRYPTION_KEY BETTER_AUTH_SECRET \
    STORAGE_INTEGRATION_ENDPOINT STORAGE_INTEGRATION_REGION STORAGE_INTEGRATION_ACCESS_KEY_ID STORAGE_INTEGRATION_SECRET_ACCESS_KEY; do
    vars+=(--var "$key:${!key}")
  done
  worker_flags=()
  if [[ "$probe" == ingest ]]; then
    worker_flags+=(--test-scheduled --var DEV_TASK_MINUTE_MS:1000)
  fi
  exec node node_modules/wrangler/bin/wrangler.js dev --env dev --port 8939 --persist-to "$work/wrangler" \
    --var "ENGINE_URL:$engine" --var "PUBLIC_URL:http://localhost:8939" \
    ${worker_flags[@]+"${worker_flags[@]}"} "${vars[@]}"
) >"$work/workers" 2>&1 &
pids+=($!)
ready 8939
node "test/$probe-contract.mjs" 8939 workers "$work"
