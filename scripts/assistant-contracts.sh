#!/usr/bin/env bash
# Local-only Stage 2-24 workbench assistant contract integration on both local targets.
# Optional:
#   CHROME_PATH=<chromium executable>       use a specific local browser
#   ASSISTANT_SCREENSHOT_DIR=<local temp>   save wide/narrow/disabled screenshots
# Uses deploy/native/env.sh local S3+catalog, prebuilt or newly built local
# artifacts, private temp dirs, fixed loopback 127.0.0.1 ports distinct from
# contracts.sh/gc-contracts.sh/ai-sql-contracts.sh, a shared engine, and inline
# local OpenAI mocks. No production config, external calls, credentials, or
# unrelated changes.
set -euo pipefail
umask 077
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"
source deploy/native/env.sh
if [[ "$SHIROKUMA_S3_ENDPOINT" != "http://localhost:8333" || "$SHIROKUMA_CATALOG_URI" != http://localhost:* ]]; then
  echo "NG: local S3/catalog configuration is required" >&2
  exit 2
fi

work="$(mktemp -d "${TMPDIR:-/tmp}/shirokuma-assistant-contracts.XXXXXX")"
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
    echo "NG: assistant contracts failed (exit $rc); local temp logs removed" >&2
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

engine_port=18300
workers_port=8949
native_port=8948
mock_workers_port=18301
mock_native_port=18302
inspector_port=9249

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
  if [[ ! -x "$server" || ! -s "$root/apps/edge/wasm/core.wasm" || ! -s "$root/apps/edge/dist/node-server.mjs" || ! -s "$root/apps/web/dist/index.html" || ! -s "$root/apps/web/dist/workbench.js" || ! -s "$root/apps/web/dist/workbench.css" ]]; then
    echo "NG: SHIROKUMA_GC_PREBUILT=1 requires executable target/debug/shirokuma-server, nonempty apps/edge/wasm/core.wasm, apps/edge/dist/node-server.mjs, apps/web/dist/index.html, apps/web/dist/workbench.js and apps/web/dist/workbench.css" >&2
    exit 1
  fi
else
  apps/edge/scripts/build-core.sh >/dev/null
  pnpm --dir apps/edge build:node >/dev/null
  cargo build --offline --quiet -p shirokuma-server
fi

secret="$(openssl rand -hex 32)"
dummy_token="local-assistant-contract-$(openssl rand -hex 18)"
route_json_for() {
  node -e '
    const port = process.argv[1];
    process.stdout.write(JSON.stringify({
      id: "assistant-route",
      version: "assistant-v1",
      provider: "openai",
      logsDisabled: true,
      cacheDisabled: true,
      retriesDisabled: true,
      timeoutMs: 6000,
      origin: "http://127.0.0.1:" + port,
      models: [{
        name: "assistant-chat",
        purposes: ["ASSISTANT"],
        fields: ["objectName", "columnNames", "columnTypes", "text", "errorCode", "queryShape"],
        inputTokenLimit: 65536,
        maxTokens: 4096,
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
    node "$root/apps/web/test/assistant-contract.mjs" mock \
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
      --assets ../web/dist \
      --persist-to "$work/wrangler-workers" \
      --var "ENGINE_URL:http://127.0.0.1:$engine_port" \
      --var "PUBLIC_URL:http://127.0.0.1:$workers_port" \
      --var "BETTER_AUTH_SECRET:$secret" \
      --var "ALLOW_DEV_SESSIONS:1" \
      --var "FIRST_ADMIN:dev" \
      --var "ACCOUNT_NAME:SHIROKUMA" \
      --var "ADMIN_USER:ADMIN" \
      --var "AI_ROUTE_JSON:$route_workers" \
      --var "AI_API_TOKEN:$dummy_token" \
      --var "AI_DAILY_BUDGET_MICROS:1000000"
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
      ALLOW_DEV_SESSIONS=1 FIRST_ADMIN=dev ACCOUNT_NAME=SHIROKUMA ADMIN_USER=ADMIN \
      AI_ROUTE_JSON="$route_native" AI_API_TOKEN="$dummy_token" \
      AI_DAILY_BUDGET_MICROS=1000000 \
      node dist/node-server.mjs
  ) >"$work/native.log" 2>&1 &
  native_pid=$!
  track "$native_pid"
  wait_for "http://127.0.0.1:$native_port/healthz" "native edge"
}

run_probe() {
  local target="$1" port="$2" mock_port="$3"
  local extra=()
  if [[ -n "${CHROME_PATH:-}" ]]; then extra+=("CHROME_PATH=$CHROME_PATH"); fi
  if [[ -n "${PLAYWRIGHT_BROWSERS_PATH:-}" ]]; then extra+=("PLAYWRIGHT_BROWSERS_PATH=$PLAYWRIGHT_BROWSERS_PATH"); fi
  if [[ -n "${ASSISTANT_SCREENSHOT_DIR:-}" ]]; then extra+=("ASSISTANT_SCREENSHOT_DIR=$ASSISTANT_SCREENSHOT_DIR"); fi
  # Keep only HOME for Playwright's local browser cache lookup; app/browser
  # persistence still uses the private temp directories and ephemeral profile.
  env -i PATH="$PATH" HOME="${HOME:-$work/home}" TMPDIR="$work/tmp" \
    ${extra[@]+"${extra[@]}"} \
    node "$root/apps/web/test/assistant-contract.mjs" run \
    --target "$target" --port "$port" --mock-port "$mock_port"
}

start_workers
run_probe workers "$workers_port" "$mock_workers_port"
stop_pid "$workers_pid"
workers_pid=""

start_native
run_probe native "$native_port" "$mock_native_port"
stop_pid "$native_pid"
native_pid=""

echo "OK: assistant contracts passed on Workers and native edges"
