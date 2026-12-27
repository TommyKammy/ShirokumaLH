// Read-only RC1 configuration audit. Node.js standard library only.
// Fixed guard rails: concurrency 1, daily 900 seconds, storage 1 GiB, overage USD 0.
import {
  GuardError,
  assertAllowedKeys,
  assertPlainObject,
  isPlainObject,
} from "./fsutil.mjs";

export const RC1_EXPECTED = Object.freeze({
  maxConcurrent: 1,
  dailyRunSeconds: 900,
  storageLimitBytes: 1073741824, // 1 GiB
  overageUsd: 0,
});

const FINDING_CODES = Object.freeze({
  maxConcurrent: "concurrency_not_1",
  dailyRunSeconds: "daily_not_900",
  storageLimitBytes: "storage_not_1gib",
  overageUsd: "overage_not_0",
});

export const FINDING_CODE_LIST = Object.freeze(Object.values(FINDING_CODES));

// Removes // and /* */ comments and trailing commas without touching string contents.
export function parseJsonc(text) {
  if (typeof text !== "string") throw new GuardError("invalid_jsonc");
  let noComments = "";
  let i = 0;
  while (i < text.length) {
    const ch = text[i];
    if (ch === '"') {
      noComments += ch;
      i += 1;
      let escaped = false;
      while (i < text.length) {
        const inner = text[i];
        noComments += inner;
        i += 1;
        if (escaped) {
          escaped = false;
        } else if (inner === "\\") {
          escaped = true;
        } else if (inner === '"') {
          break;
        }
      }
      continue;
    }
    if (ch === "/" && text[i + 1] === "/") {
      i += 2;
      while (i < text.length && text[i] !== "\n" && text[i] !== "\r") i += 1;
      continue;
    }
    if (ch === "/" && text[i + 1] === "*") {
      i += 2;
      let closed = false;
      while (i < text.length) {
        if (text[i] === "*" && text[i + 1] === "/") {
          i += 2;
          closed = true;
          break;
        }
        i += 1;
      }
      if (!closed) throw new GuardError("invalid_jsonc", "unterminated comment");
      noComments += " ";
      continue;
    }
    noComments += ch;
    i += 1;
  }

  let out = "";
  i = 0;
  while (i < noComments.length) {
    const ch = noComments[i];
    if (ch === '"') {
      out += ch;
      i += 1;
      let escaped = false;
      while (i < noComments.length) {
        const inner = noComments[i];
        out += inner;
        i += 1;
        if (escaped) {
          escaped = false;
        } else if (inner === "\\") {
          escaped = true;
        } else if (inner === '"') {
          break;
        }
      }
      continue;
    }
    if (ch === ",") {
      let j = i + 1;
      while (j < noComments.length && /\s/.test(noComments[j])) j += 1;
      if (noComments[j] === "}" || noComments[j] === "]") {
        i += 1;
        continue;
      }
    }
    out += ch;
    i += 1;
  }

  let value;
  try {
    value = JSON.parse(out);
  } catch {
    throw new GuardError("invalid_json", "configuration is not valid JSON/JSONC");
  }
  if (!isPlainObject(value)) throw new GuardError("invalid_config_root");
  return value;
}

function parseIntValue(value) {
  if (typeof value === "number") {
    return Number.isSafeInteger(value) && value >= 0 ? value : null;
  }
  if (typeof value === "string" && /^(?:0|[1-9][0-9]{0,15})$/.test(value)) {
    const parsed = Number(value);
    return Number.isSafeInteger(parsed) ? parsed : null;
  }
  return null;
}

function parseOverageValue(value) {
  if (typeof value === "number") {
    return Number.isFinite(value) && value >= 0 ? value : null;
  }
  if (typeof value === "string" && /^(?:0|[1-9][0-9]{0,15})(?:\.[0-9]{1,9})?$/.test(value)) {
    const parsed = Number(value);
    return Number.isFinite(parsed) ? parsed : null;
  }
  return null;
}

function observedNumber(value) {
  return typeof value === "number" && Number.isFinite(value) ? value : null;
}

function buildReport(source, observed) {
  const findings = [];
  for (const field of Object.keys(RC1_EXPECTED)) {
    const expected = RC1_EXPECTED[field];
    const actual = observed[field];
    if (actual !== expected) {
      findings.push({
        code: FINDING_CODES[field],
        field,
        expected,
        observed: observedNumber(actual),
      });
    }
  }
  return {
    schema: "observation-guard/config-audit/v1",
    source,
    ok: findings.length === 0,
    expected: { ...RC1_EXPECTED },
    observed: {
      maxConcurrent: observedNumber(observed.maxConcurrent),
      dailyRunSeconds: observedNumber(observed.dailyRunSeconds),
      storageLimitBytes: observedNumber(observed.storageLimitBytes),
      overageUsd: observedNumber(observed.overageUsd),
    },
    findings,
  };
}

export function auditSettings(raw) {
  assertPlainObject(raw, "settings");
  assertAllowedKeys(
    raw,
    ["schema"],
    ["maxConcurrent", "dailyRunSeconds", "storageLimitBytes", "overageUsd"],
    "settings",
  );
  if (raw.schema !== "observation-guard/rc1-settings/v1") {
    throw new GuardError("invalid_settings_schema");
  }
  const strictInteger = (value) =>
    typeof value === "number" && Number.isSafeInteger(value) && value >= 0 ? value : null;
  const strictOverage = (value) =>
    typeof value === "number" && Number.isFinite(value) && value >= 0 ? value : null;
  const observed = {
    maxConcurrent: strictInteger(raw.maxConcurrent),
    dailyRunSeconds: strictInteger(raw.dailyRunSeconds),
    storageLimitBytes: strictInteger(raw.storageLimitBytes),
    overageUsd: strictOverage(raw.overageUsd),
  };
  return buildReport("settings", observed);
}

function requireWranglerRoot(raw, label) {
  assertPlainObject(raw, label);
  if (!isPlainObject(raw.vars)) throw new GuardError(`invalid_${label}_vars`);
  return raw.vars;
}

export function auditWranglerConfigs(warehouseConfig, edgeConfig) {
  const whVars = requireWranglerRoot(warehouseConfig, "warehouse_config");
  const edgeVars = requireWranglerRoot(edgeConfig, "edge_config");
  const warehouseConcurrency = parseIntValue(whVars.MAX_CONCURRENT_CONTAINERS);
  const edgeConcurrency = parseIntValue(edgeVars.MAX_RUNNING_INSTANCES);
  const dailyRunSeconds = parseIntValue(edgeVars.DAILY_RUN_SECONDS);
  const storageLimitBytes = parseIntValue(edgeVars.STORAGE_LIMIT_BYTES);
  const overageUsd = parseOverageValue(whVars.OVERAGE_USD);

  const maxConcurrent =
    warehouseConcurrency !== null &&
    edgeConcurrency !== null &&
    warehouseConcurrency === edgeConcurrency
      ? warehouseConcurrency
      : null;
  const report = buildReport("wrangler", {
    maxConcurrent,
    dailyRunSeconds,
    storageLimitBytes,
    overageUsd,
  });
  if (
    warehouseConcurrency !== null &&
    edgeConcurrency !== null &&
    warehouseConcurrency !== edgeConcurrency
  ) {
    report.findings.push({
      code: "concurrency_mismatch",
      field: "maxConcurrent",
      expected: RC1_EXPECTED.maxConcurrent,
      observed: null,
    });
    report.ok = false;
  }
  return report;
}
