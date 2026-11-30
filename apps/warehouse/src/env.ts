import type { BudgetDO } from "./budget-do";
import type { Warehouse } from "./warehouse";

export interface Env {
  BUDGET: DurableObjectNamespace<BudgetDO>;
  WAREHOUSE: DurableObjectNamespace<Warehouse>;
  // 変数（budget.ts の configFromEnv）
  ALLOW_LARGE_INSTANCE?: string;
  CONTAINERS_HALT?: string;
  MAX_CONCURRENT_CONTAINERS?: string;
  MAX_RUN_SECONDS?: string;
  LIFETIME_MARGIN_SECONDS?: string;
  FREE_FRACTION?: string;
  OVERAGE_USD?: string;
}
