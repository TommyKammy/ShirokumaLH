import app, { AccountDO as ProductionAccount } from "../../src/index";
import { accountStub } from "../../src/placement";
import type { Env } from "../../src/env";
import { drive, rowIdentityFixture, type Probe } from "./driver";
export { WarehouseGateDO, WarmPoolDO } from "../../src/index";
export class AccountDO extends ProductionAccount {
  protected override createPhysical(warehouse: string, pending: import("../../src/core/types").PendingTable) {
    return super.createPhysical(warehouse, rowIdentityFixture(pending) ? {...pending, row_identity:true} : pending);
  }
  probe(input: Probe) {
    return drive(this.service, input);
  }
}
export default {
  async fetch(request: Request, env: Env & { INSERT_CONTRACT_KEY?: string }, ctx: ExecutionContext) {
    if (new URL(request.url).pathname !== "/__insert_contract") return app.fetch(request, env, ctx);
    if (!env.INSERT_CONTRACT_KEY || request.headers.get("x-contract-key") !== env.INSERT_CONTRACT_KEY)
      return new Response(null, { status: 403 });
    const account = accountStub(env) as unknown as Pick<AccountDO, "probe">;
    return Response.json(await account.probe((await request.json()) as Probe));
  },
};
