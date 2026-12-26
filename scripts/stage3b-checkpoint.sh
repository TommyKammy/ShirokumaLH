#!/usr/bin/env bash
# 3B-02 ADR-0004: 1,000・5,000・20,000件の合成履歴で全件再生とチェックポイント再生を比較する。
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"
work="$(mktemp -d "$root/apps/edge/.stage3b-checkpoint.XXXXXX")"
trap 'rm -rf "$work"' EXIT
bundle="$work/stage3b-checkpoint.mjs"
apps/edge/node_modules/.bin/esbuild scripts/stage3b-checkpoint.ts \
  --bundle --platform=node --format=esm --packages=external --outfile="$bundle" >/dev/null
sizes="${STAGE3B_CHECKPOINT_SIZES:-1000 5000 20000}"
for size in $sizes; do
  node "$bundle" measure "$size" "$root/apps/edge/wasm/core.wasm"
done
