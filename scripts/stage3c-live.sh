#!/usr/bin/env bash
# 3C local live integration harness (docs/plans/stage-3.md 3C).
#
# Starts one shared real engine (crates/server), the native Node edge and a
# Wrangler dev edge in a fresh temporary directory on dedicated local ports.
# It uses only the fixed local development Lakekeeper/SeaweedFS from
# deploy/native/env.sh (localhost) and creates a uniquely named synthetic
# database/warehouse/roles/users/policies/PATs per target. No production
# configuration, credentials or external services are used.
#
# Usage:
#   bash scripts/stage3c-live.sh [--prebuilt]
#
#   --prebuilt (or SHIROKUMA_3C_PREBUILT=1) reuses the existing
#   target/debug/shirokuma-server, apps/edge/wasm/core.wasm and
#   apps/edge/dist/node-server.mjs instead of rebuilding them.
#
# External-client hook:
#   SHIROKUMA_3C_HOOK=/path/to/command bash scripts/stage3c-live.sh --prebuilt
#   For each target, after the built-in checks pass and before the synthetic
#   database is dropped, the executable is called with:
#     LH_URL, LH_TARGET=native|workers, LH_PAT, LH_PAT2,
#     LH_ADMIN_TOKEN, LH_TABLE (fully qualified synthetic table),
#     LH_ROLE_A, LH_ROLE_B (roles targeted by LH_PAT/LH_PAT2),
#     LH_USER_A_TOKEN (user A interactive SQL session token)
#   Both PATs can SELECT LH_TABLE with the user's default warehouse.
#   Built-in checks always run when the hook is set.
#
# Isolated local test stack:
#   SHIROKUMA_3C_ISOLATED=1 switches both the Lakekeeper catalog URI and the
#   SeaweedFS S3 endpoint to the fixed local test stack:
#     http://localhost:38181/catalog and http://localhost:38333.
#
# Ports (overridable):
#   SHIROKUMA_3C_ENGINE_PORT  default 18480
#   SHIROKUMA_3C_WORKERS_PORT default 8949
#   SHIROKUMA_3C_NATIVE_PORT  default 8948
#
# Test-only synthetic secrets (BETTER_AUTH_SECRET, SETUP_TOKEN, passwords,
# session tokens, PATs) are generated per run and are not printed. All child
# processes and the temporary directory are removed on exit (trap).
set -euo pipefail
umask 077

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

usage() {
  awk 'NR == 1 { next } /^# ?/ { sub(/^# ?/, ""); print; next } { exit }' "$0"
}

prebuilt=0
for arg in "$@"; do
  case "$arg" in
    --prebuilt)
      prebuilt=1
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "NG: unknown argument: $arg (expected --prebuilt or --help)" >&2
      exit 2
      ;;
  esac
done

env_prebuilt="${SHIROKUMA_3C_PREBUILT:-0}"
case "$env_prebuilt" in
  0|1) ;;
  *)
    echo "NG: invalid SHIROKUMA_3C_PREBUILT: $env_prebuilt (expected 0 or 1)" >&2
    exit 2
    ;;
esac
if [[ "$env_prebuilt" == 1 ]]; then prebuilt=1; fi

env_isolated="${SHIROKUMA_3C_ISOLATED:-0}"
case "$env_isolated" in
  0|1) ;;
  *)
    echo "NG: invalid SHIROKUMA_3C_ISOLATED: $env_isolated (expected 0 or 1)" >&2
    exit 2
    ;;
esac
isolated="$env_isolated"

if [[ -n "${SHIROKUMA_3C_HOOK:-}" ]]; then
  case "$SHIROKUMA_3C_HOOK" in
    /*) hook_path="$SHIROKUMA_3C_HOOK" ;;
    *) hook_path="$root/$SHIROKUMA_3C_HOOK" ;;
  esac
  if [[ ! -f "$hook_path" || ! -x "$hook_path" ]]; then
    echo "NG: SHIROKUMA_3C_HOOK must be an executable file: $SHIROKUMA_3C_HOOK" >&2
    exit 1
  fi
fi

engine_port="${SHIROKUMA_3C_ENGINE_PORT:-18480}"
workers_port="${SHIROKUMA_3C_WORKERS_PORT:-8949}"
native_port="${SHIROKUMA_3C_NATIVE_PORT:-8948}"
validate_port() {
  local name="$1" value="$2"
  if [[ ! "$value" =~ ^[0-9]+$ ]] || (( value < 1 || value > 65535 )); then
    echo "NG: $name must be an integer port from 1 to 65535" >&2
    exit 2
  fi
}
validate_port SHIROKUMA_3C_ENGINE_PORT "$engine_port"
validate_port SHIROKUMA_3C_WORKERS_PORT "$workers_port"
validate_port SHIROKUMA_3C_NATIVE_PORT "$native_port"
if [[ "$engine_port" == "$workers_port" || "$engine_port" == "$native_port" || "$workers_port" == "$native_port" ]]; then
  echo "NG: engine, workers and native ports must be distinct" >&2
  exit 2
fi

# Validate the fixed local development services without reading or printing
# the environment file's values.
if ! (
  set -euo pipefail
  source deploy/native/env.sh
  if [[ "$isolated" == 1 ]]; then
    SHIROKUMA_CATALOG_URI="http://localhost:38181/catalog"
    SHIROKUMA_S3_ENDPOINT="http://localhost:38333"
  fi
  case "${SHIROKUMA_CATALOG_URI:-}" in
    http://localhost:*|http://127.0.0.1:*) ;;
    *)
      echo "NG: local Lakekeeper is required (SHIROKUMA_CATALOG_URI must be localhost)" >&2
      exit 1
      ;;
  esac
  case "${SHIROKUMA_S3_ENDPOINT:-}" in
    http://localhost:*|http://127.0.0.1:*) ;;
    *)
      echo "NG: local SeaweedFS is required (SHIROKUMA_S3_ENDPOINT must be localhost)" >&2
      exit 1
      ;;
  esac
); then
  echo "NG: local development environment (deploy/native/env.sh) is required" >&2
  exit 1
fi

port_in_use() {
  node -e 'const net = require("node:net");
    const port = Number(process.argv[1]);
    const server = net.createServer();
    server.once("error", () => process.exit(0));
    server.listen(port, "127.0.0.1", () => server.close(() => process.exit(1)));' "$1"
}
for spec in "engine:$engine_port" "workers:$workers_port" "native:$native_port"; do
  name="${spec%%:*}"
  port="${spec##*:}"
  if port_in_use "$port"; then
    echo "NG: dedicated $name port $port is already in use" >&2
    exit 1
  fi
done

server="$root/target/debug/shirokuma-server"
node_entry="$root/apps/edge/dist/node-server.mjs"
core_wasm="$root/apps/edge/wasm/core.wasm"
wrangler_bin="$root/apps/edge/node_modules/wrangler/bin/wrangler.js"
auth_migration="$root/apps/edge/migrations/0001_better_auth.sql"

if [[ "$prebuilt" == 1 ]]; then
  if [[ ! -x "$server" || ! -s "$node_entry" || ! -s "$core_wasm" ]]; then
    echo "NG: --prebuilt requires executable target/debug/shirokuma-server, nonempty apps/edge/dist/node-server.mjs and apps/edge/wasm/core.wasm" >&2
    exit 1
  fi
  if [[ ! -f "$wrangler_bin" || ! -f "$auth_migration" ]]; then
    echo "NG: --prebuilt requires installed apps/edge wrangler and migrations" >&2
    exit 1
  fi
  if [[ "$isolated" == 1 ]]; then
    echo "== stage3c live (prebuilt, isolated local test stack)"
  else
    echo "== stage3c live (prebuilt)"
  fi
else
  echo "== build"
  apps/edge/scripts/build-core.sh >/dev/null
  pnpm --filter @shirokumalh/edge build:node >/dev/null
  cargo build -p shirokuma-server --quiet
  if [[ "$isolated" == 1 ]]; then
    echo "== stage3c live (built, isolated local test stack)"
  else
    echo "== stage3c live (built)"
  fi
fi

work="$(mktemp -d)"
secret="$(openssl rand -hex 32)"
setup_token="$(openssl rand -hex 32)"
pids=()

cleanup() {
  local status=$?
  trap - EXIT INT TERM
  local pid
  for pid in ${pids[@]+"${pids[@]}"}; do
    kill "$pid" 2>/dev/null || true
  done
  wait 2>/dev/null || true
  rm -rf "$work"
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

wait_for() {
  local url="$1" name="$2"
  local _
  for _ in $(seq 1 120); do
    if curl -fsS "$url" >/dev/null 2>&1; then return 0; fi
    sleep 1
  done
  echo "NG: $name did not become ready ($url)" >&2
  exit 1
}

redact() {
  sed -E \
    -e "s/${secret}/[redacted]/g" \
    -e "s/${setup_token}/[redacted]/g" \
    -e 's/(Bearer[[:space:]]+)[A-Za-z0-9._~+\/=-]+/\1[redacted]/g'
}

echo "== engine (shared real engine) on 127.0.0.1:$engine_port"
(
  # shellcheck source=/dev/null
  source deploy/native/env.sh
  if [[ "$isolated" == 1 ]]; then
    export SHIROKUMA_CATALOG_URI="http://localhost:38181/catalog"
    export SHIROKUMA_S3_ENDPOINT="http://localhost:38333"
  fi
  SHIROKUMA_LISTEN="127.0.0.1:$engine_port" exec "$server"
) >"$work/engine.log" 2>&1 &
pids+=("$!")
wait_for "http://127.0.0.1:$engine_port/healthz" "engine"

echo "== native edge (Node) on :$native_port"
(
  cd "$root/apps/edge"
  ENGINE_URL="http://127.0.0.1:$engine_port" PUBLIC_URL="http://localhost:$native_port" \
    SHIROKUMA_EDGE_LISTEN="127.0.0.1:$native_port" SHIROKUMA_EDGE_DATA="$work/native-data" \
    BETTER_AUTH_SECRET="$secret" SETUP_TOKEN="$setup_token" \
    ALLOW_SIGNUP=1 ALLOW_DEV_SESSIONS=0 FIRST_ADMIN=setup \
    MAX_RUNNING_INSTANCES=16 DAILY_RUN_SECONDS=86400 STORAGE_LIMIT_BYTES=10737418240 \
    exec node "$node_entry"
) >"$work/native.log" 2>&1 &
pids+=("$!")
wait_for "http://localhost:$native_port/healthz" "native edge"

echo "== Workers edge (wrangler dev local) on :$workers_port"
(
  cd "$root/apps/edge"
  node "$wrangler_bin" d1 migrations apply shirokumalh-auth-dev --local --env dev --persist-to "$work/wrangler" >/dev/null
  exec node "$wrangler_bin" dev --env dev --port "$workers_port" --persist-to "$work/wrangler" \
    --var "ENGINE_URL:http://127.0.0.1:$engine_port" \
    --var "PUBLIC_URL:http://localhost:$workers_port" \
    --var "BETTER_AUTH_SECRET:$secret" \
    --var "SETUP_TOKEN:$setup_token" \
    --var "ALLOW_SIGNUP:1" \
    --var "ALLOW_DEV_SESSIONS:0" \
    --var "FIRST_ADMIN:setup" \
    --var "MAX_RUNNING_INSTANCES:16" \
    --var "DAILY_RUN_SECONDS:86400" \
    --var "STORAGE_LIMIT_BYTES:10737418240"
) >"$work/workers.log" 2>&1 &
pids+=("$!")
wait_for "http://localhost:$workers_port/healthz" "Workers edge"

status=0
LH3C_SETUP_TOKEN="$setup_token" \
LH3C_NATIVE_URL="http://localhost:$native_port" \
LH3C_WORKERS_URL="http://localhost:$workers_port" \
  node "$root/scripts/stage3c-live.mjs" || status=$?

if [[ $status -ne 0 ]]; then
  for log in "$work"/*.log; do
    [[ -f "$log" ]] || continue
    echo "== $(basename "$log") (tail, redacted)" >&2
    tail -60 "$log" | redact >&2 || true
  done
fi
exit "$status"
