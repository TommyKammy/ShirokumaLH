#!/usr/bin/env bash
# Local-only Stage 2-22/2-23 AI SQL and vector contract integration on both local targets.
# Opt-in 1M vector benchmark: LH_VECTOR_BENCH=1 (passed to the run side).
# Uses deploy/native/env.sh local S3+catalog, prebuilt or newly built local
# artifacts, private temp dirs, fixed loopback 127.0.0.1 ports distinct from
# contracts.sh/gc-contracts.sh, a shared engine, and inline local OpenAI mocks.
# No production config, external calls, credentials, or unrelated changes.
set -euo pipefail
umask 077
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"
source deploy/native/env.sh
if [[ "$SHIROKUMA_S3_ENDPOINT" != "http://localhost:8333" || "$SHIROKUMA_CATALOG_URI" != http://localhost:* ]]; then
  echo "NG: local S3/catalog configuration is required" >&2
  exit 2
fi

work="$(mktemp -d "${TMPDIR:-/tmp}/shirokuma-ai-sql-contracts.XXXXXX")"
chmod 700 "$work"
mkdir -p "$work/home/.config" "$work/tmp" "$work/wrangler-workers" "$work/native-data"
pids=()
workers_pid=""
native_pid=""

cleanup() {
  local rc="${1:-$?}"
  trap - EXIT INT TERM
  for p in ${pids[@]+"${pids[@]}"}; do kill "$p" 2>/dev/null || true; done
  wait 2>/dev/null || true
  rm -rf "$work" || true
  if [[ "$rc" -ne 0 ]]; then
    echo "NG: AI SQL contracts failed (exit $rc); local temp logs removed" >&2
  fi
  exit "$rc"
}
trap 'cleanup $?' EXIT
trap 'cleanup 130' INT
trap 'cleanup 143' TERM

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
stop_pid() {
  local pid="$1"
  if [[ -n "$pid" ]]; then
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
    untrack "$pid"
  fi
}

wait_for() {
  local url="$1" name="$2"
  for _ in $(seq 1 180); do
    if curl -fsS --max-time 1 "$url" >/dev/null 2>&1; then return 0; fi
    sleep 0.5
  done
  echo "NG: $name did not become ready ($url)" >&2
  return 1
}

engine_port=18290
workers_port=8939
native_port=8938
mock_workers_port=18291
mock_native_port=18292
inspector_port=9239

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
pnpm --dir apps/edge exec esbuild test/mcp-safeguards-contract.mjs \
  --bundle --platform=node --format=esm --packages=external \
  --outfile=dist/mcp-safeguards-contract.mjs >/dev/null

secret="$(openssl rand -hex 32)"
dummy_token="local-ai-sql-contract-$(openssl rand -hex 18)"
defaults_json='{"CLASSIFY":"CHAT","EXTRACT":"CHAT","SUMMARIZE":"CHAT","SENTIMENT":"CHAT","TRANSLATE":"CHAT"}'
route_json_for() {
  node -e '
    const port = process.argv[1];
    process.stdout.write(JSON.stringify({
      id: "ai-sql-route",
      version: "ai-sql-v1",
      provider: "openai",
      logsDisabled: true,
      cacheDisabled: true,
      retriesDisabled: true,
      timeoutMs: 6000,
      origin: "http://127.0.0.1:" + port,
      models: [{
        name: "sql-chat",
        purposes: ["COMPLETE", "CLASSIFY", "EXTRACT", "SUMMARIZE", "SENTIMENT", "TRANSLATE"],
        fields: ["text"],
        inputTokenLimit: 65536,
        maxTokens: 4096,
        inputMicrosPerMillion: 1000,
        outputMicrosPerMillion: 1000,
      }, {
        name: "sql-embed",
        purposes: ["EMBED"],
        fields: ["text"],
        inputTokenLimit: 65536,
        maxTokens: 4096,
        dimension: 3,
        inputMicrosPerMillion: 1000,
        outputMicrosPerMillion: 1000,
      }],
    }));
  ' "$1"
}
route_workers="$(route_json_for "$mock_workers_port")"
route_native="$(route_json_for "$mock_native_port")"

start_mock() {
  local port="$1" log="$2"
  env -i PATH="$PATH" HOME="$work/home" TMPDIR="$work/tmp" \
    node "$root/apps/edge/test/ai-sql-contract.mjs" mock \
    --port "$port" --token "$dummy_token" >"$work/$log" 2>&1 &
  track "$!"
  wait_for "http://127.0.0.1:$port/__stats" "$log"
}
start_mock "$mock_workers_port" "mock-workers.log"
start_mock "$mock_native_port" "mock-native.log"

SHIROKUMA_LISTEN="127.0.0.1:$engine_port" "$server" >"$work/engine.log" 2>&1 &
track "$!"
wait_for "http://127.0.0.1:$engine_port/healthz" "engine"

start_workers() {
  (
    cd "$root/apps/edge"
    env -i PATH="$PATH" HOME="$work/home" TMPDIR="$work/tmp" \
      XDG_CONFIG_HOME="$work/home/.config" CI=1 NO_COLOR=1 WRANGLER_SEND_METRICS=false \
      node node_modules/wrangler/bin/wrangler.js d1 migrations apply \
      shirokumalh-auth-dev --local --env dev --persist-to "$work/wrangler-workers"
  ) >"$work/d1.log" 2>&1
  (
    cd "$root/apps/edge"
    exec env -i PATH="$PATH" HOME="$work/home" TMPDIR="$work/tmp" \
      XDG_CONFIG_HOME="$work/home/.config" CI=1 NO_COLOR=1 WRANGLER_SEND_METRICS=false \
      node node_modules/wrangler/bin/wrangler.js dev --env dev \
      --ip 127.0.0.1 --port "$workers_port" --inspector-port "$inspector_port" \
      --persist-to "$work/wrangler-workers" \
      --var "ENGINE_URL:http://127.0.0.1:$engine_port" \
      --var "PUBLIC_URL:http://127.0.0.1:$workers_port" \
      --var "BETTER_AUTH_SECRET:$secret" \
      --var "ALLOW_SIGNUP:1" \
      --var "ALLOW_DEV_SESSIONS:1" \
      --var "FIRST_ADMIN:dev" \
      --var "ACCOUNT_NAME:SHIROKUMA" \
      --var "ADMIN_USER:ADMIN" \
      --var "AI_ROUTE_JSON:$route_workers" \
      --var "AI_API_TOKEN:$dummy_token" \
      --var "AI_DAILY_BUDGET_MICROS:1000000" \
      --var "AI_DEFAULT_MODELS_JSON:$defaults_json"
  ) >"$work/workers.log" 2>&1 &
  workers_pid=$!
  track "$workers_pid"
  wait_for "http://127.0.0.1:$workers_port/healthz" "workers edge"
}

start_native() {
  (
    cd "$root/apps/edge"
    exec env -i PATH="$PATH" HOME="$work/home" TMPDIR="$work/tmp" CI=1 NO_COLOR=1 \
      SHIROKUMA_EDGE_LISTEN="127.0.0.1:$native_port" \
      SHIROKUMA_EDGE_DATA="$work/native-data" \
      ENGINE_URL="http://127.0.0.1:$engine_port" \
      PUBLIC_URL="http://127.0.0.1:$native_port" \
      BETTER_AUTH_SECRET="$secret" \
      ALLOW_SIGNUP=1 \
      ALLOW_DEV_SESSIONS=1 FIRST_ADMIN=dev ACCOUNT_NAME=SHIROKUMA ADMIN_USER=ADMIN \
      AI_ROUTE_JSON="$route_native" AI_API_TOKEN="$dummy_token" \
      AI_DAILY_BUDGET_MICROS=1000000 AI_DEFAULT_MODELS_JSON="$defaults_json" \
      node dist/node-server.mjs
  ) >"$work/native.log" 2>&1 &
  native_pid=$!
  track "$native_pid"
  wait_for "http://127.0.0.1:$native_port/healthz" "native edge"
}

run_probe() {
  local target="$1" port="$2" mock_port="$3"
  env -i PATH="$PATH" HOME="$work/home" TMPDIR="$work/tmp" \
    LH_VECTOR_BENCH="${LH_VECTOR_BENCH:-0}" \
    node "$root/apps/edge/test/ai-sql-contract.mjs" run \
    --target "$target" --port "$port" --mock-port "$mock_port"
}

run_mcp_safeguards() {
  local target="$1" port="$2" mock_port="$3"
  env -i PATH="$PATH" HOME="$work/home" TMPDIR="$work/tmp" \
    SHIROKUMA_EDGE_URL="http://127.0.0.1:$port" \
    node "$root/apps/edge/dist/mcp-safeguards-contract.mjs" \
    --target "$target" --port "$port" --mock-port "$mock_port"
}

start_workers
run_probe workers "$workers_port" "$mock_workers_port"
run_mcp_safeguards workers "$workers_port" "$mock_workers_port"
stop_pid "$workers_pid"
workers_pid=""

start_native
run_probe native "$native_port" "$mock_native_port"
run_mcp_safeguards native "$native_port" "$mock_native_port"
stop_pid "$native_pid"
native_pid=""

echo "OK: AI SQL contracts passed on Workers and native edges"
