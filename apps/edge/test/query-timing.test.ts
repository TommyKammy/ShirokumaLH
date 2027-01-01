import { auditEvent } from "../src/audit";
import { stripProfile } from "../src/statement";
import { expect, it } from "vitest";
import { auditProfile, timedResponse } from "../src/query/timing";

it("keeps timing request-local without rewriting 64-bit metrics or transport headers", () => {
  const raw = '{"nodes":[{"bytes":9007199254740993}],"truncated":false}';
  const response = timedResponse(new Response(), { source: "result_cache", lookup_ms: 0 });
  expect([...response.headers]).toEqual([]);
  expect(auditProfile(response, raw)).toContain("9007199254740993");
  expect(JSON.parse(auditProfile(response, raw)).edge).toEqual({ source: "result_cache", lookup_ms: 0 });
  expect(auditProfile(new Response(), raw)).toBe(raw);
  for (const input of ["", "invalid}", '{"route":"warehouse"}', '{"error_owners":[]}']) {
    expect(auditProfile(response, input)).toBe(input);
  }
  expect(auditProfile(timedResponse(new Response(null, { status: 500 }), {
    source: "result_cache", lookup_ms: 0,
  }), raw)).toBe(raw);
});

it("preserves engine metrics when a clock sample is invalid", () => {
  const raw = '{"nodes":[],"truncated":false}';
  for (const lookup_ms of [-1, NaN, Infinity, 0.1, 2 ** 53]) {
    expect(auditProfile(timedResponse(new Response(), { source: "result_cache", lookup_ms }), raw)).toBe(raw);
  }
});

it("records timing once from inline, referenced and cached plans without returning private headers", () => {
  const raw = '{"nodes":[],"truncated":false}';
  const header = "x-shirokuma-internal-profile";
  const ref = "x-shirokuma-profile-ref";
  for (const mode of ["inline", "reference", "cached"]) {
    const event = auditEvent("QUERY", "SQL");
    const headers = new Headers();
    if (mode === "inline") headers.set(header, raw);
    else event.profile = raw;
    if (mode === "reference") headers.set(ref, "ref");
    const timing = mode === "cached" ? { source: "result_cache" as const, lookup_ms: 1 }
      : { source: "engine" as const, preflight_ms: 1, queue_ms: 2, setup_ms: 3, admission_ms: 4, engine_wait_ms: 5 };
    const response = timedResponse(new Response(null, { headers }), timing);
    const result = stripProfile(response, event);
    expect(result.headers.has(header)).toBe(false);
    expect(result.headers.has(ref)).toBe(false);
    expect(JSON.parse(event.profile).edge).toEqual(timing);
    expect(auditProfile(response, event.profile)).toBe(event.profile);
  }
});
