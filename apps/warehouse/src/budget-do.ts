// Budget DO（名前 "global" の1個）。規則は budget.ts、ここは台帳をSQLiteに置くだけ。
import { DurableObject } from "cloudflare:workers";
import {
  BudgetPolicy,
  SqlLedger,
  configFromEnv,
  type BudgetStatus,
  type Denial,
  type Grant,
  type HeartbeatResult,
  type LeaseKind,
} from "./budget";
import type { Env } from "./env";

export const BUDGET_NAME = "global";

export class BudgetDO extends DurableObject<Env> {
  private readonly policy: BudgetPolicy;

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    this.policy = new BudgetPolicy(new SqlLedger(ctx.storage.sql), configFromEnv(env as unknown as Record<string, unknown>));
  }

  // 台帳の書き込みはSQLiteのトランザクションで行う（DOは1つずつ処理するので、許可の判定と書き込みの間に割り込まれない）。
  // 既存の呼び出し（2引数）は warehouse として扱い、管理用の別DOは第3引数に "management" を渡す。
  async acquire(warehouse: string, instanceType: string, kind: LeaseKind = "warehouse"): Promise<Grant | Denial> {
    return this.ctx.storage.transactionSync(() => this.policy.acquire(warehouse, instanceType, Date.now(), kind));
  }

  async heartbeat(leaseId: string): Promise<HeartbeatResult> {
    return this.policy.heartbeat(leaseId, Date.now());
  }

  /** `stoppedAt` は実際に止まった時刻（省略時は現在時刻）。既存の1引数の呼び出しも互換。 */
  async release(leaseId: string, stoppedAt?: number): Promise<void> {
    this.policy.release(leaseId, Date.now(), stoppedAt);
  }

  async setHalted(halted: boolean): Promise<void> {
    this.policy.setHalted(halted);
  }

  async status(): Promise<BudgetStatus> {
    return this.policy.status(Date.now());
  }
}
