import type { BudgetDO } from "./budget-do";
import type { MaintenanceDO } from "./maintenance-do";
import type { Warehouse } from "./warehouse";

export interface Env {
  BUDGET: DurableObjectNamespace<BudgetDO>;
  WAREHOUSE: DurableObjectNamespace<Warehouse>;
  /** 管理用のオンデマンドContainer（ADR-0003、3B-01）。SQL用のWarehouseとは別のDO。 */
  MAINTENANCE: DurableObjectNamespace<MaintenanceDO>;
  /** 制御のAPIの共有の秘密（secret、32文字以上）。未設定ならすべて拒否する。 */
  CONTROL_TOKEN?: string;
  /** 管理用の内部バインディングを認証する共有の秘密（secret、32文字以上。エッジのGC_TOKENと同じ値）。 */
  GC_TOKEN?: string;
  /** "1" の間は管理用の起動を拒否する（ADR-0003の経路切替・3B-03の凍結）。 */
  ACCOUNT_MAINTENANCE_FROZEN?: string;
  /**
   * エンジンが使うカタログ（計画06c）。3つとも揃ったときだけ、Containerに渡して外への通信を開ける。
   * URIとウェアハウスは変数でもよい。トークン（R2とカタログの権限を持つR2のAPIトークン）は secret にする。
   */
  SHIROKUMA_CATALOG_URI?: string;
  SHIROKUMA_CATALOG_TYPE?: string;
  SHIROKUMA_CATALOG_VERSION?: string;
  SHIROKUMA_WAREHOUSE?: string;
  SHIROKUMA_CATALOG_TOKEN?: string;
  /** 管理用Container（--gc-http）が使う専用バケットとS3の資格情報（3B-01、ADR-0003）。 */
  SHIROKUMA_GC_BUCKET?: string;
  SHIROKUMA_S3_ACCESS_KEY_ID?: string;
  SHIROKUMA_S3_SECRET_ACCESS_KEY?: string;
  SHIROKUMA_S3_ENDPOINT?: string;
  SHIROKUMA_S3_REGION?: string;
  SHIROKUMA_S3_PATH_STYLE?: string;
  /** エンジンが同時に実行する文の数（既定1。超えた文は待つ。engine-env.ts）。 */
  ENGINE_MAX_CONCURRENT_STATEMENTS?: string;
  /** アイドル停止までの秒（既定60）。 */
  SLEEP_AFTER_SECONDS?: string;
  // 変数（budget.ts の configFromEnv）
  ALLOW_LARGE_INSTANCE?: string;
  CONTAINERS_HALT?: string;
  MAX_CONCURRENT_CONTAINERS?: string;
  MAX_RUN_SECONDS?: string;
  LIFETIME_MARGIN_SECONDS?: string;
  FREE_FRACTION?: string;
  OVERAGE_USD?: string;
}
