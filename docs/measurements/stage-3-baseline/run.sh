#!/usr/bin/env bash
# Observe the reviewed revision. No checkout, Wrangler or external data.
set -euo pipefail
root="$(git rev-parse --show-toplevel)"
cd "$root"
base=bbc99d852b9028a8ed2da64f8c063fd8aa496f53
src="$root/docs/measurements/stage-3-baseline"
work="$(mktemp -d "${TMPDIR:-/tmp}/lh-baseline.XXXXXXXX")"
trap 'rm -rf "$work"' EXIT
git archive "$base" Cargo.toml Cargo.lock rust-toolchain.toml .cargo crates apps/edge \
  apps/warehouse/wrangler.jsonc deploy/cloudflare package.json tsconfig.base.json | tar -xf - -C "$work"
ln -s "$root/node_modules" "$work/node_modules"
ln -s "$root/apps/edge/node_modules" "$work/apps/edge/node_modules"
cd "$work"
cp "$src/edge.ts" apps/edge/test/stage3.test.ts
cp "$src/sql.rs" crates/engine/tests/stage3_observe.rs
cat deploy/cloudflare/test-restore-account.mjs "$src/transfer.mjs" > deploy/cloudflare/probe.mjs
node "$src/config.mjs"
node deploy/cloudflare/probe.mjs
"${PYTHON:-python3}" -B deploy/cloudflare/test_restore_iceberg.py -v
export CARGO_TARGET_DIR="$root/target"
cargo build --locked --offline -p shirokuma-adapters-cloudflare --target wasm32-unknown-unknown --profile wasm
mkdir -p apps/edge/wasm
cp "$CARGO_TARGET_DIR/wasm32-unknown-unknown/wasm/shirokuma_adapters_cloudflare.wasm" apps/edge/wasm/core.wasm
(
  cd apps/edge
  node_modules/.bin/tsc -p .
  node node_modules/vitest/vitest.mjs run test/{oidc,mcp,task,authz,pipe-audit,gc,clone,operations,stage,stream}.test.ts
  node node_modules/vitest/vitest.mjs run test/stage3.test.ts --reporter=verbose
)
cargo test --locked --offline -p shirokuma-engine --test stage3_observe -- --nocapture
cargo test --locked --offline -p shirokuma-engine --test policy --test dml --test numeric --test variant
