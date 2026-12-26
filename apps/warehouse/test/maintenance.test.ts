// 管理用のオンデマンドContainer（ADR-0003、3B-01）のローカル試験。
// 外部のCloudflareアカウント・本物のContainer・秘密の値は使わず、DOのストレージとContainerを差し替える。
import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("cloudflare:workers", () => ({
  DurableObject: class {
    protected ctx: unknown;
    protected env: unknown;
    constructor(ctx: unknown, env: unknown) {
      this.ctx = ctx;
      this.env = env;
    }
  },
  WorkerEntrypoint: class {
    protected ctx: unknown;
    protected env: unknown;
    constructor(ctx: unknown, env: unknown) {
      this.ctx = ctx;
      this.env = env;
    }
  },
}));

import {
  BudgetPolicy,
  DEFAULT_CONFIG,
  type Denial,
  type Grant,
  type HeartbeatResult,
  type Lease,
  type LedgerStore,
} from "../src/budget";
import warehouseWorker from "../src/index";
import type { Env } from "../src/env";
import {
  MAINTENANCE_DO_NAME,
  MAINTENANCE_IDENTITY,
  MAINTENANCE_PATH,
  handleMaintenanceRequest,
  maintenanceAuthorized,
  maintenanceSettings,
  parseMaintenanceStage,
} from "../src/maintenance";
import { MaintenanceDO } from "../src/maintenance-do";
import { MaintenanceEntrypoint } from "../src/maintenance-entrypoint";

const TOKEN = "g".repeat(40);
const CATALOG_TOKEN = "c".repeat(40);
const S3_SECRET = "s3-secret-value";
const SENSITIVE_BODY_MARKER = "SENSITIVE_TABLE_NAME_123";

class MemoryLedger implements LedgerStore {
  leases = new Map<string, Lease>();
  halted = false;
  leasesOverlapping(from: number) {
    return [...this.leases.values()].filter((l) => (l.endedAt ?? l.expiresAt) > from).map((l) => ({ ...l }));
  }
  insert(l: Lease) {
    this.leases.set(l.id, { ...l });
  }
  end(id: string, at: number) {
    const l = this.leases.get(id);
    if (l && l.endedAt === null) l.endedAt = at;
  }
  get(id: string) {
    const l = this.leases.get(id);
    return l ? { ...l } : null;
  }
  getHalted() {
    return this.halted;
  }
  setHalted(h: boolean) {
    this.halted = h;
  }
}

function fakeStorage() {
  const values = new Map<string, unknown>();
  let alarm: number | null = null;
  return {
    values,
    get: async <T>(key: string) => values.get(key) as T | undefined,
    put: async (key: string, value: unknown) => {
      values.set(key, value);
    },
    delete: async (key: string) => {
      values.delete(key);
      return true;
    },
    setAlarm: async (at: number) => {
      alarm = at;
    },
    deleteAlarm: async () => {
      alarm = null;
    },
    getAlarm: async () => alarm,
  };
}

interface ContainerOptions {
  destroyError?: () => Error | undefined;
  forwardError?: () => Error | undefined;
  reply?: (body: string, init: RequestInit | undefined) => Response;
}

function fakeContainer(options: ContainerOptions = {}) {
  let running = false;
  const starts: {
    image: unknown;
    instance: string;
    entrypoint: string[];
    env: Record<string, string>;
    enableInternet: boolean;
  }[] = [];
  const forwards: { url: string; body: string; authorization: string | null }[] = [];
  const destroys: number[] = [];
  const timeouts: number[] = [];
  const image = { id: "maintenance-image" };
  const container = {
    images: { maintenance: image },
    get running() {
      return running;
    },
    start: (opts: {
      image: unknown;
      instance: string;
      entrypoint: string[];
      env: Record<string, string>;
      enableInternet: boolean;
    }) => {
      starts.push({ ...opts });
      running = true;
    },
    destroy: async () => {
      destroys.push(Date.now());
      const err = options.destroyError?.();
      if (err) throw err;
      running = false;
    },
    setInactivityTimeout: async (ms: number) => {
      timeouts.push(ms);
    },
    getTcpPort: (port: number) => ({
      fetch: async (input: string | Request, init?: RequestInit) => {
        const url = typeof input === "string" ? input : input.url;
        const method = init?.method ?? "GET";
        if (url === "http://container/") {
          if (!running) throw Error("not listening");
          return new Response("", { status: 404 });
        }
        if (url === `http://container${MAINTENANCE_PATH}` && method === "POST") {
          if (!running) throw Error("not listening");
          const headers = new Headers(init?.headers);
          forwards.push({ url, body: String(init?.body ?? ""), authorization: headers.get("authorization") });
          const err = options.forwardError?.();
          if (err) throw err;
          return (
            options.reply?.(String(init?.body ?? ""), init) ??
            Response.json(
              { roots: [], storage_bytes: "0", expired: 0, unregistered: 0, deleted: 0, deferred: 0 },
              { status: 200 },
            )
          );
        }
        throw Error(`unexpected container request ${method} ${url} (port ${port})`);
      },
    }),
  };
  return { container, image, starts, forwards, destroys, timeouts, isRunning: () => running };
}

function fakeBudget() {
  const ledger = new MemoryLedger();
  let n = 0;
  const policy = new BudgetPolicy(ledger, DEFAULT_CONFIG, () => `lease-${++n}`);
  const calls: { acquire: { warehouse: string; type: string; kind: string }[]; release: string[] } = {
    acquire: [],
    release: [],
  };
  const namespace = {
    idFromName: (name: string) => name,
    get: (name: string) => ({
      name,
      acquire: async (warehouse: string, type: string, kind: "warehouse" | "management" = "warehouse"): Promise<Grant | Denial> => {
        calls.acquire.push({ warehouse, type, kind });
        return policy.acquire(warehouse, type, Date.now(), kind);
      },
      heartbeat: async (id: string): Promise<HeartbeatResult> => policy.heartbeat(id, Date.now()),
      release: async (id: string, stoppedAt?: number) => {
        calls.release.push(id);
        policy.release(id, Date.now(), stoppedAt);
      },
    }),
  };
  return { ledger, policy, calls, namespace };
}

function validEnv(overrides: Record<string, unknown> = {}): Env {
  return {
    GC_TOKEN: TOKEN,
    SHIROKUMA_CATALOG_URI: "https://catalog.example/v1",
    SHIROKUMA_WAREHOUSE: "warehouse",
    SHIROKUMA_CATALOG_TOKEN: CATALOG_TOKEN,
    SHIROKUMA_GC_BUCKET: "warehouse",
    SHIROKUMA_S3_ACCESS_KEY_ID: "access-key",
    SHIROKUMA_S3_SECRET_ACCESS_KEY: S3_SECRET,
    SHIROKUMA_S3_ENDPOINT: "https://r2.example",
    SHIROKUMA_S3_REGION: "auto",
    ...overrides,
  } as unknown as Env;
}

function setup(envOverrides: Record<string, unknown> = {}, containerOptions: ContainerOptions = {}) {
  const storage = fakeStorage();
  const container = fakeContainer(containerOptions);
  const budget = fakeBudget();
  const env = validEnv({ BUDGET: budget.namespace, ...envOverrides });
  const ctx = {
    storage,
    container: container.container,
    blockConcurrencyWhile: async (fn: () => unknown) => fn(),
  };
  const instance = new MaintenanceDO(ctx as never, env);
  return { instance, storage, container, budget, env };
}

function maintenanceRequest(
  body: unknown = { stage: "plan", inventory: { generation: 1, targets: [SENSITIVE_BODY_MARKER], roots: [], locked: false } },
  options: { token?: string; path?: string; method?: string } = {},
) {
  const method = options.method ?? "POST";
  const serialized = typeof body === "string" ? body : JSON.stringify(body);
  return new Request(`https://warehouse.example${options.path ?? MAINTENANCE_PATH}`, {
    method,
    headers: {
      "content-type": "application/json",
      authorization: `Bearer ${options.token ?? TOKEN}`,
    },
    ...(method === "GET" || method === "HEAD" ? {} : { body: serialized }),
  });
}

function captureLogs() {
  const entries: string[] = [];
  const record = (...args: unknown[]) => {
    entries.push(args.map((arg) => (typeof arg === "string" ? arg : String(arg))).join(" "));
  };
  const spies = [
    vi.spyOn(console, "log").mockImplementation(record),
    vi.spyOn(console, "warn").mockImplementation(record),
    vi.spyOn(console, "error").mockImplementation(record),
  ];
  return {
    entries,
    restore: () => {
      for (const spy of spies) spy.mockRestore();
    },
  };
}

afterEach(() => vi.restoreAllMocks());

describe("管理用設定とリクエスト検証", () => {
  it("必要なトークン・カタログ・専用バケット・S3資格情報が揃わなければ拒否する", () => {
    expect(maintenanceSettings(validEnv()).ok).toBe(true);
    for (const [key, reason] of [
      ["GC_TOKEN", "token"],
      ["SHIROKUMA_CATALOG_URI", "catalog"],
      ["SHIROKUMA_GC_BUCKET", "bucket"],
      ["SHIROKUMA_S3_ACCESS_KEY_ID", "storage"],
      ["SHIROKUMA_S3_SECRET_ACCESS_KEY", "storage"],
    ] as const) {
      const env = validEnv({ [key]: undefined });
      expect(maintenanceSettings(env)).toEqual({ ok: false, reason });
    }
    expect(maintenanceSettings(validEnv({ GC_TOKEN: "short" }))).toEqual({ ok: false, reason: "token" });
    expect(maintenanceSettings(validEnv({ SHIROKUMA_GC_BUCKET: "bad/bucket" }))).toEqual({ ok: false, reason: "bucket" });
  });

  it("認証は秘密が未設定・短すぎる場合も含めて fail closed", async () => {
    expect(await maintenanceAuthorized(maintenanceRequest(), TOKEN)).toBe(true);
    expect(await maintenanceAuthorized(maintenanceRequest({}, { token: "x".repeat(40) }), TOKEN)).toBe(false);
    expect(await maintenanceAuthorized(new Request("https://x/gc", { method: "POST" }), TOKEN)).toBe(false);
    expect(await maintenanceAuthorized(maintenanceRequest(), undefined)).toBe(false);
    expect(await maintenanceAuthorized(maintenanceRequest(), "short")).toBe(false);
  });

  it("保守プロトコルの clone / plan / sweep だけを段階として受け付ける", () => {
    expect(parseMaintenanceStage('{"stage":"plan"}')).toEqual({ ok: true, stage: "plan" });
    expect(parseMaintenanceStage('{"stage":"clone","step":{}}')).toEqual({ ok: true, stage: "clone" });
    expect(parseMaintenanceStage('{"stage":"sweep","plan":{}}')).toEqual({ ok: true, stage: "sweep" });
    for (const body of ["", "not json", "[]", "null", '{"stage":"execute"}', '{"stage":1}']) {
      expect(parseMaintenanceStage(body)).toEqual({ ok: false });
    }
  });

  it("内部入口は認証・凍結・設定・段階を確認してから固定名のDOだけに転送する", async () => {
    const calls: { name: string; request: Request; body: string }[] = [];
    const namespace = {
      idFromName: (name: string) => {
        calls.push({ name: `idFromName:${name}`, request: new Request("http://unused"), body: "" });
        return `id:${name}`;
      },
      get: (name: string) => ({
        fetch: async (input: RequestInfo | URL, init?: RequestInit) => {
          const request = input instanceof Request ? input : new Request(input, init);
          const body = await request.text();
          calls.push({ name, request, body });
          return Response.json({ ok: true }, { status: 200 });
        },
      }),
    };
    const env = validEnv({ MAINTENANCE: namespace });
    const body = { stage: "plan", inventory: { generation: 1, targets: [SENSITIVE_BODY_MARKER], roots: [], locked: false } };
    const response = await handleMaintenanceRequest(maintenanceRequest(body), env);
    expect(response.status).toBe(200);
    expect(await response.json()).toEqual({ ok: true });
    const forwarded = calls.find((c) => c.name.startsWith("id:"))!;
    expect(forwarded.name).toBe(`id:${MAINTENANCE_IDENTITY}`);
    expect(new URL(forwarded.request.url).pathname).toBe(MAINTENANCE_PATH);
    expect(forwarded.request.method).toBe("POST");
    expect(forwarded.request.headers.get("authorization")).toBe(`Bearer ${TOKEN}`);
    expect(forwarded.request.headers.get("content-type")).toBe("application/json");
    expect(forwarded.body).toBe(JSON.stringify(body));
    expect(calls.some((c) => c.name === `idFromName:${MAINTENANCE_IDENTITY}`)).toBe(true);
  });

  it("内部入口は認証失敗・凍結・設定不足・不正な入力ではDOに触れない", async () => {
    let touched = 0;
    const namespace = {
      idFromName: () => {
        touched++;
        return "id";
      },
      get: () => ({
        fetch: async () => {
          touched++;
          return Response.json({});
        },
      }),
    };
    const env = validEnv({ MAINTENANCE: namespace });
    for (const [request, expected] of [
      [maintenanceRequest({ stage: "plan" }, { token: "x".repeat(40) }), 401],
      [maintenanceRequest({ stage: "plan" }, { method: "GET" }), 405],
      [maintenanceRequest({ stage: "plan" }, { path: "/gc?x=1" }), 404],
      [maintenanceRequest({ stage: "plan" }, { path: "/other" }), 404],
      [maintenanceRequest({ stage: "sql" }), 400],
      [maintenanceRequest("not json"), 400],
    ] as const) {
      expect((await handleMaintenanceRequest(request, env)).status).toBe(expected);
    }
    expect((await handleMaintenanceRequest(maintenanceRequest({ stage: "plan" }), validEnv({ MAINTENANCE: namespace, GC_TOKEN: undefined }))).status).toBe(503);
    expect(
      (await handleMaintenanceRequest(maintenanceRequest({ stage: "plan" }), validEnv({ MAINTENANCE: namespace, ACCOUNT_MAINTENANCE_FROZEN: "1" }))).status,
    ).toBe(503);
    expect(touched).toBe(0);
  });
});

describe("名前付きWorkerEntrypointとdefaultの分離", () => {
  it("defaultのfetchは/gcを404で拒否し、認証・DO・Budget・Containerに触れない", async () => {
    const h = setup();
    const worker = warehouseWorker as unknown as {
      fetch(request: Request, env: Env): Promise<Response>;
    };
    for (const headers of [
      {},
      { authorization: `Bearer ${TOKEN}` },
      { authorization: "Bearer control-token-value-0123456789abcdef" },
    ]) {
      const response = await worker.fetch(
        new Request(`https://warehouse.example${MAINTENANCE_PATH}`, {
          method: "POST",
          headers: { "content-type": "application/json", ...headers },
          body: JSON.stringify({ stage: "plan" }),
        }),
        h.env,
      );
      expect(response.status).toBe(404);
      expect(await response.json()).toEqual({ error: "not_found" });
    }
    expect(h.container.starts).toHaveLength(0);
    expect(h.budget.calls.acquire).toHaveLength(0);
    expect(await h.storage.get("lease")).toBeUndefined();
  });

  it("MaintenanceEntrypointは名前付き入口から/gcを処理し、defaultのfetchを通らない", async () => {
    const h = setup();
    const reached: string[] = [];
    const namespace = {
      idFromName: (name: string) => `id:${name}`,
      get: (name: string) => ({
        fetch: async (input: RequestInfo | URL, init?: RequestInit) => {
          reached.push(name);
          const request = input instanceof Request ? input : new Request(input, init);
          return h.instance.fetch(request);
        },
      }),
    };
    const entryEnv = validEnv({ BUDGET: h.budget.namespace, MAINTENANCE: namespace });
    const entry = new MaintenanceEntrypoint({} as never, entryEnv);
    const response = await entry.fetch(maintenanceRequest({ stage: "plan" }));
    expect(response.status).toBe(200);
    expect(reached).toEqual([`id:${MAINTENANCE_DO_NAME}`]);
    expect(h.container.starts).toHaveLength(1);
    expect(h.budget.calls.acquire).toEqual([
      { warehouse: MAINTENANCE_IDENTITY, type: "lite", kind: "management" },
    ]);
    expect(h.container.isRunning()).toBe(false);
  });
});

describe("管理用ContainerのDO", () => {
  it("要求のたびにmanagement稼働として起動し、--gc-httpだけを転送して停止・台帳に記録する", async () => {
    const logs = captureLogs();
    try {
      const h = setup();
      const body = { stage: "plan", inventory: { generation: 1, targets: [SENSITIVE_BODY_MARKER], roots: [], locked: false } };
      const response = await h.instance.fetch(maintenanceRequest(body));
      expect(response.status).toBe(200);
      expect(await response.json()).toMatchObject({ deleted: 0, expired: 0 });
      expect(h.container.starts).toHaveLength(1);
      expect(h.container.starts[0]).toMatchObject({
        image: h.container.image,
        instance: "lite",
        enableInternet: true,
      });
      const ep = h.container.starts[0]!.entrypoint;
      expect(ep.slice(0, 3)).toEqual(["/shirokuma-server", "--gc-http", "--max-lifetime"]);
      expect(ep).toHaveLength(4);
      const lifetime = Number(ep[3]);
      expect(Number.isInteger(lifetime)).toBe(true);
      expect(lifetime).toBeGreaterThanOrEqual(60);
      expect(lifetime).toBeLessThanOrEqual(1170);
      expect(h.container.timeouts).toEqual([lifetime * 1000]);
      expect(h.container.starts[0]!.env).toMatchObject({
        SHIROKUMA_GC_TOKEN: TOKEN,
        SHIROKUMA_GC_BUCKET: "warehouse",
        SHIROKUMA_GC_LISTEN: "0.0.0.0:18085",
        SHIROKUMA_S3_ACCESS_KEY_ID: "access-key",
        SHIROKUMA_S3_SECRET_ACCESS_KEY: S3_SECRET,
        SHIROKUMA_CATALOG_TOKEN: CATALOG_TOKEN,
        SHIROKUMA_CATALOG_VENDED_CREDENTIALS: "true",
      });
      expect(h.container.timeouts).toHaveLength(1);
      expect(h.container.timeouts[0]).toBeGreaterThan(0);
      expect(h.container.forwards).toHaveLength(1);
      expect(h.container.forwards[0]).toMatchObject({
        url: `http://container${MAINTENANCE_PATH}`,
        authorization: `Bearer ${TOKEN}`,
        body: JSON.stringify(body),
      });
      expect(h.container.destroys).toHaveLength(1);
      expect(h.container.isRunning()).toBe(false);
      expect(h.budget.calls.acquire).toEqual([
        { warehouse: MAINTENANCE_IDENTITY, type: "lite", kind: "management" },
      ]);
      const leases = [...h.budget.ledger.leases.values()];
      expect(leases).toHaveLength(1);
      expect(leases[0]).toMatchObject({ warehouse: MAINTENANCE_IDENTITY, kind: "management", instanceType: "lite" });
      expect(leases[0]!.endedAt).not.toBeNull();
      expect(await h.storage.get("lease")).toBeUndefined();
      const logText = logs.entries.join("\n");
      expect(logText).toContain("maintenance_started");
      expect(logText).toContain("maintenance_request");
      expect(logText).toContain("maintenance_stopped");
      expect(logText).not.toContain(TOKEN);
      expect(logText).not.toContain(S3_SECRET);
      expect(logText).not.toContain(CATALOG_TOKEN);
      expect(logText).not.toContain(SENSITIVE_BODY_MARKER);
    } finally {
      logs.restore();
    }
  });

  it("認証失敗・凍結・構成不足・不正な段階では起動もBudget取得もしない", async () => {
    const h = setup();
    expect((await h.instance.fetch(maintenanceRequest({ stage: "plan" }, { token: "x".repeat(40) }))).status).toBe(401);
    expect((await h.instance.fetch(maintenanceRequest({ stage: "execute" }))).status).toBe(400);
    expect((await h.instance.fetch(maintenanceRequest({ stage: "plan" }, { method: "GET" }))).status).toBe(405);
    expect((await h.instance.fetch(maintenanceRequest({ stage: "plan" }, { path: "/gc?x=1" }))).status).toBe(404);

    const frozen = setup({ ACCOUNT_MAINTENANCE_FROZEN: "1" });
    expect((await frozen.instance.fetch(maintenanceRequest({ stage: "plan" }))).status).toBe(503);
    expect(frozen.container.starts).toHaveLength(0);
    expect(frozen.budget.calls.acquire).toHaveLength(0);

    const missing = setup({ SHIROKUMA_GC_BUCKET: undefined });
    expect((await missing.instance.fetch(maintenanceRequest({ stage: "plan" }))).status).toBe(503);
    expect(missing.container.starts).toHaveLength(0);
    expect(missing.budget.calls.acquire).toHaveLength(0);

    expect(h.container.starts).toHaveLength(0);
    expect(h.budget.calls.acquire).toHaveLength(0);
  });

  it("Budget DOが拒否（停止スイッチ・同時稼働上限・予算）したら起動しない", async () => {
    const halted = setup();
    halted.budget.policy.setHalted(true);
    const denied = await halted.instance.fetch(maintenanceRequest({ stage: "plan" }));
    expect(denied.status).toBe(503);
    expect(await denied.json()).toMatchObject({ error: "maintenance_unavailable", reason: "halted" });
    expect(halted.container.starts).toHaveLength(0);

    const busy = setup();
    const existing = busy.budget.policy.acquire("another-management", "lite", Date.now(), "management");
    expect(existing.ok).toBe(true);
    const deniedBusy = await busy.instance.fetch(maintenanceRequest({ stage: "plan" }));
    expect(deniedBusy.status).toBe(503);
    expect(await deniedBusy.json()).toMatchObject({ error: "maintenance_unavailable", reason: "concurrency_limit" });
    expect(busy.container.starts).toHaveLength(0);
  });

  it("転送に失敗しても停止と台帳の記録を行い、秘密をログに出さない", async () => {
    const logs = captureLogs();
    try {
      const h = setup({}, { forwardError: () => new Error(`engine failed for ${TOKEN}`) });
      const response = await h.instance.fetch(maintenanceRequest({ stage: "sweep", plan: {} }));
      expect(response.status).toBe(502);
      expect(h.container.starts).toHaveLength(1);
      expect(h.container.destroys).toHaveLength(1);
      expect(h.container.isRunning()).toBe(false);
      const leases = [...h.budget.ledger.leases.values()];
      expect(leases).toHaveLength(1);
      expect(leases[0]!.endedAt).not.toBeNull();
      expect(await h.storage.get("lease")).toBeUndefined();
      const logText = logs.entries.join("\n");
      expect(logText).toContain("maintenance_failed");
      expect(logText).not.toContain(TOKEN);
      expect(logText).not.toContain(S3_SECRET);
    } finally {
      logs.restore();
    }
  });

  it("停止を確認できない間は台帳の枠を残し、alarmの再試行で停止を完了し、新規起動を重ねない", async () => {
    let destroyFails = true;
    const logs = captureLogs();
    try {
      const h = setup({}, { destroyError: () => (destroyFails ? new Error("destroy failed") : undefined) });
      const first = await h.instance.fetch(maintenanceRequest({ stage: "plan" }));
      expect(first.status).toBe(200);
      expect(h.container.isRunning()).toBe(true);
      expect(h.container.starts).toHaveLength(1);
      expect(h.budget.ledger.leases.size).toBe(1);
      expect([...h.budget.ledger.leases.values()][0]!.endedAt).toBeNull();
      expect(await h.storage.get("lease")).toBeDefined();
      expect(logs.entries.join("\n")).toContain("maintenance_stop_failed");

      // 停止が未確認の間は、次の要求で新しいContainerを起動しない。
      const pending = await h.instance.fetch(maintenanceRequest({ stage: "plan" }));
      expect(pending.status).toBe(503);
      expect(await pending.json()).toMatchObject({ error: "maintenance_stop_pending" });
      expect(h.container.starts).toHaveLength(1);
      expect(h.budget.calls.acquire).toHaveLength(1);

      // alarmの再試行（30秒後に予定された停止）で解放される。
      const schedules = (await h.storage.get<{ id: string; at: number; callback: string; leaseId: string }[]>("schedules")) ?? [];
      expect(schedules.some((s) => s.callback === "enforceMaxRun")).toBe(true);
      await h.storage.put(
        "schedules",
        schedules.map((s) => ({ ...s, at: 0 })),
      );
      destroyFails = false;
      await h.instance.alarm();
      expect(h.container.isRunning()).toBe(false);
      expect(h.container.destroys.length).toBeGreaterThanOrEqual(2);
      expect([...h.budget.ledger.leases.values()][0]!.endedAt).not.toBeNull();
      expect(await h.storage.get("lease")).toBeUndefined();
      // 解放後の通常要求は再び処理できる。
      const next = await h.instance.fetch(maintenanceRequest({ stage: "plan" }));
      expect(next.status).toBe(200);
      expect(h.container.starts).toHaveLength(2);
    } finally {
      logs.restore();
    }
  });
});
