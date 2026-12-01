// ContainersのCost Guard（計画06b、docs/ops/cloudflare-cost-guard.md §3）。
//
// Budget DO（名前 "global" の1個）が持つ規則を、Durable Objectから切り離した純粋な実装にする。
// 台帳の読み書きは LedgerStore を通し、読み書きに失敗したら起動を拒否する（fail closed）。
//
// 見積もりは「CPU使用率100%」と仮定する（Containersの課金はCPUは使った分だが、上限側に倒す）。

// `basic` は durable_object の方式では起動のときに受け付けられない（Containersの文書 Scheduling Policy、2026-12-02）。
export const INSTANCE_TYPES = ["lite", "standard-1", "standard-4"] as const;
export type InstanceType = (typeof INSTANCE_TYPES)[number];

export function isInstanceType(v: unknown): v is InstanceType {
  return typeof v === "string" && (INSTANCE_TYPES as readonly string[]).includes(v);
}

type Spec = { vcpu: number; memoryGiB: number; diskGB: number };

/**
 * インスタンス種別の資源（Containers Limits、2026-11-30）。起動を許可しなくなった種別（`basic`）も残す。
 * 台帳には前の版が書いた稼働が残りうるので、累計の計算で引けないと、その月の判定がすべて失敗する。
 */
export const INSTANCE_SPECS: Record<InstanceType | "basic", Spec> = {
  lite: { vcpu: 1 / 16, memoryGiB: 0.25, diskGB: 2 },
  basic: { vcpu: 1 / 4, memoryGiB: 1, diskGB: 4 },
  "standard-1": { vcpu: 1 / 2, memoryGiB: 4, diskGB: 8 },
  "standard-4": { vcpu: 4, memoryGiB: 12, diskGB: 20 },
};

/** 単価（Containers Pricing、2026-11-30）。秒あたりのドル。 */
export const PRICE_PER_SECOND = {
  vcpu: 0.00002, // 0.072ドル/vCPU時
  memoryGiB: 0.0000025, // 0.009ドル/GiB時
  diskGB: 0.00000007, // 0.000252ドル/GB時
} as const;

/** Workers Paidの月の無料分（秒単位にした値）。 */
export const FREE_PER_MONTH = {
  vcpu: 375 * 60, // 375 vCPU分
  memoryGiB: 25 * 3600, // 25 GiB時
  diskGB: 200 * 3600, // 200 GB時
} as const;

/** 台帳の1行。稼働の1回分。時刻はミリ秒。 */
export interface Lease {
  id: string;
  warehouse: string;
  instanceType: InstanceType;
  startedAt: number;
  /** 連続稼働の上限（ウェアハウスDOのalarmで止める時刻）。 */
  runDeadline: number;
  /** Containerの `--max-lifetime` が切れる時刻。これを過ぎた稼働は、終了の通知がなくても止まったとみなす。 */
  expiresAt: number;
  endedAt: number | null;
}

/** 台帳。DOではSQLite、テストではメモリ上。どの操作も例外を投げうる。 */
export interface LedgerStore {
  /** `from` 以降に（見積もり上）動いていた可能性のある稼働。 */
  leasesOverlapping(from: number): Lease[];
  insert(lease: Lease): void;
  end(id: string, at: number): void;
  get(id: string): Lease | null;
  /** 手動の停止スイッチ。 */
  getHalted(): boolean;
  setHalted(halted: boolean): void;
}

export interface BudgetConfig {
  /** `standard-4` を許可する（計画06cの測定の間だけ）。 */
  allowLargeInstance: boolean;
  /** 停止スイッチ（変数）。真なら新規の起動を拒否し、走っているものを止める。 */
  halted: boolean;
  /** 同時に稼働できる数。 */
  maxConcurrent: number;
  /** 1回の連続稼働の上限（秒）。 */
  maxRunSeconds: number;
  /** `--max-lifetime` を連続稼働の上限より長くする余裕（秒）。 */
  lifetimeMarginSeconds: number;
  /** 無料分のうち、ここまでは使ってよい割合。 */
  freeFraction: number;
  /** 無料分の `freeFraction` を超えた分に許す金額（ドル）。 */
  overageUsd: number;
}

export const DEFAULT_CONFIG: BudgetConfig = {
  allowLargeInstance: false,
  halted: false,
  maxConcurrent: 1,
  maxRunSeconds: 15 * 60,
  lifetimeMarginSeconds: 5 * 60,
  freeFraction: 0.8,
  overageUsd: 2,
};

/** wranglerの変数から設定を作る。値が読めなければ安全な側（既定値・許可しない）に倒す。 */
export function configFromEnv(env: Record<string, unknown>): BudgetConfig {
  const num = (k: string, d: number, min: number) => {
    const v = env[k];
    if (typeof v !== "string" || v === "") return d;
    const n = Number(v);
    return Number.isFinite(n) && n >= min ? n : d;
  };
  const seconds = (k: string, d: number) => {
    const n = num(k, d, 1);
    return Number.isSafeInteger(n) ? n : d;
  };
  return {
    allowLargeInstance: env.ALLOW_LARGE_INSTANCE === "1",
    halted: env.CONTAINERS_HALT === "1",
    maxConcurrent: Math.floor(num("MAX_CONCURRENT_CONTAINERS", DEFAULT_CONFIG.maxConcurrent, 1)),
    // エンジンの --max-lifetime は整数の秒しか受けないので、秒数は正の整数だけを受ける。
    maxRunSeconds: seconds("MAX_RUN_SECONDS", DEFAULT_CONFIG.maxRunSeconds),
    lifetimeMarginSeconds: seconds("LIFETIME_MARGIN_SECONDS", DEFAULT_CONFIG.lifetimeMarginSeconds),
    freeFraction: Math.min(1, num("FREE_FRACTION", DEFAULT_CONFIG.freeFraction, 0)),
    overageUsd: num("OVERAGE_USD", DEFAULT_CONFIG.overageUsd, 0),
  };
}

/** UTCの月の初め（請求期間の近似。実際の請求期間の初日とはずれうる）。 */
export function monthStart(now: number): number {
  const d = new Date(now);
  return Date.UTC(d.getUTCFullYear(), d.getUTCMonth(), 1);
}

export interface Usage {
  vcpuSeconds: number;
  memoryGiBSeconds: number;
  diskGBSeconds: number;
}

function addUsage(u: Usage, type: InstanceType, seconds: number): void {
  if (seconds <= 0) return;
  // 知らない種別（台帳の古い行など）は、いちばん大きい種別として多めに数える。
  const s = (INSTANCE_SPECS as Record<string, Spec | undefined>)[type] ?? INSTANCE_SPECS["standard-4"];
  u.vcpuSeconds += s.vcpu * seconds;
  u.memoryGiBSeconds += s.memoryGiB * seconds;
  u.diskGBSeconds += s.diskGB * seconds;
}

/**
 * 月の累計。`worstCase` が真なら、終わっていない稼働を `expiresAt` まで動くものとして数える
 * （起動の判定に使う）。偽なら `now` までを数える（停止の判定と表示に使う）。
 */
export function usageOf(leases: Lease[], from: number, now: number, worstCase: boolean): Usage {
  const u: Usage = { vcpuSeconds: 0, memoryGiBSeconds: 0, diskGBSeconds: 0 };
  for (const l of leases) {
    const end = l.endedAt ?? (worstCase ? l.expiresAt : Math.min(now, l.expiresAt));
    addUsage(u, l.instanceType, (end - Math.max(l.startedAt, from)) / 1000);
  }
  return u;
}

/** 無料分の `freeFraction` を超えた分の金額（ドル）。 */
export function costBeyondAllowance(u: Usage, freeFraction: number): number {
  const over = (used: number, free: number) => Math.max(0, used - free * freeFraction);
  return (
    over(u.vcpuSeconds, FREE_PER_MONTH.vcpu) * PRICE_PER_SECOND.vcpu +
    over(u.memoryGiBSeconds, FREE_PER_MONTH.memoryGiB) * PRICE_PER_SECOND.memoryGiB +
    over(u.diskGBSeconds, FREE_PER_MONTH.diskGB) * PRICE_PER_SECOND.diskGB
  );
}

export type DenyReason =
  | "halted"
  | "instance_type_not_allowed"
  | "concurrency_limit"
  | "monthly_budget"
  | "ledger_unavailable";

export interface Grant {
  ok: true;
  lease: Lease;
  /** Containerに渡す `--max-lifetime`（秒）。 */
  maxLifetimeSeconds: number;
}

export interface Denial {
  ok: false;
  reason: DenyReason;
  detail?: string;
}

export interface HeartbeatResult {
  continue: boolean;
  reason?: DenyReason | "lease_ended" | "max_run";
}

export interface BudgetStatus {
  month: string;
  halted: boolean;
  config: BudgetConfig;
  active: Lease[];
  usedSoFar: Usage;
  committed: Usage;
  costBeyondAllowanceUsd: number;
  committedCostBeyondAllowanceUsd: number;
}

function active(leases: Lease[], now: number): Lease[] {
  return leases.filter((l) => l.endedAt === null && l.expiresAt > now);
}

export class BudgetPolicy {
  constructor(
    private readonly store: LedgerStore,
    private readonly config: BudgetConfig,
    private readonly newId: () => string = () => crypto.randomUUID(),
  ) {}

  private halted(): boolean {
    return this.config.halted || this.store.getHalted();
  }

  /** 起動の許可を求める。台帳を読み書きできなければ拒否する。 */
  acquire(warehouse: string, instanceType: string, now: number): Grant | Denial {
    try {
      return this.acquireUnchecked(warehouse, instanceType, now);
    } catch (e) {
      return { ok: false, reason: "ledger_unavailable", detail: String(e) };
    }
  }

  private acquireUnchecked(warehouse: string, instanceType: string, now: number): Grant | Denial {
    if (this.halted()) return { ok: false, reason: "halted" };
    if (!isInstanceType(instanceType)) {
      return { ok: false, reason: "instance_type_not_allowed", detail: String(instanceType) };
    }
    if (instanceType === "standard-4" && !this.config.allowLargeInstance) {
      return { ok: false, reason: "instance_type_not_allowed", detail: "standard-4 needs ALLOW_LARGE_INSTANCE=1" };
    }
    const from = monthStart(now);
    const leases = this.store.leasesOverlapping(from);
    const running = active(leases, now);
    // 同じウェアハウスの古い稼働は、DOが1つのContainerしか持たないので、新しい起動で置き換わる。
    const others = running.filter((l) => l.warehouse !== warehouse);
    if (others.length >= this.config.maxConcurrent) {
      return { ok: false, reason: "concurrency_limit", detail: others.map((l) => l.warehouse).join(",") };
    }
    const maxLifetimeSeconds = this.config.maxRunSeconds + this.config.lifetimeMarginSeconds;
    const lease: Lease = {
      id: this.newId(),
      warehouse,
      instanceType,
      startedAt: now,
      runDeadline: now + this.config.maxRunSeconds * 1000,
      expiresAt: now + maxLifetimeSeconds * 1000,
      endedAt: null,
    };
    // 新しい稼働が `--max-lifetime` まで動いても、月の上限に収まるときだけ許可する。
    const ownStale = running.filter((l) => l.warehouse === warehouse);
    const projected = usageOf(
      leases.map((l) => (ownStale.includes(l) ? { ...l, endedAt: now } : l)).concat([lease]),
      from,
      now,
      true,
    );
    const cost = costBeyondAllowance(projected, this.config.freeFraction);
    if (cost > this.config.overageUsd) {
      return { ok: false, reason: "monthly_budget", detail: `projected ${cost.toFixed(4)} USD` };
    }
    for (const l of ownStale) this.store.end(l.id, now);
    this.store.insert(lease);
    return { ok: true, lease, maxLifetimeSeconds };
  }

  /** 走っている稼働を続けてよいか。台帳を読めなければ止める（fail closed）。 */
  heartbeat(leaseId: string, now: number): HeartbeatResult {
    try {
      if (this.halted()) return { continue: false, reason: "halted" };
      const lease = this.store.get(leaseId);
      if (lease === null || lease.endedAt !== null || lease.expiresAt <= now) {
        return { continue: false, reason: "lease_ended" };
      }
      if (now >= lease.runDeadline) return { continue: false, reason: "max_run" };
      const from = monthStart(now);
      const used = usageOf(this.store.leasesOverlapping(from), from, now, false);
      if (costBeyondAllowance(used, this.config.freeFraction) > this.config.overageUsd) {
        return { continue: false, reason: "monthly_budget" };
      }
      return { continue: true };
    } catch {
      return { continue: false, reason: "ledger_unavailable" };
    }
  }

  /** 停止を台帳に書く。何度呼んでもよい。 */
  release(leaseId: string, now: number): void {
    const lease = this.store.get(leaseId);
    if (lease !== null && lease.endedAt === null) {
      this.store.end(leaseId, Math.min(now, lease.expiresAt));
    }
  }

  setHalted(halted: boolean): void {
    this.store.setHalted(halted);
  }

  status(now: number): BudgetStatus {
    const from = monthStart(now);
    const leases = this.store.leasesOverlapping(from);
    const usedSoFar = usageOf(leases, from, now, false);
    const committed = usageOf(leases, from, now, true);
    return {
      month: new Date(from).toISOString().slice(0, 7),
      halted: this.halted(),
      config: this.config,
      active: active(leases, now),
      usedSoFar,
      committed,
      costBeyondAllowanceUsd: costBeyondAllowance(usedSoFar, this.config.freeFraction),
      committedCostBeyondAllowanceUsd: costBeyondAllowance(committed, this.config.freeFraction),
    };
  }
}
