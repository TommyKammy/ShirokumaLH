// Local-only preflight for Stage 3E observation evidence.
// Reuses scripts/stage3b-observe.mjs collectBundle/evaluateBundle without
// relaxing any existing judgement. It reads only the paths given to it.
import { existsSync, lstatSync, readFileSync, readdirSync } from "node:fs";
import { basename, extname, join, relative, resolve } from "node:path";
import { collectBundle, evaluateBundle, SCHEMA as OBSERVE_SCHEMA } from "../../scripts/stage3b-observe.mjs";
import { arr, isObject, nonEmpty } from "./util.mjs";

export const PREFLIGHT_SCHEMA = "observation-evidence-preflight/v1";
export const EXPECTED_P95_CONDITIONS = ["morning:alone", "morning:load", "night:alone", "night:load"];
export const FIXED_P95 = Object.freeze({
  alone_p95_ms: 20,
  load_p95_ms: 50,
  pairs: 1000,
  warmup: 100,
  load: 8,
  path: 2,
});

const SENSITIVE_KEY =
  /^(?:password|passwd|passphrase|secret|client_?secret|api_?key|api_?secret|private_?key|secret_?key|access_?token|refresh_?token|id_?token|bearer_?token|auth_?token|session_?token|session_?key|authorization|cookie|set_?cookie|credential|credentials|account_?id|cf_?account_?id|zone_?id|token|pat)$/i;

const SENSITIVE_KEY_NORMALIZED =
  /^(?:password|passwd|passphrase|secret|clientsecret|apikey|apisecret|privatekey|secretkey|accesstoken|refreshtoken|idtoken|bearertoken|authtoken|sessiontoken|sessionkey|authorization|proxyauthorization|cookie|setcookie|credential|credentials|accountid|cfaccountid|zoneid|token|pat|cfaccessclientsecret|cfaccessclientid|cfaccesstoken|cfaccessjwtassertion|xshirokumaobservation|observationtoken)$/i;

const PLACEHOLDER_VALUE =
  /^(?:|null|undefined|none|n\/a|-+|x{3,}|\*+|\[redacted\]|<redacted>|<[^>]+>|redacted|placeholder|example|synthetic|test)$/i;

const RAW_SECRET_PATTERNS = [
  ["private_key_block", /-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----/],
  ["bearer_credential", /\bBearer\s+[^\s"'<>]{1,}/i],
  ["observation_session_token", /(?<![A-Za-z0-9_-])lho\.\d{13}\.[A-Za-z0-9_-]{43}(?![A-Za-z0-9_-])/],
  ["access_header_name", /\b(?:CF-Access-Client-Secret|CF-Access-Client-Id|CF-Access-Jwt-Assertion|CF-Access-Token)\b/i],
  ["github_token", /\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})\b/],
  ["gitlab_token", /\bglpat-[A-Za-z0-9_-]{16,}\b/],
  ["api_secret_key", /\bsk-[A-Za-z0-9_-]{16,}\b/],
  ["aws_access_key", /\bAKIA[0-9A-Z]{16}\b/],
  ["slack_token", /\bxox[abprs]-[A-Za-z0-9-]{10,}\b/],
  ["jwt", /\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b/],
  ["url_credentials", /\bhttps?:\/\/[^\s"'<>@/:]+:[^\s"'<>@/]+@/i],
  [
    "credential_assignment",
    /\b(?:password|passwd|api[_-]?key|secret|access[_-]?token|refresh[_-]?token)\s*[:=]\s*["']?[A-Za-z0-9._~+/=%_-]{8,}/i,
  ],
];

const SYNTHETIC_MARKER = /\b(?:synthetic|rehearsal|fixture|mock|dummy|fake|local[- ]only|not\s+(?:an?\s+)?(?:actual\s+)?measurement)\b/i;

function failure(check, code, message, details) {
  return {
    check,
    code,
    message,
    ...(details === undefined ? {} : { details }),
  };
}

function placeholder(value) {
  return typeof value === "string" && PLACEHOLDER_VALUE.test(value.trim());
}

function isSensitiveKey(key) {
  const raw = String(key);
  if (SENSITIVE_KEY.test(raw)) return true;
  const normalized = raw.toLowerCase().replace(/[^a-z0-9]/g, "");
  return SENSITIVE_KEY_NORMALIZED.test(normalized);
}

function numeric(value) {
  if (typeof value === "number" && Number.isFinite(value)) return value;
  if (typeof value === "string" && value.trim() !== "" && Number.isFinite(Number(value))) return Number(value);
  return null;
}

function toMs(value) {
  if (typeof value === "number" && Number.isFinite(value)) {
    const abs = Math.abs(value);
    if (abs >= 1e17) return Math.round(value / 1e6);
    if (abs >= 1e14) return Math.round(value / 1e3);
    if (abs >= 1e11) return Math.round(value);
    if (abs >= 1e8) return Math.round(value * 1000);
    return Math.round(value);
  }
  if (typeof value === "string" && value.trim() !== "") {
    const text = value.trim();
    if (/^-?\d+(\.\d+)?$/.test(text)) return toMs(Number(text));
    const parsed = Date.parse(text);
    if (Number.isFinite(parsed)) return parsed;
  }
  return null;
}

function jstHour(ms) {
  return (new Date(ms).getUTCHours() + 9) % 24;
}

function jstDate(ms) {
  return new Date(ms + 9 * 60 * 60_000).toISOString().slice(0, 10);
}

function validColo(value) {
  return typeof value === "string" && /^[A-Z]{3}$/.test(value) && value !== "UNK";
}

// ---------------------------------------------------------------------------
// Unified secret scanner for files and in-memory bundles.
// Findings are internal only; reports expose a fixed reason and count.

function addFinding(findings, file, path, pattern) {
  const key = `${file}|${path ?? ""}|${pattern}`;
  if (findings.some((item) => item.key === key)) return;
  findings.push({ key, file, path, pattern });
}

function scanTextPatterns(text, file, path, findings) {
  for (const [pattern, regex] of RAW_SECRET_PATTERNS) {
    if (regex.test(text)) addFinding(findings, file, path, pattern);
  }
}

function scanEvidenceValue(value, file, path, findings, seen = new Set(), sensitiveContext = false) {
  if (value === null || value === undefined) return;
  if (typeof value === "string") {
    if (sensitiveContext && !placeholder(value)) addFinding(findings, file, path, "sensitive_key");
    scanTextPatterns(value, file, path, findings);
    return;
  }
  if (typeof value === "number") {
    if (sensitiveContext) addFinding(findings, file, path, "sensitive_key");
    return;
  }
  if (typeof value !== "object") return;
  if (seen.has(value)) return;
  seen.add(value);
  if (Array.isArray(value)) {
    value.forEach((item, index) =>
      scanEvidenceValue(item, file, `${path}[${index}]`, findings, seen, sensitiveContext),
    );
    return;
  }
  for (const [key, item] of Object.entries(value)) {
    const childPath = path ? `${path}.${key}` : key;
    scanTextPatterns(String(key), file, childPath, findings);
    const childSensitive = sensitiveContext || isSensitiveKey(key);
    scanEvidenceValue(item, file, childPath, findings, seen, childSensitive);
  }
}

function parseJson(text) {
  try {
    return { ok: true, value: JSON.parse(text) };
  } catch {
    return { ok: false, value: undefined };
  }
}

function scanEvidenceFile(file, displayName, findings) {
  const text = readFileSync(file, "utf8");
  const ext = extname(file).toLowerCase();
  if (ext === ".jsonl") {
    // tail.jsonl can contain pretty-printed records. Delimit at a newline
    // outside a structured value, then parse each record exactly once.
    let depth = 0;
    let quoted = false;
    let escaped = false;
    let start = 0;
    for (let i = 0; i <= text.length; i++) {
      const ch = text[i];
      if (i === text.length || (ch === "\n" && depth === 0)) {
        const record = text.slice(start, i).trim();
        if (record) {
          const parsed = parseJson(record);
          if (!parsed.ok) {
            addFinding(findings, displayName, `offset:${start}`, "invalid_jsonl");
            return;
          }
          scanEvidenceValue(parsed.value, displayName, `offset:${start}`, findings);
        }
        start = i + 1;
      } else if (quoted) {
        if (escaped) escaped = false;
        else if (ch === "\\") escaped = true;
        else if (ch === '"') quoted = false;
      } else if (ch === '"') quoted = true;
      else if (ch === "{" || ch === "[") depth++;
      else if (ch === "}" || ch === "]") depth--;
    }
    return;
  }
  const parsed = parseJson(text);
  if (parsed.ok) {
    scanEvidenceValue(parsed.value, displayName, "", findings);
    return;
  }
  scanTextPatterns(text, displayName, "", findings);
}

function scanInputDirectory(dir) {
  const findings = [];
  const symlinks = [];
  let filesScanned = 0;
  const walk = (current) => {
    for (const entry of readdirSync(current).sort()) {
      const full = join(current, entry);
      const stat = lstatSync(full);
      const rel = relative(dir, full);
      if (stat.isSymbolicLink()) {
        symlinks.push(rel);
        continue;
      }
      if (stat.isDirectory()) {
        walk(full);
        continue;
      }
      if (stat.isFile()) {
        filesScanned++;
        scanEvidenceFile(full, rel, findings);
      }
    }
  };
  walk(dir);
  return { findings, symlinks, filesScanned };
}

// ---------------------------------------------------------------------------
// Capture completeness and provenance

function missingCaptures(bundle) {
  const missing = [];
  const needObject = (value, path) => {
    if (!isObject(value)) {
      missing.push(path);
      return false;
    }
    return true;
  };
  const needNonEmptyArray = (value, path) => {
    if (!Array.isArray(value) || value.length === 0) {
      missing.push(path);
      return false;
    }
    return true;
  };
  const needNonEmptyObject = (value, path) => {
    if (!isObject(value) || Object.keys(value).length === 0) {
      missing.push(path);
      return false;
    }
    return true;
  };

  if (!isObject(bundle)) return ["bundle"];
  if (!nonEmpty(bundle.provenance)) missing.push("provenance");
  if (!isObject(bundle.window) || !nonEmpty(bundle.window.start) || !nonEmpty(bundle.window.end)) {
    missing.push("window");
  }
  if (!nonEmpty(bundle.captured_at)) missing.push("captured_at");
  if (!isObject(bundle.environment)) missing.push("environment");

  if (needObject(bundle.automation, "automation")) {
    needNonEmptyArray(bundle.automation.cron, "automation.cron");
    needNonEmptyArray(bundle.automation.workflows, "automation.workflows");
    if (needObject(bundle.automation.tasks, "automation.tasks")) {
      needNonEmptyArray(bundle.automation.tasks.definitions, "automation.tasks.definitions");
      needNonEmptyArray(bundle.automation.tasks.history, "automation.tasks.history");
      needNonEmptyArray(bundle.automation.tasks.streams, "automation.tasks.streams");
    }
    needNonEmptyArray(bundle.automation.retries, "automation.retries");
    needNonEmptyArray(bundle.automation.stop_recovery, "automation.stop_recovery");
  }

  if (needObject(bundle.ingestion, "ingestion")) {
    needNonEmptyArray(bundle.ingestion.deliveries, "ingestion.deliveries");
    needNonEmptyArray(bundle.ingestion.r2_objects, "ingestion.r2_objects");
    needNonEmptyArray(bundle.ingestion.pipe_runs, "ingestion.pipe_runs");
    needNonEmptyArray(bundle.ingestion.load_history, "ingestion.load_history");
    needNonEmptyArray(bundle.ingestion.outputs, "ingestion.outputs");
    needNonEmptyArray(bundle.ingestion.expected_outputs, "ingestion.expected_outputs");
    needNonEmptyObject(bundle.ingestion.scenarios, "ingestion.scenarios");
    needNonEmptyObject(bundle.ingestion.empty_idle, "ingestion.empty_idle");
  }

  if (needObject(bundle.cost, "cost")) {
    needNonEmptyArray(bundle.cost.limits, "cost.limits");
    needNonEmptyArray(bundle.cost.budget, "cost.budget");
    needNonEmptyArray(bundle.cost.stops, "cost.stops");
    needObject(bundle.cost.usage_reconciliation, "cost.usage_reconciliation");
    needObject(bundle.cost.billing, "cost.billing");
    needObject(bundle.cost.teardown, "cost.teardown");
  }

  if (needObject(bundle.management, "management")) {
    needObject(bundle.management.gc, "management.gc");
    needObject(bundle.management.clone, "management.clone");
    needObject(bundle.management.restore, "management.restore");
    needObject(bundle.management.audit_replay, "management.audit_replay");
  }

  if (needObject(bundle.p95, "p95")) {
    needNonEmptyArray(bundle.p95.probes, "p95.probes");
  }
  return missing;
}

function collectStrings(value, path, out) {
  if (typeof value === "string") {
    out.push({ path, value });
    return;
  }
  if (Array.isArray(value)) {
    value.forEach((item, index) => collectStrings(item, `${path}[${index}]`, out));
    return;
  }
  if (isObject(value)) {
    for (const [key, item] of Object.entries(value)) {
      collectStrings(item, path ? `${path}.${key}` : key, out);
    }
  }
}

function provenanceFailures(bundle, options, rawMeta, rawBundle) {
  const failures = [];
  const check = "preflight.provenance";
  const provenance = bundle?.provenance;
  if (provenance !== "measured" && provenance !== "synthetic") {
    failures.push(failure(check, "invalid_provenance", "provenance は measured または synthetic である必要があります"));
  }
  if (
    isObject(rawMeta) &&
    isObject(rawBundle) &&
    rawMeta.provenance !== undefined &&
    rawBundle.provenance !== undefined &&
    rawMeta.provenance !== rawBundle.provenance
  ) {
    failures.push(failure(check, "provenance_conflict", "meta.json と bundle.json の provenance が一致しません"));
  }
  if (options.expect !== undefined && options.expect !== provenance) {
    failures.push(
      failure(check, "provenance_mismatch", `期待した provenance=${options.expect} と実際の provenance が一致しません`, {
        expected: options.expect,
        actual: provenance === "measured" || provenance === "synthetic" ? provenance : null,
      }),
    );
  }
  if (options.requireProduction === true && provenance !== "measured") {
    failures.push(
      failure(check, "synthetic_not_production_evidence", "本番証跡が必要ですが、入力は synthetic です", {
        provenance: provenance ?? null,
      }),
    );
  }

  if (provenance === "measured") {
    const texts = [];
    collectStrings(bundle?.label, "label", texts);
    collectStrings(bundle?.notes, "notes", texts);
    collectStrings(bundle?.environment, "environment", texts);
    for (const probe of arr(bundle?.p95?.probes)) {
      collectStrings(probe?.label, "p95.probes.label", texts);
      collectStrings(probe?.notes, "p95.probes.notes", texts);
      if (isObject(probe) && probe.synthetic === true) {
        failures.push(
          failure(check, "measured_synthetic_confusion", "measured のプローブに合成区分が混入しています", {
            field: "p95.probes.synthetic",
          }),
        );
      }
    }
    for (const item of texts) {
      if (SYNTHETIC_MARKER.test(item.value)) {
        failures.push(
          failure(check, "measured_synthetic_confusion", "measured の証跡に合成・予行を示す記載が混入しています", {
            field: item.path,
          }),
        );
      }
    }
  }
  if (provenance === "synthetic" && isObject(bundle?.environment)) {
    const env = bundle.environment;
    if (env.platform === "cloudflare" || env.kind === "cloudflare-isolated" || env.account_class === "workers-paid-isolated") {
      failures.push(
        failure(
          check,
          "synthetic_measured_environment_conflict",
          "synthetic の証跡に measured 専用の環境区分が混入しています",
          { field: "environment" },
        ),
      );
    }
  }
  return failures;
}

// ---------------------------------------------------------------------------
// Fixed B-2 p95 conditions for measured evidence, independent of p95.criteria

function checkConditionPresence(bundle) {
  const seen = new Set();
  for (const probe of arr(bundle?.p95?.probes)) {
    if (!isObject(probe)) continue;
    const atMs = toMs(probe.at);
    if (atMs === null) continue;
    const hour = jstHour(atMs);
    const window = hour === 9 ? "morning" : hour === 23 ? "night" : null;
    const load = numeric(probe.load);
    if (window === null) continue;
    if (load === 0) seen.add(`${window}:alone`);
    else if (load === FIXED_P95.load) seen.add(`${window}:load`);
  }
  return EXPECTED_P95_CONDITIONS.filter((key) => !seen.has(key));
}

function evaluateMeasuredFixedP95(bundle) {
  const failures = [];
  const check = "preflight.measured_p95";
  const probes = arr(bundle?.p95?.probes);
  const windowStart = toMs(bundle?.window?.start);
  const windowEnd = toMs(bundle?.window?.end);
  const seen = new Set();
  const origins = new Set();

  for (const probe of probes) {
    if (!isObject(probe)) {
      failures.push(failure(check, "invalid_p95_probe", "measured の認可プローブがオブジェクトではありません"));
      continue;
    }
    if (probe.provenance !== undefined && probe.provenance !== "measured") {
      failures.push(
        failure(check, "measured_probe_provenance_invalid", "measured の認可プローブの provenance が measured ではありません", {
          synthetic: probe.provenance === "synthetic",
        }),
      );
    }
    if (probe.schema !== undefined && probe.schema !== "observation-probe/v1") {
      failures.push(
        failure(check, "measured_probe_schema_invalid", "measured の認可プローブ形式が observation-probe/v1 ではありません"),
      );
    }
    const startedMs = toMs(probe.started_at);
    const atMs = toMs(probe.at);
    let startedJst = null;
    let atJst = null;
    if (startedMs === null) {
      failures.push(failure(check, "missing_probe_started_at", "measured の認可プローブに started_at がありません"));
    } else {
      const inWindow = windowStart !== null && windowEnd !== null && startedMs >= windowStart && startedMs < windowEnd;
      if (!inWindow) {
        failures.push(failure(check, "measured_probe_started_outside_window", "measured の認可プローブの started_at が観測窓の外にあります"));
      }
      const hour = jstHour(startedMs);
      startedJst = { hour, date: jstDate(startedMs) };
      if (hour !== 9 && hour !== 23) {
        failures.push(failure(check, "probe_started_outside_jst_window", "measured の認可プローブの started_at が朝9時台・夜23時台（JST）ではありません", { jst_hour: hour }));
      }
    }
    if (atMs === null) {
      failures.push(failure(check, "missing_probe_time", "measured の認可プローブに at がありません"));
    } else {
      const inWindow = windowStart !== null && windowEnd !== null && atMs >= windowStart && atMs < windowEnd;
      if (!inWindow) {
        failures.push(failure(check, "measured_probe_outside_window", "measured の認可プローブの at が観測窓の外にあります"));
      }
      const hour = jstHour(atMs);
      atJst = { hour, date: jstDate(atMs) };
      if (hour !== 9 && hour !== 23) {
        failures.push(failure(check, "probe_outside_jst_window", "measured の認可プローブの at が朝9時台・夜23時台（JST）ではありません", { jst_hour: hour }));
      }
    }
    if (startedMs !== null && atMs !== null) {
      if (startedMs > atMs) {
        failures.push(failure(check, "invalid_probe_time_order", "measured の認可プローブの started_at が at より後です"));
      }
      if (
        startedJst !== null &&
        atJst !== null &&
        (startedJst.hour !== atJst.hour || startedJst.date !== atJst.date)
      ) {
        failures.push(
          failure(check, "probe_time_window_mismatch", "measured の認可プローブの started_at と at が同じJSTの朝夜時間帯・同じ日ではありません"),
        );
      }
    }

    const load = numeric(probe.load);
    let role = null;
    if (load === 0) role = "alone";
    else if (load === FIXED_P95.load) role = "load";
    else {
      failures.push(
        failure(check, "load_concurrency_mismatch", `measured の負荷は固定の 0 または ${FIXED_P95.load} である必要があります`, {
          expected_loads: [0, FIXED_P95.load],
          load,
        }),
      );
    }

    if (probe.formal !== true) {
      failures.push(
        failure(check, "measured_probe_not_formal", "measured の認可プローブは formal: true である必要があります", {
          formal: typeof probe.formal === "boolean" ? probe.formal : null,
        }),
      );
    }
    if (nonEmpty(probe.qualification) && probe.qualification !== "formal") {
      failures.push(failure(check, "measured_probe_not_formal", "measured の認可プローブが formal 資格ではありません"));
    }

    const base = probe.base;
    if (typeof base !== "string" || base.trim() === "") {
      failures.push(failure(check, "missing_probe_base", "measured の認可プローブに base がありません"));
    } else {
      let url = null;
      try {
        url = new URL(base);
      } catch {
        failures.push(failure(check, "invalid_probe_base", "measured の認可プローブの base が URL ではありません"));
      }
      if (url !== null) {
        origins.add(url.origin);
        const host = url.hostname.toLowerCase();
        const local = ["localhost", "127.0.0.1", "::1", "[::1]"].includes(host);
        const reserved =
          host.endsWith(".invalid") || host.endsWith(".test") || host.endsWith(".localhost") || host.endsWith(".local");
        if (!base.startsWith("https://") || local || reserved) {
          failures.push(
            failure(check, "measured_p95_base_not_production", "measured の認可プローブはローカル・予約ドメインでない HTTPS の接続先です", {
              local,
              reserved,
            }),
          );
        }
      }
    }

    const selected = arr(probe.results).find((item) => Number(item?.path) === FIXED_P95.path);
    if (!selected) {
      failures.push(failure(check, "missing_path2_result", `measured の認可プローブに経路 ${FIXED_P95.path} の結果がありません`));
    } else {
      const topPairs = numeric(probe.pairs);
      const resultPairs = numeric(selected.pairs);
      if (topPairs !== null && resultPairs !== null && topPairs !== resultPairs) {
        failures.push(failure(check, "measured_pairs_mismatch", "measured の認可プローブの対数が一致しません"));
      }
      const pairs = resultPairs ?? topPairs;
      if (pairs === null || pairs < FIXED_P95.pairs) {
        failures.push(
          failure(check, "p95_pairs_insufficient", `measured の認可プローブの対数が固定基準 ${FIXED_P95.pairs} 未満です`, {
            required_pairs: FIXED_P95.pairs,
            pairs,
          }),
        );
      }

      const topWarmup = numeric(probe.warmup);
      const resultWarmup = numeric(selected.warmup);
      if (topWarmup !== null && resultWarmup !== null && topWarmup !== resultWarmup) {
        failures.push(failure(check, "measured_warmup_mismatch", "measured の認可プローブの暖機対数が一致しません"));
      }
      const warmup = topWarmup ?? resultWarmup;
      if (warmup === null || warmup < FIXED_P95.warmup) {
        failures.push(
          failure(check, "measured_warmup_insufficient", `measured の認可プローブの暖機対数が固定基準 ${FIXED_P95.warmup} 未満または欠落しています`, {
            required_warmup: FIXED_P95.warmup,
            warmup,
          }),
        );
      }

      const p95 = numeric(selected?.server?.added_ms?.p95);
      if (p95 === null) {
        failures.push(failure(check, "missing_server_p95", "measured の認可プローブにサーバー側 p95 がありません"));
      } else if (role === "alone" && p95 > FIXED_P95.alone_p95_ms + 1e-9) {
        failures.push(
          failure(check, "p95_alone_exceeded", `measured の単独 p95 が固定基準 ${FIXED_P95.alone_p95_ms} ms を超えています`, {
            p95,
            limit_ms: FIXED_P95.alone_p95_ms,
          }),
        );
      } else if (role === "load" && p95 > FIXED_P95.load_p95_ms + 1e-9) {
        failures.push(
          failure(check, "p95_load_exceeded", `measured の並行8本 p95 が固定基準 ${FIXED_P95.load_p95_ms} ms を超えています`, {
            p95,
            limit_ms: FIXED_P95.load_p95_ms,
          }),
        );
      }
      if (role === "load") {
        const errors = numeric(probe.load_stats?.errors);
        if (errors === null || errors !== 0) {
          failures.push(failure(check, "load_errors_nonzero", "measured の並行負荷でエラーが発生しています", { errors }));
        }
        const requests = numeric(probe.load_stats?.requests);
        if (requests === null || requests <= 0) {
          failures.push(failure(check, "load_requests_missing", "measured の並行負荷の要求数がありません"));
        }
      }
    }

    const placement = probe.placement;
    if (!nonEmpty(placement?.account?.colo) || !nonEmpty(placement?.gate?.colo)) {
      failures.push(failure(check, "missing_placement_colo", "measured の認可プローブに実際の配置 colo がありません"));
    }
    const coloFields = {
      account: placement?.account?.colo,
      gate: placement?.gate?.colo,
      edge: placement?.edge?.colo,
      request: placement?.request_colo,
    };
    for (const [field, value] of Object.entries(coloFields)) {
      if (value !== undefined && value !== null && !validColo(value)) {
        failures.push(
          failure(check, "invalid_placement_colo", `measured の配置 colo（${field}）が実際の形式ではありません`, {
            field,
          }),
        );
      }
    }

    if (role !== null && atMs !== null) {
      const hour = jstHour(atMs);
      const window = hour === 9 ? "morning" : hour === 23 ? "night" : null;
      if (window !== null) seen.add(`${window}:${role}`);
    }
  }

  if (origins.size > 1) {
    failures.push(
      failure(check, "measured_probe_origin_mismatch", "measured の4条件プローブが同一 origin ではありません", {
        origins: origins.size,
      }),
    );
  }
  for (const key of EXPECTED_P95_CONDITIONS) {
    if (!seen.has(key)) {
      failures.push(
        failure(check, "missing_p95_condition", `measured の固定4条件のうち ${key} がありません`, { condition: key }),
      );
    }
  }
  return failures;
}

// ---------------------------------------------------------------------------
// Report assembly

function buildPreflightReport({
  report,
  bundle,
  structuralFailures,
  failures,
  extraChecks,
  secretFindings,
  filesScanned,
}) {
  const secretDetected = secretFindings.length > 0;
  const secretFailures = secretDetected
    ? [
        failure("preflight.secrets", "secret_contamination", "秘密情報の混入を検出しました", {
          reason: "secret_contamination",
          count: secretFindings.length,
        }),
      ]
    : [];
  const preflightFailures = [...arr(structuralFailures), ...arr(failures), ...secretFailures];
  const allFailures = [...(secretDetected ? [] : arr(report?.failures)), ...preflightFailures];
  let verdict;
  if (allFailures.length > 0) verdict = "FAIL";
  else if (bundle?.provenance === "synthetic" || report?.evidence === "synthetic") verdict = "REHEARSAL_PASS";
  else verdict = report?.verdict ?? "FAIL";
  const productionEligible =
    verdict === "PASS" && report?.evidence === "measured" && report?.production_eligible === true;
  const normalizedExtraChecks = arr(extraChecks);
  const secretCheckPresent = normalizedExtraChecks.some((check) => check.id === "preflight.secrets");
  const secretCheck =
    secretDetected && !secretCheckPresent
      ? [
          {
            id: "preflight.secrets",
            title: "秘密情報の混入",
            status: "FAIL",
            metrics: { count: secretFindings.length, reason: "secret_contamination" },
            failures: secretFailures,
          },
        ]
      : [];
  const checks = [
    ...(structuralFailures.length > 0
      ? [
          {
            id: "preflight.input",
            title: "入力の安全性",
            status: "FAIL",
            metrics: { failures: structuralFailures.length },
            failures: structuralFailures,
          },
        ]
      : []),
    ...normalizedExtraChecks,
    ...secretCheck,
    ...(secretDetected ? [] : arr(report?.checks)),
  ];
  const secretScan = secretDetected
    ? { status: "FAIL", reason: "secret_contamination", count: secretFindings.length }
    : { status: "PASS", reason: null, count: 0 };
  const summaryBase = isObject(report?.summary) ? report.summary : {};
  const safeEvidence =
    report?.evidence === "measured" || report?.evidence === "synthetic"
      ? report.evidence
      : bundle?.provenance === "measured" || bundle?.provenance === "synthetic"
        ? bundle.provenance
        : null;
  return {
    schema: PREFLIGHT_SCHEMA,
    evidence: safeEvidence,
    label: secretDetected ? null : report?.label ?? bundle?.label ?? null,
    window: secretDetected ? null : report?.window ?? (isObject(bundle?.window) ? bundle.window : null),
    verdict,
    production_eligible: productionEligible,
    billing: secretDetected ? null : report?.billing ?? null,
    summary: {
      ...summaryBase,
      preflight_failures: preflightFailures.length,
      total_failures: allFailures.length,
      files_scanned: filesScanned,
      secret_findings: secretFindings.length,
    },
    secret_scan: secretScan,
    checks,
    failures: allFailures,
    observation_report: secretDetected ? null : report,
  };
}

function assemblePreflight({
  bundle,
  report,
  structuralFailures = [],
  options = {},
  rawMeta,
  rawBundle,
  secretFindings = [],
  filesScanned = 0,
}) {
  const completenessFailures =
    bundle === null
      ? []
      : missingCaptures(bundle).map((path) =>
          failure("preflight.completeness", `missing_capture:${path}`, `必須キャプチャ ${path} がありません`, {
            capture: path,
          }),
        );
  const missingConditions = bundle === null ? [] : checkConditionPresence(bundle);
  const p95ConditionFailures = missingConditions.map((key) =>
    failure("preflight.p95_conditions", "incomplete_p95_conditions", `朝夜4条件のうち ${key} が不足しています`, {
      missing: missingConditions,
    }),
  );
  const measuredFailures =
    bundle?.provenance === "measured" ? evaluateMeasuredFixedP95(bundle) : [];
  const provenance = bundle === null ? [] : provenanceFailures(bundle, options, rawMeta, rawBundle);
  const secretFailures = secretFindings.length;
  const extraChecks = [
    {
      id: "preflight.completeness",
      title: "必須キャプチャ資料の完全性",
      status: completenessFailures.length === 0 ? "PASS" : "FAIL",
      metrics: { missing: completenessFailures.length },
      ...(completenessFailures.length > 0 ? { failures: completenessFailures } : {}),
    },
    {
      id: "preflight.p95_conditions",
      title: "朝夜 p95 の4条件",
      status: p95ConditionFailures.length === 0 ? "PASS" : "FAIL",
      metrics: { required: EXPECTED_P95_CONDITIONS.length, missing: missingConditions.length },
      ...(p95ConditionFailures.length > 0 ? { failures: p95ConditionFailures } : {}),
    },
    ...(bundle?.provenance === "measured"
      ? [
          {
            id: "preflight.measured_p95",
            title: "実測 B-2 固定 p95 条件",
            status: measuredFailures.length === 0 ? "PASS" : "FAIL",
            metrics: {
              criteria: { ...FIXED_P95 },
              failures: measuredFailures.length,
            },
            ...(measuredFailures.length > 0 ? { failures: measuredFailures } : {}),
          },
        ]
      : []),
    {
      id: "preflight.provenance",
      title: "合成・実測の区分と矛盾",
      status: provenance.length === 0 ? "PASS" : "FAIL",
      metrics: {
        provenance:
          bundle?.provenance === "measured" || bundle?.provenance === "synthetic" ? bundle.provenance : null,
      },
      ...(provenance.length > 0 ? { failures: provenance } : {}),
    },
    {
      id: "preflight.secrets",
      title: "秘密情報の混入",
      status: secretFailures === 0 ? "PASS" : "FAIL",
      metrics: {
        count: secretFindings.length,
        ...(secretFailures > 0 ? { reason: "secret_contamination" } : {}),
      },
    },
  ];
  return buildPreflightReport({
    report,
    bundle,
    structuralFailures,
    failures: [
      ...completenessFailures,
      ...p95ConditionFailures,
      ...measuredFailures,
      ...provenance,
    ],
    extraChecks,
    secretFindings,
    filesScanned,
  });
}

function inputFailureReport(failures, secretFindings = [], filesScanned = 0) {
  return buildPreflightReport({
    report: null,
    bundle: null,
    structuralFailures: failures,
    failures: [],
    extraChecks: [],
    secretFindings,
    filesScanned,
  });
}

function earlySecretReport(findings, filesScanned) {
  return buildPreflightReport({
    report: null,
    bundle: null,
    structuralFailures: [],
    failures: [],
    extraChecks: [],
    secretFindings: findings,
    filesScanned,
  });
}

export function preflightData(bundle, options = {}) {
  const secretFindings = [];
  scanEvidenceValue(bundle, "(bundle)", "", secretFindings);
  if (secretFindings.length > 0) {
    return earlySecretReport(secretFindings, 1);
  }
  const report = evaluateBundle(bundle);
  return assemblePreflight({
    bundle,
    report,
    options,
    secretFindings: [],
    filesScanned: 1,
  });
}

export function preflightPath(inputPath, options = {}) {
  const resolved = resolve(inputPath);
  let inputStat;
  try {
    inputStat = lstatSync(resolved);
  } catch {
    throw Error(`input does not exist: ${inputPath}`);
  }
  if (inputStat.isSymbolicLink()) {
    return inputFailureReport([
      failure("preflight.input", "input_symlink_rejected", "入力にシンボリックリンクがあるため処理を中止しました", {
        reason: "input_symlink_rejected",
        count: 1,
      }),
    ]);
  }
  if (inputStat.isFile()) {
    const findings = [];
    scanEvidenceFile(resolved, basename(resolved), findings);
    if (findings.length > 0) {
      return earlySecretReport(findings, 1);
    }
    const text = readFileSync(resolved, "utf8");
    let bundle;
    try {
      bundle = JSON.parse(text);
    } catch {
      throw Error("input file is not valid JSON");
    }
    if (!isObject(bundle) || bundle.schema !== OBSERVE_SCHEMA) {
      return buildPreflightReport({
        report: null,
        bundle: isObject(bundle) ? bundle : null,
        structuralFailures: [
          failure("preflight.input", "invalid_schema", `schema は ${OBSERVE_SCHEMA} である必要があります`),
        ],
        failures: [],
        extraChecks: [],
        secretFindings: [],
        filesScanned: 1,
      });
    }
    const report = evaluateBundle(bundle);
    return assemblePreflight({
      bundle,
      report,
      options,
      secretFindings: [],
      filesScanned: 1,
    });
  }
  if (!inputStat.isDirectory()) {
    throw Error(`input is not a regular file or directory: ${inputPath}`);
  }

  const scan = scanInputDirectory(resolved);
  if (scan.symlinks.length > 0 || scan.findings.length > 0) {
    const structuralFailures =
      scan.symlinks.length > 0
        ? [
            failure("preflight.input", "input_symlink_rejected", "入力にシンボリックリンクがあるため処理を中止しました", {
              reason: "input_symlink_rejected",
              count: scan.symlinks.length,
            }),
          ]
        : [];
    return buildPreflightReport({
      report: null,
      bundle: null,
      structuralFailures,
      failures: [],
      extraChecks: [],
      secretFindings: scan.findings,
      filesScanned: scan.filesScanned,
    });
  }

  const structuralFailures = [];
  const metaFile = join(resolved, "meta.json");
  let rawMeta = null;
  let rawBundle = null;
  if (!existsSync(metaFile)) {
    structuralFailures.push(
      failure("preflight.completeness", "missing_capture:meta.json", "入力ディレクトリに meta.json がありません", {
        capture: "meta.json",
      }),
    );
  } else {
    const parsed = parseJson(readFileSync(metaFile, "utf8"));
    if (!parsed.ok) throw Error("meta.json must contain valid JSON");
    if (!isObject(parsed.value)) throw Error("meta.json must contain an object");
    rawMeta = parsed.value;
  }
  for (const baseName of ["bundle.json", "observation.json"]) {
    const candidate = join(resolved, baseName);
    if (!existsSync(candidate)) continue;
    const parsed = parseJson(readFileSync(candidate, "utf8"));
    if (parsed.ok) {
      rawBundle = isObject(parsed.value) && isObject(parsed.value.bundle) ? parsed.value.bundle : parsed.value;
    }
    break;
  }

  let bundle = null;
  let report = null;
  const collectFailures = [];
  try {
    const collected = collectBundle(resolved);
    bundle = collected.bundle;
    if (bundle.schema !== OBSERVE_SCHEMA) {
      collectFailures.push(failure("preflight.input", "invalid_schema", `schema は ${OBSERVE_SCHEMA} である必要があります`));
    } else {
      report = evaluateBundle(bundle);
    }
  } catch (error) {
    const message = String(error?.message ?? error);
    const code = /provenance conflict/i.test(message)
      ? "provenance_conflict"
      : /provenance is required/i.test(message)
        ? "missing_provenance"
        : "collect_failed";
    const safeMessage =
      code === "provenance_conflict"
        ? "provenance conflict"
        : code === "missing_provenance"
          ? "provenance is required"
          : "capture collection failed";
    collectFailures.push(failure("preflight.input", code, safeMessage));
  }

  return assemblePreflight({
    bundle,
    report,
    structuralFailures: [...structuralFailures, ...collectFailures],
    options,
    rawMeta,
    rawBundle,
    secretFindings: [],
    filesScanned: scan.filesScanned,
  });
}
