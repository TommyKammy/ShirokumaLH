#!/usr/bin/env bash
# Stage 3D-03 local previous-version update test (Native Node and Wrangler dev).
#
# Uses the fixed isolated local real engine endpoints only:
#   Lakekeeper http://localhost:38181/catalog
#   SeaweedFS  http://localhost:38333
# with the fixed local development warehouse "shirokuma", synthetic SQL objects,
# loopback listeners, generated per-run synthetic secrets and a dedicated
# temporary work directory. It does not read .env/.dev.vars, print secrets,
# contact external networks or operate production services.
#
# The previous source root is required. It must be a built 3C source tree with
# node_modules, apps/edge/dist/node-server.mjs, apps/edge/wasm/core.wasm,
# apps/web/dist, apps/edge/src/index.ts, apps/edge/migrations and an executable
# target/debug/shirokuma-server present.
#
# For each target (native and workers) the harness:
#   starts the previous engine and edge and prepares real SQL synthetic tables
#   with the previous version, stops the previous edge and engine and
#   cold-backs up the stopped edge state into a dedicated temporary directory,
#   starts the current engine and edge on the same state and verifies it,
#   resumes writes, restores the cold backup into an empty destination, compares
#   the resumed source with the restored backup, replays only the added
#   rows/role/grants twice and verifies no double application, separately checks
#   that a real SQL UPDATE/DELETE mixture is rejected by the same add-only guard
#   before replay and leaves rows unchanged, then removes only its own synthetic
#   database/warehouse, processes and temp directories. Both engine hashes and
#   the previous-write/previous-stopped/current-restart stages are recorded;
#   identical previous/current engine binaries are allowed.
# Physical Iceberg transfer remains the separate 3B restore verification.
#
# Usage:
#   bash scripts/stage3d-upgrade.sh --previous <previous-source-root> [--prebuilt]
#
#   --previous <dir>   built previous source root with executable
#                      target/debug/shirokuma-server (required, different root)
#   --prebuilt         reuse target/debug/shirokuma-server, apps/edge/dist/node-server.mjs,
#                      apps/edge/wasm/core.wasm and apps/web/dist instead of building
#   -h, --help         show this help
#
#   SHIROKUMA_3D_PREBUILT=1 is equivalent to --prebuilt (0 or 1 only).
#
# Exit codes: 0 pass, 1 verification/cleanup failure, 2 usage/prerequisite error.
set -euo pipefail
umask 077

root="$(cd "$(dirname "$0")/.." && pwd)"

usage() {
  awk 'NR == 1 { next } /^# ?/ { sub(/^# ?/, ""); print; next } { exit }' "$0"
}

previous=""
prebuilt=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --previous)
      if [[ $# -lt 2 || -z "$2" || "$2" == --* ]]; then
        echo "NG: --previous requires a directory argument" >&2
        exit 2
      fi
      if [[ -n "$previous" ]]; then
        echo "NG: --previous was given more than once" >&2
        exit 2
      fi
      previous="$2"
      shift 2
      ;;
    --prebuilt)
      prebuilt=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "NG: unknown argument: $1 (expected --previous <dir>, --prebuilt or --help)" >&2
      exit 2
      ;;
  esac
done

env_prebuilt="${SHIROKUMA_3D_PREBUILT:-0}"
case "$env_prebuilt" in
  0|1) ;;
  *)
    echo "NG: invalid SHIROKUMA_3D_PREBUILT: $env_prebuilt (expected 0 or 1)" >&2
    exit 2
    ;;
esac
if [[ "$env_prebuilt" == 1 ]]; then prebuilt=1; fi

if [[ -z "$previous" ]]; then
  echo "NG: --previous <previous-source-root> is required" >&2
  usage >&2
  exit 2
fi

case "$previous" in
  /*) ;;
  *) previous="$PWD/$previous" ;;
esac
if [[ ! -d "$previous" ]]; then
  echo "NG: --previous must be a directory: $previous" >&2
  exit 2
fi
previous="$(cd "$previous" && pwd -P)"

for required_file in \
  apps/edge/dist/node-server.mjs \
  apps/edge/wasm/core.wasm \
  apps/edge/src/index.ts \
  target/debug/shirokuma-server; do
  if [[ ! -s "$previous/$required_file" ]]; then
    echo "NG: previous root is missing nonempty $required_file" >&2
    exit 2
  fi
done
if [[ ! -x "$previous/target/debug/shirokuma-server" ]]; then
  echo "NG: previous root target/debug/shirokuma-server is not executable" >&2
  exit 2
fi
for required_dir in apps/web/dist apps/edge/migrations; do
  if [[ ! -d "$previous/$required_dir" ]]; then
    echo "NG: previous root is missing $required_dir" >&2
    exit 2
  fi
done
if [[ ! -d "$previous/node_modules" && ! -d "$previous/apps/edge/node_modules" ]]; then
  echo "NG: previous root is missing node_modules" >&2
  exit 2
fi
if [[ ! -s "$previous/apps/edge/node_modules/wrangler/bin/wrangler.js" &&
      ! -s "$previous/node_modules/wrangler/bin/wrangler.js" ]]; then
  echo "NG: previous root is missing wrangler in node_modules" >&2
  exit 2
fi

cd "$root"
if [[ "$prebuilt" == 0 ]]; then
  echo "== stage3d-upgrade: build current artifacts" >&2
  apps/edge/scripts/build-core.sh >/dev/null
  pnpm --filter @shirokumalh/edge build:node >/dev/null
  cargo build -p shirokuma-server --quiet
fi

exec node "$root/scripts/stage3d-upgrade.mjs" --previous "$previous"
