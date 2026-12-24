// ワークベンチの AI アシスタントが送信できる固定語彙の検証。

const ASSISTANT_ERROR_CODES: ReadonlySet<string> = new Set([
  "SYNTAX_ERROR",
  "OBJECT_NOT_FOUND",
  "INSUFFICIENT_PRIVILEGES",
  "INVALID_PARAMETER_VALUE",
  "INVALID_VALUE_FOR_TYPE",
  "VECTOR_DIMENSION_MISMATCH",
  "STATEMENT_TIMEOUT",
  "FEATURE_NOT_SUPPORTED",
]);

const ASSISTANT_SHAPE_TERMS = [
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

const ASSISTANT_SHAPE_POSITIONS: ReadonlyMap<string, number> = new Map(
  ASSISTANT_SHAPE_TERMS.map((term, index) => [term, index]),
);

export function isAssistantErrorCode(value: unknown): value is string {
  return typeof value === "string" && ASSISTANT_ERROR_CODES.has(value);
}

export function isAssistantShape(value: unknown): value is string[] {
  if (!Array.isArray(value) || value.length === 0 || value.length > ASSISTANT_SHAPE_TERMS.length) {
    return false;
  }
  let previous = -1;
  for (let index = 0; index < value.length; index++) {
    if (!Object.hasOwn(value, index)) return false;
    const term: unknown = value[index];
    if (typeof term !== "string") return false;
    const position = ASSISTANT_SHAPE_POSITIONS.get(term);
    if (position === undefined || position <= previous) return false;
    previous = position;
  }
  return value[0] === "SELECT";
}
