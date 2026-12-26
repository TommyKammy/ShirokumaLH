// 3B-03 停止移送: ACCOUNT_MAINTENANCE_FROZEN=1 の入口・Task・門・待機プールの凍結。
import { beforeEach, describe, expect, it, vi } from "vitest";

const taskCalls = vi.hoisted(() => ({ ticks: 0 }));

vi.mock("cloudflare:workers", () => ({
  DurableObject: class {
    protected ctx: unknown;
    protected env: unknown;
    constructor(ctx: unknown, env: unknown) {
      this.ctx = ctx;
      this.env = env;
    }
  },
  WorkflowEntrypoint: class {
    protected ctx: unknown;
    protected env: unknown;
    constructor(ctx: unknown, env: unknown) {
      this.ctx = ctx;
      this.env = env;
    }
  },
}));

vi.mock("../src/placement", () => ({
  accountStub: (env: Record<string, unknown>) => {
    const stub = env.testAccountStub as Record<string, unknown> | undefined;
    if (stub !== undefined) return stub;
    return {
      taskTick: async () => {
        taskCalls.ticks++;
        return { ok: null };
      },
    };
  },
  stubOf: (ns: { get(id: string): unknown }, name: string) => ns.get(name),
  placementHint: async () => undefined,
  whereAmI: async () => ({ colo: null, loc: null }),
}));

import {
  MAINTENANCE_FROZEN_CODE,
  MAINTENANCE_FROZEN_ENV,
  MAINTENANCE_FROZEN_SQLSTATE,
  MAINTENANCE_FROZEN_STATUS,
  assertMaintenanceOpen,
  isMaintenanceFrozen,
  maintenanceFrozenFailure,
  maintenanceFrozenResponse,
  maintenanceFrozenResponseFor,
} from "../src/freeze";
import { TaskWorkflow } from "../src/task-workflow";
import { containerEngine, containerPoolEngine, WarehouseGateDO, WarmPoolDO } from "../src/warehouse/do";
import type { Env } from "../src/env";
import type { Outcome } from "../src/wire";

function fakeStorage(initial: Record<string, unknown> = {}) {
  const values = new Map<string, unknown>(Object.entries(initial));
  const alarms: number[] = [];
  return {
    values,
    alarms,
    get: async (key: string) => values.get(key),
    put: async (key: string, value: unknown) => {
      values.set(key, value);
    },
    delete: async (key: string) => values.delete(key),
    setAlarm: (at: number) => alarms.push(at),
    deleteAlarm: () => alarms.pop(),
  };
}

function fakeEngineNamespace(options: { failFetches?: boolean } = {}) {
  const calls: { name: string; url: string; method: string }[] = [];
  const namespace = {
    idFromName: (name: string) => name,
    get: (name: string) => ({
      fetch: async (input: string | URL | Request, init?: RequestInit) => {
        const request = input instanceof Request ? input : new Request(input, init);
        calls.push({ name, url: request.url, method: request.method });
        if (options.failFetches) return Response.json({ error: "stop failed" }, { status: 500 });
        return Response.json({ running: false });
      },
    }),
  };
  return { namespace, calls };
}

function frozenEnv(extra: Record<string, unknown> = {}): Env {
  return {
    [MAINTENANCE_FROZEN_ENV]: "1",
    ...extra,
  } as unknown as Env;
}

describe("メンテナンス凍結の共通契約", () => {
  it("環境変数が文字列 \"1\" のときだけ凍結する", () => {
    expect(isMaintenanceFrozen({ ACCOUNT_MAINTENANCE_FROZEN: "1" })).toBe(true);
    for (const value of [undefined, null, {}, { ACCOUNT_MAINTENANCE_FROZEN: "0" }, { ACCOUNT_MAINTENANCE_FROZEN: "true" }, { ACCOUNT_MAINTENANCE_FROZEN: 1 }]) {
      expect(isMaintenanceFrozen(value)).toBe(false);
    }
  });

  it("凍結エラーは 503・ACCOUNT_MAINTENANCE_FROZEN・SQLSTATE 57P03", async () => {
    const failure = maintenanceFrozenFailure();
    expect(failure.code).toBe(MAINTENANCE_FROZEN_CODE);
    expect(failure.status).toBe(MAINTENANCE_FROZEN_STATUS);
    expect(failure.sqlstate).toBe(MAINTENANCE_FROZEN_SQLSTATE);
    expect(() => assertMaintenanceOpen({ ACCOUNT_MAINTENANCE_FROZEN: "1" })).toThrow(maintenanceFrozenFailure().message);
    expect(() => assertMaintenanceOpen({ ACCOUNT_MAINTENANCE_FROZEN: "0" })).not.toThrow();
    const response = maintenanceFrozenResponse();
    expect(response.status).toBe(503);
    expect(response.headers.get("cache-control")).toBe("no-store");
    expect(await response.json()).toEqual({
      code: MAINTENANCE_FROZEN_CODE,
      sqlstate: MAINTENANCE_FROZEN_SQLSTATE,
      message: failure.message,
    });
  });

  it("入口は凍結中に /healthz 以外の新しい要求を断り、通常時は通す", async () => {
    const frozen = { ACCOUNT_MAINTENANCE_FROZEN: "1" };
    for (const request of [
      new Request("http://edge/v1/sql", { method: "POST", body: "{}" }),
      new Request("http://edge/v1/sessions", { method: "POST" }),
      new Request("http://edge/api/auth/sign-in/email", { method: "POST" }),
      new Request("http://edge/v1/queries/active"),
      new Request("http://edge/healthz/"),
      new Request("http://edge/healthz", { method: "POST" }),
    ]) {
      const blocked = maintenanceFrozenResponseFor(request, frozen);
      expect(blocked?.status).toBe(503);
      expect(await blocked?.json()).toMatchObject({ code: MAINTENANCE_FROZEN_CODE });
    }
    expect(maintenanceFrozenResponseFor(new Request("http://edge/healthz"), frozen)).toBeNull();
    expect(maintenanceFrozenResponseFor(new Request("http://edge/healthz?probe=1", { method: "HEAD" }), frozen)).toBeNull();
    expect(maintenanceFrozenResponseFor(new Request("http://edge/v1/sql", { method: "POST" }), {})).toBeNull();
  });
});

describe("TaskWorkflow の凍結", () => {
  beforeEach(() => {
    taskCalls.ticks = 0;
  });

  function step() {
    const names: string[] = [];
    const fake = {
      async do(name: string, _options: unknown, callback: () => Promise<unknown>) {
        names.push(name);
        return callback();
      },
    };
    return { names, fake: fake as never };
  }

  it("凍結中は task-tick のステップを作らず taskTick を呼ばない", async () => {
    const workflow = new TaskWorkflow({} as never, frozenEnv());
    const { names, fake } = step();
    const result = await workflow.run({} as never, fake);
    expect(result).toEqual({ skipped: "ACCOUNT_MAINTENANCE_FROZEN" });
    expect(names).toEqual([]);
    expect(taskCalls.ticks).toBe(0);
  });

  it("ステップ実行直前に凍結された再試行でも taskTick を呼ばない", async () => {
    const env = { ACCOUNT_MAINTENANCE_FROZEN: "0" };
    const workflow = new TaskWorkflow({} as never, env as unknown as Env);
    const names: string[] = [];
    const fake = {
      async do(name: string, _options: unknown, callback: () => Promise<unknown>) {
        names.push(name);
        env.ACCOUNT_MAINTENANCE_FROZEN = "1";
        return callback();
      },
    } as never;
    const result = await workflow.run({} as never, fake);
    expect(result).toBeUndefined();
    expect(names).toEqual(["task-tick"]);
    expect(taskCalls.ticks).toBe(0);
  });

  it("通常時は taskTick を呼ぶ", async () => {
    const workflow = new TaskWorkflow({} as never, {} as Env);
    const { names, fake } = step();
    await workflow.run({} as never, fake);
    expect(names).toEqual(["task-tick"]);
    expect(taskCalls.ticks).toBe(1);
  });
});

describe("門と待機プールの起動凍結", () => {
  it("containerEngine は凍結中に起動と引き取りを断り、停止と中断は通す", async () => {
    const { namespace, calls } = fakeEngineNamespace();
    const env = frozenEnv({ ENGINE: namespace });
    const engine = containerEngine(env, "warehouse-1");
    await expect(engine.ensureRunning("XSMALL")).rejects.toMatchObject({ code: MAINTENANCE_FROZEN_CODE });
    await expect(engine.adopt!("XSMALL", "pool-1")).rejects.toMatchObject({ code: MAINTENANCE_FROZEN_CODE });
    expect(calls).toHaveLength(0);
    await engine.stop("XSMALL");
    await engine.cancel("XSMALL", "query-1", "abort");
    expect(calls.map((c) => c.url)).toEqual([
      "http://warehouse/_control/stop",
      "http://warehouse/engine/v1/statements/query-1/cancel",
    ]);
  });

  it("containerEngine は通常時に起動する", async () => {
    const { namespace, calls } = fakeEngineNamespace();
    const engine = containerEngine({ ENGINE: namespace } as unknown as Env, "warehouse-1");
    await engine.ensureRunning("XSMALL");
    expect(calls.map((c) => c.url)).toEqual(["http://warehouse/_control/start?size=lite"]);
  });

  it("containerPoolEngine は凍結中に起動を断り、停止と生存確認は通す", async () => {
    const { namespace, calls } = fakeEngineNamespace();
    const env = frozenEnv({ ENGINE: namespace });
    const engine = containerPoolEngine(env);
    await expect(engine.start("pool-1")).rejects.toMatchObject({ code: MAINTENANCE_FROZEN_CODE });
    expect(calls).toHaveLength(0);
    expect(await engine.alive("pool-1")).toBe(true);
    await engine.stop("pool-1");
    expect(calls.map((c) => c.url)).toEqual([
      "http://warehouse/engine/healthz",
      "http://warehouse/_control/stop",
    ]);
  });

  it("WarmPoolDO は凍結中に claim・fill・alarm で新しい実体を起動しない", async () => {
    const { namespace, calls } = fakeEngineNamespace();
    const storage = fakeStorage();
    const stopped: string[] = [];
    const started = vi.fn();
    const env = frozenEnv({
      WARM_POOL_SIZE: "1",
      ENGINE: namespace,
      testAccountStub: {
        instanceStart: started,
        instanceStop: async (instance: string) => {
          stopped.push(instance);
        },
        instanceRenew: async () => ({ granted: true, renew_at: null }),
      },
    });
    const pool = new WarmPoolDO({ storage } as never, env);
    expect(await pool.claim("XSMALL")).toBeNull();
    await pool.fill();
    await pool.alarm();
    expect(started).not.toHaveBeenCalled();
    expect(calls).toHaveLength(0);
    expect(stopped).toEqual([]);
  });

  it("WarmPoolDO は凍結中の alarm で待機中の実体だけを止め、補充しない", async () => {
    const { namespace, calls } = fakeEngineNamespace();
    const storage = fakeStorage({
      pool: {
        next: 2,
        ready: ["pool-1"],
        since: { "pool-1": 0 },
        starting: [],
        dying: [],
        stale: [],
        claimed: [],
        holdUntil: 0,
      },
    });
    const stopped: string[] = [];
    const started = vi.fn();
    const env = frozenEnv({
      WARM_POOL_SIZE: "1",
      ENGINE: namespace,
      testAccountStub: {
        instanceStart: started,
        instanceStop: async (instance: string) => {
          stopped.push(instance);
        },
        instanceRenew: async () => ({ granted: true, renew_at: null }),
      },
    });
    const pool = new WarmPoolDO({ storage } as never, env);
    await pool.alarm();
    expect(started).not.toHaveBeenCalled();
    expect(calls.map((c) => c.url)).toEqual(["http://warehouse/_control/stop"]);
    expect(stopped).toEqual(["pool-1@XSMALL@"]);
    expect((storage.values.get("pool") as { ready: string[] }).ready).toEqual([]);
  });

  it("WarehouseGateDO は凍結中に入口と新しい実行 RPC を断り、門の状態を触らない", async () => {
    const storage = fakeStorage();
    const env = frozenEnv({
      testAccountStub: {
        instanceStart: vi.fn(),
      },
    });
    const gate = new WarehouseGateDO({ storage } as never, env);
    for (const request of [
      new Request("http://gate/submit", { method: "POST", body: JSON.stringify({ warehouse: "w", session: "s", sql: "SELECT 1" }) }),
      new Request("http://gate/page", { method: "POST", body: JSON.stringify({ warehouse: "w", session: "s", id: "i", index: 0 }) }),
      new Request("http://gate/profile", { method: "POST", body: JSON.stringify({ warehouse: "w", queryId: "q" }) }),
    ]) {
      const res = await gate.fetch(request);
      expect(res.status).toBe(503);
      expect(await res.json()).toMatchObject({ code: MAINTENANCE_FROZEN_CODE });
    }
    const outcomes = await Promise.all([
      gate.createTable("w", {} as never),
      gate.findCreated("w", {} as never),
      gate.alterColumns("w", {} as never),
      gate.streamSource("w", { namespace: "n", table: "t" }),
      gate.insertStep("w", {} as never, undefined),
      gate.reconcileData("w", {} as never),
      gate.executeQuery("w", {} as never, undefined),
    ]);
    for (const outcome of outcomes as Outcome<unknown>[]) {
      expect(outcome).toMatchObject({ error: { code: MAINTENANCE_FROZEN_CODE } });
    }
    expect(storage.values.size).toBe(0);
    // 停止側の alarm は凍結中も呼べる（保存された門がなければ何もしない）。
    await expect(gate.alarm()).resolves.toBeUndefined();
  });
});
