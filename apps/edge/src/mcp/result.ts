// 文の結果（HTTPの応答）を、MCPのツールの結果にするためのJSONにする。
// エンジンの結果はArrow IPCのストリーム、制御プレーンの結果とエラーはJSON。行数は上限で切る（ADR-0001 §5「MCP」）。
import { tableFromIPC } from "apache-arrow";
import { ARROW_STREAM } from "../wire";

/** MCPのツールが返す行数の上限。 */
export const MCP_MAX_ROWS = 1000;

function plain(v: unknown): unknown {
  if (typeof v === "bigint") return Number.isSafeInteger(Number(v)) ? Number(v) : v.toString();
  if (v instanceof Date) return v.toISOString();
  if (v instanceof Uint8Array) return `0x${[...v].map((b) => b.toString(16).padStart(2, "0")).join("")}`;
  if (v !== null && typeof v === "object" && "toJSON" in v && typeof v.toJSON === "function") return v.toJSON();
  return v;
}

export interface SqlResult {
  route?: string;
  columns?: { name: string; type?: string }[];
  rows?: unknown[][];
  truncated?: boolean;
  code?: string;
  sqlstate?: string;
  message?: string;
}

export async function decodeResult(res: Response): Promise<SqlResult> {
  const type = res.headers.get("content-type") ?? "";
  if (res.ok && type.startsWith(ARROW_STREAM)) {
    const table = tableFromIPC(new Uint8Array(await res.arrayBuffer()));
    const columns = table.schema.fields.map((f) => ({ name: f.name, type: String(f.type) }));
    const rows: unknown[][] = [];
    const n = Math.min(table.numRows, MCP_MAX_ROWS);
    for (let i = 0; i < n; i++) {
      const row = table.get(i);
      rows.push(columns.map((c) => plain(row?.[c.name])));
    }
    return { route: "warehouse", columns, rows, truncated: table.numRows > MCP_MAX_ROWS };
  }
  const body = (await res.json().catch(() => ({ code: "INTERNAL_ERROR", message: `HTTP ${res.status}` }))) as SqlResult & {
    rows?: unknown[][];
  };
  if (Array.isArray(body.rows) && body.rows.length > MCP_MAX_ROWS) {
    return { ...body, rows: body.rows.slice(0, MCP_MAX_ROWS), truncated: true };
  }
  return body;
}
