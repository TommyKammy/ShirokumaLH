#!/usr/bin/env bash
# No upload, no resource creation. Requires built core.wasm, web/dist and container binary.
set -euo pipefail
cd "$(dirname "$0")/../.."
site="${1:-deploy/cloudflare/example.json}"
export WRANGLER_SEND_METRICS=false CI=true
node deploy/cloudflare/config.mjs "$site" --check
for app in warehouse edge; do
  pnpm --dir "apps/$app" exec wrangler deploy --config wrangler.check.json --dry-run --outdir "../../target/release-$app"
done

# 3B-01 / ADR-0003: 内部の管理用経路と凍結の設定生成を検証する（配備はしない）。
SHIROKUMA_GC_INTERNAL=1 ACCOUNT_MAINTENANCE_FROZEN=1 node deploy/cloudflare/config.mjs "$site" --check
node --input-type=module - "$site" <<'NODE'
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
const site = JSON.parse(readFileSync(process.argv[2], "utf8"));
const edge = JSON.parse(readFileSync("apps/edge/wrangler.check.json", "utf8"));
const warehouse = JSON.parse(readFileSync("apps/warehouse/wrangler.check.json", "utf8"));
assert.deepEqual(edge.services, [
  { binding: "GC_SERVICE", service: site.prefix + "-warehouse", entrypoint: "MaintenanceEntrypoint" },
]);
assert.equal(edge.vars.GC_ENGINE_URL, "https://account-maintenance.invalid");
assert.equal(edge.vars.ACCOUNT_MAINTENANCE_FROZEN, "1");
assert.equal(warehouse.vars.ACCOUNT_MAINTENANCE_FROZEN, "1");
assert.equal(edge.vpc_services, undefined);
assert.deepEqual(edge.workflows.map((w) => w.binding), ["TASK_WORKFLOW", "GC_WORKFLOW"]);
assert.deepEqual(edge.triggers.crons, ["* * * * *", "17 18 * * *"]);
const maintenance = warehouse.containers.find((c) => c.class_name === "MaintenanceDO");
assert.equal(maintenance?.scheduling_policy, "durable_object");
assert.equal(maintenance?.images?.maintenance?.dockerfile, "./container/Dockerfile.maintenance");
assert.deepEqual(
  warehouse.containers.map((c) => c.class_name),
  ["Warehouse", "MaintenanceDO"],
);
assert.deepEqual(warehouse.durable_objects.bindings, [
  { name: "BUDGET", class_name: "BudgetDO" },
  { name: "WAREHOUSE", class_name: "Warehouse" },
  { name: "MAINTENANCE", class_name: "MaintenanceDO" },
]);
assert.deepEqual(warehouse.migrations, [
  { tag: "v1", new_sqlite_classes: ["BudgetDO", "Warehouse"] },
  { tag: "v2", new_sqlite_classes: ["MaintenanceDO"] },
]);
NODE
for app in warehouse edge; do
  pnpm --dir "apps/$app" exec wrangler deploy --config wrangler.check.json --dry-run --outdir "../../target/release-$app-internal"
done
# 以降のD1・復元の検査は既定の生成設定で行う。
node deploy/cloudflare/config.mjs "$site" --check

state=$(mktemp -d "$PWD/target/d1.XXXXXXXX")
trap 'rm -rf "$state"' EXIT
for pass in 1 2; do
  pnpm --dir apps/edge exec wrangler d1 migrations apply DB --config wrangler.check.json --local --persist-to "$state"
done
pnpm --dir apps/edge exec wrangler d1 execute DB --config wrangler.check.json --local --persist-to "$state" --file ../../deploy/clear-auth.sql
node deploy/cloudflare/test-restore-account.mjs
node deploy/cloudflare/test-restore.mjs
