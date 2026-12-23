// LH_TEST=resource-monitor bash scripts/gc-contracts.sh
// Resource Monitor（仕様書 §9.13.3）の実SQL結合試験。両ターゲット（Workers / Node）で、通常の費用上限を
// 設定せずにタイマーで NOTIFY・SUSPEND・SUSPEND_IMMEDIATE が動き、停止後の新規実行を拒否し、
// 解除で再開できることを確かめる。
import assert from "node:assert/strict";
import { setTimeout as sleep } from "node:timers/promises";
import { tableFromIPC } from "apache-arrow";

const [port, target] = process.argv.slice(2);
const origin = "http://localhost:" + port;
const tag = target.toUpperCase() + "_" + Date.now().toString(36).toUpperCase();

async function post(path, body, token) {
  for (let attempt = 0; ; attempt++) {
    const r = await fetch(origin + path, {
      method: "POST",
      headers: { origin, "content-type": "application/json", ...(token && { authorization: "Bearer " + token }) },
      body: JSON.stringify(body),
    });
    if (!r.ok) {
      const text = await r.text();
      let err = { code: String(r.status), message: text };
      try { err = JSON.parse(text); } catch { /* opaque error */ }
      if (
        r.status === 409 &&
        err.code === "CATALOG_VERSION_CHANGED" &&
        typeof err.message === "string" &&
        err.message.includes("GC publication fence active") &&
        attempt < 60
      ) {
        await sleep(100);
        continue;
      }
      return { status: r.status, error: err };
    }
    return { status: r.status, response: r };
  }
}

async function tx(body, token) {
  const r = await post("/v1/sql", body, token);
  if (r.error !== undefined) return { status: r.status, error: r.error };
  if (r.response.headers.get("content-type")?.includes("application/json")) {
    const j = await r.response.json();
    return { status: r.status, columns: j.columns.map((c) => c.name), rows: j.rows };
  }
  const t = tableFromIPC(new Uint8Array(await r.response.arrayBuffer()));
  const rows = Array.from({ length: t.numRows }, (_, i) =>
    t.schema.fields.map((_, j) => {
      const v = t.getChildAt(j).get(i);
      return typeof v === "bigint" ? Number(v) : v;
    }),
  );
  return { status: r.status, columns: t.schema.fields.map((f) => f.name), rows };
}

async function login(user) {
  const { token } = await (await post("/v1/sessions", { user })).response.json();
  const call = async (sql) => {
    const r = await tx({ sql }, token);
    if (r.error !== undefined) throw Error(`${r.error.code ?? r.status} ${r.error.message ?? ""} ${sql}`);
    return r.rows;
  };
  call.tx = (sql) => tx({ sql }, token);
  return call;
}

function rowByName(result, column, name) {
  const i = result.columns.indexOf("name");
  const j = result.columns.indexOf(column);
  assert.ok(i >= 0 && j >= 0, `missing column ${column}`);
  const row = result.rows.find((r) => r[i] === name);
  assert.ok(row, `missing row ${name}`);
  return row[j];
}

const admin = await login("ADMIN");
await admin("USE ROLE ACCOUNTADMIN");
const wh = `RM_WH_${tag}`;
const whImmediate = `RM_IMM_${tag}`;
const mon = `RM_DAILY_${tag}`;
const monImmediate = `RM_NOW_${tag}`;
await admin(`CREATE WAREHOUSE ${wh} AUTO_SUSPEND = 0`);
await admin(`CREATE WAREHOUSE ${whImmediate} AUTO_SUSPEND = 0`);
await admin(
  `CREATE RESOURCE MONITOR ${mon} WITH CREDIT_QUOTA = 2 ` +
    "TRIGGERS ON 50 PERCENT DO NOTIFY ON 100 PERCENT DO SUSPEND",
);
await admin("USE WAREHOUSE " + wh);
await admin("SELECT 1");
// Assign while the warehouse is already running (with no account cost limits configured).
await admin(`ALTER WAREHOUSE ${wh} SET RESOURCE_MONITOR = ${mon}`);
await sleep(1800);
let shown = await admin.tx(`SHOW RESOURCE MONITORS LIKE '${mon}'`);
assert.equal(rowByName(shown, "notify_fired", mon), true, "NOTIFY fired at 50%");
assert.equal(rowByName(shown, "suspend_fired", mon), false, "SUSPEND has not reached 100% yet");
await admin("SELECT 1");
await sleep(1500);
const blocked = await admin.tx("SELECT 1");
assert.equal(blocked.status, 429, JSON.stringify(blocked));
assert.equal(blocked.error.code, "RESOURCE_LIMIT_EXCEEDED");
shown = await admin.tx(`SHOW RESOURCE MONITORS LIKE '${mon}'`);
assert.equal(rowByName(shown, "suspend_fired", mon), true, "SUSPEND fired at 100%");
// The control-plane unassignment path remains available and allows execution again.
await admin(`ALTER WAREHOUSE ${wh} UNSET RESOURCE_MONITOR`);
await admin("SELECT 1");
await admin(`DROP RESOURCE MONITOR ${mon}`);

// SUSPEND_IMMEDIATE also stops from the timer and rejects new statements.
await admin(
  `CREATE RESOURCE MONITOR ${monImmediate} WITH CREDIT_QUOTA = 1 ` +
    "TRIGGERS ON 100 PERCENT DO SUSPEND_IMMEDIATE",
);
await admin(`ALTER WAREHOUSE ${whImmediate} SET RESOURCE_MONITOR = ${monImmediate}`);
await admin("USE WAREHOUSE " + whImmediate);
await admin("SELECT 1");
await sleep(2000);
const immediateBlocked = await admin.tx("SELECT 1");
assert.equal(immediateBlocked.status, 429, JSON.stringify(immediateBlocked));
assert.equal(immediateBlocked.error.code, "RESOURCE_LIMIT_EXCEEDED");
shown = await admin.tx(`SHOW RESOURCE MONITORS LIKE '${monImmediate}'`);
assert.equal(rowByName(shown, "suspend_immediate_fired", monImmediate), true);
await admin(`ALTER WAREHOUSE ${whImmediate} UNSET RESOURCE_MONITOR`);
await admin("SELECT 1");
await admin(`DROP RESOURCE MONITOR ${monImmediate}`);
console.log("OK", target, "resource monitor: notify, suspend, suspend immediate, rejection, unassign");
