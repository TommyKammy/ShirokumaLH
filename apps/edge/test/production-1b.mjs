// 1B-10. Only for a disposable, separately provisioned account. See docs/measurements/1b-10-exit.md.
import assert from "node:assert/strict";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { tableFromIPC } from "apache-arrow";
import { transfer } from "../../cli/src/transfer";
import { uuid7 } from "../src/core/wasm";
import { historicalClone } from "./historical-clone.mjs";
import { loadSF1 } from "./sf1.mjs";

const env = process.env;
const url = new URL(env.SHIROKUMA_EDGE_URL);
assert.equal(url.origin, env.SHIROKUMA_EDGE_URL);
assert.equal(url.host, env.SHIROKUMA_TEST_HOST);
assert.equal(process.argv[2], "--disposable-1b");
const local = url.protocol === "http:" && ["localhost", "127.0.0.1"].includes(url.hostname);
const binding = local && !!env.SHIROKUMA_BINDING_KEY;
assert.ok(env.SHIROKUMA_SQL_TOKEN);
const headers = { authorization: "Bearer " + env.SHIROKUMA_SQL_TOKEN, "content-type": "application/json", "x-shirokuma-client": "CLI" };
if (binding) {
  assert.equal(url.hostname, "127.0.0.1");
  headers["cf-access-token"] = env.SHIROKUMA_BINDING_KEY;
}
if (local) {
  assert.ok(!env.CF_ACCESS_CLIENT_ID && !env.CF_ACCESS_CLIENT_SECRET && !env.SHIROKUMA_ACCESS_TOKEN);
} else {
  assert.equal(url.protocol, "https:");
  assert.ok(env.CF_ACCESS_CLIENT_ID && env.CF_ACCESS_CLIENT_SECRET);
  headers["CF-Access-Client-Id"] = env.CF_ACCESS_CLIENT_ID;
  headers["CF-Access-Client-Secret"] = env.CF_ACCESS_CLIENT_SECRET;
}

async function query(sql) {
  const write = /^(CREATE|ALTER|DROP|INSERT|COPY) /.test(sql);
  const operation_id = write ? uuid7() : undefined;
  const signal = AbortSignal.timeout(90000);
  const response = await fetch(new URL("/v1/sql", url), {
    method: "POST", headers, redirect: "error", signal,
    body: JSON.stringify({ sql, operation_id }),
  });
  if (!response.ok) {
    const code = (await response.json().catch(() => ({}))).code;
    throw Object.assign(Error([sql.split(" ")[0], response.status, code, operation_id].join(" ")), { status: response.status, code });
  }
  if (sql.startsWith("PUT ")) {
    assert.equal(response.headers.get("x-shirokuma-transfer"), "1");
    return transfer(response, sql, signal);
  }
  const queryId = response.headers.get("x-shirokuma-query-id");
  if (response.headers.get("content-type")?.includes("json")) return { ...(await response.json()), queryId };
  const table = tableFromIPC(new Uint8Array(await response.arrayBuffer()));
  return { queryId, rows: table.toArray().map(row => row.toArray().map(String)) };
}

async function limits() {
  const { columns, rows } = await query("SHOW LIMITS");
  const records = rows.map(row => Object.fromEntries(columns.map(({ name }, i) => [name, row[i]])));
  return Object.fromEntries(records.map(row => [row.name, row]));
}
await query("USE ROLE ACCOUNTADMIN");
const caps = await limits();
for (const [key, max] of [["running_instances", 1], ["daily_run_time", 900], ["storage", 1073741824]]) {
  const { limit, used } = caps[key];
  assert.ok(Number.isSafeInteger(limit) && limit > 0 && limit <= max && used === 0, "check " + key);
}
assert.equal(caps.warm_pool.limit, 0);
assert.equal((await query("SHOW WAREHOUSES")).rows.length, 0);
await query("CREATE WAREHOUSE GC_WH INITIALLY_SUSPENDED=TRUE AUTO_SUSPEND=60");
try {
  await query("USE WAREHOUSE GC_WH");
  await query("CREATE DATABASE GC_TEST");
  await query("CREATE SCHEMA GC_TEST.S");
  await query("USE SCHEMA GC_TEST.S");
  await historicalClone(query);
  const before = (await limits()).storage.used;
  console.log("AT / BEFORE / CLONE OK", { before });
  assert.ok(before > 0);
  if (local && !binding) {
    assert.ok((await fetch(new URL("/__scheduled?cron=17+18+*+*+*", url), { redirect: "error" })).ok);
  } else {
    console.log("Trigger the dedicated GC Workflow now and retain its report.");
  }
  const start = performance.now();
  for (;;) {
    await delay(2000);
    // GC holds the catalog lock during the sweep. Only retry this read.
    assert.ok(performance.now() - start < 120000, "collection timeout");
    const snapshot = await limits().catch(error => {
      if (error.status === 409 && error.code === "CATALOG_VERSION_CHANGED") return null;
      throw error;
    });
    if (!snapshot) continue;
    const after = snapshot.storage.used;
    if (after > 0 && after < before) {
      assert.deepEqual((await query("SELECT id FROM shared_dst")).rows, [["8"]]);
      console.log("OK shared_dst after collection", { before, after });
      break;
    }
  }
} finally {
  await query("ALTER WAREHOUSE GC_WH SUSPEND");
}
const remaining = await limits();
assert.equal(remaining.running_instances.used, 0);
assert.ok(remaining.daily_run_time.limit - remaining.daily_run_time.used >= 600);
const home = mkdtempSync(join(tmpdir(), "sf1-"));
try {
  await loadSF1({
    query, cli: async sql => (await query(sql)).rows, home,
    target: local && !binding ? "local" : "cloudflare",
  });
} finally {
  rmSync(home, { recursive: true, force: true });
}
const end = await limits();
assert.equal(end.running_instances.used, 0);
console.log("usage", { seconds: end.daily_run_time.used, bytes: end.storage.used });
