// 文の結果（HTTPの応答）を、MCPのツールの結果にするためのJSONにする。
// エンジンの結果はArrow IPCのストリーム、制御プレーンの結果とエラーはJSON。行数は上限で切る（ADR-0001 §5「MCP」）。
import { type DataType, Type, tableFromIPC } from "apache-arrow";
import { ARROW_STREAM } from "../wire";

/** MCPのツールが返す行数の上限。 */
export const MCP_MAX_ROWS = 1000;

/**
 * Arrowのdecimal（32ビットの語を下位から並べた2の補数）を、scaleを当てた正確な10進の文字列にする。
 * 整数の `SUM` も `Decimal128(38, 0)` になる（crates/engine/src/numeric.rs）。
 */
export function decimalString(words: Uint32Array, scale: number): string {
  let n = 0n;
  for (let i = words.length - 1; i >= 0; i--) n = (n << 32n) | BigInt(words[i]!);
  const bits = BigInt(words.length * 32);
  if (words.length > 0 && (words[words.length - 1]! & 0x8000_0000) !== 0) n -= 1n << bits;
  const negative = n < 0n;
  let digits = (negative ? -n : n).toString();
  if (scale > 0) {
    digits = digits.padStart(scale + 1, "0");
    digits = `${digits.slice(0, -scale)}.${digits.slice(-scale)}`;
  } else if (scale < 0) {
    digits = n === 0n ? "0" : digits + "0".repeat(-scale);
  }
  return negative ? `-${digits}` : digits;
}

function cell(v: unknown, type: DataType): unknown {
  if (v === null || v === undefined) return null;
  if (type.typeId === Type.Decimal && v instanceof Uint32Array) {
    return decimalString(v, (type as unknown as { scale: number }).scale);
  }
  return plain(v);
}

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
    const fields = table.schema.fields;
    const columns = fields.map((f) => ({ name: f.name, type: String(f.type) }));
    // 列は位置で読む（同じ名前の列が2つあっても取り違えない）。
    const vectors = fields.map((_, j) => table.getChildAt(j));
    const rows: unknown[][] = [];
    const n = Math.min(table.numRows, MCP_MAX_ROWS);
    for (let i = 0; i < n; i++) {
      rows.push(fields.map((f, j) => cell(vectors[j]?.get(i), f.type)));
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
