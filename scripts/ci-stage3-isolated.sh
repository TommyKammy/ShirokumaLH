#!/usr/bin/env bash
# Stage 3 isolated-stack integration runner.
#
# Starts a dedicated Compose project (PostgreSQL, Lakekeeper, SeaweedFS) with
# the host ports required by scripts/stage3b-catalog.test.mjs
# (127.0.0.1:28181 and 127.0.0.1:28333; the same endpoints as restore checks).
# It never reuses an existing project, named volume or development stack, and
# removes the project with `down -v` on both success and failure.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

work="$(mktemp -d)"
project="lh3ci-$(openssl rand -hex 6)"
compose="$work/compose.yaml"
started=0
state=missing
code=1

cleanup() {
  local status=$?
  trap - EXIT INT TERM
  if [[ "$started" == 1 ]]; then
    if [[ "$status" != 0 ]]; then
      docker compose -p "$project" -f "$compose" logs --no-color 2>/dev/null | tail -120 >&2 || true
    fi
    docker compose -p "$project" -f "$compose" down -v --remove-orphans >/dev/null 2>&1 || true
  fi
  rm -rf "$work"
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

port_in_use() {
  node -e 'const net = require("node:net");
    const port = Number(process.argv[1]);
    const server = net.createServer();
    server.once("error", () => process.exit(0));
    server.listen(port, "127.0.0.1", () => server.close(() => process.exit(1)));' "$1"
}
for port in 28181 28333; do
  if port_in_use "$port"; then
    echo "NG: isolated stack port $port is already in use" >&2
    exit 1
  fi
done

# Same isolated-stack transform as docs/measurements/stage-3b-local/README.md.
sed -e 's/"8333:8333"/"127.0.0.1:28333:8333"/' \
  -e 's/"8181:8181"/"127.0.0.1:28181:8181"/' \
  -e 's/1024"/32", "-volume.max=1000"/' \
  -e "s|\./s3.json:|$root/deploy/native/s3.json:|" \
  -e "s|\./setup-lakekeeper.sh:|$root/deploy/native/setup-lakekeeper.sh:|" \
  deploy/native/compose.yaml > "$compose"

started=1
docker compose -p "$project" -f "$compose" up -d
for _ in $(seq 1 180); do
  line="$(docker compose -p "$project" -f "$compose" ps -a --format '{{.State}} {{.ExitCode}}' lakekeeper-setup || echo 'missing 1')"
  read -r state code <<< "$line"
  if [[ "$state" == "exited" ]]; then
    if [[ "$code" == "0" ]]; then
      break
    fi
    echo "NG: isolated lakekeeper-setup exited with $code" >&2
    exit 1
  fi
  sleep 1
done
if [[ "$state" != "exited" || "$code" != "0" ]]; then
  echo "NG: timed out waiting for isolated lakekeeper-setup" >&2
  exit 1
fi

ready=0
for _ in $(seq 1 60); do
  if curl -fsS "http://localhost:28181/management/v1/warehouse" >/dev/null 2>&1 \
    && curl -sS -o /dev/null "http://localhost:28333/" 2>/dev/null; then
    ready=1
    break
  fi
  sleep 1
done
if [[ "$ready" != 1 ]]; then
  echo "NG: isolated Lakekeeper/SeaweedFS did not become ready" >&2
  exit 1
fi

node scripts/ci-stage3-run.mjs node isolated --min-tests 2
