// ネイティブ版のエッジのエントリポイント（段階0の計画09）。`pnpm --filter @shirokumalh/edge build:node` で
// dist/node-server.mjs にまとめ、`node dist/node-server.mjs` で動かす。設定は環境変数（Workers版の変数と同じ名前）。
//
// | 変数 | 既定 | 内容 |
// |---|---|---|
// | `SHIROKUMA_EDGE_LISTEN` | `127.0.0.1:8798` | 待ち受け |
// | `SHIROKUMA_EDGE_DATA` | `./data` | 記録と認証のSQLiteのディレクトリ（`:memory:` も可） |
// | `ENGINE_URL` | `http://127.0.0.1:8080` | エンジンサーバー（crates/server） |
// | `AUDIT_ENGINE_URL` | 共有エンジンのURL | 監査送信先。個別プロセスの場合は常駐の内部エンジンを指定する |
// | `AUDIT_NAMESPACE` | 自動生成 | アカウント専用の名前空間（SQLiteで保持） |
// | `ENGINE_COMMAND` | なし | エンジンサーバーの実行ファイル。与えたら `ENGINE_URL` を使わず、ウェアハウスとサイズの組ごとにプロセスを起動・停止する（`SHIROKUMA_` の環境変数を渡し、サイズのCPUとメモリの上限と待ち受けを上書きする。エッジの秘密は渡さない） |
// | `PUBLIC_URL` | `http://localhost:<port>` | 公開のURL（発行者とMCPの保護リソース） |
// | `BETTER_AUTH_SECRET` | （必須） | Better Authの秘密（32文字以上） |
// | `ALLOW_SIGNUP`・`ALLOW_DEV_SESSIONS` | `0` | 開発用の登録とセッション |
// | `FIRST_ADMIN` | `setup` | `dev` なら ADMIN を最初から置く |
// | `FIRST_ADMIN_SUBJECT`・`FIRST_ADMIN_ISSUER` | なし | 最初の管理者の外部ID（発行者の既定は `OIDC_ISSUER`） |
// | `SETUP_TOKEN` | なし | セットアップ用の資格情報（一度だけ使える。値を変えると管理者の復旧に使える） |
// | `OIDC_ISSUER`・`OIDC_CLIENT_ID`・`OIDC_CLIENT_SECRET` | なし | 汎用のOIDCのIdP |
// | `DEV_WAREHOUSE_SECOND_MS` | なし | 開発用: `AUTO_SUSPEND` の1秒の長さ（ミリ秒。契約テストで縮める） |
// | `ACCOUNT_MAINTENANCE_FROZEN` | `0` | `1` なら停止移送のため入口を凍結する（`/healthz` 以外の要求を 503 で断る） |
// | `OBSERVATION_ENABLED`・`OBSERVATION_EXPIRES_AT`・`OBSERVATION_USER_ID`・`OBSERVATION_WAREHOUSE_ID` | なし | 隔離観測用API（既定無効。`ALLOW_DEV_SESSIONS=0` と短い期限、1人・1WHの明示が必要） |
import { stageEnv } from "../account/stage";
import { readFile } from "node:fs/promises";
import { serve } from "@hono/node-server";
import { oidcFromEnv } from "../auth/auth";
import { type FirstAdminMode, firstAdminFromEnv, limitsFromEnv, taskMinuteMsFromEnv } from "../account/service";
import type { Limits } from "../core/types";
import { maintenanceFrozenResponseFor } from "../freeze";
import { autoSuspendUnitMs } from "../warehouse/gate";
import { createNodeEdge } from "./runtime";

const env = process.env;
const listen = env.SHIROKUMA_EDGE_LISTEN ?? "127.0.0.1:8798";
const [host, portText] = listen.includes(":") ? [listen.slice(0, listen.lastIndexOf(":")), listen.slice(listen.lastIndexOf(":") + 1)] : ["127.0.0.1", listen];
const port = Number(portText);
const secret = env.BETTER_AUTH_SECRET ?? "";
if (secret.length < 32) {
  console.error("shirokuma-edge: BETTER_AUTH_SECRET must be set (32+ characters)");
  process.exit(2);
}

let oidc;
let firstAdmin: FirstAdminMode;
let limits: Limits;
try {
  oidc = oidcFromEnv(env);
  firstAdmin = firstAdminFromEnv(env);
  limits = limitsFromEnv(env);
} catch (e) {
  console.error(`shirokuma-edge: ${e instanceof Error ? e.message : String(e)}`);
  process.exit(2);
}

const unit = autoSuspendUnitMs(env.DEV_WAREHOUSE_SECOND_MS);
const taskMinuteMs = taskMinuteMsFromEnv(env);
const auditEngineUrl = env.AUDIT_ENGINE_URL || env.ENGINE_URL;
const edge = createNodeEdge({
  dataDir: env.SHIROKUMA_EDGE_DATA ?? "./data",
  // dist/node-server.mjs から見た位置（apps/edge/wasm、apps/edge/migrations）。
  coreWasmPath: new URL("../wasm/core.wasm", import.meta.url).pathname,
  authMigrationPath: new URL("../migrations/0001_better_auth.sql", import.meta.url).pathname,
  ...(env.AUDIT_NAMESPACE ? { auditNamespace: env.AUDIT_NAMESPACE } : {}),
  ...(auditEngineUrl ? { auditEngineUrl } : {}),
  ...(env.SHIROKUMA_GC_COMMAND ? {gcCommand:env.SHIROKUMA_GC_COMMAND} : {}),
  ...(env.SHIROKUMA_TASK_COMMAND ? {taskCommand:env.SHIROKUMA_TASK_COMMAND} : {}),
  engineUrl: env.ENGINE_URL ?? "http://127.0.0.1:8080",
  ...(env.ENGINE_COMMAND === undefined || env.ENGINE_COMMAND === "" ? {} : { engineCommand: env.ENGINE_COMMAND }),
  publicUrl: env.PUBLIC_URL ?? `http://localhost:${port}`,
  secret,
  allowSignUp: env.ALLOW_SIGNUP === "1",
  ...(oidc === undefined ? {} : { oidc }),
  allowDevSessions: env.ALLOW_DEV_SESSIONS === "1",
  firstAdmin,
  ...(env.SETUP_TOKEN === undefined ? {} : { setupToken: env.SETUP_TOKEN }),
  stage: stageEnv(env),
  accountName: env.ACCOUNT_NAME ?? "SHIROKUMA",
  adminUser: env.ADMIN_USER ?? "ADMIN",
  limits,
  ...(taskMinuteMs === undefined ? {} : { taskMinuteMs }),
  ...(unit === undefined ? {} : { gate: { autoSuspendUnitMs: unit } }),
});

// 本体の GET と API を同じオリジンで扱う。ビルドした公開資産以外にはアクセスさせない。
edge.app.on("GET", ["/", "/:file"], async (c) => {
  const name = c.req.path === "/" ? "index.html" : c.req.path.slice(1);
  if (!/^(index\.html|workbench\.(js|css)|chunk-[A-Z0-9]{8}\.js)$/.test(name)) return c.notFound();
  try {
    const data = await readFile(new URL("../../web/dist/" + name, import.meta.url));
    const type = name.endsWith(".html") ? "text/html" : name.endsWith(".css") ? "text/css" : "text/javascript";
    return new Response(new Uint8Array(data), { headers: {
      "content-type": type + "; charset=utf-8", "cache-control": "no-cache", "x-frame-options": "DENY",
      "x-content-type-options": "nosniff", "content-security-policy": "frame-ancestors 'none'",
    } });
  } catch {
    return c.notFound();
  }
});

// 3B-03: ACCOUNT_MAINTENANCE_FROZEN=1 のときは、生存確認（/healthz）以外の要求を
// 認証・Account・門・プロセスに触れる前に断る。停止に必要な内部経路は runtime と DO 側で残す。
const appFetch = edge.app.fetch.bind(edge.app);
const fetch = (request: Request) => maintenanceFrozenResponseFor(request, env) ?? appFetch(request);

const server = serve({ fetch, hostname: host, port }, (info) => {
  console.error(`shirokuma-edge (native) listening on http://${info.address}:${info.port}`);
});

for (const signal of ["SIGINT", "SIGTERM"] as const) {
  process.on(signal, () => {
    server.close(() => {
      edge.close();
      process.exit(0);
    });
  });
}
