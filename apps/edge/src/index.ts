// Workersのエントリポイント。
import coreModule from "../wasm/core.wasm";
import { ACCOUNT_DO_NAME } from "./account/do";
import { createApp, type AccountApi } from "./app";
import { CoreWasm } from "./core/wasm";
import type { Env } from "./env";

export { AccountDO } from "./account/do";
export { WarehouseGateDO } from "./warehouse/do";

// isolateごとに1つ。状態を持たない呼び出し（classify）だけに使う。
let edgeCore: CoreWasm | undefined;

export default createApp<Env>((env) => {
  if (edgeCore === undefined || edgeCore.isBroken) edgeCore = new CoreWasm(coreModule);
  return {
    core: edgeCore,
    account: env.ACCOUNT.get(env.ACCOUNT.idFromName(ACCOUNT_DO_NAME)) as unknown as AccountApi,
    warehouse: (name, session, sql, probe) =>
      env.WAREHOUSE_GATE.get(env.WAREHOUSE_GATE.idFromName(name)).fetch("http://gate/submit", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(probe === undefined ? { warehouse: name, session, sql } : { warehouse: name, session, sql, probe }),
      }),
    allowDevSessions: env.ALLOW_DEV_SESSIONS === "1",
  };
});
