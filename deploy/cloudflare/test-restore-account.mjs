import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { fileURLToPath } from "node:url";
import { AiLedger } from "../../apps/edge/src/ai/ledger.ts";
import {
  applyPhysicalMapping,
  captureStopPoint,
  exportAccount,
  exportAccountParts,
  importAccount,
  importAccountParts,
  validatePhysicalMapping,
} from "./restore-account.mjs";
import {
  importAccountTransfer,
  readAccountTransfer,
  readStagePhysicalMapping,
  writeAccountTransfer,
} from "./transfer-account.mjs";

process.env.ACCOUNT_MAINTENANCE_FROZEN = "1";

function createAccountDb({ ai = false } = {}) {
  const db = new DatabaseSync(":memory:");
  const sql = (statement, ...args) => db.prepare(statement).all(...args);
  const tx = (work) => {
    db.exec("BEGIN");
    try {
      const result = work();
      db.exec("COMMIT");
      return result;
    } catch (err) {
      db.exec("ROLLBACK");
      throw err;
    }
  };
  const storage = {
    sql: { exec: (statement, ...args) => ({ toArray: () => sql(statement, ...args) }) },
    transactionSync: tx,
  };
  db.exec(`
    CREATE TABLE account_schema(id INTEGER PRIMARY KEY, version INTEGER);
    INSERT INTO account_schema VALUES(1,1);
    CREATE TABLE authz_log(version INTEGER PRIMARY KEY, entry TEXT);
    CREATE TABLE audit_sink(id INTEGER PRIMARY KEY, namespace TEXT, cutoff INTEGER);
    CREATE TABLE audit_inflight(event_id TEXT);
    CREATE TABLE audit_outbox(seq INTEGER);
  `);
  const ledger = ai ? new AiLedger(sql, tx) : null;
  return { db, storage, sql, tx, ledger };
}

function run(db, statement, ...args) {
  db.prepare(statement).run(...args);
}

function count(db, table) {
  return db.prepare(`SELECT COUNT(*) AS n FROM ${table}`).get().n;
}

const namespace = "audit_" + "a".repeat(32);

function confirmedOptions(extra = {}) {
  return { confirmation: stopConfirmation(), ...extra };
}

function coreBackup(value) {
  const copy = structuredClone(value);
  delete copy.stopPoint;
  delete copy.physical;
  delete copy.locations;
  return copy;
}

function storedCore(db) {
  const hasAi = db.prepare(
    "SELECT 1 FROM sqlite_master WHERE type='table' AND name='ai_ledger'",
  ).all().length > 0;
  const rows = db.prepare("SELECT version, entry FROM authz_log ORDER BY version").all()
    .map((row) => ({ version: row.version, entry: row.entry }));
  const result = {
    schema: hasAi ? 2 : 1,
    ns: db.prepare("SELECT namespace FROM audit_sink WHERE id=1").get().namespace,
    rows,
  };
  if (hasAi) {
    const ledgerColumns = [
      "attempt_id", "request_id", "query_id", "user_id", "primary_role_id",
      "caller", "model_id", "purpose", "route", "pricing_version", "at",
      "utc_day", "state", "reserved_micros", "input_tokens", "output_tokens",
      "neurons", "estimated_micros", "error_code",
    ];
    const dayColumns = ["utc_day", "settled_micros", "held_micros"];
    result.ai_ledger = db.prepare(
      `SELECT ${ledgerColumns.join(", ")} FROM ai_ledger ORDER BY attempt_id`,
    ).all().map((row) => Object.fromEntries(ledgerColumns.map((c) => [c, row[c]])));
    result.ai_ledger_day = db.prepare(
      `SELECT ${dayColumns.join(", ")} FROM ai_ledger_day ORDER BY utc_day`,
    ).all().map((row) => Object.fromEntries(dayColumns.map((c) => [c, row[c]])));
  }
  return result;
}

{
  const { db, storage } = createAccountDb();
  const backup = {
    schema: 1,
    ns: namespace,
    rows: [1, 2].map((version) => ({
      version,
      entry: JSON.stringify({ type: "invalidate_sessions" }),
    })),
  };
  const restore = (changes = {}) => importAccount(storage, namespace, { ...backup, ...changes });
  assert.throws(() => restore({ ns: "audit_" + "b".repeat(32) }), /namespace/);
  assert.throws(() => restore({ rows: backup.rows.slice(1) }), /invalid account/);
  for (const table of ["audit_inflight", "audit_outbox"]) {
    db.exec(`INSERT INTO ${table} VALUES(1)`);
    assert.throws(() => restore(), /audit pending/);
    assert.throws(() => exportAccount(storage, namespace, confirmedOptions()), /audit pending/);
    db.exec(`DELETE FROM ${table}`);
  }
  db.exec("CREATE TRIGGER fail BEFORE INSERT ON audit_sink BEGIN SELECT RAISE(ABORT,'stop'); END");
  assert.throws(() => restore(), /stop/);
  assert.equal(count(db, "authz_log"), 0);
  db.exec("DROP TRIGGER fail");
  restore();
  assert.throws(() => restore(), /destination not empty/);
  const exported = exportAccount(storage, namespace, confirmedOptions());
  assert.deepEqual(Object.keys(exported), ["schema", "ns", "rows", "stopPoint"]);
  assert.deepEqual(coreBackup(JSON.parse(JSON.stringify(exported))), backup);
  db.close();
}

const DAY = 86_400_000;
const baseAt = 20_000 * DAY + 1_000;
const meta = (attemptId, extra = {}) => ({
  attemptId,
  requestId: `req-${attemptId}`,
  queryId: null,
  userId: "user-1",
  primaryRoleId: "role-1",
  caller: "CLI",
  modelId: "model-1",
  purpose: "COMPLETE",
  route: "route-1",
  pricingVersion: "price-1",
  at: baseAt,
  ...extra,
});

const source = createAccountDb({ ai: true });
run(source.db, "INSERT INTO authz_log(version, entry) VALUES(1, ?)", JSON.stringify({ type: "invalidate_sessions" }));
run(source.db, "INSERT INTO authz_log(version, entry) VALUES(2, ?)", JSON.stringify({ type: "invalidate_sessions" }));
run(source.db, "INSERT INTO audit_sink(id, namespace, cutoff) VALUES(1, ?, 0)", namespace);
assert.equal(source.ledger.reserve(meta("attempt1"), 100, 1000), true);
assert.equal(source.ledger.reserve(meta("attempt2"), 200, 1000), true);
source.ledger.settle("attempt2", {
  state: "SUCCEEDED", inputTokens: 10, outputTokens: 5, neurons: 2, estimatedMicros: 150, errorCode: null,
});
assert.equal(source.ledger.reserve(meta("attempt3"), 300, 1000), true);
source.ledger.settle("attempt3", {
  state: "SETTLEMENT_PENDING", inputTokens: 4, outputTokens: null, neurons: null,
  estimatedMicros: null, errorCode: null,
});
assert.equal(source.ledger.reserve(meta("attempt4"), 400, 1000), true);
source.ledger.settle("attempt4", {
  state: "FAILED", inputTokens: 2, outputTokens: 0, neurons: null, estimatedMicros: 50,
  errorCode: "INTERNAL_ERROR",
});
source.ledger.reject(meta("attempt5"), "AI_UNAVAILABLE");
assert.equal(source.ledger.reserve(meta("attempt6", { at: baseAt + DAY }), 500, 1000), true);
assert.equal(source.ledger.reserve(meta("attempt7"), 999, 100), false);

const aiBackup = JSON.parse(JSON.stringify(exportAccount(source.storage, namespace, confirmedOptions())));
assert.equal(aiBackup.schema, 2);
assert.equal(aiBackup.ai_ledger.length, 7);
assert.deepEqual(aiBackup.ai_ledger_day, [
  { utc_day: 20000, settled_micros: 200, held_micros: 400 },
  { utc_day: 20001, settled_micros: 0, held_micros: 500 },
]);
const byAttempt = Object.fromEntries(aiBackup.ai_ledger.map((row) => [row.attempt_id, row]));
assert.equal(byAttempt.attempt1.state, "RESERVED");
assert.equal(byAttempt.attempt1.reserved_micros, 100);
assert.equal(byAttempt.attempt2.state, "SUCCEEDED");
assert.equal(byAttempt.attempt2.estimated_micros, 150);
assert.equal(byAttempt.attempt3.state, "SETTLEMENT_PENDING");
assert.equal(byAttempt.attempt3.reserved_micros, 300);
assert.equal(byAttempt.attempt3.estimated_micros, null);
assert.equal(byAttempt.attempt4.state, "FAILED");
assert.equal(byAttempt.attempt5.state, "REJECTED");
assert.equal(byAttempt.attempt5.reserved_micros, 0);
assert.equal(byAttempt.attempt5.estimated_micros, 0);
assert.equal(byAttempt.attempt5.error_code, "AI_UNAVAILABLE");
assert.equal(byAttempt.attempt7.state, "REJECTED");
assert.deepEqual(Object.keys(byAttempt.attempt1).sort(), [
  "at", "attempt_id", "caller", "error_code", "estimated_micros", "input_tokens",
  "model_id", "neurons", "output_tokens", "pricing_version", "primary_role_id",
  "purpose", "query_id", "request_id", "reserved_micros", "route", "state",
  "user_id", "utc_day",
]);
source.db.close();

const destination = createAccountDb({ ai: true });
importAccount(destination.storage, namespace, aiBackup);
assert.deepEqual(
  JSON.parse(JSON.stringify(exportAccount(destination.storage, namespace, confirmedOptions()))),
  aiBackup,
);
const pending = destination.db.prepare(
  "SELECT state, reserved_micros, estimated_micros FROM ai_ledger WHERE attempt_id=?",
).get("attempt3");
assert.equal(pending.state, "SETTLEMENT_PENDING");
assert.equal(pending.reserved_micros, 300);
assert.equal(pending.estimated_micros, null);
destination.ledger.settle("attempt3", {
  state: "FAILED", inputTokens: 4, outputTokens: 0, neurons: null, estimatedMicros: 25,
  errorCode: "INTERNAL_ERROR",
});
assert.deepEqual(
  destination.db.prepare(
    "SELECT utc_day, settled_micros, held_micros FROM ai_ledger_day ORDER BY utc_day",
  ).all().map((row) => ({
    utc_day: row.utc_day, settled_micros: row.settled_micros, held_micros: row.held_micros,
  })),
  [
    { utc_day: 20000, settled_micros: 225, held_micros: 100 },
    { utc_day: 20001, settled_micros: 0, held_micros: 500 },
  ],
);
destination.db.close();

{
  const emptySource = createAccountDb({ ai: true });
  run(emptySource.db, "INSERT INTO authz_log(version, entry) VALUES(1, ?)",
    JSON.stringify({ type: "invalidate_sessions" }));
  run(emptySource.db, "INSERT INTO audit_sink(id, namespace, cutoff) VALUES(1, ?, 0)", namespace);
  const emptyBackup = JSON.parse(JSON.stringify(
    exportAccount(emptySource.storage, namespace, confirmedOptions()),
  ));
  assert.equal(emptyBackup.schema, 2);
  assert.deepEqual(emptyBackup.ai_ledger, []);
  assert.deepEqual(emptyBackup.ai_ledger_day, []);
  const emptyDestination = createAccountDb({ ai: true });
  importAccount(emptyDestination.storage, namespace, emptyBackup);
  assert.deepEqual(
    JSON.parse(JSON.stringify(exportAccount(emptyDestination.storage, namespace, confirmedOptions()))),
    emptyBackup,
  );
  emptySource.db.close();
  emptyDestination.db.close();
}

function expectRejected(mutate, pattern) {
  const corrupt = structuredClone(aiBackup);
  mutate(corrupt);
  const target = createAccountDb({ ai: true });
  assert.throws(() => importAccount(target.storage, namespace, corrupt), pattern);
  assert.equal(count(target.db, "authz_log"), 0);
  assert.equal(count(target.db, "ai_ledger"), 0);
  target.db.close();
}

expectRejected((b) => { delete b.ai_ledger_day; }, /missing AI ledger tables/);
expectRejected((b) => { delete b.ai_ledger; }, /missing AI ledger tables/);
expectRejected((b) => { delete b.ai_ledger; delete b.ai_ledger_day; }, /missing AI ledger tables/);
expectRejected((b) => { b.ai_ledger.push(structuredClone(b.ai_ledger[0])); }, /duplicate AI ledger attempt/);
expectRejected((b) => { b.ai_ledger_day.push(structuredClone(b.ai_ledger_day[1])); }, /duplicate AI ledger day/);
expectRejected((b) => { b.ai_ledger[0].reserved_micros = Number.MAX_SAFE_INTEGER + 1; }, /amount/);
expectRejected((b) => { b.ai_ledger_day[0].held_micros = -1; }, /amount/);
expectRejected((b) => {
  b.ai_ledger[0].reserved_micros = Number.MAX_SAFE_INTEGER;
}, /unsafe AI ledger total/);
expectRejected((b) => {
  b.ai_ledger_day[0].settled_micros = Number.MAX_SAFE_INTEGER;
  b.ai_ledger_day[0].held_micros = 1;
}, /unsafe AI ledger day total/);
const row = (b, id) => b.ai_ledger.find((entry) => entry.attempt_id === id);
for (const mutate of [
  (b) => { b.ai_ledger[0].state = "BOGUS"; },
  (b) => { row(b, "attempt3").estimated_micros = 1; },
  (b) => { row(b, "attempt5").estimated_micros = null; },
  (b) => { row(b, "attempt5").reserved_micros = 1; },
  (b) => { row(b, "attempt1").reserved_micros = 0; },
  (b) => { row(b, "attempt2").error_code = "INTERNAL_ERROR"; },
  (b) => { row(b, "attempt4").error_code = null; },
  (b) => { row(b, "attempt2").estimated_micros = 201; },
]) expectRejected(mutate, /state/);
expectRejected((b) => { b.ai_ledger[0].utc_day = 20001; }, /invalid AI ledger day/);
expectRejected((b) => { b.ai_ledger[0].unexpected = 1; }, /columns/);
expectRejected((b) => { delete b.ai_ledger[0].neurons; }, /columns/);
expectRejected((b) => {
  b.ai_ledger[0]["reserved_micros; DROP TABLE ai_ledger"] = 1;
}, /columns/);
expectRejected((b) => { b.ai_ledger.reverse(); }, /unordered AI ledger rows/);
expectRejected((b) => { b.ai_ledger_day[0].settled_micros += 1; }, /day total mismatch/);
expectRejected((b) => { b.ai_ledger_day[0].held_micros -= 1; }, /day total mismatch/);
expectRejected((b) => { b.ai_ledger_day.shift(); }, /missing AI ledger day total/);

{
  const nonempty = createAccountDb({ ai: true });
  assert.equal(nonempty.ledger.reserve(meta("existing1"), 1, 100), true);
  assert.throws(() => importAccount(nonempty.storage, namespace, aiBackup), /destination not empty/);
  assert.equal(count(nonempty.db, "authz_log"), 0);
  assert.equal(count(nonempty.db, "ai_ledger"), 1);
  nonempty.db.close();
}
{
  const uninitialized = createAccountDb();
  assert.throws(() => importAccount(uninitialized.storage, namespace, aiBackup), /AI ledger not initialized/);
  assert.equal(count(uninitialized.db, "authz_log"), 0);
  assert.equal(count(uninitialized.db, "audit_sink"), 0);
  uninitialized.db.close();
}
{
  const partial = createAccountDb({ ai: true });
  partial.db.exec("DROP TABLE ai_ledger_day");
  assert.throws(() => importAccount(partial.storage, namespace, aiBackup), /incomplete AI ledger tables/);
  assert.equal(count(partial.db, "authz_log"), 0);
  partial.db.close();
}
{
  const rollback = createAccountDb({ ai: true });
  rollback.db.exec(
    "CREATE TRIGGER fail_ai BEFORE INSERT ON ai_ledger_day BEGIN SELECT RAISE(ABORT,'stop AI'); END",
  );
  assert.throws(() => importAccount(rollback.storage, namespace, aiBackup), /stop AI/);
  for (const table of ["authz_log", "audit_sink", "ai_ledger", "ai_ledger_day"]) {
    assert.equal(count(rollback.db, table), 0);
  }
  assert.equal(
    rollback.db.prepare("SELECT version FROM account_schema WHERE id=1").get().version,
    1,
  );
  rollback.db.exec("DROP TRIGGER fail_ai");
  importAccount(rollback.storage, namespace, aiBackup);
  assert.deepEqual(
    JSON.parse(JSON.stringify(exportAccount(rollback.storage, namespace, confirmedOptions()))),
    aiBackup,
  );
  rollback.db.close();
}

{
  const oldBackup = {
    schema: 1,
    ns: namespace,
    rows: [{ version: 1, entry: JSON.stringify({ type: "invalidate_sessions" }) }],
  };
  for (const extra of [
    { ai_ledger: [] },
    { ai_ledger_day: [] },
    { ai_ledger: aiBackup.ai_ledger, ai_ledger_day: aiBackup.ai_ledger_day },
  ]) {
    const target = createAccountDb();
    assert.throws(() => importAccount(target.storage, namespace, { ...oldBackup, ...extra }), /schema 1/);
    assert.equal(count(target.db, "authz_log"), 0);
    target.db.close();
  }
  const target = createAccountDb({ ai: true });
  assert.equal(target.ledger.reserve(meta("existing2"), 1, 100), true);
  assert.throws(() => importAccount(target.storage, namespace, oldBackup), /destination not empty/);
  target.db.close();
  const emptyAiTarget = createAccountDb({ ai: true });
  importAccount(emptyAiTarget.storage, namespace, oldBackup);
  assert.equal(
    JSON.parse(JSON.stringify(exportAccount(emptyAiTarget.storage, namespace, confirmedOptions()))).schema,
    2,
  );
  emptyAiTarget.db.close();
}

console.log("OK Account DO SQL transfer, AI ledger restore, rollback and no overwrite");

function stopConfirmation(overrides = {}) {
  return {
    quiescent: true,
    unsettled: 0,
    runningInstances: 0,
    tasksFrozen: true,
    pipesFrozen: true,
    gcFrozen: true,
    auditPending: 0,
    ...overrides,
  };
}

function largeEntry(version, oldUuid) {
  if (version === 1) {
    return {
      type: "bootstrap",
      account: "SHIROKUMA",
      admin_user: "ADMIN",
      issuer: "http://localhost:8799",
      seed: "1".repeat(32),
      now: baseAt,
      setup_credential: false,
      format: 1,
      admin_subject: "admin",
    };
  }
  if (version === 2) {
    return {
      type: "open_session_for",
      key: "session-1",
      issuer: "http://localhost:8799",
      subject: "admin",
      display_name: "ADMIN",
      seed: "2".repeat(32),
      now: baseAt + 1,
    };
  }
  if (version === 3) {
    return {
      type: "execute",
      ddl_v2: true,
      session: "session-1",
      sql: "CREATE ROLE READER",
      operation: "a".repeat(32),
      seed: "3".repeat(32),
      now: baseAt + 2,
      client_operation: true,
    };
  }
  if (version === 4) {
    return { type: "register_table_data", table: "b".repeat(32), table_uuid: oldUuid };
  }
  if (version === 5) {
    return {
      type: "gc_checkpoint",
      generation: 1,
      now: baseAt + 4,
      roots: ["s3://source-lake/data/t"],
      finish: true,
      storage_bytes: "0",
    };
  }
  if (version % 1000 === 0) {
    return {
      type: "data_proof",
      session: "session-1",
      actor: "c".repeat(32),
      operation: "d".repeat(32),
      proof: JSON.stringify({
        kind: "committed",
        version: { table_uuid: oldUuid, schema_id: 0, snapshot_id: version },
      }),
      now: baseAt + version,
    };
  }
  return { type: "invalidate_sessions" };
}

function makeLargeSource(n, oldUuid) {
  const source = createAccountDb({ ai: true });
  source.tx(() => {
    run(source.db, "INSERT INTO audit_sink(id, namespace, cutoff) VALUES(1, ?, ?)", namespace, 777);
    const insert = source.db.prepare("INSERT INTO authz_log(version, entry) VALUES(?, ?)");
    for (let version = 1; version <= n; version++) {
      insert.run(version, JSON.stringify(largeEntry(version, oldUuid)));
    }
  });
  assert.equal(source.ledger.reserve(meta("attemptA"), 200, 1000), true);
  source.ledger.settle("attemptA", {
    state: "SUCCEEDED", inputTokens: 10, outputTokens: 5, neurons: 2, estimatedMicros: 150,
    errorCode: null,
  });
  assert.equal(source.ledger.reserve(meta("attemptB"), 200, 1000), true);
  return source;
}

// Same one-time invalidation contract as apps/edge/src/account/schema.ts.
function invalidateAfterRestore(sql, restoreId) {
  if (!/^[a-f0-9]{32}$/.test(restoreId)) throw Error("invalid restore ID");
  sql("CREATE TABLE IF NOT EXISTS account_restores (id TEXT PRIMARY KEY)");
  if (sql("SELECT id FROM account_restores WHERE id=?", restoreId).length) return;
  const state = sql("SELECT COUNT(*) n, MIN(version) first, MAX(version) last FROM authz_log")[0];
  if (!state.n || state.first !== 1 || state.n !== state.last) throw Error("incomplete account log");
  sql(
    "INSERT INTO authz_log(version,entry) SELECT MAX(version)+1, ? FROM authz_log",
    JSON.stringify({ type: "invalidate_sessions" }),
  );
  sql("INSERT INTO account_restores(id) VALUES(?)", restoreId);
}

// Freeze confirmation: stopped transfer cannot run without ACCOUNT_MAINTENANCE_FROZEN=1.
{
  const source = createAccountDb();
  run(source.db, "INSERT INTO authz_log(version, entry) VALUES(1, ?)",
    JSON.stringify({ type: "invalidate_sessions" }));
  run(source.db, "INSERT INTO audit_sink(id, namespace, cutoff) VALUES(1, ?, 42)", namespace);
  const backup = exportAccount(source.storage, namespace, confirmedOptions());
  const saved = process.env.ACCOUNT_MAINTENANCE_FROZEN;
  try {
    delete process.env.ACCOUNT_MAINTENANCE_FROZEN;
    assert.throws(
      () => exportAccount(source.storage, namespace, confirmedOptions()),
      /ACCOUNT_MAINTENANCE_FROZEN=1/,
    );
    assert.throws(
      () => exportAccount(source.storage, namespace, { ...confirmedOptions(), frozen: true }),
      /ACCOUNT_MAINTENANCE_FROZEN=1/,
    );
    assert.throws(
      () => exportAccount(source.storage, namespace, {
        ...confirmedOptions(),
        env: { ACCOUNT_MAINTENANCE_FROZEN: "true" },
      }),
      /ACCOUNT_MAINTENANCE_FROZEN=1/,
    );
    const target = createAccountDb();
    assert.throws(() => importAccount(target.storage, namespace, backup), /ACCOUNT_MAINTENANCE_FROZEN=1/);
    assert.equal(count(target.db, "authz_log"), 0);
    assert.throws(
      () => exportAccountParts(source.storage, namespace, { confirmation: stopConfirmation() }),
      /ACCOUNT_MAINTENANCE_FROZEN=1/,
    );
    process.env.ACCOUNT_MAINTENANCE_FROZEN = "0";
    assert.throws(
      () => exportAccount(source.storage, namespace, confirmedOptions()),
      /ACCOUNT_MAINTENANCE_FROZEN=1/,
    );
    process.env.ACCOUNT_MAINTENANCE_FROZEN = "true";
    assert.throws(
      () => exportAccount(source.storage, namespace, confirmedOptions()),
      /ACCOUNT_MAINTENANCE_FROZEN=1/,
    );
    process.env.ACCOUNT_MAINTENANCE_FROZEN = "1";
    assert.throws(
      () => exportAccount(source.storage, namespace, {
        ...confirmedOptions(),
        frozen: false,
      }),
      /ACCOUNT_MAINTENANCE_FROZEN=1/,
    );
    const viaEnv = exportAccount(source.storage, namespace, {
      ...confirmedOptions(),
      env: { ACCOUNT_MAINTENANCE_FROZEN: "1" },
    });
    assert.deepEqual(coreBackup(viaEnv), coreBackup(backup));
    const envTarget = createAccountDb();
    importAccount(envTarget.storage, namespace, backup, {
      env: { ACCOUNT_MAINTENANCE_FROZEN: "1" },
    });
    assert.deepEqual(
      coreBackup(exportAccount(envTarget.storage, namespace, confirmedOptions())),
      coreBackup(backup),
    );
    envTarget.db.close();
    target.db.close();
  } finally {
    process.env.ACCOUNT_MAINTENANCE_FROZEN = saved;
  }
  source.db.close();
  console.log("OK freeze confirmation");
}

// Stop point, confirmation fields, GC readers, and non-empty destination guards.
{
  const oldUuid = "11111111-1111-4111-8111-111111111111";
  const newUuid = "22222222-2222-4222-8222-222222222222";
  const source = makeLargeSource(12, oldUuid);
  const confirmation = stopConfirmation();
  const physical = {
    bucket: "target-one",
    tables: { "d/tables/t": "s3://target-one/data/t/metadata/00001.metadata.json" },
    uuids: { [oldUuid]: newUuid },
  };
  const stopPoint = captureStopPoint(source.storage, namespace, { confirmation });
  assert.equal(stopPoint.accountSchema, 1);
  assert.equal(stopPoint.ledger.count, 12);
  assert.equal(stopPoint.ledger.firstVersion, 1);
  assert.equal(stopPoint.ledger.lastVersion, 12);
  assert.equal(stopPoint.audit.namespace, namespace);
  assert.equal(stopPoint.audit.cutoff, 777);
  assert.deepEqual(stopPoint.queues, { outbox: 0, inflight: 0 });
  assert.equal(stopPoint.gcReaders, 0);
  assert.equal(stopPoint.ai.ledger.count, 2);
  assert.equal(stopPoint.ai.day.count, 1);
  assert.deepEqual(stopPoint.confirmation, confirmation);
  assert.deepEqual(stopPoint.freeze, { variable: "ACCOUNT_MAINTENANCE_FROZEN", value: "1" });
  assert.throws(
    () => captureStopPoint(source.storage, namespace, {}),
    /invalid stop confirmation/,
  );
  for (const [change, pattern] of [
    [{ quiescent: false }, /not quiescent/],
    [{ unsettled: 1 }, /unsettled/],
    [{ runningInstances: 1 }, /running warehouse/],
    [{ tasksFrozen: false }, /Task maintenance/],
    [{ pipesFrozen: false }, /Pipe maintenance/],
    [{ gcFrozen: false }, /GC maintenance/],
    [{ auditPending: 1 }, /audit delivery/],
  ]) {
    assert.throws(
      () => exportAccountParts(source.storage, namespace, {
        confirmation: stopConfirmation(change),
        physical,
      }),
      pattern,
    );
  }
  assert.throws(
    () => exportAccountParts(source.storage, namespace, {}),
    /invalid stop confirmation/,
  );

  source.db.exec("CREATE TABLE gc_readers(query_id TEXT PRIMARY KEY)");
  run(source.db, "INSERT INTO gc_readers(query_id) VALUES('reader-1')");
  assert.throws(
    () => exportAccount(source.storage, namespace, confirmedOptions({ physical })),
    /GC readers pending/,
  );
  assert.throws(
    () => exportAccountParts(source.storage, namespace, {
      confirmation,
      physical,
    }),
    /GC readers pending/,
  );
  run(source.db, "DELETE FROM gc_readers");

  run(source.db, "INSERT INTO audit_outbox VALUES(1)");
  assert.throws(
    () => exportAccountParts(source.storage, namespace, { confirmation, physical }),
    /audit pending/,
  );
  run(source.db, "DELETE FROM audit_outbox");

  const transfer = exportAccountParts(source.storage, namespace, {
    confirmation, physical, rowsPerPart: 5,
  });
  for (const mutate of [
    (m) => { m.stopPoint.ledger.sha256 = "0".repeat(64); },
    (m) => { m.stopPoint.audit.cutoff = -1; },
    (m) => { m.stopPoint.audit.namespace = "audit_" + "b".repeat(32); },
    (m) => { m.stopPoint.queues.outbox = 1; },
    (m) => { m.stopPoint.gcReaders = 1; },
    (m) => { m.stopPoint.freeze.value = "0"; },
    (m) => { m.stopPoint.confirmation.unsettled = 1; },
    (m) => { m.physical.bucket = "BAD"; },
    (m) => { m.locations = { "source-lake": "other-bucket" }; },
    (m) => { m.locations = { "other-source": "target-one" }; },
    (m) => { delete m.locations; },
    (m) => { m.format = "wrong"; },
  ]) {
    const bad = structuredClone(transfer.manifest);
    mutate(bad);
    const target = createAccountDb({ ai: true });
    assert.throws(
      () => importAccountParts(target.storage, namespace, bad, transfer.parts),
      /stop point|stop confirmation|unsettled|freeze|physical|manifest|audit pending|GC readers|namespace|locations/,
    );
    assert.equal(count(target.db, "authz_log"), 0);
    assert.equal(count(target.db, "audit_sink"), 0);
    target.db.close();
  }

  const nonEmptyLog = createAccountDb();
  run(nonEmptyLog.db, "INSERT INTO authz_log(version, entry) VALUES(1, ?)",
    JSON.stringify({ type: "invalidate_sessions" }));
  assert.throws(
    () => importAccountParts(nonEmptyLog.storage, namespace, transfer.manifest, transfer.parts),
    /destination not empty/,
  );
  assert.equal(count(nonEmptyLog.db, "authz_log"), 1);
  nonEmptyLog.db.close();

  const sourceBackup = exportAccount(source.storage, namespace, confirmedOptions({ physical }));
  const nonEmptySink = createAccountDb();
  run(nonEmptySink.db, "INSERT INTO audit_sink(id, namespace, cutoff) VALUES(1, ?, 0)", namespace);
  assert.throws(
    () => importAccount(nonEmptySink.storage, namespace, sourceBackup),
    /destination not empty/,
  );
  assert.equal(count(nonEmptySink.db, "audit_sink"), 1);
  nonEmptySink.db.close();

  const nonEmptyReaders = createAccountDb();
  nonEmptyReaders.db.exec("CREATE TABLE gc_readers(query_id TEXT PRIMARY KEY)");
  run(nonEmptyReaders.db, "INSERT INTO gc_readers(query_id) VALUES('old')");
  assert.throws(
    () => importAccount(nonEmptyReaders.storage, namespace, sourceBackup),
    /destination not empty/,
  );
  assert.equal(count(nonEmptyReaders.db, "authz_log"), 0);
  assert.equal(count(nonEmptyReaders.db, "gc_readers"), 1);
  nonEmptyReaders.db.close();

  const restoreTable = createAccountDb();
  restoreTable.db.exec("CREATE TABLE account_restores(id TEXT PRIMARY KEY)");
  assert.throws(
    () => importAccount(restoreTable.storage, namespace, sourceBackup),
    /destination not empty/,
  );
  restoreTable.db.close();

  const checkpointDest = createAccountDb({ ai: true });
  checkpointDest.db.exec(
    "CREATE TABLE account_checkpoint_segments(first_version INTEGER PRIMARY KEY, entries TEXT)",
  );
  run(checkpointDest.db, "INSERT INTO account_checkpoint_segments VALUES(1, '[]')");
  assert.throws(
    () => importAccount(checkpointDest.storage, namespace, sourceBackup),
    /destination not empty/,
  );
  assert.equal(count(checkpointDest.db, "authz_log"), 0);
  checkpointDest.db.close();

  const emptyCheckpointDest = createAccountDb({ ai: true });
  emptyCheckpointDest.db.exec(
    "CREATE TABLE account_checkpoint_segments(first_version INTEGER PRIMARY KEY, entries TEXT)",
  );
  importAccount(
    emptyCheckpointDest.storage,
    namespace,
    sourceBackup,
  );
  assert.equal(count(emptyCheckpointDest.db, "authz_log"), 12);
  assert.equal(count(emptyCheckpointDest.db, "account_checkpoint_segments"), 0);
  emptyCheckpointDest.db.close();
  source.db.close();
  console.log("OK stop point, confirmation, GC readers and empty destination");
}

// Physical UUID/location mapping and type-aware control-ledger transformation.
{
  const oldA = "11111111-1111-4111-8111-111111111111";
  const oldB = "22222222-2222-4222-8222-222222222222";
  const newA = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
  const newB = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
  const thirdUuid = "33333333-3333-4333-8333-333333333333";
  const mapping = {
    bucket: "target-lake",
    tables: {
      "d_a/tables/t_a": "s3://target-lake/path/a.metadata.json",
      "d_b/tables/t_b": "s3://target-lake/path/b.metadata.json",
    },
    uuids: { [oldA]: newA, [oldB]: newB },
  };
  assert.deepEqual(validatePhysicalMapping(mapping), mapping);
  assert.deepEqual(
    validatePhysicalMapping({
      ...mapping,
      objects: { "unused/object": "not-stored" },
      parts: [{ path: "parts/000000.json", sha256: "0".repeat(64), size: 1, items: 1, bytes: 1 }],
    }),
    mapping,
  );
  for (const [bad, pattern] of [
    [{ ...mapping, bucket: "UPPER" }, /physical bucket/],
    [{
      ...mapping,
      tables: { "d/t/x": mapping.tables["d_a/tables/t_a"], "d_b/tables/t_b": mapping.tables["d_b/tables/t_b"] },
    }, /physical table/],
    [{
      ...mapping,
      tables: {
        "d_a/tables/t_a": "s3://other/data/t/metadata/00001.metadata.json",
        "d_b/tables/t_b": mapping.tables["d_b/tables/t_b"],
      },
    }, /physical location/],
    [{
      ...mapping,
      tables: {
        "d_a/tables/t_a": "s3://target-lake/../metadata.json",
        "d_b/tables/t_b": mapping.tables["d_b/tables/t_b"],
      },
    }, /physical location/],
    [{
      ...mapping,
      tables: {
        "d_a/tables/t_a": "s3://target-lake/data/file.parquet",
        "d_b/tables/t_b": mapping.tables["d_b/tables/t_b"],
      },
    }, /physical location/],
    [{ ...mapping, tables: { "d_a/tables/a": mapping.tables["d_a/tables/t_a"],
      "d_b/tables/b": mapping.tables["d_a/tables/t_a"] } }, /duplicate physical location/],
    [{ ...mapping, tables: { ...mapping.tables, "d_c/tables/extra": "s3://target-lake/a.metadata.json" } },
      /physical mapping counts/],
    [{ ...mapping, uuids: { [oldA]: oldA, [oldB]: newB } }, /self physical UUID/],
    [{ ...mapping, uuids: { [oldA]: "not-a-uuid", [oldB]: newB } }, /physical UUID/],
    [{
      bucket: "target-lake",
      tables: {
        "d_a/tables/a": "s3://target-lake/a.metadata.json",
        "d_b/tables/b": "s3://target-lake/b.metadata.json",
      },
      uuids: { [oldA]: newA, [newA]: thirdUuid },
    }, /chained physical UUID/],
    [{
      bucket: "target-lake",
      tables: {
        "d_a/tables/a": "s3://target-lake/a.metadata.json",
        "d_b/tables/b": "s3://target-lake/b.metadata.json",
      },
      uuids: { [oldA]: newA, [thirdUuid]: newA },
    }, /duplicate physical UUID target/],
  ]) {
    assert.throws(() => validatePhysicalMapping(bad), pattern);
  }

  const commitBody = (uuid, key, extraProperties = {}) => JSON.stringify({
    requirements: [
      { type: "assert-table-uuid", uuid },
      { type: "assert-ref-snapshot-id", ref: "main", "snapshot-id": null },
      { type: "assert-current-schema-id", "current-schema-id": 0 },
    ],
    updates: [
      {
        action: "add-snapshot",
        snapshot: {
          "snapshot-id": 42,
          "manifest-list": `s3://source-lake/${key}/metadata/op-manifest.avro`,
          summary: {
            operation: "append",
            "shirokuma.op.0123456789abcdef0123456789abcdef.0": "insert",
            "user.note": `keep ${oldA}`,
          },
        },
      },
      { action: "set-snapshot-ref", "ref-name": "main", type: "branch", "snapshot-id": 42 },
      { action: "set-properties", updates: { "user.property": `keep ${oldA}`, ...extraProperties } },
    ],
  });
  const warehouseRequest = JSON.stringify({
    sql: `INSERT INTO d_a.t_a SELECT '${oldA}' -- comment ${oldB}`,
    bindings: [
      {
        history: {
          started_ms: 100,
          earliest_ms: 0,
          created_ms: 0,
          before: false,
          point: {
            kind: "statement",
            table_uuid: oldA,
            snapshot_id: "1",
            parent_snapshot_id: null,
            timestamp_ms: 1,
          },
        },
        frozen: { table_uuid: oldA, snapshot_id: 1, schema_id: 0 },
        name: "D_A.T_A",
        namespace: "d_a",
        table: "t_a",
        policies: {
          mapping: [
            {
              name: "D_M.T_M",
              namespace: "d_m",
              table: "t_m",
              frozen: { table_uuid: oldB, snapshot_id: null, schema_id: 0 },
            },
          ],
        },
        column_types: [["ID", "BIGINT"]],
      },
    ],
    streams: [
      {
        name: "D_A.STREAM_A",
        stream_id: "1".repeat(32),
        source_table_uuid: oldA,
        source: { name: "D_A.T_A", namespace: "d_a", table: "t_a", frozen: { table_uuid: oldA, snapshot_id: 1, schema_id: 0 } },
        start_snapshot: "1",
        end_fixed: true,
        end_snapshot: "2",
        append_only: false,
        from: true,
      },
    ],
    stages: [
      {
        name: "@STAGE_USER",
        options: { userValue: oldA },
        min_columns: 1,
        sources: [{
          file: {
            name: oldA,
            location: `https://stage.example/bucket/stages/${oldA}`,
            etag: oldB,
            size: 1,
          },
          url: `https://stage.example/bucket/stages/${oldA}?signed=${oldB}`,
        }],
      },
    ],
    views: [
      {
        name: "V_OLD",
        sql: `SELECT '${oldA}' AS USER_VALUE`,
        secure: false,
        visible: true,
        saved: { kind: "show", proof: oldA },
        metadata: {
          columns: [{ name: "USER_VALUE", type: "text" }],
          rows: [[oldA], [oldB]],
        },
        bindings: [
          {
            name: "D_B.T_B",
            namespace: "d_b",
            table: "t_b",
            history: {
              started_ms: 100,
              earliest_ms: 0,
              created_ms: 0,
              before: false,
              point: { kind: "statement", table_uuid: oldB, snapshot_id: "2", parent_snapshot_id: "1", timestamp_ms: 2 },
            },
            frozen: { table_uuid: oldB, snapshot_id: 2, schema_id: 0 },
          },
        ],
        views: [{
          name: "V_NESTED",
          sql: `SELECT '${oldA}'`,
          bindings: [{
            name: "D_A.T_A",
            namespace: "d_a",
            table: "t_a",
            frozen: { table_uuid: oldA, snapshot_id: 1, schema_id: 0 },
          }],
          views: [],
        }],
        row_access: { policy: "P", body: `ID <> '${oldA}'`, args: [], visible: true },
        row_access_mapping: [{
          name: "D_A.T_A",
          namespace: "d_a",
          table: "t_a",
          frozen: { table_uuid: oldA, snapshot_id: 1, schema_id: 0 },
        }],
      },
    ],
    security: { user: `USER_${oldA}`, role: "ROLE", roles: ["ROLE"] },
    operation_id: "01900000-0000-7000-8000-000000000001",
    child_id: 0,
    result_cache: {
      enabled: true,
      eligible: true,
      tables: [
        { namespace: "d_a", table: "t_a", table_uuid: oldA, snapshot_id: "1", generation: 1 },
        { namespace: "d_b", table: "t_b", table_uuid: oldB, snapshot_id: "2", generation: 1 },
      ],
      params: { TIMEZONE: oldA },
      database_id: null,
      schema_id: null,
    },
  });
  const ctasPlan = JSON.stringify({
    sql: `SELECT '${oldA}' FROM D_A.T_A`,
    scope: {
      bindings: [
        {
          name: "D_A.T_A",
          namespace: "d_a",
          table: "t_a",
          frozen: { table_uuid: oldA, snapshot_id: 1, schema_id: 0 },
          policies: {
            mapping: [{
              name: "D_M.T_M",
              namespace: "d_m",
              table: "t_m",
              frozen: { table_uuid: oldB, snapshot_id: null, schema_id: 0 },
            }],
          },
        },
      ],
      streams: [
        {
          name: "D_A.STREAM_A",
          stream_id: "1".repeat(32),
          source_table_uuid: oldA,
          source: { name: "D_A.T_A", namespace: "d_a", table: "t_a", frozen: { table_uuid: oldA, snapshot_id: 1, schema_id: 0 } },
        },
      ],
      stages: [],
      views: [{
        name: "V_NESTED",
        sql: `SELECT '${oldB}'`,
        bindings: [{ name: "D_B.T_B", namespace: "d_b", table: "t_b", frozen: { table_uuid: oldB, snapshot_id: 2, schema_id: 0 } }],
        views: [],
      }],
      security: { user: `USER_${oldA}`, role: "ROLE", roles: ["ROLE"] },
    },
    columns: [{ name: "ID", logical_type: "BIGINT", nullable: true }],
  });
  const pin = (uuid) => ({
    namespace: "d_a",
    table: "t_a",
    table_uuid: uuid,
    schema_id: 0,
    snapshot_id: null,
    prefixes: [
      `s3://source-lake/path/a/data/${oldA.replaceAll("-", "")}`,
      "s3://source-lake/path/a/metadata/op",
    ],
  });
  const mlCacheKey = "__INTERNAL_ML_RESULT_CACHE_TABLES__";
  const mlCacheRaw = `[
  {"namespace": "d_a", "table": "t_a", "table_uuid": "${oldA}", "snapshot_id": "9223372036854775806", "generation": 9223372036854775806},
  {"namespace": "d_b", "table": "t_b", "table_uuid": "${oldB}", "snapshot_id": "9223372036854775807", "generation": 9223372036854775807}
]`;
  const mlCacheExpected = mlCacheRaw.replaceAll(oldA, newA).replaceAll(oldB, newB);
  const mlProof = "ml1:" + JSON.stringify({
    version: 1,
    op: "create",
    select_sql: `SELECT '${oldA}'`,
    binding: {
      sql: `SELECT '${oldA}'`,
      bindings: [{
        name: "D_A.T_A",
        namespace: "d_a",
        table: "t_a",
        history: {
          started_ms: 1,
          earliest_ms: 0,
          created_ms: 0,
          before: false,
          point: { kind: "statement", table_uuid: oldA, snapshot_id: "1", parent_snapshot_id: null, timestamp_ms: 1 },
        },
      }],
      views: [],
      security: { user: "USER", role: "ROLE", roles: ["ROLE"] },
      result_authorization: { user_id: "u", primary_role_id: "r", effective_role_ids: [], grants_version: 0, object_versions: [], time_dependent_policy: false },
      result_cache: {
        enabled: true,
        eligible: true,
        tables: [{ namespace: "d_a", table: "t_a", table_uuid: oldA, snapshot_id: "1", generation: 1 }],
        params: {},
        database_id: null,
        schema_id: null,
      },
    },
    scope: {
      user: oldA,
      primary_role: oldB,
      active_roles: null,
      session_values: {
        [mlCacheKey]: mlCacheRaw,
        "PARAM.TIMEZONE": `zone-${oldA}`,
      },
      auth_dependencies: {},
      time_dependent: false,
      unknown: false,
    },
    extra: { name: "MODEL", definition: `SELECT '${oldA}'`, input_table: oldA.replaceAll("-", "") },
  });

  const entries = [
    {
      type: "execute",
      ddl_v2: true,
      session: oldA,
      sql: `SELECT '${oldA}', '${oldB}' -- comment ${oldA}`,
      operation: oldA.replaceAll("-", ""),
      seed: oldB.replaceAll("-", ""),
      now: 1,
      client_operation: true,
    },
    {
      type: "execute_columns",
      session: "session-1",
      sql: `ALTER TABLE D_A.T_A ADD COLUMN C VARCHAR COMMENT '${oldA}'`,
      operation: oldA.replaceAll("-", ""),
      seed: "2".repeat(32),
      now: 2,
      client_operation: false,
    },
    {
      type: "open_session_for",
      key: oldA,
      issuer: `https://issuer.example/${oldA}`,
      subject: `subject-${oldB}`,
      display_name: `name-${oldA}`,
      seed: "3".repeat(32),
      now: 3,
    },
    { type: "register_table_data", table: "4".repeat(32), table_uuid: oldA },
    {
      type: "claim_columns",
      operation: "5".repeat(32),
      plan: { table_uuid: oldA, base_schema_id: 0, schema_id: 1, added_field_id: 1 },
      failure: { code: "BAD", message: `user failure ${oldA}` },
      now: 4,
    },
    {
      type: "step_ctas",
      session: "session-1",
      operation: "6".repeat(32),
      step: {
        stage: "created",
        pin: pin(oldA),
      },
      now: 5,
    },
    {
      type: "step_ctas",
      session: "session-1",
      operation: "7".repeat(32),
      step: {
        stage: "prepared",
        body: commitBody(oldA, "path/a"),
        profile: JSON.stringify({ route: "warehouse", note: oldA }),
      },
      now: 6,
    },
    {
      type: "step_ctas",
      session: "session-1",
      operation: "8".repeat(32),
      step: {
        stage: "finish",
        proof: JSON.stringify({ kind: "committed", version: { table_uuid: oldB, snapshot_id: 7, schema_id: 0 } }),
        mapping_access: true,
        previous: pin(oldB),
      },
      now: 7,
    },
    {
      type: "step_ctas",
      session: "session-1",
      operation: "9".repeat(32),
      step: {
        stage: "abandon",
        created_uuid: oldA,
        message: `abandoned ${oldA}`,
        code: "COMMIT_CONFLICT",
      },
      now: 8,
    },
    {
      type: "step_clone",
      session: "session-1",
      operation: "a".repeat(32),
      actor: null,
      action: {
        stage: "planned",
        plans: [{
          source_uuid: oldA,
          metadata: "s3://source-lake/path/a/metadata/00001.metadata.json",
          snapshot: null,
          schema_id: 0,
          uuid: oldB,
          root: "s3://source-lake/path/b-root",
        }],
      },
      now: 9,
    },
    {
      type: "publish_stream",
      session: "session-1",
      operation: "b".repeat(32),
      source: { table_uuid: oldA, snapshot_id: "1", schema_id: 0 },
      now: 10,
    },
    {
      type: "admit_insert",
      query_id: "c".repeat(32),
      session: "session-1",
      operation: "d".repeat(32),
      sql: `INSERT INTO D_A.T_A VALUES ('${oldA}')`,
      pin: {
        ...pin(oldA),
        input: {
          request: warehouseRequest,
          plan: ctasPlan,
          copy: {
            stamp: "stamp-old",
            files: [{
              name: oldA,
              location: `https://stage.example/bucket/stages/${oldA}`,
              etag: oldB,
              size: 1,
            }],
          },
        },
      },
      now: 11,
    },
    {
      type: "admit_upload",
      query_id: "e".repeat(32),
      session: "session-1",
      operation: "f".repeat(32),
      object_id: "1".repeat(32),
      sql: `INSERT INTO D_A.T_A VALUES ('${oldB}')`,
      pin: null,
      now: 12,
    },
    {
      type: "insert_step",
      session: "session-1",
      operation: "1".repeat(32),
      epoch: 0,
      action: { stage: "prepared", body: commitBody(oldA, "path/a"), rows: "1" },
      now: 13,
    },
    {
      type: "insert_step",
      session: "session-1",
      operation: "2".repeat(32),
      epoch: 0,
      action: {
        stage: "proof",
        proof: JSON.stringify({ kind: "committed", version: { table_uuid: oldB, snapshot_id: 7, schema_id: 0 } }),
      },
      now: 14,
    },
    {
      type: "insert_step",
      session: "session-1",
      operation: "3".repeat(32),
      epoch: 0,
      action: { stage: "fail", reason: `user failure ${oldA}` },
      now: 15,
    },
    {
      type: "claim_data_intent",
      session: "session-1",
      intent: {
        operation: "4".repeat(32),
        namespace: "d_a",
        table: "t_a",
        table_uuid: oldA,
        warehouse: "w",
        body: commitBody(oldA, "path/a"),
        prefixes: ["s3://source-lake/path/a/data/op", "s3://source-lake/path/a/metadata/op"],
        bytes: 1,
        statement: `INSERT INTO D_A.T_A -- ${oldA}`,
      },
      now: 16,
    },
    {
      type: "data_proof",
      session: "session-1",
      actor: "5".repeat(32),
      operation: "6".repeat(32),
      proof: JSON.stringify({ kind: "committed", version: { table_uuid: oldA, snapshot_id: 1, schema_id: 0 } }),
      now: 17,
    },
    {
      type: "wap_write_pin",
      session: "session-1",
      operation: "7".repeat(32),
      pin: { ...pin(oldA), snapshot_id: "1" },
      now: 18,
    },
    {
      type: "wap_write_prepared",
      session: "session-1",
      operation: "8".repeat(32),
      body: commitBody(oldA, "path/a"),
      snapshot_id: "42",
      rows: "1",
      columns: ["ID"],
      now: 19,
    },
    {
      type: "wap_publish_prepared",
      session: "session-1",
      operation: "9".repeat(32),
      body: commitBody(oldB, "path/b"),
      snapshot_id: "43",
      timestamp_ms: 2,
      now: 20,
    },
    {
      type: "wap_discard_prepared",
      session: "session-1",
      operation: "a".repeat(32),
      body: JSON.stringify({
        requirements: [
          { type: "assert-table-uuid", uuid: oldA },
          { type: "assert-ref-snapshot-id", ref: "branch", "snapshot-id": 43 },
        ],
        updates: [
          { action: "remove-snapshot-ref", "ref-name": "branch" },
          { action: "remove-snapshots", "snapshot-ids": [43] },
        ],
      }),
      now: 21,
    },
    {
      type: "wap_proof",
      session: "session-1",
      operation: "b".repeat(32),
      epoch: 0,
      proof: JSON.stringify({ kind: "committed", version: { table_uuid: oldA, snapshot_id: "42", schema_id: 0 } }),
      now: 22,
    },
    {
      type: "wap_fail",
      session: "session-1",
      operation: "c".repeat(32),
      epoch: 0,
      error: { code: "X", sqlstate: "XX000", message: `failed ${oldA}`, [oldA]: oldA },
      now: 23,
    },
    {
      type: "admin_create_proof",
      session: "session-1",
      actor: "d".repeat(32),
      operation: "e".repeat(32),
      proof: { table_uuid: oldA, schema_id: 0 },
      now: 24,
    },
    {
      type: "finish_create",
      session: "session-1",
      operation: "f".repeat(32),
      proof: { table_uuid: oldB.replaceAll("-", ""), schema_id: 0 },
      now: 25,
    },
    {
      type: "publish_ml",
      session: "session-1",
      sql: `CREATE ML MODEL M AS SELECT '${oldA}'`,
      proof: mlProof,
      artifact: "e30=",
      operation: "a1".repeat(16),
      seed: "b2".repeat(16),
      now: 26,
    },
    {
      type: "insert_step",
      session: "session-1",
      operation: "c3".repeat(16),
      epoch: 0,
      action: { stage: "task_profile", profile: JSON.stringify({ route: "warehouse", note: oldA }) },
      now: 27,
    },
    {
      type: "export_ready",
      operation: "d4".repeat(16),
      result: { file: `stages/op/${oldA}.csv`, rows: 1, bytes: 1, sha256: "0".repeat(64) },
      now: 28,
    },
    {
      type: "fail_export",
      session: "session-1",
      operation: "e5".repeat(16),
      error: { code: "X", sqlstate: "XX000", message: `export ${oldA}`, status: 500 },
      now: 29,
    },
    {
      type: "gc_checkpoint",
      generation: 1,
      now: 30,
      roots: ["s3://source-lake/path/a", "s3://source-lake/path/b/"],
      finish: false,
      storage_bytes: "123",
    },
  ];
  const backup = {
    schema: 1,
    ns: namespace,
    rows: entries.map((entry, i) => ({ version: i + 1, entry: JSON.stringify(entry) })),
  };
  const immutable = structuredClone(backup);
  const mapped = applyPhysicalMapping(backup, mapping);
  assert.deepEqual(backup, immutable);
  const row = (i) => JSON.parse(mapped.rows[i].entry);
  assert.equal(row(0).sql, entries[0].sql);
  assert.equal(row(0).operation, oldA.replaceAll("-", ""));
  assert.equal(row(0).session, oldA);
  assert.equal(row(1).sql, entries[1].sql);
  assert.equal(row(2).key, oldA);
  assert.equal(row(2).issuer, `https://issuer.example/${oldA}`);
  assert.equal(row(2).display_name, `name-${oldA}`);
  assert.equal(row(3).table_uuid, newA);
  assert.equal(row(3).table, "4".repeat(32));
  assert.equal(row(4).plan.table_uuid, newA);
  assert.equal(row(4).failure.message, `user failure ${oldA}`);
  const created = row(5).step.pin;
  assert.equal(created.table_uuid, newA);
  assert.deepEqual(created.prefixes, [
    `s3://target-lake/path/a/data/${oldA.replaceAll("-", "")}`,
    "s3://target-lake/path/a/metadata/op",
  ]);
  const preparedBody = JSON.parse(row(6).step.body);
  assert.equal(preparedBody.requirements[0].uuid, newA);
  assert.equal(preparedBody.updates[0].snapshot["manifest-list"], "s3://target-lake/path/a/metadata/op-manifest.avro");
  assert.equal(preparedBody.updates[0].snapshot.summary["user.note"], `keep ${oldA}`);
  assert.equal(preparedBody.updates[0].snapshot.summary["shirokuma.op.0123456789abcdef0123456789abcdef.0"], "insert");
  assert.equal(preparedBody.updates[1].action, "set-snapshot-ref");
  assert.equal(row(6).step.profile, JSON.stringify({ route: "warehouse", note: oldA }));
  const finished = row(7).step;
  assert.equal(JSON.parse(finished.proof).version.table_uuid, newB);
  assert.equal(finished.previous.table_uuid, newB);
  assert.deepEqual(finished.previous.prefixes, [
    `s3://target-lake/path/a/data/${oldA.replaceAll("-", "")}`,
    "s3://target-lake/path/a/metadata/op",
  ]);
  assert.equal(row(8).step.created_uuid, newA);
  assert.equal(row(8).step.message, `abandoned ${oldA}`);
  const clonePlan = row(9).action.plans[0];
  assert.equal(clonePlan.source_uuid, newA);
  assert.equal(clonePlan.uuid, newB);
  assert.equal(clonePlan.metadata, "s3://target-lake/path/a/metadata/00001.metadata.json");
  assert.equal(clonePlan.root, "s3://target-lake/path/b-root");
  assert.equal(row(10).source.table_uuid, newA);
  const inserted = row(11).pin;
  assert.equal(inserted.table_uuid, newA);
  assert.equal(inserted.input.copy.files[0].location, `https://stage.example/bucket/stages/${oldA}`);
  const req = JSON.parse(inserted.input.request);
  assert.equal(req.sql, `INSERT INTO d_a.t_a SELECT '${oldA}' -- comment ${oldB}`);
  assert.equal(req.bindings[0].history.point.table_uuid, newA);
  assert.equal(req.bindings[0].frozen.table_uuid, newA);
  assert.equal(req.bindings[0].policies.mapping[0].frozen.table_uuid, newB);
  assert.equal(req.streams[0].source_table_uuid, newA);
  assert.equal(req.streams[0].source.frozen.table_uuid, newA);
  assert.equal(req.views[0].sql, `SELECT '${oldA}' AS USER_VALUE`);
  assert.equal(req.views[0].saved.proof, oldA);
  assert.equal(req.views[0].metadata.rows[0][0], oldA);
  assert.equal(req.views[0].bindings[0].history.point.table_uuid, newB);
  assert.equal(req.views[0].bindings[0].frozen.table_uuid, newB);
  assert.equal(req.views[0].views[0].bindings[0].frozen.table_uuid, newA);
  assert.equal(req.views[0].row_access.body, `ID <> '${oldA}'`);
  assert.equal(req.views[0].row_access_mapping[0].frozen.table_uuid, newA);
  assert.equal(req.result_cache.tables[0].table_uuid, newA);
  assert.equal(req.result_cache.tables[1].table_uuid, newB);
  assert.equal(req.result_cache.params.TIMEZONE, oldA);
  assert.equal(req.stages[0].options.userValue, oldA);
  assert.equal(req.stages[0].sources[0].file.name, oldA);
  assert.equal(req.stages[0].sources[0].file.location, `https://stage.example/bucket/stages/${oldA}`);
  assert.equal(req.stages[0].sources[0].url, `https://stage.example/bucket/stages/${oldA}?signed=${oldB}`);
  assert.equal(req.operation_id, "01900000-0000-7000-8000-000000000001");
  assert.equal(req.security.user, `USER_${oldA}`);
  const plan = JSON.parse(inserted.input.plan);
  assert.equal(plan.sql, `SELECT '${oldA}' FROM D_A.T_A`);
  assert.equal(plan.scope.bindings[0].frozen.table_uuid, newA);
  assert.equal(plan.scope.bindings[0].policies.mapping[0].frozen.table_uuid, newB);
  assert.equal(plan.scope.streams[0].source_table_uuid, newA);
  assert.equal(plan.scope.streams[0].source.frozen.table_uuid, newA);
  assert.equal(plan.scope.views[0].bindings[0].frozen.table_uuid, newB);
  assert.equal(plan.scope.security.user, `USER_${oldA}`);
  assert.equal(row(12).pin, null);
  const insertPrepared = row(13).action.body;
  assert.equal(JSON.parse(insertPrepared).requirements[0].uuid, newA);
  assert.equal(JSON.parse(insertPrepared).updates[2].updates["user.property"], `keep ${oldA}`);
  assert.equal(JSON.parse(row(14).action.proof).version.table_uuid, newB);
  assert.equal(row(15).action.reason, `user failure ${oldA}`);
  const intent = row(16).intent;
  assert.equal(intent.table_uuid, newA);
  assert.equal(intent.statement, `INSERT INTO D_A.T_A -- ${oldA}`);
  assert.equal(intent.operation, "4".repeat(32));
  assert.deepEqual(intent.prefixes, ["s3://target-lake/path/a/data/op", "s3://target-lake/path/a/metadata/op"]);
  assert.equal(JSON.parse(intent.body).requirements[0].uuid, newA);
  assert.equal(JSON.parse(row(17).proof).version.table_uuid, newA);
  assert.equal(row(18).pin.table_uuid, newA);
  assert.equal(JSON.parse(row(19).body).requirements[0].uuid, newA);
  assert.equal(JSON.parse(row(19).body).updates[0].snapshot["manifest-list"], "s3://target-lake/path/a/metadata/op-manifest.avro");
  assert.equal(JSON.parse(row(20).body).requirements[0].uuid, newB);
  assert.equal(JSON.parse(row(20).body).updates[0].snapshot["manifest-list"], "s3://target-lake/path/b/metadata/op-manifest.avro");
  assert.equal(JSON.parse(row(21).body).requirements[0].uuid, newA);
  assert.equal(row(22).proof && JSON.parse(row(22).proof).version.table_uuid, newA);
  assert.equal(row(23).error.message, `failed ${oldA}`);
  assert.equal(row(23).error[oldA], oldA);
  assert.equal(row(24).proof.table_uuid, newA);
  assert.equal(row(25).proof.table_uuid, newB.replaceAll("-", ""));
  const ml = JSON.parse(row(26).proof.slice(4));
  assert.equal(ml.binding.result_cache.tables[0].table_uuid, newA);
  assert.equal(ml.binding.bindings[0].history.point.table_uuid, newA);
  assert.equal(ml.select_sql, `SELECT '${oldA}'`);
  assert.equal(ml.extra.definition, `SELECT '${oldA}'`);
  assert.equal(ml.scope.user, oldA);
  assert.equal(ml.scope.primary_role, oldB);
  assert.deepEqual(Object.keys(ml.scope.session_values), [mlCacheKey, "PARAM.TIMEZONE"]);
  assert.equal(ml.scope.session_values[mlCacheKey], mlCacheExpected);
  assert.equal(ml.scope.session_values["PARAM.TIMEZONE"], `zone-${oldA}`);
  assert.ok(ml.scope.session_values[mlCacheKey].includes("9223372036854775806"));
  assert.ok(ml.scope.session_values[mlCacheKey].includes("9223372036854775807"));
  assert.equal(row(26).artifact, "e30=");
  assert.equal(row(27).action.profile, JSON.stringify({ route: "warehouse", note: oldA }));
  assert.equal(row(28).result.file, `stages/op/${oldA}.csv`);
  assert.equal(row(29).error.message, `export ${oldA}`);
  assert.deepEqual(row(30).roots, ["s3://target-lake/path/a", "s3://target-lake/path/b/"]);
  assert.equal(mapped.rows[0].entry, backup.rows[0].entry);

  // Missing mapping, unknown structure and unknown location are explicit rejections.
  assert.throws(
    () => applyPhysicalMapping({
      schema: 1,
      ns: namespace,
      rows: [{ version: 1, entry: JSON.stringify({ type: "register_table_data", table: "1".repeat(32), table_uuid: thirdUuid }) }],
    }, mapping),
    /missing physical UUID mapping/,
  );
  assert.throws(
    () => applyPhysicalMapping({
      schema: 1,
      ns: namespace,
      rows: [{ version: 1, entry: JSON.stringify({
        type: "publish_stream",
        session: "s",
        operation: "1".repeat(32),
        source: { table_uuid: thirdUuid, snapshot_id: null, schema_id: 0 },
        now: 1,
      }) }],
    }, mapping),
    /missing physical UUID mapping/,
  );
  assert.throws(
    () => applyPhysicalMapping({
      schema: 1,
      ns: namespace,
      rows: [{ version: 1, entry: JSON.stringify({ type: "future_entry", table_uuid: oldA }) }],
    }, mapping),
    /unsupported account log entry type/,
  );
  assert.throws(
    () => applyPhysicalMapping({
      schema: 1,
      ns: namespace,
      rows: [{ version: 1, entry: JSON.stringify({
        type: "publish_ml",
        session: "s",
        sql: "SELECT 1",
        proof: "ml1:" + JSON.stringify({
          version: 1,
          op: "create",
          select_sql: "SELECT 1",
          binding: {
            sql: "SELECT 1", bindings: [], views: [], security: {},
            result_authorization: null, result_cache: null,
          },
          scope: {
            user: "u", primary_role: "r", active_roles: null,
            session_values: {
              ["__INTERNAL_ML_RESULT_CACHE_TABLES__"]: JSON.stringify([{
                namespace: "d", table: "t", table_uuid: thirdUuid,
                snapshot_id: null, generation: 1,
              }]),
            },
            auth_dependencies: {}, time_dependent: false, unknown: false,
          },
          extra: {},
        }),
        artifact: "e30=",
        operation: "1".repeat(32),
        seed: "2".repeat(32),
        now: 1,
      }) }],
    }, mapping),
    /missing physical UUID mapping/,
  );
  assert.throws(
    () => applyPhysicalMapping({
      schema: 1,
      ns: namespace,
      rows: [{ version: 1, entry: JSON.stringify({
        type: "data_proof", session: "s", actor: "a", operation: "1".repeat(32),
        proof: JSON.stringify({ kind: "future", version: { table_uuid: oldA } }), now: 1,
      }) }],
    }, mapping),
    /unsupported .* kind/,
  );
  assert.throws(
    () => applyPhysicalMapping({
      schema: 1,
      ns: namespace,
      rows: [{ version: 1, entry: JSON.stringify({
        type: "gc_checkpoint", generation: 1, now: 1,
        roots: ["s3://first-source/path/a", "s3://second-source/path/b"],
        finish: false,
      }) }],
    }, mapping),
    /unknown physical location mapping/,
  );
  assert.throws(
    () => applyPhysicalMapping({
      schema: 1,
      ns: namespace,
      rows: [{ version: 1, entry: JSON.stringify({
        type: "gc_checkpoint", generation: 1, now: 1, roots: ["https://not-s3/path"], finish: false,
      }) }],
    }, mapping),
    /unsupported physical location/,
  );
  assert.throws(
    () => applyPhysicalMapping({
      schema: 1,
      ns: namespace,
      rows: [{ version: 1, entry: JSON.stringify({
        type: "claim_data_intent",
        session: "s",
        intent: {
          operation: "1".repeat(32), namespace: "n", table: "t", table_uuid: oldA, warehouse: "w",
          body: JSON.stringify({
            requirements: [{ type: "assert-table-uuid", uuid: oldA }, { type: "future-requirement" }],
            updates: [],
          }),
          prefixes: [], bytes: 0, statement: "X",
        },
        now: 1,
      }) }],
    }, mapping),
    /unsupported .*requirements?/ ,
  );
  assert.throws(
    () => applyPhysicalMapping({
      schema: 1,
      ns: namespace,
      rows: [{ version: 1, entry: JSON.stringify({
        type: "wap_write_prepared",
        session: "s",
        operation: "1".repeat(32),
        body: JSON.stringify({
          requirements: [{ type: "assert-table-uuid", uuid: oldA }],
          updates: [{ action: "future-update" }],
        }),
        snapshot_id: "1", rows: "1", now: 1,
      }) }],
    }, mapping),
    /unsupported .* action/,
  );

  // New exports require an explicit stop confirmation and reject unmapped physical refs.
  const source = createAccountDb();
  run(source.db, "INSERT INTO audit_sink(id, namespace, cutoff) VALUES(1, ?, 0)", namespace);
  source.tx(() => {
    const insert = source.db.prepare("INSERT INTO authz_log(version, entry) VALUES(?, ?)");
    for (const [i, entry] of entries.entries()) insert.run(i + 1, JSON.stringify(entry));
  });
  assert.throws(() => exportAccount(source.storage, namespace), /invalid stop confirmation/);
  assert.throws(
    () => exportAccount(source.storage, namespace, { confirmation: stopConfirmation() }),
    /physical mapping required/,
  );
  assert.throws(
    () => exportAccountParts(source.storage, namespace, { confirmation: stopConfirmation() }),
    /physical mapping required/,
  );
  const partialMapping = {
    bucket: "target-lake",
    tables: { "d_a/tables/t_a": "s3://target-lake/path/a.metadata.json" },
    uuids: { [oldB]: newB },
  };
  assert.throws(
    () => exportAccount(source.storage, namespace, confirmedOptions({ physical: partialMapping })),
    /missing physical UUID mapping/,
  );
  assert.throws(
    () => exportAccountParts(source.storage, namespace, {
      confirmation: stopConfirmation(), physical: partialMapping,
    }),
    /missing physical UUID mapping/,
  );
  const exported = exportAccount(
    source.storage,
    namespace,
    confirmedOptions({ physical: mapping }),
  );
  assert.deepEqual(exported.physical, mapping);
  assert.deepEqual(exported.locations, { "source-lake": "target-lake" });
  assert.equal(exported.rows.length, entries.length);
  assert.equal(JSON.parse(exported.rows[3].entry).table_uuid, oldA);
  const expectedExported = JSON.parse(JSON.stringify(
    applyPhysicalMapping(coreBackup(exported), mapping),
  ));
  const directDest = createAccountDb();
  importAccount(directDest.storage, namespace, exported);
  assert.deepEqual(JSON.parse(JSON.stringify(storedCore(directDest.db))), expectedExported);
  assert.deepEqual(
    JSON.parse(storedCore(directDest.db).rows[30].entry).roots,
    ["s3://target-lake/path/a", "s3://target-lake/path/b/"],
  );
  directDest.db.close();
  {
    const noStop = structuredClone(exported);
    delete noStop.stopPoint;
    assert.throws(
      () => importAccount(createAccountDb().storage, namespace, noStop),
      /stop point required for physical mapping/,
    );
    const noLocations = structuredClone(exported);
    delete noLocations.locations;
    assert.throws(
      () => importAccount(createAccountDb().storage, namespace, noLocations),
      /missing physical locations/,
    );
    const wrongSource = structuredClone(exported);
    wrongSource.locations = { "other-source": "target-lake" };
    assert.throws(
      () => importAccount(createAccountDb().storage, namespace, wrongSource),
      /physical location mapping mismatch/,
    );
    const wrongTarget = structuredClone(exported);
    wrongTarget.locations = { "source-lake": "other-bucket" };
    assert.throws(
      () => importAccount(createAccountDb().storage, namespace, wrongTarget),
      /invalid transfer locations/,
    );
    const missingUuid = structuredClone(exported);
    missingUuid.physical.uuids = { [oldB]: newB, [newA]: thirdUuid };
    assert.throws(
      () => importAccount(createAccountDb().storage, namespace, missingUuid),
      /missing physical UUID mapping/,
    );
    const noStopWithRefs = structuredClone(exported);
    delete noStopWithRefs.stopPoint;
    delete noStopWithRefs.physical;
    noStopWithRefs.locations = {};
    assert.throws(
      () => importAccount(createAccountDb().storage, namespace, noStopWithRefs),
      /physical locations without mapping/,
    );
  }
  {
    const transfer = exportAccountParts(source.storage, namespace, {
      confirmation: stopConfirmation(), physical: mapping, rowsPerPart: 7,
    });
    const legacyManifest = structuredClone(transfer.manifest);
    legacyManifest.version = 1;
    delete legacyManifest.locations;
    const legacyDest = createAccountDb();
    importAccountParts(legacyDest.storage, namespace, legacyManifest, transfer.parts);
    assert.deepEqual(
      JSON.parse(JSON.stringify(storedCore(legacyDest.db))),
      expectedExported,
    );
    legacyDest.db.close();
  }
  // Legacy backup shape (no stop point, no mapping) remains readable as-is.
  const legacy = {
    schema: 1,
    ns: namespace,
    rows: [{ version: 1, entry: JSON.stringify({ type: "register_table_data", table: "1".repeat(32), table_uuid: oldA }) }],
  };
  const legacyTarget = createAccountDb();
  importAccount(legacyTarget.storage, namespace, legacy);
  assert.equal(JSON.parse(storedCore(legacyTarget.db).rows[0].entry).table_uuid, oldA);
  legacyTarget.db.close();
  {
    const legacyAi = coreBackup(JSON.parse(JSON.stringify(aiBackup)));
    assert.equal(Object.prototype.hasOwnProperty.call(legacyAi, "stopPoint"), false);
    const legacyAiTarget = createAccountDb({ ai: true });
    importAccount(legacyAiTarget.storage, namespace, legacyAi);
    assert.deepEqual(JSON.parse(JSON.stringify(storedCore(legacyAiTarget.db))), legacyAi);
    legacyAiTarget.db.close();
  }
  source.db.close();
  console.log("OK type-aware physical UUID and location mapping");
}

// Lossless JSON: only changed physical string tokens are replaced. i64/i64-like
// numbers, whitespace, key order, SQL and raw strings remain byte-for-byte.
{
  const oldA = "11111111-1111-4111-8111-111111111111";
  const oldB = "22222222-2222-4222-8222-222222222222";
  const newA = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
  const newB = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
  const mapping = {
    bucket: "target-lake",
    tables: {
      "d_a/tables/t_a": "s3://target-lake/path/a.metadata.json",
      "d_b/tables/t_b": "s3://target-lake/path/b.metadata.json",
    },
    uuids: { [oldA]: newA, [oldB]: newB },
  };
  const hugeBody = `{
  "requirements": [
    {"type": "assert-table-uuid", "uuid": "${oldA}"},
    {"type": "assert-ref-snapshot-id", "ref": "main", "snapshot-id": 9223372036854775806}
  ],
  "updates": [
    {
      "action": "add-snapshot",
      "snapshot": {
        "snapshot-id": 9223372036854775806,
        "parent-snapshot-id": 9223372036854775805,
        "sequence-number": 9223372036854775807,
        "manifest-list": "s3://source-lake/path/a/metadata/op-manifest.avro",
        "timestamp-ms": 9223372036854775806,
        "schema-id": 0,
        "summary": {"operation": "append", "note": "${oldA}"}
      }
    },
    {
      "action": "set-properties",
      "updates": {
        "write.data.path": "s3://source-lake/path/a/data",
        "user.note": "${oldA}"
      }
    }
  ]
}`;
  const expectedHugeBody = hugeBody
    .replace(`"uuid": "${oldA}"`, `"uuid": "${newA}"`)
    .replaceAll("s3://source-lake/", "s3://target-lake/");
  const bodyToken = JSON.stringify(hugeBody);
  const rawClaimEntry = `{ "type": "claim_data_intent", "session": "s", "now": 9223372036854775806,
  "intent": { "operation": "1234567890abcdef1234567890abcdef", "namespace": "d_a", "table": "t_a",
    "table_uuid": "${oldA}", "warehouse": "w", "body": ${bodyToken},
    "prefixes": ["s3://source-lake/path/a/data/op", "s3://source-lake/path/a/metadata/op"],
    "bytes": 9223372036854775806, "statement": "INSERT -- ${oldA}" } }`;
  const expectedClaimEntry = rawClaimEntry
    .replace(`"table_uuid": "${oldA}"`, `"table_uuid": "${newA}"`)
    .replace(bodyToken, JSON.stringify(expectedHugeBody))
    .replace(
      '["s3://source-lake/path/a/data/op", "s3://source-lake/path/a/metadata/op"]',
      '["s3://target-lake/path/a/data/op", "s3://target-lake/path/a/metadata/op"]',
    );
  const rawProof = `{ "kind": "committed", "version": { "table_uuid": "${oldB}", "snapshot_id": 9223372036854775806, "schema_id": 0 }, "note": "${oldB}" }`;
  const expectedProof = rawProof.replace(`"table_uuid": "${oldB}"`, `"table_uuid": "${newB}"`);
  const rawProofEntry = `{ "type": "data_proof", "session": "s", "actor": "a", "operation": "1234567890abcdef1234567890abcdef", "proof": ${JSON.stringify(rawProof)}, "now": 9223372036854775806 }`;
  const expectedProofEntry = rawProofEntry.replace(
    JSON.stringify(rawProof),
    JSON.stringify(expectedProof),
  );
  const rawRequest = `{
  "sql": "SELECT 1",
  "bindings": [
    {
      "name": "D_A.T_A", "namespace": "d_a", "table": "t_a",
      "frozen": { "table_uuid": "${oldA}", "snapshot_id": 9223372036854775806, "schema_id": 0 },
      "history": { "started_ms": 1, "earliest_ms": 0, "created_ms": 0, "before": false,
        "point": { "kind": "statement", "table_uuid": "${oldA}", "snapshot_id": 9223372036854775807, "parent_snapshot_id": null, "timestamp_ms": 1 } }
    },
    {
      "name": "D_B.T_B", "namespace": "d_b", "table": "t_b",
      "frozen": { "table_uuid": "${oldB}", "snapshot_id": null, "schema_id": 0 }
    }
  ],
  "views": [],
  "security": { "user": "USER", "role": "ROLE", "roles": ["ROLE"] },
  "result_cache": { "enabled": true, "eligible": true,
    "tables": [{"namespace": "d_a", "table": "t_a", "table_uuid": "${oldA}", "snapshot_id": "9223372036854775806", "generation": 9223372036854775806}],
    "params": {}, "database_id": null, "schema_id": null }
}`;
  const expectedRequest = rawRequest.replaceAll(oldA, newA).replaceAll(oldB, newB);
  const rawInsertEntry = `{ "type": "admit_insert", "session": "s", "operation": "1234567890abcdef1234567890abcdef",
  "sql": "INSERT INTO D_A.T_A VALUES (1)", "now": 9223372036854775806,
  "pin": { "namespace": "d_a", "table": "t_a", "table_uuid": "${oldA}", "schema_id": 0, "snapshot_id": null,
    "prefixes": ["s3://source-lake/path/a/data/op"],
    "input": { "request": ${JSON.stringify(rawRequest)}, "plan": ${JSON.stringify(JSON.stringify({
      sql: "SELECT 1",
      scope: { bindings: [], streams: [], stages: [], views: [], security: {} },
      columns: [],
    }))} } } }`;
  const rawEntries = [rawClaimEntry, rawProofEntry, rawInsertEntry];
  const backup = {
    schema: 1,
    ns: namespace,
    rows: rawEntries.map((entry, i) => ({ version: i + 1, entry })),
  };
  const immutable = structuredClone(backup);
  const mapped = applyPhysicalMapping(backup, mapping);
  assert.deepEqual(backup, immutable);
  assert.equal(mapped.rows[0].entry, expectedClaimEntry);
  assert.equal(mapped.rows[1].entry, expectedProofEntry);
  const mappedInsert = JSON.parse(mapped.rows[2].entry);
  assert.equal(mappedInsert.pin.input.request, expectedRequest);
  assert.equal(mapped.rows[2].entry, rawInsertEntry
    .replace(`"table_uuid": "${oldA}"`, `"table_uuid": "${newA}"`)
    .replace('["s3://source-lake/path/a/data/op"]', '["s3://target-lake/path/a/data/op"]')
    .replace(JSON.stringify(rawRequest), JSON.stringify(expectedRequest))
    .replace(
      JSON.stringify(JSON.stringify({
        sql: "SELECT 1",
        scope: { bindings: [], streams: [], stages: [], views: [], security: {} },
        columns: [],
      })),
      JSON.stringify(JSON.stringify({
        sql: "SELECT 1",
        scope: { bindings: [], streams: [], stages: [], views: [], security: {} },
        columns: [],
      })),
    ));
  for (const [index, literal] of [
    [0, "9223372036854775806"],
    [0, "9223372036854775805"],
    [0, "9223372036854775807"],
    [1, "9223372036854775806"],
    [2, "9223372036854775806"],
    [2, "9223372036854775807"],
  ]) {
    assert.ok(mapped.rows[index].entry.includes(literal));
  }
  assert.ok(mapped.rows[0].entry.includes(`\\"note\\": \\"${oldA}\\"`));
  assert.ok(mapped.rows[0].entry.includes(`\\"user.note\\": \\"${oldA}\\"`));
  assert.ok(mapped.rows[0].entry.includes(`"statement": "INSERT -- ${oldA}"`));
  assert.ok(mapped.rows[1].entry.includes(`\\"note\\": \\"${oldB}\\"`));
  console.log("OK lossless JSON number, formatting and raw-string preservation");
}

// ML artifact: standard base64 engine JSON maps only pinned[].table_uuid and
// mapping_pins[].table_uuid, keeps all other bytes, follows a second transfer,
// and leaves existing opaque synthetic artifacts untouched.
{
  const oldA = "11111111-1111-4111-8111-111111111111";
  const oldB = "22222222-2222-4222-8222-222222222222";
  const newA = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
  const newB = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
  const thirdA = "33333333-3333-4333-8333-333333333333";
  const thirdB = "44444444-4444-4444-8444-444444444444";
  const oldBHex = oldB.replaceAll("-", "");
  const newBHex = newB.replaceAll("-", "");
  const thirdBHex = thirdB.replaceAll("-", "");
  const mapping1 = {
    bucket: "target-lake",
    tables: {
      "d_a/tables/t_a": "s3://target-lake/path/a.metadata.json",
      "d_b/tables/t_b": "s3://target-lake/path/b.metadata.json",
    },
    uuids: { [oldA]: newA, [oldB]: newB },
  };
  const mapping2 = {
    bucket: "third-lake",
    tables: {
      "d_a/tables/t_a": "s3://third-lake/path/a.metadata.json",
      "d_b/tables/t_b": "s3://third-lake/path/b.metadata.json",
    },
    uuids: { [newA]: thirdA, [newB]: thirdB },
  };
  const toBase64 = (text) => Buffer.from(text, "utf8").toString("base64");
  const fromBase64 = (text) => Buffer.from(text, "base64").toString("utf8");
  const assertCanonicalBase64 = (text) => {
    assert.equal(Buffer.from(text, "base64").toString("base64"), text);
  };

  const timeseriesRaw = `{"format":"shirokuma-ml-timeseries-v2","version":2,"season_length":7,"last_timestamp":9223372036854775806,"step":9223372036854775807,"forecast":[0.0,1.0,1e-9,-0.0,0.12345678901234567],"lower":[-1.5,2.25,3e-7,4.0,5.5],"upper":[6.75,7.125,8.0,9.5,10.25],"pinned":[{"name":"INPUT_\\u0041_${oldA}","table_uuid":"${oldA}","snapshot_id":9223372036854775806,"schema_id":0},{"name":"MAPPED_${oldB}","table_uuid":"${oldBHex}","snapshot_id":null,"schema_id":1}],"mapping_pins":[{"namespace":"NS_${oldB}","table":"T_${oldA}","table_uuid":"${oldB}","snapshot_id":9223372036854775807,"schema_id":0},{"namespace":"NS2","table":"T2","table_uuid":"${oldA}","snapshot_id":null,"schema_id":2}]}`;
  const timeseriesExpected1 = timeseriesRaw
    .replaceAll(`"table_uuid":"${oldA}"`, `"table_uuid":"${newA}"`)
    .replaceAll(`"table_uuid":"${oldBHex}"`, `"table_uuid":"${newBHex}"`)
    .replaceAll(`"table_uuid":"${oldB}"`, `"table_uuid":"${newB}"`);
  const timeseriesExpected2 = timeseriesExpected1
    .replaceAll(`"table_uuid":"${newA}"`, `"table_uuid":"${thirdA}"`)
    .replaceAll(`"table_uuid":"${newBHex}"`, `"table_uuid":"${thirdBHex}"`)
    .replaceAll(`"table_uuid":"${newB}"`, `"table_uuid":"${thirdB}"`);
  const classificationRaw = `{"format":"shirokuma-ml-classification-v1","version":1,"season_length":7,"means":[0.0,-0.0,1e-300,123.45678901234567],"std_devs":[1.0,2.5,3e-12,0.3333333333333333],"coefficients":[1.2345678901234567,-9.876543210987654e-15,0.0,2.0],"intercept":-0.12345678901234568,"pinned":[{"name":"LABEL_${oldB}","table_uuid":"${oldB}","snapshot_id":9223372036854775805,"schema_id":0}],"mapping_pins":[]}`;
  const classificationExpected1 = classificationRaw.replace(
    `"table_uuid":"${oldB}"`,
    `"table_uuid":"${newB}"`,
  );
  const classificationExpected2 = classificationExpected1.replace(
    `"table_uuid":"${newB}"`,
    `"table_uuid":"${thirdB}"`,
  );

  const cacheRaw = `[{"namespace":"d","table":"t","table_uuid":"${oldA}","snapshot_id":"9223372036854775806","generation":9223372036854775806}]`;
  const cacheExpected1 = cacheRaw.replace(`"table_uuid":"${oldA}"`, `"table_uuid":"${newA}"`);
  const cacheExpected2 = cacheExpected1.replace(`"table_uuid":"${newA}"`, `"table_uuid":"${thirdA}"`);
  const proofRaw = `{"version":1,"op":"create","binding":{},"scope":{"session_values":{"__INTERNAL_ML_RESULT_CACHE_TABLES__":${JSON.stringify(cacheRaw)}}},"extra":{}}`;
  const proof1 = "ml1:" + proofRaw.replace(JSON.stringify(cacheRaw), JSON.stringify(cacheExpected1));
  const proof2 = "ml1:" + proofRaw.replace(JSON.stringify(cacheRaw), JSON.stringify(cacheExpected2));
  const entryFor = (artifactText) => ({
    type: "publish_ml",
    session: "session-1",
    sql: `CREATE ML MODEL M AS SELECT '${oldA}'`,
    proof: "ml1:" + proofRaw,
    artifact: toBase64(artifactText),
    operation: "a1".repeat(16),
    seed: "b2".repeat(16),
    now: 26,
  });
  const timeseriesEntry = entryFor(timeseriesRaw);
  const classificationEntry = entryFor(classificationRaw);
  const opaqueJsonEntry = {
    ...entryFor("{}"),
    artifact: toBase64(`{"format":"other-v1","pinned":[{"table_uuid":"${oldA}"}],"mapping_pins":[]}`),
  };
  const opaqueBytes = Buffer.from([0xff, 0x00, 0x01, 0xfe, 0x80]).toString("base64");
  const opaqueBytesEntry = { ...entryFor("{}"), artifact: opaqueBytes };
  const emptyOpaqueEntry = { ...entryFor("{}"), artifact: "e30=" };
  const backup = {
    schema: 1,
    ns: namespace,
    rows: [
      timeseriesEntry,
      classificationEntry,
      opaqueJsonEntry,
      opaqueBytesEntry,
      emptyOpaqueEntry,
    ].map((entry, index) => ({ version: index + 1, entry: JSON.stringify(entry) })),
  };
  const immutable = structuredClone(backup);
  const mapped = applyPhysicalMapping(backup, mapping1);
  assert.deepEqual(backup, immutable);

  assert.equal(
    mapped.rows[0].entry,
    JSON.stringify({
      ...timeseriesEntry,
      proof: proof1,
      artifact: toBase64(timeseriesExpected1),
    }),
  );
  assert.equal(
    mapped.rows[1].entry,
    JSON.stringify({
      ...classificationEntry,
      proof: proof1,
      artifact: toBase64(classificationExpected1),
    }),
  );
  assert.equal(mapped.rows[2].entry, JSON.stringify({ ...opaqueJsonEntry, proof: proof1 }));
  assert.equal(mapped.rows[3].entry, JSON.stringify({ ...opaqueBytesEntry, proof: proof1 }));
  assert.equal(mapped.rows[4].entry, JSON.stringify({ ...emptyOpaqueEntry, proof: proof1 }));
  assert.equal(mapped.rows[2].entry.includes(`"artifact":"${opaqueJsonEntry.artifact}"`), true);
  assert.equal(mapped.rows[3].entry.includes(`"artifact":"${opaqueBytes}"`), true);
  assert.equal(mapped.rows[4].entry.includes('"artifact":"e30="'), true);

  const mappedTimeseries = JSON.parse(mapped.rows[0].entry).artifact;
  const mappedClassification = JSON.parse(mapped.rows[1].entry).artifact;
  assertCanonicalBase64(mappedTimeseries);
  assertCanonicalBase64(mappedClassification);
  assert.equal(fromBase64(mappedTimeseries), timeseriesExpected1);
  assert.equal(fromBase64(mappedClassification), classificationExpected1);
  assert.ok(timeseriesExpected1.includes("9223372036854775806"));
  assert.ok(timeseriesExpected1.includes("9223372036854775807"));
  assert.ok(timeseriesExpected1.includes("0.12345678901234567"));
  assert.ok(timeseriesExpected1.includes("-0.0"));
  assert.ok(timeseriesExpected1.includes(`"name":"INPUT_\\u0041_${oldA}"`));
  assert.ok(timeseriesExpected1.includes(`"namespace":"NS_${oldB}"`));
  assert.ok(timeseriesExpected1.includes(`"table":"T_${oldA}"`));
  assert.equal(timeseriesExpected1.includes(`"table_uuid":"${oldA}"`), false);
  assert.ok(classificationExpected1.includes("1.2345678901234567"));
  assert.ok(classificationExpected1.includes("-9.876543210987654e-15"));
  assert.ok(classificationExpected1.includes("-0.12345678901234568"));
  assert.ok(classificationExpected1.includes(`"name":"LABEL_${oldB}"`));
  assert.equal(classificationExpected1.includes(`"table_uuid":"${oldB}"`), false);

  const remapped = applyPhysicalMapping(mapped, mapping2);
  assert.equal(
    remapped.rows[0].entry,
    JSON.stringify({
      ...timeseriesEntry,
      proof: proof2,
      artifact: toBase64(timeseriesExpected2),
    }),
  );
  assert.equal(
    remapped.rows[1].entry,
    JSON.stringify({
      ...classificationEntry,
      proof: proof2,
      artifact: toBase64(classificationExpected2),
    }),
  );
  assert.equal(remapped.rows[2].entry, JSON.stringify({ ...opaqueJsonEntry, proof: proof2 }));
  assert.equal(remapped.rows[3].entry, JSON.stringify({ ...opaqueBytesEntry, proof: proof2 }));
  assert.equal(remapped.rows[4].entry, JSON.stringify({ ...emptyOpaqueEntry, proof: proof2 }));
  const remappedTimeseries = JSON.parse(remapped.rows[0].entry).artifact;
  const remappedClassification = JSON.parse(remapped.rows[1].entry).artifact;
  assertCanonicalBase64(remappedTimeseries);
  assertCanonicalBase64(remappedClassification);
  assert.equal(fromBase64(remappedTimeseries), timeseriesExpected2);
  assert.equal(fromBase64(remappedClassification), classificationExpected2);
  assert.ok(proof2.includes("9223372036854775806"));
  assert.equal(timeseriesExpected2.includes(`"table_uuid":"${newA}"`), false);
  assert.equal(timeseriesExpected2.includes(`"table_uuid":"${newB}"`), false);
  assert.equal(classificationExpected2.includes(`"table_uuid":"${newB}"`), false);

  const publishRow = (artifact) => ({
    schema: 1,
    ns: namespace,
    rows: [{
      version: 1,
      entry: JSON.stringify({
        type: "publish_ml",
        session: "session-1",
        sql: "SELECT 1",
        proof: "ml1:" + proofRaw,
        artifact,
        operation: "1".repeat(32),
        seed: "2".repeat(32),
        now: 1,
      }),
    }],
  });
  const pinnedUnmapped = toBase64(`{"format":"shirokuma-ml-timeseries-v2","version":2,"season_length":7,"last_timestamp":1,"step":1,"forecast":[],"lower":[],"upper":[],"pinned":[{"name":"X","table_uuid":"${thirdA}","snapshot_id":null,"schema_id":0}],"mapping_pins":[]}`);
  assert.throws(
    () => applyPhysicalMapping(publishRow(pinnedUnmapped), mapping1),
    /missing physical UUID mapping for publish_ml\.artifact\.pinned\[0\]\.table_uuid/,
  );
  const mappingPinUnmapped = toBase64(`{"format":"shirokuma-ml-classification-v1","version":1,"season_length":7,"means":[],"std_devs":[],"coefficients":[],"intercept":0.0,"pinned":[{"name":"X","table_uuid":"${oldA}","snapshot_id":null,"schema_id":0}],"mapping_pins":[{"namespace":"D","table":"T","table_uuid":"${thirdB}","snapshot_id":null,"schema_id":0}]}`);
  assert.throws(
    () => applyPhysicalMapping(publishRow(mappingPinUnmapped), mapping1),
    /missing physical UUID mapping for publish_ml\.artifact\.mapping_pins\[0\]\.table_uuid/,
  );
  const missingPinned = toBase64('{"format":"shirokuma-ml-timeseries-v2","mapping_pins":[]}');
  assert.throws(
    () => applyPhysicalMapping(publishRow(missingPinned), mapping1),
    /missing ML artifact pinned/,
  );
  const missingMappingPins = toBase64('{"format":"shirokuma-ml-timeseries-v2","pinned":[]}');
  assert.throws(
    () => applyPhysicalMapping(publishRow(missingMappingPins), mapping1),
    /missing ML artifact mapping_pins/,
  );
  const badPinnedShape = toBase64('{"format":"shirokuma-ml-timeseries-v2","pinned":{},"mapping_pins":[]}');
  assert.throws(
    () => applyPhysicalMapping(publishRow(badPinnedShape), mapping1),
    /invalid publish_ml\.artifact\.pinned/,
  );
  const missingTableUuid = toBase64('{"format":"shirokuma-ml-classification-v1","pinned":[{}],"mapping_pins":[]}');
  assert.throws(
    () => applyPhysicalMapping(publishRow(missingTableUuid), mapping1),
    /invalid publish_ml\.artifact\.pinned\[0\]\.table_uuid/,
  );
  const nonStringTableUuid = toBase64('{"format":"shirokuma-ml-classification-v1","pinned":[{"table_uuid":42}],"mapping_pins":[]}');
  assert.throws(
    () => applyPhysicalMapping(publishRow(nonStringTableUuid), mapping1),
    /invalid publish_ml\.artifact\.pinned\[0\]\.table_uuid/,
  );
  const badMappingPinItem = toBase64('{"format":"shirokuma-ml-timeseries-v2","pinned":[],"mapping_pins":[[]]}');
  assert.throws(
    () => applyPhysicalMapping(publishRow(badMappingPinItem), mapping1),
    /invalid publish_ml\.artifact\.mapping_pins\[0\]/,
  );
  console.log("OK ML artifact physical pins, re-transfer, preservation and rejection");
}

// ML artifact fingerprint: retrain proof extra.artifact_fingerprint tracks the
// previous artifact bytes per model using fnv64 (with the trailing 0xff step).
// It maps old -> new only on an exact match, including consecutive retrains,
// interleaved models, opaque artifacts, and a second transfer.
{
  const oldA = "11111111-1111-4111-8111-111111111111";
  const oldB = "22222222-2222-4222-8222-222222222222";
  const newA = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
  const newB = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
  const thirdA = "33333333-3333-4333-8333-333333333333";
  const thirdB = "44444444-4444-4444-8444-444444444444";
  const modelA = "a".repeat(32);
  const modelB = "b".repeat(32);
  const modelC = "c".repeat(32);
  const unknownModel = "f".repeat(32);
  const retrainSeed1 = "d".repeat(32);
  const retrainSeed2 = "e".repeat(32);
  const retrainSeed3 = "1".repeat(32);
  const retrainSeed4 = "2".repeat(32);
  const mapping1 = {
    bucket: "target-lake",
    tables: {
      "d_a/tables/t_a": "s3://target-lake/path/a.metadata.json",
      "d_b/tables/t_b": "s3://target-lake/path/b.metadata.json",
    },
    uuids: { [oldA]: newA, [oldB]: newB },
  };
  const mapping2 = {
    bucket: "third-lake",
    tables: {
      "d_a/tables/t_a": "s3://third-lake/path/a.metadata.json",
      "d_b/tables/t_b": "s3://third-lake/path/b.metadata.json",
    },
    uuids: { [newA]: thirdA, [newB]: thirdB },
  };
  const toBase64 = (text) => Buffer.from(text, "utf8").toString("base64");
  const fnv64 = (bytes) => {
    let hash = 0xcbf29ce484222325n;
    for (const byte of bytes) {
      hash ^= BigInt(byte);
      hash = (hash * 0x100000001b3n) & 0xffffffffffffffffn;
    }
    hash ^= 0xffn;
    hash = (hash * 0x100000001b3n) & 0xffffffffffffffffn;
    return hash.toString(16).padStart(16, "0");
  };
  const fingerprintText = (text) => fnv64(Buffer.from(text, "utf8"));
  assert.equal(fnv64(Buffer.from("{}", "utf8")), "c736581983dda06e");

  const a0 = `{"format":"shirokuma-ml-timeseries-v2","version":2,"season_length":7,"last_timestamp":9223372036854775806,"step":9223372036854775807,"forecast":[0.0,-0.0,1e-9,0.12345678901234567],"lower":[-1.0,0.0,0.0,0.0],"upper":[1.0,0.0,0.0,0.0],"pinned":[{"name":"A0","table_uuid":"${oldA}","snapshot_id":9223372036854775806,"schema_id":0}],"mapping_pins":[{"namespace":"NS","table":"T","table_uuid":"${oldB}","snapshot_id":null,"schema_id":0}]}`;
  const a1 = `{"format":"shirokuma-ml-timeseries-v2","version":2,"season_length":7,"last_timestamp":9223372036854775805,"step":86400000,"forecast":[2.0,3.0],"lower":[1.5,2.5],"upper":[2.5,3.5],"pinned":[{"name":"A1","table_uuid":"${oldA}","snapshot_id":9223372036854775806,"schema_id":0}],"mapping_pins":[]}`;
  const a2 = `{"format":"shirokuma-ml-classification-v1","version":1,"season_length":7,"means":[0.0,1.0],"std_devs":[1.0,2.0],"coefficients":[0.5,-0.25],"intercept":0.125,"pinned":[{"name":"A2","table_uuid":"${oldB}","snapshot_id":null,"schema_id":0}],"mapping_pins":[]}`;
  const b0 = `{"format":"shirokuma-ml-classification-v1","version":1,"season_length":7,"means":[0.25],"std_devs":[1.5],"coefficients":[1.2345678901234567],"intercept":-0.5,"pinned":[{"name":"B0","table_uuid":"${oldB}","snapshot_id":9223372036854775807,"schema_id":0}],"mapping_pins":[]}`;
  const mapArtifact1 = (text) => text
    .replaceAll(`"table_uuid":"${oldA}"`, `"table_uuid":"${newA}"`)
    .replaceAll(`"table_uuid":"${oldB}"`, `"table_uuid":"${newB}"`);
  const mapArtifact2 = (text) => text
    .replaceAll(`"table_uuid":"${newA}"`, `"table_uuid":"${thirdA}"`)
    .replaceAll(`"table_uuid":"${newB}"`, `"table_uuid":"${thirdB}"`);
  const a0n1 = mapArtifact1(a0);
  const a1n1 = mapArtifact1(a1);
  const a2n1 = mapArtifact1(a2);
  const b0n1 = mapArtifact1(b0);
  const a0n2 = mapArtifact2(a0n1);
  const a1n2 = mapArtifact2(a1n1);
  const a2n2 = mapArtifact2(a2n1);
  const b0n2 = mapArtifact2(b0n1);
  assert.equal(fingerprintText(a0), "260451e60457807d");
  assert.equal(fingerprintText(a0n1), "ff6640056a0b8bdd");

  const createProof = (name) => `ml1:{"version":1,"op":"create","binding":{},"scope":{"session_values":{}},"extra":{"name":"${name}"}}`;
  const retrainProof = (name, modelId, fingerprint) => `ml1:{"version":1,"op":"retrain","binding":{},"scope":{"session_values":{}},"extra":{"name":"${name}","model_id":"${modelId}","model_version":3,"artifact_fingerprint":"${fingerprint}"}}`;
  const operation = (n) => n.toString(16).padStart(32, "0");
  const publishEntry = ({ sql, proof, artifact, seed, op, now }) => ({
    type: "publish_ml",
    session: "session-1",
    sql,
    proof,
    artifact: toBase64(artifact),
    operation: op,
    seed,
    now,
  });
  const createEntry = (name, artifact, seed, op, now) => publishEntry({
    sql: `CREATE ML MODEL ${name} AS SELECT 1`,
    proof: createProof(name),
    artifact,
    seed,
    op,
    now,
  });
  const retrainEntry = (name, modelId, previousFingerprint, artifact, seed, op, now) => publishEntry({
    sql: `ALTER ML MODEL ${name} RETRAIN`,
    proof: retrainProof(name, modelId, previousFingerprint),
    artifact,
    seed,
    op,
    now,
  });
  const entries = [
    createEntry("M_A", a0, modelA, operation(1), 10),
    createEntry("M_B", b0, modelB, operation(2), 11),
    retrainEntry("M_A", modelA, fingerprintText(a0), a1, retrainSeed1, operation(3), 12),
    retrainEntry("M_B", modelB, fingerprintText(b0), "{}", retrainSeed2, operation(4), 13),
    retrainEntry("M_A", modelA, fingerprintText(a1), a2, retrainSeed3, operation(5), 14),
    createEntry("M_C", "{}", modelC, operation(6), 15),
    retrainEntry("M_C", modelC, fingerprintText("{}"), "{}", retrainSeed4, operation(7), 16),
  ];
  const expectedEntries1 = [
    { ...entries[0], artifact: toBase64(a0n1) },
    { ...entries[1], artifact: toBase64(b0n1) },
    {
      ...entries[2],
      proof: retrainProof("M_A", modelA, fingerprintText(a0n1)),
      artifact: toBase64(a1n1),
    },
    {
      ...entries[3],
      proof: retrainProof("M_B", modelB, fingerprintText(b0n1)),
    },
    {
      ...entries[4],
      proof: retrainProof("M_A", modelA, fingerprintText(a1n1)),
      artifact: toBase64(a2n1),
    },
    { ...entries[5] },
    { ...entries[6] },
  ];
  const expectedEntries2 = [
    { ...entries[0], artifact: toBase64(a0n2) },
    { ...entries[1], artifact: toBase64(b0n2) },
    {
      ...entries[2],
      proof: retrainProof("M_A", modelA, fingerprintText(a0n2)),
      artifact: toBase64(a1n2),
    },
    {
      ...entries[3],
      proof: retrainProof("M_B", modelB, fingerprintText(b0n2)),
    },
    {
      ...entries[4],
      proof: retrainProof("M_A", modelA, fingerprintText(a1n2)),
      artifact: toBase64(a2n2),
    },
    { ...entries[5] },
    { ...entries[6] },
  ];
  const backupOf = (list) => ({
    schema: 1,
    ns: namespace,
    rows: list.map((entry, index) => ({ version: index + 1, entry: JSON.stringify(entry) })),
  });
  const backup = backupOf(entries);
  const immutable = structuredClone(backup);
  const mapped = applyPhysicalMapping(backup, mapping1);
  assert.deepEqual(backup, immutable);
  assert.equal(mapped.rows.length, expectedEntries1.length);
  for (let i = 0; i < expectedEntries1.length; i++) {
    assert.equal(mapped.rows[i].entry, JSON.stringify(expectedEntries1[i]));
  }
  assert.ok(mapped.rows[3].entry.includes('"artifact":"e30="'));
  const mappedSnapshot = structuredClone(mapped);
  const remapped = applyPhysicalMapping(mapped, mapping2);
  assert.deepEqual(mapped, mappedSnapshot);
  for (let i = 0; i < expectedEntries2.length; i++) {
    assert.equal(remapped.rows[i].entry, JSON.stringify(expectedEntries2[i]));
  }
  assert.ok(remapped.rows[3].entry.includes('"artifact":"e30="'));
  assert.ok(remapped.rows[6].entry.includes('"artifact":"e30="'));
  assert.ok(expectedEntries2[2].proof.includes(fingerprintText(a0n2)));
  assert.ok(expectedEntries2[3].proof.includes(fingerprintText(b0n2)));
  assert.ok(expectedEntries2[4].proof.includes(fingerprintText(a1n2)));
  assert.equal(entries[3].seed, retrainSeed2);

  // Fingerprint mismatch, unknown model, stale reference, cross-model reference and
  // malformed proof/artifact fields are rejected without mutating the input backup.
  const wrongFingerprint = structuredClone(entries);
  wrongFingerprint[2] = {
    ...wrongFingerprint[2],
    proof: retrainProof("M_A", modelA, "0".repeat(16)),
  };
  const wrongBackup = backupOf(wrongFingerprint);
  const wrongSnapshot = structuredClone(wrongBackup);
  assert.throws(
    () => applyPhysicalMapping(wrongBackup, mapping1),
    /ML artifact fingerprint mismatch/,
  );
  assert.deepEqual(wrongBackup, wrongSnapshot);
  const crossModel = structuredClone(entries);
  crossModel[2] = {
    ...crossModel[2],
    proof: retrainProof("M_A", modelB, fingerprintText(a0)),
  };
  assert.throws(() => applyPhysicalMapping(backupOf(crossModel), mapping1), /ML artifact fingerprint mismatch/);
  const unknownModelEntry = structuredClone(entries);
  unknownModelEntry[2] = {
    ...unknownModelEntry[2],
    proof: retrainProof("M_A", unknownModel, fingerprintText(a0)),
  };
  assert.throws(
    () => applyPhysicalMapping(backupOf(unknownModelEntry), mapping1),
    /ML artifact fingerprint mismatch/,
  );
  assert.throws(
    () => applyPhysicalMapping(backupOf([entries[2]]), mapping1),
    /ML artifact fingerprint mismatch/,
  );
  const staleReference = structuredClone(entries);
  staleReference[4] = {
    ...staleReference[4],
    proof: retrainProof("M_A", modelA, fingerprintText(a0)),
  };
  assert.throws(
    () => applyPhysicalMapping(backupOf(staleReference), mapping1),
    /ML artifact fingerprint mismatch/,
  );
  const tamperedArtifact = structuredClone(entries);
  tamperedArtifact[0] = { ...tamperedArtifact[0], artifact: toBase64(a1) };
  assert.throws(
    () => applyPhysicalMapping(backupOf(tamperedArtifact), mapping1),
    /ML artifact fingerprint mismatch/,
  );
  const missingExtra = {
    ...entries[2],
    proof: 'ml1:{"version":1,"op":"retrain","binding":{},"scope":{"session_values":{}}}',
  };
  assert.throws(
    () => applyPhysicalMapping(backupOf([entries[0], missingExtra]), mapping1),
    /invalid publish_ml\.proof\.extra/,
  );
  const badModelId = {
    ...entries[2],
    proof: retrainProof("M_A", "A".repeat(32), fingerprintText(a0)),
  };
  assert.throws(
    () => applyPhysicalMapping(backupOf([entries[0], badModelId]), mapping1),
    /invalid publish_ml\.proof\.extra\.model_id/,
  );
  const badFingerprintPattern = {
    ...entries[2],
    proof: retrainProof("M_A", modelA, "ABC"),
  };
  assert.throws(
    () => applyPhysicalMapping(backupOf([entries[0], badFingerprintPattern]), mapping1),
    /invalid publish_ml\.proof\.extra\.artifact_fingerprint/,
  );
  const nonStringFingerprint = {
    ...entries[2],
    proof: `ml1:{"version":1,"op":"retrain","binding":{},"scope":{"session_values":{}},"extra":{"model_id":"${modelA}","artifact_fingerprint":123}}`,
  };
  assert.throws(
    () => applyPhysicalMapping(backupOf([entries[0], nonStringFingerprint]), mapping1),
    /invalid publish_ml\.proof\.extra\.artifact_fingerprint/,
  );
  const unsupportedOp = {
    ...entries[2],
    proof: 'ml1:{"version":1,"op":"infer","binding":{},"scope":{"session_values":{}},"extra":{}}',
  };
  assert.throws(
    () => applyPhysicalMapping(backupOf([entries[0], unsupportedOp]), mapping1),
    /unsupported ML proof op/,
  );
  const missingOp = {
    ...entries[2],
    proof: 'ml1:{"version":1,"binding":{},"scope":{"session_values":{}},"extra":{}}',
  };
  assert.throws(
    () => applyPhysicalMapping(backupOf([entries[0], missingOp]), mapping1),
    /unsupported ML proof op/,
  );
  const missingSeed = { ...entries[0] };
  delete missingSeed.seed;
  assert.throws(
    () => applyPhysicalMapping(backupOf([missingSeed]), mapping1),
    /invalid publish_ml\.seed/,
  );
  const invalidSeed = { ...entries[0], seed: "not-a-model-id" };
  assert.throws(
    () => applyPhysicalMapping(backupOf([invalidSeed]), mapping1),
    /invalid publish_ml\.seed/,
  );
  const invalidArtifact = { ...entries[0], artifact: "not base64!" };
  assert.throws(
    () => applyPhysicalMapping(backupOf([invalidArtifact]), mapping1),
    /invalid publish_ml\.artifact/,
  );
  console.log("OK ML artifact fingerprint tracking, retrains, re-transfer and rejection");
}

// All specified counts: two round trips (source -> dest1 -> dest2) with split parts.
{
  const counts = [2999, 3000, 3001, 20000];
  const confirmation = stopConfirmation();
  for (const n of counts) {
    const oldUuid = "11111111-1111-4111-8111-111111111111";
    const newUuid1 = "22222222-2222-4222-8222-222222222222";
    const newUuid2 = "33333333-3333-4333-8333-333333333333";
    const physical1 = {
      bucket: "target-one",
      tables: { "d/tables/t": "s3://target-one/data/t/metadata/00001.metadata.json" },
      uuids: { [oldUuid]: newUuid1 },
    };
    const physical2 = {
      bucket: "target-two",
      tables: { "d/tables/t": "s3://target-two/data/t/metadata/00002.metadata.json" },
      uuids: { [newUuid1]: newUuid2 },
    };
    const source = makeLargeSource(n, oldUuid);
    const sourceSnapshot = coreBackup(JSON.parse(JSON.stringify(
      exportAccount(source.storage, namespace, confirmedOptions({ physical: physical1 })),
    )));
    assert.equal(sourceSnapshot.schema, 2);
    assert.equal(sourceSnapshot.rows.length, n);
    assert.equal(sourceSnapshot.ai_ledger.length, 2);

    const transfer1 = exportAccountParts(source.storage, namespace, {
      confirmation, physical: physical1, rowsPerPart: 1000,
    });
    assert.ok(transfer1.parts.every((part) => part.rows.length <= 1000));
    assert.equal(
      transfer1.manifest.parts.filter((part) => part.kind === "authz_log").length,
      Math.ceil(n / 1000),
    );
    assert.deepEqual(transfer1.manifest.physical, physical1);
    assert.deepEqual(transfer1.manifest.locations, { "source-lake": "target-one" });
    assert.deepEqual(
      coreBackup(JSON.parse(JSON.stringify(
        exportAccount(source.storage, namespace, confirmedOptions({ physical: physical1 })),
      ))),
      sourceSnapshot,
    );

    const dest1 = createAccountDb({ ai: true });
    importAccountParts(dest1.storage, namespace, transfer1.manifest, transfer1.parts);
    const expected1 = JSON.parse(JSON.stringify(applyPhysicalMapping(sourceSnapshot, physical1)));
    const actual1 = JSON.parse(JSON.stringify(storedCore(dest1.db)));
    assert.deepEqual(actual1, expected1);
    assert.equal(actual1.rows.length, n);
    assert.equal(actual1.rows[0].entry, sourceSnapshot.rows[0].entry);
    assert.equal(actual1.rows[2].entry, sourceSnapshot.rows[2].entry);
    assert.equal(JSON.parse(actual1.rows[3].entry).table_uuid, newUuid1);
    assert.deepEqual(JSON.parse(actual1.rows[4].entry).roots, ["s3://target-one/data/t"]);
    assert.equal(JSON.stringify(actual1.rows).includes(oldUuid), false);
    assert.equal(count(dest1.db, "authz_log"), n);
    const sink1 = dest1.db.prepare("SELECT namespace, cutoff FROM audit_sink WHERE id=1").get();
    assert.equal(sink1.namespace, namespace);
    assert.equal(sink1.cutoff, 0);
    assert.equal(count(dest1.db, "audit_outbox"), 0);
    assert.equal(count(dest1.db, "audit_inflight"), 0);
    assert.deepEqual(actual1.ai_ledger, sourceSnapshot.ai_ledger);
    assert.deepEqual(actual1.ai_ledger_day, sourceSnapshot.ai_ledger_day);

    const transfer2 = exportAccountParts(dest1.storage, namespace, {
      confirmation, physical: physical2, rowsPerPart: 1000,
    });
    assert.deepEqual(transfer2.manifest.physical, physical2);
    const dest2 = createAccountDb({ ai: true });
    importAccountParts(dest2.storage, namespace, transfer2.manifest, transfer2.parts);
    const expected2 = JSON.parse(JSON.stringify(applyPhysicalMapping(expected1, physical2)));
    const actual2 = JSON.parse(JSON.stringify(storedCore(dest2.db)));
    assert.deepEqual(actual2, expected2);
    assert.equal(actual2.rows.length, n);
    assert.equal(actual2.rows[1].entry, sourceSnapshot.rows[1].entry);
    assert.equal(actual2.rows[2].entry, sourceSnapshot.rows[2].entry);
    assert.equal(JSON.parse(actual2.rows[3].entry).table_uuid, newUuid2);
    assert.deepEqual(JSON.parse(actual2.rows[4].entry).roots, ["s3://target-two/data/t"]);
    assert.equal(JSON.stringify(actual2.rows).includes(newUuid1), false);
    assert.ok(JSON.stringify(actual2.rows).includes(newUuid2));
    assert.deepEqual(JSON.parse(JSON.stringify(storedCore(source.db))), sourceSnapshot);
    source.db.close();
    dest1.db.close();
    dest2.db.close();
    console.log(`OK split round trip x2: ${n} rows`);
  }
}

// File transfer container, Python stage mapping, atomic directory rules and tamper checks.
{
  const tempRoot = mkdtempSync(join(tmpdir(), "shirokuma-transfer-"));
  try {
    const oldUuid = "11111111-1111-4111-8111-111111111111";
    const newUuid = "22222222-2222-4222-8222-222222222222";
    const physical = {
      bucket: "target-one",
      tables: { "d/tables/t": "s3://target-one/data/t/metadata/00001.metadata.json" },
      uuids: { [oldUuid]: newUuid },
    };
    const source = makeLargeSource(3001, oldUuid);
    const stage = join(tempRoot, "stage");
    mkdirSync(join(stage, "parts"), { recursive: true });
    const partPath = "parts/000000.json";
    const partDoc = {
      format: 1,
      bucket: physical.bucket,
      part: 0,
      items: [{
        key: "data/t/metadata/00001.metadata.json",
        object_sha256: "a".repeat(64),
        size: 0,
        offset: 0,
        length: 0,
        sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
      }],
    };
    const partRaw = JSON.stringify(partDoc);
    writeFileSync(join(stage, partPath), partRaw);
    const pythonStageIndex = {
      bucket: physical.bucket,
      tables: physical.tables,
      uuids: physical.uuids,
      objects: { "data/t/metadata/00001.metadata.json": "a".repeat(64) },
      parts: [{
        path: partPath,
        sha256: "b".repeat(64),
        size: partRaw.length,
        items: 1,
        bytes: 0,
      }],
    };
    writeFileSync(join(stage, "index.json"), JSON.stringify(pythonStageIndex));
    const mapping = readStagePhysicalMapping(stage);
    assert.deepEqual(mapping, physical);
    assert.deepEqual(readStagePhysicalMapping(join(stage, "index.json")), physical);
    const output = join(tempRoot, "account");
    const manifest = writeAccountTransfer(source.storage, namespace, output, {
      confirmation: stopConfirmation(), physical: stage, rowsPerPart: 1000,
    });
    assert.equal(manifest.version, 2);
    assert.deepEqual(manifest.physical, physical);
    assert.deepEqual(manifest.locations, { "source-lake": "target-one" });
    const persisted = JSON.parse(readFileSync(join(output, "manifest.json"), "utf8"));
    assert.deepEqual(persisted.physical, physical);
    assert.deepEqual(persisted.locations, { "source-lake": "target-one" });
    assert.deepEqual(persisted.physical.tables, pythonStageIndex.tables);
    const entries = readdirSync(output);
    assert.equal(entries.length, manifest.parts.length + 1);
    assert.ok(entries.includes("manifest.json"));
    const read = readAccountTransfer(output, { physical: stage });
    assert.equal(read.backup.rows.length, 3001);
    assert.equal(read.manifest.ns, namespace);
    assert.deepEqual(read.manifest.locations, { "source-lake": "target-one" });
    assert.deepEqual(read.manifest.physical, mapping);
    const cli = spawnSync(
      process.execPath,
      [fileURLToPath(new URL("./transfer-account.mjs", import.meta.url)), "verify", output],
      { encoding: "utf8", env: { ...process.env, ACCOUNT_MAINTENANCE_FROZEN: "1" } },
    );
    assert.equal(cli.status, 0, cli.stderr);
    const summary = JSON.parse(cli.stdout);
    assert.equal(summary.ok, true);
    assert.equal(summary.rows, 3001);
    assert.equal(summary.parts, manifest.parts.length);
    assert.deepEqual(summary.physical, physical);

    const dest = createAccountDb({ ai: true });
    const imported = importAccountTransfer(dest.storage, namespace, output, { physical: stage });
    assert.deepEqual(imported, read.manifest);
    const expected = JSON.parse(JSON.stringify(applyPhysicalMapping(read.backup, mapping)));
    assert.deepEqual(JSON.parse(JSON.stringify(storedCore(dest.db))), expected);
    assert.equal(count(dest.db, "authz_log"), 3001);
    assert.deepEqual(
      JSON.parse(storedCore(dest.db).rows[4].entry).roots,
      ["s3://target-one/data/t"],
    );
    const drifted = createAccountDb({ ai: true });
    assert.throws(
      () => importAccountTransfer(drifted.storage, namespace, output, {
        physical: {
          bucket: "other-bucket",
          tables: { "d/tables/t": "s3://other-bucket/data/t/metadata/00001.metadata.json" },
          uuids: mapping.uuids,
        },
      }),
      /physical mapping mismatch/,
    );
    assert.throws(
      () => importAccountTransfer(drifted.storage, namespace, output, {
        physical: { ...mapping, uuids: { [oldUuid]: "44444444-4444-4444-8444-444444444444" } },
      }),
      /physical mapping mismatch/,
    );
    assert.equal(count(drifted.db, "authz_log"), 0);
    drifted.db.close();

    const manifestText = readFileSync(join(output, "manifest.json"), "utf8");
    const tamperedManifest = JSON.parse(manifestText);
    tamperedManifest.locations = { "other-source": "target-one" };
    writeFileSync(join(output, "manifest.json"), JSON.stringify(tamperedManifest));
    const locationDest = createAccountDb({ ai: true });
    assert.throws(
      () => importAccountTransfer(locationDest.storage, namespace, output),
      /physical location mapping mismatch/,
    );
    assert.equal(count(locationDest.db, "authz_log"), 0);
    locationDest.db.close();
    writeFileSync(join(output, "manifest.json"), manifestText);

    assert.throws(
      () => writeAccountTransfer(source.storage, namespace, output, {
        confirmation: stopConfirmation(), physical: mapping, rowsPerPart: 1000,
      }),
      /already exists/,
    );
    const never = join(tempRoot, "never");
    assert.throws(
      () => writeAccountTransfer(source.storage, namespace, never, {
        confirmation: stopConfirmation({ gcFrozen: false }), physical: mapping, rowsPerPart: 1000,
      }),
      /GC maintenance/,
    );
    assert.equal(existsSync(never), false);

    const partFile = manifest.parts[0].file;
    const original = readFileSync(join(output, partFile), "utf8");
    writeFileSync(join(output, partFile), original.replace('"rows":[', '"rows":[ '));
    assert.throws(() => readAccountTransfer(output), /checksum mismatch/);
    writeFileSync(join(output, partFile), original);
    writeFileSync(join(output, "extra.txt"), "unexpected");
    assert.throws(() => readAccountTransfer(output), /directory mismatch/);
    rmSync(join(output, "extra.txt"));
    assert.equal(readAccountTransfer(output).backup.rows.length, 3001);

    const partial = join(tempRoot, "partial");
    mkdirSync(partial);
    writeFileSync(join(partial, partFile), original);
    assert.throws(() => readAccountTransfer(partial), /missing transfer manifest/);
    dest.db.close();
    source.db.close();
  } finally {
    rmSync(tempRoot, { recursive: true, force: true });
  }
  console.log("OK split file transfer and atomic manifest");
}

// Mid-part failure rolls the destination back completely, then retry succeeds.
{
  const oldUuid = "11111111-1111-4111-8111-111111111111";
  const newUuid = "22222222-2222-4222-8222-222222222222";
  const physical = {
    bucket: "target-one",
    tables: { "d/tables/t": "s3://target-one/data/t/metadata/00001.metadata.json" },
    uuids: { [oldUuid]: newUuid },
  };
  const source = makeLargeSource(3001, oldUuid);
  const sourceSnapshot = coreBackup(JSON.parse(JSON.stringify(
    exportAccount(source.storage, namespace, confirmedOptions({ physical })),
  )));
  const transfer = exportAccountParts(source.storage, namespace, {
    confirmation: stopConfirmation(), physical, rowsPerPart: 1000,
  });
  const dest = createAccountDb({ ai: true });
  dest.db.exec(
    "CREATE TRIGGER stop_mid BEFORE INSERT ON authz_log WHEN NEW.version = 2500 " +
    "BEGIN SELECT RAISE(ABORT,'stop mid'); END",
  );
  assert.throws(
    () => importAccountParts(dest.storage, namespace, transfer.manifest, transfer.parts),
    /stop mid/,
  );
  for (const table of ["authz_log", "audit_sink", "ai_ledger", "ai_ledger_day"]) {
    assert.equal(count(dest.db, table), 0);
  }
  assert.equal(
    dest.db.prepare("SELECT 1 FROM sqlite_master WHERE name='account_restores'").all().length,
    0,
  );
  dest.db.exec("DROP TRIGGER stop_mid");
  importAccountParts(dest.storage, namespace, transfer.manifest, transfer.parts);
  const expected = JSON.parse(JSON.stringify(applyPhysicalMapping(sourceSnapshot, physical)));
  assert.deepEqual(JSON.parse(JSON.stringify(storedCore(dest.db))), expected);
  assert.deepEqual(JSON.parse(JSON.stringify(storedCore(source.db))), sourceSnapshot);

  const invalid = createAccountDb({ ai: true });
  const tamperedParts = structuredClone(transfer.parts);
  tamperedParts[1].rows[0].entry = JSON.stringify({ type: "tampered" });
  assert.throws(
    () => importAccountParts(invalid.storage, namespace, transfer.manifest, tamperedParts),
    /checksum mismatch/,
  );
  const wrongManifest = structuredClone(transfer.manifest);
  wrongManifest.parts[0].sha256 = "f".repeat(64);
  assert.throws(
    () => importAccountParts(invalid.storage, namespace, wrongManifest, transfer.parts),
    /checksum mismatch/,
  );
  const shortParts = structuredClone(transfer.parts);
  shortParts[0].rows.pop();
  assert.throws(
    () => importAccountParts(invalid.storage, namespace, transfer.manifest, shortParts),
    /count mismatch/,
  );
  assert.throws(
    () => importAccountParts(invalid.storage, namespace, transfer.manifest, transfer.parts.slice(0, -1)),
    /invalid transfer parts/,
  );
  assert.equal(count(invalid.db, "authz_log"), 0);
  assert.equal(count(invalid.db, "audit_sink"), 0);
  invalid.db.close();
  dest.db.close();
  source.db.close();
  console.log("OK split failure rollback and retry");
}

// Auth invalidation and operation/audit history consistency after a split restore.
{
  const oldUuid = "11111111-1111-4111-8111-111111111111";
  const newUuid = "22222222-2222-4222-8222-222222222222";
  const physical = {
    bucket: "target-one",
    tables: { "d/tables/t": "s3://target-one/data/t/metadata/00001.metadata.json" },
    uuids: { [oldUuid]: newUuid },
  };
  const source = makeLargeSource(3000, oldUuid);
  const transfer = exportAccountParts(source.storage, namespace, {
    confirmation: stopConfirmation(), physical, rowsPerPart: 1000,
  });
  const dest = createAccountDb({ ai: true });
  importAccountParts(dest.storage, namespace, transfer.manifest, transfer.parts);
  const sqlAdapter = (statement, ...values) => {
    const prepared = dest.db.prepare(statement);
    if (/^\s*(SELECT|WITH|PRAGMA)\b/i.test(statement)) return prepared.all(...values);
    prepared.run(...values);
    return [];
  };
  const restoreId = "f".repeat(32);
  invalidateAfterRestore(sqlAdapter, restoreId);
  assert.equal(count(dest.db, "authz_log"), 3001);
  const appended = dest.db.prepare("SELECT entry FROM authz_log WHERE version=3001").get();
  assert.equal(JSON.parse(appended.entry).type, "invalidate_sessions");
  invalidateAfterRestore(sqlAdapter, restoreId);
  assert.equal(count(dest.db, "authz_log"), 3001);
  const exported = storedCore(dest.db);
  assert.equal(exported.rows.length, 3001);
  assert.equal(exported.rows[3000].version, 3001);
  assert.equal(JSON.parse(exported.rows[3].entry).table_uuid, newUuid);
  assert.equal(exported.rows[3].entry !== null, true);
  invalidateAfterRestore(sqlAdapter, "e".repeat(32));
  assert.equal(count(dest.db, "authz_log"), 3002);
  const appendedAgain = dest.db.prepare("SELECT entry FROM authz_log WHERE version=3002").get();
  assert.equal(JSON.parse(appendedAgain.entry).type, "invalidate_sessions");
  dest.db.close();
  source.db.close();
  console.log("OK auth invalidation and history consistency");
}

console.log("OK stopped transfer ledger regression suite");
