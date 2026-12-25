import { describe, expect, it } from "vitest";
import { CoreFailure } from "../src/core/wasm";
import { engineFailure, insertReply } from "../src/engine/http";

function failure(status: number, body: unknown, raw = JSON.stringify(body)): CoreFailure {
  return engineFailure(new Response(raw, { status }), raw);
}

describe("engine HTTP failures", () => {
  it("reports sequence exhaustion with a stable code and fixed message without raw details", () => {
    const error = failure(400, {
      code: "SEQUENCE_EXHAUSTED",
      sqlstate: "2200H",
      message: "Sequence SECRET_SEQUENCE exhausted at http://internal/engine/value=9223372036854775807",
      query_id: "secret-query",
    });
    expect(error).toBeInstanceOf(CoreFailure);
    expect(error).toMatchObject({
      code: "SEQUENCE_EXHAUSTED",
      sqlstate: "2200H",
      status: 400,
      message: "The sequence is exhausted.",
    });
    expect(error.message).toMatch(/exhausted/i);
    expect(error.message).not.toMatch(/SECRET_SEQUENCE|internal|9223372036854775807/);
  });

  it("keeps the protected object message for policy violations", () => {
    const error = failure(422, {
      code: "POLICY_VIOLATION",
      sqlstate: "22000",
      message: "hiddenValue CAST failed",
    });
    expect(error).toMatchObject({
      code: "POLICY_VIOLATION",
      sqlstate: "22000",
      status: 422,
      message: "An error occurred while evaluating a protected object.",
    });
    expect(error.message).not.toContain("hiddenValue");
  });

  it("uses the generic code message for other engine errors", () => {
    const error = failure(400, {
      code: "SYNTAX_ERROR",
      sqlstate: "42000",
      message: "raw SQL /secret/path",
    });
    expect(error.message).toBe("The statement failed (SYNTAX_ERROR).");
    expect(error.message).not.toContain("secret");
  });

  it("falls back to a safe internal error without exposing malformed responses", async () => {
    const raw = "not json http://internal/path?token=secret";
    const error = engineFailure(new Response(raw, { status: 500 }), raw, "The engine rejected the query.");
    expect(error).toMatchObject({
      code: "INTERNAL_ERROR",
      sqlstate: "XX000",
      status: 500,
      message: "The engine rejected the query.",
    });
    expect(error.message).not.toContain("secret");

    await expect(insertReply(new Response(JSON.stringify({
      code: "SEQUENCE_EXHAUSTED",
      sqlstate: "2200H",
      message: "raw /secret",
    }), { status: 400 }))).rejects.toMatchObject({
      code: "SEQUENCE_EXHAUSTED",
      sqlstate: "2200H",
      status: 400,
      message: "The sequence is exhausted.",
    });
  });
});
