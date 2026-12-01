// Budget DOの規則（docs/ops/cloudflare-cost-guard.md §3.2）。
import { describe, expect, it } from "vitest";
import {
  BudgetPolicy,
  DEFAULT_CONFIG,
  FREE_PER_MONTH,
  configFromEnv,
  costBeyondAllowance,
  usageOf,
  type BudgetConfig,
  type Lease,
  type LedgerStore,
} from "../src/budget";

class MemoryLedger implements LedgerStore {
  leases = new Map<string, Lease>();
  halted = false;
  leasesOverlapping(from: number): Lease[] {
    return [...this.leases.values()].filter((l) => (l.endedAt ?? l.expiresAt) > from).map((l) => ({ ...l }));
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
  setHalted(h: boolean): void {
    this.halted = h;
  }
}

/** 読めない・書けない台帳。 */
class BrokenLedger extends MemoryLedger {
  constructor(private readonly failOn: "read" | "write") {
    super();
  }
  override leasesOverlapping(from: number): Lease[] {
    if (this.failOn === "read") throw new Error("storage read failed");
    return super.leasesOverlapping(from);
  }
  override getHalted(): boolean {
    if (this.failOn === "read") throw new Error("storage read failed");
    return super.getHalted();
  }
  override get(id: string): Lease | null {
    if (this.failOn === "read") throw new Error("storage read failed");
    return super.get(id);
  }
  override insert(): void {
    throw new Error("storage write failed");
  }
}

const T0 = Date.UTC(2026, 11, 10, 12, 0, 0); // 2026-12-10
const MIN = 60_000;

function policy(store: LedgerStore = new MemoryLedger(), config: Partial<BudgetConfig> = {}) {
  let n = 0;
  return new BudgetPolicy(store, { ...DEFAULT_CONFIG, ...config }, () => `lease-${++n}`);
}

describe("起動の許可", () => {
  it("lite を許可し、連続稼働の上限と寿命を付けて台帳に書く", () => {
    const store = new MemoryLedger();
    const g = policy(store).acquire("WH", "lite", T0);
    expect(g.ok).toBe(true);
    if (!g.ok) return;
    expect(g.lease.runDeadline - T0).toBe(15 * MIN);
    expect(g.lease.expiresAt - T0).toBe(20 * MIN);
    expect(g.maxLifetimeSeconds).toBe(20 * 60);
    expect(store.leases.size).toBe(1);
  });

  it("許可リストにない種別を拒否する", () => {
    for (const t of ["standard-2", "standard-3", "dev", "", "LITE"]) {
      const g = policy().acquire("WH", t, T0);
      expect(g).toMatchObject({ ok: false, reason: "instance_type_not_allowed" });
    }
  });

  it("standard-4 は ALLOW_LARGE_INSTANCE=1 のときだけ許可する", () => {
    expect(policy().acquire("WH", "standard-4", T0)).toMatchObject({ ok: false, reason: "instance_type_not_allowed" });
    expect(policy(new MemoryLedger(), { allowLargeInstance: true }).acquire("WH", "standard-4", T0).ok).toBe(true);
    expect(configFromEnv({ ALLOW_LARGE_INSTANCE: "1" }).allowLargeInstance).toBe(true);
    expect(configFromEnv({ ALLOW_LARGE_INSTANCE: "true" }).allowLargeInstance).toBe(false);
    expect(configFromEnv({}).allowLargeInstance).toBe(false);
  });

  it("同時稼働は1。別のウェアハウスの起動を拒否し、止めた後なら許可する", () => {
    const store = new MemoryLedger();
    const p = policy(store);
    const a = p.acquire("A", "lite", T0);
    expect(a.ok).toBe(true);
    expect(p.acquire("B", "lite", T0 + MIN)).toMatchObject({ ok: false, reason: "concurrency_limit" });
    if (a.ok) p.release(a.lease.id, T0 + 2 * MIN);
    expect(p.acquire("B", "lite", T0 + 3 * MIN).ok).toBe(true);
  });

  it("終了の通知が来なくても、寿命（--max-lifetime）を過ぎた稼働は同時稼働に数えない", () => {
    const store = new MemoryLedger();
    const p = policy(store);
    expect(p.acquire("A", "lite", T0).ok).toBe(true);
    expect(p.acquire("B", "lite", T0 + 19 * MIN)).toMatchObject({ ok: false, reason: "concurrency_limit" });
    expect(p.acquire("B", "lite", T0 + 20 * MIN).ok).toBe(true);
  });

  it("同じウェアハウスの再起動は、古い稼働を閉じて置き換える", () => {
    const store = new MemoryLedger();
    const p = policy(store);
    const a = p.acquire("A", "lite", T0);
    const b = p.acquire("A", "lite", T0 + MIN);
    expect(b.ok).toBe(true);
    if (!a.ok) return;
    expect(store.get(a.lease.id)?.endedAt).toBe(T0 + MIN);
  });

  it("停止スイッチ（変数でも台帳でも）で拒否する", () => {
    expect(policy(new MemoryLedger(), { halted: true }).acquire("A", "lite", T0)).toMatchObject({
      ok: false,
      reason: "halted",
    });
    const p = policy();
    p.setHalted(true);
    expect(p.acquire("A", "lite", T0)).toMatchObject({ ok: false, reason: "halted" });
    p.setHalted(false);
    expect(p.acquire("A", "lite", T0).ok).toBe(true);
    expect(configFromEnv({ CONTAINERS_HALT: "1" }).halted).toBe(true);
  });
});

describe("fail closed", () => {
  it("台帳を読めなければ起動を拒否する", () => {
    const g = policy(new BrokenLedger("read"), {}).acquire("A", "lite", T0);
    expect(g).toMatchObject({ ok: false, reason: "ledger_unavailable" });
  });

  it("台帳に書けなければ起動を拒否する", () => {
    const g = policy(new BrokenLedger("write")).acquire("A", "lite", T0);
    expect(g).toMatchObject({ ok: false, reason: "ledger_unavailable" });
  });

  it("走っている稼働も、台帳を読めなければ止める", () => {
    const store = new MemoryLedger();
    const g = policy(store).acquire("A", "lite", T0);
    if (!g.ok) throw new Error("expected a grant");
    const broken = new BrokenLedger("read");
    broken.leases = store.leases;
    expect(policy(broken).heartbeat(g.lease.id, T0 + MIN)).toEqual({ continue: false, reason: "ledger_unavailable" });
  });

  it("変数が読めなければ既定値（安全な側）に倒す", () => {
    const c = configFromEnv({ MAX_RUN_SECONDS: "abc", OVERAGE_USD: "-5", MAX_CONCURRENT_CONTAINERS: "0" });
    expect(c.maxRunSeconds).toBe(DEFAULT_CONFIG.maxRunSeconds);
    expect(c.overageUsd).toBe(DEFAULT_CONFIG.overageUsd);
    expect(c.maxConcurrent).toBe(1);
  });

  it("秒数の設定は正の整数だけを受け、--max-lifetime も整数になる", () => {
    const c = configFromEnv({ MAX_RUN_SECONDS: "45.5", LIFETIME_MARGIN_SECONDS: "0.5" });
    expect(c.maxRunSeconds).toBe(DEFAULT_CONFIG.maxRunSeconds);
    expect(c.lifetimeMarginSeconds).toBe(DEFAULT_CONFIG.lifetimeMarginSeconds);
    const g = policy(new MemoryLedger(), configFromEnv({ MAX_RUN_SECONDS: "45", LIFETIME_MARGIN_SECONDS: "30" })).acquire(
      "A",
      "lite",
      T0,
    );
    expect(g.ok && g.maxLifetimeSeconds).toBe(75);
    expect(Number.isInteger(g.ok ? g.maxLifetimeSeconds : NaN)).toBe(true);
  });
});

describe("連続稼働の上限と停止", () => {
  it("連続稼働の上限（15分）を過ぎたら、続けさせない", () => {
    const p = policy();
    const g = p.acquire("A", "lite", T0);
    if (!g.ok) throw new Error("expected a grant");
    expect(p.heartbeat(g.lease.id, T0 + 14 * MIN)).toEqual({ continue: true });
    expect(p.heartbeat(g.lease.id, T0 + 15 * MIN)).toEqual({ continue: false, reason: "max_run" });
  });

  it("06cの設定（90分）では90分まで続けられる", () => {
    const p = policy(new MemoryLedger(), { maxRunSeconds: 5400, allowLargeInstance: true });
    const g = p.acquire("A", "standard-4", T0);
    if (!g.ok) throw new Error("expected a grant");
    expect(g.maxLifetimeSeconds).toBe(5400 + 300);
    expect(p.heartbeat(g.lease.id, T0 + 89 * MIN).continue).toBe(true);
    expect(p.heartbeat(g.lease.id, T0 + 90 * MIN).continue).toBe(false);
  });

  it("停止スイッチが入ったら、走っている稼働を止める", () => {
    const p = policy();
    const g = p.acquire("A", "lite", T0);
    if (!g.ok) throw new Error("expected a grant");
    p.setHalted(true);
    expect(p.heartbeat(g.lease.id, T0 + MIN)).toEqual({ continue: false, reason: "halted" });
  });

  it("停止を書いた稼働と、知らない稼働は続けさせない", () => {
    const p = policy();
    const g = p.acquire("A", "lite", T0);
    if (!g.ok) throw new Error("expected a grant");
    p.release(g.lease.id, T0 + MIN);
    expect(p.heartbeat(g.lease.id, T0 + 2 * MIN)).toEqual({ continue: false, reason: "lease_ended" });
    expect(p.heartbeat("nope", T0)).toEqual({ continue: false, reason: "lease_ended" });
  });
});

describe("月の累計（CPU使用率100%と仮定）", () => {
  it("standard-4 の1時間は約0.40ドル（cost-guard §3.4）", () => {
    const lease: Lease = {
      id: "x",
      warehouse: "A",
      instanceType: "standard-4",
      startedAt: T0,
      runDeadline: T0,
      expiresAt: T0 + 3600_000,
      endedAt: T0 + 3600_000,
    };
    const u = usageOf([lease], T0, T0, true);
    expect(u.vcpuSeconds).toBe(4 * 3600);
    // 無料分を差し引かない（freeFraction 0）単価の合計
    expect(costBeyondAllowance(u, 0)).toBeCloseTo(0.288 + 0.108 + 0.00504, 4);
  });

  it("台帳に残る古い種別（basic）や知らない種別の稼働でも、累計を計算でき、起動を判定できる", () => {
    const store = new MemoryLedger();
    const old = (id: string, type: string): Lease => ({
      id,
      warehouse: "A",
      instanceType: type as Lease["instanceType"],
      startedAt: T0,
      runDeadline: T0,
      expiresAt: T0 + 60_000,
      endedAt: T0 + 60_000,
    });
    store.insert(old("b", "basic"));
    store.insert(old("u", "gone-type"));
    const u = usageOf(store.leasesOverlapping(T0), T0, T0, true);
    expect(u.vcpuSeconds).toBeCloseTo(0.25 * 60 + 4 * 60, 6); // 知らない種別は standard-4 として数える
    expect(policy(store).acquire("B", "lite", T0 + 120_000).ok).toBe(true);
  });

  it("無料分の80%＋2ドルを超える見込みなら、起動を拒否する", () => {
    const store = new MemoryLedger();
    const monthStart = Date.UTC(2026, 11, 1);
    // standard-4 を（無料分のCPU 375 vCPU分の80% = 300 vCPU分 = 75分）＋2ドル分（約5時間）より少し少なく使った
    const freeMinutes = (FREE_PER_MONTH.vcpu * 0.8) / 60 / 4;
    const usedMs = (freeMinutes + 4.9 * 60) * MIN;
    store.insert({
      id: "old",
      warehouse: "A",
      instanceType: "standard-4",
      startedAt: monthStart,
      runDeadline: monthStart,
      expiresAt: monthStart + usedMs,
      endedAt: monthStart + usedMs,
    });
    const p = policy(store, { allowLargeInstance: true, maxRunSeconds: 5400 });
    // 次の standard-4 が寿命（95分）まで動くと2ドルを超える
    expect(p.acquire("A", "standard-4", T0)).toMatchObject({ ok: false, reason: "monthly_budget" });
    // lite の20分なら収まる
    expect(p.acquire("A", "lite", T0).ok).toBe(true);
  });

  it("前の月の稼働は数えない", () => {
    const store = new MemoryLedger();
    const lastMonth = Date.UTC(2026, 10, 1);
    store.insert({
      id: "old",
      warehouse: "A",
      instanceType: "standard-4",
      startedAt: lastMonth,
      runDeadline: lastMonth,
      expiresAt: lastMonth + 20 * 3600_000,
      endedAt: lastMonth + 20 * 3600_000,
    });
    expect(policy(store, { allowLargeInstance: true }).acquire("A", "standard-4", T0).ok).toBe(true);
  });

  it("月の上限を超えたら、走っている稼働を止める", () => {
    const store = new MemoryLedger();
    const p = policy(store);
    const g = p.acquire("A", "lite", T0);
    if (!g.ok) throw new Error("expected a grant");
    // 上限を下げた設定で同じ台帳を見る（変数を変えて再デプロイした場合）
    const strict = policy(store, { freeFraction: 0, overageUsd: 0 });
    expect(strict.heartbeat(g.lease.id, T0 + MIN)).toEqual({ continue: false, reason: "monthly_budget" });
  });
});
