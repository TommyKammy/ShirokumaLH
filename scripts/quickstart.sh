#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
cache=target/lh-quickstart
recover=0
case "${1:-}" in
  demo-recovery) recover=1; set -- demo-bi ;;
  demo-recovery-10m-tlc) recover=1; set -- demo-bi-10m-tlc ;;
esac
runner=(uv run --no-project --python 3.11 --with duckdb==1.4.3 --with pyarrow==27.0.0)
locks=samples/quickstart/locks
compose=(docker compose -f deploy/native/compose.yaml)
store_image=chrislusf/seaweedfs:4.55
if [[ "${QUICKSTART_LOCKED:-}" == 1 && "${1:-}" != clean ]]; then
  compose+=(-f "$locks/compose.yaml")
  store_image=$(awk '/image: &store / {print $3}' "$locks/compose.yaml")
  [[ -n "$store_image" ]] || { echo "Missing store digest" >&2; exit 1; }
  case "${1:-}" in
    demo-python*) profile=notebook ;;
    demo-*-*m-tlc) profile=large ;;
    demo-bi*|demo-dbt*) profile=dbt ;;
    *) profile=sql ;;
  esac
  runner=(uv run --no-project --isolated --python 3.11.14 --with-requirements "$locks/$profile.txt")
  if [[ "$profile" == notebook && "$(uname -s)" == Linux ]]; then
    runner+=(--with-requirements "$locks/notebook-linux.txt")
  fi
fi
check_mount() {
  local src
  src="$(pwd -P)/deploy/native"
  docker run --rm --network none --entrypoint sh \
    --mount "type=bind,src=$src,dst=/check,readonly" \
    "$store_image" -c 'test -s /check/s3.json && test -f /check/s3.json && test -f /check/setup-lakekeeper.sh' || {
      echo "Docker cannot read $src. Share the checkout directory with your local Docker VM, or clone under your home directory." >&2
      exit 1
    }
}
if [[ "${1:-}" == clean || "${1:-}" == *-tlc ]]; then
  for entry in target "$cache" "$cache/01.parquet"; do
    [[ ! -L "$entry" ]] || { echo "Refusing symbolic link: $entry" >&2; exit 1; }
  done
  read -r expected name <scripts/stage3n_tlc.sha256
  [[ "$name" == 01.parquet ]] || { echo "Unexpected TLC manifest filename" >&2; exit 1; }
fi
case "${1:-}" in
  ci-prepare)
    exec "${runner[@]}" python -B -c 'import duckdb, pyarrow' ;;
  clean)
    # No shared project, images, volumes or build artifacts are removed.
    if [[ -d "$cache" ]]; then
      if [[ -f "$cache/01.parquet" ]]; then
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
    if docker compose pull --help | grep -q -- '--policy'; then
      "${compose[@]}" pull --policy missing
    else
      "${compose[@]}" pull
    fi
    check_mount
    rustup target add wasm32-unknown-unknown
    pnpm install --frozen-lockfile
    unset CARGO_TARGET_DIR
    cargo build --locked --release -p shirokuma-server
    bash apps/edge/scripts/build-core.sh
    pnpm --dir apps/edge build:node
    exit 0 ;;
  demo-bi|demo-bi-tlc|demo-bi-10m-tlc|demo-dbt|demo-dbt-tlc|demo-dbt-1m-tlc|demo-dbt-10m-tlc)
    if [[ $1 == demo-dbt-*m-tlc || $1 == demo-bi-10m-tlc ]]; then runner+=(--with 'pyiceberg[pyarrow]==0.12.0'); fi
    runner+=(--with ./clients/python --with-editable ./clients/dbt-adapter --with sqlglot==30.41.0) ;;
  demo-python|demo-python-tlc)
    runner+=(--with './clients/python[frames,notebook]' --with ./clients/bi --with pandas==3.1.2 --with polars==2.2.0 --with SQLAlchemy==1.4.54 --with nbclient==0.11.0 --with nbformat==5.11.1 --with ipykernel==7.4.0)
    ;;
  demo|demo-test|demo-tlc|demo-numeric|demo-generation|ci-test) ;;
  *) exit 2 ;;
esac
# Do not inherit benchmark modes from a previous development shell.
for key in ${!LH_@} ${!SHIROKUMA_@}; do unset "$key"; done
if [[ "$1" == demo-bi* ]]; then
  export LH_BI_PYTHON="${SUPERSET_PYTHON:?Set SUPERSET_PYTHON to the local Superset Python}"
  if [[ -n "${CHROME_PATH:-}" ]]; then
    [[ "$CHROME_PATH" == /* && -f "$CHROME_PATH" && -x "$CHROME_PATH" ]] || { echo "Expected absolute executable CHROME_PATH" >&2; exit 2; }
    export LH_BI_CHROME="$CHROME_PATH"
  fi
fi
if [[ "$1" == ci-test ]]; then
  runner+=(--offline)
  set -- demo-test  # use the existing debug build on Ubuntu CI
else
  unset CARGO_TARGET_DIR
  export LH_RELEASE=1
fi
if [[ "${QUICKSTART_LOCKED:-}" == 1 ]]; then
  runner+=(python -I -B scripts/preview_env.py "$profile")
fi
args=(--isolated)
if [[ "$recover" == 1 ]]; then
  export LH_MART_RECOVERY=1 LH_MERGE_HOLD=1
  args+=(--lost-commit)
fi
if [[ "$1" == demo-test ]]; then
  export LH_MERGE_HOLD=1
  args+=(--lost-commit)
  PYTHONPATH=clients/python "${runner[@]}" python -B scripts/test_quickstart.py
fi
exec "${runner[@]}" bash scripts/stage3f-native.sh "${args[@]}" --quickstart "$1"
