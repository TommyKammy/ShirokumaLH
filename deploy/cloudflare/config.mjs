// Read only non-secret settings. Emit sibling configs to preserve Wrangler's relative paths.
import { readFileSync, writeFileSync } from "node:fs";
const root = new URL("../../apps/", import.meta.url);
const source = (app) =>
  JSON.parse(readFileSync(new URL(app + "/wrangler.jsonc", root), "utf8").replace(/^\s*\/\/.*$/gm, ""));
const file = process.argv[3] === "--check" ? "wrangler.check.json" : "wrangler.release.json";
const c = JSON.parse(readFileSync(process.argv[2], "utf8"));
const keys = Object.keys(JSON.parse(readFileSync(new URL("example.json", import.meta.url), "utf8")));
if (
  Object.keys(c).length !== keys.length ||
  keys.some((k) => typeof c[k] !== "string" || !c[k].trim() || c[k].trim() !== c[k])
)
  throw Error("expected the non-secret fields from example.json");
for (const key of ["issuer", "origin"]) {
  const u = new URL(c[key]);
  if (
    u.protocol !== "https:" ||
    u.username ||
    u.password ||
    u.search ||
    u.hash ||
    (key === "origin" && u.origin !== c.origin)
  )
    throw Error("invalid " + key);
}
if (
  !/^[a-z][a-z0-9-]{1,39}[a-z0-9]$/.test(c.prefix) ||
  !/^[a-f0-9]{8}(-[a-f0-9]{4}){3}-[a-f0-9]{12}$/.test(c.databaseId) ||
  !/^[a-f0-9]{32}$/.test(c.streamId) ||
  !/^audit_[a-f0-9]{32}$/.test(c.auditNamespace)
)
  throw Error("invalid resource identifier");
const warehouse = source("warehouse");
warehouse.name = c.prefix + "-warehouse";
warehouse.vars.OVERAGE_USD = "0";
const gcInternalRaw = process.env.SHIROKUMA_GC_INTERNAL;
if (gcInternalRaw !== undefined && gcInternalRaw !== "0" && gcInternalRaw !== "1")
  throw Error("Invalid GC internal setting");
const gcInternal = gcInternalRaw === "1";
const gcEngineUrl = process.env.SHIROKUMA_GC_ENGINE_URL;
const gcService = process.env.SHIROKUMA_GC_VPC_SERVICE_ID;
if (gcInternal && (gcEngineUrl || gcService))
  throw Error("GC internal route cannot be combined with the external route");
const edge = source("edge");
delete edge.env;
edge.name = c.prefix + "-edge";
if (gcService) {
  if (!gcEngineUrl || !/^[a-f0-9]{8}(-[a-f0-9]{4}){3}-[a-f0-9]{12}$/.test(gcService))
    throw Error("Invalid GC VPC service configuration");
  edge.vpc_services = [{ binding: "GC_SERVICE", service_id: gcService }];
}
// Task の定期実行は独立した Workflow と cron（毎分）で起動する。GC の Workflow と周期は分ける。
edge.workflows = [{binding:"TASK_WORKFLOW", name:c.prefix + "-task", class_name:"TaskWorkflow"}];
edge.triggers = {crons:["* * * * *"]};
if (gcInternal) {
  // 3B-01 / ADR-0003: Account の既存 GC_SERVICE Fetcher で Warehouse Worker の名前付き
  // WorkerEntrypoint（MaintenanceEntrypoint）へ送る。default の fetch は /gc を拒否する。
  // GC_ENGINE_URL は既存 Account のHTTPS検証を通すための解決しない内部マーカー（実通信は binding）。
  edge.services = [{ binding: "GC_SERVICE", service: warehouse.name, entrypoint: "MaintenanceEntrypoint" }];
  edge.vars.GC_ENGINE_URL = "https://account-maintenance.invalid";
  edge.workflows.push({binding:"GC_WORKFLOW", name:c.prefix + "-gc", class_name:"CollectionWorkflow"});
  edge.triggers.crons.push("17 18 * * *");
} else if (gcEngineUrl) {
  const endpoint = new URL(gcEngineUrl);
  const loopback = gcService && endpoint.hostname === "127.0.0.1" && endpoint.protocol === "http:";
  if ((!loopback && endpoint.protocol !== "https:") || endpoint.username || endpoint.password)
    throw Error("Invalid maintenance endpoint");
  edge.vars.GC_ENGINE_URL = endpoint.origin;
  edge.workflows.push({binding:"GC_WORKFLOW", name:c.prefix + "-gc", class_name:"CollectionWorkflow"});
  edge.triggers.crons.push("17 18 * * *");
}
edge.workers_dev = false;
edge.routes = [{ pattern: new URL(c.origin).hostname, custom_domain: true }];
edge.assets = { directory: "../web/dist" };
Object.assign(edge.vars, {
  PUBLIC_URL: c.origin,
  OIDC_ISSUER: c.issuer,
  OIDC_CLIENT_ID: c.clientId,
  FIRST_ADMIN_SUBJECT: c.adminSubject,
  AUDIT_NAMESPACE: c.auditNamespace,
  MAX_RUNNING_INSTANCES: "1",
  DAILY_RUN_SECONDS: "900",
  STORAGE_LIMIT_BYTES: "1073741824",
});
if (process.env.ACCOUNT_RESTORE_ID !== undefined) {
  if (!/^[a-f0-9]{32}$/.test(process.env.ACCOUNT_RESTORE_ID)) throw Error("invalid restore ID");
  edge.vars.ACCOUNT_RESTORE_ID = process.env.ACCOUNT_RESTORE_ID;
}
const frozen = process.env.ACCOUNT_MAINTENANCE_FROZEN;
if (frozen !== undefined) {
  if (frozen !== "0" && frozen !== "1") throw Error("Invalid ACCOUNT_MAINTENANCE_FROZEN");
  edge.vars.ACCOUNT_MAINTENANCE_FROZEN = frozen;
  warehouse.vars.ACCOUNT_MAINTENANCE_FROZEN = frozen;
}
edge.pipelines = [{ binding: "AUDIT_PIPELINE", stream: c.streamId }];
edge.d1_databases[0].database_name = c.prefix + "-auth";
edge.d1_databases[0].database_id = c.databaseId;
edge.r2_buckets[0].bucket_name = c.prefix + "-results";
edge.durable_objects.bindings.find((b) => b.name === "ENGINE").script_name = warehouse.name;
for (const [app, config] of Object.entries({ warehouse, edge })) {
  writeFileSync(new URL(app + "/" + file, root), JSON.stringify(config, null, 2) + "\n", { mode: 0o600 });
}
