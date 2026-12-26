// 3B-01 / ADR-0003: ACCOUNT_MAINTENANCE_FROZEN=1 のとき、定期のGC・Task Workflowを起動せず、
// 再試行中のGC WorkflowもAccountの回収を呼ばずに終える。
import { beforeEach, describe, expect, it, vi } from "vitest";

const collectCalls = vi.hoisted(() => ({ count: 0 }));

vi.mock("cloudflare:workers", () => ({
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
  accountStub: () => ({
    collect: async () => {
      collectCalls.count++;
      return {
        roots: [],
        storage_bytes: "0",
        expired: 0,
        unregistered: 0,
        deleted: 0,
        deferred: 0,
      };
    },
  }),
}));

import type { Env } from "../src/env";
import { CollectionWorkflow, scheduled } from "../src/gc-workflow";

function env(overrides: Record<string, unknown> = {}) {
  const gc = { create: vi.fn(async () => ({ id: "gc" })) };
  const task = { create: vi.fn(async () => ({ id: "task" })) };
  return {
    gc,
    task,
    value: {
      GC_ENGINE_URL: "https://account-maintenance.invalid",
      GC_WORKFLOW: gc,
      TASK_WORKFLOW: task,
      ...overrides,
    } as unknown as Env,
  };
}

const event = (cron: string) => ({ cron }) as ScheduledController;

describe("CollectionWorkflow の凍結と再試行", () => {
  beforeEach(() => {
    collectCalls.count = 0;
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

  it("凍結中はcollectステップを作らず、Accountの回収を呼ばない", async () => {
    const env = { ACCOUNT_MAINTENANCE_FROZEN: "1" } as unknown as Env;
    const workflow = new CollectionWorkflow({} as never, env);
    const { names, fake } = step();
    const result = await workflow.run({} as never, fake);
    expect(result).toEqual({ skipped: "ACCOUNT_MAINTENANCE_FROZEN" });
    expect(names).toEqual([]);
    expect(collectCalls.count).toBe(0);
  });

  it("再試行のステップ開始直前に凍結された場合も、Accountの回収を呼ばない", async () => {
    const env = { ACCOUNT_MAINTENANCE_FROZEN: "0" } as unknown as Env & { ACCOUNT_MAINTENANCE_FROZEN: string };
    const workflow = new CollectionWorkflow({} as never, env);
    const names: string[] = [];
    const fake = {
      async do(name: string, _options: unknown, callback: () => Promise<unknown>) {
        names.push(name);
        env.ACCOUNT_MAINTENANCE_FROZEN = "1";
        return callback();
      },
    } as never;
    await workflow.run({} as never, fake);
    expect(names).toEqual(["collect"]);
    expect(collectCalls.count).toBe(0);
  });

  it("通常時はcollectステップでAccountの回収を1回呼ぶ", async () => {
    const env = { ACCOUNT_MAINTENANCE_FROZEN: "0" } as unknown as Env;
    const workflow = new CollectionWorkflow({} as never, env);
    const { names, fake } = step();
    const info = vi.spyOn(console, "info").mockImplementation(() => undefined);
    try {
      await workflow.run({} as never, fake);
    } finally {
      info.mockRestore();
    }
    expect(names).toEqual(["collect"]);
    expect(collectCalls.count).toBe(1);
  });
});

describe("定期Workflowの凍結（ADR-0003）", () => {
  it("凍結中はGCのcronでもGC Workflowを起動しない", async () => {
    const e = env({ ACCOUNT_MAINTENANCE_FROZEN: "1" });
    await scheduled(event("17 18 * * *"), e.value);
    expect(e.gc.create).not.toHaveBeenCalled();
    expect(e.task.create).not.toHaveBeenCalled();
  });

  it("凍結中はTaskのcronでもTask Workflowを起動しない", async () => {
    const e = env({ ACCOUNT_MAINTENANCE_FROZEN: "1" });
    await scheduled(event("* * * * *"), e.value);
    expect(e.task.create).not.toHaveBeenCalled();
    expect(e.gc.create).not.toHaveBeenCalled();
  });

  it("通常時はGCのcronだけGC Workflowを起動する", async () => {
    for (const ACCOUNT_MAINTENANCE_FROZEN of [undefined, "0", "true"]) {
      const e = env(ACCOUNT_MAINTENANCE_FROZEN === undefined ? {} : { ACCOUNT_MAINTENANCE_FROZEN });
      await scheduled(event("17 18 * * *"), e.value);
      expect(e.gc.create).toHaveBeenCalledTimes(1);
      expect(e.task.create).not.toHaveBeenCalled();
    }
  });

  it("通常時はTaskのcronでTask Workflowを起動し、GC設定がなければGCを起動しない", async () => {
    const e = env();
    await scheduled(event("* * * * *"), e.value);
    expect(e.task.create).toHaveBeenCalledTimes(1);
    expect(e.gc.create).not.toHaveBeenCalled();

    const unconfigured = env({ GC_ENGINE_URL: undefined, GC_WORKFLOW: undefined });
    await scheduled(event("17 18 * * *"), unconfigured.value);
    expect(unconfigured.gc.create).not.toHaveBeenCalled();
  });
});
