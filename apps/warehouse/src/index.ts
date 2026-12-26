// 計画06bの最小のWorker。ウェアハウスのDOからContainerの起動・停止を制御し、Budget DOで費用を抑える。
//
// | メソッドとパス | 内容 |
// |---|---|
// | `POST /v1/warehouses/{name}/start?size=lite[&from=snapshot]` | 起動（Budget DOの許可が要る）。サイズは起動のたびに指定する。`from=snapshot` は保存したスナップショットから |
// | `POST /v1/warehouses/{name}/snapshot` | 動いているContainerのファイルシステムのスナップショットを作り、次の `from=snapshot` に使う |
// | `POST /v1/warehouses/{name}/stop` | 停止（destroy） |
// | `GET /v1/warehouses/{name}/status` | 状態と台帳の稼働 |
// | `* /v1/warehouses/{name}/engine/...` | エンジンへの転送（動いていなければ409） |
// | `GET /v1/budget` | 月の累計の見積もりと稼働 |
// | `POST /v1/budget/halt`（本文 `{"halted": true}`） | 停止スイッチ |
//
// default の fetch は制御 API 用で、管理用の `/gc` は受け付けない（404）。管理用は名前付き
// WorkerEntrypoint（MaintenanceEntrypoint）だけが扱い、エッジの GC_SERVICE サービスバインディングから
// GC_TOKEN（32文字以上）で認証する（ADR-0003、3B-01）。通常SQL・任意のHTTP転送は通さない。
// そのほかの要求に `Authorization: Bearer <CONTROL_TOKEN>` を求める（secret。未設定なら全部拒否する: fail closed）。
// DOとContainerに触れる前に断る（cost-guard §2）。workers.dev を開ける測定の期間は、加えてAccessで守ってよい。
import { isInstanceType } from "./budget";
import { BUDGET_NAME } from "./budget-do";
import { authorized } from "./auth";
import type { Env } from "./env";
import { MAINTENANCE_PATH } from "./maintenance";

export { BudgetDO } from "./budget-do";
export { MaintenanceEntrypoint } from "./maintenance-entrypoint";
export { MaintenanceDO } from "./maintenance-do";
export { Warehouse } from "./warehouse";

const NAME = /^[A-Za-z_][A-Za-z0-9_$]{0,254}$/;
/** 転送の前に外すヘッダー。 */
export const FORWARD_STRIP = ["authorization", "cf-access-token", "cf-access-jwt-assertion", "cookie"] as const;

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url);
    // 管理用の入口は名前付き WorkerEntrypoint（MaintenanceEntrypoint）だけに置く。
    // default の fetch は公開測定構成でも呼ばれるため、/gc は認証・DO・Containerに触れず拒否する。
    if (url.pathname === MAINTENANCE_PATH) return Response.json({ error: "not_found" }, { status: 404 });
    if (!(await authorized(request, env))) return Response.json({ error: "unauthorized" }, { status: 401 });
    const budget = () => env.BUDGET.get(env.BUDGET.idFromName(BUDGET_NAME));

    if (url.pathname === "/v1/budget" && request.method === "GET") {
      return Response.json(await budget().status());
    }
    if (url.pathname === "/v1/budget/halt" && request.method === "POST") {
      const body = (await request.json().catch(() => null)) as { halted?: unknown } | null;
      if (typeof body?.halted !== "boolean") return Response.json({ error: "halted must be a boolean" }, { status: 400 });
      await budget().setHalted(body.halted);
      return Response.json({ halted: body.halted });
    }

    const m = url.pathname.match(/^\/v1\/warehouses\/([^/]+)(\/.*)$/);
    if (m === null) return Response.json({ error: "not found" }, { status: 404 });
    const name = decodeURIComponent(m[1]!).toUpperCase();
    const rest = m[2]!;
    if (!NAME.test(name)) return Response.json({ error: "invalid warehouse name" }, { status: 400 });
    const size = url.searchParams.get("size") ?? "lite";
    if (!isInstanceType(size)) return Response.json({ error: `unknown size: ${size}` }, { status: 400 });

    let path: string;
    if (rest === "/start" && request.method === "POST") path = "/_control/start";
    else if (rest === "/stop" && request.method === "POST") path = "/_control/stop";
    else if (rest === "/snapshot" && request.method === "POST") path = "/_control/snapshot";
    else if (rest === "/status" && request.method === "GET") path = "/_control/status";
    else if (rest.startsWith("/engine/")) path = rest;
    else return Response.json({ error: "not found" }, { status: 404 });

    const stub = env.WAREHOUSE.get(env.WAREHOUSE.idFromName(name));
    const target = new URL(path, "http://warehouse");
    if (path === "/_control/start") {
      target.searchParams.set("size", size);
      const from = url.searchParams.get("from");
      if (from !== null) target.searchParams.set("from", from);
    }
    else target.search = url.search;
    const forwarded = new Request(target, request);
    // 制御のAPIの秘密とAccessの資格情報は、DOとエンジンに渡さない（エンジンへの要求はそのまま転送する）。
    for (const h of FORWARD_STRIP) forwarded.headers.delete(h);
    forwarded.headers.set("x-shirokuma-warehouse", encodeURIComponent(name));
    return stub.fetch(forwarded);
  },
} satisfies ExportedHandler<Env>;
