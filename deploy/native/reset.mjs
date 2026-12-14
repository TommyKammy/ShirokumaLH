// Runs inside an isolated helper with only the restored edge volume mounted.
import { DatabaseSync } from "node:sqlite";
import { readFileSync, statSync } from "node:fs";
function database(name) {
  const path = "/state/" + name + ".sqlite";
  if (!statSync(path).size) throw Error("empty " + name);
  const db = new DatabaseSync(path);
  if (db.prepare("PRAGMA integrity_check").get().integrity_check !== "ok") throw Error("corrupt " + name);
  return db;
}
const log = database("account");
const auth = database("auth");
const results = database("query-results");
const { n, first, last } = log
  .prepare("SELECT count(*) n, min(version) first, max(version) last FROM authz_log")
  .get();
if (!n || first !== 1 || n !== last) throw Error("incomplete account log");
// A cold backup taken immediately before upgrading 1A-09 has no version marker yet.
if (
  log.prepare("SELECT name FROM sqlite_master WHERE name='account_schema'").get() &&
  log.prepare("SELECT version FROM account_schema").get()?.version !== 1
)
  throw Error("unknown account schema");
// Append one deterministic event. Preserve recorded session state for in-flight operation recovery.
log
  .prepare("INSERT INTO authz_log(version,entry) VALUES(?,?)")
  .run(n + 1, JSON.stringify({ type: "invalidate_sessions" }));
log.close();
auth.exec("PRAGMA foreign_keys=ON; BEGIN;");
auth.exec(readFileSync("/clear-auth.sql", "utf8"));
auth.exec("COMMIT;");
auth.close();
results.exec("DELETE FROM pages");
results.close();
