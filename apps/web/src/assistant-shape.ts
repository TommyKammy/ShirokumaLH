import { ApiError, quote, type AssistantRequest, type Result } from "./client";
import { records } from "./shared";

export const ASSISTANT_PURPOSES = [
  { value: "generate", label: "SQLを作成", scope: "MASKED_DATA" },
  { value: "diagnose", label: "エラーを解説", scope: "MASKED_DATA" },
  { value: "explain", label: "クエリを説明", scope: "MASKED_DATA" },
  { value: "comment", label: "コメント案", scope: "METADATA_ONLY" },
] as const;
export type AssistantPurpose = (typeof ASSISTANT_PURPOSES)[number]["value"];

export const ASSISTANT_SHAPE_VOCABULARY = [
  "SELECT",
  "DISTINCT",
  "FROM",
  "JOIN",
  "WHERE",
  "GROUP BY",
  "HAVING",
  "QUALIFY",
  "ORDER BY",
  "LIMIT",
  "COUNT",
  "SUM",
  "AVG",
  "MIN",
  "MAX",
] as const;
export type AssistantShapeTerm = (typeof ASSISTANT_SHAPE_VOCABULARY)[number];
const shapeOrder = new Map<string, number>(ASSISTANT_SHAPE_VOCABULARY.map((term, index) => [term, index]));

export const ASSISTANT_ERROR_CODES = [
  "SYNTAX_ERROR",
  "OBJECT_NOT_FOUND",
  "INSUFFICIENT_PRIVILEGES",
  "INVALID_PARAMETER_VALUE",
  "INVALID_VALUE_FOR_TYPE",
  "VECTOR_DIMENSION_MISMATCH",
  "STATEMENT_TIMEOUT",
  "FEATURE_NOT_SUPPORTED",
] as const;
export type AssistantErrorCode = (typeof ASSISTANT_ERROR_CODES)[number];

export function isAssistantErrorCode(code: string): code is AssistantErrorCode {
  return (ASSISTANT_ERROR_CODES as readonly string[]).includes(code);
}

export function assistantErrorCode(error: unknown): AssistantErrorCode | null {
  return error instanceof ApiError && isAssistantErrorCode(error.code) ? error.code : null;
}

type Token = { kind: "word" | "symbol" | "literal" | "other"; value: string };

function isWordStart(ch: string): boolean {
  return /[A-Za-z_]/.test(ch);
}

function isWordPart(ch: string): boolean {
  return /[A-Za-z0-9_]/.test(ch);
}

// 文字列・引用識別子・コメント・ドル引用を読み飛ばした語だけを返す。
function tokenize(sql: string): Token[] | null {
  const tokens: Token[] = [];
  let i = 0;
  while (i < sql.length) {
    const ch = sql[i]!;
    if (/\s/.test(ch)) {
      i++;
      continue;
    }
    if (ch === "'" || ch === '"') {
      const opened = ch;
      i++;
      let closed = false;
      while (i < sql.length) {
        const current = sql[i]!;
        if (current === "\\") {
          i += 2;
          continue;
        }
        if (current === opened) {
          if (sql[i + 1] === opened) {
            i += 2;
            continue;
          }
          i++;
          closed = true;
          break;
        }
        i++;
      }
      if (!closed) return null;
      tokens.push({ kind: "literal", value: "" });
      continue;
    }
    if (ch === "-" && sql[i + 1] === "-") {
      i += 2;
      while (i < sql.length && sql[i] !== "\n" && sql[i] !== "\r") i++;
      continue;
    }
    if (ch === "/" && sql[i + 1] === "*") {
      const end = sql.indexOf("*/", i + 2);
      if (end < 0) return null;
      // 入れ子のコメントは対応を推測せず拒否する。
      if (sql.indexOf("/*", i + 2) >= 0 && sql.indexOf("/*", i + 2) < end) return null;
      i = end + 2;
      continue;
    }
    if (ch === "$") {
      let j = i + 1;
      if (j < sql.length && isWordStart(sql[j]!)) {
        j++;
        while (j < sql.length && isWordPart(sql[j]!)) j++;
      }
      if (sql[j] === "$") {
        const tag = sql.slice(i, j + 1);
        const close = sql.indexOf(tag, j + 1);
        if (close < 0) return null;
        i = close + tag.length;
        tokens.push({ kind: "literal", value: "" });
        continue;
      }
      // ドル引用として確定できない $ は構造を推測しない。
      return null;
    }
    if (ch === "(" || ch === ")" || ch === ";" || ch === "," || ch === ".") {
      tokens.push({ kind: "symbol", value: ch });
      i++;
      continue;
    }
    if (isWordStart(ch)) {
      let j = i + 1;
      while (j < sql.length && isWordPart(sql[j]!)) j++;
      tokens.push({ kind: "word", value: sql.slice(i, j).toUpperCase() });
      i = j;
      continue;
    }
    tokens.push({ kind: "other", value: ch });
    i++;
  }
  return tokens;
}

export function queryShape(sql: string): AssistantShapeTerm[] | null {
  const tokens = tokenize(sql);
  if (!tokens || tokens.length < 2) return null;
  if (tokens[0]?.kind !== "word" || tokens[0].value !== "SELECT") return null;
  if (!tokens.slice(1).some((token) => !(token.kind === "symbol" && token.value === ";"))) return null;

  const found = new Set<AssistantShapeTerm>(["SELECT"]);
  let depth = 0;
  for (let i = 0; i < tokens.length; i++) {
    const token = tokens[i]!;
    if (token.kind === "symbol") {
      if (token.value === "(") depth++;
      else if (token.value === ")") {
        depth--;
        if (depth < 0) return null;
      } else if (token.value === ";" && i !== tokens.length - 1) {
        return null;
      }
      continue;
    }
    if (token.kind !== "word") continue;
    const word = token.value;
    if (word === "SELECT") {
      if (i !== 0) return null;
      continue;
    }
    if (
      word === "DISTINCT" ||
      word === "FROM" ||
      word === "JOIN" ||
      word === "WHERE" ||
      word === "HAVING" ||
      word === "QUALIFY" ||
      word === "LIMIT"
    ) {
      found.add(word);
      continue;
    }
    if (word === "GROUP" || word === "ORDER") {
      const next = tokens[i + 1];
      if (next?.kind === "word" && next.value === "BY") {
        found.add((word + " BY") as AssistantShapeTerm);
        i++;
      }
      continue;
    }
    if (word === "COUNT" || word === "SUM" || word === "AVG" || word === "MIN" || word === "MAX") {
      const next = tokens[i + 1];
      if (next?.kind === "symbol" && next.value === "(") found.add(word);
    }
  }
  if (depth !== 0) return null;
  return ASSISTANT_SHAPE_VOCABULARY.filter((term) => found.has(term));
}

export function isAssistantShape(shape: readonly string[]): shape is AssistantShapeTerm[] {
  if (!shape.length || shape[0] !== "SELECT") return false;
  let last = -1;
  for (const term of shape) {
    const index = shapeOrder.get(term);
    if (index === undefined || index <= last) return false;
    last = index;
  }
  return true;
}

export interface AssistantTable {
  display: string;
  qualified: string;
  database: string;
  schema: string;
  name: string;
}

export interface AssistantColumn {
  name: string;
  type: string;
}

// SHOW TABLES の行から名前だけを使い、各要素を引用した 3 部名を作る。
export function assistantTables(result: Result): AssistantTable[] {
  const tables: AssistantTable[] = [];
  const seen = new Set<string>();
  for (const row of records(result)) {
    const database = row.database_name;
    const schema = row.schema_name;
    const name = row.name;
    if (
      typeof database !== "string" ||
      !database ||
      typeof schema !== "string" ||
      !schema ||
      typeof name !== "string" ||
      !name
    )
      continue;
    const qualified = [database, schema, name].map(quote).join(".");
    if (seen.has(qualified)) continue;
    seen.add(qualified);
    tables.push({ display: database + "." + schema + "." + name, qualified, database, schema, name });
  }
  return tables;
}

// DESCRIBE TABLE の行から列名と型だけを取り、コメントなどは使わない。
export function assistantColumns(result: Result): AssistantColumn[] {
  const columns: AssistantColumn[] = [];
  for (const row of records(result)) {
    const name = row.name;
    const type = row.type;
    if (typeof name !== "string" || !name || typeof type !== "string" || !type) continue;
    columns.push({ name, type });
  }
  return columns;
}

export interface AssistantDraft {
  purpose: AssistantPurpose;
  model: string;
  table: string;
  question?: string;
  errorCode?: string | null;
  shape?: readonly string[] | null;
}

export function assistantRequest(draft: AssistantDraft): AssistantRequest | null {
  const model = draft.model.trim();
  if (!model || !draft.table) return null;
  switch (draft.purpose) {
    case "generate": {
      const question = (draft.question ?? "").trim();
      if (!question || question.length > 1000) return null;
      return { model, table: draft.table, action: "generate", question };
    }
    case "diagnose": {
      const errorCode = draft.errorCode;
      if (!errorCode || !isAssistantErrorCode(errorCode)) return null;
      return { model, table: draft.table, action: "diagnose", errorCode };
    }
    case "explain": {
      const shape = draft.shape;
      if (!shape || !isAssistantShape(shape)) return null;
      return { model, table: draft.table, action: "explain", shape: [...shape] };
    }
    case "comment":
      return { model, table: draft.table, action: "comment" };
  }
}
