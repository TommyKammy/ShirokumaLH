// ウェアハウスのDO（計画07の門）。ウェアハウスごとに1つ。文のキュー・認可の確定・エンジンへの送信と、実体の起動・
// 停止（計画1A-03。gate.ts の冒頭）を行う。Containerの起動・停止と費用の抑制は、apps/warehouse の Warehouse DO
// （計画06b）に任せる（ENGINE）。自動停止のタイマーはDOのalarmで、DOが作り直されても残る。
import { DurableObject } from "cloudflare:workers";
import coreModule from "../../wasm/core.wasm";
import type { Capability, ColumnChangeResult, PendingColumns, PendingTable, WarehouseRequest } from "../core/types";
import { edgeError } from "../core/wasm";
import type { Env } from "../env";
import { accountStub, whereAmI } from "../placement";
import { type Outcome, capture, encodeHeaderName, errorResponse, gateResponse, unwrap } from "../wire";
import { HttpEngine, columnsBody, columnsPath, columnsResult, createdSchemaId } from "../engine/http";
import { DEFAULT_GATE_OPTIONS, type EnginePort, InstanceLimit, WarehouseGate, autoSuspendUnitMs } from "./gate";

/**
 * ウェアハウスのサイズとContainerのインスタンス種別（仕様書 §6.2。計画1A-03のステップ3）。Budget DO の許可リストの中から
 * 選ぶ（新しい費用を増やさない。最終的な対応は計画1A-03のステップ4で見直す）。`standard-4` は Budget DO が
 * `ALLOW_LARGE_INSTANCE=1` のときだけ許すので、それ以外では MEDIUM の起動が WAREHOUSE_SIZE_NOT_AVAILABLE になる。
 */
export const INSTANCE_TYPES: Readonly<Record<string, string>> = {
  XSMALL: "lite",
  SMALL: "standard-1",
  MEDIUM: "standard-4",
};

/**
 * サイズごとのContainerのDOの名前。1つのDOが持てるContainerは1つなので、サイズごとに別のDOにする（仕様書 §6.2）。
 * Budget DO もこの名前で稼働を数えるので、サイズの変更中の2つのインスタンスは別の稼働になる。
 */
export function instanceName(warehouse: string, size: string): string {
  return `${warehouse}@${size}`;
}

/** ContainerのDOで、ウェアハウスのサイズごとのインスタンスを動かす。 */
export function containerEngine(env: Env, warehouse: string): EnginePort {
  const stub = (size: string) => env.ENGINE.get(env.ENGINE.idFromName(instanceName(warehouse, size)));
  const headers = (size: string) => ({
    "x-shirokuma-warehouse": encodeHeaderName(instanceName(warehouse, size)),
    "content-type": "application/json",
  });
  return {
    ensureRunning: async (size) => {
      const type = INSTANCE_TYPES[size];
      if (type === undefined) throw edgeError("WAREHOUSE_SIZE_NOT_AVAILABLE", `Warehouse size ${size} is not available.`);
      const r = await stub(size).fetch(`http://warehouse/_control/start?size=${type}`, { method: "POST", headers: headers(size) });
      if (r.ok) return;
      const text = await r.text();
      let reason: unknown;
      try {
        reason = (JSON.parse(text) as { reason?: unknown }).reason;
      } catch {
        reason = undefined;
      }
      // Budget DO の判断（apps/warehouse の budget.ts）。許されないインスタンス種別は、このサイズが使えない。
      if (reason === "instance_type_not_allowed") {
        throw edgeError("WAREHOUSE_SIZE_NOT_AVAILABLE", `Warehouse size ${size} is not available.`);
      }
      if (reason === "concurrency_limit") throw new InstanceLimit(text);
      throw edgeError("WAREHOUSE_SUSPENDED", `the warehouse could not start: ${text}`);
    },
    stop: async (size) => {
      const r = await stub(size).fetch("http://warehouse/_control/stop", { method: "POST", headers: headers(size) });
      if (!r.ok) throw edgeError("INTERNAL_ERROR", `the warehouse could not stop: ${await r.text()}`);
    },
    cancel: async (size, queryId) => {
      const r = await stub(size).fetch(`http://warehouse/engine/v1/statements/${encodeURIComponent(queryId)}/cancel`, {
        method: "POST",
        headers: headers(size),
      });
      // 409はContainerが動いていない（実行中の文はない）。
      if (!r.ok && r.status !== 409) {
        throw edgeError("INTERNAL_ERROR", `the engine could not cancel the statement: ${await r.text()}`);
      }
    },
    execute: (size, request: WarehouseRequest) =>
      stub(size).fetch("http://warehouse/engine/v1/statements", {
        method: "POST",
        headers: headers(size),
        body: JSON.stringify(request),
      }),
  };
}
/** alarmで門を作り直すための、このDOのウェアハウスの名前。 */
const NAME_KEY = "warehouse";

export class WarehouseGateDO extends DurableObject<Env> {
  private gate: WarehouseGate | undefined;

  private async open(warehouse: string): Promise<WarehouseGate> {
    if (this.gate !== undefined) return this.gate;
    await this.ctx.storage.put(NAME_KEY, warehouse);
    const env = this.env;
    const storage = this.ctx.storage;
    const unit = autoSuspendUnitMs(env.DEV_WAREHOUSE_SECOND_MS);
    this.gate = new WarehouseGate(
      coreModule,
      warehouse,
      {
        sync: async (after, limit) => unwrap(await accountStub(env).sync(after, limit)),
        warehouse: async (name) => unwrap(await accountStub(env).warehouse(name)),
        warehouseEvent: async (id, event, gate) => unwrap(await accountStub(env).warehouseEvent(id, event, gate)),
        instanceStart: async (instance, size, replaces) =>
          unwrap(await accountStub(env).instanceStart(instance, size, replaces)),
        instanceStop: async (instance) => {
          unwrap(await accountStub(env).instanceStop(instance));
        },
        gateInstanceStop: async (gate, size) => {
          unwrap(await accountStub(env).gateInstanceStop(gate, size));
        },
        instanceRenew: async () => unwrap(await accountStub(env).instanceRenew()),
        storageAdded: async (bytes) => {
          unwrap(await accountStub(env).storageAdded(bytes));
        },
      },
      env.ENGINE_URL !== undefined && env.ENGINE_URL !== ""
        ? // 開発用: 手元のネイティブ版のエンジンにつなぐ（計画09の契約テスト）。
          new HttpEngine(env.ENGINE_URL)
        : containerEngine(env, warehouse),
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

  /** `ALTER WAREHOUSE ... ABORT ALL QUERIES`: 実行中とキューの文を中断する（Account DO が呼ぶ）。 */
  async abort(warehouse: string, id?: string, current = true): Promise<Outcome<null>> {
    return capture(async () => {
      await (await this.open(warehouse)).abortAll(id, current);
      return null;
    });
  }

  /** CREATE TABLE のIceberg側の作成。文と同じく、自動起動し、終わるまで枠を持つ（Account DO から呼ぶ）。 */
  async createTable(warehouse: string, pending: PendingTable): Promise<Outcome<number | undefined>> {
    return capture(async () =>
      (await this.open(warehouse)).use(async (size) => {
        const dev = this.devEngine();
        if (dev !== undefined) return dev.createTable(pending);
        const res = await this.engineFetch(warehouse, size, "v1/tables", {
          namespace: pending.namespace,
          table: pending.physical,
          columns: pending.columns,
          operation_id: pending.operation,
          child_id: 0,
        });
        if (!res.ok) throw edgeError("INTERNAL_ERROR", `the engine could not create the table: ${await res.text()}`);
        return createdSchemaId(await res.json());
      }),
    );
  }

  /** 列の変更のIcebergへのコミット。テーブルの作成と同じく、枠を持って行う。 */
  async alterColumns(warehouse: string, pending: PendingColumns): Promise<Outcome<ColumnChangeResult>> {
    return capture(async () =>
      (await this.open(warehouse)).use(async (size) => {
        const dev = this.devEngine();
        if (dev !== undefined) return dev.alterColumns(pending);
        return columnsResult(await this.engineFetch(warehouse, size, columnsPath(pending), JSON.parse(columnsBody(pending))));
      }),
    );
  }

  /** 開発用の共有のエンジン（ENGINE_URL）。 */
  private devEngine(): HttpEngine | undefined {
    return this.env.ENGINE_URL !== undefined && this.env.ENGINE_URL !== "" ? new HttpEngine(this.env.ENGINE_URL) : undefined;
  }

  /** そのサイズのContainerのDOのエンジンのAPIに送る（起動は門の use で済ませてある）。 */
  private engineFetch(warehouse: string, size: string, path: string, body: unknown): Promise<Response> {
    const name = instanceName(warehouse, size);
    const engine = this.env.ENGINE.get(this.env.ENGINE.idFromName(name));
    const headers = { "x-shirokuma-warehouse": encodeHeaderName(name), "content-type": "application/json" };
    return engine.fetch(`http://warehouse/engine/${path}`, { method: "POST", headers, body: JSON.stringify(body) });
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
