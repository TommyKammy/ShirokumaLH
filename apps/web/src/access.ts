import type { Page, Session } from "./shared";

// 表示の判断にだけ使う。文と対象の認可はエッジが毎回行う。
export function menu(s: Session): Page[] {
  const pages: Page[] = [
    "overview",
    "connections",
    "trace",
    "worksheet",
    "history",
    "quality",
    "operations",
    "table",
  ];
  const can = (p: string) => s.account_privileges.includes(p);
  const create = (kind: string) => s.create_privileges.includes("CREATE " + kind);
  if (
    create("WAREHOUSE") ||
    s.warehouses.some((w) => w.privileges.some((p) => ["OPERATE", "MODIFY", "MONITOR", "OWNERSHIP"].includes(p)))
  )
    pages.push("warehouses");
  if (create("ROLE") || can("MANAGE GRANTS") || s.owns_role) pages.push("roles");
  if (create("USER") || can("CREATE USER") || s.manages_users) pages.push("users");
  if (s.has_policy || s.policy_schemas.length || can("APPLY MASKING POLICY") || can("APPLY ROW ACCESS POLICY"))
    pages.push("policies");
  if (s.active_roles.includes("ACCOUNTADMIN")) pages.push("audit");
  return pages;
}
