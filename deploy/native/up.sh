#!/usr/bin/env bash
# ネイティブ版の依存を起動し、初期設定（バケットとウェアハウスの作成）が終わるまで待つ。
# `docker compose up --wait` は、1回きりの初期設定のコンテナが正常に終了しても失敗とみなす版があり、
# `docker compose wait` は終了済みのコンテナを待てないので、状態を見て待つ。
set -euo pipefail
F="$(dirname "$0")/compose.yaml"
docker compose -f "$F" up -d
for _ in $(seq 1 180); do
  read -r state code < <(docker compose -f "$F" ps -a --format '{{.State}} {{.ExitCode}}' lakekeeper-setup || echo "missing 1")
  if [[ "$state" == "exited" ]]; then
    if [[ "$code" == "0" ]]; then
      echo "native dependencies are ready"
      exit 0
    fi
    echo "lakekeeper-setup exited with $code" >&2
    docker compose -f "$F" logs --no-color lakekeeper-setup create-bucket | tail -100 >&2
    exit 1
  fi
  sleep 1
done
echo "timed out waiting for lakekeeper-setup" >&2
docker compose -f "$F" logs --no-color | tail -100 >&2
exit 1
