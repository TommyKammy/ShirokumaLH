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
case "$(uname -sm)" in
  "Darwin arm64"|"Linux aarch64") ;;
  *) echo "Unsupported preview host" >&2; exit 2 ;;
esac
if [[ $# == 0 ]]; then
  require_version "$(rustc --version | cut -d' ' -f2)" 1.97.1
elif [[ $# != 1 || "$1" != --runtime-only ]]; then
  echo "usage: $0 [--runtime-only]" >&2; exit 2
fi
require_version "$(node -v)" v26.13.0
require_version "$(pnpm -v)" 12.23.0
require_version "$(uv -V | cut -d' ' -f2)" 0.9.28
unset VIRTUAL_ENV PYTHONPATH PYTHONHOME
export PYTHONNOUSERSITE=1
export QUICKSTART_LOCKED=1
if [[ $# == 0 ]]; then
  bash scripts/quickstart.sh build
else
  echo "Runtime only. Source build and artifact provenance are unchecked."
  [[ -x target/release/shirokuma-server && -s apps/edge/wasm/core.wasm && -s apps/edge/dist/node-server.mjs ]]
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
for mode in demo-test demo-python demo-dbt demo-bi; do
  bash scripts/quickstart.sh "$mode"
  echo "PASS preview $mode"
done
