// Local single-Edge session coordinator. SQL planning is in the Rust core.
// Buffered writes are deferred until COMMIT; use the original operation on retry.
import { tableFromIPC } from "apache-arrow";
import type { DatabaseSync } from "node:sqlite";
import { CoreFailure, edgeError, uuid7, type CoreWasm } from "../core/wasm";
import type { SessionInfo } from "../core/types";

interface Batch {
  context: string;
  statements: string[];
  locks: string[];
  pending?: string;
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
  const commits = new Map<string, Promise<void>>();
  const busy = new Set<string>();
  return async function dispatch(core: CoreWasm, key: string, sql: string, session: SessionInfo,
    operation: string | undefined, run: (sql: string, id?: string) => Promise<Response>) {
    const cmd = sql.trim().replace(/;$/, "").trim().toUpperCase();
    const begin = /^(BEGIN( TRANSACTION)?|START TRANSACTION)$/.test(cmd);
    const row = db.prepare("SELECT payload FROM point_batches WHERE id=?").get(key);
    if (busy.has(key)) throw edgeError("COMMIT_CONFLICT", "Concurrent transaction request.");

    if (!row && !begin && !(cmd === "COMMIT" && operation)) return run(sql, operation);
    busy.add(key);
    const save = (batch: Batch) => {
      db.prepare("INSERT OR REPLACE INTO point_batches VALUES (?,?)").run(key, JSON.stringify({ ...batch, touched: clock() }));
    };
    const clear = () => db.prepare("DELETE FROM point_batches WHERE id=?").run(key);
    const context = JSON.stringify([session.user_id,session.role,session.database,session.schema,session.warehouse_id]);
    try {
      // Reuse the ledger path (including its authorization checks) on lost replies.
      if (cmd === "COMMIT" && operation) {
        const receipt = db.prepare("SELECT context, statement FROM point_receipts WHERE id=? AND operation=?").get(key, operation);
        if (receipt) {
          if ((row && JSON.parse(String(row.payload)).pending !== operation) || receipt.context !== context)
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
          state.pending ??= operation ?? uuid7();
          save(state);
          // Stage disjoint keys independently. Sequence final commits per physical
          // namespace so each MERGE starts after its predecessor has settled.
          const table = JSON.stringify([session.database,session.schema,plan.table]);
          const prior = commits.get(table);
          let release!: () => void;
          const next = new Promise<void>(resolve => { release = resolve; });
          commits.set(table,next);
          try {
            await prior;
            result = await run(plan.sql, state.pending);
            // executeStatement converts known MERGE failures to CoreFailure.
            // An unexpected transport response does not prove non-publication.
            if (!result.ok) throw edgeError("OPERATION_OUTCOME_UNKNOWN", "Retry COMMIT with the original operation.");
            // Record before clearing. A crash between these writes must
            // leave the pending batch available for the same ledger replay.
            db.prepare("INSERT OR IGNORE INTO point_receipts VALUES (?,?,?,?)")
              .run(key, state.pending, context, plan.sql);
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
            if (commits.get(table) === next) commits.delete(table);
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
