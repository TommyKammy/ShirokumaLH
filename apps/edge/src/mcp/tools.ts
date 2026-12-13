// MCP の引数から SQL を1文だけ作る。名前の各要素はカタログに記録された表記で受け取る。
import { z } from "zod";
import { MCP_MAX_ROWS } from "./result";

const part = z.string().min(1).max(255).refine(s => !/[\0\p{Surrogate}]/u.test(s));
const objects = ["database", "schema", "table", "view", "warehouse", "user", "masking_policy", "row_access_policy"] as const;
const plural = {
  database: "DATABASES", schema: "SCHEMAS", table: "TABLES", view: "VIEWS", warehouse: "WAREHOUSES",
  user: "USERS", role: "ROLES", masking_policy: "MASKING POLICIES", row_access_policy: "ROW ACCESS POLICIES",
};
const quote = (name: string) => '"' + name.replaceAll('"', '""') + '"';
const inSchema = new Set(["table", "view", "masking_policy", "row_access_policy"]);

export const describeInput = z.strictObject({
  kind: z.enum(objects),
  name: z.array(part).min(1).max(3).describe('Exact identifier parts, e.g. ["SALES","RAW","ORDERS"]. Omit SQL quotes.'),
}).refine(({ kind, name }) => name.length <= (inSchema.has(kind) ? 3 : kind === "schema" ? 2 : 1),
  "Too many name parts for this object kind.");

export function describeSql({ kind, name }: z.infer<typeof describeInput>) {
  return "DESCRIBE " + kind.replaceAll("_", " ").toUpperCase() + " " + name.map(quote).join(".");
}

export const listInput = z.strictObject({
  kind: z.enum([...objects, "role"]),
  database: part.optional().describe("Exact database name for schemas or schema objects."),
  schema: part.optional().describe("Exact schema name for tables, views or policies."),
}).refine(({ kind, database, schema }) =>
  (database === undefined || kind === "schema" || inSchema.has(kind)) && (schema === undefined || inSchema.has(kind)),
  "Invalid database or schema scope for this object kind.");

export function listSql({ kind, database, schema }: z.infer<typeof listInput>) {
  const sql = "SHOW " + plural[kind];
  if (schema !== undefined) {
    const path = database === undefined ? [schema] : [database, schema];
    return sql + " IN SCHEMA " + path.map(quote).join(".");
  }
  return database === undefined ? sql : sql + " IN DATABASE " + quote(database);
}

export const explainInput = z.strictObject({
  sql: z.string().min(1).max(100_000).describe("One query, without EXPLAIN."),
  format: z.enum(["text", "json"]).optional(),
});

export function explainSql({ sql, format }: z.infer<typeof explainInput>) {
  return "EXPLAIN USING " + (format === "json" ? "JSON" : "TEXT") + " " + sql;
}

export const historyInput = z.strictObject({
  limit: z.number().int().min(1).max(MCP_MAX_ROWS).optional().describe("Number of recent visible queries, default 100."),
});

export function historySql({ limit = 100 }: z.infer<typeof historyInput>) {
  return "SELECT QUERY_ID, OPERATION_ID, ROUTE, USER_NAME, ROLE_NAME, WAREHOUSE_NAME, QUERY_TAG, " +
    "START_TIME, END_TIME, EXECUTION_STATUS, ERROR_CODE, QUERY_TEXT, BYTES_SCANNED " +
    "FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY(RESULT_LIMIT => " + limit + ")) ORDER BY END_TIME DESC NULLS FIRST, EVENT_ID DESC";
}
