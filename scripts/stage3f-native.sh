#!/usr/bin/env bash
# Local development stack only. Run after building shirokuma-server and the Node edge.
set -euo pipefail
cd "$(dirname "$0")/.."
work=$(mktemp -d)
pids=()
cleanup() {
  # Bash 3.2 treats an empty array as unset under nounset.
  for pid in ${pids[@]+"${pids[@]}"}; do kill "$pid" 2>/dev/null || true; done
  wait || true
  rm -rf "$work"
}
trap cleanup EXIT
start() {
  local name=$1 port=$2
  shift 2
  ( "$@" ) >"$work/$name.log" 2>&1 &
  local pid=$!
  pids+=("$pid")
  for _ in {1..120}; do
    kill -0 "$pid" 2>/dev/null || break
    if curl --noproxy '*' -fsS "http://127.0.0.1:$port/healthz" >/dev/null 2>&1; then
      kill -0 "$pid"
      return
    fi
    sleep 1
  done
  echo "$name failed to start locally on $port" >&2
  return 1
}
# Reserve distinct ephemeral port numbers before starting the children.
read -r engine edge < <(python3 - <<'PY'
import socket
with socket.socket() as a, socket.socket() as b:
    for s in (a, b):
        s.bind(("127.0.0.1", 0))
    print(a.getsockname()[1], b.getsockname()[1])
PY
)
run_engine() {
  source deploy/native/env.sh
  [[ "$SHIROKUMA_CATALOG_URI" == http://localhost:8181/catalog &&
     "$SHIROKUMA_S3_ENDPOINT" == http://localhost:8333 ]]
  exec env SHIROKUMA_LISTEN="127.0.0.1:$engine" "${CARGO_TARGET_DIR:-target}/debug/shirokuma-server"
}
start engine "$engine" run_engine
run_edge() {
  cd apps/edge
  exec env ENGINE_COMMAND="" ENGINE_URL="http://127.0.0.1:$engine" \
  PUBLIC_URL="http://localhost:$edge" SHIROKUMA_EDGE_LISTEN="127.0.0.1:$edge" \
  SHIROKUMA_EDGE_DATA="$work/data" BETTER_AUTH_SECRET="$(openssl rand -hex 32)" \
  ALLOW_DEV_SESSIONS=1 FIRST_ADMIN=dev ALLOW_SIGNUP=1 \
  node dist/node-server.mjs
}
start edge "$edge" run_edge
LH_ENGINE_PID="${pids[0]}" LH_EDGE_PID="${pids[1]}" \
  PYTHONPATH=clients/python:clients/bi/tests python3 -B scripts/stage3f-native.py "$edge" "$@"
