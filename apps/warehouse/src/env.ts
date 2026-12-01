import type { BudgetDO } from "./budget-do";
import type { Warehouse } from "./warehouse";

export interface Env {
  BUDGET: DurableObjectNamespace<BudgetDO>;
  WAREHOUSE: DurableObjectNamespace<Warehouse>;
  /** 制御のAPIの共有の秘密（secret、32文字以上）。未設定ならすべて拒否する。 */
  CONTROL_TOKEN?: string;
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
