import { insertReply } from "../engine/http";
// ウェアハウスのDO（計画07の門）。ウェアハウスごとに1つで、オブジェクトIDで引く（改名の後も同じDO。計画1A-03の
// ステップ5）。文のキュー・認可の確定・エンジンへの送信と、実体の起動・
// 停止（計画1A-03。gate.ts の冒頭）を行う。Containerの起動・停止と費用の抑制は、apps/warehouse の Warehouse DO
// （計画06b）に任せる（ENGINE）。自動停止のタイマーはDOのalarmで、DOが作り直されても残る。
import { recoveryProof } from "../engine/http";
import type { DataIntent } from "../core/types";
import { firstPage, readPage, type PageObjects } from "../query/store";
import { DurableObject } from "cloudflare:workers";
import coreModule from "../../wasm/core.wasm";
import type { BoundQuery, Capability, ColumnChangeResult, CreateProof, InsertExecution, PendingColumns, PendingTable, QueryResult, WarehouseRequest } from "../core/types";
import { type StatementActor, CoreFailure, edgeError } from "../core/wasm";
import type { Env } from "../env";
import { accountStub, placementHint, stubOf, whereAmI } from "../placement";
import {
  MAINTENANCE_FROZEN_MESSAGE,
  assertMaintenanceOpen,
  isMaintenanceFrozen,
  maintenanceFrozenFailure,
  maintenanceFrozenResponse,
} from "../freeze";
import { type Outcome, capture, encodeHeaderName, errorResponse, unwrap } from "../wire";
import { HttpEngine, columnsBody, columnsPath, columnsResult, createLookup, createdProof, createdSchemaId, engineFailure, mappingPinsMatch, streamSourceProof } from "../engine/http";
import { limitsFromEnv } from "../account/service";
import { isDeadline } from "../mcp/deadline";
import { aiSourceProof } from "../ai/source-proof";
import { bytesToBase64 } from "../account/export";
import { DEFAULT_GATE_OPTIONS, type EnginePort, InstanceLimit, WarehouseGate, autoSuspendUnitMs } from "./gate";
import { POOL_SIZE, type PoolEngine, type PoolPort, type PoolSlot, type PoolState, WarmPool } from "./pool";

/** 待機プールの状態（WarmPoolDO のストレージ）。 */
const POOL_STATE_KEY = "pool";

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
 * サイズごとのContainerのDOの名前（`<オブジェクトID>@<サイズ>`）。1つのDOが持てるContainerは1つなので、サイズごとに
 * 別のDOにする（仕様書 §6.2）。Budget DO もこの名前で稼働を数えるので、サイズの変更中の2つのインスタンスは別の稼働に
 * なる。改名の後も同じDO、置き換えたウェアハウスは別のDO。
 */
export function instanceName(warehouse: string, size: string): string {
  return `${warehouse}@${size}`;
}

/** 待機プールから引き取ったサイズの、ContainerのDOの名前（門のDOのストレージ。DOが作り直されても止められるように）。 */
const ROUTES_KEY = "routes";

/** ContainerのDOのエンジン。`target` は、そのサイズの要求を送るContainerのDOの名前。 */
export type ContainerEngine = EnginePort & { target(size: string): Promise<string> };

/**
 * ContainerのDOで、ウェアハウスのサイズごとのインスタンスを動かす。待機プールから引き取ったサイズ（adopt）は、止めるまで
 * プールのContainerのDOへ送る（その対応は `storage` に残す）。
 */
export function containerEngine(
  env: Env,
  warehouse: string,
  storage?: DurableObjectStorage,
  /** ContainerのDOの配置のヒント（門と同じ地域。placement.ts）。 */
  locationHint: () => Promise<DurableObjectLocationHint | undefined> = async () => undefined,
): ContainerEngine {
  const routes = new Map<string, string>();
  let loaded: Promise<void> | undefined;
  const load = (): Promise<void> =>
    (loaded ??= (async () => {
      const saved = await storage?.get<Record<string, string>>(ROUTES_KEY);
      for (const [size, name] of Object.entries(saved ?? {})) routes.set(size, name);
    })());
  const save = async (): Promise<void> => {
    if (routes.size === 0) await storage?.delete(ROUTES_KEY);
    else await storage?.put(ROUTES_KEY, Object.fromEntries(routes));
  };
  const target = async (size: string): Promise<string> => {
    await load();
    return routes.get(size) ?? instanceName(warehouse, size);
  };
  const call = async (size: string, path: string, body?: string): Promise<Response> => {
    const name = await target(size);
    return stubOf(env.ENGINE, name, await locationHint()).fetch(`http://warehouse${path}`, {
      method: "POST",
      headers: { "x-shirokuma-warehouse": encodeHeaderName(name), "content-type": "application/json" },
      ...(body === undefined ? {} : { body }),
    });
  };
  return {
    target,
    ensureRunning: async (size) => {
      if (isMaintenanceFrozen(env)) throw maintenanceFrozenFailure();
      const type = INSTANCE_TYPES[size];
      if (type === undefined) throw edgeError("WAREHOUSE_SIZE_NOT_AVAILABLE", `Warehouse size ${size} is not available.`);
      const r = await call(size, `/_control/start?size=${type}`);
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
      const r = await call(size, "/_control/stop");
      if (!r.ok) throw edgeError("INTERNAL_ERROR", `the warehouse could not stop: ${await r.text()}`);
      // 引き取った実体を止めたら、次はこのウェアハウスのContainerのDOで起動する。
      if (routes.delete(size)) await save();
    },
    checkMappingPins: async (size, pins) => mappingPinsMatch(await call(size, "/engine/v1/query-results/check-mappings", pins)),
    profile: async (size, queryId) => {
      const r = await call(size, `/engine/v1/profiles/${encodeURIComponent(queryId)}`);
      return r.ok ? await r.text() : null;
    },
    cancel: async (size, queryId, reason) => {
      const query = reason === "monitor" ? "?reason=monitor" : "";
      const r = await call(size, `/engine/v1/statements/${encodeURIComponent(queryId)}/cancel${query}`);
      // 409はContainerが動いていない（実行中の文はない）。
      if (!r.ok && r.status !== 409) {
        throw edgeError("INTERNAL_ERROR", `the engine could not cancel the statement: ${await r.text()}`);
      }
    },
    execute: (size, request: WarehouseRequest) => call(size, "/engine/v1/statements", JSON.stringify(request)),
    isRunning: async (size) => {
      const r = await call(size, "/_control/status");
      if (!r.ok) throw edgeError("INTERNAL_ERROR", `the warehouse status is unavailable: ${await r.text()}`);
      return ((await r.json()) as { running?: unknown }).running === true;
    },
    adopt: async (size, slot) => {
      if (isMaintenanceFrozen(env)) throw maintenanceFrozenFailure();
      await load();
      routes.set(size, slot);
      await save();
    },
  };
}

/** 待機プールの実体（プールのスロットの名前のContainerのDO。名前に `@` がないので、ウェアハウスのDOと重ならない）。 */
export function containerPoolEngine(
  env: Env,
  locationHint: () => Promise<DurableObjectLocationHint | undefined> = async () => undefined,
): PoolEngine {
  const call = async (slot: string, path: string, method = "POST") =>
    stubOf(env.ENGINE, slot, await locationHint()).fetch(`http://warehouse${path}`, {
      method,
      headers: { "x-shirokuma-warehouse": encodeHeaderName(slot) },
    });
  return {
    start: async (slot) => {
      if (isMaintenanceFrozen(env)) throw maintenanceFrozenFailure();
      const r = await call(slot, `/_control/start?size=${INSTANCE_TYPES[POOL_SIZE]}`);
      if (!r.ok) throw new Error(`the warm pool instance could not start: ${await r.text()}`);
    },
    stop: async (slot) => {
      const r = await call(slot, "/_control/stop");
      if (!r.ok) throw new Error(`the warm pool instance could not stop: ${await r.text()}`);
    },
    // エンジンへの要求（ContainerのDOのアイドル停止を数え直させる）。止まっていれば409。
    alive: async (slot) => (await call(slot, "/engine/healthz", "GET")).ok,
  };
}

/** `WARM_POOL_SIZE`（読めなければ0。上限の値の誤りは Account DO が起動のときに知らせる）。 */
export function warmPoolSize(env: Env): number {
  try {
    return limitsFromEnv(env).warm_pool;
  } catch {
    return 0;
  }
}

/** 待機プールのDOの名前（アカウントで1つ）。 */
const POOL_DO_NAME = "pool";
/** 待機プールへの問い合わせを待つ時間。答えなければプールを使わずに起動する。 */
const POOL_TIMEOUT_MS = 5_000;

function timeout<T>(p: Promise<T>, ms: number): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  return Promise.race([
    p,
    new Promise<T>((_, reject) => {
      timer = setTimeout(() => reject(new Error("timed out")), ms);
    }),
  ]).finally(() => clearTimeout(timer));
}

/** 待機プールのDO（門と同じ地域に置く。placement.ts）。 */
async function poolStub(env: Env): Promise<DurableObjectStub<WarmPoolDO>> {
  return stubOf(env.WARM_POOL, POOL_DO_NAME, await placementHint(env));
}

/** 門から見た待機プール（`WARM_POOL_SIZE` が0なら持たない）。 */
function poolPort(env: Env): PoolPort | undefined {
  if (warmPoolSize(env) === 0) return undefined;
  return {
    claim: (size) =>
      isMaintenanceFrozen(env)
        ? Promise.resolve(null)
        : timeout(poolStub(env).then((p) => p.claim(size)), POOL_TIMEOUT_MS),
    yield: () => timeout(poolStub(env).then((p) => p.yield()), POOL_TIMEOUT_MS),
  };
}

/** 凍結中は実体の起動・待機プールからの引き取りだけを止める。停止・中断・照会は通す。 */
function freezeAwareEngine(engine: EnginePort, frozen: () => boolean): EnginePort {
  return {
    ensureRunning: async (size) => {
      if (frozen()) throw maintenanceFrozenFailure();
      await engine.ensureRunning(size);
    },
    stop: (size) => engine.stop(size),
    execute: (size, request) => engine.execute(size, request),
    checkMappingPins: (size, pins) => engine.checkMappingPins(size, pins),
    cancel: (size, queryId, reason) => engine.cancel(size, queryId, reason),
    ...(engine.profile === undefined ? {} : { profile: (size, queryId) => engine.profile!(size, queryId) }),
    ...(engine.adopt === undefined
      ? {}
      : {
          adopt: async (size: string, slot: string) => {
            if (frozen()) throw maintenanceFrozenFailure();
            await engine.adopt!(size, slot);
          },
        }),
    ...(engine.isRunning === undefined ? {} : { isRunning: (size) => engine.isRunning!(size) }),
  };
}

/**
 * 待機プール（pool.ts）。アカウントで1つ。待機中の実体を起動・確かめ・補充し、門に引き取らせる。判断はalarmで行う
 * （待機中の実体があれば30秒ごと。ContainerのDOのアイドル停止より短い）。
 */
export class WarmPoolDO extends DurableObject<Env> {
  private pool: WarmPool | undefined;

  private get warm(): WarmPool {
    if (this.pool !== undefined) return this.pool;
    const env = this.env;
    const storage = this.ctx.storage;
    const ask = <T>(f: () => Promise<Outcome<T>>): Promise<T> => timeout(f().then(unwrap), POOL_TIMEOUT_MS);
    this.pool = new WarmPool(
      warmPoolSize(env),
      {
        instanceStart: (instance, size) => {
          if (isMaintenanceFrozen(env)) {
            return Promise.resolve({
              granted: false as const,
              limit: "resource_monitor" as const,
              message: MAINTENANCE_FROZEN_MESSAGE,
            });
          }
          return ask(() => accountStub(env).instanceStart(instance, size));
        },
        instanceStop: async (instance) => {
          await ask(() => accountStub(env).instanceStop(instance));
        },
        instanceRenew: () => ask(() => accountStub(env).instanceRenew()),
      },
      containerPoolEngine(env, () => placementHint(env)),
      {
        load: () => storage.get<PoolState>(POOL_STATE_KEY),
        save: (state) => storage.put(POOL_STATE_KEY, state),
      },
      {
        set: (at) => void storage.setAlarm(at),
        clear: () => void storage.deleteAlarm(),
      },
    );
    return this.pool;
  }

  async claim(size: string): Promise<PoolSlot | null> {
    if (isMaintenanceFrozen(this.env)) return null;
    return this.warm.claim(size);
  }

  async yield(): Promise<boolean> {
    // 枠を空けるための停止は凍結中も通す。
    return this.warm.yield();
  }

  /** 補充を始める（門のDOが作られたとき）。凍結中は新しい実体を起動しない。 */
  async fill(): Promise<void> {
    if (isMaintenanceFrozen(this.env)) return;
    this.warm.kick();
  }

  override async alarm(): Promise<void> {
    if (isMaintenanceFrozen(this.env)) {
      // 凍結中は補充しない。待機中の実体だけを止めておく（止めきれなかった分は再開後に再試行）。
      // 最初の yield で保存したプールの状態を読み込む。
      await this.warm.yield();
      while (this.warm.readyCount() > 0) {
        const before = this.warm.readyCount();
        await this.warm.yield();
        if (this.warm.readyCount() >= before) break;
      }
      return;
    }
    await this.warm.tick();
  }
}

/**
 * alarmで門を作り直すための、このDOのウェアハウスのオブジェクトID（計画1A-03のステップ5より前に名前で引いていた門では
 * 名前。その門は Account DO に知らないウェアハウスと答えられ、自分の実体を止める）。
 */
const NAME_KEY = "warehouse";

export class WarehouseGateDO extends DurableObject<Env> {
  private gate: WarehouseGate | undefined;
  private container: ContainerEngine | undefined;

  private async open(warehouse: string): Promise<WarehouseGate> {
    if (this.gate !== undefined) return this.gate;
    await this.ctx.storage.put(NAME_KEY, warehouse);
    const env = this.env;
    const storage = this.ctx.storage;
    const unit = autoSuspendUnitMs(env.DEV_WAREHOUSE_SECOND_MS);
    const dev = env.ENGINE_URL !== undefined && env.ENGINE_URL !== "";
    if (!dev) this.container = containerEngine(env, warehouse, storage, () => placementHint(env));
    // 待機プールは、Containerを動かすときだけ使う（開発用の共有のエンジンには実体がない）。
    const pool = dev ? undefined : poolPort(env);
    // 補充を始めさせる（待機プールは、それからは自分のalarmで保つ）。凍結中は補充しない。
    if (pool !== undefined && !isMaintenanceFrozen(env)) void poolStub(env).then((p) => p.fill()).catch(() => undefined);
    this.gate = new WarehouseGate(
      coreModule,
      warehouse,
      {
        auditNamespace: () => accountStub(env).auditNamespace(),
        ...(env.GC_ENGINE_URL ? {
          readLease: async (id: string, active: boolean, owner?: string) =>
            unwrap(await accountStub(env).readLease(id, active, owner)),
          // The shared development server has no physical stop operation.
          ...(!dev ? { pendingReads: async (owner: string) => unwrap(await accountStub(env).pendingReads(owner)) } : {}),
        } : {}),
        reserveSequences: async ids => unwrap(await accountStub(env).reserveSequences(ids)) as import("../core/types").SequenceRanges,
        sync: async (after, limit) => unwrap(await accountStub(env).sync(after, limit)),
        warehouse: async (id) => unwrap(await accountStub(env).warehouse(id)),
        warehouseEvent: async (id, event, gate) => unwrap(await accountStub(env).warehouseEvent(id, event, gate)),
        instanceStart: async (instance, size, replaces) => {
          if (isMaintenanceFrozen(env)) {
            return { granted: false as const, limit: "resource_monitor" as const, message: MAINTENANCE_FROZEN_MESSAGE };
          }
          return unwrap(await accountStub(env).instanceStart(instance, size, replaces));
        },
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
      freezeAwareEngine(
        this.container ??
          // 開発用: 手元のネイティブ版のエンジンにつなぐ（計画09の契約テスト）。
          new HttpEngine(env.ENGINE_URL ?? ""),
        () => isMaintenanceFrozen(env),
      ),
      { ...DEFAULT_GATE_OPTIONS, ...(unit === undefined ? {} : { autoSuspendUnitMs: unit }) },
      {
        set: (at) => void storage.setAlarm(at),
        clear: () => void storage.deleteAlarm(),
      },
      Date.now,
      pool,
    );
    return this.gate;
  }

  /** 自動停止（gate.ts）。DOが作り直された後は、保存したオブジェクトIDで門を作り直す。 */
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

  /** `ALTER WAREHOUSE ... ABORT ALL QUERIES` と Resource Monitor の即時停止（Account DO が呼ぶ）。 */
  async abort(warehouse: string, reason?: "abort" | "monitor"): Promise<Outcome<null>> {
    return capture(async () => {
      await (await this.open(warehouse)).abortAll(undefined, reason);
      return null;
    });
  }

  /** CREATE TABLE のIceberg側の作成。文と同じく、自動起動し、終わるまで枠を持つ（Account DO から呼ぶ）。 */
  async createTable(warehouse: string, pending: PendingTable): Promise<Outcome<CreateProof | number | undefined>> {
    return capture(async () => {
      assertMaintenanceOpen(this.env);
      return (await this.open(warehouse)).use(async (size) => {
        const dev = this.devEngine();
        if (dev !== undefined) return dev.createTable(pending);
        const res = await this.engineFetch(size, "v1/tables", {
          namespace: pending.namespace,
          table: pending.physical,
          columns: pending.columns,
          row_identity: pending.row_identity,
          operation_id: pending.operation,
          child_id: 0,
        });
        if (!res.ok) {
          const text = await res.text();
          throw engineFailure(res, text, "The engine could not create the table.");
        }
        const body = await res.json() as { table_uuid?: unknown; schema_id?: unknown } | null;
        if (
          typeof body?.table_uuid === "string" &&
          /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i.test(body.table_uuid) &&
          typeof body.schema_id === "number" &&
          Number.isInteger(body.schema_id) && body.schema_id >= 0
        ) {
          return { table_uuid: body.table_uuid, schema_id: body.schema_id };
        }
        return createdSchemaId(body);
      });
    });
  }

  async findCreated(warehouse: string, pending: PendingTable) {
    return capture(async () => {
      assertMaintenanceOpen(this.env);
      return (await this.open(warehouse)).use(async (size) => {
        const dev = this.devEngine();
        if (dev) return dev.findCreated(pending);
        return createdProof(await this.engineFetch(size, "v1/tables/find-created", createLookup(pending)));
      });
    });
  }

  /** 列の変更のIcebergへのコミット。テーブルの作成と同じく、枠を持って行う。 */
  async alterColumns(warehouse: string, pending: PendingColumns): Promise<Outcome<ColumnChangeResult>> {
    return capture(async () => {
      assertMaintenanceOpen(this.env);
      return (await this.open(warehouse)).use(async (size) => {
        const dev = this.devEngine();
        if (dev !== undefined) return dev.alterColumns(pending);
        return columnsResult(await this.engineFetch(size, columnsPath(pending), JSON.parse(columnsBody(pending))));
      });
    });
  }

  /** Stream の元表の確定済みの版（CREATE STREAM の公開前）。 */
  async streamSource(warehouse: string, request: { namespace: string; table: string }) {
    return capture(async () => {
      assertMaintenanceOpen(this.env);
      return (await this.open(warehouse)).use(async (size) => {
        const dev = this.devEngine();
        if (dev !== undefined) return dev.streamSource(request);
        return streamSourceProof(await this.engineFetch(size, "v1/streams/inspect", request));
      });
    });
  }

  async insertStep(warehouse: string, request: import("../core/types").InsertEngineRequest, execution?: import("../core/types").InsertExecution): Promise<Outcome<string>> {
    return capture(async () => {
      assertMaintenanceOpen(this.env);
      return (await this.open(warehouse)).useInsert(request, execution, async (size, input) => {
        const dev = this.devEngine();
        if (dev) return dev.insertStep(input);
        return insertReply(await this.engineFetch(size, "v1/operations/insert", input));
      });
    });
  }

  async reconcileData(warehouse: string, intent: DataIntent): Promise<Outcome<string>> {
    return capture(async () => {
      assertMaintenanceOpen(this.env);
      return (await this.open(warehouse)).use(async (size) => {
        const dev = this.devEngine();
        if (dev) return dev.reconcileData(intent);
        return recoveryProof(await this.engineFetch(size, "v1/operations/reconcile", intent));
      });
    });
  }

  /** Execute a fully bound read statement for COPY INTO @stage / direct stage SELECT. */
  async executeQuery(
    warehouse: string,
    query: BoundQuery,
    execution?: InsertExecution,
  ): Promise<Outcome<QueryResult>> {
    return capture(async () => {
      assertMaintenanceOpen(this.env);
      if (!execution) throw edgeError("INTERNAL_ERROR", "Missing query execution context.");
      const gate = await this.open(warehouse);
      const r = await gate.executeBoundQuery(query.session, query.sql, execution.queryId, {
        ...(query.allowed ? { allowed: query.allowed } : {}),
        ...(query.actor ? { actor: query.actor } : {}),
        ...(query.startedMs !== undefined ? { startedMs: query.startedMs } : {}),
        ...(query.stageAccess ? { stageAccess: query.stageAccess } : {}),
        ...(query.deadlineMs !== undefined ? { deadlineMs: query.deadlineMs } : {}),
        ...(query.ml === undefined ? {} : { ml: query.ml }),
      });
      if (r.kind === "redirect") return r;
      if (r.kind !== "engine") throw edgeError("INTERNAL_ERROR", "Unexpected query result.");
      const res = r.response;
      if (!res.ok) {
        const text = await res.text();
        throw engineFailure(res, text);
      }
      const bytes = new Uint8Array(await res.arrayBuffer());
      return {
        kind: "arrow" as const,
        arrow: bytesToBase64(bytes),
        ...(r.profile ? { profile: r.profile } : {}),
        authorization: r.request.result_authorization ? JSON.stringify(r.request.result_authorization) : null,
        aiProof: aiSourceProof(r.request),
        mappingPins: res.headers.get("x-shirokuma-internal-mapping-pins"),
        contentType: res.headers.get("content-type"),
        mlMarker: res.headers.get("x-shirokuma-internal-ml"),
      };
    });
  }

  /** 開発用の共有のエンジン（ENGINE_URL）。 */
  private devEngine(): HttpEngine | undefined {
    return this.env.ENGINE_URL !== undefined && this.env.ENGINE_URL !== "" ? new HttpEngine(this.env.ENGINE_URL) : undefined;
  }

  /** そのサイズのContainerのDOのエンジンのAPIに送る（起動は門の use で済ませてある。引き取った実体ならそちらへ）。 */
  private async engineFetch(size: string, path: string, body: unknown): Promise<Response> {
    if (this.container === undefined) throw edgeError("INTERNAL_ERROR", "the warehouse has no container engine");
    const name = await this.container.target(size);
    const engine = stubOf(this.env.ENGINE, name, await placementHint(this.env));
    const headers = { "x-shirokuma-warehouse": encodeHeaderName(name), "content-type": "application/json" };
    return engine.fetch(`http://warehouse/engine/${path}`, { method: "POST", headers, body: JSON.stringify(body) });
  }

  async activeQueries(warehouse: string, user: string, operate: boolean, cancel?: string): Promise<Response> {
    return (await this.open(warehouse)).activeQueries(user, operate, cancel);
  }

  override async fetch(request: Request): Promise<Response> {
    // 測定用（計画07【本番】）: このDOの実際の場所。エッジが開発用のときだけ呼ぶ。
    const path = new URL(request.url).pathname;
    if (path === "/placement") return Response.json(await whereAmI());
    // 凍結中は新しい文・ページ取得・プロファイル取得・測定用の照会を門に通さない。
    // 停止のための alarm・abort・reconcile は DO の RPC 側で別に通す。
    if (isMaintenanceFrozen(this.env)) return maintenanceFrozenResponse();
    const objects: PageObjects = {
      put: async (key, bytes) => { await this.env.RESULTS.put(key, new Uint8Array(bytes)); },
      get: async (key) => {
        const object = await this.env.RESULTS.get(key);
        return object ? new Uint8Array(await object.arrayBuffer()) : null;
      },
    };
    const body = (await request.json().catch(() => null)) as {
      pageRows?: number;
      id?: string;
      index?: number;
      warehouse?: unknown;
      session?: unknown;
      sql?: unknown;
      probe?: unknown;
      redirected?: unknown;
      allowed?: unknown;
      actor?: StatementActor;
      queryId?: unknown;
      deadlineMs?: unknown;
    } | null;
    if (body === null || typeof body.warehouse !== "string") {
      return Response.json({ error: "warehouse, session and sql are required" }, { status: 400 });
    }
    try {
      const gate = await this.open(body.warehouse);
      if (path === "/profile") {
        if (typeof body.queryId !== "string") {
          return Response.json({ error: "queryId is required" }, { status: 400 });
        }
        const profile = gate.takeProfile(body.queryId);
        if (profile === null) return Response.json({ error: "profile not found" }, { status: 404 });
        return new Response(profile, { headers: { "content-type": "application/json" } });
      }
      if (typeof body.session !== "string") {
        return Response.json({ error: "warehouse, session and sql are required" }, { status: 400 });
      }
      const session = body.session;
      if (path === "/page" && body.id !== undefined && body.index !== undefined) {
        return await readPage(objects, gate, session, body.id, body.index);
      }
      if (typeof body.sql !== "string") return Response.json({ error: "sql is required" }, { status: 400 });
      if (body.probe === "with" || body.probe === "without") {
        // 測定用（計画07の測定方法）。エッジが開発用のときだけ送る。
        return Response.json({ version: await gate.probe(session, body.sql, body.probe === "with") });
      }
      const allowed = Array.isArray(body.allowed) ? (body.allowed as Capability[]) : undefined;
      if (body.actor !== undefined && (typeof body.actor?.userId !== "string" || typeof body.actor?.role !== "string")) {
        throw edgeError("AUTHORIZATION_UNAVAILABLE", "Invalid session actor.");
      }
      const deadlineMs = isDeadline(body.deadlineMs) ? body.deadlineMs : undefined;
      const result = await gate.submit(session, body.sql, body.redirected === true, allowed, body.actor, objects, body.pageRows, deadlineMs);
      return await firstPage(objects, gate.warehouse, body.sql, result, body.pageRows);
    } catch (e) {
      return errorResponse(e);
    }
  }
}
