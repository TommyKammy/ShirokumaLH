// Local single-Edge session coordinator. SQL planning is in the Rust core.
// Buffered writes are deferred until COMMIT; use the original operation on retry.
import { generations } from "./generation";
import { dynamicPlan, executeDynamic } from "./dynamic";
import { captureSource } from "./transaction-source";
import { createHash } from "node:crypto";
import { tableFromIPC } from "apache-arrow";
import type { DatabaseSync } from "node:sqlite";
import { CoreFailure, edgeError, uuid7, type CoreWasm } from "../core/wasm";
import type { AccountService } from "../account/service";
import type { StatementActor } from "../core/wasm";
import type { Capability, SessionInfo } from "../core/types";

interface Batch {
  input?: Awaited<ReturnType<AccountService["streamBoundary"]>>;
  context: string;
  statements: string[];
  locks: string[];
  pending?: string;
  releaseInterval?: string;
  prepared?: string;
  outputs?: Record<string,string>;
  confirmed?: import("../core/types").AtomicChange[];
  aborted?: boolean;
  touched?: number;
}

// Only unsubmitted batches may expire. Keep the aborted record so a resumed
// client cannot silently continue in autocommit mode.
const idleLimit = 30 * 60 * 1000;
function expired(batch: Batch, now: number) {
  return !batch.pending && batch.touched !== undefined && now - batch.touched >= idleLimit;
}

type Atomic = {account: AccountService; url: string};

function groups(core: CoreWasm, statements: string[]) {
  const result = new Map<string,string[]>();
  for (const text of statements) {
    const {table} = core.call({op:"session_batch", statements:[text]});
    const group = result.get(table) ?? [];
    group.push(text);
    result.set(table,group);
  }
  return result;
}

export function transactions(db: DatabaseSync, clock = Date.now, atomic?: Atomic, dynamic = false) {
  db.exec("CREATE TABLE IF NOT EXISTS point_batches (id TEXT PRIMARY KEY, payload TEXT NOT NULL)");
  db.exec("CREATE TABLE IF NOT EXISTS point_receipts (id TEXT, operation TEXT, context TEXT NOT NULL, statement TEXT NOT NULL, PRIMARY KEY(id, operation))");
  db.exec("CREATE TABLE IF NOT EXISTS interval_receipts (id TEXT, operation TEXT, context TEXT NOT NULL, outputs TEXT NOT NULL, PRIMARY KEY(id,operation))");
  db.exec("CREATE TABLE IF NOT EXISTS direct_fences (operation TEXT PRIMARY KEY, target TEXT, digest TEXT)");
  const directBusy = new Set<string>();
  // Point increments share the durable UPDATE queue (including its preview
  // slot). A MERGE must drain the entire preceding cohort and fence the next.
  const commits = new Map<string, {done:Promise<void>, previous:Promise<void>, point:boolean}>();
  const busy = new Set<string>();
  // Unpinned reads may overlap. Do not expire or replace a profile mid-read.
  const activeRequests = new Map<string,number>();
  db.exec("CREATE TABLE IF NOT EXISTS integer_profiles(id TEXT PRIMARY KEY, touched INTEGER)");
  if (!db.prepare("PRAGMA table_info(integer_profiles)").all().some(col=>col.name==="touched"))
    db.exec("ALTER TABLE integer_profiles ADD COLUMN touched INTEGER");
  if (!db.prepare("PRAGMA table_info(integer_profiles)").all().some(col=>col.name==="epoch"))
    db.exec("ALTER TABLE integer_profiles ADD COLUMN epoch TEXT");
  db.prepare("UPDATE integer_profiles SET touched=coalesce(touched,?),epoch=hex(randomblob(16)) WHERE epoch IS NULL").run(clock());
  const resolve = process.env.SHIROKUMA_GENERATIONS ? generations(process.env.SHIROKUMA_GENERATIONS,clock,busy) : undefined;
  return async function dispatch(core: CoreWasm, key: string, sql: string, session: SessionInfo,
    operation: string | undefined, run: (sql: string, id?: string) => Promise<Response>, allowed?: Capability[], actor?: StatementActor, readInput: (sql:string)=>Promise<Response> = run) {
    operation = operation?.toLowerCase();
    const cmd = sql.trim().replace(/;$/, "").trim().toUpperCase();
    const begin = /^(BEGIN( TRANSACTION)?|START TRANSACTION)$/.test(cmd);
    const row = db.prepare("SELECT payload FROM point_batches WHERE id=?").get(key);
    if (busy.has(key)) throw edgeError("COMMIT_CONFLICT", "Concurrent transaction request.");

    const reset = /^RESET\s+PUBLICATION\s+SESSION$/.test(cmd);
    const mode = /^ALTER\s+SESSION\s+SET\s+INTEGER_MODE\s*=\s*'(NUMBER38|LONG)'$/.exec(cmd);
    if (mode || reset) {
      if (activeRequests.has(key)) throw edgeError("COMMIT_CONFLICT","Session has active requests.");
      if (row || allowed || operation) throw edgeError("FEATURE_NOT_SUPPORTED","Use a regular session outside a transaction.");
      if (reset) resolve?.(key,"UNSET GENERATION",true);
      const value = mode?.[1] ?? "LONG";
      if (value==="NUMBER38")
        db.prepare("INSERT OR REPLACE INTO integer_profiles(id,touched,epoch) VALUES(?,?,hex(randomblob(16)))").run(key,clock());
      else db.prepare("DELETE FROM integer_profiles WHERE id=?").run(key);
      return Response.json({columns:[{name:"INTEGER_MODE",type:"text"}],rows:[[value]]});
    }
    const profile = db.prepare("SELECT touched,epoch FROM integer_profiles WHERE id=?").get(key);
    const unset = /^UNSET\s+GENERATION$/.test(cmd);
    const stale = profile && !activeRequests.has(key) && clock()-Number(profile.touched)>=30*60_000;
    if (stale && !unset && cmd!=="COMMIT" && cmd!=="ROLLBACK")
      throw edgeError("COMMIT_CONFLICT","Integer mode expired. Reapply INTEGER_MODE or RESET PUBLICATION SESSION.");
    const track = !stale && !unset;
    if (track) activeRequests.set(key,(activeRequests.get(key) ?? 0)+1);
    try {
    if (profile && !stale) {
      sql = core.call({op:"wide_integer_casts",sql}).sql;
    }
    if (resolve) {
      const resolved = resolve(key, sql, !row && !allowed && !operation, core);
      if (resolved instanceof Response) return resolved;
      if (resolved !== undefined) {
        busy.add(key);
        try { return await run(resolved, operation); }
        finally { busy.delete(key); resolve.finish(key); }
      }
    }
    const context = JSON.stringify([session.user_id,session.role,session.database,session.schema,session.warehouse_id]);
    if (!row && !allowed && !operation && cmd === "SHOW LAST STREAM COMMIT") {
      const receipt=db.prepare("SELECT outputs FROM interval_receipts WHERE id=? AND context=? ORDER BY rowid DESC LIMIT 1").get(key,context);
      const columns=["OPERATION","STREAM","START_SNAPSHOT","END_SNAPSHOT","TARGET","TARGET_SNAPSHOT"].map(name=>({name,type:"text"}));
      return Response.json({columns,rows:receipt?JSON.parse(String(receipt.outputs)):[]});
    }
    if (!row && !begin && !(cmd === "COMMIT" && operation)) {
      const plan = dynamic && dynamicPlan(sql);
      if (plan) {
        if (allowed || operation) throw edgeError("FEATURE_NOT_SUPPORTED", "Use a regular Native SQL session without an operation ID.");
        busy.add(key);
        try {
          return await executeDynamic(db,plan,run,readInput);
        } finally { busy.delete(key); }
      }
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
        return await run(sql, operation);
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

    try {
      // Reuse the ledger path (including its authorization checks) on lost replies.
      if (cmd === "COMMIT" && !operation && row)
        operation = (JSON.parse(String(row.payload)) as Batch).pending?.toLowerCase();
      if (cmd === "COMMIT" && operation) {
        const receipt = db.prepare("SELECT context, statement FROM point_receipts WHERE id=? AND operation=? COLLATE NOCASE").get(key, operation);
        if (receipt) {
          if ((row && JSON.parse(String(row.payload)).pending?.toLowerCase() !== operation) || receipt.context !== context)
            throw edgeError("COMMIT_CONFLICT", "Cannot reuse completed COMMIT in another transaction or context.");
          if (receipt.statement === "ATOMIC") {
            if (row) clear();
            return await run("COMMIT");
          }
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
      // No request can be in flight while this marker exists. A crash on
      // either side of reserve/release leaves an idempotent cleanup, never
      // an ambiguous COMMIT requiring the old Stream boundary.
      if (state.releaseInterval) {
        if (!atomic || !state.input || state.pending) throw edgeError("INTERNAL_ERROR","Invalid interval cleanup.");
        atomic.account.atomicStream(state.releaseInterval,state.input,true);
        delete state.releaseInterval;
        save(state);
      }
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
      const consume = /^CONSUME STREAM ([A-Z_][A-Z0-9_]*)$/.exec(cmd);
      if (consume) {
        if (!atomic || state.input || state.pending || state.statements.length)
          throw edgeError("FEATURE_NOT_SUPPORTED","Consume one Stream first in a Native transaction.");
        const boundary = () => atomic.account.streamBoundary(key,consume[1]!,allowed,actor);
        const input = await boundary();
        if(input.start===input.end) throw edgeError("COMMIT_CONFLICT","No new Stream interval.");
        const result=await run("SELECT * FROM "+input.name);
        if(!result.ok) return result;
        if(JSON.stringify(input)!==JSON.stringify(await boundary())){
          await result.body?.cancel();
          throw edgeError("COMMIT_CONFLICT","Stream changed during read.");
        }
        save({...state,input});
        return result;
      }
      if (cmd === "COMMIT") {
        if(state.input && (!state.statements.length || groups(core,state.statements).size<2))
          throw edgeError("FEATURE_NOT_SUPPORTED","Stream consumption requires multiple output tables.");
        if (state.pending && operation && operation !== state.pending)
          throw edgeError("INVALID_PARAMETER_VALUE", "Retry COMMIT with the original operation.");
        let result: Response;
        if (state.statements.length) {
          const targets = groups(core,state.statements);
          if (targets.size > 1) {
            if (!atomic) throw edgeError("FEATURE_NOT_SUPPORTED","Requires a shared local engine.");
            // Reserve the whole set synchronously, then wait for predecessors.
            // No nested locks: opposite table orders cannot deadlock.
            const tables = [...targets.keys()].map(name => JSON.stringify([session.database,session.schema,name]));
            const previous = Promise.all(tables.map(t => commits.get(t)?.done)).then(() => {});
            let release!: () => void;
            const next = new Promise<void>(resolve => { release=resolve; });
            const cohort = {point:false, previous, done:Promise.all([previous,next]).then(() => {})};
            for (const table of tables) commits.set(table,cohort);
            try {
            await previous;
              const id = state.pending ?? operation ?? uuid7();
              const unknown = () => edgeError("OPERATION_OUTCOME_UNKNOWN","Retry COMMIT with the original operation.");
              if (!state.confirmed) {
                const bindings = [];
                let security;
                for (const [table, statements] of targets) {
                  const plan = core.call({op:"session_batch", statements});
                  const bound = atomic.account.bindAtomic(key,plan.insertCheck && plan.keys.length ? statements[0]! : plan.sql,allowed,actor);
                  if (security && JSON.stringify(security) !== JSON.stringify(bound.security))
                    throw edgeError("FEATURE_NOT_SUPPORTED","Atomic execution contexts differ.");
                  security = bound.security;
                  const binding = bound.bindings[0] as Record<string,unknown>;
                  if (binding.policies || binding.history || binding.frozen)
                    throw edgeError("FEATURE_NOT_SUPPORTED","Atomic target needs an ordinary unrestricted table.");
                  bindings.push({...binding,name:table});
                }
                const lines = ["BEGIN",...state.statements,"COMMIT"];
                // The engine journals the complete scope. Bind the original
                // interval there as well as in the local retry digest.
                const scope={bindings,security,...(state.input?{streams:[state.input.binding]}:{})};
                const body = JSON.stringify({scope,lines});
                const digest = createHash("sha256").update(body).digest("hex");
                if (state.pending && state.prepared !== digest)
                  throw edgeError("COMMIT_CONFLICT","Restore original table bindings before retry.");
                const retry=!!state.pending;
                if(state.input){
                  const current=await atomic.account.streamBoundary(key,state.input.name,allowed,actor);
                  if(current.stream!==state.input.stream || current.start!==state.input.start)
                    throw edgeError("COMMIT_CONFLICT","Stream interval already consumed or replaced.");
                }
                if(state.input){
                  // An interval is owned by operation ID. A second session
                  // must never release an unresolved owner's reservation.
                  if (db.prepare(`SELECT 1 FROM point_batches WHERE id<>? AND
                    (json_extract(payload,'$.pending')=? COLLATE NOCASE OR
                     json_extract(payload,'$.releaseInterval')=? COLLATE NOCASE) LIMIT 1`).get(key,id,id))
                    throw edgeError("COMMIT_CONFLICT","Another session owns this operation.");
                  if(!retry) save({...state,releaseInterval:id});
                  atomic.account.atomicStream(id,state.input,false);
                }
                state.prepared = digest;
                state.pending = id;
                save(state);
                const response = await fetch(new URL("/v1/operations/atomic",atomic.url),{
                  method:"POST",headers:{"content-type":"application/json"},
                  body:JSON.stringify({operation:id,scope,lines}),
                  signal:AbortSignal.timeout(120000)
                }).catch(()=>{throw unknown()});
                const ack = await response.json().catch(()=>{throw unknown()}) as {changes?:import("../core/types").AtomicChange[];operation?:string;tables?:number;sqlstate?:string;code?:string;message?:string};
                if (!response.ok) {
                  if (!ack.code || !["FEATURE_NOT_SUPPORTED","COMMIT_CONFLICT","INVALID_PARAMETER_VALUE","OBJECT_NOT_FOUND","INVALID_VALUE_FOR_TYPE","NUMERIC_VALUE_OUT_OF_RANGE"].includes(ack.code))
                    throw unknown();
                  delete state.pending;
                  if(state.input) {
                    save({...state,aborted:true,releaseInterval:id});
                    atomic.account.atomicStream(id,state.input,true);
                  }
                  save({...state,aborted:true});
                  throw new CoreFailure({code:ack.code,sqlstate:ack.sqlstate ?? "HY000",status:response.status,message:ack.message ?? "Atomic commit rejected"});
                }
                if (ack.operation !== id || ack.tables !== targets.size || ack.changes?.length !== targets.size ||
                    new Set(ack.changes.map(c=>c.table)).size !== targets.size ||
                    !bindings.every(b=>ack.changes!.some(c=>"t_"+c.table===(b as Record<string,unknown>).table))) throw unknown();
                // A crash after publishing the pins must not require rebinding
                // the old version. Only a verified engine reply reaches here.
                if(state.input) state.outputs=Object.fromEntries(bindings.map(b=>[String((b as Record<string,unknown>).table),b.name]));
                state.confirmed = ack.changes;
                save(state);
              }
              try { atomic.account.publishAtomic(id,state.confirmed,state.input?.stream); } catch { throw unknown(); }
              if(state.input && state.outputs){
                const {name,start,end}=state.input;
                const rows=state.confirmed.map(c=>[id,name,start,end,state.outputs!["t_"+c.table],c.snapshot]);
                db.prepare("INSERT OR IGNORE INTO interval_receipts VALUES (?,?,?,?)").run(key,id,context,JSON.stringify(rows));
              }
              db.prepare("INSERT OR IGNORE INTO point_receipts VALUES (?,?,?,?)").run(key,id,context,"ATOMIC");
              clear();
              return await run("COMMIT");
            } finally {
              release();
              for (const table of tables) if (commits.get(table)===cohort) commits.delete(table);
            }
          }
          const plan = core.call({op:"session_batch", statements:state.statements});
          const single = state.statements.length === 1 ? state.statements[0]! : "";
          const point = /^UPDATE [a-z_][a-z0-9_]* SET ([a-z_][a-z0-9_]*)=\1\+[0-9]+ WHERE id=[0-9]+(?: AND [a-z_][a-z0-9_]*=[0-9]+)?$/i.test(single)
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
          // ID distance cannot predict Parquet layout after COMPACT or
          // rewrites. The engine checks selected paths before encoding.
          const gate = point && prior?.point ? prior.previous : previous;
          const cohort = { point, previous, done: Promise.all([previous, next]).then(() => {}) };
          commits.set(table,cohort);
          try {
            const queued = performance.now();
            await gate;
            const admitted = performance.now();
            result = await run(statement, state.pending);
            if (process.env.LH_TX_TIMING === "1")
              console.error("LH_TX_QUEUE", admitted-queued, admitted, performance.now());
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
        const first = core.call({op:"session_batch", statements:[sql]});
        const prior = groups(core,state.statements);
        // Bind the original DML even when capture produces no target writes.
        if (first.deferred && atomic) atomic.account.checkTransactionInput(key,sql,allowed,actor);
        const staged = first.deferred && atomic ? await captureSource(core,prior,first.table,sql,readInput) ?? [sql] : [sql];
        if (!staged.length) {
          // An empty captured relation stays empty even if its source changes.
          const result = await run("ROLLBACK");
          save({...state, aborted:!result.ok});
          return result;
        }
        const statements = [...state.statements,...staged];
        const local = first.joinTable ? statements : [...(prior.get(first.table) ?? []),...staged];
        const plan = core.call({op:"session_batch", statements:local});
        if (plan.table !== first.table || plan.read !== first.read)
          throw edgeError("FEATURE_NOT_SUPPORTED","Transaction target changed during staging.");
        if (plan.read) {
          save(state);
          return await run(plan.sql);
        }
        if (statements.length>64 || (!prior.has(plan.table) && prior.size>=16))
          throw edgeError("FEATURE_NOT_SUPPORTED","Atomic transaction exceeds statement or table limit.");
        if (prior.size && (prior.size>1 || !prior.has(plan.table))) {
          const all = new Map(prior).set(plan.table, local);
          for (const texts of all.values()) {
            const plans = texts.map(text=>core.call({op:"session_batch",statements:[text]}));
            if (plans.some(p=>p.deferred))
              throw edgeError("FEATURE_NOT_SUPPORTED","MERGE and INSERT SELECT require a single write target.");
            if (texts.length>1 && plans.some(p=>p.insertCheck))
              throw edgeError("FEATURE_NOT_SUPPORTED","Use one standalone INSERT per atomic target.");
          }
        }
        if (!prior.has(plan.table) && prior.size && !atomic)
          throw edgeError("FEATURE_NOT_SUPPORTED","Requires a shared local engine.");
        const target = JSON.stringify([session.database,session.schema,plan.table]);
        if (db.prepare("SELECT 1 FROM direct_fences WHERE target IN (?, '*')").get(target))
          throw edgeError("COMMIT_CONFLICT","Resolve direct write before reserving keys.");
        const retained = state.locks.filter(k => JSON.stringify(JSON.parse(k).slice(0,3)) !== target);
        const reservations = plan.keys.length ? plan.keys : ["*"];
        const locks = [...retained,...reservations.map(id => JSON.stringify([session.database,session.schema,plan.table,id]))];
        const reserved = new Set(locks);
        // No await between conflict check and reservation.
        for (const other of db.prepare("SELECT id, payload FROM point_batches WHERE id<>?").all(key)) {
          const batch: Batch = JSON.parse(String(other.payload));
          if (!batch.aborted && !busy.has(String(other.id)) && expired(batch, clock())) {
            batch.aborted = true;
            db.prepare("UPDATE point_batches SET payload=? WHERE id=?").run(JSON.stringify(batch), other.id!);
          }
          if (!batch.aborted && batch.locks.some(k => {
            const held = JSON.parse(k);
            return JSON.stringify(held.slice(0,3)) === target &&
              (held[3] === "*" || !plan.keys.length || reserved.has(k));
          }))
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
        if (e instanceof Response) return e;
        throw e;
      }
    } finally {
      busy.delete(key);
    }
    } finally {
      if (track) {
        const remaining = activeRequests.get(key)! - 1;
        if (remaining) activeRequests.set(key,remaining);
        else activeRequests.delete(key);
      }
      if (profile && track) {
        try {
          db.prepare("UPDATE integer_profiles SET touched=max(touched,?) WHERE id=? AND epoch=?").run(clock(),key,profile.epoch!);
        } catch (error) {
          // Never mask an already committed operation with an activity update.
          console.error("Integer profile refresh failed",error);
        }
      }
    }
  };
}
