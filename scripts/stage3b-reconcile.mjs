#!/usr/bin/env node
// 3B-05 の運用照合 CLI。停止後にローカルへ保存した Account（SHOW LIMITS SQL 結果）・
// Budget（GET /v1/budget 応答）・Container（計測/請求の実測）の3ファイルを、同じ観測窓・
// 同じ管理分の条件で照合する。ローカルファイルの読み書きだけを行い、外部へアクセスしない。
//
// 出力は scripts/stage3b-observe.mjs の cost.usage_reconciliation と同じ必須項目
// （account_running_seconds / budget_lease_seconds / container_billed_seconds /
// management_seconds / tolerance_seconds / included_management）を先頭に持ち、
// usage-reconciliation.json としてそのまま置ける形にする。上限（limits）と請求見込み
// （billing_estimate）は別の項目に分け、混ぜない。
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { reconcileUsageSeconds } from "../apps/edge/src/warehouse/reconcile.ts";

export const INPUT_SCHEMA = "stage3b-reconcile-input/v1";
export const OUTPUT_SCHEMA = "stage3b-reconcile/v1";

const isObject = (value) => value !== null && typeof value === "object" && !Array.isArray(value);
const nonEmpty = (value) => typeof value === "string" && value.trim() !== "";

function toMs(value) {
  if (typeof value === "number" && Number.isFinite(value)) return value;
  if (typeof value === "string" && value.trim() !== "") {
    const parsed = Date.parse(value.trim());
    if (Number.isFinite(parsed)) return parsed;
  }
  return null;
}

function numericStrict(value) {
  if (value === undefined || value === null) return { ok: false, reason: "missing" };
  let n;
  if (typeof value === "number") {
    n = value;
  } else if (typeof value === "string" && /^-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?$/.test(value.trim())) {
    n = Number(value.trim());
  } else {
    return { ok: false, reason: "invalid_type" };
  }
  if (!Number.isFinite(n)) return { ok: false, reason: "not_finite" };
  if (n < 0) return { ok: false, reason: "negative" };
  return { ok: true, value: n };
}

function addError(errors, code, field, message, details) {
  errors.push({
    code,
    field,
    message,
    ...(details === undefined ? {} : { details }),
  });
}

function readJsonFile(path, party, errors, allowedSchemas = [INPUT_SCHEMA]) {
  if (!nonEmpty(path)) {
    addError(errors, "missing_input", party, `${party} のファイル指定がありません`);
    return null;
  }
  let text;
  try {
    text = readFileSync(resolve(path), "utf8");
  } catch (error) {
    addError(errors, "unreadable_input", party, `${party} のファイルを読めません: ${String(error.message ?? error)}`);
    return null;
  }
  let parsed;
  try {
    parsed = JSON.parse(text);
  } catch (error) {
    addError(errors, "invalid_json", party, `${party} の JSON が不正です: ${String(error.message ?? error)}`);
    return null;
  }
  if (!isObject(parsed)) {
    addError(errors, "invalid_json", party, `${party} の JSON はオブジェクトである必要があります`);
    return null;
  }
  if (parsed.schema !== undefined && !allowedSchemas.includes(parsed.schema)) {
    addError(errors, "unsupported_schema", party, `${party} の schema が対応外です`, { schema: parsed.schema });
  }
  if (party !== "meta" && parsed.party !== undefined && parsed.party !== party) {
    addError(errors, "party_mismatch", party, `${party} のファイルに別の party が指定されています`);
  }
  return parsed;
}

function parseWindowValue(value, field, errors) {
  if (value === undefined || value === null) {
    addError(errors, "missing_window", field, `${field} がありません`);
    return null;
  }
  if (!isObject(value)) {
    addError(errors, "invalid_window", field, `${field} は {start, end} である必要があります`);
    return null;
  }
  const start = toMs(value.start);
  const end = toMs(value.end);
  if (start === null || end === null) {
    addError(errors, "invalid_window", field, `${field} の start/end を時刻として解釈できません`);
    return null;
  }
  if (end <= start) {
    addError(errors, "invalid_window", field, `${field} は start < end である必要があります`);
    return null;
  }
  return { start, end };
}

function fileWindow(file, party, errors) {
  const value = file.window ?? file.observation_window ?? (isObject(file.meta) ? file.meta.window : undefined);
  if (value === undefined) return null;
  return parseWindowValue(value, `${party}.window`, errors);
}

function fileCapturedAt(file, party, errors) {
  const value = file.captured_at ?? file.capturedAt ?? (isObject(file.meta) ? file.meta.captured_at : undefined);
  if (value === undefined) return null;
  const ms = toMs(value);
  if (ms === null) {
    addError(errors, "invalid_captured_at", `${party}.captured_at`, `${party}.captured_at を時刻として解釈できません`);
    return null;
  }
  return ms;
}

function parseMeta(options, errors) {
  let window = null;
  let capturedAt = null;
  if (options.meta !== undefined) {
    const meta = readJsonFile(options.meta, "meta", errors, [INPUT_SCHEMA, "stage3b-observe/v1"]);
    if (meta !== null) {
      const raw = meta.window ?? meta.observation_window;
      if (raw !== undefined) window = parseWindowValue(raw, "meta.window", errors);
      if (meta.captured_at !== undefined) {
        capturedAt = toMs(meta.captured_at);
        if (capturedAt === null) addError(errors, "invalid_captured_at", "meta.captured_at", "meta.captured_at を時刻として解釈できません");
      }
    }
  }
  const hasStart = options.windowStart !== undefined;
  const hasEnd = options.windowEnd !== undefined;
  if (hasStart || hasEnd) {
    if (!hasStart || !hasEnd) {
      addError(errors, "invalid_window", "options.window", "--window-start と --window-end は両方指定します");
    } else {
      const flagWindow = parseWindowValue({ start: options.windowStart, end: options.windowEnd }, "options.window", errors);
      if (flagWindow !== null) {
        if (window !== null && (window.start !== flagWindow.start || window.end !== flagWindow.end)) {
          addError(errors, "window_mismatch", "options.window", "meta.window と --window-start/--window-end が一致しません");
        }
        if (window === null) window = flagWindow;
      }
    }
  }
  if (options.capturedAt !== undefined) {
    const ms = toMs(options.capturedAt);
    if (ms === null) addError(errors, "invalid_captured_at", "options.captured_at", "--captured-at を時刻として解釈できません");
    else capturedAt = ms;
  }
  return { window, capturedAt };
}

function sameWindow(a, b) {
  return a !== null && b !== null && a.start === b.start && a.end === b.end;
}

function pickNumberFrom(sources, keys, label, errors, required = true) {
  const present = [];
  for (const source of sources) {
    if (!isObject(source)) continue;
    for (const key of keys) {
      if (source[key] === undefined || source[key] === null) continue;
      present.push({ key, parsed: numericStrict(source[key]) });
    }
  }
  if (present.length === 0) {
    if (required) addError(errors, `missing_${label}`, label, `${label} がありません`);
    return null;
  }
  let value = null;
  let ok = true;
  for (const item of present) {
    if (!item.parsed.ok) {
      ok = false;
      addError(errors, `${item.parsed.reason}_${label}`, label, `${item.key} が不正です（${item.parsed.reason}）`);
    } else if (value === null) {
      value = item.parsed.value;
    } else if (Math.abs(value - item.parsed.value) > 1e-9) {
      ok = false;
      addError(errors, `conflicting_${label}`, label, `${label} の値が複数箇所で一致しません`);
    }
  }
  return ok ? value : null;
}

function pickStringFrom(sources, keys, label, errors, required = true) {
  const values = [];
  for (const source of sources) {
    if (!isObject(source)) continue;
    for (const key of keys) {
      const value = source[key];
      if (value === undefined || value === null) continue;
      if (!nonEmpty(value)) {
        addError(errors, `invalid_${label}`, label, `${key} は空でない文字列である必要があります`);
        return null;
      }
      values.push(value.trim());
    }
  }
  if (values.length === 0) {
    if (required) addError(errors, `missing_${label}`, label, `${label} がありません`);
    return null;
  }
  const unique = [...new Set(values)];
  if (unique.length > 1) {
    addError(errors, `conflicting_${label}`, label, `${label} の値が複数箇所で一致しません`);
    return null;
  }
  return unique[0];
}

function normalizeSql(sql) {
  return sql
    .trim()
    .replace(/;+\s*$/, "")
    .replace(/\s+/g, " ")
    .toUpperCase();
}

function extractShowLimits(source) {
  const result = { found: false, usedRaw: undefined, limitRaw: undefined };
  if (!isObject(source)) return result;
  const rows = Array.isArray(source.rows) ? source.rows : null;
  const columns = Array.isArray(source.columns)
    ? source.columns.map((column) => (isObject(column) ? column.name : column))
    : null;
  const norm = (value) => String(value ?? "").trim().toLowerCase();
  if (rows !== null) {
    const nameColumn = columns === null ? 0 : columns.findIndex((name) => norm(name) === "name");
    const usedColumn = columns === null ? 2 : columns.findIndex((name) => norm(name) === "used");
    const limitColumn = columns === null ? 1 : columns.findIndex((name) => norm(name) === "limit");
    for (const row of rows) {
      if (Array.isArray(row)) {
        const name = nameColumn >= 0 ? row[nameColumn] : row[0];
        if (norm(name) === "daily_run_time") {
          result.found = true;
          result.usedRaw = usedColumn >= 0 ? row[usedColumn] : row[2];
          result.limitRaw = limitColumn >= 0 ? row[limitColumn] : row[1];
          break;
        }
      } else if (isObject(row) && norm(row.name) === "daily_run_time") {
        result.found = true;
        result.usedRaw = row.used ?? row.USED;
        result.limitRaw = row.limit ?? row.LIMIT;
        break;
      }
    }
  }
  if (!result.found) {
    const daily = source.daily_run_time ?? source.DAILY_RUN_TIME;
    if (isObject(daily) && Object.hasOwn(daily, "used")) {
      result.found = true;
      result.usedRaw = daily.used ?? daily.USED;
      result.limitRaw = daily.limit ?? daily.LIMIT;
    } else if (typeof daily === "number" || typeof daily === "string") {
      result.found = true;
      result.usedRaw = daily;
    }
  }
  return result;
}

function readManagement(sources, derivedSeconds, derivedIncluded, label, totalSeconds, errors) {
  const explicit = pickNumberFrom(
    sources,
    ["management_seconds", "managementSeconds"],
    `${label}_management_seconds`,
    errors,
    false,
  );
  let seconds = explicit;
  if (derivedSeconds !== null) {
    if (seconds !== null && Math.abs(seconds - derivedSeconds) > 1e-9) {
      addError(errors, "conflicting_management_seconds", `${label}.management_seconds`, "明示値と byKind.management の値が一致しません");
    } else if (seconds === null) {
      seconds = derivedSeconds;
    }
  }
  if (seconds === null) {
    addError(errors, "missing_management_seconds", `${label}.management_seconds`, `管理分の秒数がありません`);
  }
  let included = null;
  for (const source of sources) {
    if (!isObject(source)) continue;
    const value = source.management_included ?? source.included_management;
    if (value === undefined || value === null) continue;
    if (typeof value !== "boolean") {
      addError(errors, "invalid_management_included", `${label}.management_included`, "真偽値である必要があります");
    } else if (included !== null && included !== value) {
      addError(errors, "conflicting_management_included", `${label}.management_included`, "管理分の包含フラグが一致しません");
    } else {
      included = value;
    }
  }
  if (included === null) included = derivedIncluded;
  if (included !== true) {
    addError(
      errors,
      included === false ? "management_not_included" : "missing_management_included",
      `${label}.management_included`,
      "管理分（GC・CLONE など）が運用秒数に含まれることを true で示す必要があります",
    );
  }
  if (seconds !== null && totalSeconds !== null && seconds > totalSeconds + 1e-6) {
    addError(errors, "management_exceeds_total", `${label}.management_seconds`, "管理分の秒数が全体の秒数を超えています");
  }
  return seconds;
}

function parseAccount(file, errors) {
  const sql = pickStringFrom([file, isObject(file.meta) ? file.meta : {}], ["sql", "query"], "sql", errors, true);
  let normalizedSql = null;
  if (sql !== null) {
    normalizedSql = normalizeSql(sql);
    if (normalizedSql !== "SHOW LIMITS") {
      addError(errors, "unsupported_sql", "account.sql", "Account の計測 SQL は SHOW LIMITS である必要があります");
      normalizedSql = null;
    }
  }
  const source = isObject(file.result) ? file.result : isObject(file.limits) ? file.limits : file;
  const show = extractShowLimits(source);
  let rawUsed = null;
  let rawLimit = null;
  if (show.found) {
    if (show.usedRaw === undefined || show.usedRaw === null) {
      addError(errors, "missing_account_daily_run_time", "account.daily_run_time", "SHOW LIMITS の daily_run_time.used がありません");
    } else {
      const parsed = numericStrict(show.usedRaw);
      if (!parsed.ok) addError(errors, "invalid_account_daily_run_time", "account.daily_run_time", `daily_run_time.used が不正です（${parsed.reason}）`);
      else rawUsed = parsed.value;
    }
    if (show.limitRaw !== undefined && show.limitRaw !== null) {
      const parsed = numericStrict(show.limitRaw);
      if (!parsed.ok) addError(errors, "invalid_account_daily_run_time_limit", "account.daily_run_time.limit", `daily_run_time.limit が不正です（${parsed.reason}）`);
      else rawLimit = parsed.value;
    }
  }
  const explicit = pickNumberFrom([file], ["account_running_seconds", "running_seconds", "seconds"], "account_seconds", errors, false);
  if (explicit === null && rawUsed === null) {
    addError(errors, "missing_account_seconds", "account.account_running_seconds", "Account の稼働秒数（SHOW LIMITS の daily_run_time.used または account_running_seconds）がありません");
  }
  if (explicit !== null && rawUsed !== null && Math.abs(explicit - rawUsed) > 1e-6) {
    addError(errors, "conflicting_account_seconds", "account.account_running_seconds", "明示秒数と SHOW LIMITS の daily_run_time.used が一致しません");
  }
  const seconds = explicit ?? rawUsed;
  const management = readManagement([file], null, false, "account", seconds, errors);
  return {
    sql: normalizedSql,
    seconds,
    dailyRunUsed: rawUsed,
    limitSeconds: rawLimit,
    management,
  };
}

function parseBudget(file, errors) {
  const raw = isObject(file.budget) ? file.budget : isObject(file.response) ? file.response : isObject(file.result) ? file.result : file;
  const rawUsedParsed = raw.usedSeconds !== undefined && raw.usedSeconds !== null
    ? numericStrict(raw.usedSeconds)
    : null;
  if (rawUsedParsed !== null && !rawUsedParsed.ok) {
    addError(errors, "invalid_budget_used_seconds", "budget.usedSeconds", `usedSeconds が不正です（${rawUsedParsed.reason}）`);
  }
  const rawUsed = rawUsedParsed?.ok ? rawUsedParsed.value : null;
  const explicit = pickNumberFrom([file], ["budget_lease_seconds", "running_seconds", "seconds"], "budget_seconds", errors, false);
  if (rawUsed === null && explicit === null) {
    addError(errors, "missing_budget_seconds", "budget.budget_lease_seconds", "Budget のリース秒数（usedSeconds または budget_lease_seconds）がありません");
  }
  if (rawUsed !== null && explicit !== null && Math.abs(rawUsed - explicit) > 1e-6) {
    addError(errors, "conflicting_budget_seconds", "budget.budget_lease_seconds", "明示秒数と Budget の usedSeconds が一致しません");
  }
  const seconds = explicit ?? rawUsed;

  let derivedManagement = null;
  let derivedIncluded = false;
  if (isObject(raw.byKind)) {
    const warehouse = raw.byKind.warehouse;
    const management = raw.byKind.management;
    let warehouseSeconds = null;
    if (isObject(warehouse) && warehouse.usedSeconds !== undefined) {
      const parsed = numericStrict(warehouse.usedSeconds);
      if (!parsed.ok) addError(errors, "invalid_budget_warehouse_seconds", "budget.byKind.warehouse.usedSeconds", `usedSeconds が不正です（${parsed.reason}）`);
      else warehouseSeconds = parsed.value;
    }
    if (isObject(management) && management.usedSeconds !== undefined) {
      const parsed = numericStrict(management.usedSeconds);
      if (!parsed.ok) addError(errors, "invalid_budget_management_seconds", "budget.byKind.management.usedSeconds", `usedSeconds が不正です（${parsed.reason}）`);
      else derivedManagement = parsed.value;
    }
    if (warehouseSeconds !== null && derivedManagement !== null && rawUsed !== null) {
      if (Math.abs(warehouseSeconds + derivedManagement - rawUsed) > 1e-6) {
        addError(errors, "budget_by_kind_mismatch", "budget.byKind", "byKind の合計が usedSeconds と一致しません（管理分の計上を確認できません）");
      } else {
        derivedIncluded = true;
      }
    }
  }
  const management = readManagement([file, raw], derivedManagement, derivedIncluded, "budget", seconds, errors);

  const limitUsd = pickNumberFrom([raw, file], ["budgetLimitUsd", "budget_limit_usd"], "budget_limit_usd", errors, true);
  const usedUsd = pickNumberFrom([raw, file], ["budgetUsedUsd", "budget_used_usd"], "budget_used_usd", errors, true);
  const estimatedBillUsd = pickNumberFrom([raw, file], ["estimatedBillUsd", "estimated_bill_usd"], "estimated_bill_usd", errors, true);
  const committedEstimated = pickNumberFrom(
    [raw, file],
    ["committedEstimatedBillUsd", "committed_estimated_bill_usd"],
    "committed_estimated_bill_usd",
    errors,
    false,
  );
  const remaining = pickNumberFrom([raw, file], ["budgetRemainingUsd", "budget_remaining_usd"], "budget_remaining_usd", errors, false);
  const committedRemaining = pickNumberFrom(
    [raw, file],
    ["committedBudgetRemainingUsd", "committed_budget_remaining_usd"],
    "committed_budget_remaining_usd",
    errors,
    false,
  );
  if (limitUsd !== null && usedUsd !== null && remaining !== null && Math.abs(Math.max(0, limitUsd - usedUsd) - remaining) > 1e-6) {
    addError(errors, "conflicting_budget_remaining_usd", "budget.budgetRemainingUsd", "上限・消化額と残りの値が一致しません");
  }
  return {
    seconds,
    management,
    limitUsd,
    usedUsd,
    remainingUsd: remaining ?? (limitUsd !== null && usedUsd !== null ? Math.max(0, limitUsd - usedUsd) : null),
    committedRemainingUsd: committedRemaining,
    estimatedBillUsd,
    committedEstimatedBillUsd: committedEstimated,
  };
}

function parseContainer(file, errors) {
  const source = pickStringFrom([file], ["source", "measurement_source"], "container_source", errors, true);
  const seconds = pickNumberFrom(
    [file],
    ["container_billed_seconds", "billed_seconds", "seconds"],
    "container_seconds",
    errors,
    true,
  );
  const management = readManagement([file], null, false, "container", seconds, errors);
  return { source, seconds, management };
}

function resolveWindows(parties, commonWindow, commonCapturedAt, errors) {
  const resolved = {};
  const windows = [];
  for (const [party, info] of Object.entries(parties)) {
    if (info.file === null) {
      resolved[party] = null;
      continue;
    }
    let window = fileWindow(info.file, party, errors);
    if (window !== null && commonWindow !== null && !sameWindow(window, commonWindow)) {
      addError(errors, "window_mismatch", `${party}.window`, `${party} の観測窓が共通窓と一致しません`);
    }
    if (window === null) window = commonWindow;
    if (window === null) {
      addError(errors, "missing_window", `${party}.window`, `${party} の観測窓がありません（--meta または window を指定してください）`);
    } else {
      windows.push(window);
    }
    const capturedAt = fileCapturedAt(info.file, party, errors) ?? commonCapturedAt;
    if (capturedAt !== null && window !== null && capturedAt < window.end) {
      addError(errors, "captured_before_window_end", `${party}.captured_at`, `${party} の captured_at が観測窓の終了より前です`);
    }
    resolved[party] = window;
  }
  if (windows.length > 0) {
    const first = windows[0];
    if (windows.some((window) => !sameWindow(first, window))) {
      addError(errors, "window_mismatch", "window", "3者の観測窓が一致しません");
    }
  }
  const chosen = commonWindow ?? windows[0] ?? null;
  if (chosen !== null && commonCapturedAt !== null && commonCapturedAt < chosen.end) {
    addError(errors, "captured_before_window_end", "captured_at", "共通の captured_at が観測窓の終了より前です");
  }
  return { windows: resolved, chosen };
}

function parseArgs(argv) {
  const options = {};
  const takesValue = new Set([
    "--account",
    "--budget",
    "--container",
    "--meta",
    "--tolerance-seconds",
    "--window-start",
    "--window-end",
    "--captured-at",
    "--out",
  ]);
  const map = {
    "--account": "account",
    "--budget": "budget",
    "--container": "container",
    "--meta": "meta",
    "--tolerance-seconds": "toleranceSeconds",
    "--window-start": "windowStart",
    "--window-end": "windowEnd",
    "--captured-at": "capturedAt",
    "--out": "out",
  };
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === "--help" || arg === "-h") return { help: true, options };
    if (!takesValue.has(arg)) throw new Error(`unknown option: ${arg}`);
    const value = argv[++i];
    if (value === undefined) throw new Error(`missing value for ${arg}`);
    options[map[arg]] = value;
  }
  return { help: false, options };
}

function usageText() {
  return [
    "usage:",
    "  node scripts/stage3b-reconcile.mjs --account <account.json> --budget <budget.json> --container <container.json> \\",
    "    [--meta <meta.json>] [--window-start <ISO> --window-end <ISO>] [--captured-at <ISO>] \\",
    "    [--tolerance-seconds <n>] [--out <usage-reconciliation.json>]",
    "",
    "exit codes: 0 = PASS, 1 = drift/FAIL, 2 = missing/invalid input or usage error",
    "Account: SHOW LIMITS SQL result (or envelope with sql + account_running_seconds) and management fields.",
    "Budget: GET /v1/budget response (usedSeconds, byKind, budgetLimitUsd, budgetUsedUsd, estimatedBillUsd).",
    "Container: { source, container_billed_seconds, management_seconds, management_included: true }.",
    "All files need the same observation window (in each file or via --meta/--window-*).",
  ].join("\n");
}

function writeJson(path, value, io) {
  if (path === undefined) {
    io.stdout.write(`${JSON.stringify(value, null, 2)}\n`);
    return;
  }
  const resolved = resolve(path);
  mkdirSync(dirname(resolved), { recursive: true });
  writeFileSync(resolved, `${JSON.stringify(value, null, 2)}\n`);
}

function invalidReport(errors) {
  return { schema: OUTPUT_SCHEMA, verdict: "INVALID", ok: false, errors };
}

export function main(argv = process.argv.slice(2), io = { stdout: process.stdout, stderr: process.stderr }) {
  let parsed;
  try {
    parsed = parseArgs(argv);
  } catch (error) {
    io.stderr.write(`${JSON.stringify({ event: "warehouse_usage_invalid", errors: [{ code: "usage", message: String(error.message ?? error) }] })}\n`);
    io.stderr.write(`${usageText()}\n`);
    return 2;
  }
  if (parsed.help) {
    io.stdout.write(`${usageText()}\n`);
    return 0;
  }
  const { options } = parsed;
  const errors = [];
  let tolerance = 0;
  if (options.toleranceSeconds !== undefined) {
    const value = numericStrict(options.toleranceSeconds);
    if (!value.ok) {
      addError(errors, `invalid_tolerance_seconds`, "tolerance_seconds", `許容差が不正です（${value.reason}）`);
    } else {
      tolerance = value.value;
    }
  }

  const meta = parseMeta(options, errors);
  const accountFile = readJsonFile(options.account, "account", errors);
  const budgetFile = readJsonFile(options.budget, "budget", errors);
  const containerFile = readJsonFile(options.container, "container", errors);

  if (options.out !== undefined && !nonEmpty(options.out)) {
    addError(errors, "invalid_out", "out", "--out が空です");
  }

  const account = accountFile === null ? null : parseAccount(accountFile, errors);
  const budget = budgetFile === null ? null : parseBudget(budgetFile, errors);
  const container = containerFile === null ? null : parseContainer(containerFile, errors);
  const { windows, chosen } = resolveWindows(
    {
      account: { file: accountFile },
      budget: { file: budgetFile },
      container: { file: containerFile },
    },
    meta.window,
    meta.capturedAt,
    errors,
  );

  if (errors.length > 0) {
    const report = invalidReport(errors);
    io.stderr.write(`${JSON.stringify({ event: "warehouse_usage_invalid", errors })}\n`);
    io.stdout.write(`${JSON.stringify(report, null, 2)}\n`);
    return 2;
  }

  const accountSeconds = account.seconds;
  const budgetSeconds = budget.seconds;
  const containerSeconds = container.seconds;
  const managementValues = [account.management, budget.management, container.management];
  const managementSpread = Math.max(...managementValues) - Math.min(...managementValues);
  if (managementSpread > tolerance + 1e-6) {
    const mgmtErrors = [{
      code: "management_seconds_mismatch",
      field: "management_seconds",
      message: "3者の管理分の秒数が許容差を超えて一致しません",
      details: {
        spread_seconds: managementSpread,
        account_management_seconds: account.management,
        budget_management_seconds: budget.management,
        container_management_seconds: container.management,
      },
    }];
    io.stderr.write(`${JSON.stringify({ event: "warehouse_usage_invalid", errors: mgmtErrors })}\n`);
    io.stdout.write(`${JSON.stringify(invalidReport(mgmtErrors), null, 2)}\n`);
    return 2;
  }
  if (chosen === null || account.sql === null || account.dailyRunUsed === undefined) {
    // ここへは上の検証で来ないが、念のため成功にしない。
    const fallback = [{ code: "internal_validation", field: "inputs", message: "照合に必要な入力がそろっていません" }];
    io.stderr.write(`${JSON.stringify({ event: "warehouse_usage_invalid", errors: fallback })}\n`);
    io.stdout.write(`${JSON.stringify(invalidReport(fallback), null, 2)}\n`);
    return 2;
  }

  const result = reconcileUsageSeconds(
    {
      actualSeconds: containerSeconds,
      budgetSeconds,
      accountSeconds,
    },
    { toleranceSeconds: tolerance },
  );
  if (result.errors.length > 0 || result.maxDriftSeconds === null) {
    const reconcileErrors = result.errors.map((error) => ({
      code: "invalid_usage_reconciliation",
      field: error.field,
      message: `秒数が不正です（${error.reason}）`,
    }));
    io.stderr.write(`${JSON.stringify({ event: "warehouse_usage_invalid", errors: reconcileErrors })}\n`);
    io.stdout.write(`${JSON.stringify(invalidReport(reconcileErrors), null, 2)}\n`);
    return 2;
  }

  const spread = Math.max(accountSeconds, budgetSeconds, containerSeconds) - Math.min(accountSeconds, budgetSeconds, containerSeconds);
  const verdict = result.ok ? "PASS" : "FAIL";
  const report = {
    schema: OUTPUT_SCHEMA,
    verdict,
    ok: result.ok,
    // scripts/stage3b-observe.mjs の cost.usage_reconciliation と共通の必須項目。
    account_running_seconds: accountSeconds,
    budget_lease_seconds: budgetSeconds,
    container_billed_seconds: containerSeconds,
    management_seconds: Math.max(...managementValues),
    tolerance_seconds: tolerance,
    included_management: true,
    window: {
      start: new Date(chosen.start).toISOString(),
      end: new Date(chosen.end).toISOString(),
    },
    sql: account.sql,
    sources: {
      account: { sql: account.sql },
      budget: { source: "GET /v1/budget" },
      container: { source: container.source },
    },
    management_by_party: {
      account_seconds: account.management,
      budget_seconds: budget.management,
      container_seconds: container.management,
      spread_seconds: managementSpread,
    },
    limits: {
      account_daily_run_time_limit_seconds: account.limitSeconds,
      account_daily_run_time_used_seconds: account.dailyRunUsed,
      budget_limit_usd: budget.limitUsd,
      budget_used_usd: budget.usedUsd,
      budget_remaining_usd: budget.remainingUsd,
      ...(budget.committedRemainingUsd === null
        ? {}
        : { budget_committed_remaining_usd: budget.committedRemainingUsd }),
    },
    billing_estimate: {
      basis: "estimated",
      containers_usd: budget.estimatedBillUsd,
      ...(budget.committedEstimatedBillUsd === null
        ? {}
        : { committed_containers_usd: budget.committedEstimatedBillUsd }),
      note: "Containers usage estimate from Budget status; not a confirmed invoice.",
    },
    reconcile: {
      spread_seconds: spread,
      max_drift_seconds: result.maxDriftSeconds,
      drifts: result.drifts,
      tolerance_seconds: tolerance,
    },
    windows: {
      account: windows.account === null ? null : { start: new Date(windows.account.start).toISOString(), end: new Date(windows.account.end).toISOString() },
      budget: windows.budget === null ? null : { start: new Date(windows.budget.start).toISOString(), end: new Date(windows.budget.end).toISOString() },
      container: windows.container === null ? null : { start: new Date(windows.container.start).toISOString(), end: new Date(windows.container.end).toISOString() },
    },
  };
  writeJson(options.out, report, io);
  if (options.out !== undefined) {
    io.stdout.write(`${JSON.stringify({ verdict, exit_code: result.ok ? 0 : 1, out: resolve(options.out) })}\n`);
  }
  return result.ok ? 0 : 1;
}

const isMain = process.argv[1] !== undefined && resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  process.exitCode = main();
}
