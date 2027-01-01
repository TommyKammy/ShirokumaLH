#!/usr/bin/env bash
# Source preview validation. Each demo owns its own temporary Docker project.
set -euo pipefail
cd "$(dirname "$0")/.."
require_version() {
  if [[ "$1" != "$2" ]]; then
    echo "Expected $2, found $1" >&2
    exit 1
  fi
}
host=$(uname -sm)
if [[ ( "$host" == "Darwin arm64" || "$host" == "Linux x86_64" ) && $# == 0 ]]; then
  require_version "$(rustc --version | cut -d' ' -f2)" 1.97.1
elif [[ "$host" == "Linux aarch64" && $# == 1 && "${1:-}" == --runtime-only ]]; then
  echo "Runtime only. Source build and artifact provenance are unchecked."
  for file in target/release/shirokuma-server apps/edge/wasm/core.wasm apps/edge/dist/node-server.mjs; do
    if [[ ! -f "$file" || ! -s "$file" || ! -r "$file" ]]; then
      echo "Missing or unreadable runtime artifact: $file" >&2; exit 1
    fi
  done
  if [[ ! -x target/release/shirokuma-server ]]; then
    echo "Not executable: target/release/shirokuma-server" >&2; exit 1
  fi
else
  echo "Expected Darwin arm64 or Linux x86_64 without arguments or Linux aarch64 with --runtime-only (found $host)" >&2
  exit 2
fi
require_version "$(node -v)" v26.13.0
require_version "$(pnpm -v)" 12.23.0
require_version "$(uv -V | cut -d' ' -f2)" 0.9.28
unset VIRTUAL_ENV PYTHONPATH PYTHONHOME
export PYTHONNOUSERSITE=1
export QUICKSTART_LOCKED=1
if [[ $# == 0 ]]; then
  bash scripts/quickstart.sh build
fi
venv=$(mktemp -d "$PWD/target/preview-bi.XXXXXXXX")
cleanup() {
  trap '' INT TERM
  rm -rf "$venv"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
uv venv --python 3.11.14 "$venv/py"
export SUPERSET_PYTHON="$venv/py/bin/python"
uv pip sync --python "$SUPERSET_PYTHON" samples/quickstart/locks/superset.txt
uv pip install --python "$SUPERSET_PYTHON" --no-deps --no-build-isolation --offline clients/bi
uv pip check --python "$SUPERSET_PYTHON"
"$SUPERSET_PYTHON" -I -B scripts/preview_env.py superset
for mode in demo-test demo-python demo-dbt demo-bi demo-numeric demo-generation; do
  bash scripts/quickstart.sh "$mode"
  echo "PASS preview $mode"
done
