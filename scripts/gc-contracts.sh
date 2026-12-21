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
cleanup() {
  for p in "${pids[@]}"; do kill "$p" 2>/dev/null || true; done
  wait 2>/dev/null || true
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
apps/edge/scripts/build-core.sh >/dev/null
pnpm --dir apps/edge build:node >/dev/null
cargo build --quiet -p shirokuma-server
server="$root/target/debug/shirokuma-server"
secret="$(openssl rand -hex 32)"
gc_token="$(openssl rand -hex 32)"
export SHIROKUMA_GC_BUCKET=warehouse
SHIROKUMA_LISTEN=127.0.0.1:18280 "$server" >"$work/server" 2>&1 &
pids+=($!)
wait_for 18280
SHIROKUMA_GC_TOKEN="$gc_token" SHIROKUMA_GC_LISTEN=127.0.0.1:18285 "$server" --gc-http >"$work/gc" 2>&1 &
pids+=($!)
cd apps/edge
engine=http://127.0.0.1:18280
if [[ "${LH_TEST:-gc}" == merge ]]; then engine=http://127.0.0.1:18281; fi
(
  node node_modules/wrangler/bin/wrangler.js d1 migrations apply shirokumalh-auth-dev --local --env dev --persist-to "$work/wrangler" >/dev/null
  exec node node_modules/wrangler/bin/wrangler.js dev --test-scheduled --env dev --port 8929 --persist-to "$work/wrangler" \
    --var "ENGINE_URL:$engine" --var "PUBLIC_URL:http://localhost:8929" --var "BETTER_AUTH_SECRET:$secret" \
    --var "GC_ENGINE_URL:http://127.0.0.1:18285" --var "GC_TOKEN:$gc_token"
) >"$work/workers" 2>&1 &
pids+=($!)
wait_for 8929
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
  node test/gc-contract.mjs "$1" "$work/$2" "$2" || {
    grep -E 'GC |maintenance|Workflow|ERROR|Error:' "$work/$2" | tail -12 | cut -c1-120 >&2
    exit 1
  }
}
probe 8929 workers
if [[ "${LH_TEST:-gc}" == clone ]]; then
  export ENGINE_COMMAND="$server"
  interval=3600
elif [[ "${LH_TEST:-gc}" == merge || "${LH_TEST:-gc}" == routines || "${LH_TEST:-gc}" == metadata ]]; then
  interval=3600
else
  interval=4
fi
ENGINE_URL="$engine" PUBLIC_URL=http://localhost:8928 SHIROKUMA_EDGE_LISTEN=127.0.0.1:8928 \
  SHIROKUMA_EDGE_DATA="$work/node" SHIROKUMA_GC_INTERVAL_SECONDS="$interval" SHIROKUMA_GC_COMMAND="$server" \
  BETTER_AUTH_SECRET="$secret" ALLOW_DEV_SESSIONS=1 FIRST_ADMIN=dev node dist/node-server.mjs >"$work/native" 2>&1 &
pids+=($!)
wait_for 8928
probe 8928 native
