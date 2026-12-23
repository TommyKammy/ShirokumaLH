import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import { readFileSync } from "node:fs";
import { tableFromIPC } from "apache-arrow";
import { setTimeout as sleep } from "node:timers/promises";

function operationId() {
  const bytes = randomBytes(16);
  const ms = BigInt(Date.now());
  for (let i = 0; i < 6; i++) bytes[i] = Number((ms >> BigInt(8 * (5 - i))) & 0xffn);
  bytes[6] = (bytes[6] & 0x0f) | 0x70;
  bytes[8] = (bytes[8] & 0x3f) | 0x80;
  const hex = bytes.toString("hex");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

// WAP integration contract (snowflake-compat §9.13.4). Runs against the real
// Iceberg REST catalog and the real engine in both Workers and native modes.
export async function wapContract({ origin, token, log, mode, schema }) {
  async function post(sql, operationId) {
    const body = { sql };
    if (operationId !== undefined) body.operation_id = operationId;
    return fetch(origin + "/v1/sql", {
      method: "POST",
      headers: {
        origin,
        authorization: "Bearer " + token,
        "content-type": "application/json",
      },
      body: JSON.stringify(body),
    });
  }

  async function query(sql, operationId) {
    const res = await post(sql, operationId);
    if (!res.ok) {
      const text = await res.text();
      let error;
      try { error = JSON.parse(text); } catch { error = { message: text }; }
      const err = new Error(`${sql}: ${res.status} ${error.code ?? ""} ${error.message ?? ""}`);
      err.status = res.status;
      err.code = error.code;
      throw err;
    }
    const queryId = res.headers.get("x-shirokuma-query-id") ?? undefined;
    const ctype = res.headers.get("content-type") ?? "";
    let rows;
    if (ctype.includes("json")) {
      const body = await res.json();
      rows = (body.rows ?? []).map((r) => r.map((v) => (v === null || v === undefined ? null : String(v))));
    } else {
      const table = tableFromIPC(new Uint8Array(await res.arrayBuffer()));
      const width = table.schema.fields.length;
      const columns = [];
      for (let c = 0; c < width; c++) {
        const col = table.getChildAt(c);
        columns.push(col ? Array.from(col, (v) => (v === null || v === undefined ? null : String(v))) : []);
      }
      const height = columns.length === 0 ? 0 : columns[0].length;
      rows = Array.from({ length: height }, (_, i) => columns.map((c) => c[i]));
    }
    return { rows, queryId, status: res.status };
  }

  async function fail(sql, code) {
    const res = await post(sql);
    assert.ok(!res.ok, `expected failure for ${sql}`);
    const queryId = res.headers.get("x-shirokuma-query-id") ?? undefined;
    const body = await res.json().catch(() => ({}));
    if (code !== undefined) assert.equal(body.code, code, `${sql}: ${JSON.stringify(body)}`);
    return { ...body, queryId };
  }

  async function waps(table) {
    const { rows } = await query(`SHOW WAPS ON ${table}`);
    return Object.fromEntries(rows.map(([name, state]) => [name, state]));
  }

  async function ids(table) {
    const { rows } = await query(`SELECT id FROM ${table} ORDER BY id`);
    return rows.map((r) => r[0]);
  }

  async function storage() {
    const { rows } = await query("SHOW LIMITS");
    const row = rows.find((r) => r[0] === "storage");
    assert.ok(row, "storage limit row");
    return BigInt(row[2]);
  }

  function gcReports() {
    return [...readFileSync(log, "utf8").matchAll(/GC completed (\d+) (\d+) (\d+)/g)]
      .map((m) => ({ expired: Number(m[1]), unregistered: Number(m[2]), deleted: Number(m[3]) }));
  }

  async function triggerGc(predicate = () => true) {
    const before = gcReports().length;
    if (mode === "workers") {
      const r = await fetch(origin + "/__scheduled?cron=17+18+*+*+*");
      assert.ok(r.ok, "scheduled GC event");
    }
    for (let i = 0; i < 160; i++) {
      const fresh = gcReports().slice(before);
      if (fresh.some(predicate)) return fresh;
      await sleep(250);
    }
    throw Error("no matching GC report after WAP operation");
  }

  const table = `${schema}.wap_orders`;
  const stream = `${schema}.wap_stream`;
  const qualified = `${schema.toUpperCase()}.WAP_ORDERS`;
  const parseObjects = (value) => {
    assert.equal(typeof value, "string", `expected JSON string: ${value}`);
    return JSON.parse(value);
  };
  await query(`CREATE TABLE ${table} (id BIGINT, v VARCHAR, note VARCHAR)`);
  const base = await query(`INSERT INTO ${table} VALUES (1, 'a', NULL), (2, 'b', NULL)`);
  await query(`CREATE STREAM ${stream} ON TABLE ${table}`);

  // The operation identity includes the name-resolution context. The same WRITE
  // WAP SQL in another schema with a same-named table must conflict without
  // creating a candidate or files, while same-context replay still succeeds.
  const database = schema.split(".")[0];
  const otherSchema = `${database}.R06_SCOPE`;
  await query(`CREATE SCHEMA ${otherSchema}`);
  await query(`USE SCHEMA ${schema}`);
  await query("CREATE TABLE W (id BIGINT)");
  await query(`USE SCHEMA ${otherSchema}`);
  await query("CREATE TABLE W (id BIGINT)");
  await query(`USE SCHEMA ${schema}`);
  const scopeOp = operationId();
  const scopeSql = "WRITE WAP SCOPE AS INSERT INTO W VALUES (1)";
  await query(scopeSql, scopeOp);
  assert.equal((await query(`SHOW WAPS ON ${otherSchema}.W`)).rows.length, 0);
  const scopeStorage = await storage();
  await query(`USE SCHEMA ${otherSchema}`);
  await assert.rejects(query(scopeSql, scopeOp), /OPERATION_ID_CONFLICT/);
  assert.equal((await query(`SHOW WAPS ON ${otherSchema}.W`)).rows.length, 0, "no candidate in the other schema");
  assert.equal(await storage(), scopeStorage, "conflicting WRITE WAP creates no files");
  assert.equal((await waps(`${schema}.W`)).SCOPE, "WRITTEN");
  await query(`USE SCHEMA ${schema}`);
  await query(scopeSql, scopeOp);
  assert.equal(Object.keys(await waps(`${schema}.W`)).length, 1, "same-context replay does not add a candidate");

  // Warm the result cache with the base rows before any candidate exists.
  let count = await query(`SELECT COUNT(*) AS c FROM ${table}`);
  assert.deepEqual(count.rows, [["2"]]);

  const qid1 = operationId();
  const write = await query(`WRITE WAP batch1 AS INSERT INTO ${table} (id, v) VALUES (3, 'new')`, qid1);
  // Isolation: normal reads, Time Travel and Streams never see the unpublished row.
  assert.deepEqual(await ids(table), ["1", "2"]);
  assert.deepEqual((await query(`SELECT id, METADATA$ACTION FROM ${stream}`)).rows, []);
  assert.deepEqual((await query(`SELECT id FROM ${table} AT(STATEMENT => '${base.queryId}') ORDER BY id`)).rows, [["1"], ["2"]]);
  assert.equal((await waps(table)).BATCH1, "WRITTEN");
  // The same operation ID replays the recorded result without a second branch commit.
  await query(`WRITE WAP batch1 AS INSERT INTO ${table} (id, v) VALUES (3, 'new')`, qid1);
  assert.equal((await waps(table)).BATCH1, "WRITTEN");

  // An unaudited candidate cannot be published, and a failed audit voids a previous pass.
  await fail(`PUBLISH WAP batch1 ON ${table}`, "INVALID_STATE");
  assert.equal((await waps(table)).BATCH1, "WRITTEN");
  const failedAudit = await fail(`AUDIT WAP batch1 ON ${table} EXPECT ROWS = 4`, "POLICY_VIOLATION");
  assert.equal((await waps(table)).BATCH1, "WRITTEN");
  const auditOk = await query(`AUDIT WAP batch1 ON ${table} EXPECT ROWS = 3`);
  assert.equal((await waps(table)).BATCH1, "AUDITED");
  await fail(`AUDIT WAP batch1 ON ${table} EXPECT ROWS = 2`, "POLICY_VIOLATION");
  assert.equal((await waps(table)).BATCH1, "WRITTEN");
  await fail(`PUBLISH WAP batch1 ON ${table}`, "INVALID_STATE");
  const auditOk2 = await query(`AUDIT WAP batch1 ON ${table} EXPECT ROWS = 3`);
  assert.equal((await waps(table)).BATCH1, "AUDITED");

  // Ordinary GC while a candidate is open must preserve the candidate files:
  // storage stays accounted and re-auditing still reads the full snapshot.
  const candidateStorage = await storage();
  await triggerGc();
  assert.equal(await storage(), candidateStorage, "GC preserves an open WAP candidate");
  await query(`AUDIT WAP batch1 ON ${table} EXPECT ROWS = 3`);
  assert.equal((await waps(table)).BATCH1, "AUDITED");

  // A timestamp strictly between the candidate write and publication must see
  // the old main rows after publication (publication time, not write time).
  const between = new Date(Date.now() + 100).toISOString();
  await sleep(500);
  const published = await query(`PUBLISH WAP batch1 ON ${table}`);
  assert.equal((await waps(table)).BATCH1, "PUBLISHED");
  assert.deepEqual(await ids(table), ["1", "2", "3"]);
  assert.deepEqual((await query(`SELECT id FROM ${table} AT(TIMESTAMP => '${between}') ORDER BY id`)).rows, [["1"], ["2"]]);
  assert.deepEqual((await query(`SELECT id FROM ${table} AT(STATEMENT => '${published.queryId}') ORDER BY id`)).rows, [["1"], ["2"], ["3"]]);
  assert.deepEqual((await query(`SELECT id FROM ${table} BEFORE(STATEMENT => '${published.queryId}') ORDER BY id`)).rows, [["1"], ["2"]]);
  // Stream diff reflects the published append.
  assert.deepEqual((await query(`SELECT id, METADATA$ACTION FROM ${stream}`)).rows, [["3", "INSERT"]]);
  // Result cache is invalidated by the publication.
  count = await query(`SELECT COUNT(*) AS c FROM ${table}`);
  assert.deepEqual(count.rows, [["3"]]);

  // Single publication: neither another PUBLISH nor DISCARD of a published candidate is allowed.
  await fail(`PUBLISH WAP batch1 ON ${table}`, "INVALID_STATE");
  await fail(`DISCARD WAP batch1 ON ${table}`, "INVALID_STATE");
  assert.equal((await waps(table)).BATCH1, "PUBLISHED");
  assert.deepEqual(await ids(table), ["1", "2", "3"]);

  // An empty base table starts the private branch without a parent snapshot.
  const empty = `${schema}.wap_empty`;
  await query(`CREATE TABLE ${empty} (id BIGINT)`);
  await query(`WRITE WAP first AS INSERT INTO ${empty} VALUES (10)`);
  assert.equal((await waps(empty)).FIRST, "WRITTEN");
  await query(`AUDIT WAP first ON ${empty} EXPECT ROWS = 1`);
  await query(`PUBLISH WAP first ON ${empty}`);
  assert.equal((await waps(empty)).FIRST, "PUBLISHED");
  assert.deepEqual(await ids(empty), ["10"]);

  // Conflict with another main append: publish fails without overwriting main, then DISCARD works.
  await query(`WRITE WAP batch2 AS INSERT INTO ${table} (id, v) VALUES (4, 'cancel')`);
  assert.deepEqual(await ids(table), ["1", "2", "3"]);
  await query(`AUDIT WAP batch2 ON ${table} EXPECT ROWS = 4`);
  assert.equal((await waps(table)).BATCH2, "AUDITED");
  await query(`INSERT INTO ${table} (id, v) VALUES (5, 'concurrent')`);
  const failedPublish = await fail(`PUBLISH WAP batch2 ON ${table}`);
  assert.deepEqual(await ids(table), ["1", "2", "3", "5"]);
  assert.equal((await waps(table)).BATCH2, "AUDITED");
  const batch2Discard = await query(`DISCARD WAP batch2 ON ${table}`);
  assert.equal((await waps(table)).BATCH2, "DISCARDED");
  assert.deepEqual(await ids(table), ["1", "2", "3", "5"]);

  // Clean the earlier discarded candidate so the next delta is dedicated to one candidate.
  await triggerGc((r) => r.deleted > 0);
  const baseline = await storage();

  await query(`WRITE WAP batch3 AS INSERT INTO ${table} (id, v) VALUES (6, 'gc')`);
  const withCandidate = await storage();
  assert.ok(withCandidate > baseline, `candidate write increased storage ${baseline} -> ${withCandidate}`);
  await query(`DISCARD WAP batch3 ON ${table}`);
  assert.equal((await waps(table)).BATCH3, "DISCARDED");
  assert.deepEqual(await ids(table), ["1", "2", "3", "5"]);
  const beforeGc = await storage();
  assert.equal(beforeGc, withCandidate, "discard keeps files until GC");
  const reports = await triggerGc((r) => r.deleted > 0);
  const afterGc = await storage();
  assert.ok(reports.some((r) => r.deleted > 0), `GC deleted files: ${JSON.stringify(reports)}`);
  assert.ok(afterGc < beforeGc, `discarded candidate reclaimed ${beforeGc} -> ${afterGc}`);
  assert.deepEqual(await ids(table), ["1", "2", "3", "5"]);

  // Unpublished candidates block DROP TABLE / DROP SCHEMA; adding a row access
  // policy disables WRITE/AUDIT/PUBLISH but keeps DISCARD available.
  await query(`WRITE WAP batch4 AS INSERT INTO ${table} (id, v) VALUES (7, 'guard')`);
  await query(`AUDIT WAP batch4 ON ${table} EXPECT ROWS = 5`);
  assert.equal((await waps(table)).BATCH4, "AUDITED");
  await fail(`DROP TABLE ${table}`, "OBJECT_HAS_DEPENDENTS");
  await fail(`DROP SCHEMA ${schema}`, "OBJECT_HAS_DEPENDENTS");
  await query(`CREATE ROW ACCESS POLICY ${schema}.wap_rap AS (arg BIGINT) RETURNS BOOLEAN -> arg > 0`);
  await query(`ALTER TABLE ${table} ADD ROW ACCESS POLICY ${schema}.wap_rap ON (id)`);
  await fail(`AUDIT WAP batch4 ON ${table} EXPECT ROWS = 5`, "FEATURE_NOT_SUPPORTED");
  await fail(`PUBLISH WAP batch4 ON ${table}`, "FEATURE_NOT_SUPPORTED");
  await fail(`WRITE WAP batch5 AS INSERT INTO ${table} (id, v) VALUES (8, 'new')`, "FEATURE_NOT_SUPPORTED");
  assert.equal((await waps(table)).BATCH4, "AUDITED");
  await query(`DISCARD WAP batch4 ON ${table}`);
  assert.equal((await waps(table)).BATCH4, "DISCARDED");
  assert.deepEqual(await ids(table), ["1", "2", "3", "5"]);

  // Access history records successful WRITE/AUDIT/PUBLISH profiles, never raw SQL or metadata statements.
  const history = await query(
    "SELECT QUERY_ID, DIRECT_OBJECTS_ACCESSED, BASE_OBJECTS_ACCESSED, OBJECTS_MODIFIED " +
    "FROM SHIROKUMA.ACCOUNT_USAGE.ACCESS_HISTORY",
  );
  const historyRow = (queryId, label) => {
    const row = history.rows.find((r) => r[0] === queryId);
    assert.ok(row, `ACCESS_HISTORY missing ${label} ${queryId}`);
    return row;
  };
  const writeRow = historyRow(write.queryId, "write");
  const writeModified = parseObjects(writeRow[3]);
  assert.equal(writeModified.length, 1);
  assert.equal(writeModified[0].objectDomain, "TABLE");
  assert.equal(writeModified[0].objectName, qualified);
  assert.deepEqual(writeModified[0].columns.map((c) => c.columnName).sort(), ["ID", "V"]);
  assert.deepEqual(parseObjects(writeRow[1]), []);
  assert.deepEqual(parseObjects(writeRow[2]), []);

  const auditRow = historyRow(auditOk.queryId, "audit");
  const auditDirect = parseObjects(auditRow[1]);
  const auditBase = parseObjects(auditRow[2]);
  assert.deepEqual(auditDirect.map((o) => o.objectName), [qualified]);
  assert.deepEqual(auditDirect[0].columns, []);
  assert.deepEqual(auditBase.map((o) => o.objectName), [qualified]);
  assert.deepEqual(auditBase[0].columns, []);
  assert.deepEqual(parseObjects(auditRow[3]), []);
  historyRow(auditOk2.queryId, "re-audit");

  const publishRow = historyRow(published.queryId, "publish");
  const publishModified = parseObjects(publishRow[3]);
  assert.equal(publishModified.length, 1);
  assert.equal(publishModified[0].objectName, qualified);
  assert.deepEqual(publishModified[0].columns.map((c) => c.columnName).sort(), ["ID", "V"]);
  assert.deepEqual(parseObjects(publishRow[1]), []);
  assert.deepEqual(parseObjects(publishRow[2]), []);

  for (const [label, queryId] of [
    ["discard", batch2Discard.queryId],
    ["failed audit", failedAudit.queryId],
    ["failed publish", failedPublish.queryId],
  ]) {
    if (queryId !== undefined) {
      assert.equal(history.rows.some((r) => r[0] === queryId), false, `${label} must not be in ACCESS_HISTORY`);
    }
  }
  const historyText = JSON.stringify(history.rows);
  for (const literal of ["WRITE WAP", "AUDIT WAP", "PUBLISH WAP", "DISCARD WAP", "'new'", "'cancel'", "'guard'"]) {
    assert.equal(historyText.includes(literal), false, `ACCESS_HISTORY leaked ${literal}`);
  }
}
