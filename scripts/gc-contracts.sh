#!/usr/bin/env bash
# Local only. No production configuration, credentials or tables.
set -euo pipefail
umask 077
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"
source deploy/native/env.sh
[[ "$SHIROKUMA_S3_ENDPOINT" == "http://localhost:8333" && "$SHIROKUMA_CATALOG_URI" == http://localhost:* ]]
work="$(mktemp -d)"
pids=()
track() {
  pids+=("$1")
}
untrack() {
  local target="$1" out=()
  for p in ${pids[@]+"${pids[@]}"}; do
    if [[ "$p" != "$target" ]]; then out+=("$p"); fi
  done
  pids=(${out[@]+"${out[@]}"})
}
cleanup() {
  trap - EXIT
  local p
  for p in ${pids[@]+"${pids[@]}"}; do kill "$p" 2>/dev/null || true; done
  for p in ${pids[@]+"${pids[@]}"}; do wait "$p" 2>/dev/null || true; done
  rm -rf "$work"
}
trap cleanup EXIT
wait_for() {
  for _ in {1..90}; do
    if curl -fsS "http://localhost:$1/healthz" >/dev/null 2>&1; then return; fi
    sleep 1
  done
  echo "not ready: $1" >&2
  exit 1
}
# SHIROKUMA_GC_PREBUILT=1 は用意済みの成果物だけを使い、3つのビルドをすべて省略する。
prebuilt="${SHIROKUMA_GC_PREBUILT:-0}"
case "$prebuilt" in
  0|1) ;;
  *)
    echo "NG: invalid SHIROKUMA_GC_PREBUILT: $prebuilt (expected 0 or 1)" >&2
    exit 2
    ;;
esac
server="$root/target/debug/shirokuma-server"
if [[ "$prebuilt" == 1 ]]; then
  if [[ ! -x "$server" || ! -s "$root/apps/edge/wasm/core.wasm" || ! -s "$root/apps/edge/dist/node-server.mjs" ]]; then
    echo "NG: SHIROKUMA_GC_PREBUILT=1 requires executable target/debug/shirokuma-server, nonempty apps/edge/wasm/core.wasm and apps/edge/dist/node-server.mjs" >&2
    exit 1
  fi
else
  apps/edge/scripts/build-core.sh >/dev/null
  pnpm --dir apps/edge build:node >/dev/null
  cargo build --quiet -p shirokuma-server
fi
secret="$(openssl rand -hex 32)"
gc_token="$(openssl rand -hex 32)"
export SHIROKUMA_GC_BUCKET=warehouse
SHIROKUMA_LISTEN=127.0.0.1:18280 "$server" >"$work/server" 2>&1 &
track "$!"
wait_for 18280
SHIROKUMA_GC_TOKEN="$gc_token" SHIROKUMA_GC_LISTEN=127.0.0.1:18285 "$server" --gc-http >"$work/gc" 2>&1 &
track "$!"
cd apps/edge
engine=http://127.0.0.1:18280
if [[ "${LH_TEST:-gc}" == merge || "${LH_TEST:-gc}" == stream || "${LH_TEST:-gc}" == task ]]; then engine=http://127.0.0.1:18281; fi
workers_pid=""
native_pid=""
start_workers() {
  (
    node node_modules/wrangler/bin/wrangler.js d1 migrations apply shirokumalh-auth-dev --local --env dev --persist-to "$work/wrangler" >/dev/null
    exec node node_modules/wrangler/bin/wrangler.js dev --test-scheduled --env dev --port 8929 --persist-to "$work/wrangler" \
      --var "ENGINE_URL:$engine" --var "PUBLIC_URL:http://localhost:8929" --var "BETTER_AUTH_SECRET:$secret" \
      --var "GC_ENGINE_URL:http://127.0.0.1:18285" --var "GC_TOKEN:$gc_token" --var "DEV_TASK_MINUTE_MS:3000"
  ) >>"$work/workers" 2>&1 &
  workers_pid=$!
  track "$workers_pid"
  wait_for 8929
}
start_workers
probe() {
  if [[ "${LH_TEST:-gc}" == metadata ]]; then
    node test/metadata-contract.mjs "$1" "$2"
    return
  fi
  if [[ "${LH_TEST:-gc}" == routines ]]; then
    node test/routines-contract.mjs "$1" "$2"
    return
  fi
  if [[ "${LH_TEST:-gc}" == merge ]]; then
    node test/merge-contract.mjs "$1" "$2"
    return
  fi
  if [[ "${LH_TEST:-gc}" == clone ]]; then
    node test/clone-contract.mjs "$1" "$2"
    return
  fi
  if [[ "${LH_TEST:-gc}" == stream ]]; then
    node test/stream-contract.mjs "$1" "$2" "$work" || {
      grep -E 'ERROR|Error:|error' "$work/$2" | tail -20 | cut -c1-200 >&2
      exit 1
    }
    return
  fi
  if [[ "${LH_TEST:-gc}" == task ]]; then
    node test/task-contract.mjs "$1" "$2" "$work" "${4:-main}" || {
      grep -E 'ERROR|Error:|error' "$work/$2" | tail -30 | cut -c1-240 >&2
      exit 1
    }
    return
  fi
  if [[ "${LH_TEST:-gc}" == resource-monitor ]]; then
    node test/resource-monitor-contract.mjs "$1" "$2" "$work" || {
      grep -E 'ERROR|Error:|error' "$work/$2" | tail -30 | cut -c1-240 >&2
      exit 1
    }
    return
  fi
  if [[ "${LH_TEST:-gc}" == ml ]]; then
    node test/ml-timeseries-contract.mjs "$1" "$2"
    return
  fi
  node test/gc-contract.mjs "$1" "$work/$2" "$2" || {
    grep -E 'GC |maintenance|Workflow|ERROR|Error:' "$work/$2" | tail -12 | cut -c1-120 >&2
    exit 1
  }
}
start_native() {
  local task_env=()
  if [[ "${LH_TEST:-gc}" == task ]]; then
    task_env=(SHIROKUMA_TASK_COMMAND="$server" SHIROKUMA_TASK_INTERVAL_SECONDS=1)
  fi
  env ENGINE_URL="$engine" PUBLIC_URL=http://localhost:8928 SHIROKUMA_EDGE_LISTEN=127.0.0.1:8928 \
    SHIROKUMA_EDGE_DATA="$work/node" SHIROKUMA_GC_INTERVAL_SECONDS="$interval" SHIROKUMA_GC_COMMAND="$server" \
    DEV_TASK_MINUTE_MS=3000 ${task_env[@]+"${task_env[@]}"} \
    BETTER_AUTH_SECRET="$secret" ALLOW_DEV_SESSIONS=1 FIRST_ADMIN=dev node dist/node-server.mjs >>"$work/native" 2>&1 &
  native_pid=$!
  track "$native_pid"
  wait_for 8928
}
stop_edge() {
  local pid="$1"
  if [[ -n "$pid" ]]; then
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
    untrack "$pid"
  fi
  sleep 0.3
}
probe 8929 workers
if [[ "${LH_TEST:-gc}" == clone ]]; then
  export ENGINE_COMMAND="$server"
  interval=3600
elif [[ "${LH_TEST:-gc}" == stream ]]; then
  interval=2
elif [[ "${LH_TEST:-gc}" == merge || "${LH_TEST:-gc}" == routines || "${LH_TEST:-gc}" == metadata || "${LH_TEST:-gc}" == task || "${LH_TEST:-gc}" == resource-monitor || "${LH_TEST:-gc}" == ml ]]; then
  interval=3600
else
  interval=4
fi
start_native
probe 8928 native
if [[ "${LH_TEST:-gc}" == task ]]; then
  echo "== task restart: commit complete, stop before offset advance, resume from journal"
  for spec in "workers:8929" "native:8928"; do
    name="${spec%%:*}"
    port="${spec##*:}"
    if [[ "$name" == workers ]]; then stop_edge "$workers_pid"; else stop_edge "$native_pid"; fi
    engine=http://127.0.0.1:18281
    if [[ "$name" == workers ]]; then start_workers; else start_native; fi
    probe "$port" "$name" "$work" setup
    if [[ "$name" == workers ]]; then stop_edge "$workers_pid"; else stop_edge "$native_pid"; fi
    engine=http://127.0.0.1:18280
    if [[ "$name" == workers ]]; then start_workers; else start_native; fi
    probe "$port" "$name" "$work" resume
  done
  echo "OK: task restart recovery on both edges"
fi
