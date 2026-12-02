// ウェアハウスのDO（計画07の門）。ウェアハウスごとに1つ。文のキュー・認可の確定・エンジンへの送信を行う。
// Containerの起動・停止と費用の抑制は、apps/warehouse の Warehouse DO（計画06b）に任せる（ENGINE）。
import { DurableObject } from "cloudflare:workers";
import coreModule from "../../wasm/core.wasm";
import type { Capability, WarehouseRequest } from "../core/types";
import { edgeError } from "../core/wasm";
import type { Env } from "../env";
import { accountStub, whereAmI } from "../placement";
import { encodeHeaderName, errorResponse, gateResponse, unwrap } from "../wire";
import { HttpEngine } from "../engine/http";
import { DEFAULT_GATE_OPTIONS, WarehouseGate } from "./gate";

/** 段階0では、ウェアハウスのサイズにかかわらず最小のインスタンスで起こす（サイズの対応は段階1）。 */
const INSTANCE = "lite";

export class WarehouseGateDO extends DurableObject<Env> {
  private gate: WarehouseGate | undefined;

  private open(warehouse: string): WarehouseGate {
    if (this.gate !== undefined) return this.gate;
    const env = this.env;
    const engine = () => env.ENGINE.get(env.ENGINE.idFromName(warehouse));
    const headers = { "x-shirokuma-warehouse": encodeHeaderName(warehouse), "content-type": "application/json" };
    this.gate = new WarehouseGate(
      coreModule,
      warehouse,
      {
        sync: async (after, limit) => unwrap(await accountStub(env).sync(after, limit)),
      },
      env.ENGINE_URL !== undefined && env.ENGINE_URL !== ""
        ? // 開発用: 手元のネイティブ版のエンジンにつなぐ（計画09の契約テスト）。
          new HttpEngine(env.ENGINE_URL)
        : {
            ensureRunning: async () => {
              const r = await engine().fetch(`http://warehouse/_control/start?size=${INSTANCE}`, { method: "POST", headers });
              if (!r.ok) throw edgeError("WAREHOUSE_SUSPENDED", `the warehouse could not start: ${await r.text()}`);
            },
            execute: (request: WarehouseRequest) =>
              engine().fetch("http://warehouse/engine/v1/statements", {
                method: "POST",
                headers,
                body: JSON.stringify(request),
              }),
          },
      DEFAULT_GATE_OPTIONS,
    );
    return this.gate;
  }

  override async fetch(request: Request): Promise<Response> {
    // 測定用（計画07【本番】）: このDOの実際の場所。エッジが開発用のときだけ呼ぶ。
    if (new URL(request.url).pathname === "/placement") return Response.json(await whereAmI());
    const body = (await request.json().catch(() => null)) as {
      warehouse?: unknown;
      session?: unknown;
      sql?: unknown;
      probe?: unknown;
      redirected?: unknown;
      allowed?: unknown;
    } | null;
    if (typeof body?.warehouse !== "string" || typeof body.session !== "string" || typeof body.sql !== "string") {
      return Response.json({ error: "warehouse, session and sql are required" }, { status: 400 });
    }
    try {
      const gate = this.open(body.warehouse);
      if (body.probe === "with" || body.probe === "without") {
        // 測定用（計画07の測定方法）。エッジが開発用のときだけ送る。
        return Response.json({ version: await gate.probe(body.session, body.sql, body.probe === "with") });
      }
      const allowed = Array.isArray(body.allowed) ? (body.allowed as Capability[]) : undefined;
      return gateResponse(await gate.submit(body.session, body.sql, body.redirected === true, allowed));
    } catch (e) {
      return errorResponse(e);
    }
  }
}
