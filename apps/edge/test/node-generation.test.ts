import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { expect, it } from "vitest";
import { generations } from "../src/node/generation";

it("keeps a Native publication across reopen and rejects an unavailable switch", () => {
  const root = mkdtempSync(join(tmpdir(), "lh-gen-"));
  const db = new DatabaseSync(join(root, "history.sqlite"));
  try {
    const initial = generations(root);
    expect(() => initial("a", "USE GENERATION LATEST", true)).toThrow(/unavailable/);
    db.exec("BEGIN IMMEDIATE");
    expect(() => initial("a", "USE GENERATION 0", true)).toThrow(/busy/);
    db.exec("ROLLBACK");
    db.exec(`
      INSERT INTO history VALUES(0,'11111111-1111-1111-1111-111111111111','first',0)`);
    initial("a", "USE GENERATION latest;", true);
    db.exec("INSERT INTO history VALUES(1,'22222222-2222-2222-2222-222222222222','second',0)");
    initial.close();
    const restarted = generations(root);
    expect(() => restarted("a", "USE GENERATION 2", true)).toThrow();
    expect(restarted("a", "SELECT * FROM FACT", true)).toContain("PUB_FACT_1111");
    expect(restarted("b", "SELECT * FROM FACT", true)).toBeUndefined();
    expect(() => restarted("b", "USE GENERATION 0", false)).toThrow();
    restarted("b", "USE GENERATION 1", true);
    expect(restarted("b", "SELECT * FROM SUMMARY", true)).toContain("PUB_SUMMARY_2222");
    expect(() => restarted("b", "SELECT 1", false)).toThrow();
    expect(() => restarted("b", "BEGIN", true)).toThrow();
    restarted("b", "UNSET GENERATION", true);
    expect(restarted("b", "SELECT 1", true)).toBeUndefined();
    expect(db.prepare("SELECT g FROM native_pins").all()).toEqual([{g:0}]);
    restarted.close();
  } finally {
    db.close();
    rmSync(root, { recursive:true });
  }
});

it("expires abandoned pins without releasing active readers or falling through", () => {
  const root = mkdtempSync(join(tmpdir(), "lh-lease-"));
  const db = new DatabaseSync(join(root, "history.sqlite"));
  const busy = new Set<string>();
  let now = 0;
  const resolve = generations(root, () => now, busy, 1000);
  try {
    db.exec(`INSERT INTO model_set VALUES(1,'["ORDERS","BY_REGION","STOCK"]');
      INSERT INTO history VALUES(0,'11111111-1111-1111-1111-111111111111','first',0)`);
    resolve("a","USE GENERATION 0",true);
    resolve("b","USE GENERATION LATEST",true);
    busy.add("b");
    now=1001;
    resolve.sweep();
    expect(() => resolve("a","SELECT * FROM STOCK",true)).toThrow(/unavailable/);
    expect(resolve("b","SELECT * FROM STOCK",true)).toContain("PUB_STOCK_1111");
    busy.clear();
    now=1999;
    db.exec("BEGIN IMMEDIATE");
    expect(resolve("b","SELECT * FROM STOCK",true)).toContain("PUB_STOCK_1111");
    resolve.finish("b");
    db.exec("ROLLBACK");
    now=2002;
    resolve.sweep();
    expect(resolve("b","SELECT * FROM STOCK",true)).toContain("PUB_STOCK_1111");
    db.exec("BEGIN EXCLUSIVE");
    expect(() => resolve("b","SELECT * FROM STOCK",true)).toThrow(/busy/);
    db.exec("ROLLBACK");
    now=3000;
    resolve.sweep();
    expect(db.prepare("SELECT count(*) AS n FROM native_pins WHERE g=0").get()?.n).toBe(0);
    resolve("a","USE GENERATION 0",true);
    expect(resolve("a","SELECT * FROM ORDERS",true)).toContain("PUB_ORDERS_1111");
  } finally {
    resolve.close();
    db.close();
    rmSync(root,{recursive:true});
  }
});
