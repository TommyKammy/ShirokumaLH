import { describe, expect, it } from "vitest";
import {
  isAssistantErrorCode,
  isAssistantShape,
} from "../src/ai/assistant-fields";

describe("assistant field vocabularies", () => {
  it("accepts only the fixed assistant error codes", () => {
    const valid = [
      "SYNTAX_ERROR",
      "OBJECT_NOT_FOUND",
      "INSUFFICIENT_PRIVILEGES",
      "INVALID_PARAMETER_VALUE",
      "INVALID_VALUE_FOR_TYPE",
      "VECTOR_DIMENSION_MISMATCH",
      "STATEMENT_TIMEOUT",
      "FEATURE_NOT_SUPPORTED",
    ];
    for (const code of valid) {
      expect(isAssistantErrorCode(code), code).toBe(true);
    }
    for (const invalid of [
      "",
      "NUMERIC_VALUE_OUT_OF_RANGE",
      "QUERY_CANCELLED",
      "syntax_error",
      " SYNTAX_ERROR",
      "SYNTAX_ERROR ",
      "SYNTAX_ERROR\n",
      "INVALID_PARAMETER_VALUE ",
      undefined,
      null,
      1,
      true,
      ["SYNTAX_ERROR"],
      { code: "SYNTAX_ERROR" },
    ]) {
      expect(isAssistantErrorCode(invalid), String(invalid)).toBe(false);
    }
  });

  it("accepts only ordered distinct assistant shape terms starting with SELECT", () => {
    const all = [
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
    ];
    expect(isAssistantShape(["SELECT"])).toBe(true);
    expect(isAssistantShape(["SELECT", "WHERE", "LIMIT"])).toBe(true);
    expect(isAssistantShape(["SELECT", "DISTINCT", "FROM", "ORDER BY", "MAX"])).toBe(true);
    expect(isAssistantShape(all)).toBe(true);
    expect(isAssistantShape(Object.freeze(["SELECT", "GROUP BY"]))).toBe(true);

    for (const invalid of [
      [],
      ["FROM"],
      ["WHERE", "SELECT"],
      ["SELECT", "WHERE", "FROM"],
      ["SELECT", "SELECT"],
      ["SELECT", "LIMIT", "WHERE"],
      ["SELECT", "JOIN", "GROUP BY", "HAVING", "HAVING"],
      ["SELECT", "UNKNOWN"],
      ["SELECT", " "],
      ["SELECT", "COUNT", "SUM", "AVG", "MIN", "MAX", "COUNT"],
      ["SELECT", 1],
      ["SELECT", null],
      "SELECT",
      { terms: ["SELECT"] },
      null,
      undefined,
    ]) {
      expect(isAssistantShape(invalid), JSON.stringify(invalid)).toBe(false);
    }

    const sparse: string[] = [];
    sparse[0] = "SELECT";
    sparse[2] = "LIMIT";
    expect(isAssistantShape(sparse)).toBe(false);
  });
});
