// Workersのエントリポイント。
import coreModule from "../wasm/core.wasm";
import { ACCOUNT_DO_NAME } from "./account/do";
import { type AccountApi, createApp } from "./app";
import { type Auth, createAuth, mcpResource } from "./auth/auth";
import { CoreWasm } from "./core/wasm";
import type { Env } from "./env";

export { AccountDO } from "./account/do";
export { WarehouseGateDO } from "./warehouse/do";

// isolateごとに1つ。状態を持たない呼び出し（classify）だけに使う。
let edgeCore: CoreWasm | undefined;
// Better Authの設定はisolateの中で使い回す（envが同じ間）。
const auths = new WeakMap<Env, Auth>();

function authOf(env: Env): Auth {
  let auth = auths.get(env);
  if (auth === undefined) {
    if (env.BETTER_AUTH_SECRET === undefined || env.BETTER_AUTH_SECRET.length < 32) {
      throw new Error("BETTER_AUTH_SECRET must be set (32+ characters)");
    }
    auth = createAuth({
      database: env.DB,
      baseURL: env.PUBLIC_URL ?? "http://localhost:8799",
      secret: env.BETTER_AUTH_SECRET,
      allowSignUp: env.ALLOW_SIGNUP === "1",
    });
    auths.set(env, auth);
  }
  return auth;
}

export default createApp<Env>((env) => {
  if (edgeCore === undefined || edgeCore.isBroken) edgeCore = new CoreWasm(coreModule);
  return {
    core: edgeCore,
    account: env.ACCOUNT.get(env.ACCOUNT.idFromName(ACCOUNT_DO_NAME)) as unknown as AccountApi,
    warehouse: (name, session, sql, options) =>
      env.WAREHOUSE_GATE.get(env.WAREHOUSE_GATE.idFromName(name)).fetch("http://gate/submit", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ warehouse: name, session, sql, ...options }),
      }),
    auth: authOf(env),
    resource: mcpResource(env.PUBLIC_URL ?? "http://localhost:8799"),
    allowDevSessions: env.ALLOW_DEV_SESSIONS === "1",
    ...(env.SETUP_TOKEN === undefined ? {} : { setupToken: env.SETUP_TOKEN }),
  };
});
