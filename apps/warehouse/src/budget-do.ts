// Budget DO（名前 "global" の1個）。規則は budget.ts、ここは台帳をSQLiteに置くだけ。
import { DurableObject } from "cloudflare:workers";
import {
  BudgetPolicy,
  configFromEnv,
  type BudgetStatus,
  type Denial,
  type Grant,
  type HeartbeatResult,
  type InstanceType,
  type Lease,
  type LedgerStore,
} from "./budget";
import type { Env } from "./env";

export const BUDGET_NAME = "global";

class SqlLedger implements LedgerStore {
  constructor(private readonly sql: SqlStorage) {
    sql.exec(`CREATE TABLE IF NOT EXISTS leases (
      id TEXT PRIMARY KEY,
      warehouse TEXT NOT NULL,
      instance_type TEXT NOT NULL,
      started_at INTEGER NOT NULL,
      run_deadline INTEGER NOT NULL,
      expires_at INTEGER NOT NULL,
      ended_at INTEGER
    )`);
    sql.exec("CREATE INDEX IF NOT EXISTS leases_expires ON leases (expires_at)");
    sql.exec("CREATE TABLE IF NOT EXISTS switches (name TEXT PRIMARY KEY, value INTEGER NOT NULL)");
  }

  private static toLease(r: Record<string, SqlStorageValue>): Lease {
    return {
      id: String(r.id),
      warehouse: String(r.warehouse),
      instanceType: String(r.instance_type) as InstanceType,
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
      "INSERT INTO leases (id, warehouse, instance_type, started_at, run_deadline, expires_at, ended_at) VALUES (?, ?, ?, ?, ?, ?, NULL)",
      l.id,
      l.warehouse,
      l.instanceType,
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

export class BudgetDO extends DurableObject<Env> {
  private readonly policy: BudgetPolicy;

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    this.policy = new BudgetPolicy(new SqlLedger(ctx.storage.sql), configFromEnv(env as unknown as Record<string, unknown>));
  }

  // 台帳の書き込みはSQLiteのトランザクションで行う（DOは1つずつ処理するので、許可の判定と書き込みの間に割り込まれない）。
  async acquire(warehouse: string, instanceType: string): Promise<Grant | Denial> {
    return this.ctx.storage.transactionSync(() => this.policy.acquire(warehouse, instanceType, Date.now()));
  }

  async heartbeat(leaseId: string): Promise<HeartbeatResult> {
    return this.policy.heartbeat(leaseId, Date.now());
  }

  async release(leaseId: string): Promise<void> {
    this.policy.release(leaseId, Date.now());
  }

  async setHalted(halted: boolean): Promise<void> {
    this.policy.setHalted(halted);
  }

  async status(): Promise<BudgetStatus> {
    return this.policy.status(Date.now());
  }
}
