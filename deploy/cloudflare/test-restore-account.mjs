import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { AiLedger } from "../../apps/edge/src/ai/ledger.ts";
import { exportAccount, importAccount } from "./restore-account.mjs";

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
    assert.throws(() => exportAccount(storage, namespace), /audit pending/);
    db.exec(`DELETE FROM ${table}`);
  }
  db.exec("CREATE TRIGGER fail BEFORE INSERT ON audit_sink BEGIN SELECT RAISE(ABORT,'stop'); END");
  assert.throws(() => restore(), /stop/);
  assert.equal(count(db, "authz_log"), 0);
  db.exec("DROP TRIGGER fail");
  restore();
  assert.throws(() => restore(), /destination not empty/);
  const exported = exportAccount(storage, namespace);
  assert.deepEqual(Object.keys(exported), ["schema", "ns", "rows"]);
  assert.deepEqual(JSON.parse(JSON.stringify(exported)), backup);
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

const aiBackup = JSON.parse(JSON.stringify(exportAccount(source.storage, namespace)));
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
assert.deepEqual(JSON.parse(JSON.stringify(exportAccount(destination.storage, namespace))), aiBackup);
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
  const emptyBackup = JSON.parse(JSON.stringify(exportAccount(emptySource.storage, namespace)));
  assert.equal(emptyBackup.schema, 2);
  assert.deepEqual(emptyBackup.ai_ledger, []);
  assert.deepEqual(emptyBackup.ai_ledger_day, []);
  const emptyDestination = createAccountDb({ ai: true });
  importAccount(emptyDestination.storage, namespace, emptyBackup);
  assert.deepEqual(
    JSON.parse(JSON.stringify(exportAccount(emptyDestination.storage, namespace))),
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
  assert.deepEqual(JSON.parse(JSON.stringify(exportAccount(rollback.storage, namespace))), aiBackup);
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
  assert.equal(JSON.parse(JSON.stringify(exportAccount(emptyAiTarget.storage, namespace))).schema, 2);
  emptyAiTarget.db.close();
}

console.log("OK Account DO SQL transfer, AI ledger restore, rollback and no overwrite");
