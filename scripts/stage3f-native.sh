#!/usr/bin/env bash
# Local development stack only. Run after building shirokuma-server and the Node edge.
set -euo pipefail
cd "$(dirname "$0")/.."
work=$(mktemp -d)
pids=()
project=""
proxy=""
worker=""
observer=""
bench_compose() {
  local base=(docker compose -p "$project" -f deploy/native/compose.yaml)
  if [[ "${QUICKSTART_LOCKED:-}" == 1 ]]; then
    base+=(-f samples/quickstart/locks/compose.yaml)
  fi
  "${base[@]}" -f "$work/ports.yaml" "$@"
}
cleanup() {
  trap '' INT TERM
  if [[ -n "$observer" ]]; then kill "$observer" 2>/dev/null || true; fi
  if [[ -n "$worker" ]]; then kill "$worker" 2>/dev/null || true; fi
  # Bash 3.2 treats an empty array as unset under nounset.
  for pid in ${pids[@]+"${pids[@]}"}; do kill "$pid" 2>/dev/null || true; done
  if [[ -n "${proxy:-}" ]]; then kill "$proxy" || true; fi
  wait || true
  if [[ -n "$project" ]]; then
    bench_compose down -v || echo "Could not remove temporary project $project" >&2
  fi
  rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
# Large repeated fixtures can exhaust the writable volumes in a shared dev stack.
# Only the per-run random project is removed. Docker chooses free loopback ports.
if [[ "${1:-}" == --isolated ]]; then
  shift
  cat >"$work/ports.yaml" <<'YAML'
services:
  seaweedfs:
    ports: !override ["127.0.0.1::8333"]
YAML
  if [[ "${LH_STORE_TMPFS:-}" == 1 ]]; then
    # Reserve volume slots for the filer log as well as the warehouse.
    # The tmpfs remains the hard storage ceiling for this disposable stack.
    size=${LH_STORE_TMPFS_GIB:-5}
    [[ "$size" =~ ^[1-9][0-9]?$ ]] || exit 2
    cat >>"$work/ports.yaml" <<YAML
    tmpfs: ["/data:size=${size}g"]
    command: ["server", "-dir=/data", "-s3", "-s3.port=8333", "-s3.config=/etc/seaweedfs/s3.json", "-master.volumeSizeLimitMB=1024", "-volume.max=16"]
YAML
  fi
  cat >>"$work/ports.yaml" <<'YAML'
  lakekeeper:
    ports: !override ["127.0.0.1::8181"]
YAML
  project="lh-3f-$(openssl rand -hex 12)"
  bench_compose up -d --pull never
  [[ "$(docker wait "$(bench_compose ps -aq lakekeeper-setup)")" == 0 ]]
  catalog=$(bench_compose port lakekeeper 8181)
  store=$(bench_compose port seaweedfs 8333)
  [[ "$catalog" =~ ^127\.0\.0\.1:[0-9]+$ && "$store" =~ ^127\.0\.0\.1:[0-9]+$ ]]
fi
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
if [[ "${1:-}" == --quickstart && ( "${2:-}" == demo-numeric || "${2:-}" == demo-generation ) ]]; then
  [[ -n "$project" ]] || exit 2
  export SHIROKUMA_SESSION_TX=1 SHIROKUMA_GENERATIONS="$work/generations"
  mkdir "$SHIROKUMA_GENERATIONS"
fi
if [[ -n "$project" && "${SHIROKUMA_SESSION_TX:-}" == 1 ]]; then
  export SHIROKUMA_ATOMIC_DIR="$work/atomic-journal"
  mkdir "$SHIROKUMA_ATOMIC_DIR"
fi
if [[ "${1:-}" == --3g-writers && -n "$project" ]]; then
  export LH_TX_TIMING=1
fi
profile=debug
if [[ -n "$project" && "${LH_RELEASE:-}" == 1 ]]; then profile=release; fi
run_engine() {
  source deploy/native/env.sh
  [[ "$SHIROKUMA_CATALOG_URI" == http://localhost:8181/catalog &&
     "$SHIROKUMA_S3_ENDPOINT" == http://localhost:8333 ]]
  if [[ -n "$project" ]]; then
    export SHIROKUMA_CATALOG_URI="http://$catalog/catalog" SHIROKUMA_S3_ENDPOINT="http://$store"
  fi
  # Local macOS benchmark only. Avoid retaining released large allocations
  # after Parquet rewrites. Respect explicit allocator settings.
  if [[ -n "$project" && "${LH_LOW_RSS:-}" == 1 && "$(uname -s)" == Darwin ]]; then
    export MallocLargeCache="${MallocLargeCache:-0}"
  fi
  exec env SHIROKUMA_LISTEN="127.0.0.1:$engine" "${CARGO_TARGET_DIR:-target}/$profile/shirokuma-server"
}
if [[ "${1:-}" == --atomic-tests ]]; then
  [[ -n "$project" ]] || exit 2
  export RUST_TEST_THREADS=1
  export LH_ATOMIC_ARM="$work/atomic"
  python3 -B scripts/stage3f_fault.py "${catalog##*:}" "$LH_ATOMIC_ARM" &
  proxy=$!
  for _ in {1..50}; do [[ -s "$LH_ATOMIC_ARM.port" ]] && break; sleep 0.1; done
  catalog="127.0.0.1:$(cat "$LH_ATOMIC_ARM.port")"
  set -- --stream-tests
fi
if [[ "${1:-}" == --stream-tests ]]; then
  [[ -n "$project" ]] || { echo "--stream-tests requires --isolated" >&2; exit 2; }
  source deploy/native/env.sh
  export SHIROKUMA_CATALOG_URI="http://$catalog/catalog" SHIROKUMA_S3_ENDPOINT="http://$store"
  cargo test --offline --locked -p shirokuma-engine --test stream
  exit 0
fi
if [[ "${1:-}" == --file-cost || "${1:-}" == --range-cost ]]; then
  [[ -n "$project" && -n "${2:-}" && ! -e "$2" && "${SHIROKUMA_SESSION_TX:-}" == 1 ]] || exit 2
  export LH_TRACE_FILES="$work/files"
  set -- --lost-commit "$@"
fi
unset LH_N4_JOB LH_N3_DBT LH_N3_OBSERVE LH_EIGHT LH_RESULTS LH_LIVE LH_COMBINED LH_CLIENT_KILL LH_COMPACT_CRASH
n3=""
if [[ "${1:-}" == --3n-batch ]]; then
  n3=batch
  export LH_CLIENT_KILL=1 LH_N3_DBT=1
  set -- --merge-crash "${2:?before or after}"
fi
if [[ "${1:-}" == --3n-resume ]]; then
  export LH_N4_JOB=1
  set -- --3n-dbt "${2:?before or after}"
fi
if [[ "${1:-}" == --3n-dbt ]]; then
  n3=dbt
  export LH_CLIENT_KILL=1 LH_N3_DBT=1
  set -- --merge-crash "${2:?before or after}"
fi
if [[ "${1:-}" == --3n-compact ]]; then
  n3=compact
  export LH_DELTA_COST=1
  set -- --3i-crash "${2:?before or after}"
fi
if [[ "${1:-}" == --3i-crash ]]; then
  unset LH_EDGE_PAIR LH_ATOMIC_ARM LH_TRACE_FILES
  export LH_COMPACT_CRASH=1
  set -- --merge-crash "${2:?before or after}"
fi
if [[ "${1:-}" == --client-crash ]]; then
  export LH_CLIENT_KILL=1
  set -- --merge-crash after
fi
if [[ "${1:-}" == --3n-visible ]]; then
  export LH_N3_OBSERVE="$work"
  n3=visible
  set -- --3m-visible "${2:?before or after}"
fi
if [[ "${1:-}" == --3m-visible ]]; then
  [[ -n "$project" ]] || exit 2
  export LH_EXTERNAL_MARKER=1
  external_catalog=$catalog
  external_probe() (
    source deploy/native/env.sh
    export SHIROKUMA_CATALOG_URI="http://$external_catalog/catalog" SHIROKUMA_S3_ENDPOINT="http://$store"
    "${LH_EXTERNAL_PYTHON:-python3}" -B scripts/stage3m_visible.py "$work/pins" "$1"
  )
  set -- --3l-publish "${2:?before or after}"
fi
if [[ "${1:-}" == --3l-publish ]]; then
  export LH_3L_PUBLISH=1
  set -- --atomic-edge "${2:?before or after}"
fi
if [[ "${1:-}" == --7-multi ]]; then
  [[ -n "$project" && $# == 2 && "${SHIROKUMA_SESSION_TX:-}" == 1 ]] || exit 2
  export LH_MULTI=1 SHIROKUMA_GENERATIONS="$work/generations"
  mkdir "$SHIROKUMA_GENERATIONS"
  set -- --7-live "$2"
fi
if [[ "${1:-}" == --7-restart ]]; then
  [[ -n "$project" && ( "${3:-}" == 1000000 || "${3:-}" == 100000000 ) ]] || exit 2
  export LH_GENERATION_RESTART="$3" SHIROKUMA_GENERATIONS="$work/generations"
  mkdir "$SHIROKUMA_GENERATIONS"
  set -- --atomic-edge "${2:?before or after}"
fi
if [[ "${1:-}" == --atomic-edge ]]; then
  export LH_CLIENT_KILL=1 LH_EDGE_PAIR="${2:-after}"
  set -- --merge-crash "$LH_EDGE_PAIR"
fi
if [[ "${1:-}" == --eight-dbt ]]; then
  export LH_COMBINED="$work/dbt"
  set -- --eight-live "${2:-}"
fi
if [[ "${1:-}" == --eight-live ]]; then
  export LH_LIVE="$work/live"
  set -- --eight "${2:-}"
fi
if [[ "${1:-}" == --eight ]]; then
  [[ -n "$project" && -n "${2:-}" && ! -e "$2" && "${SHIROKUMA_SESSION_TX:-}" == 1 ]] || exit 2
  export LH_EIGHT="$2"
  set -- --merge-crash after
fi
if [[ "${1:-}" == --3l-dynamic ]]; then
  export LH_DYNAMIC_CRASH=1
  set -- --merge-crash "${2:?before or after}"
fi
if [[ "${1:-}" == --3l-crash ]]; then
  export LH_STREAM_MERGE_CRASH=1
  set -- --merge-crash "${2:?before or after}"
fi
if [[ "${1:-}" == --merge-crash ]]; then
  [[ -n "$project" && "${SHIROKUMA_SESSION_TX:-}" == 1 ]] || exit 2
  export LH_MERGE_HOLD=1
  case "$2" in
    before) export LH_BEFORE=1 ;;
    after) unset LH_BEFORE ;;
    *) exit 2 ;;
  esac
  set -- --lost-commit "$@"
fi
if [[ "${1:-}" == --before-commit ]]; then
  [[ "${2:-}" == --restart ]] || { echo "--before-commit requires --restart" >&2; exit 2; }
  export LH_BEFORE=1
  shift
  set -- --lost-commit "$@"
fi
if [[ "${1:-}" == --lost-commit ]]; then
  [[ -n "$project" ]] || exit 2
  shift
  export LH_ARM="$work/arm"
  if [[ "${1:-}" == --quickstart ]]; then export LH_N3_DBT=1; fi
  if [[ -n "${LH_EDGE_PAIR:-}" ]]; then export LH_ATOMIC_ARM="$LH_ARM"; fi
  python3 -B scripts/stage3f_fault.py "${catalog##*:}" "$LH_ARM" &
  proxy=$!
  for _ in {1..50}; do [[ -s "$LH_ARM.port" ]] && break; sleep 0.1; done
  catalog="127.0.0.1:$(cat "$LH_ARM.port")"
fi
if [[ "${1:-}" == --3i && -n "$project" ]]; then
  export SHIROKUMA_TRACE_REWRITES=1
fi
if [[ "${1:-}" == --3i-gc ]]; then
  [[ -n "$project" ]] || exit 2
  source deploy/native/env.sh
  export SHIROKUMA_CATALOG_URI="http://$catalog/catalog" SHIROKUMA_S3_ENDPOINT="http://$store"
  export SHIROKUMA_GC_COMMAND="$work/ticker" SHIROKUMA_GC_BUCKET=warehouse
  cp scripts/stage3i_tick.py "$work/ticker"
  chmod 700 "$work/ticker"
  ln -s "$(cd "${CARGO_TARGET_DIR:-target}/$profile" && pwd)/shirokuma-server" "$work/server"
  LH_GC_HOLD=1 python3 -B scripts/stage3f_fault.py "${catalog##*:}" "$work/read" &
  proxy=$!
  for _ in {1..50}; do [[ -s "$work/read.port" ]] && break; sleep 0.1; done
  catalog="127.0.0.1:$(cat "$work/read.port")"
fi
if [[ "${1:-}" == --6-prune || "${1:-}" == --6-io ]]; then
  export LH_DELTA_COST=1 LH_PROFILE_DETAIL=1 LH_METER=1
  unset SHIROKUMA_DECODED_CACHE_MIB
else
  unset LH_PROFILE_DETAIL
fi
if [[ "${1:-}" == --6-mixed || "${1:-}" == --6-prune || "${1:-}" == --6-io || "${1:-}" == --3n-changes || "${1:-}" == --3n-tlc || "${1:-}" == --3j-scan || "${1:-}" == --3j-load || "${1:-}" == --3m-profile || "${1:-}" == --3m-span || "${1:-}" == --5-history || "${1:-}" == --5-volume ]]; then
  if [[ "$1" == --6-mixed ]]; then export LH_METER=1 LH_DELTA_COST=1; unset SHIROKUMA_DECODED_CACHE_MIB; fi
  if [[ "$1" == --3n-changes || "$1" == --3m-profile || "${1:-}" == --3m-span || "${1:-}" == --5-history || "${1:-}" == --5-volume ]]; then
    export LH_DELTA_COST=1 LH_METER=1
    unset SHIROKUMA_DECODED_CACHE_MIB
  fi
  export SHIROKUMA_TRACE_REWRITES=1
  export SHIROKUMA_SPILL_DIR="$work/spill"
  [[ -n "$project" ]] || exit 2
  if [[ "$1" == --3j-load && "${LH_METER:-1}" != 1 ]]; then
    echo "--3j-load requires the local I/O meter" >&2
    exit 2
  fi
  if [[ "${LH_METER:-1}" == 1 ]]; then
    go build -o "$work/meter" scripts/stage3j_io.go
    "$work/meter" "$store" "$work/io.port" >"$work/io" &
    pids+=("$!")
    for _ in {1..100}; do [[ -s "$work/io.port" ]] && break; sleep 0.1; done
    store=$(cat "$work/io.port")
  fi
fi
if [[ "${1:-}" == --4-history ]]; then export LH_DELTA_COST=1; fi
start engine "$engine" run_engine
engine_pid=${pids[${#pids[@]}-1]}
secret=$(openssl rand -hex 32)
if [[ "${1:-}" == --3l-native || "${1:-}" == --3l-live || "${1:-}" == --6-prune || "${1:-}" == --6-dynamic || "${1:-}" == --5-dynamic || "${1:-}" == --5-history || "${1:-}" == --3m-chain || "${1:-}" == --3m-distributed ]]; then
  [[ -n "$project" && "${SHIROKUMA_SESSION_TX:-}" == 1 ]] || exit 2
  export LH_TASK_TIMING=1
  export SHIROKUMA_TASK_COMMAND="$PWD/target/$profile/shirokuma-server" SHIROKUMA_TASK_INTERVAL_SECONDS=1 DEV_TASK_MINUTE_MS=1000
fi
run_edge() {
  cd apps/edge
  exec env ENGINE_COMMAND="" ENGINE_URL="http://127.0.0.1:$engine" \
  PUBLIC_URL="http://localhost:$edge" SHIROKUMA_EDGE_LISTEN="127.0.0.1:$edge" \
  SHIROKUMA_EDGE_DATA="$work/data" BETTER_AUTH_SECRET="$secret" \
  ALLOW_DEV_SESSIONS=1 FIRST_ADMIN=dev ALLOW_SIGNUP=1 \
  node dist/node-server.mjs
}
start edge "$edge" run_edge
if [[ "${1:-}" == --quickstart ]]; then
  [[ -n "$project" ]] || exit 2
  if [[ "$2" == demo-numeric || "$2" == demo-generation ]]; then
    PYTHONPATH=clients/python python3 -B scripts/quickstart_publication.py "$edge" "$2"
    exit 0
  fi
  if [[ "$2" == demo-dbt-*m-tlc || "$2" == demo-bi-10m-tlc ]]; then
    source deploy/native/env.sh
    export SHIROKUMA_CATALOG_URI="http://$catalog/catalog" SHIROKUMA_S3_ENDPOINT="http://$store"
  fi
  if [[ "$2" == demo-bi* ]]; then
    export LH_BI_WORK="$work" LH_ENGINE_PID="$engine_pid" LH_EDGE_PID="${pids[${#pids[@]}-1]}"
    PYTHONPATH=clients/python python3 -B scripts/quickstart.py "$edge" "$2" &
    worker=$!
    while [[ ! -f "$work/restart" ]]; do
      if ! kill -0 "$worker" 2>/dev/null; then
        wait "$worker" || exit $?
        echo "Missing BI restart checkpoint" >&2
        exit 1
      fi
      sleep 0.1
    done
    if [[ "${LH_MART_RECOVERY:-}" == 1 ]]; then
      # This isolated Quickstart owns exactly the two service processes.
      [[ ${#pids[@]} == 2 && -f "$work/arm.lost" ]] || exit 1
      kill -KILL "$LH_EDGE_PID" "$engine_pid"
      wait "$LH_EDGE_PID" 2>/dev/null || true
      wait "$engine_pid" 2>/dev/null || true
      pids=()
      touch "$work/arm.release"
      start engine-recovered "$engine" run_engine
      start edge-recovered "$edge" run_edge
      touch "$work/resumed"
      wait "$worker"
      worker=""
      exit 0
    fi
    kill -KILL "$engine_pid"
    wait "$engine_pid" 2>/dev/null || true
    survivors=()
    for pid in "${pids[@]}"; do
      if [[ "$pid" != "$engine_pid" ]]; then survivors+=("$pid"); fi
    done
    pids=("${survivors[@]}")
    start engine-resumed "$engine" run_engine
    touch "$work/resumed"
    wait "$worker"
    worker=""
  elif [[ "$2" == demo-python* ]]; then
    PYTHONPATH= python3 -B scripts/quickstart.py "$edge" "$2"
  else
    PYTHONPATH=clients/python python3 -B scripts/quickstart.py "$edge" "$2"
  fi
  exit 0
fi
if [[ "${1:-}" == --3j-scan || "${1:-}" == --3j-load ]]; then
  if [[ "${LH_STREAM_CHECK:-}" == 1 ]]; then
    source deploy/native/env.sh
    export SHIROKUMA_CATALOG_URI="http://$catalog/catalog" SHIROKUMA_S3_ENDPOINT="http://$store"
  fi
  store_diagnostics() {
    if ! bench_compose logs --no-color seaweedfs >"$work/store.log" || [[ ! -s "$work/store.log" ]]; then
      echo 'STORE unavailable' >&2
      return 0
    fi
    awk '
      /metadata log write failed/ {failed++}
      /No writable volumes/ {unavailable++}
      /SendHeartbeat.Recv.*no heartbeat/ {heartbeat++}
      /unregister disconnected volume server/ {disconnects++}
      END {print "STORE metadata_failures=" failed+0, "no_volume=" unavailable+0, "heartbeat_timeouts=" heartbeat+0, "disconnects=" disconnects+0}' "$work/store.log"
  }
  runner=scripts/stage3j_scan.py
  if [[ "$1" == --3j-load ]]; then runner=scripts/stage3j_load.py; fi
  PYTHONPATH=clients/python:clients/bi/tests python3 -B "$runner" "$edge" "$engine_pid" "$work" "$engine" || {
    store_diagnostics
    tail -10 "$work/engine.log" >&2
    tail -10 "$work/edge.log" >&2
    exit 1
  }
  store_diagnostics
  exit 0
fi
if [[ "${1:-}" == --3i-gc ]]; then
  PYTHONPATH=clients/python:clients/bi/tests python3 -B scripts/stage3i_gc.py "$edge" "$work" || {
    tail -15 "$work/edge.log" >&2
    exit 1
  }
  exit 0
fi
if [[ "${1:-}" == --3n-tlc || "${1:-}" == --3n-changes ]]; then
  [[ -n "$project" ]] || exit 2
  source deploy/native/env.sh
  export SHIROKUMA_CATALOG_URI="http://$catalog/catalog" SHIROKUMA_S3_ENDPOINT="http://$store"
  script=scripts/stage3n_tlc.py
  if [[ "$1" == --3n-changes ]]; then script=scripts/stage3n_changes.py; fi
  PYTHONPATH=clients/python "${LH_EXTERNAL_PYTHON:?}" -B "$script" "$edge" "$engine_pid" "$work"
  exit 0
fi
if [[ "${1:-}" == --3i-external ]]; then
  [[ -n "$project" ]] || exit 2
  source deploy/native/env.sh
  export SHIROKUMA_CATALOG_URI="http://$catalog/catalog" SHIROKUMA_S3_ENDPOINT="http://$store"
  PYTHONPATH=clients/python python3 -B scripts/stage3i_external.py "$edge"
  exit 0
fi
if [[ "${1:-}" == --3i-publication ]]; then
  [[ -n "$project" && "${SHIROKUMA_SESSION_TX:-}" == 1 ]] || exit 2
  PYTHONPATH=clients/python:clients/bi/tests python3 -B scripts/stage3i_publication.py "$edge" "$work"
  if [[ -n "${LH_LAYOUT_PYTHON:-}" ]]; then
    source deploy/native/env.sh
    export SHIROKUMA_CATALOG_URI="http://$catalog/catalog" SHIROKUMA_S3_ENDPOINT="http://$store"
    PYTHONPATH=clients/python "$LH_LAYOUT_PYTHON" -B scripts/stage3j_release.py
  fi
  exit 0
fi
if [[ "${1:-}" == --3i-history ]]; then
  [[ -n "$project" ]] || exit 2
  PYTHONPATH=clients/python python3 -B scripts/stage3i_history.py "$edge"
  exit 0
fi
if [[ "${1:-}" == --snapshot-readers ]]; then
  [[ -n "$project" && "${SHIROKUMA_SESSION_TX:-}" == 1 ]] || exit 2
  PYTHONPATH=clients/python python3 -B scripts/stage3f_snapshot.py "$edge"
  exit 0
fi
if [[ "${1:-}" == --type-perf ]]; then
  [[ -n "$project" && -n "${2:-}" && ! -e "$2" ]] || exit 2
  PYTHONPATH=clients/python:clients/bi/tests python3 -B scripts/stage3f_type_perf.py "$edge" "${pids[0]}" "$2"
  exit 0
fi
if [[ "${1:-}" == --3k-json ]]; then
  [[ -n "$project" ]] || exit 2
  PYTHONPATH=clients/python:clients/dbt DBT_SEND_ANONYMOUS_USAGE_STATS=false python3 -B scripts/stage3k_mart.py "$edge" "$work"
  exit 0
fi
if [[ "${1:-}" == --3m-distributed && "${LH_FINAL_RUN:-}" == 1 ]]; then
  LH_FINAL_PHASE=start PYTHONPATH=clients/python:clients/bi/tests:clients/bi "${LH_BI_PYTHON:?Superset environment required}" -B scripts/stage3m_live.py "$edge"
  kill -KILL "${pids[1]}" "${pids[0]}"
  wait "${pids[1]}" 2>/dev/null || true
  wait "${pids[0]}" 2>/dev/null || true
  pids=()
  start engine "$engine" run_engine
  start edge "$edge" run_edge
  LH_FINAL_PHASE=resume PYTHONPATH=clients/python:clients/bi/tests:clients/bi "${LH_BI_PYTHON:?Superset environment required}" -B scripts/stage3m_live.py "$edge"
  PYTHONPATH=clients/python:clients/dbt DBT_SEND_ANONYMOUS_USAGE_STATS=false python3 -B scripts/stage3m_final.py "$edge" "$work"
  exit 0
fi
if [[ "${1:-}" == --3m-distributed ]]; then
  PYTHONPATH=clients/python:clients/bi/tests:clients/bi "${LH_BI_PYTHON:?Superset environment required}" -B scripts/stage3m_live.py "$edge"
  exit 0
fi
if [[ "${1:-}" == --3m-chain || "${1:-}" == --6-dynamic || "${1:-}" == --5-dynamic ]]; then
  chain=scripts/stage3m_chain.py
  if [[ "$1" == --6-dynamic ]]; then
    [[ -n "$project" && $# == 2 && ( "$2" == 10000000 || "$2" == 10000 ) ]] || exit 2
    chain=scripts/stage6_dynamic.py
    export LH_DYNAMIC_WORK="$work"
  fi
  if [[ "$1" == --5-dynamic ]]; then
    [[ $# == 1 ]] || exit 2
    chain=scripts/stage5_dynamic.py
  fi
  PYTHONPATH=clients/python python3 -B "$chain" "$edge" "start${2:+-$2}"
  kill -KILL "${pids[1]}" "${pids[0]}"
  wait "${pids[1]}" 2>/dev/null || true
  wait "${pids[0]}" 2>/dev/null || true
  pids=()
  start engine "$engine" run_engine
  start edge "$edge" run_edge
  PYTHONPATH=clients/python python3 -B "$chain" "$edge" "resume${2:+-$2}"
  exit 0
fi
if [[ "${1:-}" == --3m-span ]]; then
  PYTHONPATH=clients/python:clients/dbt python3 -B scripts/stage3m_span.py "$edge" "$engine_pid" "$work"
  exit 0
fi
if [[ "${1:-}" == --3m-profile ]]; then
  PYTHONPATH=clients/python:clients/dbt DBT_SEND_ANONYMOUS_USAGE_STATS=false python3 -B scripts/stage3m_profile.py "$edge" "$engine_pid" "$work"
  exit 0
fi
if [[ "${1:-}" == --5-history || "${1:-}" == --5-volume ]]; then
  default_size=4097
  if [[ "$1" == --5-volume ]]; then default_size=10000000; fi
  PYTHONPATH=clients/python python3 -B scripts/stage5_history.py "$edge" "$engine_pid" "$work" "$1" "${2:-$default_size}"
  exit 0
fi
if [[ "${1:-}" == --4-history ]]; then
  [[ -n "$project" ]] || exit 2
  PYTHONPATH=clients/python python3 -B scripts/stage4_history.py "$edge"
  grep -E "^stream indexed .*snapshots=70 " "$work/engine.log"
  exit 0
fi
if [[ "${1:-}" == --4-generated ]]; then
  [[ -n "$project" ]] || exit 2
  PYTHONPATH=clients/python python3 -B scripts/stage4_generated.py "$edge" "$work"
  exit 0
fi
if [[ "${1:-}" == --6-mixed ]]; then
  [[ -n "$project" && $# == 1 ]] || exit 2
  source deploy/native/env.sh
  export SHIROKUMA_CATALOG_URI="http://$catalog/catalog" SHIROKUMA_S3_ENDPOINT="http://$store"
  PYTHONPATH=clients/python python3 -B scripts/stage6_mixed.py "$edge" "$engine_pid" "$work" "$engine"
  exit 0
fi
if [[ "${1:-}" == --7-parallel ]]; then
  [[ -n "$project" && $# == 2 ]] || exit 2
  PYTHONPATH=clients/python python3 -B scripts/stage7_parallel.py "$edge" "$engine_pid" load "$2"
  for degree in 4 8 16; do
    kill -KILL "${pids[1]}" "${pids[0]}"
    for pid in "${pids[@]}"; do wait "$pid" 2>/dev/null || true; done
    pids=()
    export SHIROKUMA_TARGET_PARTITIONS="$degree"
    unset SHIROKUMA_DECODED_CACHE_MIB
    start engine "$engine" run_engine
    start edge "$edge" run_edge
    PYTHONPATH=clients/python python3 -B scripts/stage7_parallel.py "$edge" "${pids[0]}" "$degree" "$2"
  done
  exit 0
fi
if [[ "${1:-}" == --7-live ]]; then
  [[ -n "$project" && $# == 2 ]] || exit 2
  PYTHONPATH=clients/python python3 -B scripts/stage7_live.py "$edge" "$work" "$2"
  exit 0
fi
if [[ "${1:-}" == --7-scale ]]; then
  [[ -n "$project" && $# == 2 ]] || exit 2
  PYTHONPATH=clients/python python3 -B scripts/stage7_scale.py "$edge" "$engine_pid" "$2"
  exit 0
fi
if [[ "${1:-}" == --6-prune ]]; then
  [[ -n "$project" && $# == 2 ]] || exit 2
  source deploy/native/env.sh
  export SHIROKUMA_CATALOG_URI="http://$catalog/catalog" SHIROKUMA_S3_ENDPOINT="http://$store"
  PYTHONPATH=clients/python python3 -B scripts/stage6_prune.py "$edge" "$engine_pid" "$work" "$engine" "$2"
  exit 0
fi
if [[ "${1:-}" == --6-io ]]; then
  PYTHONPATH=clients/python python3 -B scripts/stage6_io.py "$edge" "$engine_pid" "$work" "$engine"
  exit 0
fi
if [[ "${1:-}" == --6-quality ]]; then
  [[ -n "$project" ]] || exit 2
  PYTHONPATH=clients/python python3 -B scripts/stage6_quality.py "$edge" "$work"
  node apps/web/test/quality-browser.mjs "$edge" "$work/quality.json"
  exit 0
fi
if [[ "${1:-}" == --6-web ]]; then
  [[ -n "$project" ]] || exit 2
  node apps/web/test/diagnostics-browser.mjs "$edge"
  exit 0
fi
if [[ "${1:-}" == --6-profile ]]; then
  [[ -n "$project" ]] || exit 2
  PYTHONPATH=clients/python python3 -B scripts/stage6_profile.py "$edge"
  exit 0
fi
if [[ "${1:-}" == --6-sql ]]; then
  [[ -n "$project" && $# -le 2 ]] || exit 2
  PYTHONPATH=clients/python python3 -B scripts/stage6_sql.py "$edge" "${@:2}"
  exit 0
fi
if [[ "${1:-}" == --5-sql ]]; then
  [[ -n "$project" ]] || exit 2
  PYTHONPATH=clients/python:clients/bi python3 -B scripts/stage5_sql.py "$edge"
  exit 0
fi
if [[ "${1:-}" == --4-sql ]]; then
  [[ -n "$project" ]] || exit 2
  source deploy/native/env.sh
  export SHIROKUMA_CATALOG_URI="http://$catalog/catalog" SHIROKUMA_S3_ENDPOINT="http://$store"
  PYTHONPATH=clients/python python3 -B scripts/stage4_sql.py "$edge" "${2:-gap}"
  exit 0
fi
if [[ "${1:-}" == --3m-marts ]]; then
  [[ -n "$project" ]] || exit 2
  PYTHONPATH=clients/python:clients/dbt DBT_SEND_ANONYMOUS_USAGE_STATS=false python3 -B scripts/stage3m_marts.py "$edge" "$work"
  exit 0
fi
if [[ "${1:-}" == --3m-clients ]]; then
  [[ -n "$project" ]] || exit 2
  PYTHONPATH=clients/python python3 -B scripts/stage3m_clients.py "$edge"
  exit 0
fi
if [[ "${1:-}" == --3l-native ]]; then
  PYTHONPATH=clients/python python3 -B scripts/stage3l_native.py "$edge"
  exit 0
fi
if [[ "${1:-}" == --3l-live ]]; then
  export LH_3L_LIVE=1 LH_TASK_TIMING=1
  : "${LH_BI_PYTHON:?Superset environment required}"
  set -- --3l-mart
fi
if [[ "${1:-}" == --3l-mart ]]; then
  [[ -n "$project" ]] || exit 2
  result=0
  LH_ENGINE_PID="$engine_pid" PYTHONPATH=clients/python:clients/dbt DBT_SEND_ANONYMOUS_USAGE_STATS=false python3 -B scripts/stage3l_mart.py "$edge" "$work" || result=$?
  grep -E '^(stream rows=|merge_join us=)' "$work/engine.log" || true
  if [[ "$result" == 0 && -s "$work/oracle.json" ]]; then
    # Restart only the disposable engine. Preserve the Edge and Iceberg catalog.
    edge_pid=${pids[1]}
    for route in ledger raw; do
      if [[ -n "${LH_HARD_RESTART:-}" ]]; then
        kill -KILL "$engine_pid"
      else
        kill "$engine_pid"
      fi
      wait "$engine_pid" || true
      pids=("$edge_pid")
      start "engine-$route" "$engine" run_engine
      engine_pid=${pids[1]}
      LH_ENGINE_PID="$engine_pid" PYTHONPATH=clients/python:clients/dbt python3 -B scripts/stage3l_mart.py "$edge" "$work" "$route"
    done
  fi
  exit "$result"
fi
if [[ "${1:-}" == --type-contract ]]; then
  [[ -n "$project" ]] || exit 2
  PYTHONPATH=clients/python:clients/dbt DBT_SEND_ANONYMOUS_USAGE_STATS=false python3 -B scripts/stage3f_types.py "$edge" "$work"
  exit 0
fi
if [[ "${1:-}" == --3i ]]; then
  [[ -n "$project" ]] || exit 2
  export LH_EVENT_FLOW=compact LH_MAINT_LOG="$work/engine.log"
  set -- --dbt-flow "$work/compact"
fi
if [[ "${1:-}" == --3h || "${1:-}" == --3h-scale ]]; then
  [[ -n "$project" ]] || exit 2
  export LH_EVENT_FLOW=1
  if [[ "$1" == --3h-scale ]]; then export LH_EVENT_FLOW=scale; fi
  set -- --dbt-flow "$work/events"
fi
if [[ "${1:-}" == --dbt-rebuild ]]; then
  [[ -n "$project" ]] || exit 2
  PYTHONPATH=clients/python:clients/bi/tests python3 -B scripts/stage3f_rebuild.py "$edge" "$work/dbt"
  exit 0
fi
if [[ "${1:-}" == --file-cost || "${1:-}" == --range-cost ]]; then
  LH_ENGINE_PID="${pids[0]}" PYTHONPATH=clients/python:clients/bi/tests python3 -B scripts/stage3f_files.py "$edge" "$LH_TRACE_FILES" "$2" "$1"
  exit 0
fi
if [[ "${1:-}" == --3g-writers ]]; then
  [[ -n "$project" && -n "${2:-}" && ! -e "$2" && "${SHIROKUMA_SESSION_TX:-}" == 1 ]] || exit 2
  if [[ "${LH_VERIFY_LAYOUT:-}" == 1 ]]; then
    source deploy/native/env.sh
    export SHIROKUMA_CATALOG_URI="http://$catalog/catalog" SHIROKUMA_S3_ENDPOINT="http://$store"
  fi
  PYTHONPATH=clients/python:clients/bi/tests python3 -B scripts/stage3g_writers.py "$edge" "${pids[0]}" "$2" "$work"
  exit 0
fi
if [[ "${1:-}" == --four ]]; then
  [[ -n "$project" && -n "${2:-}" && ! -e "$2" && "${SHIROKUMA_SESSION_TX:-}" == 1 ]] || exit 2
  PYTHONPATH=clients/python:clients/bi/tests python3 -B scripts/stage3f_four.py "$edge" "$2"
  exit 0
fi
if [[ "${1:-}" == --compat78 ]]; then
  [[ -n "$project" && -n "${2:-}" && ! -e "$2" ]] || exit 2
  PYTHONPATH=clients/python python3 -B scripts/stage3f_compat.py "$edge" "$2"
  exit 0
fi
if [[ "${1:-}" == --merge-crash ]]; then
  export PYTHONPATH=clients/python:scripts:clients/bi/tests
  if [[ -n "${LH_LIVE:-}" ]]; then
    python3 -B scripts/stage3f_four.py "$edge" "$LH_EIGHT" live &
    worker=$!
    for _ in {1..600}; do
      [[ -f "$work/arm.lost" && -f "$LH_LIVE" ]] && break
      kill -0 "$worker" || break
      sleep 0.5
    done
    [[ -f "$work/arm.lost" && -f "$LH_LIVE" ]] || exit 1
    kill -KILL "${pids[1]}" "${pids[0]}"
    for pid in "${pids[@]}"; do wait "$pid" 2>/dev/null || true; done
    pids=()
    touch "$work/arm.release"
    start engine "$engine" run_engine
    start edge "$edge" run_edge
    touch "$LH_LIVE.ready"
    wait "$worker"
    worker=""
    exit 0
  fi
  if [[ -n "${LH_EIGHT:-}" ]]; then
    python3 -B scripts/stage3f_four.py "$edge" "$work/results" eight
    export LH_RESULTS="$work/results"
  fi
  LH_MERGE_SESSION=$(python3 -B -c 'import sys; from stage3f_restart import admin_token; print(admin_token(int(sys.argv[1])))' "$edge")
  export LH_MERGE_SESSION
  probe_script=scripts/stage3f_merge_restart.py
  if [[ -n "${LH_DYNAMIC_CRASH:-}" ]]; then probe_script=scripts/stage3l_dynamic.py; fi
  if [[ -n "${LH_STREAM_MERGE_CRASH:-}" ]]; then probe_script=scripts/stage3l_crash.py; fi
  if [[ -n "${LH_COMPACT_CRASH:-}" ]]; then probe_script=scripts/stage3i_crash.py; fi
  if [[ -n "${LH_EDGE_PAIR:-}" ]]; then probe_script=scripts/stage3f_pair.py; fi
  if [[ "${LH_3L_PUBLISH:-}" == 1 ]]; then probe_script=scripts/stage3l_publish.py; fi
  if [[ -n "${LH_GENERATION_RESTART:-}" ]]; then probe_script=scripts/stage7_restart.py; fi
  probe() {
    if [[ "$n3" == batch ]]; then
      exec python3 -B scripts/stage3n_batch.py "$edge" "$1" "$work/op"
    fi
    if [[ "$n3" == dbt ]]; then
      export PYTHONPATH=clients/python:scripts:clients/dbt DBT_SEND_ANONYMOUS_USAGE_STATS=false
      exec python3 -B scripts/stage3n_dbt.py "$edge" "$1" "$work/op"
    fi
    if [[ "$n3" == compact ]]; then
      source deploy/native/env.sh
      export SHIROKUMA_CATALOG_URI="http://$catalog/catalog" SHIROKUMA_S3_ENDPOINT="http://$store"
      export LH_ENGINE_PID="${pids[0]}"
      exec "${LH_EXTERNAL_PYTHON:?}" -B scripts/stage3n_compact.py "$edge" "$1" "$work/op"
    fi
    exec python3 -B "$probe_script" "$edge" "$1" "$work/op"
  }
  if [[ "$n3" == visible ]]; then
    PYTHONPATH=clients/python:clients/bi/tests:clients/bi "${LH_BI_PYTHON:?}" -B scripts/stage3n_observe.py "$edge" "$work" &
    observer=$!
  fi
  probe start &
  worker=$!
  attempts=600
  if [[ -n "$n3" || -n "${LH_GENERATION_RESTART:-}" ]]; then attempts=12000; fi
  for ((i=0; i<attempts; i++)); do
    [[ -f "$work/arm.lost" ]] && break
    kill -0 "$worker" || break
    if [[ -n "$observer" ]]; then kill -0 "$observer" || break; fi
    sleep .1
  done
  if [[ ! -f "$work/arm.lost" ]]; then
    echo "Fault point not reached" >&2
    tail -10 "$work/engine.log" >&2
    exit 1
  fi
  echo "Catalog fault reached: $2"
  kill -KILL "${pids[0]}"
  wait "${pids[0]}" 2>/dev/null || true
  pids=("${pids[1]}")
  if [[ -n "${LH_CLIENT_KILL:-}" ]]; then
    kill -KILL "$worker"
    rc=0; wait "$worker" 2>/dev/null || rc=$?; [[ "$rc" -eq 137 ]]
    touch "$work/arm.release"
  else
    touch "$work/arm.release"
    wait "$worker"
  fi
  worker=""
  kill -KILL "${pids[0]}"
  wait "${pids[0]}" 2>/dev/null || true
  pids=()
  if [[ -n "${external_catalog:-}" ]]; then
    version=0
    if [[ "$LH_EDGE_PAIR" == after ]]; then version=1; fi
    if [[ "$n3" == visible ]]; then touch "$work/down"; fi
    external_probe "$version"
    if [[ "$n3" == visible ]]; then
      for _ in {1..200}; do
        [[ -f "$work/python.failed" && -f "$work/bi.failed" ]] && break
        kill -0 "$observer" || exit 1
        sleep .1
      done
      [[ -f "$work/python.failed" && -f "$work/bi.failed" ]] || exit 1
    fi
  fi
  start engine "$engine" run_engine
  start edge "$edge" run_edge
  (probe retry)
  if [[ "$n3" == visible ]]; then
    touch "$work/finished"
    wait "$observer"
    observer=""
  fi
  if [[ -n "${external_catalog:-}" ]]; then external_probe 9; fi
  exit 0
fi
if [[ "${1:-}" == --restart ]]; then
  [[ -n "$project" ]] || { echo "--restart requires --isolated" >&2; exit 2; }
  probe() {
    PYTHONPATH=clients/python python3 -B scripts/stage3f_restart.py "$edge" "$1" "$work/op"
  }
  crash() {
    kill -KILL "$1"
    wait "$1" 2>/dev/null || true
  }
  probe init
  crash "${pids[0]}"
  pids=("${pids[1]}")
  start engine "$engine" run_engine
  probe engine
  crash "${pids[0]}"
  pids=("${pids[1]}")
  start edge "$edge" run_edge
  probe edge
  exit 0
fi
LH_ENGINE_PID="${pids[0]}" LH_EDGE_PID="${pids[1]}" \
  PYTHONPATH=clients/python:clients/bi/tests python3 -B scripts/stage3f-native.py "$edge" "$@"
