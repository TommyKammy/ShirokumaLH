// Small local-only helpers shared by the observation evidence tools.
import { createHash } from "node:crypto";

export const isObject = (value) => value !== null && typeof value === "object" && !Array.isArray(value);
export const arr = (value) => (Array.isArray(value) ? value : []);
export const nonEmpty = (value) => typeof value === "string" && value.trim() !== "";

export function canonicalJson(value) {
  if (Array.isArray(value)) return `[${value.map((item) => canonicalJson(item)).join(",")}]`;
  if (isObject(value)) {
    const keys = Object.keys(value).sort();
    return `{${keys.map((key) => `${JSON.stringify(key)}:${canonicalJson(value[key])}`).join(",")}}`;
  }
  return JSON.stringify(value);
}

export function sha256Text(text) {
  return createHash("sha256").update(text, "utf8").digest("hex");
}

export function clone(value) {
  return structuredClone(value);
}
