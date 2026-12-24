#!/usr/bin/env bash
# Stage 2-21 AI contract regression on both local targets:
# - actual AccountService with native Node SQLite edge
# - actual AccountService inside Wrangler local AccountDO
# Uses isolated temp dirs, dynamic localhost-only ports, ephemeral synthetic keys,
# a local 127.0.0.1 OpenAI-compatible mock, and fixed test actions only.
# No real warehouse, cloud account, provider, or user environment credentials.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

work="$(mktemp -d "${TMPDIR:-/tmp}/shirokuma-ai-contracts.XXXXXX")"
chmod 700 "$work"
mkdir -p "$work/home/.config" "$work/tmp" "$work/wrangler"
pids=()
workers_pid=""
native_pid=""

cleanup() {
  local rc="${1:-$?}"
  trap - EXIT INT TERM
  if [ -n "${workers_pid:-}" ]; then kill "$workers_pid" 2>/dev/null || true; fi
  if [ -n "${native_pid:-}" ]; then kill "$native_pid" 2>/dev/null || true; fi
  for pid in ${pids[@]+"${pids[@]}"}; do
    kill "$pid" 2>/dev/null || true
  done
  wait 2>/dev/null || true
  rm -rf "$work" || true
  if [ "$rc" -ne 0 ]; then
    echo "NG: AI contracts failed (exit $rc); local temp logs removed without dumping secrets" >&2
  fi
  exit "$rc"
}
trap 'cleanup $?' EXIT
trap 'cleanup 130' INT
trap 'cleanup 143' TERM

wait_for() {
  local url="$1" name="$2"
  for _ in $(seq 1 120); do
    if curl -fsS --max-time 1 "$url" >/dev/null 2>&1; then return 0; fi
    sleep 0.5
  done
  echo "NG: $name did not become ready ($url)" >&2
  return 1
}

free_port() {
  node -e 'const net=require("node:net");const s=net.createServer();s.on("error",()=>process.exit(1));s.listen(0,"127.0.0.1",()=>{const p=s.address().port;s.close(()=>console.log(p));});'
}

stop_edges() {
  if [ -n "${workers_pid:-}" ]; then
    kill "$workers_pid" 2>/dev/null || true
    wait "$workers_pid" 2>/dev/null || true
    workers_pid=""
  fi
  if [ -n "${native_pid:-}" ]; then
    kill "$native_pid" 2>/dev/null || true
    wait "$native_pid" 2>/dev/null || true
    native_pid=""
  fi
}

route_json_for() {
  node -e '
    const port = process.argv[1];
    process.stdout.write(JSON.stringify({
      id: "ai-contract-route",
      version: "contract-v1",
      provider: "openai",
      logsDisabled: true,
      cacheDisabled: true,
      retriesDisabled: true,
      timeoutMs: 5000,
      origin: "http://127.0.0.1:" + port,
      models: [{
        name: "contract-complete-v1",
        purposes: ["COMPLETE"],
        fields: ["text"],
        inputTokenLimit: 1000,
        maxTokens: 1000,
        inputMicrosPerMillion: 1000,
        outputMicrosPerMillion: 1000,
      }],
    }));
  ' "$1"
}

mock_workers_port="$(free_port)"
mock_native_port="$(free_port)"
workers_port="$(free_port)"
native_port="$(free_port)"
inspector_port="$(free_port)"

dummy_token="local-ai-contract-$(openssl rand -hex 18)"
secret="$(openssl rand -hex 32)"
contract_key="$(openssl rand -hex 24)"
route_workers="$(route_json_for "$mock_workers_port")"
route_native="$(route_json_for "$mock_native_port")"

echo "== local OpenAI-compatible mock servers"
env -i PATH="$PATH" HOME="$work/home" TMPDIR="$work/tmp" \
  node apps/edge/test/ai-contract/mock-openai.mjs --port "$mock_workers_port" \
  --token "$dummy_token" --model contract-complete-v1 --hold-ms 350 \
  >"$work/mock-workers.log" 2>&1 &
pids+=($!)
env -i PATH="$PATH" HOME="$work/home" TMPDIR="$work/tmp" \
  node apps/edge/test/ai-contract/mock-openai.mjs --port "$mock_native_port" \
  --token "$dummy_token" --model contract-complete-v1 --hold-ms 350 \
  >"$work/mock-native.log" 2>&1 &
pids+=($!)
wait_for "http://127.0.0.1:$mock_workers_port/__stats" "workers mock"
wait_for "http://127.0.0.1:$mock_native_port/__stats" "native mock"

echo "== build core"
apps/edge/scripts/build-core.sh >/dev/null

echo "== bundle native test entry"
ln -sfn "$root/apps/edge/node_modules" "$work/node_modules"
pnpm --dir "$root/apps/edge" exec esbuild test/ai-contract/native.ts \
  --bundle --platform=node --format=esm --packages=external \
  --outfile="$work/ai-contract-native.mjs" >/dev/null

# Isolated Wrangler config: no .dev.vars, no user config, no cloud bindings.
worker_main="$root/apps/edge/test/ai-contract/worker.ts"
migrations_dir="$root/apps/edge/migrations"
cat >"$work/wrangler.jsonc" <<EOF
{
  "name": "shirokumalh-ai-contract-edge",
  "main": "$worker_main",
  "compatibility_date": "2026-11-01",
  "compatibility_flags": ["nodejs_compat"],
  "preview_urls": false,
  "limits": { "cpu_ms": 10000 },
  "r2_buckets": [{ "binding": "RESULTS", "bucket_name": "shirokumalh-ai-contract-results" }],
  "d1_databases": [{
    "binding": "DB",
    "database_name": "shirokumalh-ai-contract-auth",
    "database_id": "00000000-0000-0000-0000-000000000021",
    "migrations_dir": "$migrations_dir"
  }],
  "durable_objects": { "bindings": [{ "name": "ACCOUNT", "class_name": "AccountDO" }] },
  "migrations": [{ "tag": "v1", "new_sqlite_classes": ["AccountDO"] }],
  "env": {
    "dev": {
      "vars": {
        "PUBLIC_URL": "https://ai-contract.invalid",
        "ALLOW_SIGNUP": "0",
        "ALLOW_DEV_SESSIONS": "1",
        "FIRST_ADMIN": "dev",
        "ACCOUNT_NAME": "SHIROKUMA",
        "ADMIN_USER": "ADMIN"
      },
      "r2_buckets": [{ "binding": "RESULTS", "bucket_name": "shirokumalh-ai-contract-results-dev" }],
      "d1_databases": [{
        "binding": "DB",
        "database_name": "shirokumalh-ai-contract-auth-dev",
        "database_id": "00000000-0000-0000-0000-000000000022",
        "migrations_dir": "$migrations_dir"
      }],
      "durable_objects": { "bindings": [{ "name": "ACCOUNT", "class_name": "AccountDO" }] }
    }
  }
}
EOF

echo "== apply local D1 migrations"
(
  cd "$work"
  exec env -i PATH="$PATH" HOME="$work/home" TMPDIR="$work/tmp" \
    XDG_CONFIG_HOME="$work/home/.config" CI=1 NO_COLOR=1 WRANGLER_SEND_METRICS=false \
    node "$root/apps/edge/node_modules/wrangler/bin/wrangler.js" d1 migrations apply \
      shirokumalh-ai-contract-auth-dev --local --env dev \
      --config "$work/wrangler.jsonc" --persist-to "$work/wrangler"
) >"$work/d1.log" 2>&1

start_edges() {
  local suffix="$1"
  echo "== native edge on 127.0.0.1:$native_port ($suffix)"
  (
    cd "$root/apps/edge"
    exec env -i PATH="$PATH" HOME="$work/home" TMPDIR="$work/tmp" CI=1 NO_COLOR=1 \
      PUBLIC_URL="http://localhost:$native_port" \
      SHIROKUMA_EDGE_DATA="$work/native-data" \
      BETTER_AUTH_SECRET="$secret" \
      ENGINE_URL="http://127.0.0.1:1" \
      AI_ROUTE_JSON="$route_native" \
      AI_API_TOKEN="$dummy_token" \
      AI_DAILY_BUDGET_MICROS="8" \
      AI_CONTRACT_KEY="$contract_key" \
      node "$work/ai-contract-native.mjs"
  ) >"$work/native-$suffix.log" 2>&1 &
  native_pid=$!
  pids+=("$native_pid")
  wait_for "http://127.0.0.1:$native_port/healthz" "native edge"

  echo "== Workers edge on 127.0.0.1:$workers_port ($suffix)"
  (
    cd "$work"
    exec env -i PATH="$PATH" HOME="$work/home" TMPDIR="$work/tmp" \
      XDG_CONFIG_HOME="$work/home/.config" CI=1 NO_COLOR=1 WRANGLER_SEND_METRICS=false \
      node "$root/apps/edge/node_modules/wrangler/bin/wrangler.js" dev \
        --config "$work/wrangler.jsonc" --env dev \
        --ip 127.0.0.1 --port "$workers_port" --inspector-port "$inspector_port" \
        --persist-to "$work/wrangler" \
        --var "PUBLIC_URL:http://localhost:$workers_port" \
        --var "BETTER_AUTH_SECRET:$secret" \
        --var "ALLOW_SIGNUP:0" \
        --var "ALLOW_DEV_SESSIONS:1" \
        --var "FIRST_ADMIN:dev" \
        --var "ACCOUNT_NAME:SHIROKUMA" \
        --var "ADMIN_USER:ADMIN" \
        --var "ENGINE_URL:http://127.0.0.1:1" \
        --var "AI_ROUTE_JSON:$route_workers" \
        --var "AI_API_TOKEN:$dummy_token" \
        --var "AI_DAILY_BUDGET_MICROS:8" \
        --var "AI_CONTRACT_KEY:$contract_key"
  ) >"$work/workers-$suffix.log" 2>&1 &
  workers_pid=$!
  pids+=("$workers_pid")
  wait_for "http://127.0.0.1:$workers_port/healthz" "Workers edge"
}

run_probe() {
  node apps/edge/test/ai-contract/probe.mjs "$1" "$contract_key" \
    "$workers_port" "$native_port" "$mock_workers_port" "$mock_native_port"
}

start_edges main
run_probe run
stop_edges

start_edges restart
run_probe restart
stop_edges

echo "OK: AI contracts passed on Workers and native edges"
