// Bundled exclusively by scripts/contracts.sh. The session and statement types are fixed here.
import { CoreFailure, uuid7 } from "../../src/core/wasm";
import type { AccountService } from "../../src/account/service";

export interface Probe {
  operation: string;
  table: string;
  stop?: string;
}
export async function drive(account: AccountService, probe: Probe): Promise<string> {
  const changes = new Map([
    ["RID_NN_RACE","ALTER COLUMN val SET NOT NULL"],
    ["RID_COL_AGE","ADD COLUMN extra BIGINT"],
    ["RID_COL_WIDTH","ALTER COLUMN label SET DATA TYPE VARCHAR(5)"],
    ["RID_COL_REQUIRED","ALTER COLUMN val SET NOT NULL"],
    ["RID_COL_REVOKED","DROP COLUMN val"],
    ["RID_COL_REJECT","ADD COLUMN extra BIGINT"], ["RID_COL_CONTEXT","ADD COLUMN extra BIGINT"],
    ["RID_COL_ADD","ADD COLUMN extra BIGINT"], ["RID_COL_DROP","DROP COLUMN val"],
    ["RID_COL_RENAME","RENAME COLUMN val TO renamed"], ["RID_COL_NULL","ALTER COLUMN id DROP NOT NULL"],
    ["RID_COL_TYPE","ALTER COLUMN amount SET DATA TYPE NUMBER(12,2)"],
    ["RID_COL_BEFORE","ADD COLUMN extra BIGINT"], ["RID_COL_RESEND","ADD COLUMN extra BIGINT"],
    ["RID_COL_NOPROOF","ADD COLUMN extra BIGINT"],
  ]);
  const change=probe.table==="RID_COL_ADD" && probe.stop==="next" ? "ADD COLUMN more BIGINT" : changes.get(probe.table);
  if (change) {
    const session=crypto.randomUUID();
    const revoked=probe.table==="RID_COL_REVOKED";
    account.openSession(session,revoked?"COLUMN_WRITER":"ADMIN");
    await account.execute(session,revoked?"USE ROLE COLUMN_OWNER":"USE ROLE ACCOUNTADMIN");
    await account.execute(session,"USE WAREHOUSE INSERT_CONTRACT");
    const context=probe.table==="RID_COL_CONTEXT";
    if(context) await account.execute(session,"USE SCHEMA INSERT_CONTRACT_DB."+(probe.stop==="other"?"OTHER_COL":"S"));
    const physical=account["physical"];
    const original=physical.alterColumns;
    if (probe.stop === "lost") physical.alterColumns = async (wh, p) => {
      const result = await original.call(physical, wh, p);
      if (p.operation === probe.operation && typeof p.mode === "object" && "commit" in p.mode)
        throw new Error("Lost column commit response");
      return result;
    };
    if(probe.stop==="reject") physical.alterColumns=(wh,p)=> {
      if(p.operation===probe.operation && typeof p.mode==="object" && "commit" in p.mode)
        throw new CoreFailure({code:"CATALOG_VERSION_CHANGED",sqlstate:"40001",status:409,message:"Rejected"});
      return original.call(physical,wh,p);
    };
    if(probe.table==="RID_NN_RACE") physical.alterColumns=async (wh,p)=> {
      const plan=await original.call(physical,wh,p);
      if(p.operation===probe.operation && p.mode==="prepare") {
        const write=await account.execute(session,"INSERT INTO INSERT_CONTRACT_DB.S.RID_NN_RACE VALUES (2,NULL)",undefined,uuid7());
        if(write.kind!=="insert" || write.rows!=="1") throw new Error("missing concurrent insert");
      }
      return plan;
    };
    const stopped=new Error("Column checkpoint");
    try {
      const result=await account.durableColumns(session,`ALTER TABLE ${context?"":"INSERT_CONTRACT_DB.S."}${probe.table} ${change}`,
        probe.operation, stage=>{if(stage===probe.stop) throw stopped;});
      return "operation" in result ? result.operation ?? "" : "";
    } catch(e) {
      if(e===stopped) return "STOPPED";
      if(e instanceof Error && "code" in e && e.code==="OPERATION_OUTCOME_UNKNOWN") return "UNKNOWN";
      if(e instanceof CoreFailure) return e.code;
      throw e;
    } finally {
      if(probe.stop==="lost" || probe.stop==="reject" || probe.table==="RID_NN_RACE") physical.alterColumns=original;
    }
  }
  const swap = /^CTAS_SWAP_(CREATED|DATA|SELF|CHANGED|VERSION|OWNER|POLICY|REPLY)$/.test(probe.table);
  const conditional = /^CTAS_IF_(CREATED|DATA|RACE|REPLY)$/.test(probe.table);
  if (conditional || swap || ["CTAS_MISSING", "CTAS_CREATED", "CTAS_DATA", "CTAS_REPLY", "CTAS_ZERO", "CTAS_REVOKED"].includes(probe.table)) {
    const session = crypto.randomUUID();
    account.openSession(session, "CTAS_USER");
    await account.execute(session, "USE ROLE CTAS_OWNER");
    await account.execute(session, "USE WAREHOUSE INSERT_CONTRACT");
    const source = probe.table === "CTAS_SWAP_POLICY" ? "POLICY_SRC" : probe.table === "CTAS_REVOKED" ? "PRIVATE_SRC" : "SRC";
    const destination = `CTAS_DB.S.${probe.table}`;
    const sql = swap
      ? `CREATE OR REPLACE TABLE ${destination} AS SELECT * FROM ${probe.table === "CTAS_SWAP_SELF" ? destination : "CTAS_DB.S." + source}`
      : `CREATE TABLE ${conditional ? "IF NOT EXISTS " : ""}${destination} AS SELECT * FROM CTAS_DB.S.${source}` +
      (probe.table === "CTAS_ZERO" ? " WHERE ID < 0" : "");
    const stopped = new Error("Stopped CTAS");
    try {
      const result = await account.durableCtas(session, sql, probe.operation,
        point => { if (point === probe.stop) throw stopped; });
      return result.operation ?? "";
    } catch (e) {
      if (e === stopped) return "STOPPED";
      throw e;
    }
  }
  const updating = /^(RID_UPD_(ADMITTED|LEASED|FILES|CHILD|CHILD_RESEND|CLAIMED|SENT|REPLY|ALL|ZERO|VERSION|FILTER|POLICY|VIOLATION|REVOKED|ADMIN|NULLS|CAST)|LEGACY_UPD)$/.test(probe.table);
  const deleting = /^(RID_DEL_(ADMITTED|LEASED|FILES|CHILD|CHILD_RESEND|CLAIMED|SENT|REPLY|ALL|ZERO|VERSION|FILTER|POLICY|POLICY_ZERO|REVOKED|ADMIN|ADMIN_ALL)|LEGACY_DEL)$/.test(probe.table);
  const select = /^RID_SELECT_(ADMIN|FROZEN|SELF|LEASED|FILES|CHILD|CHILD_RESEND|CLAIMED|SENT|REPLY|VERSION|EMPTY|POLICY|VIEW|INVALID|NULLS|CAST)$/.test(probe.table);
  const truncate = /^RID_TRUNC_(ADMITTED|CHILD|CLAIMED|SENT|VERSION|EMPTY|REPLY)$/.test(probe.table);
  const adminRecovery = ["SOLO", "RACE", "REVOKED", "NO_PROOF"].includes(probe.table);
  const likeSources = new Map([["LIKE_FROZEN", "SRC"], ["LIKE_REPLACED", "OLD_SRC"],
    ["LIKE_NO_SELECT", "PRIVATE_SRC"], ["LIKE_NO_CREATE", "SRC"]]);
  const source = likeSources.get(probe.table);
  const replacement = ["SWAP_SENT", "SWAP_CHANGED", "SWAP_VERSION", "SWAP_REVOKED"].includes(probe.table);
  let user = "ADMIN";
  let role = "ACCOUNTADMIN";
  let warehouse = "INSERT_CONTRACT";
  let createSql: string | undefined;
  const likeReplacement = probe.table === "SWAP_LIKE_SENT" || probe.table === "SWAP_LIKE_CHANGED";
  if (probe.table === "RID_SELECT_ADMIN" || probe.table === "RID_UPD_REVOKED" || probe.table === "RID_DEL_REVOKED" || probe.table === "RID_DEL_ADMIN"
      || (probe.table === "RID_UPD_ADMIN" && probe.stop !== "no-evidence")) {
    user = "SELECT_WRITER";
    role = "SELECT_AUTHOR";
  }
  if (replacement || likeReplacement) {
    user = "REPLACE_WRITER";
    role = "REPLACE_OWNER";
    const definition = probe.table === "SWAP_LIKE_SENT" ? "LIKE REPLACE_DB.S.SRC"
      : probe.table === "SWAP_LIKE_CHANGED" ? "LIKE REPLACE_DB.S.OTHER_SRC" : "(new_col BIGINT)";
    createSql = `CREATE OR REPLACE TABLE REPLACE_DB.S.${probe.table} ${definition}`;
  } else if (source) {
    user = "LIKE_WRITER";
    role = "LIKE_OWNER";
    createSql = `CREATE TABLE LIKE_DB.S.${probe.table} LIKE LIKE_DB.S.${source}`;
  } else if (adminRecovery) {
    user = "DDL_WRITER";
    role = "DDL_AUTHOR";
    warehouse = "DDL_WH";
    createSql = `CREATE TABLE ADMIN_RECOVERY.S.${probe.table} (id BIGINT)`;
  } else if (probe.table === "CREATE_SENT") {
    createSql = "CREATE TABLE INSERT_CONTRACT_DB.S.CREATE_SENT (id BIGINT)";
  }
  if (createSql ? probe.stop !== (probe.table === "NO_PROOF" ? "claimed" : "sent")
    : !updating && !deleting && !select && !truncate && !/^(C|RID)_(ADMITTED|LEASED|FILES|CHILD|CLAIMED|SENT|VERSION|EMPTY)$/.test(probe.table)) {
    throw new Error("invalid fixture");
  }
  const session = crypto.randomUUID();
  account.openSession(session, user);
  await account.execute(session, `USE ROLE ${role}`);
  await account.execute(session, `USE WAREHOUSE ${warehouse}`);
  if (createSql) {
    const stop = new Error("stopped after physical creation");
    try {
      await account.durableCreate(session, createSql, probe.operation,
        undefined, stage => { if (stage === probe.stop) throw stop; });
    } catch (e) {
      if (e === stop) return "STOPPED";
      throw e;
    }
    throw new Error("missing CREATE send");
  }
  if ((probe.table === "RID_DEL_ADMIN_ALL" || probe.table === "RID_UPD_ADMIN") && probe.stop === "no-evidence") {
    // Inject a missing catalog proof for this operation only, after the restart.
    if (!/^[0-9a-f-]{36}$/.test(probe.operation)) throw new Error("invalid fixture ID");
    const physical = account["physical"];
    const original = physical.reconcileData!;
    physical.reconcileData = (wh, intent) => intent.operation.replaceAll("-", "") === probe.operation.replaceAll("-", "")
      ? Promise.resolve('{"kind":"unknown"}') : original.call(physical, wh, intent);
    try {
      const result = await account.execute(session, `ALTER OPERATION '${probe.operation}' RECONCILE`);
      if (result.kind !== "rows") throw new Error("Missing operation state");
      return String(result.rows.rows[0]?.[1]);
    } finally {
      physical.reconcileData = original;
    }
  }
  const predicate = probe.table.endsWith("_ALL") ? "" : probe.table.endsWith("_ZERO") ? " WHERE id < 0"
    : probe.table === "RID_DEL_FILTER" ? " WHERE id IN (SELECT id FROM INSERT_CONTRACT_DB.S.DEL_FILTER)"
    : " WHERE id < 30";
  const value = probe.table === "RID_UPD_NULLS" ? "NULL" : probe.table === "RID_UPD_CAST" ? "'bad'"
    : probe.stop === "later" ? "id + 50" : "id + 100";
  const selection = probe.table.endsWith("_ALL") ? "" : probe.table.endsWith("_ZERO") ? " WHERE k < 0"
    : probe.table === "RID_UPD_FILTER" ? " WHERE k IN (SELECT k FROM INSERT_CONTRACT_DB.S.UPD_FILTER)"
    : " WHERE k < 30";
  const update = `UPDATE INSERT_CONTRACT_DB.S.${probe.table} SET id = ${value}${selection}`;
  const deletion = `DELETE FROM INSERT_CONTRACT_DB.S.${probe.table}${predicate}`;
  if ((probe.table === "RID_UPD_ADMIN" || probe.table === "RID_SELECT_ADMIN" || probe.table.startsWith("RID_DEL_ADMIN")) && probe.stop === "lost-proof") {
    // Contract-only fault injection. Drop the response after the real catalog write.
    const physical = account["physical"];
    const send = physical.insertStep!;
    physical.insertStep = async (warehouse, input, execution) => {
      const result = await send.call(physical, warehouse, input, execution);
      if (input.stage === "send" && input.operation.replaceAll("-", "") === probe.operation.replaceAll("-", "")) throw new Error("Lost write response");
      return result;
    };
    try {
      const result = await account.durableWrite(session,
        updating ? update : deleting ? deletion : "INSERT INTO INSERT_CONTRACT_DB.S.RID_SELECT_ADMIN (id) SELECT * FROM INSERT_CONTRACT_DB.S.SELECT_SRC",
        probe.operation);
      return result.state;
    } finally {
      physical.insertStep = send;
    }
  }
  const from = probe.table.endsWith("_SELF") ? probe.table
    : probe.table.endsWith("_POLICY") ? "SELECT_POLICY"
    : probe.table.endsWith("_VIEW") ? "SELECT_VIEW" : "SELECT_SRC";
  const expression = probe.table.endsWith("_INVALID") ? "id, id" : probe.table.endsWith("_NULLS") ? "NULL"
    : probe.table.endsWith("_CAST") ? "CAST(id AS VARCHAR)" : "*";
  const values = probe.table.startsWith("RID_") ? "(42), (42)" : "(42)";
  return account
    .durableWrite(
      session,
      updating ? update : deleting ? deletion : select ? `INSERT INTO INSERT_CONTRACT_DB.S.${probe.table} (id) SELECT ${expression} FROM INSERT_CONTRACT_DB.S.${from}${probe.table.endsWith("_EMPTY") ? " WHERE id < 0" : ""}` :
      truncate ? `TRUNCATE TABLE INSERT_CONTRACT_DB.S.${probe.table}` : `INSERT INTO INSERT_CONTRACT_DB.S.${probe.table} (id) VALUES ${values}${probe.table.endsWith("_EMPTY") ? " LIMIT 0" : ""}`,
      probe.operation,
      (point) => {
        if (point === probe.stop) throw new Error(`stopped after ${point}`);
      },
    )
    .then((result) => result.state === "COMMITTED" ? `COMMITTED:${"status" in result ? result.status : result.rows}` : result.state)
    .catch((error: unknown) => {
      if (probe.stop && error instanceof Error && error.message === `stopped after ${probe.stop}`) return "STOPPED";
      throw error;
    });
}


// Simulate pre-1A-05 tables only in this contract harness. All other tables
// must receive their row identity setting from the production control plane.
export function legacyFixture<T extends {display: string}>(table: T): T {
  return ["LEGACY_DEL", "LEGACY_UPD"].includes(table.display) ? {...table, row_identity: false} : table;
}
