import type { Client, Result } from "./client";

export interface Session {
  user_id: string;
  user: string;
  role: string | null;
  warehouse: string | null;
  warehouse_id: string | null;
  database: string | null;
  schema: string | null;
  query_tag?: string;
  formats: Record<string, string>;
  available_roles: string[];
  active_roles: string[];
  secondary_roles: "ALL" | "NONE" | string[];
  account_privileges: string[];
  create_privileges: string[];
  warehouses: { name: string; warehouse_id: string; privileges: string[] }[];
  policy_schemas: { database: string; schema: string; privileges: string[] }[];
  has_policy: boolean;
  owns_role: boolean;
  manages_users: boolean;
}
export type Page =
  | "overview"
  | "connections"
  | "trace"
  | "worksheet"
  | "history"
  | "quality"
  | "audit"
  | "operations"
  | "table"
  | "upload"
  | "warehouses"
  | "roles"
  | "users"
  | "policies";
export type Target = [string, string, string];
export interface Params {
  target?: Target;
  objectId?: string;
  sql?: string;
  operationId?: string;
  queryId?: string;
  historyId?: string;
}
export interface View {
  root: HTMLElement;
  session: Session;
  client: Client;
  signal: AbortSignal;
  params: Params;
  go(page: Page, params?: Params): void;
  refresh(): Promise<Session>;
  error(e: unknown): void;
  notice(message: string): void;
  confirm(sql: string, title?: string, note?: string): Promise<boolean>;
}
export function records(r: Result): Record<string, unknown>[] {
  return r.rows.map((row) => Object.fromEntries(r.columns.map((key, i) => [key.toLowerCase(), row[i]])));
}
