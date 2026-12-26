// Budget DOの規則（docs/ops/cloudflare-cost-guard.md §3.2）。
import { describe, expect, it } from "vitest";
import {
  BudgetPolicy,
  DEFAULT_CONFIG,
  FREE_PER_MONTH,
  SqlLedger,
  configFromEnv,
  costBeyondAllowance,
  estimatedBill,
  leaseKind,
  usageOf,
  type BudgetConfig,
  type Lease,
  type LedgerStore,
  type SqlExecutor,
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

describe("管理用の計上と停止時刻・表示", () => {
  it("管理用も同じ台帳で数え、同時1台に限る。既存の2引数は warehouse のまま", () => {
    const store = new MemoryLedger();
    const p = policy(store, { maxConcurrent: 2 });
    const wh = p.acquire("WH", "lite", T0);
    expect(wh.ok).toBe(true);
    if (!wh.ok) return;
    expect(leaseKind(wh.lease)).toBe("warehouse");
    expect(wh.lease.kind).toBe("warehouse");
    const mg = p.acquire("MGMT", "lite", T0 + MIN, "management");
    expect(mg.ok).toBe(true);
    if (!mg.ok) return;
    expect(leaseKind(mg.lease)).toBe("management");
    expect(p.acquire("MGMT2", "lite", T0 + MIN, "management")).toMatchObject({
      ok: false,
      reason: "concurrency_limit",
      detail: "management",
    });
    const status = p.status(T0 + 2 * MIN);
    expect(status.usedSeconds).toBe(180); // WH 120秒 + 管理用 60秒
    expect(status.committedSeconds).toBe(2400); // WH 1200秒 + 管理用 1200秒
    expect(status.byKind.warehouse).toEqual({ usedSeconds: 120, committedSeconds: 1200 });
    expect(status.byKind.management).toEqual({ usedSeconds: 60, committedSeconds: 1200 });
    expect(status.active.map((l) => leaseKind(l)).sort()).toEqual(["management", "warehouse"]);
    expect(status.usedSoFar.vcpuSeconds).toBeCloseTo(120 / 16 + 60 / 16, 9);
    // 全体の同時稼働の上限にも管理用が数えられる。
    const one = policy(new MemoryLedger(), { maxConcurrent: 1 });
    expect(one.acquire("WH", "lite", T0).ok).toBe(true);
    expect(one.acquire("MGMT", "lite", T0, "management")).toMatchObject({ ok: false, reason: "concurrency_limit" });
    // 知らない用途は拒否する。
    expect(policy().acquire("WH", "lite", T0, "cron" as never)).toMatchObject({ ok: false, reason: "invalid_kind" });
  });

  it("古い台帳の kind なしの行は warehouse として秒数を数える", () => {
    const store = new MemoryLedger();
    store.insert({
      id: "old",
      warehouse: "A",
      instanceType: "lite",
      startedAt: T0,
      runDeadline: T0 + 60_000,
      expiresAt: T0 + 60_000,
      endedAt: T0 + 60_000,
    });
    const s = policy(store).status(T0 + 60_000);
    expect(s.usedSeconds).toBe(60);
    expect(s.byKind.warehouse).toEqual({ usedSeconds: 60, committedSeconds: 60 });
    expect(s.byKind.management).toEqual({ usedSeconds: 0, committedSeconds: 0 });
  });

  it("停止の知らせが遅れても実際の停止時刻で閉じ、寿命と開始より前に出ない", () => {
    const store = new MemoryLedger();
    const p = policy(store);
    const g = p.acquire("A", "lite", T0);
    if (!g.ok) throw new Error("expected a grant");
    p.release(g.lease.id, T0 + 10 * MIN, T0 + 5 * MIN);
    expect(store.get(g.lease.id)?.endedAt).toBe(T0 + 5 * MIN);
    expect(p.status(T0 + 10 * MIN).usedSeconds).toBe(300);
    // 二度目・寿命を過ぎた時刻は変えない。
    p.release(g.lease.id, T0 + 20 * MIN, T0 + 2 * MIN);
    expect(store.get(g.lease.id)?.endedAt).toBe(T0 + 5 * MIN);
    const late = p.acquire("B", "lite", T0 + 30 * MIN);
    if (!late.ok) throw new Error("expected a grant");
    p.release(late.lease.id, T0 + 30 * MIN + 25 * MIN, T0 + 30 * MIN + 23 * MIN);
    expect(store.get(late.lease.id)?.endedAt).toBe(late.lease.expiresAt);
    const early = p.acquire("C", "lite", T0 + 60 * MIN);
    if (!early.ok) throw new Error("expected a grant");
    p.release(early.lease.id, T0 + 61 * MIN, T0);
    expect(store.get(early.lease.id)?.endedAt).toBe(T0 + 60 * MIN);
  });

  it("利用上限（予算の管理上限）と請求の見込みを区別して表示する", () => {
    // lite の無料枠は100時間ぶん。90時間（90%）は80%の管理上限を超えるが、無料枠の内なので請求見込みは0。
    const at90 = new MemoryLedger();
    at90.insert({
      id: "h90",
      warehouse: "A",
      instanceType: "lite",
      startedAt: T0,
      runDeadline: T0,
      expiresAt: T0 + 90 * 3600_000,
      endedAt: T0 + 90 * 3600_000,
    });
    const s90 = policy(at90).status(T0 + 90 * 3600_000);
    expect(s90.usedSeconds).toBe(90 * 3600);
    expect(s90.budgetLimitUsd).toBe(DEFAULT_CONFIG.overageUsd);
    expect(s90.budgetUsedUsd).toBeCloseTo(0.07254, 5);
    expect(s90.costBeyondAllowanceUsd).toBeCloseTo(s90.budgetUsedUsd, 10);
    expect(s90.budgetRemainingUsd).toBeCloseTo(DEFAULT_CONFIG.overageUsd - 0.07254, 5);
    expect(s90.estimatedBillUsd).toBe(0);
    expect(s90.committedEstimatedBillUsd).toBe(0);
    // 110時間（無料枠の110%）は10%分が請求見込み。管理上限の消化額は30%分。
    const at110 = new MemoryLedger();
    at110.insert({
      id: "h110",
      warehouse: "A",
      instanceType: "lite",
      startedAt: T0,
      runDeadline: T0,
      expiresAt: T0 + 110 * 3600_000,
      endedAt: T0 + 110 * 3600_000,
    });
    const s110 = policy(at110).status(T0 + 110 * 3600_000);
    expect(s110.budgetUsedUsd).toBeCloseTo(0.21762, 5);
    expect(s110.estimatedBillUsd).toBeCloseTo(0.07254, 5);
    expect(s110.committedEstimatedBillUsd).toBeCloseTo(s110.estimatedBillUsd, 10);
    expect(estimatedBill(s110.usedSoFar)).toBeCloseTo(s110.estimatedBillUsd, 10);
  });
});

/** Node標準の実SQLite（node:sqlite）を開く。apps/warehouseの型設定にNode型を足さずに使う。 */
function openSqlite(): {
  exec(sql: string): void;
  prepare(sql: string): { all(...params: unknown[]): Record<string, unknown>[] };
} {
  const proc = (globalThis as unknown as {
    process: { getBuiltinModule(id: string): unknown };
  }).process;
  const mod = proc.getBuiltinModule("node:sqlite") as {
    DatabaseSync: new (path: string) => {
      exec(sql: string): void;
      prepare(sql: string): { all(...params: unknown[]): Record<string, unknown>[] };
    };
  };
  return new mod.DatabaseSync(":memory:");
}

describe("Budget台帳の実SQLite移行", () => {
  it("旧台帳（kind列なし）に実SQLiteでkind列を足し、旧行をwarehouse・新規管理用をmanagementとして読む", () => {
    const db = openSqlite();
    // 前の版（kind列なし）の台帳。
    db.exec(`CREATE TABLE leases (
      id TEXT PRIMARY KEY,
      warehouse TEXT NOT NULL,
      instance_type TEXT NOT NULL,
      started_at INTEGER NOT NULL,
      run_deadline INTEGER NOT NULL,
      expires_at INTEGER NOT NULL,
      ended_at INTEGER
    )`);
    db.exec("CREATE INDEX leases_expires ON leases (expires_at)");
    db.exec("CREATE TABLE switches (name TEXT PRIMARY KEY, value INTEGER NOT NULL)");
    db.prepare(
      "INSERT INTO leases (id, warehouse, instance_type, started_at, run_deadline, expires_at, ended_at) VALUES (?, ?, ?, ?, ?, ?, NULL)",
    ).all("old", "WH", "lite", T0, T0 + 20 * MIN, T0 + 20 * MIN);

    const adapter: SqlExecutor = {
      exec(query: string, ...bindings: unknown[]) {
        // SqlStorage.exec と同じく呼び出し時に実行する（デリゲートを遅らせると列の有無の検査が動かない）。
        const rows = db.prepare(query).all(...bindings);
        return { toArray: () => rows };
      },
    };
    const ledger = new SqlLedger(adapter);
    expect(ledger.get("old")).toMatchObject({
      id: "old",
      warehouse: "WH",
      instanceType: "lite",
      kind: "warehouse",
      endedAt: null,
    });
    const columns = db
      .prepare("PRAGMA table_info(leases)")
      .all()
      .map((row) => String(row.name));
    expect(columns).toContain("kind");

    // 旧Policyと同じ台帳に、管理用の新しい稼働を書き込む。
    const policy = new BudgetPolicy(ledger, { ...DEFAULT_CONFIG, maxConcurrent: 2 }, () => "mg-1");
    const grant = policy.acquire("MGMT", "lite", T0 + MIN, "management");
    expect(grant.ok).toBe(true);
    if (!grant.ok) return;
    expect(ledger.get(grant.lease.id)?.kind).toBe("management");
    expect(
      ledger
        .leasesOverlapping(T0)
        .map((l) => l.id)
        .sort(),
    ).toEqual(["mg-1", "old"]);
    // もう一度開いても移行は繰り返されず、既存行とkindが保たれる。
    const reopened = new SqlLedger(adapter);
    expect(reopened.get("old")?.kind).toBe("warehouse");
    expect(reopened.get(grant.lease.id)?.kind).toBe("management");
    reopened.setHalted(true);
    expect(reopened.getHalted()).toBe(true);
  });
});
