#!/usr/bin/env bash
# No upload, no resource creation. Requires built core.wasm, web/dist and container binary.
set -euo pipefail
cd "$(dirname "$0")/../.."
node deploy/cloudflare/config.mjs "${1:-deploy/cloudflare/example.json}" --check
export WRANGLER_SEND_METRICS=false CI=true
for app in warehouse edge; do
  pnpm --dir "apps/$app" exec wrangler deploy --config wrangler.check.json --dry-run --outdir "../../target/release-$app"
done

state=$(mktemp -d "$PWD/target/d1.XXXXXXXX")
trap 'rm -rf "$state"' EXIT
for pass in 1 2; do
  pnpm --dir apps/edge exec wrangler d1 migrations apply DB --config wrangler.check.json --local --persist-to "$state"
done
pnpm --dir apps/edge exec wrangler d1 execute DB --config wrangler.check.json --local --persist-to "$state" --file ../../deploy/clear-auth.sql
node deploy/cloudflare/test-restore-account.mjs
node deploy/cloudflare/test-restore.mjs
