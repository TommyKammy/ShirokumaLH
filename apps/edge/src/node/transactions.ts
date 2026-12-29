// Local single-Edge session coordinator. SQL planning is in the Rust core.
// Buffered writes are deferred until COMMIT; use the original operation on retry.
import { createHash } from "node:crypto";
import { tableFromIPC } from "apache-arrow";
import type { DatabaseSync } from "node:sqlite";
import { CoreFailure, edgeError, uuid7, type CoreWasm } from "../core/wasm";
import type { SessionInfo } from "../core/types";

interface Batch {
  context: string;
  statements: string[];
  locks: string[];
  pending?: string;
  prepared?: string;
  aborted?: boolean;
  touched?: number;
}

// Only unsubmitted batches may expire. Keep the aborted record so a resumed
// client cannot silently continue in autocommit mode.
const idleLimit = 30 * 60 * 1000;
function expired(batch: Batch, now: number) {
  return !batch.pending && batch.touched !== undefined && now - batch.touched >= idleLimit;
}

export function transactions(db: DatabaseSync, clock = Date.now) {
  db.exec("CREATE TABLE IF NOT EXISTS point_batches (id TEXT PRIMARY KEY, payload TEXT NOT NULL)");
  db.exec("CREATE TABLE IF NOT EXISTS point_receipts (id TEXT, operation TEXT, context TEXT NOT NULL, statement TEXT NOT NULL, PRIMARY KEY(id, operation))");
  db.exec("CREATE TABLE IF NOT EXISTS direct_fences (operation TEXT PRIMARY KEY, target TEXT, digest TEXT)");
  const directBusy = new Set<string>();
  // Point increments share the durable UPDATE queue (including its preview
  // slot). A MERGE must drain the entire preceding cohort and fence the next.
  const commits = new Map<string, {done:Promise<void>, previous:Promise<void>, point:boolean}>();
  const busy = new Set<string>();
  return async function dispatch(core: CoreWasm, key: string, sql: string, session: SessionInfo,
    operation: string | undefined, run: (sql: string, id?: string) => Promise<Response>) {
    operation = operation?.toLowerCase();
    const cmd = sql.trim().replace(/;$/, "").trim().toUpperCase();
    const begin = /^(BEGIN( TRANSACTION)?|START TRANSACTION)$/.test(cmd);
    const row = db.prepare("SELECT payload FROM point_batches WHERE id=?").get(key);
    if (busy.has(key)) throw edgeError("COMMIT_CONFLICT", "Concurrent transaction request.");

    if (!row && !begin && !(cmd === "COMMIT" && operation)) {
      const c = core.call({op:"classify", sql});
      if (/^SHOW\s+OPERATIONS\s+ID\s*=/i.test(cmd)) {
        const result=await run(sql,operation);
        if (result.ok) {
          const data = await result.clone().json() as { rows?: unknown[][] };
          const proof=data.rows?.[0];
          if (data.rows?.length===1 && proof && typeof proof[0]==="string" &&
              (proof[2]==="COMMITTED" || (proof[2]==="FAILED" && proof.at(-1)==="RETRY_WITH_NEW_ID")) &&
              !directBusy.has(proof[0].toLowerCase()))
            db.prepare("DELETE FROM direct_fences WHERE operation=?").run(proof[0].toLowerCase());
        }
        return result;
      }
      if (!(c.simple_update || c.simple_delete || c.merge || c.overwrite || c.insert_select ||
            c.insert_values || c.truncate || c.copy_into || c.maintenance || c.wap_publish))
        return run(sql, operation);
      const parts = c.write_table;
      const target = parts?.length ? JSON.stringify([session.database,session.schema].slice(0,3-parts.length).concat(parts)) : "*";
      const id = (operation ?? uuid7()).toLowerCase();
      const digest = createHash("sha256").update(sql).digest("hex");
      const existing = db.prepare("SELECT * FROM direct_fences WHERE operation=?").get(id);
      if (directBusy.has(id) || (existing && (existing.digest !== digest || existing.target !== target)))
        throw edgeError("COMMIT_CONFLICT","Resolve original direct operation first.");
      for (const entry of db.prepare("SELECT id,payload FROM point_batches").all()) {
        const b: Batch = JSON.parse(String(entry.payload));
        if (b.aborted || (!busy.has(String(entry.id)) && expired(b,clock()))) continue;
        if (b.locks.some(k => target === "*" || JSON.stringify(JSON.parse(k).slice(0,3)) === target))
          throw edgeError("COMMIT_CONFLICT","A session reserved the target table.");
      }
      db.prepare("INSERT OR IGNORE INTO direct_fences VALUES (?,?,?)").run(id,target,digest);
      busy.add(key);
      directBusy.add(id);
      const release = () => db.prepare("DELETE FROM direct_fences WHERE operation=?").run(id);
      try {
        const result = await run(sql, id);
        if (result.ok) release();
        return result;
      } catch (e) {
        if (e instanceof CoreFailure && e.code !== "OPERATION_OUTCOME_UNKNOWN" && !existing) release();
        throw e;
      } finally {
        busy.delete(key);
        directBusy.delete(id);
      }
    }
    busy.add(key);
    const save = (batch: Batch) => {
      db.prepare("INSERT OR REPLACE INTO point_batches VALUES (?,?)").run(key, JSON.stringify({ ...batch, touched: clock() }));
    };
    const clear = () => db.prepare("DELETE FROM point_batches WHERE id=?").run(key);
    const context = JSON.stringify([session.user_id,session.role,session.database,session.schema,session.warehouse_id]);
    try {
      // Reuse the ledger path (including its authorization checks) on lost replies.
      if (cmd === "COMMIT" && operation) {
        const receipt = db.prepare("SELECT context, statement FROM point_receipts WHERE id=? AND operation=? COLLATE NOCASE").get(key, operation);
        if (receipt) {
          if ((row && JSON.parse(String(row.payload)).pending?.toLowerCase() !== operation) || receipt.context !== context)
            throw edgeError("COMMIT_CONFLICT", "Cannot reuse completed COMMIT in another transaction or context.");
          if (!row) return await run(String(receipt.statement), operation);
        }
      }
      if (!row && !begin) return await run(sql, operation);
      if (!row) {
        const result = await run("ROLLBACK");
        if (result.ok) save({context, statements: [], locks: []});
        return result;
      }
      const state: Batch = JSON.parse(String(row.payload));
      if (state.pending) state.pending = state.pending.toLowerCase();
      if (cmd === "ROLLBACK" && !state.pending) {
        const result = await run("ROLLBACK");
        if (result.ok) clear();
        return result;
      }
      if (expired(state, clock())) {
        state.aborted = true;
        save(state);
      }
      if (state.pending && state.context !== context)
        throw edgeError("COMMIT_CONFLICT", "Restore original session context and retry COMMIT.");
      if (state.context !== context || state.aborted)
        throw edgeError("COMMIT_CONFLICT", "Transaction aborted. Issue ROLLBACK.");
      if (cmd === "COMMIT") {
        if (state.pending && operation && operation !== state.pending)
          throw edgeError("INVALID_PARAMETER_VALUE", "Retry COMMIT with the original operation.");
        let result: Response;
        if (state.statements.length) {
          const plan = core.call({op:"session_batch", statements:state.statements});
          const single = state.statements.length === 1 ? state.statements[0]! : "";
          const point = /^UPDATE [a-z_][a-z0-9_]* SET ([a-z_][a-z0-9_]*)=\1\+[0-9]+ WHERE id=[0-9]+$/i.test(single)
            && (!state.pending || state.prepared === single);
          // Older pending operations were always MERGEs. Never change the
          // statement behind an existing ledger ID.
          const statement = state.prepared ?? (point ? single : plan.sql);
          state.prepared = statement;
          state.pending ??= operation ?? uuid7();
          save(state);
          const table = JSON.stringify([session.database,session.schema,plan.table]);
          const prior = commits.get(table);
          let release!: () => void;
          const next = new Promise<void>(resolve => { release = resolve; });
          // Only one speculative encoding slot exists. Let request N enter
          // after N-2 finishes, keeping the slot available to the next writer.
          const previous = prior?.done ?? Promise.resolve();
          const gate = point && prior?.point ? prior.previous : previous;
          const cohort = { point, previous, done: Promise.all([previous, next]).then(() => {}) };
          commits.set(table,cohort);
          try {
            await gate;
            result = await run(statement, state.pending);
            // executeStatement converts known MERGE failures to CoreFailure.
            // An unexpected transport response does not prove non-publication.
            if (!result.ok) throw edgeError("OPERATION_OUTCOME_UNKNOWN", "Retry COMMIT with the original operation.");
            // Record before clearing. A crash between these writes must
            // leave the pending batch available for the same ledger replay.
            db.prepare("INSERT OR IGNORE INTO point_receipts VALUES (?,?,?,?)")
              .run(key, state.pending, context, statement);
          } catch (error) {
            if (error instanceof CoreFailure && ["COMMIT_CONFLICT","INVALID_PARAMETER_VALUE",
              "INSUFFICIENT_PRIVILEGES","SYNTAX_ERROR","OBJECT_NOT_FOUND","FEATURE_NOT_SUPPORTED",
              "POLICY_VIOLATION","INVALID_VALUE_FOR_TYPE","NUMERIC_VALUE_OUT_OF_RANGE"].includes(error.code)) {
              delete state.pending;
              state.aborted = true;
              save(state);
            }
            throw error;
          } finally {
            release();
            void cohort.done.then(() => { if (commits.get(table) === cohort) commits.delete(table); });
          }
        } else result = await run("COMMIT");
        if (result.ok) clear();
        return result;
      }
      if (state.pending) throw edgeError("COMMIT_CONFLICT", "Resolve pending COMMIT first.");
      try {
        if (sql.length > 2048) throw edgeError("INVALID_PARAMETER_VALUE","Transaction statement too long.");
        const statements = [...state.statements, sql];
        const plan = core.call({op:"session_batch", statements});
        if (plan.read) {
          save(state);
          return await run(plan.sql);
        }
        const target = JSON.stringify([session.database,session.schema,plan.table]);
        if (db.prepare("SELECT 1 FROM direct_fences WHERE target IN (?, '*')").get(target))
          throw edgeError("COMMIT_CONFLICT","Resolve direct write before reserving keys.");
        const locks = plan.keys.map(id => JSON.stringify([session.database,session.schema,plan.table,id]));
        // No await between conflict check and reservation.
        for (const other of db.prepare("SELECT id, payload FROM point_batches WHERE id<>?").all(key)) {
          const batch: Batch = JSON.parse(String(other.payload));
          if (!batch.aborted && !busy.has(String(other.id)) && expired(batch, clock())) {
            batch.aborted = true;
            db.prepare("UPDATE point_batches SET payload=? WHERE id=?").run(JSON.stringify(batch), other.id!);
          }
          if (!batch.aborted && batch.locks.some(k => locks.includes(k)))
            throw edgeError("COMMIT_CONFLICT","Another transaction has reserved this key.");
        }
        // Reserve before the asynchronous duplicate check. Direct writers
        // outside this coordinator must not mutate this table during staging.
        save({...state, statements, locks});
        if (plan.insertCheck) {
          const check = await run(plan.insertCheck);
          if (!check.ok || tableFromIPC(new Uint8Array(await check.clone().arrayBuffer())).numRows)
            throw edgeError("COMMIT_CONFLICT", "INSERT requires a new ID.");
          return check;
        }
        const result = await run("ROLLBACK");
        if (!result.ok) save({...state, aborted:true});
        return result;
      } catch (e) {
        save({...state,aborted:true});
        throw e;
      }
    } finally {
      busy.delete(key);
    }
  };
}
