// Only the same-process Native response is eligible. No additional HTTP
// headers, persistent map, or timing fields in the saved result manifest.
export type EdgeTiming =
  | { source: "engine"; preflight_ms: number; queue_ms: number; setup_ms: number; admission_ms: number; engine_wait_ms: number }
  | { source: "result_cache"; lookup_ms: number };

const timings = new WeakMap<Response, EdgeTiming>();

export function timedResponse(response: Response, timing?: EdgeTiming): Response {
  if (timing && response.ok) timings.set(response, timing);
  return response;
}

export function auditProfile(response: Response, raw: string): string {
  const timing = timings.get(response);
  if (!timing) return raw;
  // A bad clock sample must not invalidate the underlying engine profile.
  for (const [key, value] of Object.entries(timing)) {
    if (key !== "source" && (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0)) return raw;
  }
  const original = raw.trimEnd();
  if (!original.endsWith("}")) return raw;
  try {
    const plan = JSON.parse(original);
    if (!Array.isArray(plan.nodes) || typeof plan.truncated !== "boolean" || "edge" in plan) return raw;
    // Do not reserialize the plan. Its integer metrics can exceed 2^53.
    return original.slice(0, -1) + ',"edge":' + JSON.stringify(timing) + "}";
  } catch {
    return raw;
  }
}
