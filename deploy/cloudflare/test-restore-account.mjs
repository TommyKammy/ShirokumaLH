import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { exportAccount, importAccount } from "./restore-account.mjs";

const namespace = "audit_" + "a".repeat(32);
const db = new DatabaseSync(":memory:");
const storage = {
  sql: { exec: (s, ...args) => ({ toArray: () => db.prepare(s).all(...args) }) },
  transactionSync(fn) {
    db.exec("BEGIN");
    try {
      fn();
      db.exec("COMMIT");
    } catch (err) {
      db.exec("ROLLBACK");
      throw err;
    }
  },
};
db.exec(`
  CREATE TABLE account_schema(id INTEGER PRIMARY KEY, version INTEGER);
  INSERT INTO account_schema VALUES(1,1);
  CREATE TABLE authz_log(version INTEGER PRIMARY KEY, entry TEXT);
  CREATE TABLE audit_sink(id INTEGER PRIMARY KEY, namespace TEXT, cutoff INTEGER);
  CREATE TABLE audit_inflight(event_id TEXT);
  CREATE TABLE audit_outbox(seq INTEGER);
`);
const backup = { schema: 1, ns: namespace, rows: [1, 2].map(version => ({
  version, entry: JSON.stringify({ type: "invalidate_sessions" }),
})) };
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
assert.equal(db.prepare("SELECT COUNT(*) AS n FROM authz_log").get().n, 0);
db.exec("DROP TRIGGER fail");
restore();
assert.throws(() => restore(), /destination not empty/);
assert.deepEqual(JSON.parse(JSON.stringify(exportAccount(storage, namespace))), backup);
db.close();
console.log("OK Account DO SQL transfer, rollback and no overwrite");
