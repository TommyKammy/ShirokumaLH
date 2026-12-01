import type { AccountDO } from "./account/do";
import type { WarehouseGateDO } from "./warehouse/do";

export interface Env {
  ACCOUNT: DurableObjectNamespace<AccountDO>;
  WAREHOUSE_GATE: DurableObjectNamespace<WarehouseGateDO>;
  /** apps/warehouse の Warehouse DO（Containerの起動・停止。計画06b）。 */
  ENGINE: DurableObjectNamespace;
  /** "1" で開発用のセッションと利用者の作成を許す（計画08の認証が入るまで）。 */
  ALLOW_DEV_SESSIONS?: string;
  ACCOUNT_NAME?: string;
  ADMIN_USER?: string;
  ADMIN_ISSUER?: string;
}
