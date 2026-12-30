#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
cache=target/lh-quickstart
case "${1:-}" in
  clean)
    # No shared project, images, volumes or build artifacts are removed.
    if [[ -d "$cache" && ! -L "$cache" && ! -L target ]]; then
      if [[ -f "$cache/01.parquet" ]]; then
        [[ ! -L "$cache/01.parquet" ]]
        expected=$(awk 'NR==1 {print $1}' scripts/stage3n_tlc.sha256)
        actual=$(openssl dgst -sha256 "$cache/01.parquet" | awk '{print $NF}')
        [[ "$actual" == "$expected" ]] || { echo "Unrecognized cache file; preserved" >&2; exit 1; }
        rm "$cache/01.parquet"
      fi
      rmdir "$cache" 2>/dev/null || true
    fi
    exit 0 ;;
  build)
    for cmd in docker cargo rustup node pnpm uv curl openssl; do
      command -v "$cmd" >/dev/null || { echo "Missing: $cmd" >&2; exit 1; }
    done
    docker info >/dev/null
    docker compose version
    rustup target add wasm32-unknown-unknown
    pnpm install --frozen-lockfile
    unset CARGO_TARGET_DIR
    cargo build --locked --release -p shirokuma-server
    bash apps/edge/scripts/build-core.sh
    pnpm --dir apps/edge build:node
    docker compose -f deploy/native/compose.yaml pull --policy missing
    exit 0 ;;
  demo|demo-test|demo-tlc|ci-test) ;;
  *) exit 2 ;;
esac
# Do not inherit benchmark modes from a previous development shell.
for key in ${!LH_@} ${!SHIROKUMA_@}; do unset "$key"; done
unset CARGO_TARGET_DIR
if [[ "$1" == ci-test ]]; then
  set -- demo-test  # use the existing debug build on Ubuntu CI
else
  export LH_RELEASE=1
fi
args=(--isolated)
if [[ "$1" == demo-test ]]; then
  export LH_MERGE_HOLD=1
  args+=(--lost-commit)
fi
runner=(uv run --no-project --python 3.11 --with duckdb==1.4.3 --with pyarrow==27.0.0)
if [[ "$1" == demo-test ]]; then
  PYTHONPATH=clients/python "${runner[@]}" python -B scripts/test_quickstart.py
fi
exec "${runner[@]}" bash scripts/stage3f-native.sh "${args[@]}" --quickstart "$1"
