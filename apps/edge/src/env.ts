import type { AccountDO } from "./account/do";
import type { WarehouseGateDO, WarmPoolDO } from "./warehouse/do";

import type { StageEnv } from "./account/stage";
export interface Env extends StageEnv {
  GC_ENGINE_URL?: string;
  /** Optional private VPC service for the dedicated /gc endpoint. */
  GC_SERVICE?: Fetcher;
  GC_TOKEN?: string;
  GC_WORKFLOW?: Workflow;
  TASK_WORKFLOW?: Workflow;
  /** "1" の間は管理用の処理（GC・CLONE・定期Workflow）を凍結する（ADR-0003、3B-01/03）。 */
  ACCOUNT_MAINTENANCE_FROZEN?: string;
  /** 復元した正本でだけ使用する一回限りの失効記録のID。 */
  ACCOUNT_RESTORE_ID?: string;
  /** アカウント専用の監査用ストリームと、書き込み先の Iceberg 名前空間。 */
  AUDIT_PIPELINE?: { send(events: import("./audit").AuditEvent[]): Promise<void> };
  AUDIT_NAMESPACE?: string;
  RESULTS: R2Bucket;
  ACCOUNT: DurableObjectNamespace<AccountDO>;
  WAREHOUSE_GATE: DurableObjectNamespace<WarehouseGateDO>;
  /** 待機プール（仕様書 §6.3。warehouse/pool.ts）。アカウントで1つ。 */
  WARM_POOL: DurableObjectNamespace<WarmPoolDO>;
  /** apps/warehouse の Warehouse DO（Containerの起動・停止。計画06b）。 */
  ENGINE: DurableObjectNamespace;
  /** Better Authの保存先（計画08）。 */
  DB: D1Database;
  /** Better Authの秘密（`wrangler secret put BETTER_AUTH_SECRET`）。 */
  BETTER_AUTH_SECRET?: string;
  /** 公開のURL（発行者とMCPの保護リソースの識別子になる）。 */
  PUBLIC_URL?: string;
  /** "1" でメールとパスワードでの新しい登録を許す（段階0の開発用）。 */
  ALLOW_SIGNUP?: string;
  /** 汎用のOIDCのIdPの発行者（`iss`。段階1Aの1A-01）。なければOIDCでのログインはできない。 */
  OIDC_ISSUER?: string;
  /** IdPに登録したクライアントのID。 */
  OIDC_CLIENT_ID?: string;
  /** クライアントの秘密（`wrangler secret put OIDC_CLIENT_SECRET`。公開クライアントなら与えない）。 */
  OIDC_CLIENT_SECRET?: string;
  /** セットアップ用の資格情報（`wrangler secret put SETUP_TOKEN`。最初の管理者を作るときだけ使う）。 */
  SETUP_TOKEN?: string;
  /** "dev" なら ADMIN_USER の管理者を最初から置く（開発用）。既定はセットアップ用の資格情報。 */
  FIRST_ADMIN?: string;
  /**
   * 最初の管理者（名前は ADMIN_USER）の外部IDの `sub`（仕様書 §4.1）。与えると、この外部IDの人だけを最初から
   * 管理者にする。発行者は FIRST_ADMIN_ISSUER（なければ OIDC_ISSUER）。
   */
  FIRST_ADMIN_SUBJECT?: string;
  FIRST_ADMIN_ISSUER?: string;
  /** 費用の上限（仕様書 §6.4。account/service.ts の limitsFromEnv）。空なら上限なし。 */
  MAX_RUNNING_INSTANCES?: string;
  DAILY_RUN_SECONDS?: string;
  STORAGE_LIMIT_BYTES?: string;
  WARM_POOL_SIZE?: string;
  /** AI の配備設定（初回利用時に検証する）。AI_API_TOKEN はアダプターだけが読む。 */
  AI_ROUTE_JSON?: string;
  AI_DEFAULT_MODELS_JSON?: string;
  AI_API_TOKEN?: string;
  AI_DAILY_BUDGET_MICROS?: string;
  /**
   * 開発用: ネイティブ版のエンジンサーバー（crates/server）のURL。与えると、ContainerのDOを通らずにこのエンジンへ送る
   * （計画09の両ターゲットの契約テスト）。本番では空のまま。
   */
  ENGINE_URL?: string;
  /**
   * 開発用: ウェアハウスの `AUTO_SUSPEND` の1秒の長さ（ミリ秒）。契約テストで自動停止を待つ時間を縮める。本番では空のまま。
   */
  DEV_WAREHOUSE_SECOND_MS?: string;
  /** 開発用: Task の SCHEDULE の1分の長さ（ミリ秒）。契約試験で縮める。本番では空のまま。 */
  DEV_TASK_MINUTE_MS?: string;
  /** "1" で開発用のセッションと利用者の作成を許す。 */
  ALLOW_DEV_SESSIONS?: string;
  /** 隔離観測用API（段階3E-01B-0）。"1" で有効。既定は無効。ALLOW_DEV_SESSIONS が明示的な "0" のときだけ動く（未指定は無効）。 */
  OBSERVATION_ENABLED?: string;
  /** 隔離観測用APIの期限（Unix ミリ秒、明示必須、今から24時間以内）。 */
  OBSERVATION_EXPIRES_AT?: string;
  /** 隔離観測用APIを許可する1人の SQL ユーザーID（32桁の16進）。 */
  OBSERVATION_USER_ID?: string;
  /** 隔離観測用APIを許可する1つのウェアハウスのオブジェクトID（32桁の16進）。 */
  OBSERVATION_WAREHOUSE_ID?: string;
  ACCOUNT_NAME?: string;
  ADMIN_USER?: string;
  /**
   * Account DOのインスタンスの名前（既定 "account"）と配置のヒント、ウェアハウスのDO・ContainerのDO・待機プールのDOの
   * 配置のヒント（`apac`・`enam` など）。ウェアハウスのDOなどのヒントがなければ `ACCOUNT_LOCATION_HINT`、それもなければ
   * Account DO が調べた地域を使う（placement.ts）。DOの配置は最初に作られたときに決まるので、配置を変えるときは名前も変える。
   */
  ACCOUNT_INSTANCE?: string;
  ACCOUNT_LOCATION_HINT?: string;
  GATE_LOCATION_HINT?: string;
}
