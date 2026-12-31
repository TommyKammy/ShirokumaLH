#!/usr/bin/env bash
# エッジのcore.wasm（計画07）をビルドして apps/edge/wasm/core.wasm に置く。
# コアとSQL面（crates/adapters/cloudflare）を wasm32-unknown-unknown 向けに、大きさを優先してビルドする。
set -euo pipefail
root="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$root"
cargo build --locked -p shirokuma-adapters-cloudflare --target wasm32-unknown-unknown --profile wasm
mkdir -p apps/edge/wasm
cp target/wasm32-unknown-unknown/wasm/shirokuma_adapters_cloudflare.wasm apps/edge/wasm/core.wasm
ls -l apps/edge/wasm/core.wasm
