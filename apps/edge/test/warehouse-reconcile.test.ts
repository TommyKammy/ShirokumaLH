// 3B-05 の統合照合: 実際の AccountService、実際の BudgetPolicy / WarehouseController（メモリ台帳）、
// 模擬 Container を同じ時計で動かし、通常停止・停止通知の遅延再送・異常終了の秒数を突合する。
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describe, expect, it, vi } from "vitest";
import { NO_LIMITS } from "../src/account/service";
import type { InstanceGrant } from "../src/core/types";
import type { EnginePort } from "../src/warehouse/gate";
import { meteredEngine } from "../src/warehouse/metered";
import { reconcileUsageSeconds } from "../src/warehouse/reconcile";
import {
  BudgetPolicy,
  DEFAULT_CONFIG,
  type Lease,
  type LedgerStore,
} from "../../warehouse/src/budget";
import {
  WarehouseController,
  type Callback,
  type StoredLease,
} from "../../warehouse/src/controller";
import { Harness } from "./harness";

const T0 = Date.UTC(2026, 11, 10, 12, 0, 0);

class MemoryLedger implements LedgerStore {
  leases = new Map<string, Lease>();
  halted = false;
  leasesOverlapping(from: number): Lease[] {
    return [...this.leases.values()]
      .filter((l) => (l.endedAt ?? l.expiresAt) > from)
      .map((l) => ({ ...l }));
  }
  insert(l: Lease): void {
    this.leases.set(l.id, { ...l });
  }
  end(id: string, at: number): void {
    const l = this.leases.get(id);
    if (l && l.endedAt === null) l.endedAt = at;
  }
  get(id: string): Lease | null {
    const l = this.leases.get(id);
    return l ? { ...l } : null;
  }
  getHalted(): boolean {
    return this.halted;
  }
  setHalted(halted: boolean): void {
    this.halted = halted;
  }
}

async function limitsRows(h: Harness, token: string): Promise<Record<string, [unknown, unknown]>> {
  const res = await h.ok(token, "SHOW LIMITS");
  const body = (await res.json()) as { rows: [string, unknown, unknown, string][] };
  return Object.fromEntries(body.rows.map(([name, limit, used]) => [name, [limit, used]]));
}

function loggedEvents(warn: ReturnType<typeof vi.spyOn>, log: ReturnType<typeof vi.spyOn>): Record<string, unknown>[] {
  return [...warn.mock.calls, ...log.mock.calls]
    .map((args) => String(args[0] ?? ""))
    .filter((line) => line.startsWith("{"))
    .map((line) => JSON.parse(line) as Record<string, unknown>);
}

async function fixture() {
  const clock = {
    t: T0,
    now(): number {
      return this.t;
    },
    advance(ms: number): void {
      this.t += ms;
    },
  };
  const h = new Harness({ clock: () => clock.now(), resourceTimer: false, limits: { ...NO_LIMITS } });
  const admin = await h.open("ADMIN");
  await h.ok(admin, "USE ROLE ACCOUNTADMIN");

  const ledger = new MemoryLedger();
  const policy = new BudgetPolicy(ledger, DEFAULT_CONFIG, () => `lease-${ledger.leases.size + 1}`);
  let budgetReleaseFails = false;
  const containerState = { running: false, runningSince: 0, totalMs: 0 };
  let stored: StoredLease | undefined;
  const schedules: { at: number; callback: Callback; leaseId: string }[] = [];
  const controller = new WarehouseController(
    "wh1",
    {
      acquire: async (warehouse, type) => policy.acquire(warehouse, type, clock.now()),
      heartbeat: async (leaseId) => policy.heartbeat(leaseId, clock.now()),
      release: async (leaseId, stoppedAt) => {
        if (budgetReleaseFails) throw new Error("budget release failed");
        policy.release(leaseId, clock.now(), stoppedAt);
      },
    },
    {
      running: () => containerState.running,
      start: async () => {
        containerState.running = true;
        containerState.runningSince = clock.now();
      },
      destroy: async () => {
        if (!containerState.running) return;
        containerState.totalMs += Math.max(0, clock.now() - containerState.runningSince);
        containerState.running = false;
      },
    },
    {
      schedule: async (delaySeconds, callback, leaseId) => {
        schedules.push({ at: clock.now() + delaySeconds * 1000, callback, leaseId });
      },
      cancel: async (leaseId) => {
        for (let i = schedules.length - 1; i >= 0; i--) {
          if (schedules[i]!.leaseId === leaseId) schedules.splice(i, 1);
        }
      },
    },
    {
      get: async () => stored,
      put: async (lease) => {
        stored = lease;
      },
      delete: async () => {
        stored = undefined;
      },
    },
    () => clock.now(),
  );

  let accountStopFails = false;
  const usage = {
    instanceStart: async (instance: string, size: string, replaces?: string): Promise<InstanceGrant> =>
      h.account.instanceStart(instance, size, replaces),
    instanceStop: async (instance: string): Promise<void> => {
      if (accountStopFails) throw new Error("account unreachable");
      h.account.instanceStop(instance);
    },
    gateInstanceStop: async (gate: string, size: string): Promise<void> => {
      if (accountStopFails) throw new Error("account unreachable");
      h.account.gateInstanceStop(gate, size);
    },
    storageAdded: async (): Promise<void> => undefined,
  };
  const engine: EnginePort = {
    ensureRunning: async (size) => {
      const type = size === "XSMALL" ? "lite" : size === "SMALL" ? "standard-1" : "standard-4";
      const result = await controller.start(type);
      if (!result.ok) throw new Error(`the warehouse could not start: ${result.reason}`);
    },
    stop: async () => {
      await controller.stop();
    },
    execute: async () => new Response(),
    checkMappingPins: async () => true,
    cancel: async () => undefined,
  };
  let pendingNotified = 0;
  const metered = meteredEngine(
    engine,
    usage,
    "gate",
    () => "wh1",
    () => undefined,
    () => {
      pendingNotified++;
    },
  );

  const crash = () => {
    if (!containerState.running) return;
    containerState.totalMs += Math.max(0, clock.now() - containerState.runningSince);
    containerState.running = false;
  };
  return {
    h,
    admin,
    clock,
    policy,
    ledger,
    controller,
    metered,
    stored: () => stored,
    schedules,
    actualSeconds: () => containerState.totalMs / 1000,
    budgetSeconds: () => policy.status(clock.now()).usedSeconds,
    accountSeconds: async () => {
      const rows = await limitsRows(h, admin);
      return {
        used: Number(rows.daily_run_time?.[1]),
        running: Number(rows.running_instances?.[1]),
      };
    },
    crash,
    pendingNotified: () => pendingNotified,
    setBudgetReleaseFails: (value: boolean) => {
      budgetReleaseFails = value;
    },
    setAccountStopFails: (value: boolean) => {
      accountStopFails = value;
    },
  };
}

describe("Account・Budget・実体の秒数の統合照合（3B-05）", () => {
  it("通常停止は3者が同じ秒数で一致し、ズレの通知を出さない", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const log = vi.spyOn(console, "log").mockImplementation(() => {});
    try {
      const f = await fixture();
      await f.metered.ensureRunning("XSMALL");
      f.clock.advance(5_000);
      await f.metered.stop("XSMALL");
      const account = await f.accountSeconds();
      expect(f.actualSeconds()).toBe(5);
      expect(f.budgetSeconds()).toBe(5);
      expect(account.used).toBe(5);
      expect(account.running).toBe(0);
      const result = reconcileUsageSeconds({
        actualSeconds: f.actualSeconds(),
        budgetSeconds: f.budgetSeconds(),
        accountSeconds: account.used,
      }, { warehouse: "wh1" });
      expect(result).toEqual({ ok: true, maxDriftSeconds: 0, drifts: [], errors: [] });
      expect(loggedEvents(warn, log).some((e) => e.event === "warehouse_usage_drift")).toBe(false);
    } finally {
      warn.mockRestore();
      log.mockRestore();
    }
  });

  it("停止通知の遅延再送では実体・Budgetの停止時刻とAccountの受理時刻の差を検知して通知する", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const log = vi.spyOn(console, "log").mockImplementation(() => {});
    try {
      const f = await fixture();
      await f.metered.ensureRunning("XSMALL");
      const leaseId = f.stored()!.id;
      f.clock.advance(10_000);
      // 停止は T0+10s。Budgetへの停止記録が失敗し、実体停止とAccount通知も T0+40s の再試行まで遅れる。
      f.setBudgetReleaseFails(true);
      await expect(f.metered.stop("XSMALL")).rejects.toThrow("could not be stopped");
      expect(f.actualSeconds()).toBe(10);
      expect(f.ledger.get(leaseId)?.endedAt).toBeNull();
      expect(f.stored()?.stoppedAt).toBe(T0 + 10_000);
      expect((await f.accountSeconds()).running).toBe(1);
      expect(f.pendingNotified()).toBeGreaterThan(0);

      f.clock.advance(30_000);
      f.setBudgetReleaseFails(false);
      expect(await f.controller.enforceMaxRun(leaseId)).toBe(true);
      expect(f.ledger.get(leaseId)?.endedAt).toBe(T0 + 10_000);
      await f.metered.stop("XSMALL");
      const account = await f.accountSeconds();
      expect(account.running).toBe(0);
      expect(account.used).toBe(40);
      expect(f.actualSeconds()).toBe(10);
      expect(f.budgetSeconds()).toBe(10);

      const result = reconcileUsageSeconds({
        actualSeconds: f.actualSeconds(),
        budgetSeconds: f.budgetSeconds(),
        accountSeconds: account.used,
      }, { warehouse: "wh1" });
      expect(result.ok).toBe(false);
      expect(result.maxDriftSeconds).toBe(30);
      expect(result.drifts).toEqual([
        { pair: "account_vs_budget", driftSeconds: 30 },
        { pair: "account_vs_actual", driftSeconds: 30 },
      ]);
      const events = loggedEvents(warn, log);
      expect(events).toContainEqual(expect.objectContaining({
        event: "warehouse_stop_failed", warehouse: "wh1", phase: "release", lease_id: leaseId,
      }));
      expect(events).toContainEqual(expect.objectContaining({
        event: "warehouse_stop_recovered", warehouse: "wh1", lease_id: leaseId,
      }));
      expect(events).toContainEqual(expect.objectContaining({ event: "instance_stop_failed" }));
      expect(events).toContainEqual(expect.objectContaining({ event: "instance_stop_recovered" }));
      expect(events).toContainEqual(expect.objectContaining({
        event: "warehouse_usage_drift",
        warehouse: "wh1",
        actual_seconds: 10,
        budget_seconds: 10,
        account_seconds: 40,
        max_drift_seconds: 30,
      }));
    } finally {
      warn.mockRestore();
      log.mockRestore();
    }
  });

  it("異常終了では実体・Budget・Accountの検知時刻差を同じ時計で突合し、ズレを検知して通知する", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const log = vi.spyOn(console, "log").mockImplementation(() => {});
    try {
      const f = await fixture();
      await f.metered.ensureRunning("XSMALL");
      const leaseId = f.stored()!.id;
      f.clock.advance(5_000);
      f.crash(); // T0+5s で実体が異常終了（通知なし）
      f.clock.advance(85_000); // T0+90s の Budget heartbeat で検知
      expect(await f.controller.heartbeat(leaseId)).toBe(false);
      expect(f.ledger.get(leaseId)?.endedAt).toBe(T0 + 90_000);
      expect((await f.accountSeconds()).running).toBe(1);
      // T0+120s の次の停止・観測で Account が閉じる。
      f.clock.advance(30_000);
      await f.metered.stop("XSMALL");
      const account = await f.accountSeconds();
      expect(account.running).toBe(0);
      expect(account.used).toBe(120);
      expect(f.actualSeconds()).toBe(5);
      expect(f.budgetSeconds()).toBe(90);

      const result = reconcileUsageSeconds({
        actualSeconds: f.actualSeconds(),
        budgetSeconds: f.budgetSeconds(),
        accountSeconds: account.used,
      }, { warehouse: "wh1" });
      expect(result.ok).toBe(false);
      expect(result.maxDriftSeconds).toBe(115);
      expect(result.drifts).toEqual([
        { pair: "account_vs_budget", driftSeconds: 30 },
        { pair: "account_vs_actual", driftSeconds: 115 },
        { pair: "budget_vs_actual", driftSeconds: 85 },
      ]);
      const events = loggedEvents(warn, log);
      expect(events).toContainEqual(expect.objectContaining({
        event: "warehouse_container_exited",
        warehouse: "wh1",
        lease_id: leaseId,
        detected_at: T0 + 90_000,
      }));
      expect(events).toContainEqual(expect.objectContaining({
        event: "warehouse_usage_drift",
        warehouse: "wh1",
        actual_seconds: 5,
        budget_seconds: 90,
        account_seconds: 120,
        max_drift_seconds: 115,
      }));
    } finally {
      warn.mockRestore();
      log.mockRestore();
    }
  });
});

describe("reconcileUsageSeconds の入力検証", () => {
  it("NaN・無限大・負数・欠落・型違い・不正な許容差を成功にしない", () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    try {
      const cases: { snapshot: unknown; field: string; reason: string }[] = [
        { snapshot: { actualSeconds: NaN, budgetSeconds: 1, accountSeconds: 1 }, field: "actualSeconds", reason: "not_finite" },
        { snapshot: { actualSeconds: 1, budgetSeconds: Infinity, accountSeconds: 1 }, field: "budgetSeconds", reason: "not_finite" },
        { snapshot: { actualSeconds: 1, budgetSeconds: 1, accountSeconds: -0.5 }, field: "accountSeconds", reason: "negative" },
        { snapshot: { actualSeconds: 1, budgetSeconds: 1 }, field: "accountSeconds", reason: "missing" },
        { snapshot: { actualSeconds: 1, budgetSeconds: null, accountSeconds: 1 }, field: "budgetSeconds", reason: "missing" },
        { snapshot: { actualSeconds: "1", budgetSeconds: 1, accountSeconds: 1 }, field: "actualSeconds", reason: "invalid_type" },
        { snapshot: null, field: "actualSeconds", reason: "missing" },
      ];
      for (const { snapshot, field, reason } of cases) {
        const result = reconcileUsageSeconds(snapshot as never);
        expect(result.ok).toBe(false);
        expect(result.maxDriftSeconds).toBeNull();
        expect(result.drifts).toEqual([]);
        expect(result.errors).toContainEqual({ field, reason });
      }
      for (const toleranceSeconds of [NaN, Infinity, -1, "5"]) {
        const result = reconcileUsageSeconds(
          { actualSeconds: 5, budgetSeconds: 5, accountSeconds: 5 },
          { toleranceSeconds: toleranceSeconds as never },
        );
        expect(result.ok).toBe(false);
        expect(result.maxDriftSeconds).toBeNull();
        expect(result.errors.some((error) => error.field === "toleranceSeconds")).toBe(true);
      }
      // stage3b-observe と同じく tolerance + 1e-6 までは差を許容する。
      expect(reconcileUsageSeconds(
        { actualSeconds: 100, budgetSeconds: 105, accountSeconds: 105 },
        { toleranceSeconds: 5 },
      ).ok).toBe(true);
      expect(reconcileUsageSeconds(
        { actualSeconds: 100, budgetSeconds: 105.000002, accountSeconds: 105.000002 },
        { toleranceSeconds: 5 },
      ).ok).toBe(false);
      const events = warn.mock.calls
        .map((args) => String(args[0] ?? ""))
        .filter((line) => line.startsWith("{"))
        .map((line) => JSON.parse(line) as Record<string, unknown>);
      expect(events.some((event) => event.event === "warehouse_usage_invalid")).toBe(true);
      expect(events.some((event) => event.event === "warehouse_usage_drift")).toBe(true);
    } finally {
      warn.mockRestore();
    }
  });
});

const CLI = new URL("../../../scripts/stage3b-reconcile.mjs", import.meta.url).pathname;
const WINDOW = {
  start: "2026-12-26T00:00:00.000Z",
  end: "2026-12-27T00:00:00.000Z",
};
const CAPTURED_AT = "2026-12-27T00:05:00.000Z";

function accountCapture(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    sql: "SHOW LIMITS;",
    columns: [{ name: "name" }, { name: "limit" }, { name: "used" }, { name: "unit" }],
    rows: [
      ["daily_run_time", null, 135, "seconds"],
      ["running_instances", null, 0, "instances"],
    ],
    management_seconds: 15,
    management_included: true,
    ...overrides,
  };
}

function budgetCapture(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    month: "2026-12",
    halted: false,
    config: {
      allowLargeInstance: false,
      halted: false,
      maxConcurrent: 1,
      maxRunSeconds: 900,
      lifetimeMarginSeconds: 300,
      freeFraction: 0.8,
      overageUsd: 2,
    },
    active: [],
    usedSeconds: 135,
    committedSeconds: 135,
    byKind: {
      warehouse: { usedSeconds: 120, committedSeconds: 120 },
      management: { usedSeconds: 15, committedSeconds: 15 },
    },
    budgetLimitUsd: 2,
    budgetUsedUsd: 0.07254,
    budgetRemainingUsd: 1.92746,
    committedBudgetRemainingUsd: 1.92746,
    estimatedBillUsd: 0,
    committedEstimatedBillUsd: 0,
    ...overrides,
  };
}

function containerCapture(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    source: "cloudflare-dashboard/containers-usage",
    container_billed_seconds: 135,
    management_seconds: 15,
    management_included: true,
    ...overrides,
  };
}

function withCaptureDir(
  files: Record<string, unknown>,
  run: (dir: string) => void,
): void {
  const dir = mkdtempSync(join(tmpdir(), "stage3b-reconcile-"));
  try {
    for (const [name, value] of Object.entries(files)) {
      writeFileSync(join(dir, name), `${JSON.stringify(value, null, 2)}\n`);
    }
    run(dir);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

function runCli(args: string[]) {
  return spawnSync(process.execPath, [CLI, ...args], { encoding: "utf8" });
}

describe("3B-05 運用照合 CLI（scripts/stage3b-reconcile.mjs）", () => {
  it("3者の実測ファイルを同一窓・SHOW LIMITS・管理分で照合し、上限と請求見込みを区別して出力する", () => {
    withCaptureDir({
      "meta.json": { schema: "stage3b-observe/v1", window: WINDOW, captured_at: CAPTURED_AT },
      "account.json": accountCapture(),
      "budget.json": budgetCapture(),
      "container.json": containerCapture(),
    }, (dir) => {
      const out = join(dir, "usage-reconciliation.json");
      const run = runCli([
        "--account", join(dir, "account.json"),
        "--budget", join(dir, "budget.json"),
        "--container", join(dir, "container.json"),
        "--meta", join(dir, "meta.json"),
        "--tolerance-seconds", "5",
        "--out", out,
      ]);
      expect(run.status).toBe(0);
      expect(run.stderr).not.toContain("warehouse_usage_drift");
      const report = JSON.parse(readFileSync(out, "utf8")) as Record<string, unknown>;
      expect(report).toMatchObject({
        schema: "stage3b-reconcile/v1",
        verdict: "PASS",
        ok: true,
        account_running_seconds: 135,
        budget_lease_seconds: 135,
        container_billed_seconds: 135,
        management_seconds: 15,
        tolerance_seconds: 5,
        included_management: true,
        sql: "SHOW LIMITS",
      });
      expect(report.window).toEqual(WINDOW);
      expect(report.limits).toMatchObject({
        account_daily_run_time_limit_seconds: null,
        account_daily_run_time_used_seconds: 135,
        budget_limit_usd: 2,
        budget_used_usd: 0.07254,
        budget_remaining_usd: 1.92746,
      });
      expect(report.billing_estimate).toMatchObject({
        basis: "estimated",
        containers_usd: 0,
        committed_containers_usd: 0,
      });
      expect(report.reconcile).toMatchObject({
        spread_seconds: 0,
        max_drift_seconds: 0,
        drifts: [],
        tolerance_seconds: 5,
      });
      // stage3b-observe の usage_reconciliation 判定（spread <= tolerance + 1e-6）と同じ。
      const values = [
        report.account_running_seconds,
        report.budget_lease_seconds,
        report.container_billed_seconds,
      ] as number[];
      expect(Math.max(...values) - Math.min(...values)).toBeLessThanOrEqual(5 + 1e-6);
      // 出力ファイルをそのまま stage3b-observe の cost.usage_reconciliation として使える。
      const fixtures = new URL("../../../scripts/stage3b-observe.fixtures.mjs", import.meta.url).href;
      const observe = new URL("../../../scripts/stage3b-observe.mjs", import.meta.url).pathname;
      const bundle = join(dir, "bundle.json");
      const reportPath = join(dir, "observe-report.json");
      const makeBundle = spawnSync(process.execPath, [
        "--input-type=module",
        "-e",
        `import { readFileSync, writeFileSync } from "node:fs";
         import { makeSyntheticBundle } from ${JSON.stringify(fixtures)};
         const b = makeSyntheticBundle();
         b.cost.usage_reconciliation = JSON.parse(readFileSync(${JSON.stringify(out)}, "utf8"));
         writeFileSync(${JSON.stringify(bundle)}, JSON.stringify(b));`,
      ], { encoding: "utf8" });
      expect(makeBundle.status, makeBundle.stderr).toBe(0);
      const verify = spawnSync(process.execPath, [observe, "verify", "--bundle", bundle, "--out", reportPath], { encoding: "utf8" });
      expect(verify.status, verify.stderr).toBe(0);
      const observeReport = JSON.parse(readFileSync(reportPath, "utf8")) as {
        verdict: string;
        failures: unknown[];
      };
      expect(observeReport.verdict).toBe("REHEARSAL_PASS");
      expect(observeReport.failures).toEqual([]);
    });
  });

  it("窓を --window-start/--window-end で与えても一致し、差が許容内なら合格する", () => {
    withCaptureDir({
      "account.json": accountCapture(),
      "budget.json": budgetCapture(),
      "container.json": containerCapture({ container_billed_seconds: 140 }),
    }, (dir) => {
      const run = runCli([
        "--account", join(dir, "account.json"),
        "--budget", join(dir, "budget.json"),
        "--container", join(dir, "container.json"),
        "--window-start", WINDOW.start,
        "--window-end", WINDOW.end,
        "--tolerance-seconds", "5",
      ]);
      expect(run.status).toBe(0);
      const report = JSON.parse(run.stdout) as Record<string, unknown>;
      expect(report.verdict).toBe("PASS");
      expect(report.reconcile).toMatchObject({ spread_seconds: 5, max_drift_seconds: 0, drifts: [] });
    });
  });

  it("秒数のずれを検知して通知し、終了コード1と観測ツールと整合する出力を返す", () => {
    withCaptureDir({
      "meta.json": { schema: "stage3b-observe/v1", window: WINDOW, captured_at: CAPTURED_AT },
      "account.json": accountCapture(),
      "budget.json": budgetCapture(),
      "container.json": containerCapture({ container_billed_seconds: 141 }),
    }, (dir) => {
      const out = join(dir, "usage-reconciliation.json");
      const run = runCli([
        "--account", join(dir, "account.json"),
        "--budget", join(dir, "budget.json"),
        "--container", join(dir, "container.json"),
        "--meta", join(dir, "meta.json"),
        "--tolerance-seconds", "5",
        "--out", out,
      ]);
      expect(run.status).toBe(1);
      expect(run.stderr).toContain('"event":"warehouse_usage_drift"');
      const report = JSON.parse(readFileSync(out, "utf8")) as Record<string, unknown>;
      expect(report).toMatchObject({
        verdict: "FAIL",
        ok: false,
        account_running_seconds: 135,
        budget_lease_seconds: 135,
        container_billed_seconds: 141,
        management_seconds: 15,
        tolerance_seconds: 5,
        included_management: true,
      });
      expect(report.reconcile).toMatchObject({
        spread_seconds: 6,
        max_drift_seconds: 6,
      });
    });
  });

  it("欠落・不正値・別窓・別SQL・管理分未計上・上限/見込欠落をすべて非0で拒否する", () => {
    const cases: { name: string; files: Record<string, unknown>; extraArgs?: string[]; code: string }[] = [
      {
        name: "窓なし",
        files: { "account.json": accountCapture(), "budget.json": budgetCapture(), "container.json": containerCapture() },
        code: "missing_window",
      },
      {
        name: "別窓",
        files: {
          "meta.json": { schema: "stage3b-observe/v1", window: WINDOW, captured_at: CAPTURED_AT },
          "account.json": accountCapture(),
          "budget.json": budgetCapture(),
          "container.json": containerCapture({
            window: { start: "2026-12-26T00:00:00.000Z", end: "2026-12-27T01:00:00.000Z" },
            captured_at: CAPTURED_AT,
          }),
        },
        code: "window_mismatch",
      },
      {
        name: "SQLなし",
        files: {
          "meta.json": { schema: "stage3b-observe/v1", window: WINDOW, captured_at: CAPTURED_AT },
          "account.json": accountCapture({ sql: undefined }),
          "budget.json": budgetCapture(),
          "container.json": containerCapture(),
        },
        code: "missing_sql",
      },
      {
        name: "別SQL",
        files: {
          "meta.json": { schema: "stage3b-observe/v1", window: WINDOW, captured_at: CAPTURED_AT },
          "account.json": accountCapture({ sql: "SELECT 1" }),
          "budget.json": budgetCapture(),
          "container.json": containerCapture(),
        },
        code: "unsupported_sql",
      },
      {
        name: "管理分なし",
        files: {
          "meta.json": { schema: "stage3b-observe/v1", window: WINDOW, captured_at: CAPTURED_AT },
          "account.json": accountCapture(),
          "budget.json": budgetCapture(),
          "container.json": containerCapture({ management_seconds: undefined, management_included: undefined }),
        },
        code: "missing_management_seconds",
      },
      {
        name: "管理分未包含",
        files: {
          "meta.json": { schema: "stage3b-observe/v1", window: WINDOW, captured_at: CAPTURED_AT },
          "account.json": accountCapture({ management_included: false }),
          "budget.json": budgetCapture(),
          "container.json": containerCapture(),
        },
        code: "management_not_included",
      },
      {
        name: "管理分不一致",
        files: {
          "meta.json": { schema: "stage3b-observe/v1", window: WINDOW, captured_at: CAPTURED_AT },
          "account.json": accountCapture(),
          "budget.json": budgetCapture(),
          "container.json": containerCapture({ management_seconds: 20 }),
        },
        code: "management_seconds_mismatch",
      },
      {
        name: "負数",
        files: {
          "meta.json": { schema: "stage3b-observe/v1", window: WINDOW, captured_at: CAPTURED_AT },
          "account.json": accountCapture(),
          "budget.json": budgetCapture(),
          "container.json": containerCapture({ container_billed_seconds: -1 }),
        },
        code: "negative_container_seconds",
      },
      {
        name: "NaN文字列",
        files: {
          "meta.json": { schema: "stage3b-observe/v1", window: WINDOW, captured_at: CAPTURED_AT },
          "account.json": accountCapture(),
          "budget.json": budgetCapture(),
          "container.json": containerCapture({ container_billed_seconds: "NaN" }),
        },
        code: "invalid_type_container_seconds",
      },
      {
        name: "請求見込みなし",
        files: {
          "meta.json": { schema: "stage3b-observe/v1", window: WINDOW, captured_at: CAPTURED_AT },
          "account.json": accountCapture(),
          "budget.json": budgetCapture({ estimatedBillUsd: undefined }),
          "container.json": containerCapture(),
        },
        code: "missing_estimated_bill_usd",
      },
      {
        name: "上限なし",
        files: {
          "meta.json": { schema: "stage3b-observe/v1", window: WINDOW, captured_at: CAPTURED_AT },
          "account.json": accountCapture(),
          "budget.json": budgetCapture({ budgetLimitUsd: undefined }),
          "container.json": containerCapture(),
        },
        code: "missing_budget_limit_usd",
      },
    ];
    for (const testCase of cases) {
      withCaptureDir(testCase.files, (dir) => {
        const out = join(dir, "out.json");
        const args = [
          "--account", join(dir, "account.json"),
          "--budget", join(dir, "budget.json"),
          "--container", join(dir, "container.json"),
          ...(Object.hasOwn(testCase.files, "meta.json") ? ["--meta", join(dir, "meta.json")] : []),
          "--out", out,
          ...(testCase.extraArgs ?? []),
        ];
        const run = runCli(args);
        expect(run.status, testCase.name).toBe(2);
        expect(run.stderr, testCase.name).toContain('"event":"warehouse_usage_invalid"');
        const report = JSON.parse(run.stdout) as { verdict: string; errors: { code: string }[] };
        expect(report.verdict, testCase.name).toBe("INVALID");
        expect(report.errors.map((error) => error.code), testCase.name).toContain(testCase.code);
        expect(() => readFileSync(out, "utf8"), testCase.name).toThrow();
      });
    }
  });

  it("入力ファイルが欠落している場合も終了コード2で通知する", () => {
    withCaptureDir({}, (dir) => {
      const run = runCli([
        "--account", join(dir, "missing-account.json"),
        "--budget", join(dir, "missing-budget.json"),
        "--container", join(dir, "missing-container.json"),
      ]);
      expect(run.status).toBe(2);
      expect(run.stderr).toContain('"event":"warehouse_usage_invalid"');
      const report = JSON.parse(run.stdout) as { verdict: string; errors: { code: string }[] };
      expect(report.verdict).toBe("INVALID");
      expect(report.errors.filter((error) => error.code === "unreadable_input")).toHaveLength(3);
    });
  });
});
