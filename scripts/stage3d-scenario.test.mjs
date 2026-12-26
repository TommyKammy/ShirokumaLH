#!/usr/bin/env node
// Offline regression tests for the 3D-03 distribution local scenario.
// No real engine, edge, Lakekeeper, SeaweedFS, Superset or external network is
// used. The only HTTP server is an ephemeral 127.0.0.1 mock in one test.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createServer } from "node:http";
import { chmodSync, existsSync, mkdtempSync, rmSync, statSync, symlinkSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import test from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import {
  ARROW_STREAM,
  SAMPLE_VERSION,
  buildBiEnv,
  buildCreateTableSql,
  buildIncrementalSql,
  buildInsertSql,
  createSqlClient,
  loadScenarioBundle,
  makeRunTag,
  parseBiResult,
  parseQualifiedName,
  redactSecrets,
  runHook,
  runLiveBi,
  secretValues,
  selectBiPython,
  sqlStringLiteral,
  validateBiResult,
  validateHookEnv,
  validateLoopbackUrl,
  validateScenarioBundle,
} from "./stage3d-scenario.mjs";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const HOOK = join(ROOT, "scripts", "stage3d-scenario.mjs");
const requireFromEdge = createRequire(join(ROOT, "apps", "edge", "package.json"));
const arrow = await import(pathToFileURL(requireFromEdge.resolve("apache-arrow")).href);

function baseEnv(overrides = {}) {
  return {
    LH_URL: "http://127.0.0.1:8948",
    LH_TARGET: "native",
    LH_PAT: "pat-secret-A",
    LH_PAT2: "pat-secret-B",
    LH_ADMIN_TOKEN: "admin-secret-C",
    LH_USER_A_TOKEN: "user-secret-D",
    LH_TABLE: "S3C_DB.S.SHARED",
    LH_ROLE_A: "S3C_ROLE_A",
    LH_ROLE_B: "S3C_ROLE_B",
    ...overrides,
  };
}

function assertNoSecrets(text, secrets) {
  for (const secret of secrets) assert.equal(text.includes(secret), false, "secret leaked");
}

function sortDiff(rows) {
  return rows.map((row) => ({ ...row })).sort((a, b) =>
    a.id !== b.id ? a.id - b.id : (a.action < b.action ? -1 : a.action > b.action ? 1 : 0));
}

/** Stateful fake SQL API for executeScenario/runHook offline coverage. */
function makeFakeBackend({ values, bundle, tag }) {
  const { sample, expected } = bundle;
  const db = `S3D_DB_${tag}`;
  const q = (name) => `${db}.S.${name}`;
  const sales = q("SALES");
  const baseline = q("SALES_BASELINE");
  const targetTable = q("SALES_TARGET");
  const biTable = q("BI_SALES");
  const changes = q("SALES_CHANGES");
  const stream = q("SALES_STREAM");
  const task = q("SALES_COLLECT_TASK");
  const warehouse = "S3D_WH_FAKE";
  const expectedDiff = sortDiff(expected.incremental.streamDiff);
  const rowId = (id) => `row-${tag}-${id}`;
  const cloneRows = (rows) => rows.map((row) => row.slice());
  const state = {
    db,
    tables: new Map(),
    grants: new Map(),
    history: new Map(),
    qidCounter: 0,
    streamCreated: false,
    changesDone: false,
    streamConsumed: false,
    taskCreated: false,
    taskRuns: 0,
    taskRunId: "00000000-0000-4000-9000-000000000001",
    dropped: false,
    cleanupSql: [],
    seenSql: [],
    biCalled: false,
    biTable: null,
  };
  const ok = (columns = ["STATUS"], rows = [["Statement executed successfully."]], queryId) =>
    ({ status: 200, columns, rows, queryId });
  const denied = () => ({
    status: 404, columns: [], rows: [], code: "OBJECT_NOT_FOUND", message: "Object does not exist",
  });
  const nextQid = () => {
    state.qidCounter++;
    return `00000000-0000-4000-8000-${String(state.qidCounter).padStart(12, "0")}`;
  };
  const recordDml = (table, before, after) => {
    const qid = nextQid();
    state.history.set(qid, { table, before: cloneRows(before), after: cloneRows(after) });
    return qid;
  };
  const parseInsertValues = (sql) => {
    const index = sql.indexOf(" VALUES ");
    if (index < 0) throw new Error(`fake: no VALUES in ${sql}`);
    const tail = sql.slice(index + " VALUES ".length);
    const rows = [];
    const re = /\(\s*(-?\d+)\s*,\s*'((?:[^']|'')*)'\s*,\s*(-?\d+)\s*\)/g;
    let match;
    while ((match = re.exec(tail)) !== null) {
      rows.push([Number(match[1]), match[2].replace(/''/g, "'"), Number(match[3])]);
    }
    if (rows.length === 0) throw new Error(`fake: no parsed values in ${sql}`);
    return rows;
  };
  const tableRows = (name) => {
    if (!state.tables.has(name)) throw new Error(`fake: missing table ${name}`);
    return state.tables.get(name);
  };
  const roleFor = (token) => {
    if (token === values.adminToken) return null;
    if (token === values.pat || token === values.userToken) return values.roleA;
    if (token === values.pat2) return values.roleB;
    return "UNKNOWN";
  };
  const canRead = (token, table) => {
    const role = roleFor(token);
    return role === null || (state.grants.get(role)?.has(table) ?? false);
  };
  const diffCounts = (source, destination) => {
    const s = new Map(tableRows(source).map((row) => [row[0], row]));
    const t = new Map(tableRows(destination).map((row) => [row[0], row]));
    let sourceOnly = 0;
    let targetOnly = 0;
    let valueDiff = 0;
    for (const [id, row] of s) {
      if (!t.has(id)) sourceOnly++;
      else if (row[1] !== t.get(id)[1] || row[2] !== t.get(id)[2]) valueDiff++;
    }
    for (const id of t.keys()) if (!s.has(id)) targetOnly++;
    return [[sourceOnly], [targetOnly], [valueDiff]];
  };
  const selectRows = (sql) => {
    const match = sql.match(
      /^SELECT ID, REGION, AMOUNT FROM (\S+)(?: (AT|BEFORE)\(STATEMENT => '([0-9a-fA-F-]+)'\))? ORDER BY ID$/,
    );
    if (!match) return null;
    const table = match[1];
    if (match[2]) {
      const history = state.history.get(match[3]);
      if (!history || history.table !== table) throw new Error(`fake: no statement history for ${match[3]}`);
      return cloneRows(match[2] === "AT" ? history.after : history.before);
    }
    return cloneRows(tableRows(table));
  };
  async function request(token, sql) {
    state.seenSql.push(sql);
    if (sql === "SELECT CURRENT_ROLE() AS R, CURRENT_WAREHOUSE() AS W") {
      return ok(["R", "W"], [["ACCOUNTADMIN", warehouse]]);
    }
    let match = sql.match(/^CREATE DATABASE (\S+)$/);
    if (match) {
      if (match[1] !== db) throw new Error(`fake: unexpected database ${match[1]}`);
      return ok();
    }
    if (sql === `CREATE SCHEMA ${db}.S`) return ok();
    match = sql.match(
      /^SELECT ID, REGION, AMOUNT FROM (\S+)(?: (AT|BEFORE)\(STATEMENT => '([0-9a-fA-F-]+)'\))? ORDER BY ID$/,
    );
    if (match) {
      const table = match[1];
      if (!canRead(token, table)) return denied();
      const rows = selectRows(sql);
      return ok(["ID", "REGION", "AMOUNT"], rows);
    }
    match = sql.match(/^CREATE TABLE (\S+) CLONE (\S+)(?: AT\(STATEMENT => '([0-9a-fA-F-]+)'\))?$/);
    if (match) {
      const destination = match[1];
      const source = match[2];
      let rows;
      if (match[3]) {
        const history = state.history.get(match[3]);
        if (!history || history.table !== source) throw new Error("fake: bad clone statement");
        rows = cloneRows(history.after);
      } else {
        rows = cloneRows(tableRows(source));
      }
      state.tables.set(destination, rows);
      return ok();
    }
    match = sql.match(/^CREATE TABLE (\S+) \(.+\)$/);
    if (match) {
      state.tables.set(match[1], []);
      return ok();
    }
    match = sql.match(/^GRANT SELECT ON TABLE (\S+) TO ROLE (\S+)$/);
    if (match) {
      if (!state.grants.has(match[2])) state.grants.set(match[2], new Set());
      state.grants.get(match[2]).add(match[1]);
      return ok();
    }
    if (/^GRANT USAGE ON (?:DATABASE|SCHEMA) \S+ TO ROLE \S+$/.test(sql)) return ok();
    match = sql.match(/^CREATE STREAM (\S+) ON TABLE (\S+)$/);
    if (match) {
      if (match[1] !== stream || match[2] !== sales) throw new Error("fake: unexpected stream");
      state.streamCreated = true;
      return ok();
    }
    match = sql.match(/^CREATE TASK (\S+) WAREHOUSE = (\S+) AS INSERT INTO (\S+) SELECT ID, REGION, AMOUNT, METADATA\$ACTION, METADATA\$ISUPDATE, METADATA\$ROW_ID FROM (\S+)$/);
    if (match) {
      if (match[1] !== task || match[2] !== warehouse || match[3] !== changes || match[4] !== stream) {
        throw new Error("fake: unexpected task definition");
      }
      state.taskCreated = true;
      return ok();
    }
    if (sql === `EXECUTE TASK ${task}`) {
      if (!state.taskCreated) throw new Error("fake: task not defined");
      state.taskRuns = 1;
      state.streamConsumed = true;
      state.tables.set(changes, expectedDiff.map((row) => [
        row.id, row.region, row.amount, row.action, row.isUpdate, rowId(row.id),
      ]));
      return ok(["STATUS"], [[`${expectedDiff.length}`]]);
    }
    match = sql.match(/^SELECT SYSTEM\$STREAM_HAS_DATA\('([^']+)'\) AS HAS_DATA$/);
    if (match) {
      if (match[1] !== stream) throw new Error("fake: unexpected stream check");
      const has = state.streamCreated && state.changesDone && !state.streamConsumed;
      return ok(["HAS_DATA"], [[has]]);
    }
    if (sql === `SELECT ID, REGION, AMOUNT, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM ${stream} ORDER BY ID, METADATA$ACTION`) {
      const rows = state.streamCreated && state.changesDone && !state.streamConsumed
        ? expectedDiff.map((row) => [
          row.id, row.region, row.amount, row.action, row.isUpdate, rowId(row.id),
        ])
        : [];
      return ok(["ID", "REGION", "AMOUNT", "METADATA$ACTION", "METADATA$ISUPDATE", "METADATA$ROW_ID"], rows);
    }
    if (sql === `SELECT ID, REGION, AMOUNT, CHANGE_ACTION, IS_UPDATE, ROW_ID FROM ${changes} ORDER BY ID, CHANGE_ACTION`) {
      const rows = cloneRows(tableRows(changes)).sort((a, b) =>
        a[0] !== b[0] ? a[0] - b[0] : (a[3] < b[3] ? -1 : a[3] > b[3] ? 1 : 0));
      return ok(["ID", "REGION", "AMOUNT", "CHANGE_ACTION", "IS_UPDATE", "ROW_ID"], rows);
    }
    if (sql === "SELECT NAME, DATABASE_NAME, SCHEMA_NAME, STATE, RUN_ID, ERROR_CODE FROM TABLE(INFORMATION_SCHEMA.TASK_HISTORY())") {
      const rows = state.taskRuns > 0
        ? [["SALES_COLLECT_TASK", db, "S", "SUCCEEDED", state.taskRunId, null]]
        : [];
      return ok(["NAME", "DATABASE_NAME", "SCHEMA_NAME", "STATE", "RUN_ID", "ERROR_CODE"], rows);
    }
    match = sql.match(/^DELETE FROM (\S+) WHERE ID IN \(SELECT ID FROM (\S+) WHERE CHANGE_ACTION = 'DELETE'\)$/);
    if (match) {
      const destination = match[1];
      const changeTable = match[2];
      const deleted = new Set(tableRows(changeTable)
        .filter((row) => row[3] === "DELETE")
        .map((row) => row[0]));
      state.tables.set(destination, tableRows(destination).filter((row) => !deleted.has(row[0])));
      return ok();
    }
    match = sql.match(/^MERGE INTO (\S+) AS t USING \(SELECT ID, REGION, AMOUNT FROM (\S+) WHERE CHANGE_ACTION = 'INSERT'\) AS s ON t\.ID = s\.ID WHEN MATCHED THEN UPDATE SET REGION = s\.REGION, AMOUNT = s\.AMOUNT WHEN NOT MATCHED THEN INSERT \(ID, REGION, AMOUNT\) VALUES \(s\.ID, s\.REGION, s\.AMOUNT\)$/);
    if (match) {
      const destination = match[1];
      const changeTable = match[2];
      const rows = tableRows(destination);
      for (const change of tableRows(changeTable).filter((row) => row[3] === "INSERT")) {
        const existing = rows.find((row) => row[0] === change[0]);
        if (existing) {
          existing[1] = change[1];
          existing[2] = change[2];
        } else {
          rows.push([change[0], change[1], change[2]]);
        }
      }
      rows.sort((a, b) => a[0] - b[0]);
      return ok();
    }
    match = sql.match(/^SELECT COUNT\(\*\) AS N FROM (\S+) AS s LEFT JOIN (\S+) AS t ON s\.ID = t\.ID WHERE t\.ID IS NULL$/);
    if (match) return ok(["N"], [diffCounts(match[1], match[2]).at(0)]);
    match = sql.match(/^SELECT COUNT\(\*\) AS N FROM (\S+) AS t LEFT JOIN (\S+) AS s ON t\.ID = s\.ID WHERE s\.ID IS NULL$/);
    if (match) return ok(["N"], [diffCounts(match[2], match[1]).at(1)]);
    match = sql.match(/^SELECT COUNT\(\*\) AS N FROM (\S+) AS s JOIN (\S+) AS t ON s\.ID = t\.ID WHERE s\.REGION <> t\.REGION OR s\.AMOUNT <> t\.AMOUNT$/);
    if (match) return ok(["N"], [diffCounts(match[1], match[2]).at(2)]);
    match = sql.match(/^INSERT INTO (\S+) \(ID, REGION, AMOUNT\) VALUES (.+)$/);
    if (match) {
      const table = match[1];
      const rows = tableRows(table);
      const before = cloneRows(rows);
      rows.push(...parseInsertValues(sql));
      const qid = recordDml(table, before, rows);
      if (table === sales && state.streamCreated) state.changesDone = true;
      return ok(["STATUS"], [["1"]], qid);
    }
    match = sql.match(/^UPDATE (\S+) SET REGION = '((?:[^']|'')*)', AMOUNT = (-?\d+) WHERE ID = (\d+)$/);
    if (match) {
      const table = match[1];
      const rows = tableRows(table);
      const before = cloneRows(rows);
      const region = match[2].replace(/''/g, "'");
      const amount = Number(match[3]);
      const id = Number(match[4]);
      const row = rows.find((item) => item[0] === id);
      if (!row) throw new Error(`fake: update missing row ${id}`);
      row[1] = region;
      row[2] = amount;
      const qid = recordDml(table, before, rows);
      if (table === sales && state.streamCreated) state.changesDone = true;
      return ok(["STATUS"], [["1"]], qid);
    }
    match = sql.match(/^UPDATE (\S+) SET AMOUNT = 999 WHERE ID = (\d+)$/);
    if (match) {
      const table = match[1];
      const rows = tableRows(table);
      const before = cloneRows(rows);
      const row = rows.find((item) => item[0] === Number(match[2]));
      if (!row) throw new Error("fake: clone update missing row");
      row[2] = 999;
      return ok(["STATUS"], [["1"]], recordDml(table, before, rows));
    }
    match = sql.match(/^DELETE FROM (\S+) WHERE ID = (\d+)$/);
    if (match) {
      const table = match[1];
      const before = cloneRows(tableRows(table));
      const rows = tableRows(table).filter((row) => row[0] !== Number(match[2]));
      state.tables.set(table, rows);
      const qid = recordDml(table, before, rows);
      if (table === sales && state.streamCreated) state.changesDone = true;
      return ok(["STATUS"], [["1"]], qid);
    }
    if (sql === `DROP DATABASE IF EXISTS ${db}`) {
      state.dropped = true;
      state.cleanupSql.push(sql);
      for (const name of [...state.tables.keys()]) {
        if (name.startsWith(`${db}.`)) state.tables.delete(name);
      }
      return ok();
    }
    match = sql.match(/^SHOW DATABASES LIKE '(\S+)'$/);
    if (match) return ok(["NAME"], state.dropped || match[1] !== db ? [] : [[db]]);
    throw new Error(`fake backend: unexpected SQL: ${sql}`);
  }
  async function runBi({ table }) {
    state.biCalled = true;
    state.biTable = table;
    assert.equal(table, biTable);
    const rows = tableRows(table);
    rows.push(expected.bi.insertedRow.slice());
    rows.sort((a, b) => a[0] - b[0]);
    return {
      mode: "live",
      database_id: 1,
      dataset_id: 2,
      chart_id: 3,
      before: expected.bi.before,
      after: expected.bi.after,
      screenshots: [],
      external_blocked: [],
      fixture: {},
    };
  }
  return { request, runBi, state };
}

test("hook is executable and documents environment, pinning and exit codes", () => {
  const mode = statSync(HOOK).mode;
  assert.ok((mode & 0o111) !== 0, "stage3d-scenario.mjs must be executable");
  const res = spawnSync(process.execPath, [HOOK, "--help"], { cwd: ROOT, encoding: "utf8" });
  assert.equal(res.status, 0);
  for (const token of [
    "LH_URL", "LH_TARGET", "LH_PAT", "LH_PAT2", "LH_ADMIN_TOKEN", "LH_TABLE",
    "LH_ROLE_A", "LH_ROLE_B", "LH_USER_A_TOKEN", "LH_3D_BI_PYTHON", "stage3d-sample/v1",
    "Exit codes: 0 pass, 1 runtime/cleanup failure, 2 usage/preflight failure",
  ]) {
    assert.match(res.stdout, new RegExp(token.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")));
  }
});

test("loopback URL and qualified names reject unsafe values", () => {
  assert.equal(validateLoopbackUrl("http://127.0.0.1:8948"), "http://127.0.0.1:8948");
  assert.equal(validateLoopbackUrl("http://localhost:8949/"), "http://localhost:8949");
  assert.equal(validateLoopbackUrl("http://[::1]:8950"), "http://[::1]:8950");
  for (const bad of [
    "https://localhost:8948", "http://example.com:8948", "http://user:pass@localhost:8948",
    "http://localhost:8948/path", "http://localhost:8948?x=1", "http://localhost:8948#x", "",
  ]) {
    assert.throws(() => validateLoopbackUrl(bad), /LH_URL/);
  }
  const parsed = parseQualifiedName("S3C_DB.S.SHARED", "LH_TABLE");
  assert.equal(parsed.database, "S3C_DB");
  assert.equal(parsed.schema, "S");
  assert.equal(parsed.object, "SHARED");
  for (const bad of ["S3C_DB.S", "S3C_DB.S.shared", "S3C_DB.S.SHARED; DROP TABLE x", "S3C_DB..SHARED"]) {
    assert.throws(() => parseQualifiedName(bad, "LH_TABLE"), /LH_TABLE/);
  }
});

test("hook environment validation and secret collection", () => {
  const env = baseEnv();
  const values = validateHookEnv(env);
  assert.equal(values.origin, "http://127.0.0.1:8948");
  assert.equal(values.target, "native");
  assert.equal(values.table.qualified, "S3C_DB.S.SHARED");
  assert.equal(values.roleA, "S3C_ROLE_A");
  assert.equal(values.roleB, "S3C_ROLE_B");
  assert.deepEqual(secretValues(env), [
    "pat-secret-A", "pat-secret-B", "admin-secret-C", "user-secret-D",
  ]);
  assert.throws(() => validateHookEnv(baseEnv({ LH_TARGET: "cloudflare" })), /LH_TARGET/);
  assert.throws(() => validateHookEnv(baseEnv({ LH_URL: "https://example.com" })), /LH_URL/);
  assert.throws(() => validateHookEnv(baseEnv({ LH_PAT2: "pat-secret-A" })), /distinct/);
  assert.throws(() => validateHookEnv(baseEnv({ LH_ROLE_A: "lower" })), /LH_ROLE_A/);
  assert.throws(() => validateHookEnv(baseEnv({ LH_ROLE_B: "S3C_ROLE_A" })), /distinct roles/);
  const missing = baseEnv();
  delete missing.LH_USER_A_TOKEN;
  assert.throws(() => validateHookEnv(missing), /LH_USER_A_TOKEN/);
});

test("secret redaction removes secret values and Bearer credentials", () => {
  const out = redactSecrets(
    "a=SECRET_LONG b=SECRET header=Bearer abc.DEF-123 tail",
    ["SECRET", "SECRET_LONG"],
  );
  assert.equal(out.includes("SECRET_LONG"), false);
  assert.equal(out.includes("SECRET"), false);
  assert.equal(out.includes("abc.DEF-123"), false);
  assert.match(out, /Bearer \[redacted\]/);
  assert.ok(out.endsWith("tail"));
});

test("pinned sample and expected files load and cross-check every phase", () => {
  const bundle = loadScenarioBundle();
  assert.equal(bundle.sample.schema, SAMPLE_VERSION);
  assert.deepEqual(bundle.sample.rows, [
    [1, "east", 10], [2, "west", 20], [3, "east", 15], [4, "north", 5], [5, "west", 25],
  ]);
  assert.deepEqual(bundle.expected.incremental.finalRows, [
    [1, "east", 10], [2, "west", 21], [3, "east", 16],
    [5, "west", 25], [6, "east", 12], [7, "north", 8],
  ]);
  assert.equal(bundle.expected.incremental.streamDiff.length, 7);
  assert.deepEqual(bundle.expected.recovery.preDiff, { sourceOnly: 2, targetOnly: 1, valueDiff: 2 });
  assert.deepEqual(bundle.expected.bi.after.lh, [1, 7]);

  const badFinal = structuredClone(bundle);
  badFinal.expected.incremental.finalRows[0][2] = 999;
  assert.throws(() => validateScenarioBundle(badFinal.sample, badFinal.expected), /incremental\.finalRows/);
  const badDiff = structuredClone(bundle);
  badDiff.expected.incremental.streamDiff[0].action = "INSERT";
  assert.throws(() => validateScenarioBundle(badDiff.sample, badDiff.expected), /incremental\.streamDiff/);
  const badBi = structuredClone(bundle);
  badBi.expected.bi.after.lh = [1, 8];
  assert.throws(() => validateScenarioBundle(badBi.sample, badBi.expected), /bi\.after/);
  const badStep = structuredClone(bundle);
  badStep.sample.incremental.steps[1].id = 999;
  assert.throws(() => validateScenarioBundle(badStep.sample, badStep.expected), /missing ID 999/);
  const badSchema = structuredClone(bundle);
  badSchema.sample.schema = "stage3d-sample/v2";
  assert.throws(() => validateScenarioBundle(badSchema.sample, badSchema.expected), /unsupported sample schema/);
});

test("SQL builders and run tags are deterministic and injection-safe", () => {
  assert.equal(sqlStringLiteral("O'Brien"), "'O''Brien'");
  assert.equal(
    buildCreateTableSql("S3D_DB_X.S.SALES"),
    "CREATE TABLE S3D_DB_X.S.SALES (ID BIGINT NOT NULL, REGION VARCHAR, AMOUNT BIGINT)",
  );
  assert.equal(
    buildInsertSql("S3D_DB_X.S.SALES", undefined, [[1, "east", 10]]),
    "INSERT INTO S3D_DB_X.S.SALES (ID, REGION, AMOUNT) VALUES (1, 'east', 10)",
  );
  assert.equal(
    buildIncrementalSql("S3D_DB_X.S.SALES", { kind: "update", id: 2, region: "west", amount: 21 }),
    "UPDATE S3D_DB_X.S.SALES SET REGION = 'west', AMOUNT = 21 WHERE ID = 2",
  );
  assert.equal(
    buildIncrementalSql("S3D_DB_X.S.SALES", { kind: "delete", id: 4 }),
    "DELETE FROM S3D_DB_X.S.SALES WHERE ID = 4",
  );
  assert.throws(() => buildCreateTableSql("bad; DROP"), /invalid/);
  assert.throws(() => sqlStringLiteral(1), /string/);
  const a = makeRunTag("native", 1_800_000_000_000, "a1b2c3");
  const b = makeRunTag("workers", 1_800_000_000_000, "a1b2c3");
  assert.match(a, /^S3D_[A-Z0-9_]+_NATIVE$/);
  assert.match(b, /^S3D_[A-Z0-9_]+_WORKERS$/);
  assert.notEqual(a, b);
  assert.throws(() => makeRunTag("cloudflare"), /unknown target/);
  assert.throws(() => makeRunTag("native", 1, "../bad"), /invalid run suffix/);
});

test("full offline scenario runs, integrates BI, and removes only its own database", async () => {
  const env = baseEnv();
  const values = validateHookEnv(env);
  const bundle = loadScenarioBundle();
  const tag = makeRunTag("native", 1_800_000_000_000, "a1b2c3");
  const fake = makeFakeBackend({ values, bundle, tag });
  const logs = [];
  const errors = [];
  const secrets = secretValues(env);
  const code = await runHook({
    env,
    deps: {
      tag,
      request: fake.request,
      runBi: fake.runBi,
      log: (line) => logs.push(line),
      errorLog: (line) => errors.push(line),
    },
  });
  assert.equal(code, 0, errors.join("\n"));
  assert.equal(fake.state.dropped, true);
  assert.equal(fake.state.biCalled, true);
  assert.equal(fake.state.biTable, `${fake.state.db}.S.BI_SALES`);
  assert.equal(fake.state.cleanupSql.length, 1);
  assert.equal(fake.state.cleanupSql[0], `DROP DATABASE IF EXISTS ${fake.state.db}`);
  assert.ok(fake.state.db.startsWith("S3D_DB_S3D_"));
  assert.ok(fake.state.seenSql.some((sql) => sql.startsWith("CREATE STREAM ")));
  assert.ok(fake.state.seenSql.some((sql) => sql.startsWith("CREATE TASK ")));
  assert.ok(fake.state.seenSql.some((sql) => sql.startsWith("EXECUTE TASK ")));
  assert.ok(fake.state.seenSql.some((sql) => sql.startsWith("MERGE INTO ")));
  assert.ok(fake.state.seenSql.some((sql) => sql.includes("AT(STATEMENT =>")));
  assert.ok(fake.state.seenSql.some((sql) => sql.includes("BEFORE(STATEMENT =>")));
  for (const sql of fake.state.seenSql) {
    assert.ok(!/^DROP (?:ROLE|USER|WAREHOUSE|TABLE)\b/.test(sql), sql);
    assert.ok(!/^REVOKE\b/.test(sql), sql);
    assert.ok(!sql.includes("S3C_DB"), sql);
  }
  const text = logs.join("\n") + errors.join("\n");
  assertNoSecrets(text, secrets);
  assert.match(text, /cleanup: dropped own database/);
  assert.match(logs.join("\n"), /OK: \[3d native\]/);
  assert.equal(errors.length, 0);
});

test("runtime failure still cleans up its own database and hides credentials", async () => {
  const env = baseEnv();
  const values = validateHookEnv(env);
  const bundle = loadScenarioBundle();
  const tag = makeRunTag("workers", 1_800_000_000_000, "a1b2c3");
  const bad = structuredClone(bundle);
  bad.expected.initial.rows[0][2] = 999;
  const fake = makeFakeBackend({ values, bundle, tag });
  const logs = [];
  const errors = [];
  const code = await runHook({
    env: { ...env, LH_TARGET: "workers" },
    deps: {
      tag,
      bundle: bad,
      request: fake.request,
      runBi: fake.runBi,
      log: (line) => logs.push(line),
      errorLog: (line) => errors.push(line),
    },
  });
  assert.equal(code, 1);
  assert.equal(fake.state.dropped, true);
  assert.match(errors.join("\n"), /initial sample rows/);
  const text = logs.join("\n") + errors.join("\n");
  assertNoSecrets(text, secretValues(env));
});

test("BI failure is redacted, exits nonzero, and still drops the scenario database", async () => {
  const env = baseEnv();
  const values = validateHookEnv(env);
  const bundle = loadScenarioBundle();
  const tag = makeRunTag("native", 1_800_000_000_000, "a1b2c3");
  const fake = makeFakeBackend({ values, bundle, tag });
  const logs = [];
  const errors = [];
  const code = await runHook({
    env,
    deps: {
      tag,
      request: fake.request,
      runBi: async () => {
        throw new Error(`BI failed with ${values.pat} Bearer ${values.pat2}`);
      },
      log: (line) => logs.push(line),
      errorLog: (line) => errors.push(line),
    },
  });
  assert.equal(code, 1);
  assert.equal(fake.state.dropped, true);
  const text = logs.join("\n") + errors.join("\n");
  assertNoSecrets(text, secretValues(env));
  assert.match(text, /\[redacted\]/);
  assert.match(text, /cleanup: dropped own database/);
});

test("cleanup failure is reported as nonzero and includes the original failure", async () => {
  const env = baseEnv();
  const values = validateHookEnv(env);
  const bundle = loadScenarioBundle();
  const tag = makeRunTag("native", 1_800_000_000_000, "a1b2c3");
  const fake = makeFakeBackend({ values, bundle, tag });
  const logs = [];
  const errors = [];
  const request = async (token, sql) => {
    if (sql.startsWith("DROP DATABASE")) {
      fake.state.seenSql.push(sql);
      return { status: 500, columns: [], rows: [], code: "INTERNAL_ERROR", message: "drop failed" };
    }
    return fake.request(token, sql);
  };
  const code = await runHook({
    env,
    deps: {
      tag,
      request,
      runBi: fake.runBi,
      log: (line) => logs.push(line),
      errorLog: (line) => errors.push(line),
    },
  });
  assert.equal(code, 1);
  assert.match(errors.join("\n"), /cleanup own database .* failed/);
  assertNoSecrets(logs.join("\n") + errors.join("\n"), secretValues(env));
});

test("CREATE DATABASE collision, denial and unknown response issue no DROP and report confirmation steps", async () => {
  const env = baseEnv();
  const values = validateHookEnv(env);
  const bundle = loadScenarioBundle();
  const tag = makeRunTag("native", 1_800_000_000_000, "a1b2c3");
  const failures = [
    {
      name: "collision",
      respond: () => ({
        status: 409, columns: [], rows: [], code: "OBJECT_ALREADY_EXISTS", message: "Database already exists",
      }),
    },
    {
      name: "permission denial",
      respond: () => ({
        status: 403, columns: [], rows: [], code: "INSUFFICIENT_PRIVILEGES", message: "not allowed",
      }),
    },
    {
      name: "unknown response",
      throw: () => new Error("fetch failed: connection closed"),
    },
  ];
  for (const failure of failures) {
    const fake = makeFakeBackend({ values, bundle, tag });
    const logs = [];
    const errors = [];
    const request = async (token, sql) => {
      if (sql.startsWith("CREATE DATABASE ")) {
        fake.state.seenSql.push(sql);
        if (failure.throw) throw failure.throw();
        return failure.respond();
      }
      return fake.request(token, sql);
    };
    const code = await runHook({
      env,
      deps: {
        tag,
        request,
        runBi: fake.runBi,
        log: (line) => logs.push(line),
        errorLog: (line) => errors.push(line),
      },
    });
    assert.equal(code, 1, failure.name);
    assert.equal(fake.state.dropped, false, failure.name);
    assert.equal(fake.state.seenSql.some((sql) => /^DROP DATABASE\b/.test(sql)), false, failure.name);
    assert.equal(fake.state.seenSql.some((sql) => sql.startsWith("SHOW DATABASES LIKE")), false, failure.name);
    const text = logs.join("\n") + "\n" + errors.join("\n");
    assert.match(text, /was not confirmed/, failure.name);
    assert.match(text, /No DROP DATABASE was issued/, failure.name);
    assert.ok(text.includes(`SHOW DATABASES LIKE '${fake.state.db}'`), failure.name);
    assert.equal(text.includes("cleanup: dropped own database"), false, failure.name);
    assertNoSecrets(text, secretValues(env));
  }
});

test("symlinked launch executes main and preserves help, unknown-argument and preflight exit codes", () => {
  const temp = mkdtempSync(join(tmpdir(), "lh3d-symlink-test-"));
  try {
    const link = join(temp, "stage3d-scenario-link.mjs");
    symlinkSync(HOOK, link);
    const help = spawnSync(process.execPath, [link, "--help"], { cwd: ROOT, encoding: "utf8" });
    assert.equal(help.status, 0);
    assert.match(help.stdout, /usage: scripts\/stage3d-scenario\.mjs/);
    const unknown = spawnSync(process.execPath, [link, "--unknown"], { cwd: ROOT, encoding: "utf8" });
    assert.equal(unknown.status, 2);
    assert.match(unknown.stderr, /unknown argument/);
    const preflight = spawnSync(process.execPath, [link], {
      cwd: ROOT,
      env: {
        PATH: process.env.PATH ?? "/usr/bin:/bin",
        ...baseEnv({ LH_URL: "https://example.com" }),
      },
      encoding: "utf8",
    });
    assert.equal(preflight.status, 2);
    const text = preflight.stdout + "\n" + preflight.stderr;
    assert.match(text, /\[3d preflight\]/);
    assertNoSecrets(text, secretValues(baseEnv()));
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
});

test("preflight failures exit 2 without requesting SQL or leaking secrets", async () => {
  const badEnv = baseEnv({ LH_URL: "https://example.com" });
  const logs = [];
  const errors = [];
  let called = false;
  const code = await runHook({
    env: badEnv,
    deps: {
      request: () => { called = true; throw new Error("must not be called"); },
      runBi: async () => ({ mode: "live" }),
      log: (line) => logs.push(line),
      errorLog: (line) => errors.push(line),
    },
  });
  assert.equal(code, 2);
  assert.equal(called, false);
  assert.match(errors.join("\n"), /\[3d preflight\]/);
  assertNoSecrets(logs.join("\n") + errors.join("\n"), secretValues(badEnv));

  const missing = baseEnv();
  delete missing.LH_PAT;
  const errors2 = [];
  const code2 = await runHook({
    env: missing,
    deps: { errorLog: (line) => errors2.push(line) },
  });
  assert.equal(code2, 2);
  assert.match(errors2.join("\n"), /LH_PAT/);
});

test("CLI preflight failure propagates exit code 2 and redacts environment secrets", () => {
  const res = spawnSync(process.execPath, [HOOK], {
    cwd: ROOT,
    env: {
      PATH: process.env.PATH ?? "/usr/bin:/bin",
      ...baseEnv({ LH_URL: "https://example.com" }),
    },
    encoding: "utf8",
  });
  assert.equal(res.status, 2);
  const text = res.stdout + "\n" + res.stderr;
  assert.match(text, /\[3d preflight\]/);
  assertNoSecrets(text, secretValues(baseEnv()));
});

test("loopback SQL client handles Arrow, JSON fallback and error responses without leaking tokens", async () => {
  const queryId = "11111111-1111-4111-8111-111111111111";
  const seen = [];
  const server = createServer(async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const body = JSON.parse(Buffer.concat(chunks).toString("utf8"));
    seen.push({ url: req.url, auth: req.headers.authorization, origin: req.headers.origin, body });
    if (body.sql === "SELECT 1") {
      if (req.headers.authorization !== "Bearer local-test-token") {
        res.writeHead(401, { "content-type": "application/json" }).end(JSON.stringify({ code: "UNAUTHORIZED" }));
        return;
      }
      const table = arrow.tableFromArrays({ N: [7] });
      const bytes = Buffer.from(arrow.tableToIPC(table, "stream"));
      res.writeHead(200, {
        "content-type": ARROW_STREAM,
        "x-shirokuma-query-id": queryId,
      }).end(bytes);
      return;
    }
    if (body.sql === "SELECT JSON") {
      res.writeHead(200, { "content-type": "application/json" }).end(JSON.stringify({
        columns: [{ name: "X" }], rows: [[5]],
      }));
      return;
    }
    res.writeHead(403, { "content-type": "application/json" }).end(JSON.stringify({
      code: "INSUFFICIENT_PRIVILEGES", message: "denied", query_id: queryId,
    }));
  });
  await new Promise((resolveListen) => server.listen(0, "127.0.0.1", resolveListen));
  const port = server.address().port;
  try {
    const origin = `http://127.0.0.1:${port}`;
    const client = createSqlClient({ origin });
    const first = await client.request("local-test-token", "SELECT 1");
    assert.equal(first.status, 200);
    assert.equal(first.queryId, queryId);
    assert.deepEqual(first.columns, ["N"]);
    assert.deepEqual(first.rows, [[7]]);
    const second = await client.request("local-test-token", "SELECT JSON");
    assert.deepEqual(second.columns, ["X"]);
    assert.deepEqual(second.rows, [[5]]);
    const denied = await client.request("local-test-token", "SELECT DENIED");
    assert.equal(denied.status, 403);
    assert.equal(denied.code, "INSUFFICIENT_PRIVILEGES");
    assert.equal(denied.queryId, queryId);
    assert.equal(seen[0].url, "/v1/sql");
    assert.equal(seen[0].origin, origin);
    assert.equal(seen[0].body.sql, "SELECT 1");
    assert.ok(!JSON.stringify({ first, second, denied }).includes("local-test-token"));
  } finally {
    server.closeAllConnections?.();
    await new Promise((resolveClose) => server.close(resolveClose));
  }
  assert.throws(() => createSqlClient({ origin: "http://example.com" }), /LH_URL/);
});

test("BI environment is minimal, interpreter selection is checked, and results are pinned", async () => {
  const parent = {
    PATH: "/usr/bin:/bin",
    HOME: "/parent/home",
    TMPDIR: "/parent/tmp",
    LH_PAT2: "pat-secret-B",
    LH_USER_A_TOKEN: "user-secret-D",
    SETUP_TOKEN: "internal-setup",
    BETTER_AUTH_SECRET: "internal-auth",
    LEAK_ME: "leak",
  };
  const values = validateHookEnv(baseEnv());
  const env = buildBiEnv(parent, values, "S3D_DB_X.S.BI_SALES", "/tmp/lh3d-work");
  assert.equal(env.PATH, "/usr/bin:/bin");
  assert.equal(env.HOME, "/tmp/lh3d-work/home");
  assert.equal(env.TMPDIR, "/tmp/lh3d-work/tmp");
  assert.equal(env.LH_URL, values.origin);
  assert.equal(env.LH_TARGET, "native");
  assert.equal(env.LH_PAT, values.pat);
  assert.equal(env.LH_ADMIN_TOKEN, values.adminToken);
  assert.equal(env.LH_TABLE, "S3D_DB_X.S.BI_SALES");
  for (const key of [
    "LH_PAT2", "LH_USER_A_TOKEN", "SETUP_TOKEN", "BETTER_AUTH_SECRET", "LEAK_ME",
  ]) {
    assert.equal(Object.hasOwn(env, key), false, key);
  }

  const temp = mkdtempSync(join(tmpdir(), "lh3d-bi-test-"));
  try {
    const exe = join(temp, "bi-python");
    writeFileSync(exe, "#!/bin/sh\nexit 0\n");
    chmodSync(exe, 0o755);
    assert.equal(selectBiPython({ LH_3D_BI_PYTHON: exe }), exe);
    assert.equal(selectBiPython({ BI_PYTHON: exe }), exe);
    assert.equal(selectBiPython({ LH_BI_SUPERSET_PYTHON: exe }), exe);
    assert.equal(selectBiPython({}), "python3");
    assert.throws(() => selectBiPython({ LH_3D_BI_PYTHON: "" }), /non-empty/);
    assert.throws(() => selectBiPython({ LH_3D_BI_PYTHON: join(temp, "missing") }), /not a file/);
    const plain = join(temp, "plain");
    writeFileSync(plain, "#!/bin/sh\nexit 0\n");
    chmodSync(plain, 0o644);
    assert.throws(() => selectBiPython({ LH_3D_BI_PYTHON: plain }), /not executable/);

    const bundle = loadScenarioBundle();
    const result = {
      mode: "live",
      database_id: 1,
      dataset_id: 2,
      chart_id: 3,
      before: bundle.expected.bi.before,
      after: bundle.expected.bi.after,
      screenshots: [],
      external_blocked: [],
      fixture: {},
    };
    validateBiResult(result, bundle.expected.bi, "native");
    assert.throws(
      () => validateBiResult({ ...result, after: { ...result.after, lh: [1, 8] } }, bundle.expected.bi, "native"),
      /after aggregate mismatch/,
    );
    assert.throws(
      () => validateBiResult({ ...result, screenshots: ["x"] }, bundle.expected.bi, "native"),
      /screenshots/,
    );
    assert.throws(() => parseBiResult("no result"), /RESULT/);
    assert.deepEqual(parseBiResult(`OK\nRESULT ${JSON.stringify({ mode: "live" })}\n`), { mode: "live" });

    const okScript = join(temp, "fake-bi-ok");
    writeFileSync(okScript, [
      "#!/bin/sh",
      "set -eu",
      '[ "$LH_TABLE" = "S3D_DB_X.S.BI_SALES" ]',
      '[ -z "${LH_PAT2:-}" ]',
      '[ -z "${LH_USER_A_TOKEN:-}" ]',
      "cat <<'RESULT_EOF'",
      "RESULT " + JSON.stringify(result),
      "RESULT_EOF",
      "",
    ].join("\n"));
    chmodSync(okScript, 0o755);
    const live = await runLiveBi({
      biPython: okScript,
      values: { ...values, origin: "http://127.0.0.1:8948" },
      table: "S3D_DB_X.S.BI_SALES",
      secrets: [values.pat, values.pat2, values.adminToken, values.userToken],
      parentEnv: parent,
    });
    assert.equal(live.mode, "live");
    validateBiResult(live, bundle.expected.bi, "native");

    const leakScript = join(temp, "fake-bi-leak");
    writeFileSync(leakScript, "#!/bin/sh\nprintf 'leak %s\\n' \"$LH_PAT\"\nexit 0\n");
    chmodSync(leakScript, 0o755);
    await assert.rejects(
      runLiveBi({
        biPython: leakScript,
        values,
        table: "S3D_DB_X.S.BI_SALES",
        secrets: [values.pat],
        parentEnv: parent,
      }),
      (error) => {
        assert.match(error.message, /contained a credential/);
        assert.equal(error.message.includes(values.pat), false);
        return true;
      },
    );
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
});
