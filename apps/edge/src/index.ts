// Workersのエントリポイント。
import { scheduled } from "./gc-workflow";
export { CollectionWorkflow } from "./gc-workflow";
export { TaskWorkflow } from "./task-workflow";
import coreModule from "../wasm/core.wasm";
import { type AccountApi, createApp } from "./app";
import { type Auth, createAuth, mcpResource, oidcFromEnv } from "./auth/auth";
import { CoreWasm } from "./core/wasm";
import type { Env } from "./env";
import { maintenanceFrozenResponseFor } from "./freeze";
import { observationConfigFromEnv } from "./observation";
import { accountStub, gateStub, placementHint, whereAmI } from "./placement";

export { AccountDO } from "./account/do";
export { WarehouseGateDO, WarmPoolDO } from "./warehouse/do";

// isolateごとに1つ。状態を持たない呼び出し（classify）だけに使う。
let edgeCore: CoreWasm | undefined;
// Better Authの設定はisolateの中で使い回す（envが同じ間）。
const auths = new WeakMap<Env, Auth>();

function withOidc<T>(oidc: T | undefined): { oidc?: T } {
  return oidc === undefined ? {} : { oidc };
}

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
      ...withOidc(oidcFromEnv(env)),
    });
    auths.set(env, auth);
  }
  return auth;
}

const app = createApp<Env>((env) => {
  if (edgeCore === undefined || edgeCore.isBroken) edgeCore = new CoreWasm(coreModule);
  const observation = observationConfigFromEnv(env);
  return {
    core: edgeCore,
    results: {
      put: async (key: string, bytes: Uint8Array) => { await env.RESULTS.put(key, new Uint8Array(bytes)); },
      get: async (key: string) => {
        const object = await env.RESULTS.get(key);
        return object ? new Uint8Array(await object.arrayBuffer()) : null;
      },
    },
    deviceDB: (sql, ...args) => env.DB.prepare(sql).bind(...args).first<Record<string, unknown>>(),
    account: accountStub(env) as unknown as AccountApi,
    activeQueries: async (warehouse, user, operate, cancel) =>
      gateStub(env, warehouse, await placementHint(env)).activeQueries(warehouse, user, operate, cancel),
    resultPage: async (warehouse, session, id, index) =>
      gateStub(env, warehouse, await placementHint(env)).fetch("http://gate/page", {
        method: "POST", body: JSON.stringify({ warehouse, session, id, index }),
      }),
    warehouse: async (id, session, sql, options) =>
      gateStub(env, id, await placementHint(env)).fetch("http://gate/submit", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ warehouse: id, session, sql, ...options }),
      }),
    profile: async (warehouse, queryId) => {
      const res = await gateStub(env, warehouse, await placementHint(env)).fetch("http://gate/profile", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ warehouse, queryId }),
      });
      return res.ok ? await res.text() : null;
    },
    // 使う要求で初めて作る。Better Authは作った時点で初期化の非同期処理を始めるので、使わない要求（/v1/sql など）で
    // 作ると、その要求が先に終わった後に別の要求がその処理を待って失敗する（Workersは、要求をまたいだプロミスの
    // 決着を許さない。2026-12-02、計画07の並行負荷で起きた）。
    get auth() {
      return authOf(env);
    },
    resource: mcpResource(env.PUBLIC_URL ?? "http://localhost:8799"),
    allowDevSessions: env.ALLOW_DEV_SESSIONS === "1",
    ...(observation === undefined ? {} : { observation }),
    placement: async (warehouse) => {
      const hint = (await placementHint(env)) ?? null;
      return {
        edge: await whereAmI(),
        account: {
          instance: env.ACCOUNT_INSTANCE || "account",
          hint: env.ACCOUNT_LOCATION_HINT ?? null,
          region: await accountStub(env).region(),
          ...(await accountStub(env).placement()),
        },
        gate:
          warehouse === undefined
            ? null
            : {
                hint,
                ...((await (await gateStub(env, warehouse, hint ?? undefined).fetch("http://gate/placement", { method: "POST" })).json()) as object),
              },
      };
    },
    ...(env.SETUP_TOKEN === undefined ? {} : { setupToken: env.SETUP_TOKEN }),
  };
});

// 3B-03: ACCOUNT_MAINTENANCE_FROZEN=1 のときは、生存確認（/healthz）以外の要求を
// 認証・Account DO・D1・ウェアハウス DO に触れる前に断る。停止に必要な内部経路（alarm・停止通知）は DO 側で残す。
const appFetch = app.fetch.bind(app);
app.fetch = (request, env, executionCtx) => {
  const frozen = maintenanceFrozenResponseFor(request, env);
  return frozen ?? appFetch(request, env, executionCtx);
};

export default Object.assign(app, {scheduled});
