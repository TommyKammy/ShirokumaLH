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

/** 稼働の用途。管理用（3B-01）は `management` を付けて計上し、既存の呼び出しは `warehouse` のまま。 */
export const LEASE_KINDS = ["warehouse", "management"] as const;
export type LeaseKind = (typeof LEASE_KINDS)[number];

export function isLeaseKind(v: unknown): v is LeaseKind {
  return typeof v === "string" && (LEASE_KINDS as readonly string[]).includes(v);
}

/** 台帳の1行。稼働の1回分。時刻はミリ秒。 */
export interface Lease {
  id: string;
  warehouse: string;
  instanceType: InstanceType;
  /** 古い台帳の行にはない（warehouseとして扱う）。 */
  kind?: LeaseKind;
  startedAt: number;
  /** 連続稼働の上限（ウェアハウスDOのalarmで止める時刻）。 */
  runDeadline: number;
  /** Containerの `--max-lifetime` が切れる時刻。これを過ぎた稼働は、終了の通知がなくても止まったとみなす。 */
  expiresAt: number;
  endedAt: number | null;
}

export function leaseKind(lease: Lease): LeaseKind {
  return lease.kind === "management" ? "management" : "warehouse";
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

/** SQLiteの実行に必要な最小の形（DOの SqlStorage とテストの実SQLiteアダプターで共有する）。 */
export interface SqlExecutor {
  exec(query: string, ...bindings: any[]): { toArray(): Record<string, unknown>[] };
}

/** 台帳をSQLiteに置く。`kind` 列のない旧台帳には起動時に列を足し、旧行を warehouse として読む。 */
export class SqlLedger implements LedgerStore {
  constructor(private readonly sql: SqlExecutor) {
    sql.exec(`CREATE TABLE IF NOT EXISTS leases (
      id TEXT PRIMARY KEY,
      warehouse TEXT NOT NULL,
      instance_type TEXT NOT NULL,
      kind TEXT,
      started_at INTEGER NOT NULL,
      run_deadline INTEGER NOT NULL,
      expires_at INTEGER NOT NULL,
      ended_at INTEGER
    )`);
    let hasKind = true;
    try {
      sql.exec("SELECT kind FROM leases LIMIT 1");
    } catch {
      hasKind = false;
    }
    if (!hasKind) sql.exec("ALTER TABLE leases ADD COLUMN kind TEXT");
    sql.exec("CREATE INDEX IF NOT EXISTS leases_expires ON leases (expires_at)");
    sql.exec("CREATE TABLE IF NOT EXISTS switches (name TEXT PRIMARY KEY, value INTEGER NOT NULL)");
  }

  private static toLease(r: Record<string, unknown>): Lease {
    return {
      id: String(r.id),
      warehouse: String(r.warehouse),
      instanceType: String(r.instance_type) as InstanceType,
      kind: isLeaseKind(r.kind) ? r.kind : "warehouse",
      startedAt: Number(r.started_at),
      runDeadline: Number(r.run_deadline),
      expiresAt: Number(r.expires_at),
      endedAt: r.ended_at === null ? null : Number(r.ended_at),
    };
  }

  leasesOverlapping(from: number): Lease[] {
    return this.sql
      .exec("SELECT * FROM leases WHERE COALESCE(ended_at, expires_at) > ?", from)
      .toArray()
      .map(SqlLedger.toLease);
  }

  insert(l: Lease): void {
    this.sql.exec(
      "INSERT INTO leases (id, warehouse, instance_type, kind, started_at, run_deadline, expires_at, ended_at) VALUES (?, ?, ?, ?, ?, ?, ?, NULL)",
      l.id,
      l.warehouse,
      l.instanceType,
      l.kind ?? "warehouse",
      l.startedAt,
      l.runDeadline,
      l.expiresAt,
    );
  }

  end(id: string, at: number): void {
    this.sql.exec("UPDATE leases SET ended_at = ? WHERE id = ? AND ended_at IS NULL", at, id);
  }

  get(id: string): Lease | null {
    const rows = this.sql.exec("SELECT * FROM leases WHERE id = ?", id).toArray();
    return rows.length === 0 ? null : SqlLedger.toLease(rows[0]!);
  }

  getHalted(): boolean {
    const rows = this.sql.exec("SELECT value FROM switches WHERE name = 'halted'").toArray();
    return rows.length > 0 && Number(rows[0]!.value) === 1;
  }

  setHalted(halted: boolean): void {
    this.sql.exec(
      "INSERT INTO switches (name, value) VALUES ('halted', ?) ON CONFLICT (name) DO UPDATE SET value = excluded.value",
      halted ? 1 : 0,
    );
  }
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
 * `kind` を与えたときは、その用途の稼働だけを数える。
 */
export function usageOf(
  leases: Lease[],
  from: number,
  now: number,
  worstCase: boolean,
  kind?: LeaseKind,
): Usage {
  const u: Usage = { vcpuSeconds: 0, memoryGiBSeconds: 0, diskGBSeconds: 0 };
  for (const l of leases) {
    if (kind !== undefined && leaseKind(l) !== kind) continue;
    const end = l.endedAt ?? (worstCase ? l.expiresAt : Math.min(now, l.expiresAt));
    addUsage(u, l.instanceType, (end - Math.max(l.startedAt, from)) / 1000);
  }
  return u;
}

/**
 * 月の稼働秒数（インスタンス秒。同時に動いた分は足し合わせる）。`usageOf` と同じ数え方で、
 * Account の1日の実行時間（稼働の延べ秒）と照合するために使う。
 */
export function secondsOf(
  leases: Lease[],
  from: number,
  now: number,
  worstCase: boolean,
  kind?: LeaseKind,
): number {
  let seconds = 0;
  for (const l of leases) {
    if (kind !== undefined && leaseKind(l) !== kind) continue;
    const end = l.endedAt ?? (worstCase ? l.expiresAt : Math.min(now, l.expiresAt));
    if (end > Math.max(l.startedAt, from)) seconds += (end - Math.max(l.startedAt, from)) / 1000;
  }
  return seconds;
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

/**
 * 請求の見込み（ドル）。無料枠を100%使い切った分を差し引いたContainersの利用料で、
 * 予算の管理上限（無料分の `freeFraction` を超えた分に許す金額）とは別の値。
 * CPU使用率100%の上限側の見積もりで、Workers Paidの基本料・Workers/DO/R2・通信・税・請求の遅れは含まない。
 */
export function estimatedBill(u: Usage): number {
  return costBeyondAllowance(u, 1);
}

export type DenyReason =
  | "halted"
  | "instance_type_not_allowed"
  | "invalid_kind"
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

export interface KindSeconds {
  usedSeconds: number;
  committedSeconds: number;
}

export interface BudgetStatus {
  month: string;
  halted: boolean;
  config: BudgetConfig;
  active: Lease[];
  usedSoFar: Usage;
  committed: Usage;
  /** 既存の互換項目: 管理上限（無料分の `freeFraction` を超えた分）に対する消化額。 */
  costBeyondAllowanceUsd: number;
  committedCostBeyondAllowanceUsd: number;
  /** 台帳に記録された稼働秒数（実体の稼働時間と照合する）。 */
  usedSeconds: number;
  committedSeconds: number;
  /** 用途別の稼働秒数。管理用もここに分けて計上する。 */
  byKind: Record<LeaseKind, KindSeconds>;
  /** 予算の管理上限（ドル）と、その消化額・残り。 */
  budgetLimitUsd: number;
  budgetUsedUsd: number;
  budgetRemainingUsd: number;
  committedBudgetRemainingUsd: number;
  /** 請求の見込み（ドル）。無料枠100%を超えたContainers利用料の見積もりで、請求確定額ではない。 */
  estimatedBillUsd: number;
  committedEstimatedBillUsd: number;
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

  /** 起動の許可を求める。台帳を読み書きできなければ拒否する。`kind` は管理用（3B-01）だけが明示する。 */
  acquire(warehouse: string, instanceType: string, now: number, kind: LeaseKind = "warehouse"): Grant | Denial {
    try {
      return this.acquireUnchecked(warehouse, instanceType, now, kind);
    } catch (e) {
      return { ok: false, reason: "ledger_unavailable", detail: String(e) };
    }
  }

  private acquireUnchecked(
    warehouse: string,
    instanceType: string,
    now: number,
    kind: LeaseKind,
  ): Grant | Denial {
    if (!isLeaseKind(kind)) return { ok: false, reason: "invalid_kind", detail: String(kind) };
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
    // 管理用は同時に1台まで（ADR-0003）。ほかの種類の上限（maxConcurrent）にも数える。
    if (kind === "management" && others.some((l) => leaseKind(l) === "management")) {
      return { ok: false, reason: "concurrency_limit", detail: "management" };
    }
    if (others.length >= this.config.maxConcurrent) {
      return { ok: false, reason: "concurrency_limit", detail: others.map((l) => l.warehouse).join(",") };
    }
    const maxLifetimeSeconds = this.config.maxRunSeconds + this.config.lifetimeMarginSeconds;
    const lease: Lease = {
      id: this.newId(),
      warehouse,
      instanceType,
      kind,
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

  /**
   * 停止を台帳に書く。何度呼んでもよい。`stoppedAt` は実際に止まった時刻（停止の知らせが遅れた・
   * 台帳への書き込みをやり直すときに使う）。省略したときは `now`。
   */
  release(leaseId: string, now: number, stoppedAt?: number): void {
    const lease = this.store.get(leaseId);
    if (lease !== null && lease.endedAt === null) {
      const requested = stoppedAt !== undefined && Number.isFinite(stoppedAt) ? Math.min(now, stoppedAt) : now;
      const end = Math.min(lease.expiresAt, Math.max(lease.startedAt, requested));
      this.store.end(leaseId, end);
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
    const usedSeconds = secondsOf(leases, from, now, false);
    const committedSeconds = secondsOf(leases, from, now, true);
    const byKind: Record<LeaseKind, KindSeconds> = {
      warehouse: {
        usedSeconds: secondsOf(leases, from, now, false, "warehouse"),
        committedSeconds: secondsOf(leases, from, now, true, "warehouse"),
      },
      management: {
        usedSeconds: secondsOf(leases, from, now, false, "management"),
        committedSeconds: secondsOf(leases, from, now, true, "management"),
      },
    };
    const usedCost = costBeyondAllowance(usedSoFar, this.config.freeFraction);
    const committedCost = costBeyondAllowance(committed, this.config.freeFraction);
    return {
      month: new Date(from).toISOString().slice(0, 7),
      halted: this.halted(),
      config: this.config,
      active: active(leases, now),
      usedSoFar,
      committed,
      costBeyondAllowanceUsd: usedCost,
      committedCostBeyondAllowanceUsd: committedCost,
      usedSeconds,
      committedSeconds,
      byKind,
      budgetLimitUsd: this.config.overageUsd,
      budgetUsedUsd: usedCost,
      budgetRemainingUsd: Math.max(0, this.config.overageUsd - usedCost),
      committedBudgetRemainingUsd: Math.max(0, this.config.overageUsd - committedCost),
      estimatedBillUsd: estimatedBill(usedSoFar),
      committedEstimatedBillUsd: estimatedBill(committed),
    };
  }
}
