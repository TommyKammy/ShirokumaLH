import { DatabaseSync } from "node:sqlite";
import { expect, it } from "vitest";
import { invalidateAfterRestore, migrateAccount } from "../src/account/schema";

it("1A-09の記録を保存し、再実行でき、未知の版と正本の欠落で停止する", () => {
  const db = new DatabaseSync(":memory:");
  const sql = (s: string) => db.prepare(s).all();
  db.exec(
    "CREATE TABLE authz_log (version INTEGER PRIMARY KEY, entry TEXT NOT NULL); INSERT INTO authz_log VALUES(1,'original')",
  );
  migrateAccount(sql);
  migrateAccount(sql);
  expect(sql("SELECT * FROM authz_log")).toEqual([{ version: 1, entry: "original" }]);
  expect(sql("SELECT version FROM account_schema")).toEqual([{ version: 1 }]);
  db.exec("UPDATE account_schema SET version=2");
  expect(() => migrateAccount(sql)).toThrow("incompatible");
  expect(sql("SELECT version FROM account_schema")).toEqual([{ version: 2 }]);
  db.exec("UPDATE account_schema SET version=1; DROP TABLE authz_log");
  expect(() => migrateAccount(sql)).toThrow("incompatible");
  db.close();
});

it("空や欠番のある正本への復元を拒否し、復元ごとに失効を一度だけ記録する", () => {
  const db = new DatabaseSync(":memory:");
  const sql = (s: string, ...values: string[]) => db.prepare(s).all(...values);
  migrateAccount(sql);
  const restore = () => invalidateAfterRestore(sql, "a".repeat(32));
  expect(restore).toThrow("incomplete");
  db.exec("INSERT INTO authz_log VALUES(1,'original'),(3,'gap')");
  expect(restore).toThrow("incomplete");
  db.exec("DELETE FROM authz_log WHERE version=3");
  restore();
  restore();
  expect(sql("SELECT entry FROM authz_log ORDER BY version")).toEqual([
    { entry: "original" },
    { entry: '{"type":"invalidate_sessions"}' },
  ]);
  invalidateAfterRestore(sql, "b".repeat(32));
  expect(sql("SELECT MAX(version) v FROM authz_log")).toEqual([{ v: 3 }]);
  db.close();
});
