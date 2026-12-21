// core.wasm との受け渡しの型（crates/adapters/cloudflare の lib.rs と account.rs に合わせる）。

/** 状態を変える記録。Account DOが順に永続化し、ウェアハウスのDOが同じ順に適用する。 */
export interface DataIntent {
  child_id?: number;
  operation: string;
  namespace: string;
  table: string;
  table_uuid: string;
  warehouse: string;
  body: string;
  prefixes: string[];
  bytes: number;
  statement: string;
}

export interface InsertPin {
  input?: { request: string; plan: string; copy?: CopyBatch };
  namespace: string;
  table: string;
  table_uuid: string;
  schema_id: number;
  snapshot_id: string | null;
  prefixes: string[];
}

export type InsertState = { kind: "insert_state"; mapping_check?: { warehouse: string; plan: string }; epoch: number; state: string; statement?: string; missing?: boolean; children: number; result: string | null };
/** The lease adds the original target limits without changing the stored pin. */
type PreparePin = InsertPin & { ranges?: SequenceRanges; string_limits?: [number, number][] };
export type InsertLease = { sequences?: Record<string, number> | null; kind: "prepare_insert"; epoch: number; warehouse: string; request: string; pin: PreparePin };
export type InsertTarget = { kind: "inspect_insert"; copy?: boolean; request?: string; warehouse: string; namespace: string; table: string };

export type InsertAction =
  | { stage: "prepared"; body: string | null; rows: string }
  | { stage: "prepared_status"; body: string | null; status: string }
  | { stage: "claim" }
  | { stage: "fail"; reason: string }
  | { stage: "proof"; proof: string };

export interface InsertExecution {
  queryId: string;
  user: string;
  tag: string;
  queueSeconds: number;
  runSeconds: number;
  queuedMs: number;
  ranMs: number;
}

export interface CtasInput { previous?: InsertPin; target_version?: string; request: string; plan: string; columns: {name:string; logical_type:string; nullable:boolean}[] }
export type CtasReservation = { sequences?: Record<string, number> | null;previous: InsertPin | null; kind:"ctas_reserved"; plan:string; pending:PendingTable; warehouse:string; pin:InsertPin|null; intent:DataIntent|null};
export type CtasStep =
  | {stage: "claim_create"}
  | {stage: "created"; pin: InsertPin}
  | {stage: "prepared"; body: string}
  | {stage: "unknown"; child: number}
  | {stage: "finish"; proof: string; mapping_access:boolean; previous?: InsertPin}
  | {stage: "abandon"; created_uuid?: string; message: string; code?: string};
export type InsertEngineRequest =
  | {stage:"check_ctas_mappings"; plan:string}
  | {stage:"prepare_ctas"; operation:string; plan:string; pin:PreparePin}
  | {stage:"plan_ctas"; request:string}
  | { stage: "inspect"; request?: string; operation: string; namespace: string; table: string }
  | { stage: "prepare"; copy?: CopyRead; operation: string; request: string; pin: PreparePin }
  | ({ stage: "send" } & DataIntent);

export type SequenceRanges = Record<string, [string, string, number]>;
export type Entry =
  | { type: "reserve_sequences"; ids: Record<string, number> }
  | {type:"prepare_clone"; session:string; operation:string; sql:string; seed:string; now:number}
  | {type:"step_clone"; session:string; operation:string; actor:string|null; action:import("../account/clone").CloneAction; now:number}
  | {type:"step_ctas"; actor?:string; session:string; operation:string; step:CtasStep; now:number}
  | {type:"admit_ctas"; query_id?: string; session:string; operation:string; sql:string; seed:string; now:number; input:CtasInput | null}
  | { type: "insert_step"; session: string; operation: string; epoch: number; action: InsertAction; now: number }
  | { type: "admit_upload"; query_id?: string; operation: string; session: string; sql: string; object_id: string; pin: InsertPin | null; now: number }
  | { type: "admit_insert"; query_id?: string; operation: string; session: string; sql: string; pin: InsertPin | null; now: number }
  | { type: "lease_insert"; operation: string; session: string; epoch: number; now: number }
  | { type: "claim_data_intent"; session: string; intent: DataIntent; now: number }
  | { type: "data_proof"; session: string; actor: string; operation: string; proof: string; now: number }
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
  | { type: "invalidate_sessions" }
  | { type: "open_session"; key: string; user: string }
  | {
      type: "execute";
      ddl_v2?: boolean;
      session: string;
      sql: string;
      /** 操作ID（UUIDv7）。 */
      operation: string;
      seed: string;
      now: number;
      /** 操作IDをクライアントが作った（再送に使う。失敗も記録する）。 */
      client_operation?: boolean;
    }
  | { type: "execute_columns"; ddl_v2?: boolean; session:string; sql:string; seed:string; operation:string; now:number; client_operation:boolean }
  | { type: "claim_columns"; operation:string; plan:ColumnPlan|null; failure?:CoreError; now:number }
  | { type:"reject_columns";operation:string;now:number }
  | { type: "column_proof"; actor?:string; session:string; operation:string; proof:ColumnPlan|null; now:number }
  | { type: "prepare_create"; ddl_v2?: boolean; session: string; sql: string; seed: string; operation: string; now: number }
  | { type: "admin_create_proof"; session: string; actor: string; operation: string; proof: CreateProof | null; now: number }
  | { type: "finish_create"; session: string; operation: string; proof: CreateProof | null; now: number }
  | { type: "publish_table"; session: string; operation: string; now: number; schema_id?: number }
  | { type: "abandon_table"; session: string; operation: string; now: number }
  | { type: "publish_columns"; session: string; operation: string; now: number; schema_id: number; added_field?: number; base_schema_id?: number }
  | { type: "abandon_columns"; session: string; operation: string; now: number }
  /** ウェアハウスの実体（ウェアハウスのDO）が知らせる出来事（仕様書 §6.3）。`warehouse` はオブジェクトID。 */
  | { type: "warehouse_event"; warehouse: string; event: WarehouseReport; now: number; gate: string }
  | ({ type: "set_limits" } & Limits)
  | { type: "instance_start"; instance: string; size: string; now: number; replaces?: string }
  | { type: "instance_stop"; instance: string; now: number }
  | { type: "gate_instance_stop"; gate: string; size: string; now: number }
  | { type: "gc_checkpoint"; generation: number; now: number; roots: string[]; finish: boolean; storage_bytes?:string }
  | { type: "storage_added"; bytes: number };

/** 費用の上限（仕様書 §6.4）。`null` は上限なし。デプロイの設定（limitsFromEnv）から記録する。 */
export interface Limits {
  max_instances: number | null;
  daily_run_seconds: number | null;
  storage_bytes: number | null;
  warm_pool: number;
}

/** インスタンスの起動・続行の許可（費用の上限）。`renew_at` は1日の実行時間を確かめ直す時刻（ミリ秒）。 */
export type InstanceGrant =
  | { granted: true; renew_at: number | null }
  | { granted: false; limit: "instances" | "daily_run_time" | "storage"; message: string };

/** ウェアハウスのDOが Account DO に知らせる出来事（crates/core の WarehouseEvent::from_report）。 */
export type WarehouseReport =
  | "query_arrived"
  | "ready"
  | "auto_suspend"
  | "drained"
  | "previous_stopped"
  | "start_failed"
  // サイズの出来事は、実体が起動したサイズを付ける（古い知らせで新しい変更を消さない。crates/core の warehouse.rs）。
  | `resize_ready:${string}`
  | `resize_switched:${string}`
  | `resize_failed:${string}`;

export type WarehouseStateName = "SUSPENDED" | "RESUMING" | "STARTED" | "SUSPENDING" | "RESIZING";

/** ウェアハウスの状態と、実体の起動・停止に使う属性（core.wasm の `warehouse`）。 */
export interface WarehouseInfo {
  /** オブジェクトID（32桁の16進）。 */
  id: string;
  name: string;
  state: WarehouseStateName;
  size: string;
  /** サイズの変更中（RESIZING）の新しいサイズ。 */
  target_size: string | null;
  /** 自動停止までの秒数。null は自動停止しない。 */
  auto_suspend: number | null;
  auto_resume: boolean;
  max_concurrency_level: number;
}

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
  object_id?: string;
  columns: { name: string; type: ColumnType }[];
  rows: (string | number | boolean | null)[][];
}

export interface CreateProof { table_uuid: string; schema_id: number }

export interface PendingTable {
  row_identity?: boolean;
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
  | { kind: "drop_not_null" | "set_not_null"; column: string };

/** 公開前の列の変更（仕様書 §4.3の13）。Icebergにコミットしてから公開する。 */
export interface PendingColumns {
  mode?: "prepare" | {commit:string} | {commit_checked:{uuid:string;snapshot:string}} | {inspect:string};
  operation: string;
  table: string;
  namespace: string;
  physical: string;
  /** Iceberg側に期待する現在のschema ID（公開済みのもの。記録のない古いテーブルでは null）。 */
  expected_schema_id: number | null;
  change: ColumnChange;
}

/** 列の変更の結果（エンジンの応答）。 */
export type ColumnPlan = { checked_snapshot?:string; table_uuid:string; base_schema_id:number; schema_id:number; added_field_id:number|null };
export interface ColumnChangeResult {
  checked_snapshot?: string;
  table_uuid?: string;
  schema_id: number;
  added_field_id: number | null;
  /** 変更を当てる前のschema ID（記録した証拠から再生したときは null）。 */
  base_schema_id: number | null;
}

export type ApplyReply =
  | { kind: "sequences"; ranges: SequenceRanges }
  | {kind:"column_step"; actor?:string; warehouse:string; pending:PendingColumns; plan?:ColumnPlan|null}
  | {kind:"column_claim"}
  | {kind:"inspect_ctas"; target: {namespace:string; table:string; version:string} | null; request:string; warehouse:string}
  | {kind:"ctas_claim"; send:boolean}
  | CtasReservation
  | InsertState | InsertLease | InsertTarget
  | { kind: "insert_dispatch"; send: boolean; warehouse: string; intent: DataIntent }
  | { kind: "insert_result"; state: string; statement?: string; missing?: boolean; result: string | null }
  | { kind: "reconcile_ctas"; actor:string; warehouse:string; reservation: CtasReservation }
  | { kind: "reconcile_create"; pending: PendingTable; actor: string; warehouse: string }
  | { kind: "reconcile_data"; intent: DataIntent; actor: string; warehouse: string }
  | { kind: "bootstrapped" }
  | {
      kind: "done";
      show?: string;
      rows?: ResultSet;
      recovered?: boolean;
      operation?: string;
      /** 実体の起動・停止を合わせるウェアハウスのDOの名前（作成・変更・改名・削除の後）。 */
      reconcile?: string[];
      /** `ALTER WAREHOUSE ... RESUME`（起動できなければ文をエラーにする）。 */
      resume?: boolean;
      /**
       * `ALTER WAREHOUSE ... ABORT ALL QUERIES` で、実行中とキューの文を中断するウェアハウスのDOの名前。今の名前が先で、
       * 前の名前（改名の前に始まった文が残るDO）が続く。
       */
      abort?: string[];
      /** 中断するウェアハウスのオブジェクトID。各DOはこのウェアハウスの文だけを中断する。 */
      abort_id?: string;
    }
  | { kind: "warehouse_state"; warehouse: WarehouseInfo }
  | { kind: "session"; session: SessionInfo }
  | { kind: "warehouse"; warehouse: string | null; warehouse_id: string | null }
  | import("../account/clone").CloneReply
  | { kind: "durable_create"; pending: PendingTable; warehouse: string; send: boolean }
  | { kind: "create_table"; pending: PendingTable }
  | { kind: "alter_columns"; pending: PendingColumns }
  | { kind: "abandoned"; objects: string[] }
  | { kind: "registration"; registration: string }
  | { kind: "rejected"; reason: string }
  | ({ kind: "instance" } & InstanceGrant)
  | { error: CoreError };

export interface QueryTargets {
  user: string;
  targets: { warehouse: string; operate: boolean }[];
}

/** 表示に使う時点の権限。操作は必ず通常の SQL の認可を通す。 */
export interface WorkbenchSession extends SessionInfo {
  formats: Record<string, string>;
  active_roles: string[];
  available_roles: string[];
  secondary_roles: "ALL" | "NONE" | string[];
  account_privileges: string[];
  create_privileges: string[];
  warehouses: { name: string; warehouse_id: string; privileges: string[] }[];
  policy_schemas: { database: string; schema: string; privileges: string[] }[];
  has_policy: boolean;
  owns_role: boolean;
  manages_users: boolean;
}

export interface SessionInfo {
  user_id?: string;
  query_tag?: string;
  user: string | null;
  role: string | null;
  warehouse: string | null;
  /** 今のウェアハウスのオブジェクトID（ウェアハウスのDOを引く。改名の後も同じDO）。 */
  warehouse_id: string | null;
  database: string | null;
  schema: string | null;
  /** 文の実行の時間の上限（秒。0は無制限）。セッションとウェアハウスの小さい方（仕様書 §5.2）。 */
  statement_timeout_in_seconds: number;
  /** キューで待つ時間の上限（秒。0は無制限）。 */
  statement_queued_timeout_in_seconds: number;
}

/** ウェアハウスに送る文と束縛（crates/contracts の WarehouseRequest。エンジンの POST /v1/statements の本文）。 */
export interface WarehouseRequest {
  profile_owners?: Record<string, string[]>;
  sql: string;
  bindings: unknown[];
  views: unknown[];
  security: {
    user: string;
    role: string;
    roles: string[];
    sequences?: Record<string, number>;
    ranges?: SequenceRanges;
    functions?: Record<string, { parameters: string[]; expression: string }>;
    protected_function?: boolean;
  };
  operation_id: string | null;
  child_id: number;
  result_authorization?: {
    user_id: string;
    primary_role_id: string;
    effective_role_ids: string[];
    grants_version: number;
    object_versions: [string, number][];
    time_dependent_policy: boolean;
  };
  /** 中断に使う問い合わせID（門が付ける。計画1A-03のステップ2）。 */
  query_id?: string;
  query_tag?: string;
  /** 実行の時間の上限（ミリ秒。門が `STATEMENT_TIMEOUT_IN_SECONDS` から付ける。0は無制限）。エンジンの待ち行列を出てから数える。 */
  timeout_ms?: number;
  /** エンジンの待ち行列で待てる時間（ミリ秒。門のキューで使った残りの `STATEMENT_QUEUED_TIMEOUT_IN_SECONDS`。0は無制限）。 */
  queue_timeout_ms?: number;
}

export type Bound = { kind: "request"; request: WarehouseRequest } | { kind: "done"; rows: ResultSet; show?: string };

export type CoreRequest =
  | { op: "apply"; entry: Entry }
  | { op: "version" }
  | { op: "session"; session: string }
  | { op: "workbench_session"; session: string }
  | { op: "analyze"; session: string; sql: string }
  | { op: "bind"; started_ms?: number; session: string; sql: string; operation: string; allowed?: Capability[] }
  | { op: "stage_plan"; session: string; sql: string }
  | { op: "stage_match"; pattern: string; keys: string[] }
  | { op: "classify_operation"; sql: string }
  | { op: "classify"; sql: string }
  | { op: "query_targets"; session: string }
  | { op: "usable_warehouse"; session: string }
  | { op: "warehouse"; id: string }
  | { op: "gc_locked" }
  | { op: "gc_inventory"; now: number }
  | { op: "active_warehouses" }
  | { op: "warehouse_id"; name: string }
  | { op: "instance_renew"; now: number }
  | { op: "limits" }
  | { op: "session_owner"; session: string; issuer: string; subject: string };

/** classify の DCL 対象。パーサで正規化した名前・権限だけを運ぶ。 */
export interface GrantAudit {
  revoke: boolean;
  user: boolean;
  object_name: string;
  grantee_name: string;
  privilege: string;
}

export type CoreReply<R extends CoreRequest> = R extends { op: "apply" }
  ? { changed: boolean; version: number; reply: ApplyReply }
  : R extends { op: "gc_locked" } ? {locked:boolean}
  : R extends { op: "gc_inventory" } ? import("../account/gc").Inventory
  : R extends { op: "version" }
    ? { version: number }
    : R extends { op: "workbench_session" } ? WorkbenchSession
    : R extends { op: "session" }
      ? SessionInfo
      : R extends { op: "analyze" }
        ? { route: Route; capabilities: Capability[] }
        : R extends { op: "bind" }
          ? { version: number; bound: Bound }
          : R extends { op: "stage_plan" } ? StagePlan
          : R extends { op: "stage_match" } ? boolean[]
          : R extends { op: "classify_operation" } ? { operation_id_required: boolean }
          : R extends { op: "classify" }
            ? { route: Route; merge?: boolean; overwrite?: boolean; copy_into?: boolean; files?: StagePlan["action"]; credentials?: StageCredentials; insert_values?: boolean; insert_select?: boolean; simple_delete?: boolean; simple_update?: boolean; alter_columns?: boolean; truncate?: boolean; clone_object?: boolean; empty_create?: boolean; ctas?: boolean; grant?: GrantAudit; reconcile_operation?: string; cancel_query?: string }
            : R extends { op: "query_targets" } ? QueryTargets
            : R extends { op: "usable_warehouse" }
              ? { warehouse: string }
              : R extends { op: "warehouse" }
                ? WarehouseInfo | null
                : R extends { op: "active_warehouses" }
                  ? { ids: string[] }
                  : R extends { op: "warehouse_id" }
                    ? { id: string | null }
                  : R extends { op: "instance_renew" }
                    ? InstanceGrant
                    : R extends { op: "limits" }
                      ? Limits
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

export interface StageCredentials {
  before: string;
  after: string;
  values: {AWS_KEY_ID: string; AWS_SECRET_KEY: string; AWS_TOKEN?: string};
}

export interface CopyFile {
  name: string;
  location: string;
  etag: string;
  size: number;
}
export interface CopyBatch {
  stamp: string;
  files: CopyFile[];
}
export interface CopyRead {
  columns: string[];
  options: Record<string, string>;
  on_error: string;
  match_by: string;
  sources: { file: CopyFile; url: string }[];
}
export interface StagePlan {
  copy?: Omit<CopyRead, "sources"> & { stamp: string; files: string[] };
  id: string;
  version: number;
  action: "Put" | "Get" | "Remove" | "List";
  path: string;
  local: string | null;
  pattern: string | null;
  overwrite: boolean;
  url: string | null;
  sealed: string | null;
}
