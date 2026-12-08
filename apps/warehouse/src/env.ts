import type { BudgetDO } from "./budget-do";
import type { Warehouse } from "./warehouse";

export interface Env {
  BUDGET: DurableObjectNamespace<BudgetDO>;
  WAREHOUSE: DurableObjectNamespace<Warehouse>;
  /** 制御のAPIの共有の秘密（secret、32文字以上）。未設定ならすべて拒否する。 */
  CONTROL_TOKEN?: string;
  /**
   * エンジンが使うカタログ（計画06c）。3つとも揃ったときだけ、Containerに渡して外への通信を開ける。
   * URIとウェアハウスは変数でもよい。トークン（R2とカタログの権限を持つR2のAPIトークン）は secret にする。
   */
  SHIROKUMA_CATALOG_URI?: string;
  SHIROKUMA_CATALOG_TYPE?: string;
  SHIROKUMA_CATALOG_VERSION?: string;
  SHIROKUMA_WAREHOUSE?: string;
  SHIROKUMA_CATALOG_TOKEN?: string;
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
