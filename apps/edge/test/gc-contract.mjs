import { historicalClone } from "./historical-clone.mjs";
import { maintenanceContract } from "./maintenance-contract.mjs";
import { wapContract } from "./wap-contract.mjs";
import assert from "node:assert/strict";
import { tableFromIPC } from "apache-arrow";
import { readFileSync } from "node:fs";
import { setTimeout as sleep } from "node:timers/promises";

const [port, log, mode] = process.argv.slice(2);
const origin = "http://localhost:" + port;
let token = "";
async function post(path, body) {
  const res = await fetch(origin + path, {
    method: "POST",
    headers: {
      origin,
      "content-type": "application/json",
      ...(token ? { authorization: "Bearer " + token } : {}),
    },
    body: JSON.stringify(body),
  });
  if (!res.ok) throw Error(path + " " + res.status + " " + (await res.json()).code);
  return res;
}
token = (await (await post("/v1/sessions", { user: "ADMIN" })).json()).token;
const sql = (text) => post("/v1/sql", { sql: text });
const name = "GC_" + Date.now().toString(36);
for (const s of [
  "USE ROLE ACCOUNTADMIN",
  "CREATE WAREHOUSE " + name,
  "USE WAREHOUSE " + name,
  "CREATE DATABASE " + name,
  "CREATE SCHEMA S",
]) {
  await (await sql(s)).arrayBuffer();
}
await historicalClone(async (text) => {
  const response = await sql(text);
  const data = await response.arrayBuffer();
  const queryId = response.headers.get("x-shirokuma-query-id");
  if (!text.startsWith("SELECT")) return { queryId };
  const rows = Array.from(tableFromIPC(new Uint8Array(data)).getChildAt(0), (id) => [String(id)]);
  return { rows, queryId };
}, { compact: true });
for (const s of [
  "CREATE TABLE keep_me (id BIGINT)",
  "ALTER TABLE keep_me SET DATA_RETENTION_TIME_IN_DAYS = 0",
  "INSERT INTO keep_me VALUES (1)",
  "UPDATE keep_me SET id = 2",
  "CREATE TABLE expired_table (id BIGINT)",
  "INSERT INTO expired_table VALUES (3)",
  "ALTER TABLE expired_table SET DATA_RETENTION_TIME_IN_DAYS = 0",
  "DROP TABLE expired_table",
]) {
  await (await sql(s)).arrayBuffer();
}
async function storage() {
  const limits = await (await sql("SHOW LIMITS")).json();
  return Number(limits.rows.find((row) => row[0] === "storage")[2]);
}
const before = await storage();
if (mode === "workers") {
  const r = await fetch(origin + "/__scheduled?cron=17+18+*+*+*");
  assert.ok(r.ok, "scheduled event");
}
for (let attempt = 0; attempt < 100; attempt++) {
  const reports = [...readFileSync(log, "utf8").matchAll(/GC completed (\d+) (\d+) (\d+)/g)];
  if (reports.some((m) => +m[1] > 0) && reports.some((m) => +m[2] > 0) && reports.some((m) => +m[3] > 0)) {
    const result = await sql("SELECT id FROM keep_me");
    assert.deepEqual(Array.from(tableFromIPC(new Uint8Array(await result.arrayBuffer())).getChildAt(0)), [2n]);
    const clone = await sql("SELECT id AS clone_id FROM shared_dst");
    assert.deepEqual(Array.from(tableFromIPC(new Uint8Array(await clone.arrayBuffer())).getChildAt(0)), [8n]);
    const after = await storage();
    assert.ok(after > 0 && after < before, `storage ${before} -> ${after}`);
    await wapContract({ origin, token, log, mode, schema: name + ".S" });
    await maintenanceContract({ origin, token, schema: name + ".S" });
    console.log("OK", mode, `storage ${before} -> ${after}`, "expired, unregistered, reclaimed, live row 2", "wap", "maintenance");
    process.exit(0);
  }
  await sleep(250);
}
throw Error("no successful GC report");
