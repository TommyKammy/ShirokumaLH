// Account DO（段階0の計画07）。アカウントに1つだけ置く、権限の正本。中身は service.ts の AccountService。
// 記録はDOのSQLiteに置く。`sql.exec` は同期的で、書いた内容は応答より前に永続化される（output gate）。
import { DurableObject } from "cloudflare:workers";
import coreModule from "../../wasm/core.wasm";
import type {
  ColumnChangeResult,
  Entry,
  PendingColumns,
  PendingTable,
  SessionInfo,
  SyncPage,
  WarehouseInfo,
  WarehouseReport,
} from "../core/types";
import { edgeError } from "../core/wasm";
import { type ExternalId, authIssuer } from "../auth/auth";
import { HttpEngine, columnsBody, columnsPath, columnsResult, createdSchemaId } from "../engine/http";
import type { Capability } from "../core/types";
import type { Env } from "../env";
import { gateStub, whereAmI } from "../placement";
import { type Outcome, capture, encodeHeaderName, unwrap } from "../wire";
import {
  AccountService,
  type ExecuteResult,
  type LogStore,
  type LoginResult,
  firstAdminConfig,
  firstAdminFromEnv,
} from "./service";

/** Account DOの名前（idFromName）。 */
export const ACCOUNT_DO_NAME = "account";

class SqlLog implements LogStore {
  constructor(private readonly sql: SqlStorage) {
    sql.exec("CREATE TABLE IF NOT EXISTS authz_log (version INTEGER PRIMARY KEY, entry TEXT NOT NULL)");
  }
  head(): number {
    return this.sql.exec<{ v: number }>("SELECT COALESCE(MAX(version), 0) AS v FROM authz_log").one().v;
  }
  append(version: number, entry: Entry): void {
    this.sql.exec("INSERT INTO authz_log (version, entry) VALUES (?, ?)", version, JSON.stringify(entry));
  }
  read(after: number, limit: number): Entry[] {
    return this.sql
      .exec<{ entry: string }>("SELECT entry FROM authz_log WHERE version > ? ORDER BY version LIMIT ?", after, limit)
      .toArray()
      .map((r) => JSON.parse(r.entry) as Entry);
  }
}

export class AccountDO extends DurableObject<Env> {
  private readonly service: AccountService;

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    this.service = new AccountService(
      coreModule,
      new SqlLog(ctx.storage.sql),
      {
        create: (warehouse, pending) => this.createPhysical(warehouse, pending),
        alterColumns: (warehouse, pending) => this.alterPhysical(warehouse, pending),
      },
      {
        account: env.ACCOUNT_NAME ?? "SHIROKUMA",
        adminUser: env.ADMIN_USER ?? "ADMIN",
        issuer: authIssuer(env.PUBLIC_URL ?? "http://localhost:8799"),
        // 本番の既定はセットアップ用の資格情報（仕様書 §4.1）。FIRST_ADMIN_SUBJECT を与えると、その外部IDの人だけを
        // 最初から管理者にする。開発用（FIRST_ADMIN=dev）は ADMIN_USER の管理者を置く。
        ...firstAdminConfig(firstAdminFromEnv(env)),
      },
      Date.now,
      // 実体の起動・停止はウェアハウスのDO（門）が行う（計画1A-03）。
      {
        reconcile: async (warehouse) => {
          unwrap(await gateStub(env, warehouse).reconcile(warehouse));
        },
      },
    );
  }

  /** ウェアハウスのDOを通して自動起動してから、エンジンを使う（状態の遷移をカタログに残す）。 */
  private async prepareWarehouse(warehouse: string): Promise<void> {
    unwrap(await gateStub(this.env, warehouse).prepare(warehouse));
  }

  /** CREATE TABLE のIceberg側の作成。使えると確かめたウェアハウスのエンジンで作る（動いていなければ起こす）。 */
  private async createPhysical(warehouse: string, pending: PendingTable): Promise<number | undefined> {
    await this.prepareWarehouse(warehouse);
    if (this.env.ENGINE_URL !== undefined && this.env.ENGINE_URL !== "") {
      // 開発用: 手元のネイティブ版のエンジンで作る（計画09の契約テスト）。
      return new HttpEngine(this.env.ENGINE_URL).createTable(pending);
    }
    const res = await this.engineFetch(warehouse, "v1/tables", {
      namespace: pending.namespace,
      table: pending.physical,
      columns: pending.columns,
      operation_id: pending.operation,
      child_id: 0,
    });
    if (!res.ok) throw edgeError("INTERNAL_ERROR", `the engine could not create the table: ${await res.text()}`);
    return createdSchemaId(await res.json());
  }

  /** 列の変更のIcebergへのコミット。テーブルの作成と同じく、ウェアハウスのエンジンで行う。 */
  private async alterPhysical(warehouse: string, pending: PendingColumns): Promise<ColumnChangeResult> {
    await this.prepareWarehouse(warehouse);
    if (this.env.ENGINE_URL !== undefined && this.env.ENGINE_URL !== "") {
      return new HttpEngine(this.env.ENGINE_URL).alterColumns(pending);
    }
    return columnsResult(await this.engineFetch(warehouse, columnsPath(pending), JSON.parse(columnsBody(pending))));
  }

  /** ウェアハウスのエンジン（Container）に送る（起動は prepareWarehouse で済ませ、ここでは動いていることを確かめる）。 */
  private async engineFetch(warehouse: string, path: string, body: unknown): Promise<Response> {
    const engine = this.env.ENGINE.get(this.env.ENGINE.idFromName(warehouse));
    const headers = { "x-shirokuma-warehouse": encodeHeaderName(warehouse), "content-type": "application/json" };
    const started = await engine.fetch("http://warehouse/_control/start?size=lite", { method: "POST", headers });
    if (!started.ok) throw edgeError("WAREHOUSE_SUSPENDED", `the warehouse could not start: ${await started.text()}`);
    return engine.fetch(`http://warehouse/engine/${path}`, { method: "POST", headers, body: JSON.stringify(body) });
  }

  async openSession(session: string, user: string): Promise<Outcome<SessionInfo>> {
    return capture(() => this.service.openSession(session, user));
  }

  async devCreateUser(
    session: string,
    user: { name: string; subject: string; defaultRole?: string; noSecondaryRoles?: boolean },
  ): Promise<Outcome<null>> {
    return capture(() => {
      this.service.devCreateUser(session, user);
      return null;
    });
  }

  async sessionInfo(session: string): Promise<Outcome<SessionInfo>> {
    return capture(() => this.service.sessionInfo(session));
  }

  async execute(
    session: string,
    sql: string,
    allowed?: Capability[],
    operationId?: string,
  ): Promise<Outcome<ExecuteResult>> {
    return capture(() => this.service.execute(session, sql, allowed, operationId));
  }

  async login(session: string, id: ExternalId, displayName: string | null): Promise<Outcome<LoginResult>> {
    return capture(() => this.service.login(session, id, displayName));
  }

  async completeSetup(name: string, id: ExternalId, credential: string): Promise<Outcome<{ recovered: boolean }>> {
    return capture(() => this.service.completeSetup(name, id, credential));
  }

  /** 測定用（計画07の測定方法の経路(1)で、判定を外した側）。wasmも記録も触らずに返す。 */
  async ping(): Promise<Outcome<null>> {
    return { ok: null };
  }

  /** 測定用（計画07【本番】）: このDOの実際の場所。 */
  async placement(): Promise<{ colo: string | null; loc: string | null }> {
    return whereAmI();
  }

  async sync(after: number, limit: number): Promise<Outcome<SyncPage>> {
    return capture(() => this.service.sync(after, limit));
  }

  /** ウェアハウスのDOが実体を合わせるための、今の状態（計画1A-03）。 */
  async warehouse(name: string): Promise<Outcome<WarehouseInfo | null>> {
    return capture(() => this.service.warehouse(name));
  }

  /** ウェアハウスのDOが知らせる実体の出来事（計画1A-03）。 */
  async warehouseEvent(id: string, event: WarehouseReport): Promise<Outcome<WarehouseInfo>> {
    return capture(() => this.service.warehouseEvent(id, event));
  }
}
