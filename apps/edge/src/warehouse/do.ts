// ウェアハウスのDO（計画07の門）。ウェアハウスごとに1つ。文のキュー・認可の確定・エンジンへの送信と、実体の起動・
// 停止（計画1A-03。gate.ts の冒頭）を行う。Containerの起動・停止と費用の抑制は、apps/warehouse の Warehouse DO
// （計画06b）に任せる（ENGINE）。自動停止のタイマーはDOのalarmで、DOが作り直されても残る。
import { DurableObject } from "cloudflare:workers";
import coreModule from "../../wasm/core.wasm";
import type { Capability, WarehouseRequest } from "../core/types";
import { edgeError } from "../core/wasm";
import type { Env } from "../env";
import { accountStub, whereAmI } from "../placement";
import { type Outcome, capture, encodeHeaderName, errorResponse, gateResponse, unwrap } from "../wire";
import { HttpEngine } from "../engine/http";
import { DEFAULT_GATE_OPTIONS, WarehouseGate, autoSuspendUnitMs } from "./gate";

/** 段階0では、ウェアハウスのサイズにかかわらず最小のインスタンスで起こす（サイズの対応は計画1A-03のステップ3）。 */
const INSTANCE = "lite";
/** alarmで門を作り直すための、このDOのウェアハウスの名前。 */
const NAME_KEY = "warehouse";

export class WarehouseGateDO extends DurableObject<Env> {
  private gate: WarehouseGate | undefined;

  private async open(warehouse: string): Promise<WarehouseGate> {
    if (this.gate !== undefined) return this.gate;
    await this.ctx.storage.put(NAME_KEY, warehouse);
    const env = this.env;
    const engine = () => env.ENGINE.get(env.ENGINE.idFromName(warehouse));
    const headers = { "x-shirokuma-warehouse": encodeHeaderName(warehouse), "content-type": "application/json" };
    const storage = this.ctx.storage;
    const unit = autoSuspendUnitMs(env.DEV_WAREHOUSE_SECOND_MS);
    this.gate = new WarehouseGate(
      coreModule,
      warehouse,
      {
        sync: async (after, limit) => unwrap(await accountStub(env).sync(after, limit)),
        warehouse: async (name) => unwrap(await accountStub(env).warehouse(name)),
        warehouseEvent: async (id, event) => unwrap(await accountStub(env).warehouseEvent(id, event)),
      },
      env.ENGINE_URL !== undefined && env.ENGINE_URL !== ""
        ? // 開発用: 手元のネイティブ版のエンジンにつなぐ（計画09の契約テスト）。
          new HttpEngine(env.ENGINE_URL)
        : {
            ensureRunning: async () => {
              const r = await engine().fetch(`http://warehouse/_control/start?size=${INSTANCE}`, { method: "POST", headers });
              if (!r.ok) throw edgeError("WAREHOUSE_SUSPENDED", `the warehouse could not start: ${await r.text()}`);
            },
            stop: async () => {
              const r = await engine().fetch("http://warehouse/_control/stop", { method: "POST", headers });
              if (!r.ok) throw edgeError("INTERNAL_ERROR", `the warehouse could not stop: ${await r.text()}`);
            },
            execute: (request: WarehouseRequest) =>
              engine().fetch("http://warehouse/engine/v1/statements", {
                method: "POST",
                headers,
                body: JSON.stringify(request),
              }),
          },
      { ...DEFAULT_GATE_OPTIONS, ...(unit === undefined ? {} : { autoSuspendUnitMs: unit }) },
      {
        set: (at) => void storage.setAlarm(at),
        clear: () => void storage.deleteAlarm(),
      },
    );
    return this.gate;
  }

  /** 自動停止（gate.ts）。DOが作り直された後は、保存した名前で門を作り直す。 */
  override async alarm(): Promise<void> {
    const name = await this.ctx.storage.get<string>(NAME_KEY);
    if (name === undefined) return;
    await (await this.open(name)).alarm();
  }

  /** カタログの状態を読み直して実体を合わせる（作成・変更・改名・削除の文の後に Account DO が呼ぶ）。 */
  async reconcile(warehouse: string): Promise<Outcome<null>> {
    return capture(async () => {
      await (await this.open(warehouse)).reconcile();
      return null;
    });
  }

  /** エンジンを文ではない処理（CREATE TABLE のIceberg側の作成など）に使う前に、自動起動する。 */
  async prepare(warehouse: string): Promise<Outcome<null>> {
    return capture(async () => {
      await (await this.open(warehouse)).prepare();
      return null;
    });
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
      const gate = await this.open(body.warehouse);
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
