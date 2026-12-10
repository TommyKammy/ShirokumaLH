// Bundled exclusively by scripts/contracts.sh. The session and statement types are fixed here.
import type { AccountService } from "../../src/account/service";

export interface Probe {
  operation: string;
  table: string;
  stop?: string;
}
export async function drive(account: AccountService, probe: Probe): Promise<string> {
  const truncate = /^RID_TRUNC_(ADMITTED|CHILD|CLAIMED|SENT|VERSION|EMPTY|REPLY)$/.test(probe.table);
  if (!truncate && !/^(C|RID)_(ADMITTED|LEASED|FILES|CHILD|CLAIMED|SENT|VERSION|EMPTY)$/.test(probe.table)) throw new Error("invalid fixture");
  const session = crypto.randomUUID();
  account.openSession(session, "ADMIN");
  await account.execute(session, "USE ROLE ACCOUNTADMIN");
  await account.execute(session, "USE WAREHOUSE INSERT_CONTRACT");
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
