// Bundled exclusively by scripts/contracts.sh. The session and statement types are fixed here.
import type { AccountService } from "../../src/account/service";

export interface Probe {
  operation: string;
  table: string;
  stop?: string;
}
export async function drive(account: AccountService, probe: Probe): Promise<string> {
  const truncate = /^RID_TRUNC_(ADMITTED|CHILD|CLAIMED|SENT|VERSION|EMPTY|REPLY)$/.test(probe.table);
  const adminRecovery = ["SOLO", "RACE", "REVOKED", "NO_PROOF"].includes(probe.table);
  const likeSources = new Map([["LIKE_FROZEN", "SRC"], ["LIKE_REPLACED", "OLD_SRC"],
    ["LIKE_NO_SELECT", "PRIVATE_SRC"], ["LIKE_NO_CREATE", "SRC"]]);
  const source = likeSources.get(probe.table);
  const create = (probe.table === "CREATE_SENT" || adminRecovery || source !== undefined) &&
    probe.stop === (probe.table === "NO_PROOF" ? "claimed" : "sent");
  if (!create && !truncate && !/^(C|RID)_(ADMITTED|LEASED|FILES|CHILD|CLAIMED|SENT|VERSION|EMPTY)$/.test(probe.table)) throw new Error("invalid fixture");
  const session = crypto.randomUUID();
  account.openSession(session, source ? "LIKE_WRITER" : adminRecovery ? "DDL_WRITER" : "ADMIN");
  await account.execute(session, source ? "USE ROLE LIKE_OWNER" : adminRecovery ? "USE ROLE DDL_AUTHOR" : "USE ROLE ACCOUNTADMIN");
  await account.execute(session, adminRecovery ? "USE WAREHOUSE DDL_WH" : "USE WAREHOUSE INSERT_CONTRACT");
  if (create) {
    const stop = new Error("stopped after physical creation");
    try {
      const path = adminRecovery ? `ADMIN_RECOVERY.S.${probe.table}` : "INSERT_CONTRACT_DB.S.CREATE_SENT";
      const sql = source ? `CREATE TABLE LIKE_DB.S.${probe.table} LIKE LIKE_DB.S.${source}` : `CREATE TABLE ${path} (id BIGINT)`;
      await account.durableCreate(session, sql, probe.operation,
        undefined, stage => { if (stage === probe.stop) throw stop; });
    } catch (e) {
      if (e === stop) return "STOPPED";
      throw e;
    }
    throw new Error("missing CREATE send");
  }
  const values = probe.table.startsWith("RID_") ? "(42), (42)" : "(42)";
  return account
    .durableWrite(
      session,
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


export function rowIdentityFixture(table: {display: string}): boolean {
  return table.display.startsWith("RID_");
}
