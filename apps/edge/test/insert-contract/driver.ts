// Bundled exclusively by scripts/contracts.sh. The session and statement types are fixed here.
import type { AccountService } from "../../src/account/service";

export interface Probe {
  operation: string;
  table: string;
  stop?: string;
}
export async function drive(account: AccountService, probe: Probe): Promise<string> {
  if (!/^C_(ADMITTED|LEASED|FILES|CHILD|CLAIMED|SENT|VERSION|EMPTY)$/.test(probe.table)) throw new Error("invalid fixture");
  const session = crypto.randomUUID();
  account.openSession(session, "ADMIN");
  await account.execute(session, "USE ROLE ACCOUNTADMIN");
  await account.execute(session, "USE WAREHOUSE INSERT_CONTRACT");
  return account
    .insertValues(
      session,
      `INSERT INTO INSERT_CONTRACT_DB.S.${probe.table} (id) VALUES (42)${probe.table === "C_EMPTY" ? " LIMIT 0" : ""}`,
      probe.operation,
      (point) => {
        if (point === probe.stop) throw new Error(`stopped after ${point}`);
      },
    )
    .catch((error: unknown) => {
      if (probe.stop && error instanceof Error && error.message === `stopped after ${probe.stop}`) return "STOPPED";
      throw error;
    });
}


export function rowIdentityFixture(table: {display: string}): boolean {
  return table.display === "RID_SCHEMA";
}
