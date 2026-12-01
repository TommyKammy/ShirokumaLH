// トークンのスコープと、文の能力（仕様書 §9、crates/contracts の capability.rs）の対応。
import type { Capability } from "../core/types";

export const SCOPE_CAPABILITY = {
  "sql:read": "read",
  "sql:write": "write",
  "sql:admin": "admin",
  "sql:egress": "egress",
} as const satisfies Record<string, Capability>;

export const SQL_SCOPES = Object.keys(SCOPE_CAPABILITY) as (keyof typeof SCOPE_CAPABILITY)[];

/** トークンのスコープが許す能力。SQLのスコープがなければ空（能力を要しない文だけ）。 */
export function capabilitiesOf(scopes: readonly string[]): Capability[] {
  const out: Capability[] = [];
  for (const s of scopes) {
    const c = (SCOPE_CAPABILITY as Record<string, Capability>)[s];
    if (c !== undefined && !out.includes(c)) out.push(c);
  }
  return out;
}

/** `scope` の値（空白区切りか配列）を配列にする。 */
export function scopeList(scope: unknown): string[] {
  if (Array.isArray(scope)) return scope.filter((s): s is string => typeof s === "string");
  if (typeof scope === "string") return scope.split(/\s+/).filter((s) => s !== "");
  return [];
}
