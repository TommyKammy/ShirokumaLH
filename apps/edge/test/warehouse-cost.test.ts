// 費用制御と停止（計画3B-05。R3-12）。実体・Account の状態と秒数を、通常停止・停止失敗・
// 停止通知の遅れ・1日の利用上限（予算到達）で照合する。合成データと仮想時計だけを使う。
import { describe, expect, it, vi } from "vitest";
import { NO_LIMITS } from "../src/account/service";
import type { InstanceGrant, Limits } from "../src/core/types";
import type { EnginePort } from "../src/warehouse/gate";
import { meteredEngine } from "../src/warehouse/metered";
import { Harness, errorCode } from "./harness";

const SELECT = "SELECT 1";

async function setup(limits: Partial<Limits> = {}) {
  const h = new Harness({ reconcile: true, limits: { ...NO_LIMITS, ...limits } });
  const admin = await h.open("ADMIN");
  await h.ok(admin, "USE ROLE ACCOUNTADMIN");
  await h.ok(admin, "CREATE WAREHOUSE wh INITIALLY_SUSPENDED = TRUE");
  return { h, admin };
}

async function limitsRows(h: Harness, token: string): Promise<Record<string, [unknown, unknown]>> {
  const res = await h.ok(token, "SHOW LIMITS");
  const body = (await res.json()) as { rows: [string, unknown, unknown, string][] };
  return Object.fromEntries(body.rows.map(([name, limit, used]) => [name, [limit, used]]));
}

async function drain(p: Promise<Response>): Promise<number> {
  const res = await p;
  await res.arrayBuffer();
  return res.status;
}

describe("Accountと実体の停止・秒数の照合（3B-05）", () => {
  it("通常停止では実体の稼働秒数とAccountの1日の実行時間が一致する", async () => {
    vi.useFakeTimers();
    try {
      vi.setSystemTime(new Date("2026-12-10T12:00:00Z"));
      const { h, admin } = await setup();
      const engine = h.engine("WH");
      expect(await drain(h.sql(admin, SELECT))).toBe(200);
      expect(engine.running).toBe(true);
      await vi.advanceTimersByTimeAsync(5_000);
      await h.ok(admin, "ALTER WAREHOUSE wh SUSPEND");
      for (let i = 0; i < 100 && engine.running; i++) await vi.advanceTimersByTimeAsync(0);
      expect(engine.running).toBe(false);
      const rows = await limitsRows(h, admin);
      expect(rows.running_instances).toEqual([null, 0]);
      expect(rows.daily_run_time).toEqual([null, 5]);
    } finally {
      vi.useRealTimers();
    }
  });

  it("停止に失敗したら稼働とAccountの記録を残して検知し、再試行で止めて秒数を照合する", async () => {
    vi.useFakeTimers();
    try {
      vi.setSystemTime(new Date("2026-12-10T12:00:00Z"));
      const { h, admin } = await setup();
      const engine = h.engine("WH");
      expect(await drain(h.sql(admin, SELECT))).toBe(200);
      await vi.advanceTimersByTimeAsync(4_000);
      engine.failStop = new Error("destroy failed");
      await h.ok(admin, "ALTER WAREHOUSE wh SUSPEND");
      expect(h.account.warehouse(h.id("WH"))?.state).toBe("SUSPENDING");
      expect(engine.running).toBe(true);
      expect((await limitsRows(h, admin)).running_instances).toEqual([null, 1]);
      // 30秒後の再試行で止める。実際の稼働（4秒）に停止できなかった30秒を含めた34秒がAccountに残る。
      engine.failStop = undefined;
      await vi.advanceTimersByTimeAsync(30_000);
      for (let i = 0; i < 100; i++) {
        if ((await limitsRows(h, admin)).running_instances?.[1] === 0) break;
        await vi.advanceTimersByTimeAsync(0);
      }
      expect(engine.running).toBe(false);
      expect(h.account.warehouse(h.id("WH"))?.state).toBe("SUSPENDED");
      const rows = await limitsRows(h, admin);
      expect(rows.running_instances).toEqual([null, 0]);
      expect(rows.daily_run_time).toEqual([null, 34]);
      // 実体を記録した稼働の停止は1回だけ（ほかのサイズは動いていないので閉じる対象がない）。
      expect(
        h.link("WH").usageCalls.filter((c) => c.startsWith("stop ") && !c.startsWith("stop gate ")),
      ).toHaveLength(1);
    } finally {
      vi.useRealTimers();
    }
  });

  it("停止の通知が遅れても未送信を覚えておき、再送で1回だけ閉じる（遅れの分は多めに数える）", async () => {
    vi.useFakeTimers();
    try {
      vi.setSystemTime(new Date("2026-12-10T12:00:00Z"));
      const { h, admin } = await setup();
      const id = h.id("WH");
      const link = h.link("WH");
      const engine = h.engine("WH");
      expect(await drain(h.sql(admin, SELECT))).toBe(200);
      await vi.advanceTimersByTimeAsync(5_000);
      link.failInstanceStop = true;
      // 削除では drained の通知が無いので、Accountの停止の知らせだけが未送信として残る。
      await h.ok(admin, "DROP WAREHOUSE wh");
      for (let i = 0; i < 100 && engine.running; i++) await vi.advanceTimersByTimeAsync(0);
      expect(engine.running).toBe(false);
      expect(h.account.warehouse(id)).toBeNull();
      // 実体は止まったが、Accountへの停止の通知は失敗しているので稼働が残る。
      expect((await limitsRows(h, admin)).running_instances).toEqual([null, 1]);
      link.failInstanceStop = false;
      await vi.advanceTimersByTimeAsync(30_000);
      for (let i = 0; i < 100; i++) {
        if ((await limitsRows(h, admin)).running_instances?.[1] === 0) break;
        await vi.advanceTimersByTimeAsync(0);
      }
      const rows = await limitsRows(h, admin);
      expect(rows.running_instances).toEqual([null, 0]);
      // 停止の通知が届いた時刻（5秒＋再送30秒）で閉じる。実際の5秒より30秒多く数えるが二重には数えない。
      expect(rows.daily_run_time).toEqual([null, 35]);
      await vi.advanceTimersByTimeAsync(30_000);
      expect((await limitsRows(h, admin)).daily_run_time).toEqual([null, 35]);
    } finally {
      vi.useRealTimers();
    }
  });

  it("異常終了した実体は次の自動停止の判断でAccountから閉じ、再起動できる（検知までは多めに数える）", async () => {
    vi.useFakeTimers();
    try {
      vi.setSystemTime(new Date("2026-12-10T12:00:00Z"));
      const { h, admin } = await setup();
      const id = h.id("WH");
      const engine = h.engine("WH");
      expect(await drain(h.sql(admin, SELECT))).toBe(200);
      await vi.advanceTimersByTimeAsync(5_000);
      engine.running = false; // T0+5秒で実体が異常終了した
      await vi.advanceTimersByTimeAsync(55_000); // AUTO_SUSPEND=60秒の判断で気づく
      for (let i = 0; i < 100; i++) {
        if (h.account.warehouse(id)?.state === "STARTED" && engine.running) break;
        if (h.account.warehouse(id)?.state === "SUSPENDED" && !engine.running) break;
        await vi.advanceTimersByTimeAsync(0);
      }
      expect(engine.running).toBe(false);
      expect(h.account.warehouse(id)?.state).toBe("SUSPENDED");
      const rows = await limitsRows(h, admin);
      expect(rows.running_instances).toEqual([null, 0]);
      // 実際は5秒で止まっているが、次の判断（60秒）まで動いていたものとして数える（差は55秒で上限60秒以内）。
      expect(rows.daily_run_time).toEqual([null, 60]);
      // 次のクエリで再起動できる。
      expect(await drain(h.sql(admin, SELECT))).toBe(200);
      expect(engine.starts).toBe(2);
      expect(h.account.warehouse(id)?.state).toBe("STARTED");
    } finally {
      vi.useRealTimers();
    }
  });

  it("1日の実行時間を使い切ったら止め、秒数を一致させ、同じ日の再起動を拒否する", async () => {
    vi.useFakeTimers();
    try {
      vi.setSystemTime(new Date("2026-12-10T12:00:00Z"));
      const { h, admin } = await setup({ daily_run_seconds: 2 });
      await h.ok(admin, "ALTER WAREHOUSE wh SET AUTO_SUSPEND = 0");
      const engine = h.engine("WH");
      expect(await drain(h.sql(admin, SELECT))).toBe(200);
      await vi.advanceTimersByTimeAsync(2_000);
      for (let i = 0; i < 100; i++) {
        if (!engine.running && h.account.warehouse(h.id("WH"))?.state === "SUSPENDED") break;
        await vi.advanceTimersByTimeAsync(0);
      }
      expect(engine.running).toBe(false);
      expect(h.account.warehouse(h.id("WH"))?.state).toBe("SUSPENDED");
      const rows = await limitsRows(h, admin);
      expect(rows.running_instances).toEqual([null, 0]);
      expect(rows.daily_run_time).toEqual([2, 2]);
      expect(await errorCode(await h.sql(admin, SELECT))).toBe("RESOURCE_LIMIT_EXCEEDED");
      expect(engine.starts).toBe(1);
    } finally {
      vi.useRealTimers();
    }
  });

  it("実体の停止とAccountの停止通知の両方の失敗を検知し、再試行で二重に閉じない", async () => {
    const calls: string[] = [];
    let failPhysicalStop = true;
    let failReport = true;
    let pending = 0;
    let reportedStops = 0;
    const engine: EnginePort = {
      ensureRunning: async (size) => {
        calls.push(`start ${size}`);
      },
      stop: async (size) => {
        calls.push(`stop ${size}`);
        if (failPhysicalStop) throw new Error("stop failed");
      },
      execute: async () => new Response(),
      checkMappingPins: async () => true,
      cancel: async () => undefined,
    };
    const usage = {
      instanceStart: async (instance: string): Promise<InstanceGrant> => {
        calls.push(`account start ${instance}`);
        return { granted: true, renew_at: null };
      },
      instanceStop: async (instance: string): Promise<void> => {
        calls.push(`account stop ${instance}`);
        if (failReport) throw new Error("account unreachable");
        reportedStops++;
      },
      gateInstanceStop: async (): Promise<void> => undefined,
      storageAdded: async (): Promise<void> => undefined,
    };
    const metered = meteredEngine(
      engine,
      usage,
      "gate-1",
      () => "warehouse-1",
      () => undefined,
      () => {
        pending++;
      },
    );
    await metered.ensureRunning("XSMALL");
    await expect(metered.stop("XSMALL")).rejects.toThrow("stop failed");
    expect(metered.holds("XSMALL")).toBe(true);
    expect(pending).toBeGreaterThan(0);
    failPhysicalStop = false;
    await metered.stop("XSMALL");
    expect(metered.holds("XSMALL")).toBe(false);
    expect(await metered.flush()).toBe(false);
    failReport = false;
    expect(await metered.flush()).toBe(true);
    expect(calls.filter((c) => c === "account start warehouse-1@XSMALL@gate-1")).toHaveLength(1);
    expect(reportedStops).toBe(1);
    expect(await metered.flush()).toBe(true);
    expect(reportedStops).toBe(1);
    expect(pending).toBeGreaterThan(0);
  });
});
