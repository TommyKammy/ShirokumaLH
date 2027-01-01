// Opt-in local GD.S publication catalog shared with scripts/mart_generation.py.
import { createHash } from "node:crypto";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { edgeError } from "../core/wasm";

export function generations(root: string) {
  const db = new DatabaseSync(join(root, "history.sqlite"));
  db.exec(`PRAGMA busy_timeout=250;
    CREATE TABLE IF NOT EXISTS history(g INTEGER PRIMARY KEY,op TEXT UNIQUE NOT NULL,
      payload TEXT NOT NULL,retired INTEGER NOT NULL DEFAULT 0);
    CREATE INDEX IF NOT EXISTS live ON history(retired,g);
    CREATE TABLE IF NOT EXISTS native_pins(session TEXT PRIMARY KEY,g INTEGER NOT NULL);
    CREATE INDEX IF NOT EXISTS pins_g ON native_pins(g);`);
  return function resolve(key: string, sql: string, regular: boolean): Response | string | undefined {
    const id = createHash("sha256").update(key).digest("hex");
    const cmd = sql.trim().replace(/;$/, "").trim();
    const use = /^USE\s+GENERATION\s+(LATEST|[0-9]{1,18})$/i.exec(cmd);
    const unset = /^UNSET\s+GENERATION$/i.test(cmd);
    if (use || unset) {
      if (!regular) throw edgeError("FEATURE_NOT_SUPPORTED", "Use a regular session outside a transaction.");
      try {
        db.exec("BEGIN IMMEDIATE");
        let value = "";
        if (use) {
          const row = use[1]!.toUpperCase() === "LATEST"
            ? db.prepare("SELECT CAST(g AS TEXT) AS g FROM history WHERE retired=0 ORDER BY g DESC LIMIT 1").get()
            : db.prepare("SELECT CAST(g AS TEXT) AS g FROM history WHERE retired=0 AND g=?").get(BigInt(use[1]!));
          if (!row) throw edgeError("COMMIT_CONFLICT", "Generation unavailable.");
          value = String(row.g);
          db.prepare("INSERT OR REPLACE INTO native_pins VALUES(?,?)").run(id, value);
        } else db.prepare("DELETE FROM native_pins WHERE session=?").run(id);
        db.exec("COMMIT");
        return Response.json({columns:[{name:"GENERATION", type:"text"}], rows:[[value]]});
      } catch (error) {
        try { db.exec("ROLLBACK"); } catch { /* BEGIN failed or already rolled back */ }
        if ((error as {errcode?:number}).errcode === 5)
          throw edgeError("COMMIT_CONFLICT", "Publication busy. Retry the generation command.");
        throw error;
      }
    }
    const pin = db.prepare("SELECT CAST(g AS TEXT) AS g FROM native_pins WHERE session=?").get(id);
    if (!pin) return;
    if (!regular) throw edgeError("FEATURE_NOT_SUPPORTED", "Use a regular session outside a transaction.");
    if (!/^SELECT\b/i.test(cmd) || cmd.includes(";")) {
      throw edgeError("FEATURE_NOT_SUPPORTED", "UNSET GENERATION before non-SELECT statements.");
    }
    const row = db.prepare("SELECT op FROM history WHERE retired=0 AND g=?").get(pin.g!);
    const suffix = String(row?.op).replaceAll("-", "").toUpperCase();
    if (!/^[0-9A-F]{32}$/.test(suffix)) throw edgeError("COMMIT_CONFLICT", "Pinned generation unavailable.");
    return `WITH FACT AS (SELECT * FROM GD.S.PUB_FACT_${suffix}), SUMMARY AS (SELECT * FROM GD.S.PUB_SUMMARY_${suffix}) ${cmd}`;
  };
}
