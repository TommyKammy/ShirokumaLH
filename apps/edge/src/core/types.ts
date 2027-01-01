// core.wasm との受け渡しの型（crates/adapters/cloudflare の lib.rs と account.rs に合わせる）。
import type { AiSqlPlan } from "../ai/sql-batch";
import type { MlAction, MlPlan } from "../ml/contracts";
export type { MlAction, MlPlan } from "../ml/contracts";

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

export interface WapEnginePin {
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
  | { stage: "proof"; proof: string }
  | { stage: "task_profile"; profile: string }
  | { stage: "task_audit_ack" }
  | { stage: "pipe_profile"; profile: string }
  | { stage: "pipe_audit_ack" };

export interface InsertExecution {
  queryId: string;
  user: string;
  tag: string;
  queueSeconds: number;
  runSeconds: number;
  queuedMs: number;
  ranMs: number;
  /** MCPのツール呼び出しの期限（絶対時刻。内部のみ）。 */
  deadlineMs?: number;
}

export interface CtasInput { previous?: InsertPin; target_version?: string; request: string; plan: string; columns: {name:string; logical_type:string; nullable:boolean}[] }
export type CtasReservation = { sequences?: Record<string, number> | null;previous: InsertPin | null; kind:"ctas_reserved"; plan:string; pending:PendingTable; warehouse:string; pin:InsertPin|null; intent:DataIntent|null};
export type CtasStep =
  | {stage: "claim_create"}
  | {stage: "created"; pin: InsertPin}
  | {stage: "prepared"; body: string; profile?: string}
  | {stage: "unknown"; child: number}
  | {stage: "finish"; proof: string; mapping_access:boolean; previous?: InsertPin}
  | {stage: "abandon"; created_uuid?: string; message: string; code?: string};
export type InsertEngineRequest =
  | {stage:"check_ctas_mappings"; plan:string}
  | {stage:"prepare_ctas"; operation:string; plan:string; pin:PreparePin; target?:string}
  | {stage:"plan_ctas"; request:string}
  | { stage: "inspect"; preview?: boolean; request?: string; operation: string; namespace: string; table: string }
  | { stage: "prepare"; copy?: CopyRead; operation: string; request: string; pin: PreparePin }
  | {
      stage: "prepare_wap_write";
      operation: string;
      request: string;
      pin: PreparePin;
      branch: string;
    }
  | {
      stage: "prepare_wap_publish";
      operation: string;
      namespace: string;
      table: string;
      pin: PreparePin;
      branch: string;
      table_uuid: string;
      schema_id: number;
      candidate_snapshot: string;
      base_snapshot: string | null;
    }
  | {
      stage: "prepare_wap_discard";
      operation: string;
      namespace: string;
      table: string;
      table_uuid: string;
      branch: string;
      candidate_snapshot: string;
    }
  | {
      stage: "audit_wap";
      operation: string;
      namespace: string;
      table: string;
      table_uuid: string;
      branch: string;
      snapshot_id: string;
    }
  | {
      stage: "send_wap";
      operation: string;
      kind: "write" | "publish" | "discard";
      namespace: string;
      table: string;
      table_uuid: string;
      branch: string;
      body: string;
    }
  | {
      stage: "reconcile_wap";
      operation: string;
      kind: "write" | "publish" | "discard";
      namespace: string;
      table: string;
      table_uuid: string;
      branch: string;
      base_snapshot?: string | null;
      candidate_snapshot?: string;
    }
  | ({ stage: "send" } & DataIntent);

export type SequenceRanges = Record<string, [string, string, number]>;
export type AtomicChange = {namespace:string;schema:number;table:string; uuid:string; snapshot:string; parent:string|null; at:number};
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
  | { type: "wap_write_admit"; session: string; operation: string; query_id?: string; sql: string; now: number }
  | { type: "wap_write_pin"; session: string; operation: string; pin: WapEnginePin; now: number }
  | { type: "wap_write_prepared"; session: string; operation: string; body: string; snapshot_id: string; rows: string; columns?: string[]; now: number }
  | { type: "wap_audit_admit"; session: string; operation: string; query_id?: string; sql: string; now: number }
  | { type: "wap_audit_result"; session: string; operation: string; epoch: number; rows: string; now: number }
  | { type: "wap_publish_admit"; session: string; operation: string; query_id?: string; sql: string; now: number }
  | { type: "wap_publish_pin"; session: string; operation: string; pin: WapEnginePin; now: number }
  | { type: "wap_publish_prepared"; session: string; operation: string; body: string; snapshot_id: string; timestamp_ms: number; now: number }
  | { type: "wap_discard_admit"; session: string; operation: string; query_id?: string; sql: string; now: number }
  | { type: "wap_discard_prepared"; session: string; operation: string; body: string; now: number }
  | { type: "wap_proof"; session: string; operation: string; epoch: number; actor?: string; proof: string; now: number }
  | { type: "wap_fail"; session: string; operation: string; epoch: number; error: { code: string; sqlstate: string; message: string }; now: number }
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
      /** PAT の固定ロール（指定すると主ロール固定・セカンダリなし・読み取り専用）。 */
      fixed_role?: string;
      read_only?: boolean;
      warehouse_id?: string;
      database_id?: string;
      schema_id?: string;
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
  | { type: "prepare_stream"; session: string; sql: string; seed: string; operation: string; now: number }
  | { type: "publish_stream"; session: string; operation: string; source: StreamSourceProof; now: number }
  | {
      type: "publish_ml";
      session: string;
      sql: string;
      proof: string;
      artifact: string;
      operation: string;
      seed: string;
      now: number;
    }
  | { type: "abandon_stream"; session: string; operation: string; failure?: CoreError; now: number }
  | { type: "task_tick"; now: number }
  | { type: "pipe_tick"; now: number }
  | { type: "pipe_tick_selected"; now: number; pipes: string[] }
  | { type: "pipe_preflight"; now: number }
  | { type: "resource_tick"; now: number }
  | { type: "task_step"; run: string; action: { stage: "skip" } | { stage: "fail"; code: string }; now: number }
  | { type: "pipe_step"; run: string; action: { stage: "skip" } | { stage: "fail"; code: string }; now: number }
  | { type: "prepare_export"; session: string; operation: string; sql: string; now: number }
  | { type: "export_ready"; operation: string; result: ExportResult; now: number }
  | { type: "finish_export"; session: string; operation: string; now: number }
  | { type: "fail_export"; session: string; operation: string; error: CoreError; now: number }
  | { type: "set_task_timing"; minute_millis: number }
  | { type: "admin_create_proof"; session: string; actor: string; operation: string; proof: CreateProof | null; now: number }
  | { type: "finish_create"; session: string; operation: string; proof: CreateProof | null; now: number }
  | { type: "publish_table"; session: string; operation: string; now: number; schema_id?: number }
  | { type:"atomic_stream"; operation:string; stream:string; start:string|null; end:string; release:boolean }
  | { type: "atomic_published"; stream?:string; operation:string; changes: AtomicChange[] }
  | { type: "register_table_data"; table: string; table_uuid: string }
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
  | { granted: false; limit: "instances" | "daily_run_time" | "storage" | "resource_monitor"; message: string };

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
  /** 割り当てられた Resource Monitor の名前（仕様書 §9.13.3）。 */
  resource_monitor: string | null;
  /** Resource Monitor の停止動作で止めている間の動作。 */
  resource_monitor_block: "SUSPEND" | "SUSPEND_IMMEDIATE" | null;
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

export interface StreamSourceProof { table_uuid: string; snapshot_id: string | null; schema_id: number }

export interface PendingStream {
  operation: string;
  stream: string;
  source: string;
  namespace: string;
  table: string;
  display: string;
  append_only: boolean;
}

export interface PendingTable {
  row_identity?: boolean;
  operation: string;
  table: string;
  namespace: string;
  physical: string;
  display: string;
  /** `DB.SCHEMA.NAME` の形の完全な名前（アクセス履歴の観測名）。古い記録にはない。 */
  qualified?: string;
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

export interface WapReply {
  kind:
    | "wap_write_inspect"
    | "wap_write_prepare"
    | "wap_write_send"
    | "wap_write_reconcile"
    | "wap_audit_read"
    | "wap_publish_inspect"
    | "wap_publish_prepare"
    | "wap_publish_send"
    | "wap_publish_reconcile"
    | "wap_discard_prepare"
    | "wap_discard_send"
    | "wap_discard_reconcile";
  operation?: string;
  warehouse?: string;
  namespace?: string;
  table?: string;
  table_uuid?: string;
  schema_id?: number;
  branch?: string;
  request?: string;
  pin?: WapEnginePin;
  body?: string;
  snapshot_id?: string;
  candidate_snapshot?: string;
  base_snapshot?: string | null;
  epoch?: number;
  sequences?: Record<string, number> | null;
}

export type ApplyReply =
  | { kind: "sequences"; ranges: SequenceRanges }
  | {kind:"column_step"; actor?:string; warehouse:string; pending:PendingColumns; plan?:ColumnPlan|null}
  | {kind:"column_claim"}
  | {kind:"inspect_ctas"; target: {namespace:string; table:string; version:string} | null; request:string; warehouse:string}
  | {kind:"ctas_claim"; send:boolean}
  | CtasReservation
  | InsertState | InsertLease | InsertTarget
  | { kind: "rewrite_busy"; owner: string; expires: number; namespace: string; table: string; error_info: CoreError }
  | { kind: "insert_dispatch"; send: boolean; warehouse: string; intent: DataIntent }
  | { kind: "insert_result"; state: string; statement?: string; missing?: boolean; result: string | null }
  | { kind: "reconcile_ctas"; actor:string; warehouse:string; reservation: CtasReservation }
  | { kind: "reconcile_create"; pending: PendingTable; actor: string; warehouse: string }
  | { kind: "reconcile_data"; intent: DataIntent; actor: string; warehouse: string }
  | {
      kind: "reconcile_wap";
      actor: string;
      operation: string;
      epoch: number;
      warehouse: string;
      wap_kind: "write" | "publish" | "discard";
      namespace: string;
      table: string;
      table_uuid: string;
      branch: string;
      base_snapshot: string | null;
      candidate_snapshot: string | null;
    }
  | { kind: "bootstrapped" }
  | { kind: "rows"; rows: ResultSet; operation?: string }
  | {
      kind: "done";
      show?: string;
      rows?: ResultSet;
      recovered?: boolean;
      operation?: string;
      /** `EXECUTE TASK` が作った実行（所有者ロールで実行する）。 */
      task_runs?: string[];
      /** 実体の起動・停止を合わせるウェアハウスのDOの名前（作成・変更・改名・削除の後）。 */
      reconcile?: string[];
      /** `ALTER WAREHOUSE ... RESUME`（起動できなければ文をエラーにする）。 */
      resume?: boolean;
      /**
       * `ALTER WAREHOUSE ... ABORT ALL QUERIES` で、実行中とキューの文を中断するウェアハウスのDOの名前。今の名前が先で、
       * 前の名前（改名の前に始まった文が残るDO）が続く。
       */
      abort?: string[];
      /** Resource Monitor の SUSPEND_IMMEDIATE で中断を届けるウェアハウス。 */
      monitor_abort?: string[];
      /** 中断するウェアハウスのオブジェクトID。各DOはこのウェアハウスの文だけを中断する。 */
      abort_id?: string;
      /** データ文の参照・変更情報（内部。公開応答には出さない）。 */
      profile?: string;
    }
  | { kind: "warehouse_state"; warehouse: WarehouseInfo }
  | { kind: "export_state"; plan: ExportPlan; result: ExportResult | null; epoch?: number }
  | { kind: "session"; session: SessionInfo }
  | { kind: "warehouse"; warehouse: string | null; warehouse_id: string | null }
  | import("../account/clone").CloneReply
  | { kind: "durable_create"; pending: PendingTable; warehouse: string; send: boolean }
  | { kind: "create_stream"; pending: PendingStream; warehouse: string; send: boolean }
  | { kind: "create_table"; pending: PendingTable }
  | { kind: "alter_columns"; pending: PendingColumns }
  | { kind: "abandoned"; objects: string[] }
  | { kind: "registration"; registration: string }
  | { kind: "rejected"; reason: string }
  | ({ kind: "instance" } & InstanceGrant)
  | WapReply
  | PipePreflightReply
  | { error: CoreError };

export interface QueryTargets {
  user: string;
  targets: { warehouse: string; operate: boolean }[];
  /** AccountService が実行中の AI SQL のうち、この利用者が照会・中止できるもの。 */
  ai?: { query_id: string; query_tag: string; warehouse_id: string }[];
  /** `cancel` で認可済みの AI SQL を中止した。 */
  cancelled?: boolean;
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

/** セッションの本人・外部ID・現在のロール（PAT の発行元と隔離観測の検証に使う）。 */
export interface SessionIdentity {
  user_id: string;
  user_name: string;
  issuer: string;
  subject: string;
  role: string;
  fixed_role: boolean;
  read_only: boolean;
  warehouse_id: string | null;
  database_id: string | null;
  schema_id: string | null;
}

/** ウェアハウスに送る文と束縛（crates/contracts の WarehouseRequest。エンジンの POST /v1/statements の本文）。 */
export interface StageSource {
  file: CopyFile;
  url: string;
}
export interface StageBinding {
  name: string;
  options: Record<string, string>;
  min_columns: number;
  sources: StageSource[];
}
export interface StageAccess {
  id: string;
  revision: string;
  root: string;
  sources: StageSource[];
}
export interface ExportOptions {
  delimiter: string;
  quote: string;
  null_string: string;
  null_strings?: string[];
}
export interface ExportPlan {
  select_sql: string;
  stage_id: string;
  stage_version: number;
  revision: string;
  root: string;
  path: string;
  file: string;
  options: ExportOptions;
}
export interface ExportResult {
  file: string;
  rows: number;
  bytes: number;
  sha256: string;
}

export interface ResultAuthorization {
  user_id: string;
  primary_role_id: string;
  effective_role_ids: string[];
  grants_version: number;
  object_versions: [string, number][];
  time_dependent_policy: boolean;
}

/** 結果キャッシュが照合する参照テーブルの確定済みデータ版。 */
export interface ResultCacheTable {
  namespace: string;
  table: string;
  table_uuid: string;
  /** 64ビットのスナップショットID。空表は null。 */
  snapshot_id: string | null;
  generation: number;
}

export interface ResultCacheInfo {
  enabled: boolean;
  eligible: boolean;
  tables: ResultCacheTable[];
  params?: Record<string, string>;
  /** セッションの現在のデータベースの不変ID。 */
  database_id?: string | null;
  /** セッションの現在のスキーマの不変ID。 */
  schema_id?: string | null;
}

/** Input for an internal fully bound read (export source or direct stage SELECT). */
export interface BoundQuery {
  session: string;
  sql: string;
  allowed?: Capability[];
  actor?: { userId: string; role: string };
  startedMs?: number;
  stageAccess?: StageAccess;
  /** ML学習・推論の内部指定（AccountServiceのML経路だけが付ける）。 */
  ml?: MlAction;
  /** MCPのツール呼び出しの期限（絶対時刻。内部のみ）。 */
  deadlineMs?: number;
}

export type QueryResult =
  | {
      kind: "arrow";
      arrow: string;
      profile?: string;
      authorization?: string | null;
      aiProof?: string | null;
      mappingPins?: string | null;
      /** エンジン応答の Content-Type（ML学習・推論の応答判定に使う。内部のみ）。 */
      contentType?: string | null;
      /** エンジンが付ける内部のML応答種別（train / infer。内部のみ）。 */
      mlMarker?: string | null;
    }
  | { kind: "redirect"; warehouse: string };

export interface WarehouseRequest {
  profile_owners?: Record<string, string[]>;
  sql: string;
  bindings: unknown[];
  streams?: unknown[];
  stages?: StageBinding[];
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
  rows_per_resultset?: number;
  result_authorization?: ResultAuthorization;
  /** 結果キャッシュの候補・登録可否と依存するデータの版。 */
  result_cache?: ResultCacheInfo;
  /** ML学習・推論の内部指定（一般の文では付けない）。 */
  ml?: MlAction;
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
  | { op: "bind"; started_ms?: number; session: string; sql: string; operation: string; allowed?: Capability[]; stage_access?: StageAccess }
  | { op: "stage_plan"; session: string; sql: string }
  | { op: "stage_query_plan"; session: string; sql: string }
  | { op: "stage_match"; pattern: string; keys: string[] }
  | { op: "classify_operation"; sql: string }
  | { op: "publication_relations"; sql: string }
  | { op: "wide_integer_casts"; sql: string }
  | { op: "session_batch"; statements: string[] }
  | { op: "classify"; sql: string }
  | { op: "ai_context"; session: string; model?: string; table?: string }
  | { op: "ml_plan"; session: string; sql: string }
  | { op: "query_targets"; session: string }
  | { op: "usable_warehouse"; session: string }
  | { op: "warehouse"; id: string }
  | { op: "gc_locked" }
  | { op: "gc_inventory"; now: number }
  | { op: "active_warehouses" }
  | { op: "warehouse_id"; name: string }
  | { op: "instance_renew"; now: number }
  | { op: "limits" }
  | { op: "resource_deadline"; now: number }
  | { op: "session_owner"; session: string; issuer: string; subject: string }
  | { op: "session_identity"; session: string }
  | { op: "session_valid"; session: string }
  | { op: "task_pending" }
  | { op: "task_get"; run: string }
  | { op: "task_prepare"; run: string }
  | { op: "task_recovery"; run: string }
  | { op: "task_timing" }
  | { op: "pipe_pending" }
  | { op: "pipe_get"; run: string }
  | { op: "pipe_prepare"; run: string }
  | { op: "pipe_recovery"; run: string };

/** `task_get` / `pipe_get` が返す実行の共通状態。 */
export interface RunInfo {
  run_id: string;
  state: string;
  error_code: string | null;
  body?: string;
  owner?: string;
  owner_name?: string;
  warehouse?: string;
  warehouse_name?: string;
  profile?: string | null;
  start_time_ms?: number;
  audit_emitted?: boolean;
  epoch?: number;
}

/** `task_get` が返す Task 実行の状態。 */
export interface TaskRunInfo extends RunInfo {
  query_id?: string;
}

/** `pipe_get` が返す Pipe 実行の状態。 */
export interface PipeRunInfo extends RunInfo {
  query_id: string;
  end_time_ms?: number | null;
}

/** Pipe の起動前確認で照合する既取込・入力予約のファイル。 */
export interface PipePreflightFile {
  location: string;
  etag: string;
  size: number;
}

/** 期限の来た Pipe の起動前確認。定義・権限の検証に失敗したものは `requires_run`。 */
export interface PipePreflightEntry {
  pipe: string;
  requires_run?: boolean;
  plan?: StagePlan;
  loads?: PipePreflightFile[];
  reserved?: PipePreflightFile[];
}

export interface PipePreflightReply {
  kind: "pipe_preflight";
  pipes: PipePreflightEntry[];
}

/** classify の DCL 対象。パーサで正規化した名前・権限だけを運ぶ。 */
export interface GrantAudit {
  revoke: boolean;
  user: boolean;
  object_name: string;
  grantee_name: string;
  privilege: string;
}

/** AI モデル作成時のアダプター登録内容（ai-governance §4.3）。 */
export interface AiModelRegistration {
  name: string;
  purposes: string[];
  dimension: number | null;
}

/** `ai_context` が返すカタログ由来の表メタデータ。クライアント申告は使わない。 */
export interface AiTableMetadata {
  objectName: string;
  columnNames: string[];
  columnTypes: string[];
}

/** AI 呼び出しの現在の認可・設定の文脈（ai-governance §4.3）。 */
export interface AiContext {
  user_id: string;
  primary_role_id: string;
  roles: string[];
  monitor_usage: boolean;
  enabled: boolean;
  scope: string;
  model_id?: string;
  name?: string;
  purposes?: string[];
  dimension?: number | null;
  table_id?: string;
  metadata?: AiTableMetadata;
  row_error_mode?: "ERROR" | "NULL";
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
          : R extends { op: "stage_query_plan" } ? StageQueryPlan
          : R extends { op: "stage_match" } ? boolean[]
          : R extends { op: "classify_operation" } ? { operation_id_required: boolean }
          : R extends { op: "publication_relations" } ? { names: string[] }
          : R extends { op: "wide_integer_casts" } ? { sql: string }
          : R extends { op: "session_batch" } ? { table: string; joinTable?: string | null; deferred?: boolean; keys: string[]; sql: string; read: boolean; insertCheck?: string | null }
          : R extends { op: "classify" }
            ? { route: Route; write_table?: string[] | null; joined?: "update" | "delete" | null; merge?: boolean; overwrite?: boolean; copy_into?: boolean; copy_export?: boolean; stage_select?: boolean; files?: StagePlan["action"]; credentials?: StageCredentials; insert_values?: boolean; insert_select?: boolean; simple_delete?: boolean; simple_update?: boolean; alter_columns?: boolean; stream_create?: boolean; truncate?: boolean; maintenance?: boolean; clone_object?: boolean; empty_create?: boolean; ctas?: boolean; wap_write?: boolean; wap_audit?: boolean; wap_publish?: boolean; wap_discard?: boolean; grant?: GrantAudit; reconcile_operation?: string; cancel_query?: string; ai_model?: AiModelRegistration; ai_history?: boolean; ai_sql?: AiSqlPlan; ml?: "train" | "infer" }
            : R extends { op: "ai_context" } ? AiContext
            : R extends { op: "ml_plan" } ? MlPlan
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
                      : R extends { op: "resource_deadline" }
                        ? { next_at: number | null }
              : R extends { op: "session_owner" }
                ? { owner: boolean }
                : R extends { op: "session_identity" }
                  ? SessionIdentity
                  : R extends { op: "session_valid" }
                    ? { valid: boolean }
                : R extends { op: "task_pending" }
                  ? { runs: string[]; audits?: string[] }
                  : R extends { op: "task_get" }
                    ? TaskRunInfo
                    : R extends { op: "task_prepare" }
                      ? {
                          warehouse: string;
                          body: string;
                          parents_pending?: boolean;
                          when: null | {
                            stream_id: string;
                            consumed_snapshot: string | null;
                            source_known: boolean;
                            source_snapshot: string | null;
                            has_data: boolean;
                          };
                        }
                      : R extends { op: "task_recovery" }
                        ? { kind: "none" | "continue" | "unknown" }
                          | {
                              kind: "reconcile";
                              warehouse: string;
                              intent: DataIntent;
                              epoch: number;
                            }
                        : R extends { op: "task_timing" }
                          ? { minute_millis: number }
                          : R extends { op: "pipe_pending" }
                            ? { runs: string[]; audits?: string[] }
                            : R extends { op: "pipe_get" }
                              ? PipeRunInfo
                              : R extends { op: "pipe_prepare" }
                                ? { warehouse: string; body: string; owner: string; owner_name: string; warehouse_name: string }
                                : R extends { op: "pipe_recovery" }
                                  ? { kind: "none" | "continue" | "unknown" }
                                    | { kind: "reconcile"; warehouse: string; intent: DataIntent; epoch: number }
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
  revision?: string;
  root?: string;
  integration?: boolean;
  action: "Put" | "Get" | "Remove" | "List";
  path: string;
  local: string | null;
  pattern: string | null;
  overwrite: boolean;
  url: string | null;
  sealed: string | null;
}
export interface StageQueryPlan {
  id: string;
  version: number;
  revision: string;
  root: string;
  url: string | null;
  sealed: string | null;
  integration: boolean;
  external: boolean;
  path: string;
  options: Record<string, string>;
}
