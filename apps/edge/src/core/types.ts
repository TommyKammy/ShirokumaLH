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
  | { type: "publish_table"; session: string; operation: string; now: number }
  | { type: "abandon_table"; session: string; operation: string; now: number };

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

export type ApplyReply =
  | { kind: "bootstrapped" }
  | { kind: "done"; rows?: ResultSet; recovered?: boolean; operation?: string }
  | { kind: "session"; session: SessionInfo }
  | { kind: "warehouse"; warehouse: string | null }
  | { kind: "create_table"; pending: PendingTable }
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
