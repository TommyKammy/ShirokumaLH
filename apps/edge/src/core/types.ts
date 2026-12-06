// core.wasm との受け渡しの型（crates/adapters/cloudflare の lib.rs と account.rs に合わせる）。

/** 状態を変える記録。Account DOが順に永続化し、ウェアハウスのDOが同じ順に適用する。 */
export type Entry =
  | {
      type: "bootstrap";
      account: string;
      admin_user: string;
      issuer: string;
      seed: string;
      now: number;
      setup_credential?: boolean;
      /** 記録の形式（crates/adapters/cloudflare の LOG_FORMAT）。省くと形式0（1A-01の前のアカウント）。 */
      format?: number;
      /** デプロイ時に設定した最初の管理者の外部IDの `sub`（発行者は `issuer`）。 */
      admin_subject?: string;
    }
  | {
      type: "complete_setup";
      name: string;
      issuer: string;
      subject: string;
      seed: string;
      now: number;
      /** セットアップ用の資格情報の要約（SHA-256の16進）。一度使ったものは使えない。 */
      credential?: string;
    }
  | {
      type: "open_session_for";
      key: string;
      issuer: string;
      subject: string;
      display_name: string | null;
      seed: string;
      now: number;
    }
  | {
      type: "dev_create_user";
      session: string;
      name: string;
      issuer: string;
      subject: string;
      default_role: string | null;
      no_secondary_roles: boolean;
      seed: string;
      now: number;
    }
  | { type: "open_session"; key: string; user: string }
  | {
      type: "execute";
      session: string;
      sql: string;
      /** 操作ID（UUIDv7）。 */
      operation: string;
      seed: string;
      now: number;
      /** 操作IDをクライアントが作った（再送に使う。失敗も記録する）。 */
      client_operation?: boolean;
    }
  | { type: "publish_table"; session: string; operation: string; now: number; schema_id?: number }
  | { type: "abandon_table"; session: string; operation: string; now: number }
  | { type: "publish_columns"; session: string; operation: string; now: number; schema_id: number; added_field?: number; base_schema_id?: number }
  | { type: "abandon_columns"; session: string; operation: string; now: number };

export type Route = "control" | "warehouse";
export type Capability = "read" | "write" | "admin" | "egress";

export interface CoreError {
  code: string;
  sqlstate: string;
  message: string;
  status: number;
}

export type ColumnType = "text" | "int" | "bool" | "timestamp";
export interface ResultSet {
  columns: { name: string; type: ColumnType }[];
  rows: (string | number | boolean | null)[][];
}

export interface PendingTable {
  operation: string;
  table: string;
  namespace: string;
  physical: string;
  display: string;
  columns: { name: string; logical_type: string; nullable: boolean }[];
}

/** Iceberg側に送る列の変更（エンジンの `POST /v1/tables/{ns}/{table}/columns` の `change`）。 */
export type ColumnChange =
  | { kind: "add"; column: { name: string; logical_type: string; nullable: boolean } }
  | { kind: "drop"; columns: string[] }
  | { kind: "rename"; from: string; to: string }
  | { kind: "set_type"; column: string; logical_type: string }
  | { kind: "drop_not_null"; column: string };

/** 公開前の列の変更（仕様書 §4.3の13）。Icebergにコミットしてから公開する。 */
export interface PendingColumns {
  operation: string;
  table: string;
  namespace: string;
  physical: string;
  /** Iceberg側に期待する現在のschema ID（公開済みのもの。記録のない古いテーブルでは null）。 */
  expected_schema_id: number | null;
  change: ColumnChange;
}

/** 列の変更の結果（エンジンの応答）。 */
export interface ColumnChangeResult {
  schema_id: number;
  added_field_id: number | null;
  /** 変更を当てる前のschema ID（記録した証拠から再生したときは null）。 */
  base_schema_id: number | null;
}

export type ApplyReply =
  | { kind: "bootstrapped" }
  | { kind: "done"; rows?: ResultSet; recovered?: boolean; operation?: string }
  | { kind: "session"; session: SessionInfo }
  | { kind: "warehouse"; warehouse: string | null }
  | { kind: "create_table"; pending: PendingTable }
  | { kind: "alter_columns"; pending: PendingColumns }
  | { kind: "abandoned"; objects: string[] }
  | { kind: "registration"; registration: string }
  | { kind: "rejected"; reason: string }
  | { error: CoreError };

export interface SessionInfo {
  user: string | null;
  role: string | null;
  warehouse: string | null;
  database: string | null;
  schema: string | null;
}

/** ウェアハウスに送る文と束縛（crates/contracts の WarehouseRequest。エンジンの POST /v1/statements の本文）。 */
export interface WarehouseRequest {
  sql: string;
  bindings: unknown[];
  views: unknown[];
  security: { user: string; role: string; roles: string[] };
  operation_id: string | null;
  child_id: number;
}

export type Bound = { kind: "request"; request: WarehouseRequest } | { kind: "done"; rows: ResultSet };

export type CoreRequest =
  | { op: "apply"; entry: Entry }
  | { op: "version" }
  | { op: "session"; session: string }
  | { op: "analyze"; session: string; sql: string }
  | { op: "bind"; session: string; sql: string; operation: string; allowed?: Capability[] }
  | { op: "classify"; sql: string }
  | { op: "usable_warehouse"; session: string }
  | { op: "session_owner"; session: string; issuer: string; subject: string };

export type CoreReply<R extends CoreRequest> = R extends { op: "apply" }
  ? { changed: boolean; version: number; reply: ApplyReply }
  : R extends { op: "version" }
    ? { version: number }
    : R extends { op: "session" }
      ? SessionInfo
      : R extends { op: "analyze" }
        ? { route: Route; capabilities: Capability[] }
        : R extends { op: "bind" }
          ? { version: number; bound: Bound }
          : R extends { op: "classify" }
            ? { route: Route }
            : R extends { op: "usable_warehouse" }
              ? { warehouse: string }
              : R extends { op: "session_owner" }
                ? { owner: boolean }
                : never;

/** 写しが追いつくための記録の取得（Account DOの sync）。 */
export interface SyncPage {
  /** 応答の時点のAccount DOの版。 */
  head: number;
  /** `after` の次から順に、最大 `limit` 件。 */
  entries: Entry[];
}
