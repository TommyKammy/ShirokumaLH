// Opt-in local GD.S publication catalog shared with scripts/mart_generation.py.
import { createHash } from "node:crypto";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { edgeError, type CoreWasm } from "../core/wasm";

export function generations(root: string, clock = Date.now, busy = new Set<string>(), idleMs = 30 * 60_000) {
  const db = new DatabaseSync(join(root, "history.sqlite"));
  db.exec(`PRAGMA busy_timeout=250;
    CREATE TABLE IF NOT EXISTS history(g INTEGER PRIMARY KEY,op TEXT UNIQUE NOT NULL,
      payload TEXT NOT NULL,retired INTEGER NOT NULL DEFAULT 0);
    CREATE INDEX IF NOT EXISTS live ON history(retired,g);
    CREATE TABLE IF NOT EXISTS model_set(id INTEGER PRIMARY KEY CHECK(id=1), names TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS last_pin(session TEXT PRIMARY KEY, touched INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS native_pins(session TEXT PRIMARY KEY,g INTEGER NOT NULL);
    CREATE INDEX IF NOT EXISTS pins_g ON native_pins(g);`);
  const digest = (key:string) => createHash("sha256").update(key).digest("hex");
  const touch = db.prepare("INSERT OR REPLACE INTO last_pin VALUES(?,?)");
  db.prepare("INSERT OR IGNORE INTO last_pin SELECT session,? FROM native_pins WHERE g>=0").run(clock());
  const deferred = new Map<string,number>();
  const refresh = db.prepare("UPDATE last_pin SET touched=max(touched,?) WHERE session=?");
  function finish(key:string) {
    const id = digest(key);
    const now = clock();
    try {
      refresh.run(now,id);
      deferred.delete(id);
    } catch (error) {
      deferred.set(id,now);
      if ((error as {errcode?:number}).errcode !== 5) console.error("Pin refresh deferred",error);
    }
  }
  function sweep() {
    for (const [id, time] of deferred) {
      refresh.run(time,id);
      deferred.delete(id);
    }
    const cutoff = clock() - idleMs;
    const active = new Set(Array.from(busy, digest));
    for (const {session} of db.prepare("SELECT session FROM last_pin WHERE touched<=?").all(cutoff)) {
      const key = String(session);
      if (active.has(key)) {
        touch.run(key,clock());
        continue;
      }
      // Negative pins fail closed until an explicit rebind or UNSET.
      db.prepare("UPDATE native_pins SET g=-1 WHERE session=? AND EXISTS(SELECT 1 FROM last_pin WHERE session=? AND touched<=?)").run(key,key,cutoff);
      db.prepare("DELETE FROM last_pin WHERE session=? AND touched<=?").run(key,cutoff);
    }
  }
  const timer = setInterval(() => {
    try { sweep(); } catch (error) {
      if ((error as {errcode?:number}).errcode !== 5) console.error("Generation expiry failed",error);
    }
  }, Math.min(60000,idleMs)).unref();
  function resolve(key: string, sql: string, regular: boolean, core?: CoreWasm): Response | string | undefined {
    const id = digest(key);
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
          touch.run(id,clock());
        } else {
          db.prepare("DELETE FROM native_pins WHERE session=?").run(id);
          db.prepare("DELETE FROM last_pin WHERE session=?").run(id);
        }
        db.exec("COMMIT");
        deferred.delete(id);
        return Response.json({columns:[{name:"GENERATION", type:"text"}], rows:[[value]]});
      } catch (error) {
        try { db.exec("ROLLBACK"); } catch { /* BEGIN failed or already rolled back */ }
        if ((error as {errcode?:number}).errcode === 5)
          throw edgeError("COMMIT_CONFLICT", "Publication busy. Retry the generation command.");
        throw error;
      }
    }
    try {
      const pin = db.prepare("SELECT CAST(g AS TEXT) AS g FROM native_pins WHERE session=?").get(id);
      if (!pin) return;
      if (!regular) throw edgeError("FEATURE_NOT_SUPPORTED", "Use a regular session outside a transaction.");
      if (!/^SELECT\b/i.test(cmd) || cmd.includes(";")) {
        throw edgeError("FEATURE_NOT_SUPPORTED", "UNSET GENERATION before non-SELECT statements.");
      }
      const row = db.prepare("SELECT op FROM history WHERE retired=0 AND g=?").get(pin.g!);
      const suffix = String(row?.op).replaceAll("-", "").toUpperCase();
      if (!/^[0-9A-F]{32}$/.test(suffix)) throw edgeError("COMMIT_CONFLICT", "Pinned generation unavailable.");
      const config = db.prepare("SELECT names FROM model_set WHERE id=1").get();
      const models:unknown = config ? JSON.parse(String(config.names)) : ["FACT","SUMMARY"];
      if (!Array.isArray(models) || !models.length || models.length>64 ||
          !models.every(x=>typeof x==="string" && /^[A-Z_][A-Z0-9_]{0,62}$/.test(x)) || new Set(models).size!==models.length)
        throw edgeError("COMMIT_CONFLICT","Invalid publication models.");
      if (!core) throw edgeError("INTERNAL_ERROR","Missing SQL parser.");
      const used = new Set(core.call({op:"publication_relations",sql:cmd}).names);
      const bindings = models.filter(name=>used.has(name)).map(name => `${name} AS (SELECT * FROM GD.S.PUB_${name}_${suffix})`);
      if (!bindings.length) return cmd;
      return `WITH ${bindings.join(", ")} ${cmd}`;
    } catch (error) {
      if ((error as {errcode?:number}).errcode === 5)
        throw edgeError("COMMIT_CONFLICT","Publication busy. Retry the query.");
      throw error;
    }
  };
  return Object.assign(resolve,{sweep,finish,close(){clearInterval(timer);db.close();}});
}
