// 1A-11 専用の空の検証環境で使う。通常の本番アカウントには向けない。
import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import { setTimeout as delay } from "node:timers/promises";
import { tableFromIPC } from "apache-arrow";
import { uuid7 } from "../src/core/wasm";

const env = process.env;
const base = new URL(env.SHIROKUMA_EDGE_URL);
assert.equal(base.origin, env.SHIROKUMA_EDGE_URL);
const local = ["127.0.0.1", "localhost"].includes(base.hostname);
if (!local) {
  assert.equal(base.protocol, "https:");
  assert.equal(env.SHIROKUMA_TEST_HOST, base.host);
}
assert.ok(env.SHIROKUMA_SQL_TOKEN);
const headers = { authorization: "Bearer " + env.SHIROKUMA_SQL_TOKEN, "content-type": "application/json" };
if (env.SHIROKUMA_ACCESS_TOKEN) {
  assert.ok(!local, "unexpected Access destination");
  headers["cf-access-token"] = env.SHIROKUMA_ACCESS_TOKEN;
} else if (env.CF_ACCESS_CLIENT_ID || env.CF_ACCESS_CLIENT_SECRET) {
  assert.ok(!local && env.CF_ACCESS_CLIENT_ID && env.CF_ACCESS_CLIENT_SECRET, "check Access credentials and host");
  headers["CF-Access-Client-Id"] = env.CF_ACCESS_CLIENT_ID;
  headers["CF-Access-Client-Secret"] = env.CF_ACCESS_CLIENT_SECRET;
}
const id = "T" + randomBytes(6).toString("hex").toUpperCase();
const wh = "WH" + id,
  other = "ALT" + id;
const report = { id, local, started: new Date().toISOString() };
const elapsed = (start) => Math.round(performance.now() - start);
async function sql(statement, operation_id, expected) {
  const r = await fetch(new URL("/v1/sql", base), {
    method: "POST",
    redirect: "error",
    headers,
    signal: AbortSignal.timeout(90000),
    body: JSON.stringify({ sql: statement, operation_id }),
  });
  if (!r.ok) {
    const code = (await r.json().catch(() => ({}))).code;
    if (expected && code === expected) return;
    throw Object.assign(Error(statement.split(" ")[0] + " HTTP " + r.status + " " + code), { status: r.status, code });
  }
  assert.ok(!expected, "expected a refusal");
  if (r.headers.get("content-type")?.includes("json")) return r.json();
  const table = tableFromIPC(new Uint8Array(await r.arrayBuffer()));
  return { rows: table.toArray().map((row) => row.toArray()) };
}
function records({ columns, rows }) {
  return rows.map((row) => Object.fromEntries(columns.map(({ name }, i) => [name, row[i]])));
}
const limits = async () => Object.fromEntries(records(await sql("SHOW LIMITS")).map((row) => [row.name, row]));
const state = async (name) => records(await sql("SHOW WAREHOUSES LIKE '" + name + "'"))[0]?.state;
const owned = [];
try {
  await sql("USE ROLE ACCOUNTADMIN");
  const before = await limits();
  for (const [name, max] of [
    ["running_instances", 1],
    ["daily_run_time", 900],
    ["storage", 1073741824],
  ]) {
    const cap = before[name].limit;
    assert.ok(Number.isSafeInteger(cap) && cap > 0 && cap <= max, "check " + name);
  }
  assert.equal(before.running_instances.used, 0);
  assert.ok(before.daily_run_time.limit - before.daily_run_time.used >= 600, "insufficient remaining run time");
  assert.equal(before.storage.used, 0, "use a fresh account");
  assert.equal(before.warm_pool.limit, 0);
  for (const name of [wh, other]) {
    await sql("CREATE WAREHOUSE " + name + " INITIALLY_SUSPENDED = TRUE AUTO_SUSPEND = 60", uuid7());
    owned.push(name);
    assert.equal(await state(name), "SUSPENDED");
  }
  await sql("USE WAREHOUSE " + wh);
  const start = performance.now();
  assert.equal(Number((await sql("SELECT 7")).rows[0][0]), 7);
  report.firstQueryMs = elapsed(start);
  await sql("USE WAREHOUSE " + other);
  await sql("SELECT 1", undefined, "RESOURCE_LIMIT_EXCEEDED");
  report.concurrentLimit = "RESOURCE_LIMIT_EXCEEDED";
  await sql("USE WAREHOUSE " + wh);
  for (const s of [
    "CREATE DATABASE " + id,
    "CREATE SCHEMA " + id + ".S",
    "CREATE TABLE " + id + ".S.T (ID BIGINT, NOTE VARCHAR)",
    "CREATE MASKING POLICY " + id + ".S.M AS (v VARCHAR) RETURNS VARCHAR -> 'masked'",
    "ALTER TABLE " + id + ".S.T MODIFY COLUMN note SET MASKING POLICY " + id + ".S.M",
  ])
    await sql(s, uuid7());
  const write = "INSERT INTO " + id + ".S.T VALUES (7,'sample')";
  const read = "SELECT ID,NOTE FROM " + id + ".S.T";
  const op = uuid7();
  await sql(write, op);
  const written = performance.now();
  await sql(write, op);
  assert.deepEqual((await sql(read)).rows, [[7n, "masked"]]);
  report.replayAndMask = true;
  // 監査の読み取りでもウェアハウスが稼働する。自動停止の時計は読み取り終了後から測る。
  const history = "SELECT QUERY_ID FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY WHERE OPERATION_ID='" + op + "'";
  // 初回の配送前は Basin に events 表自体がまだない場合がある。
  for (;;) {
    try {
      if ((await sql(history)).rows.length) break;
    } catch (error) {
      if (local || error.status !== 404 || error.code !== "OBJECT_NOT_FOUND") throw error;
      report.waitedForAuditTable = true;
    }
    if (elapsed(written) > 360000) throw Error("audit visibility timeout");
    await delay(10000);
  }
  report.auditObservedByMs = elapsed(written);
  const idle = performance.now();
  while ((await state(wh)) !== "SUSPENDED") {
    if (elapsed(idle) > 150000) throw Error("idle timeout");
    await delay(local ? 300 : 2000);
  }
  report.observedSuspendMs = elapsed(idle);
  const restart = performance.now();
  assert.deepEqual((await sql(read)).rows, [[7n, "masked"]]);
  report.resumeMs = elapsed(restart);
  assert.equal(await state(wh), "STARTED");
} finally {
  for (const name of owned) {
    try {
      if ((await state(name)) !== "SUSPENDED") await sql("ALTER WAREHOUSE " + name + " SUSPEND", uuid7());
    } catch {
      console.error("verify suspension", name);
    }
  }
}
const after = await limits();
assert.equal(after.running_instances.used, 0);
assert.ok(after.storage.used > 0);
report.seconds = after.daily_run_time.used;
report.storage = after.storage.used;
console.log(JSON.stringify(report));
