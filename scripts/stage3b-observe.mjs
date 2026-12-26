#!/usr/bin/env node
// Stage 3B-06 observation collection and mechanical verification.
// Reads local capture files only. It does not access Cloudflare, the network,
// credentials, environment files, or a deployed environment.
import { existsSync, mkdirSync, readFileSync, readdirSync, statSync, writeFileSync } from "node:fs";
import { basename, dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { makeFailureVariants, makeMeasuredBundle, makeSyntheticBundle } from "./stage3b-observe.fixtures.mjs";

export const SCHEMA = "stage3b-observe/v1";
export const REPORT_SCHEMA = "stage3b-observe-report/v1";
export const REHEARSAL_SCHEMA = "stage3b-observe-rehearsal/v1";

const MINUTE_MS = 60_000;
const HOUR_MS = 60 * MINUTE_MS;
const DAY_MS = 24 * HOUR_MS;
const REQUIRED_TEARDOWN_RESOURCES = [
  "worker",
  "workflows",
  "d1",
  "r2_buckets",
  "container_app",
  "pipelines",
  "tokens",
];
const SUCCESS_STATES = new Set(["SUCCEEDED", "SUCCESS", "COMPLETE", "COMPLETED", "DELIVERED"]);

const isObject = (value) => value !== null && typeof value === "object" && !Array.isArray(value);
const arr = (value) => (Array.isArray(value) ? value : []);
const nonEmpty = (value) => typeof value === "string" && value.trim() !== "";
const normState = (value) => String(value ?? "").trim().toUpperCase();
const normName = (value) => String(value ?? "").trim().toUpperCase();
const normRunId = (value) => String(value ?? "").trim().toLowerCase().replaceAll("-", "");
const iso = (ms) => new Date(ms).toISOString();
const displayName = (value) => (typeof value === "string" && value.trim() !== "" ? value : "(unnamed)");

function taskKey(database, schema, name) {
  return `${normName(database)}.${normName(schema)}.${normName(name)}`;
}

function resolveTaskRef(ref, childKey) {
  if (nonEmpty(ref) === false) return null;
  const text = String(ref).trim().toUpperCase();
  if (text.includes(".")) return text;
  const parts = childKey.split(".");
  return `${parts[0]}.${parts[1]}.${text}`;
}

// Accept ISO strings, epoch seconds, milliseconds, microseconds, or nanoseconds.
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

function minuteSlot(ms) {
  return Math.floor(ms / MINUTE_MS) * MINUTE_MS;
}

function numeric(value) {
  if (typeof value === "number" && Number.isFinite(value)) return value;
  if (typeof value === "string" && value.trim() !== "" && Number.isFinite(Number(value))) return Number(value);
  return null;
}

function parseCronField(field, min, max) {
  const set = new Set();
  for (const rawPart of String(field).split(",")) {
    const part = rawPart.trim();
    if (!part) throw Error("empty cron field part");
    const [range, stepText] = part.split("/");
    const step = stepText === undefined ? 1 : Number(stepText);
    if (!Number.isInteger(step) || step <= 0) throw Error(`invalid cron step: ${part}`);
    let lo;
    let hi;
    if (range === "*") {
      lo = min;
      hi = max;
    } else if (range.includes("-")) {
      const [a, b] = range.split("-").map(Number);
      if (!Number.isInteger(a) || !Number.isInteger(b)) throw Error(`invalid cron range: ${part}`);
      lo = a;
      hi = b;
    } else {
      const n = Number(range);
      if (!Number.isInteger(n)) throw Error(`invalid cron value: ${part}`);
      lo = n;
      hi = stepText === undefined ? n : max;
    }
    if (lo < min || hi > max || lo > hi) throw Error(`cron value out of range: ${part}`);
    for (let value = lo; value <= hi; value += step) set.add(value);
  }
  return set;
}

function parseCron(expression) {
  const fields = String(expression ?? "").trim().split(/\s+/);
  if (fields.length !== 5) throw Error("expected a 5-field UTC cron expression");
  const [minute, hour, dom, month, dow] = fields;
  const minutes = parseCronField(minute, 0, 59);
  const hours = parseCronField(hour, 0, 23);
  const doms = parseCronField(dom, 1, 31);
  const months = parseCronField(month, 1, 12);
  const dows = parseCronField(dow, 0, 7);
  if (dows.has(7)) dows.add(0);
  return {
    minutes,
    hours,
    doms,
    months,
    dows,
    domRestricted: dom !== "*",
    dowRestricted: dow !== "*",
  };
}

function cronMatches(cron, date) {
  if (!cron.months.has(date.getUTCMonth() + 1)) return false;
  if (!cron.hours.has(date.getUTCHours())) return false;
  if (!cron.minutes.has(date.getUTCMinutes())) return false;
  const domOk = cron.doms.has(date.getUTCDate());
  const dowOk = cron.dows.has(date.getUTCDay());
  if (cron.domRestricted && cron.dowRestricted) return domOk || dowOk;
  if (cron.domRestricted) return domOk;
  if (cron.dowRestricted) return dowOk;
  return true;
}

function cronSlots(expression, startMs, endMs, limit = 200_000) {
  const cron = parseCron(expression);
  const slots = [];
  const first = Math.ceil(startMs / MINUTE_MS) * MINUTE_MS;
  for (let at = first; at < endMs; at += MINUTE_MS) {
    if (!cronMatches(cron, new Date(at))) continue;
    slots.push(at);
    if (slots.length > limit) throw Error(`too many cron slots (limit ${limit})`);
  }
  return slots;
}

class Check {
  constructor(id, title) {
    this.id = id;
    this.title = title;
    this.failures = [];
    this.metrics = {};
  }

  fail(code, message, details) {
    this.failures.push({
      code,
      message,
      ...(details === undefined ? {} : { details }),
    });
  }

  result() {
    const result = {
      id: this.id,
      title: this.title,
      status: this.failures.length === 0 ? "PASS" : "FAIL",
      metrics: this.metrics,
    };
    if (this.failures.length > 0) result.failures = this.failures;
    return result;
  }
}

function findExplanation(list, predicate) {
  return arr(list).find((entry) => isObject(entry) && nonEmpty(entry.reason) && predicate(entry));
}

function cloneValue(value) {
  return structuredClone(value);
}

function sqlResultToObjects(result) {
  if (Array.isArray(result)) return result;
  if (!isObject(result) || !Array.isArray(result.columns) || !Array.isArray(result.rows)) return null;
  const columns = result.columns.map((column) => (isObject(column) ? column.name : String(column)));
  return result.rows.map((row) =>
    Object.fromEntries(columns.map((name, index) => [name, Array.isArray(row) ? row[index] : undefined])),
  );
}

function normalizeTaskHistory(raw) {
  const rows = sqlResultToObjects(raw) ?? raw;
  return arr(rows).map((row, index) => {
    const source = isObject(row) ? row : {};
    const pick = (...keys) => {
      for (const key of keys) {
        if (source[key] !== undefined && source[key] !== null) return source[key];
      }
      return undefined;
    };
    const name = pick("NAME", "name");
    const database = pick("DATABASE_NAME", "database_name", "database", "db");
    const schema = pick("SCHEMA_NAME", "schema_name", "schema");
    const run = pick("RUN_ID", "run_id");
    const scheduledRaw = pick("SCHEDULED_TIME", "scheduled_time", "scheduled_at");
    const state = normState(pick("STATE", "state"));
    const errorCode = pick("ERROR_CODE", "error_code") ?? null;
    const scheduledMs = toMs(scheduledRaw);
    const startedMs = toMs(pick("STARTED_AT", "started_at", "STARTED_TIME", "started_time"));
    const endedMs = toMs(pick("ENDED_AT", "ended_at", "ENDED_TIME", "ended_time"));
    const parentRun = pick("PARENT_RUN", "parent_run") ?? null;
    const trigger = pick("TRIGGER", "trigger");
    return {
      index,
      name: normName(name),
      database: normName(database),
      schema: normName(schema),
      key: taskKey(database, schema, name),
      runId: run === undefined ? "" : String(run),
      runIdNorm: normRunId(run),
      scheduledMs,
      startedMs,
      endedMs,
      state,
      errorCode,
      parentRun: parentRun === null ? null : String(parentRun),
      parentRunNorm: parentRun === null ? null : normRunId(parentRun),
      trigger: trigger === undefined ? null : normState(trigger),
    };
  });
}

function normalizeOutputs(raw, scope) {
  return arr(raw).map((row) => {
    const item = isObject(row) ? row : {};
    const count = numeric(item.count ?? item.COUNT);
    return {
      scope,
      key: String(item.key ?? item.KEY ?? item.id ?? item.ID ?? ""),
      count: count === null ? 1 : count,
      runId: item.run_id ?? item.RUN_ID ?? null,
      fileKey: item.file_key ?? item.FILE_KEY ?? item.FILE_NAME ?? null,
    };
  });
}

function compareOutputCounts(check, expectedRaw, observedRaw, options) {
  const { prefix, explanationList, summary } = options;
  const expected = new Map();
  const observed = new Map();
  for (const row of arr(expectedRaw)) {
    const item = isObject(row) ? row : {};
    const key = String(item.key ?? item.KEY ?? item.id ?? item.ID ?? "");
    const count = numeric(item.count ?? item.COUNT) ?? 1;
    if (!key) {
      check.fail(`${prefix}_invalid_expected`, "期待する出力キーが空です");
      continue;
    }
    expected.set(key, (expected.get(key) ?? 0) + count);
  }
  for (const row of arr(observedRaw)) {
    const item = isObject(row) ? row : {};
    const key = String(item.key ?? item.KEY ?? item.id ?? item.ID ?? "");
    const count = numeric(item.count ?? item.COUNT) ?? 1;
    if (!key) {
      check.fail(`${prefix}_invalid_observed`, "観測した出力キーが空です");
      continue;
    }
    observed.set(key, (observed.get(key) ?? 0) + count);
  }
  let missing = 0;
  let duplicates = 0;
  let unexplainedMissing = 0;
  let unexplainedDuplicates = 0;
  for (const [key, want] of expected) {
    const got = observed.get(key) ?? 0;
    if (got < want) {
      const shortfall = want - got;
      missing += shortfall;
      const explained = findExplanation(
        explanationList,
        (entry) =>
          entry.kind === `${prefix}_missing_output` &&
          String(entry.key ?? "") === key &&
          (entry.scope === undefined || String(entry.scope) === String(options.scope ?? "") || entry.scope === "*"),
      );
      if (explained) {
        unexplainedMissing += 0;
      } else {
        unexplainedMissing += shortfall;
        check.fail(`${prefix}_missing_output`, `${key} の出力が不足しています（期待 ${want}、観測 ${got}）`, {
          key,
          expected: want,
          observed: got,
        });
      }
    } else if (got > want) {
      const extra = got - want;
      duplicates += extra;
      const explained = findExplanation(
        explanationList,
        (entry) =>
          entry.kind === `${prefix}_duplicate_output` &&
          String(entry.key ?? "") === key &&
          (entry.scope === undefined || String(entry.scope) === String(options.scope ?? "") || entry.scope === "*"),
      );
      if (explained) {
        // Explained duplicates are reported but do not count as unexplained.
      } else {
        unexplainedDuplicates += extra;
        summary.double_apply += extra;
        check.fail(`${prefix}_duplicate_output`, `${key} の出力が重複しています（期待 ${want}、観測 ${got}）`, {
          key,
          expected: want,
          observed: got,
        });
      }
    }
  }
  for (const [key, got] of observed) {
    if (!expected.has(key)) {
      duplicates += got;
      const explained = findExplanation(
        explanationList,
        (entry) => entry.kind === `${prefix}_duplicate_output` && String(entry.key ?? "") === key,
      );
      if (!explained) {
        unexplainedDuplicates += got;
        summary.double_apply += got;
        check.fail(`${prefix}_duplicate_output`, `期待にない出力 ${key} が ${got} 件あります`, {
          key,
          observed: got,
        });
      }
    }
  }
  return { missing, duplicates, unexplainedMissing, unexplainedDuplicates };
}

// ---------------------------------------------------------------------------
// Evidence / provenance

function evaluateEvidence(bundle, ctx) {
  const check = new Check("evidence.provenance", "実測と合成の区別・観測条件");
  const evidence = bundle?.provenance;
  check.metrics.provenance = evidence ?? null;
  if (evidence !== "measured" && evidence !== "synthetic") {
    check.fail("invalid_provenance", "provenance は measured または synthetic である必要があります", { provenance: evidence ?? null });
    return { check, evidence: "synthetic" };
  }
  if (ctx.windowStart === null || ctx.windowEnd === null || ctx.windowEnd <= ctx.windowStart) {
    check.fail("invalid_window", "window.start / window.end が不正です");
  }
  if (ctx.capturedAt === null) {
    check.fail("missing_captured_at", "captured_at が不正または欠落しています");
  }
  if (!nonEmpty(bundle.label)) check.fail("missing_label", "label がありません");
  if (evidence === "measured") {
    const env = bundle.environment ?? {};
    if (env.platform !== "cloudflare") {
      check.fail("measured_platform_not_cloudflare", "measured の environment.platform は cloudflare である必要があります", {
        platform: env.platform ?? null,
      });
    }
    if (env.kind !== "cloudflare-isolated") {
      check.fail("measured_environment_not_isolated", "measured の environment.kind は cloudflare-isolated である必要があります", {
        kind: env.kind ?? null,
      });
    }
    if (env.account_class !== "workers-paid-isolated" || env.isolated !== true) {
      check.fail("measured_environment_not_isolated", "measured は隔離された Workers Paid 環境の記録である必要があります", {
        account_class: env.account_class ?? null,
        isolated: env.isolated ?? null,
      });
    }
    if (env.warm_pool !== 0) {
      check.fail("measured_warm_pool_not_default_zero", "measured では待機プール既定0（environment.warm_pool=0）を記録します", {
        warm_pool: env.warm_pool ?? null,
      });
    }
    if (ctx.windowStart !== null && ctx.windowEnd !== null && ctx.windowEnd > ctx.windowStart) {
      const duration = ctx.windowEnd - ctx.windowStart;
      check.metrics.window_hours = Number((duration / HOUR_MS).toFixed(3));
      if (duration < DAY_MS) {
        check.fail("measured_observation_too_short", "measured の観測窓は24時間以上必要です", {
          hours: Number((duration / HOUR_MS).toFixed(3)),
        });
      }
      if (duration > 72 * HOUR_MS) {
        check.fail("measured_observation_too_long", "measured の観測窓は最大72時間です", {
          hours: Number((duration / HOUR_MS).toFixed(3)),
        });
      }
    }
    if (ctx.capturedAt !== null && ctx.windowEnd !== null && ctx.capturedAt < ctx.windowEnd) {
      check.fail("captured_at_before_window_end", "captured_at は観測窓の終了以降である必要があります");
    }
  } else {
    check.metrics.synthetic = true;
    check.metrics.production_eligible = false;
  }
  return { check, evidence };
}

// ---------------------------------------------------------------------------
// Cron -> Workflows

function workflowSlot(run) {
  const raw = run.slot ?? run.scheduled_at ?? run.scheduledAt ?? run.created_at ?? run.createdAt ?? run.started_at ?? run.startedAt;
  const ms = toMs(raw);
  return ms === null ? null : minuteSlot(ms);
}

function evaluateCronWorkflows(automation, ctx) {
  const check = new Check("automation.cron_workflows", "Cron → Workflows の欠落・重複・再試行・成功");
  const cronDefs = arr(automation?.cron);
  const workflowRuns = arr(automation?.workflows);
  const explanations = arr(automation?.explanations);
  if (cronDefs.length === 0) check.fail("missing_cron_definitions", "automation.cron がありません");
  if (workflowRuns.length === 0) check.fail("missing_workflows", "automation.workflows がありません");

  const expected = new Map();
  if (ctx.validWindow) {
    for (const def of cronDefs) {
      if (!isObject(def)) {
        check.fail("invalid_cron_definition", "automation.cron の項目がオブジェクトではありません");
        continue;
      }
      const className = def.workflow_class ?? def.workflow ?? def.class;
      if (!nonEmpty(className)) {
        check.fail("missing_workflow_class", `cron ${displayName(def.name)} に workflow_class がありません`);
        continue;
      }
      const cronName = def.name ?? def.expression ?? className;
      let slots = [];
      try {
        if (Array.isArray(def.expected_slots)) {
          for (const raw of def.expected_slots) {
            const ms = toMs(raw);
            if (ms === null) {
              check.fail("invalid_expected_slot", `cron ${displayName(cronName)} の expected_slots に不正な時刻があります`);
              continue;
            }
            slots.push(ms);
          }
        } else if (nonEmpty(def.expression)) {
          const windows =
            Array.isArray(def.active_windows) && def.active_windows.length > 0
              ? def.active_windows
              : [{ start: ctx.bundle.window.start, end: ctx.bundle.window.end }];
          const set = new Map();
          for (const window of windows) {
            const start = toMs(window?.start ?? window?.from);
            const end = toMs(window?.end ?? window?.to);
            if (start === null || end === null || end <= start) {
              check.fail("invalid_active_window", `cron ${displayName(cronName)} の active_windows が不正です`);
              continue;
            }
            const lo = Math.max(start, ctx.windowStart);
            const hi = Math.min(end, ctx.windowEnd);
            if (hi <= lo) continue;
            for (const at of cronSlots(def.expression, lo, hi)) set.set(at, true);
          }
          slots = [...set.keys()];
        } else {
          check.fail("missing_cron_expression", `cron ${displayName(cronName)} に expression がありません`);
          continue;
        }
      } catch (error) {
        check.fail("invalid_cron_definition", `cron ${displayName(cronName)}: ${String(error.message ?? error)}`);
        continue;
      }
      slots = [...new Set(slots)].sort((a, b) => a - b);
      if (slots.length === 0) {
        check.fail("empty_expected_slots", `cron ${displayName(cronName)} の期待スロットが0件です`);
      }
      for (const slot of slots) {
        expected.set(`${className}|${slot}`, { className, slot, cronName });
      }
    }
  }

  const parsedRuns = [];
  let ignoredRuns = 0;
  for (const run of workflowRuns) {
    if (!isObject(run)) {
      check.fail("invalid_workflow_record", "automation.workflows の項目がオブジェクトではありません");
      continue;
    }
    const className = run.class ?? run.workflow_class ?? run.workflow;
    if (!nonEmpty(className)) {
      check.fail("invalid_workflow_record", `workflow ${displayName(run.id)} に class がありません`);
      continue;
    }
    const slot = workflowSlot(run);
    if (slot === null) {
      check.fail("invalid_workflow_slot", `workflow ${displayName(run.id)} の時刻が不正です`);
      continue;
    }
    if (!ctx.validWindow || slot < ctx.windowStart || slot >= ctx.windowEnd) {
      ignoredRuns++;
      continue;
    }
    parsedRuns.push({
      raw: run,
      id: run.id === undefined ? null : String(run.id),
      className: String(className),
      slot,
      startedMs: toMs(run.started_at ?? run.startedAt),
      endedMs: toMs(run.ended_at ?? run.endedAt ?? run.completed_at ?? run.completedAt),
    });
  }

  const byClassSlot = new Map();
  for (const run of parsedRuns) {
    const key = `${run.className}|${run.slot}`;
    if (!byClassSlot.has(key)) byClassSlot.set(key, []);
    byClassSlot.get(key).push(run);
  }

  let missing = 0;
  let duplicates = 0;
  let explainedMissing = 0;
  let explainedDuplicates = 0;
  let unexpected = 0;
  let failedRuns = 0;
  let retries = 0;
  let checkedRuns = 0;
  const matched = new Set();
  const durations = [];

  const evaluateRun = (run) => {
    checkedRuns++;
    const state = normState(run.raw.state ?? run.raw.status);
    if (!SUCCESS_STATES.has(state)) {
      const explained = findExplanation(
        explanations,
        (entry) =>
          entry.kind === "expected_workflow_failure" &&
          ((entry.workflow_run_id !== undefined && String(entry.workflow_run_id) === run.id) ||
            (toMs(entry.slot) === run.slot && (entry.workflow_class === undefined || entry.workflow_class === run.className))),
      );
      if (!explained) {
        failedRuns++;
        ctx.summary.unexplained_failures++;
        check.fail("workflow_not_succeeded", `${run.className} ${iso(run.slot)} の状態が成功ではありません（${state || "UNKNOWN"}）`, {
          workflow_run_id: run.id,
          slot: iso(run.slot),
          state: state || null,
        });
      }
    }
    const rawAttempts = numeric(run.raw.attempts);
    let attempts = rawAttempts === null ? 1 : Math.max(1, Math.trunc(rawAttempts));
    const rawRetries = numeric(run.raw.retries);
    if (rawRetries !== null && rawRetries >= 0) attempts = Math.max(attempts, Math.trunc(rawRetries) + 1);
    let maxStepAttempts = 1;
    for (const step of arr(run.raw.steps)) {
      const stepAttempts = numeric(step?.attempts);
      if (stepAttempts !== null && stepAttempts > maxStepAttempts) maxStepAttempts = Math.trunc(stepAttempts);
      const stepState = step?.state === undefined ? null : normState(step.state);
      if (stepState !== null && stepState !== "" && !SUCCESS_STATES.has(stepState)) {
        check.fail("workflow_step_not_succeeded", `${run.className} ${iso(run.slot)} のステップ ${displayName(step.name)} が成功ではありません`, {
          workflow_run_id: run.id,
          step: step?.name ?? null,
          state: stepState,
        });
      }
    }
    attempts = Math.max(attempts, maxStepAttempts);
    const retryLimit = run.className.includes("Collection") ? 3 : 5;
    if (attempts > 1) {
      if (attempts > 1 + retryLimit) {
        check.fail("workflow_retry_limit_exceeded", `${run.className} ${iso(run.slot)} の試行回数 ${attempts} が上限 ${1 + retryLimit} を超えています`, {
          workflow_run_id: run.id,
          attempts,
          retry_limit: retryLimit,
        });
      } else if (SUCCESS_STATES.has(state)) {
        retries += attempts - 1;
      }
    }
    if (SUCCESS_STATES.has(state)) {
      if (run.startedMs === null || run.endedMs === null) {
        check.fail("incomplete_workflow_timing", `${run.className} ${iso(run.slot)} の開始・終了時刻がありません`, {
          workflow_run_id: run.id,
        });
      } else if (run.endedMs < run.startedMs) {
        check.fail("invalid_workflow_timing", `${run.className} ${iso(run.slot)} の終了時刻が開始より前です`, {
          workflow_run_id: run.id,
        });
      } else {
        durations.push(run.endedMs - run.startedMs);
      }
    }
  };

  for (const [key, exp] of expected) {
    const matches = byClassSlot.get(key) ?? [];
    if (matches.length === 0) {
      const explained = findExplanation(
        explanations,
        (entry) =>
          entry.kind === "missing_cron_slot" &&
          (entry.cron === exp.cronName || entry.workflow_class === exp.className) &&
          toMs(entry.slot) === exp.slot,
      );
      if (explained) {
        explainedMissing++;
      } else {
        missing++;
        ctx.summary.unexplained_missing++;
        check.fail("missing_cron_slot", `${exp.className} の予定 ${iso(exp.slot)} に対応する Workflow 実行がありません`, {
          workflow_class: exp.className,
          slot: iso(exp.slot),
          cron: exp.cronName,
        });
      }
      continue;
    }
    if (matches.length > 1) {
      for (let index = 1; index < matches.length; index++) {
        const run = matches[index];
        const explained = findExplanation(
          explanations,
          (entry) =>
            entry.kind === "duplicate_cron_slot" &&
            toMs(entry.slot) === exp.slot &&
            (entry.workflow_run_id === undefined || String(entry.workflow_run_id) === run.id),
        );
        if (explained) {
          explainedDuplicates++;
        } else {
          duplicates++;
          ctx.summary.unexplained_duplicates++;
          check.fail("duplicate_cron_slot", `${exp.className} の ${iso(exp.slot)} に複数の Workflow 実行があります`, {
            workflow_run_id: run.id,
            slot: iso(exp.slot),
          });
        }
      }
    }
    for (const run of matches) {
      if (matched.has(run)) continue;
      matched.add(run);
      evaluateRun(run);
    }
  }
  for (const run of parsedRuns) {
    if (matched.has(run)) continue;
    const explained = findExplanation(
      explanations,
      (entry) =>
        entry.kind === "unexpected_workflow_run" &&
        ((entry.workflow_run_id !== undefined && String(entry.workflow_run_id) === run.id) ||
          (toMs(entry.slot) === run.slot && (entry.workflow_class === undefined || entry.workflow_class === run.className))),
    );
    if (!explained) {
      unexpected++;
      ctx.summary.unexplained_duplicates++;
      check.fail("unexpected_workflow_run", `${run.className} の予定外 Workflow 実行 ${iso(run.slot)} があります`, {
        workflow_run_id: run.id,
        slot: iso(run.slot),
      });
    }
  }
  durations.sort((a, b) => a - b);
  check.metrics = {
    expected_slots: expected.size,
    observed_workflows: parsedRuns.length,
    checked_workflows: checkedRuns,
    missing,
    duplicates,
    explained_missing: explainedMissing,
    explained_duplicates: explainedDuplicates,
    unexpected_runs: unexpected,
    failed_workflows: failedRuns,
    retries,
    ignored_out_of_window: ignoredRuns,
    max_duration_ms: durations.length ? durations.at(-1) : null,
  };
  ctx.summary.retries_observed += retries;
  return check;
}

// ---------------------------------------------------------------------------
// Tasks and Streams

function evaluateTasks(automation, ctx) {
  const check = new Check("automation.tasks", "Task の予定・欠落・重複・子処理・再試行");
  const tasks = automation?.tasks;
  if (!isObject(tasks)) {
    check.fail("missing_task_definitions", "automation.tasks がありません");
    return check;
  }
  const definitionsRaw = arr(tasks.definitions);
  if (definitionsRaw.length === 0) check.fail("missing_task_definitions", "automation.tasks.definitions がありません");
  const definitions = [];
  for (const raw of definitionsRaw) {
    if (!isObject(raw)) {
      check.fail("invalid_task_definition", "Task 定義がオブジェクトではありません");
      continue;
    }
    const database = raw.database ?? raw.db ?? raw.DATABASE_NAME ?? "";
    const schema = raw.schema ?? raw.SCHEMA_NAME ?? "";
    const name = raw.name ?? raw.NAME ?? "";
    const key = taskKey(database, schema, name);
    const scheduleRaw = raw.schedule_minutes ?? raw.scheduleMinutes;
    const scheduleMinutes = scheduleRaw === null || scheduleRaw === undefined ? null : numeric(scheduleRaw);
    const windows = [];
    for (const window of arr(raw.active_windows ?? raw.activeWindows)) {
      const start = toMs(window?.start ?? window?.resumed_at);
      const end = toMs(window?.end ?? window?.suspended_at);
      if (start === null || end === null || end <= start) {
        check.fail("invalid_task_active_window", `Task ${key} の active_windows が不正です`);
        continue;
      }
      windows.push({ start, end });
    }
    const expectedSlotsRaw = raw.expected_slots ?? raw.expectedSlots;
    let expectedSlots = null;
    if (Array.isArray(expectedSlotsRaw)) {
      expectedSlots = [];
      for (const value of expectedSlotsRaw) {
        const ms = toMs(value);
        if (ms === null) check.fail("invalid_expected_task_slot", `Task ${key} の expected_slots が不正です`);
        else expectedSlots.push(ms);
      }
    }
    definitions.push({
      raw,
      key,
      display: key,
      scheduleMinutes,
      parent: resolveTaskRef(raw.parent, key),
      whenStream: raw.when_stream ?? raw.whenStream ?? null,
      windows,
      expectedSlots,
      suspended: raw.suspended === true,
      activeWindows: Array.isArray(raw.active_windows ?? raw.activeWindows),
    });
  }
  const defByKey = new Map(definitions.map((definition) => [definition.key, definition]));

  const historyAll = normalizeTaskHistory(tasks.history);
  let invalidHistory = 0;
  const historyInWindow = [];
  let ignoredHistory = 0;
  for (const row of historyAll) {
    if (row.scheduledMs === null) {
      invalidHistory++;
      check.fail("invalid_task_history_time", `Task ${displayName(row.key)} の実行履歴に不正な SCHEDULED_TIME があります`);
      continue;
    }
    if (!ctx.validWindow || row.scheduledMs < ctx.windowStart || row.scheduledMs >= ctx.windowEnd) {
      ignoredHistory++;
      continue;
    }
    historyInWindow.push(row);
  }
  const historyByKey = new Map();
  for (const row of historyInWindow) {
    if (!historyByKey.has(row.key)) historyByKey.set(row.key, []);
    historyByKey.get(row.key).push(row);
  }
  const explanations = arr(tasks.explanations);

  let expectedTotal = 0;
  let observedScheduled = 0;
  let missing = 0;
  let duplicates = 0;
  let explainedMissing = 0;
  let explainedDuplicates = 0;
  let unexpected = 0;
  let unexpectedFailures = 0;
  let skipped = 0;
  let succeeded = 0;
  const taskMetrics = {};

  const hasWhenStream = (definition) => {
    if (definition.whenStream !== null && definition.whenStream !== undefined && String(definition.whenStream) !== "") return true;
    const streams = arr(tasks.streams);
    return streams.some((stream) => {
      if (!isObject(stream)) return false;
      const streamTask = stream.task ?? stream.TASK;
      if (nonEmpty(streamTask)) {
        const resolved = String(streamTask).includes(".")
          ? normName(streamTask)
          : resolveTaskRef(streamTask, definition.key);
        if (resolved === definition.key) return true;
      }
      if (nonEmpty(definition.whenStream)) return normName(stream.name ?? stream.NAME) === normName(definition.whenStream);
      return false;
    });
  };

  const scheduledDefinitions = definitions.filter((definition) => definition.scheduleMinutes !== null);
  for (const definition of definitions.filter((d) => d.scheduleMinutes === null && d.parent === null)) {
    // Manual-only root tasks have no scheduled expectation, but validate history if present.
    const runs = historyByKey.get(definition.key) ?? [];
    for (const run of runs) {
      if (run.state !== "SUCCEEDED" && run.state !== "SKIPPED") {
        ctx.summary.unexplained_failures++;
        unexpectedFailures++;
        check.fail("task_not_succeeded", `Task ${definition.key} の状態が成功ではありません（${run.state || "UNKNOWN"}）`, {
          task: definition.key,
          run_id: run.runId,
          state: run.state || null,
        });
      }
    }
  }

  for (const definition of scheduledDefinitions) {
    if (!(definition.scheduleMinutes > 0) || !Number.isFinite(definition.scheduleMinutes)) {
      check.fail("invalid_task_schedule", `Task ${definition.key} の schedule_minutes が正の数ではありません`);
      continue;
    }
    let expectedSlots;
    if (definition.expectedSlots !== null) {
      expectedSlots = [...new Set(definition.expectedSlots)]
        .filter((at) => !ctx.validWindow || (at >= ctx.windowStart && at < ctx.windowEnd))
        .sort((a, b) => a - b);
    } else {
      if (definition.windows.length === 0) {
        check.fail("missing_task_active_window", `Task ${definition.key} に active_windows がありません`);
        continue;
      }
      const set = new Map();
      const interval = Math.trunc(definition.scheduleMinutes) * MINUTE_MS;
      for (const window of definition.windows) {
        const lo = Math.max(window.start, ctx.windowStart ?? window.start);
        const hi = Math.min(window.end, ctx.windowEnd ?? window.end);
        if (hi <= lo) continue;
        let t = window.start + interval;
        if (t < lo) {
          const steps = Math.ceil((lo - t) / interval);
          t += steps * interval;
        }
        for (; t < hi; t += interval) set.set(t, true);
      }
      expectedSlots = [...set.keys()].sort((a, b) => a - b);
    }
    const observed = [...(historyByKey.get(definition.key) ?? [])].sort(
      (a, b) => a.scheduledMs - b.scheduledMs || a.runIdNorm.localeCompare(b.runIdNorm),
    );
    const bySlot = new Map();
    const seenRunIds = new Map();
    for (const run of observed) {
      if (!bySlot.has(run.scheduledMs)) bySlot.set(run.scheduledMs, []);
      bySlot.get(run.scheduledMs).push(run);
      if (run.runIdNorm) {
        if (seenRunIds.has(run.runIdNorm)) {
          const explained = findExplanation(
            explanations,
            (entry) => entry.kind === "duplicate_task_run_id" && String(entry.run_id ?? "") === run.runId,
          );
          if (!explained) {
            duplicates++;
            ctx.summary.unexplained_duplicates++;
            check.fail("duplicate_task_run_id", `Task ${definition.key} の RUN_ID ${run.runId} が重複しています`, {
              task: definition.key,
              run_id: run.runId,
            });
          }
        } else {
          seenRunIds.set(run.runIdNorm, run);
        }
      }
    }
    const expectedSet = new Set(expectedSlots);
    const whenStream = hasWhenStream(definition);
    const counts = {
      expected: expectedSlots.length,
      observed: observed.length,
      missing: 0,
      duplicates: 0,
      succeeded: 0,
      skipped: 0,
    };
    for (const slot of expectedSlots) {
      expectedTotal++;
      const matches = bySlot.get(slot) ?? [];
      if (matches.length === 0) {
        const explained = findExplanation(
          explanations,
          (entry) => entry.kind === "missing_task_slot" && entry.task === definition.key && toMs(entry.slot) === slot,
        );
        if (explained) {
          explainedMissing++;
        } else {
          missing++;
          counts.missing++;
          ctx.summary.unexplained_missing++;
          check.fail("missing_task_slot", `Task ${definition.key} の予定 ${iso(slot)} の実行がありません`, {
            task: definition.key,
            slot: iso(slot),
          });
        }
        continue;
      }
      if (matches.length > 1) {
        for (let index = 1; index < matches.length; index++) {
          const run = matches[index];
          const explained = findExplanation(
            explanations,
            (entry) =>
              entry.kind === "duplicate_task_slot" &&
              entry.task === definition.key &&
              toMs(entry.slot) === slot &&
              (entry.run_id === undefined || String(entry.run_id) === run.runId),
          );
          if (explained) {
            explainedDuplicates++;
          } else {
            duplicates++;
            counts.duplicates++;
            ctx.summary.unexplained_duplicates++;
            check.fail("duplicate_task_slot", `Task ${definition.key} の ${iso(slot)} に複数の実行があります`, {
              task: definition.key,
              run_id: run.runId,
              slot: iso(slot),
            });
          }
        }
      }
      for (const run of matches) {
        observedScheduled++;
        if (!run.state) {
          check.fail("invalid_task_state", `Task ${definition.key} の ${iso(slot)} に状態がありません`, {
            task: definition.key,
            run_id: run.runId,
          });
          continue;
        }
        if (run.state === "SUCCEEDED") {
          succeeded++;
          counts.succeeded++;
        } else if (run.state === "SKIPPED") {
          if (whenStream) {
            skipped++;
            counts.skipped++;
          } else {
            check.fail("unexpected_task_skip", `Task ${definition.key} は WHEN を持たないのに SKIPPED です`, {
              task: definition.key,
              run_id: run.runId,
              slot: iso(slot),
            });
          }
        } else {
          const explained = findExplanation(
            explanations,
            (entry) =>
              entry.kind === "expected_task_failure" &&
              entry.task === definition.key &&
              ((entry.run_id !== undefined && String(entry.run_id) === run.runId) || toMs(entry.slot) === slot),
          );
          if (!explained) {
            unexpectedFailures++;
            ctx.summary.unexplained_failures++;
            check.fail("task_not_succeeded", `Task ${definition.key} の ${iso(slot)} が成功ではありません（${run.state}）`, {
              task: definition.key,
              run_id: run.runId,
              slot: iso(slot),
              state: run.state,
              error_code: run.errorCode,
            });
          }
        }
      }
    }
    for (const run of observed) {
      if (expectedSet.has(run.scheduledMs)) continue;
      const explained = findExplanation(
        explanations,
        (entry) =>
          entry.kind === "unexpected_task_run" &&
          entry.task === definition.key &&
          ((entry.run_id !== undefined && String(entry.run_id) === run.runId) || toMs(entry.slot) === run.scheduledMs),
      );
      if (!explained) {
        unexpected++;
        ctx.summary.unexplained_duplicates++;
        check.fail("unexpected_task_run", `Task ${definition.key} の予定外実行 ${iso(run.scheduledMs)} があります`, {
          task: definition.key,
          run_id: run.runId,
          slot: iso(run.scheduledMs),
        });
      }
    }
    taskMetrics[definition.key] = counts;
  }

  // Child tasks: one run per successful parent, or a paired parent_run id.
  let childRunsChecked = 0;
  for (const child of definitions.filter((definition) => definition.parent !== null)) {
    if (child.suspended) {
      const runs = historyByKey.get(child.key) ?? [];
      if (runs.length > 0) {
        check.fail("unexpected_child_run_while_suspended", `停止中の子 Task ${child.key} に実行があります`);
      }
      continue;
    }
    const parent = defByKey.get(child.parent);
    if (parent === undefined) {
      check.fail("missing_parent_task_definition", `子 Task ${child.key} の親 ${child.parent} が定義にありません`);
      continue;
    }
    const parentSuccess = (historyByKey.get(parent.key) ?? []).filter((run) => run.state === "SUCCEEDED");
    const childRuns = historyByKey.get(child.key) ?? [];
    childRunsChecked += childRuns.length;
    if (parentSuccess.length > 0 && childRuns.length === 0) {
      missing += parentSuccess.length;
      ctx.summary.unexplained_missing += parentSuccess.length;
      check.fail("missing_child_task_run", `親 Task ${parent.key} の成功 ${parentSuccess.length} 件に対して子 ${child.key} の実行がありません`, {
        task: child.key,
        parent: parent.key,
        expected: parentSuccess.length,
      });
      continue;
    }
    if (childRuns.length === 0) continue;
    const parentById = new Map(parentSuccess.map((run) => [run.runIdNorm, run]));
    const childrenByParent = new Map();
    const unpaired = [];
    for (const run of childRuns) {
      if (run.state !== "SUCCEEDED" && run.state !== "SKIPPED") {
        const explained = findExplanation(
          explanations,
          (entry) => entry.kind === "expected_task_failure" && entry.task === child.key && String(entry.run_id ?? "") === run.runId,
        );
        if (!explained) {
          unexpectedFailures++;
          ctx.summary.unexplained_failures++;
          check.fail("child_task_not_succeeded", `子 Task ${child.key} の状態が成功ではありません（${run.state || "UNKNOWN"}）`, {
            task: child.key,
            run_id: run.runId,
            state: run.state || null,
          });
        }
      }
      if (!run.parentRunNorm) {
        unpaired.push(run);
        continue;
      }
      const parentRun = parentById.get(run.parentRunNorm);
      if (parentRun === undefined) {
        const explained = findExplanation(
          explanations,
          (entry) => entry.kind === "invalid_child_parent_run" && entry.task === child.key && String(entry.run_id ?? "") === run.runId,
        );
        if (!explained) {
          check.fail("invalid_child_parent_run", `子 Task ${child.key} の親実行 ID ${run.parentRun} が成功した親実行と一致しません`, {
            task: child.key,
            run_id: run.runId,
            parent_run: run.parentRun,
          });
          missing++;
          ctx.summary.unexplained_missing++;
        }
        continue;
      }
      if (childrenByParent.has(run.parentRunNorm)) {
        const explained = findExplanation(
          explanations,
          (entry) => entry.kind === "duplicate_child_task_run" && entry.task === child.key && String(entry.parent_run ?? "") === run.parentRun,
        );
        if (!explained) {
          duplicates++;
          ctx.summary.unexplained_duplicates++;
          check.fail("duplicate_child_task_run", `子 Task ${child.key} の親実行 ${run.parentRun} に複数の子実行があります`, {
            task: child.key,
            parent_run: run.parentRun,
            run_id: run.runId,
          });
        }
      } else {
        childrenByParent.set(run.parentRunNorm, run);
      }
    }
    if (unpaired.length > 0) {
      const accounted = childrenByParent.size + unpaired.length;
      if (accounted > parentSuccess.length) {
        const extra = accounted - parentSuccess.length;
        duplicates += extra;
        ctx.summary.unexplained_duplicates += extra;
        check.fail("duplicate_child_task_run", `子 Task ${child.key} の実行が親成功 ${parentSuccess.length} 件を ${extra} 件上回ります`, {
          task: child.key,
          parent: parent.key,
          child_runs: accounted,
          parent_success: parentSuccess.length,
        });
      } else if (accounted < parentSuccess.length) {
        const missingCount = parentSuccess.length - accounted;
        missing += missingCount;
        ctx.summary.unexplained_missing += missingCount;
        check.fail("missing_child_task_run", `子 Task ${child.key} の実行が親成功より ${missingCount} 件不足しています`, {
          task: child.key,
          parent: parent.key,
          missing: missingCount,
        });
      }
    }
  }

  // Explicit retry observations under automation.
  const explicitRetries = arr(automation?.retries);
  let explicitRetryCount = 0;
  for (const retry of explicitRetries) {
    if (!isObject(retry)) {
      check.fail("invalid_retry_record", "automation.retries の項目がオブジェクトではありません");
      continue;
    }
    const attempts = numeric(retry.attempts);
    const effects = numeric(retry.effects);
    const finalState = normState(retry.final_state ?? retry.state);
    const doubleApply = numeric(retry.double_apply);
    if (attempts === null || attempts < 2) {
      check.fail("invalid_retry_record", `retry ${displayName(retry.id)} の attempts が2以上ではありません`);
    }
    if (doubleApply !== null && doubleApply > 0) {
      check.fail("retry_double_apply", `retry ${displayName(retry.id)} で二重反映が ${doubleApply} 件あります`, {
        retry: retry.id ?? null,
        double_apply: doubleApply,
      });
      ctx.summary.double_apply += doubleApply;
    }
    if (!SUCCESS_STATES.has(finalState)) {
      check.fail("invalid_retry_record", `retry ${displayName(retry.id)} の最終状態が成功ではありません`);
    }
    if (effects === null || effects !== 1) {
      check.fail("retry_effect_not_once", `retry ${displayName(retry.id)} の反映回数が1ではありません`, {
        retry: retry.id ?? null,
        effects,
      });
    } else if (attempts !== null && attempts >= 2 && SUCCESS_STATES.has(finalState)) {
      explicitRetryCount++;
    }
  }
  ctx.summary.retries_observed += explicitRetryCount;

  check.metrics = {
    definitions: definitions.length,
    expected_scheduled_runs: expectedTotal,
    observed_scheduled_runs: observedScheduled,
    missing,
    duplicates,
    explained_missing: explainedMissing,
    explained_duplicates: explainedDuplicates,
    unexpected_runs: unexpected,
    unexpected_failures: unexpectedFailures,
    succeeded,
    skipped,
    child_runs_checked: childRunsChecked,
    ignored_out_of_window: ignoredHistory,
    invalid_history: invalidHistory,
    retries_explicit: explicitRetryCount,
    tasks: taskMetrics,
  };
  return check;
}

function evaluateStreams(automation, ctx) {
  const check = new Check("automation.streams", "Stream の差分なし・一度だけの反映・WHEN 偽の空起動なし");
  const tasks = automation?.tasks;
  if (!isObject(tasks)) {
    check.fail("missing_task_definitions", "automation.tasks がありません");
    return check;
  }
  const streams = arr(tasks.streams);
  if (streams.length === 0) {
    check.fail("missing_stream_evidence", "automation.tasks.streams がありません");
    return check;
  }
  const taskOutputs = normalizeOutputs(tasks.outputs, "task");
  const taskExpected = normalizeOutputs(tasks.expected_outputs, "task");
  const explanations = arr(tasks.explanations);
  let missing = 0;
  let duplicates = 0;
  let doubleApply = 0;
  let emptyStarts = 0;
  const streamMetrics = {};

  // Outputs stored directly under tasks (non-stream tasks).
  if (taskExpected.length > 0) {
    const scopeList = [...new Set(taskExpected.map((row) => row.scope))];
    for (const scope of scopeList) {
      const want = taskExpected.filter((row) => row.scope === scope);
      const got = taskOutputs.filter((row) => row.scope === scope);
      const result = compareOutputCounts(check, want, got, {
        prefix: "task_output",
        scope,
        explanationList: explanations,
        summary: ctx.summary,
      });
      missing += result.missing;
      duplicates += result.duplicates;
      doubleApply += result.unexplainedDuplicates;
    }
  }

  for (const stream of streams) {
    if (!isObject(stream)) {
      check.fail("invalid_stream_evidence", "stream の項目がオブジェクトではありません");
      continue;
    }
    const name = displayName(stream.name ?? stream.NAME);
    const taskRefRaw = stream.task ?? stream.TASK;
    const taskRef = nonEmpty(taskRefRaw)
      ? String(taskRefRaw).includes(".")
        ? normName(taskRefRaw)
        : null
      : null;
    const streamExplanationScope = taskRef ?? name;
    let expectedRaw = stream.expected_outputs ?? stream.expectedOutputs;
    let observedRaw = stream.outputs ?? stream.observed_outputs ?? stream.observedOutputs;
    if (!Array.isArray(expectedRaw)) {
      const fallback = taskExpected.filter((row) => row.scope === streamExplanationScope || row.scope === name);
      expectedRaw = fallback.length > 0 ? fallback : null;
    }
    if (!Array.isArray(observedRaw)) {
      const fallback = taskOutputs.filter((row) => row.scope === streamExplanationScope || row.scope === name);
      observedRaw = fallback.length > 0 ? fallback : null;
    }
    if (!Array.isArray(expectedRaw) || expectedRaw.length === 0) {
      check.fail("missing_stream_expected_outputs", `Stream ${name} に expected_outputs がありません`);
    } else if (!Array.isArray(observedRaw)) {
      check.fail("missing_stream_outputs", `Stream ${name} に outputs がありません`);
    } else {
      const result = compareOutputCounts(check, expectedRaw, observedRaw, {
        prefix: "stream",
        scope: streamExplanationScope,
        explanationList: explanations,
        summary: ctx.summary,
      });
      missing += result.missing;
      duplicates += result.duplicates;
      doubleApply += result.unexplainedDuplicates;
    }
    const remaining = numeric(stream.remaining_diff_rows ?? stream.remainingDiffRows);
    if (remaining === null) {
      check.fail("missing_stream_diff_check", `Stream ${name} の remaining_diff_rows がありません`);
    } else if (remaining !== 0) {
      missing += Math.max(0, remaining);
      ctx.summary.unexplained_missing += Math.max(0, remaining);
      check.fail("stream_diff_remaining", `Stream ${name} に未消費の差分が ${remaining} 行残っています`, {
        stream: name,
        remaining_diff_rows: remaining,
      });
    }
    const warehouseStarts = numeric(
      stream.skipped_warehouse_starts ?? stream.warehouse_starts_during_empty ?? stream.empty_warehouse_starts,
    );
    if (warehouseStarts === null) {
      check.fail("missing_empty_start_evidence", `Stream ${name} の空振り時の warehouse 起動記録がありません`);
    } else if (warehouseStarts !== 0) {
      emptyStarts += warehouseStarts;
      ctx.summary.empty_start_violations += warehouseStarts;
      check.fail("empty_start_warehouse", `Stream ${name} の WHEN 偽の間に warehouse が ${warehouseStarts} 回起動しました`, {
        stream: name,
        starts: warehouseStarts,
      });
    }
    const engineQueries = numeric(stream.skipped_engine_queries ?? stream.empty_engine_queries);
    if (engineQueries !== null && engineQueries > 0) {
      emptyStarts += engineQueries;
      ctx.summary.empty_start_violations += engineQueries;
      check.fail("empty_start_engine_query", `Stream ${name} の空振り時にエンジン照会が ${engineQueries} 回あります`, {
        stream: name,
        queries: engineQueries,
      });
    }
    const skippedRuns = numeric(stream.skipped_runs);
    const emptyCycles = numeric(stream.empty_cycles);
    streamMetrics[name] = {
      expected_outputs: Array.isArray(expectedRaw) ? expectedRaw.length : 0,
      observed_outputs: Array.isArray(observedRaw) ? observedRaw.length : 0,
      remaining_diff_rows: remaining,
      skipped_runs: skippedRuns,
      empty_cycles: emptyCycles,
      skipped_warehouse_starts: warehouseStarts,
      skipped_engine_queries: engineQueries,
    };
  }
  check.metrics = {
    streams: streams.length,
    missing,
    duplicates,
    double_apply: doubleApply,
    empty_start_violations: emptyStarts,
    per_stream: streamMetrics,
  };
  return check;
}

function evaluateStopRecovery(automation, ctx) {
  const check = new Check("automation.stop_recovery", "Task・Stream の停止復帰と再試行");
  const records = arr(automation?.stop_recovery ?? automation?.stopRecovery);
  if (records.length === 0) {
    check.fail("missing_stop_recovery_evidence", "automation.stop_recovery がありません");
  }
  let observed = 0;
  for (const record of records) {
    if (!isObject(record)) {
      check.fail("invalid_stop_recovery_record", "automation.stop_recovery の項目がオブジェクトではありません");
      continue;
    }
    const name = displayName(record.name ?? record.kind);
    const stopped = toMs(record.stopped_at ?? record.stoppedAt);
    const resumed = toMs(record.resumed_at ?? record.resumedAt);
    if (stopped === null || resumed === null || resumed <= stopped) {
      check.fail("invalid_stop_recovery_record", `停止復帰 ${name} の stopped_at / resumed_at が不正です`);
      continue;
    }
    if (ctx.validWindow && (resumed < ctx.windowStart || stopped > ctx.windowEnd)) {
      check.fail("invalid_stop_recovery_record", `停止復帰 ${name} が観測窓の外です`);
      continue;
    }
    observed++;
    const runsDuringStop = numeric(record.runs_during_stop);
    const missingAfter = numeric(record.missing_after_resume);
    const duplicateAfter = numeric(record.duplicates_after_resume);
    const doubleApply = numeric(record.double_apply);
    const recovered = record.recovered;
    let failed = false;
    if (runsDuringStop === null || runsDuringStop !== 0) {
      failed = true;
      ctx.summary.stop_recovery_failures++;
      check.fail("stop_recovery_run_during_stop", `停止復帰 ${name} の停止中に実行が ${runsDuringStop ?? "不明"} 件あります`, {
        name,
        runs_during_stop: runsDuringStop,
      });
    }
    if (missingAfter === null || missingAfter !== 0) {
      failed = true;
      ctx.summary.stop_recovery_failures++;
      check.fail("stop_recovery_missing", `停止復帰 ${name} の再開後に欠落が ${missingAfter ?? "不明"} 件あります`, {
        name,
        missing_after_resume: missingAfter,
      });
    }
    if (duplicateAfter === null || duplicateAfter !== 0) {
      failed = true;
      ctx.summary.stop_recovery_failures++;
      ctx.summary.unexplained_duplicates += duplicateAfter ?? 0;
      check.fail("stop_recovery_duplicate", `停止復帰 ${name} の再開後に重複が ${duplicateAfter ?? "不明"} 件あります`, {
        name,
        duplicates_after_resume: duplicateAfter,
      });
    }
    if (doubleApply === null || doubleApply !== 0) {
      failed = true;
      ctx.summary.stop_recovery_failures++;
      ctx.summary.double_apply += doubleApply ?? 0;
      check.fail("stop_recovery_double_apply", `停止復帰 ${name} で二重反映が ${doubleApply ?? "不明"} 件あります`, {
        name,
        double_apply: doubleApply,
      });
    }
    if (recovered !== true) {
      failed = true;
      ctx.summary.stop_recovery_failures++;
      check.fail("stop_recovery_not_completed", `停止復帰 ${name} が完了していません`);
    }
    if (!failed) {
      check.metrics[`${name}_resume_ms`] = resumed - stopped;
    }
  }
  check.metrics = {
    ...check.metrics,
    records: records.length,
    observed,
    retries: ctx.summary.retries_observed,
  };
  return check;
}

// ---------------------------------------------------------------------------
// Pipelines -> R2 -> Pipe

function fileMatches(a, b) {
  if (a === undefined || a === null || b === undefined || b === null) return false;
  const left = String(a).trim();
  const right = String(b).trim();
  if (left === right) return true;
  return basename(left) === basename(right);
}

function normalizeLoadHistory(raw) {
  const rows = sqlResultToObjects(raw) ?? raw;
  return arr(rows).map((row) => {
    const source = isObject(row) ? row : {};
    const pick = (...keys) => {
      for (const key of keys) {
        if (source[key] !== undefined && source[key] !== null) return source[key];
      }
      return undefined;
    };
    return {
      table: String(pick("TABLE_NAME", "table_name", "table") ?? ""),
      file: String(pick("FILE_NAME", "file_name", "file", "key") ?? ""),
      status: normState(pick("STATUS", "status")),
      rowCount: numeric(pick("ROW_COUNT", "row_count")),
      rowParsed: numeric(pick("ROW_PARSED", "row_parsed")),
      errorCount: numeric(pick("ERROR_COUNT", "error_count")),
      queryId: pick("QUERY_ID", "query_id") ?? null,
    };
  });
}

function evaluateDeliveryPipeline(ingestion, ctx) {
  const check = new Check("ingestion.delivery_pipeline", "Pipelines → R2 → Pipe の実配信・欠落・重複・まとめ到着");
  if (!isObject(ingestion)) {
    check.fail("missing_ingestion", "ingestion がありません");
    return check;
  }
  const deliveries = arr(ingestion.deliveries);
  const objects = arr(ingestion.r2_objects ?? ingestion.r2Objects);
  if (deliveries.length === 0) check.fail("missing_deliveries", "ingestion.deliveries がありません");
  if (objects.length === 0) check.fail("missing_r2_objects", "ingestion.r2_objects がありません");
  const explanations = arr(ingestion.explanations);

  const objectByKey = new Map();
  let invalidObjects = 0;
  for (const object of objects) {
    if (!isObject(object)) {
      invalidObjects++;
      check.fail("invalid_r2_object", "r2_objects の項目がオブジェクトではありません");
      continue;
    }
    const key = object.key ?? object.KEY ?? object.r2_key;
    if (!nonEmpty(key)) {
      check.fail("invalid_r2_object", "R2 オブジェクトに key がありません");
      continue;
    }
    const etag = object.etag ?? object.ETAG;
    const size = numeric(object.size ?? object.SIZE);
    if (!nonEmpty(etag) || size === null || size < 0) {
      invalidObjects++;
      check.fail("missing_r2_object_identity", `R2 オブジェクト ${key} に etag / size がありません`, { key });
    }
    objectByKey.set(String(key), {
      key: String(key),
      etag: etag === undefined ? null : String(etag),
      size,
      rows: numeric(object.rows),
      eventIds: arr(object.event_ids ?? object.eventIds).map(String),
    });
  }

  const deliveryByKey = new Map();
  let missing = 0;
  let duplicates = 0;
  let doubleApply = 0;
  let deliveryFailures = 0;
  let retries = 0;
  const deliveryEventIds = new Set();
  for (const delivery of deliveries) {
    if (!isObject(delivery)) {
      check.fail("invalid_delivery", "ingestion.deliveries の項目がオブジェクトではありません");
      continue;
    }
    const id = displayName(delivery.id ?? delivery.r2_key);
    const eventIds = arr(delivery.event_ids ?? delivery.eventIds).map(String).filter(nonEmpty);
    if (eventIds.length === 0) {
      check.fail("missing_delivery_event_ids", `delivery ${id} に event_ids がありません`);
    }
    for (const eventId of eventIds) deliveryEventIds.add(eventId);
    const rows = numeric(delivery.rows);
    if (rows === null || rows < 0) {
      check.fail("invalid_delivery", `delivery ${id} に rows がありません`, { delivery: delivery.id ?? null });
    }
    const state = normState(delivery.state ?? delivery.status ?? "DELIVERED");
    if (!SUCCESS_STATES.has(state)) {
      deliveryFailures++;
      ctx.summary.unexplained_failures++;
      check.fail("delivery_not_delivered", `Pipelines delivery ${id} が配信完了ではありません（${state || "UNKNOWN"}）`, {
        delivery: delivery.id ?? null,
        state: state || null,
      });
      continue;
    }
    const attempts = numeric(delivery.attempts);
    if (attempts !== null && attempts > 1) retries += attempts - 1;
    const r2Key = delivery.r2_key ?? delivery.r2Key ?? delivery.key;
    if (!nonEmpty(r2Key)) {
      check.fail("missing_r2_key", `delivery ${id} に r2_key がありません`);
      continue;
    }
    const key = String(r2Key);
    if (!deliveryByKey.has(key)) deliveryByKey.set(key, []);
    deliveryByKey.get(key).push({
      id: delivery.id ?? null,
      eventIds,
      rows: rows ?? 0,
      attempts: attempts ?? 1,
    });
    const object = objectByKey.get(key);
    if (object === undefined) {
      missing += Math.max(1, eventIds.length);
      ctx.summary.unexplained_missing += Math.max(1, eventIds.length);
      check.fail("missing_r2_object", `delivery ${id} の R2 オブジェクト ${key} が見つかりません`, {
        delivery: delivery.id ?? null,
        key,
      });
    }
  }
  for (const [key, rows] of deliveryByKey) {
    const object = objectByKey.get(key);
    if (object === undefined) continue;
    const unionEvents = new Set();
    let totalRows = 0;
    for (const row of rows) {
      for (const eventId of row.eventIds) unionEvents.add(eventId);
      totalRows += row.rows;
    }
    if (object.eventIds.length > 0) {
      for (const eventId of unionEvents) {
        if (!object.eventIds.includes(eventId)) {
          missing++;
          ctx.summary.unexplained_missing++;
          check.fail("r2_object_event_mismatch", `R2 ${key} に delivery のイベント ${eventId} が含まれていません`, {
            key,
            event_id: eventId,
          });
        }
      }
      for (const eventId of object.eventIds) {
        if (!unionEvents.has(eventId)) {
          const explained = findExplanation(
            explanations,
            (entry) => entry.kind === "r2_extra_event" && String(entry.key ?? "") === key && String(entry.event_id ?? "") === eventId,
          );
          if (!explained) {
            check.fail("r2_object_event_mismatch", `R2 ${key} に delivery にないイベント ${eventId} が含まれています`, {
              key,
              event_id: eventId,
            });
          }
        }
      }
    }
    if (object.rows !== null && object.rows !== totalRows) {
      check.fail("r2_rows_mismatch", `R2 ${key} の行数 ${object.rows} が delivery 合計 ${totalRows} と一致しません`, {
        key,
        object_rows: object.rows,
        delivery_rows: totalRows,
      });
    }
  }

  let expectedOutputs = ingestion.expected_outputs ?? ingestion.expectedOutputs;
  if (!Array.isArray(expectedOutputs) || expectedOutputs.length === 0) {
    expectedOutputs = [...deliveryEventIds].map((key) => ({ key, count: 1 }));
  }
  if (expectedOutputs.length === 0) {
    check.fail("missing_ingestion_expected_outputs", "ingestion.expected_outputs がなく、delivery の event_ids もありません");
  } else if (deliveryEventIds.size > 0) {
    const expectedKeys = new Set(
      expectedOutputs.map((row) => String((isObject(row) ? row.key ?? row.id : row) ?? "")),
    );
    for (const eventId of deliveryEventIds) {
      if (!expectedKeys.has(eventId)) {
        check.fail("delivery_expected_mismatch", `delivery のイベント ${eventId} が expected_outputs にありません`, {
          event_id: eventId,
        });
      }
    }
    const delivered = new Set(deliveries.flatMap((d) => arr(d?.event_ids ?? d?.eventIds).map(String)));
    for (const key of expectedKeys) {
      if (!delivered.has(key)) {
        missing++;
        ctx.summary.unexplained_missing++;
        check.fail("delivery_missing_event", `expected_outputs の ${key} がどの delivery にも含まれていません`, { event_id: key });
      }
    }
  }
  const observedOutputs = ingestion.outputs ?? ingestion.observed_outputs ?? [];
  const compared = compareOutputCounts(check, expectedOutputs, observedOutputs, {
    prefix: "ingestion",
    scope: "ingestion",
    explanationList: explanations,
    summary: ctx.summary,
  });
  missing += compared.missing;
  duplicates += compared.duplicates;
  doubleApply += compared.unexplainedDuplicates;

  // Coalesced arrival: an R2 object with multiple events/rows is required and must be recorded as observed.
  const batchObjects = [];
  for (const object of objectByKey.values()) {
    if (object.eventIds.length >= 2 || (object.rows !== null && object.rows >= 2)) batchObjects.push(object.key);
  }
  const scenario = ingestion.scenarios?.coalesced_arrival ?? ingestion.scenarios?.coalescedArrival;
  if (!isObject(scenario) || scenario.observed !== true) {
    check.fail("coalesced_arrival_missing", "まとめ到着（coalesced arrival）の観測記録がありません");
  } else if (batchObjects.length === 0) {
    check.fail("coalesced_arrival_unverified", "まとめ到着の記録はありますが、複数イベントを含む R2 オブジェクトがありません");
  }
  check.metrics = {
    deliveries: deliveries.length,
    r2_objects: objects.length,
    invalid_r2_objects: invalidObjects,
    missing,
    duplicates,
    double_apply: doubleApply,
    delivery_failures: deliveryFailures,
    retries_from_deliveries: retries,
    coalesced_objects: batchObjects,
    ignored_out_of_window: 0,
  };
  // Delivery attempts are recorded, but explicit retry evidence is checked by the retry/stop check.
  void explanations;
  return check;
}

function evaluateLoadsAndScenarios(ingestion, ctx) {
  const check = new Check("ingestion.loads_scenarios", "Pipe の取り込み・部分失敗・再試行・停止復帰");
  if (!isObject(ingestion)) {
    check.fail("missing_ingestion", "ingestion がありません");
    return check;
  }
  const loadHistory = normalizeLoadHistory(ingestion.load_history ?? ingestion.loadHistory);
  const pipeRuns = arr(ingestion.pipe_runs ?? ingestion.pipeRuns);
  if (loadHistory.length === 0) check.fail("missing_load_history", "ingestion.load_history がありません");
  if (pipeRuns.length === 0) check.fail("missing_pipe_runs", "ingestion.pipe_runs がありません");
  const explanations = arr(ingestion.explanations);
  const scenarios = isObject(ingestion.scenarios) ? ingestion.scenarios : {};

  let missing = 0;
  let duplicates = 0;
  let doubleApply = 0;
  let failures = 0;
  let unresolved = 0;

  // Pipe runs: no unsettled runs; failed runs must be explained by a recovered scenario.
  const failedRuns = [];
  const successfulFiles = new Map();
  for (const run of pipeRuns) {
    if (!isObject(run)) {
      check.fail("invalid_pipe_run", "pipe_runs の項目がオブジェクトではありません");
      continue;
    }
    const state = normState(run.state ?? run.status);
    const name = displayName(run.pipe ?? run.PIPE);
    if (state === "RUNNING" || state === "PENDING" || state === "QUEUED" || state === "UNKNOWN" || state === "") {
      unresolved++;
      ctx.summary.unexplained_failures++;
      check.fail("pipe_run_unsettled", `Pipe ${name} の実行 ${displayName(run.run_id)} が未決着です（${state || "UNKNOWN"}）`, {
        pipe: run.pipe ?? null,
        run_id: run.run_id ?? null,
        state,
      });
      continue;
    }
    if (state === "FAILED" || state === "FAIL") {
      failedRuns.push(run);
      failures++;
      continue;
    }
    if (state === "SKIPPED" || state === "SKIP") {
      const files = arr(run.files);
      if (files.length > 0) {
        check.fail("pipe_skipped_with_files", `Pipe ${name} の ${displayName(run.run_id)} がファイル付きで SKIPPED です`);
      }
      continue;
    }
    if (!SUCCESS_STATES.has(state)) {
      check.fail("pipe_run_invalid_state", `Pipe ${name} の実行 ${displayName(run.run_id)} の状態が不正です（${state}）`);
      continue;
    }
    for (const file of arr(run.files)) {
      const fileKey = isObject(file) ? file.key ?? file.name ?? file.FILE_NAME : file;
      if (!nonEmpty(fileKey)) continue;
      const key = `${String(run.pipe ?? run.PIPE ?? "").toUpperCase()}|${String(fileKey)}`;
      if (!successfulFiles.has(key)) successfulFiles.set(key, []);
      successfulFiles.get(key).push(run);
    }
    // Successful post-failure retry on the same pipe/file is tracked below.
    if (numeric(run.attempts) !== null && numeric(run.attempts) > 1) {
      // Explicit retry scenario below owns the retry count; keep this for diagnostics.
    }
  }
  if (failedRuns.length > 0) {
    const explainedByScenario =
      scenarios.partial_failure?.observed === true || scenarios.retry?.observed === true;
    for (const run of failedRuns) {
      const explained =
        explainedByScenario ||
        findExplanation(
          explanations,
          (entry) =>
            entry.kind === "expected_pipe_failure" &&
            (entry.run_id === undefined || String(entry.run_id) === String(run.run_id)),
        );
      if (!explained) {
        ctx.summary.unexplained_failures++;
        check.fail("pipe_run_failed", `Pipe ${displayName(run.pipe)} の実行 ${displayName(run.run_id)} が失敗しています`, {
          pipe: run.pipe ?? null,
          run_id: run.run_id ?? null,
          error_code: run.error_code ?? null,
        });
      }
      for (const file of arr(run.files)) {
        const fileKey = isObject(file) ? file.key ?? file.name ?? file.FILE_NAME : file;
        if (!nonEmpty(fileKey)) continue;
        const inLoadHistory = loadHistory.some(
          (row) =>
            fileMatches(row.file, fileKey) &&
            (row.status === "LOADED" || row.status === "PARTIALLY_LOADED"),
        );
        if (!inLoadHistory) {
          unresolved++;
          ctx.summary.unexplained_failures++;
          check.fail("pipe_failure_unrecovered", `失敗したファイル ${fileKey} が後に成功していません`);
        }
      }
    }
  }
  // Multiple successful pipe runs for the same file identity.
  for (const [key, runs] of successfulFiles) {
    if (runs.length <= 1) continue;
    const [pipe, fileKey] = key.split("|");
    const explained = findExplanation(
      explanations,
      (entry) => entry.kind === "duplicate_pipe_file" && String(entry.key ?? "") === fileKey,
    );
    if (explained) continue;
    const extra = runs.length - 1;
    duplicates += extra;
    ctx.summary.unexplained_duplicates += extra;
    ctx.summary.double_apply += extra;
    doubleApply += extra;
    check.fail("duplicate_pipe_file_success", `Pipe ${pipe} が同じファイル ${fileKey} を ${runs.length} 回成功させています`, {
      pipe,
      file: fileKey,
      attempts: runs.length,
    });
  }

  // LOAD_HISTORY: one successful load per file; LOAD_FAILED needs a later success.
  const loadsByFile = new Map();
  for (const row of loadHistory) {
    if (!row.file) {
      check.fail("invalid_load_history", "LOAD_HISTORY に FILE_NAME がありません");
      continue;
    }
    if (!loadsByFile.has(row.file)) loadsByFile.set(row.file, []);
    loadsByFile.get(row.file).push(row);
  }
  for (const [file, rows] of loadsByFile) {
    const successes = rows.filter((row) => row.status === "LOADED" || row.status === "PARTIALLY_LOADED");
    const failed = rows.filter((row) => row.status === "LOAD_FAILED");
    if (failed.length > 0 && successes.length === 0) {
      unresolved++;
      ctx.summary.unexplained_failures++;
      check.fail("unresolved_load_failure", `LOAD_HISTORY の ${file} が LOAD_FAILED のまま成功していません`, { file });
    }
    if (successes.length > 1) {
      const explained = findExplanation(
        explanations,
        (entry) => entry.kind === "duplicate_load" && String(entry.file ?? "") === file,
      );
      if (!explained) {
        const extra = successes.length - 1;
        duplicates += extra;
        doubleApply += extra;
        ctx.summary.unexplained_duplicates += extra;
        ctx.summary.double_apply += extra;
        check.fail("duplicate_load_history", `LOAD_HISTORY に ${file} の成功が ${successes.length} 件あります`, {
          file,
          successes: successes.length,
        });
      }
    }
  }

  // Partial failure scenario: must show failure followed by one successful retry, with no double load of successful rows.
  const partial = scenarios.partial_failure ?? scenarios.partialFailure;
  if (!isObject(partial) || partial.observed !== true) {
    check.fail("missing_partial_failure_scenario", "部分失敗の観測記録がありません");
  } else {
    const failedFile = partial.failed_file ?? partial.failedFile;
    const failedRows = numeric(partial.failed_rows ?? partial.failedRows);
    const successfulRows = numeric(partial.successful_rows ?? partial.successfulRows);
    const retriedSuccess = numeric(partial.retried_failed_file_success_count ?? partial.retriedFailedFileSuccessCount);
    const doubleLoaded = numeric(partial.double_loaded_successful ?? partial.doubleLoadedSuccessful);
    if (!nonEmpty(failedFile)) {
      check.fail("partial_failure_invalid", "partial_failure.failed_file がありません");
    }
    if (partial.failed_status !== "LOAD_FAILED") {
      check.fail("partial_failure_status_mismatch", "partial_failure.failed_status は LOAD_FAILED である必要があります", {
        value: partial.failed_status ?? null,
      });
    }
    if (partial.retry_status !== "LOADED" && partial.retry_status !== "PARTIALLY_LOADED") {
      check.fail("partial_failure_status_mismatch", "partial_failure.retry_status は成功状態である必要があります", {
        value: partial.retry_status ?? null,
      });
    }
    if (failedRows === null || failedRows < 1) {
      check.fail("partial_failure_invalid_rows", "partial_failure.failed_rows は1以上である必要があります");
    }
    if (successfulRows === null || successfulRows < 1) {
      check.fail("partial_failure_invalid_rows", "partial_failure.successful_rows は1以上である必要があります");
    }
    if (retriedSuccess === null || retriedSuccess !== 1) {
      check.fail("partial_failure_not_retried", "部分失敗したファイルの再試行成功が1件ではありません", {
        value: retriedSuccess,
      });
    }
    if (doubleLoaded === null || doubleLoaded !== 0) {
      check.fail("partial_failure_double_load", "部分失敗の復旧で成功済みの内容が二重に反映されました", {
        double_loaded_successful: doubleLoaded,
      });
      const extra = doubleLoaded ?? 1;
      doubleApply += extra;
      duplicates += extra;
      ctx.summary.double_apply += extra;
      ctx.summary.unexplained_duplicates += extra;
    }
    if (nonEmpty(failedFile)) {
      const matching = loadHistory.filter((row) => fileMatches(row.file, failedFile));
      const failedAttempts = matching.filter((row) => row.status === "LOAD_FAILED").length;
      const successAttempts = matching.filter(
        (row) => row.status === "LOADED" || row.status === "PARTIALLY_LOADED",
      ).length;
      if (failedAttempts < 1 || successAttempts !== 1) {
        check.fail("partial_failure_file_not_in_load_history", `partial_failure のファイル ${failedFile} が LOAD_HISTORY の失敗→成功1回と一致しません`, {
          file: failedFile,
          failed_attempts: failedAttempts,
          success_attempts: successAttempts,
        });
      }
    }
  }

  // Retry scenario.
  const retry = scenarios.retry;
  let retryObserved = 0;
  if (!isObject(retry) || retry.observed !== true) {
    check.fail("missing_retry_scenario", "Pipe の再試行観測記録がありません");
  } else {
    const attempts = numeric(retry.attempts);
    const finalState = normState(retry.final_state ?? retry.finalState);
    const double = numeric(retry.double_apply ?? retry.doubleApply);
    if (attempts === null || attempts < 2) {
      check.fail("invalid_retry_record", "ingestion.scenarios.retry.attempts が2以上ではありません");
    }
    if (!SUCCESS_STATES.has(finalState)) {
      check.fail("invalid_retry_record", "ingestion.scenarios.retry.final_state が成功ではありません");
    }
    if (double === null || double !== 0) {
      check.fail("retry_double_apply", "Pipe の再試行で二重反映が記録されています", { double_apply: double });
      doubleApply += double ?? 1;
      ctx.summary.double_apply += double ?? 1;
    } else if (attempts !== null && attempts >= 2 && SUCCESS_STATES.has(finalState)) {
      retryObserved = 1;
      ctx.summary.retries_observed += 1;
    }
  }

  // Ingestion stop / recovery.
  const stopRecovery = scenarios.stop_recovery ?? scenarios.stopRecovery;
  if (!isObject(stopRecovery) || stopRecovery.observed !== true) {
    check.fail("missing_ingestion_stop_recovery", "Pipelines/Pipe の停止復帰観測記録がありません");
  } else {
    const stopped = toMs(stopRecovery.stopped_at ?? stopRecovery.stoppedAt);
    const resumed = toMs(stopRecovery.resumed_at ?? stopRecovery.resumedAt);
    if (stopped === null || resumed === null || resumed <= stopped) {
      check.fail("invalid_ingestion_stop_recovery", "ingestion の停止復帰時刻が不正です");
    }
    for (const [field, code] of [
      ["runs_during_stop", "ingestion_stop_recovery_run"],
      ["missing_after_resume", "ingestion_stop_recovery_missing"],
      ["duplicates_after_resume", "ingestion_stop_recovery_duplicate"],
      ["double_apply", "ingestion_stop_recovery_double_apply"],
    ]) {
      const value = numeric(stopRecovery[field]);
      if (value === null || value !== 0) {
        if (code.includes("missing")) {
          missing += value ?? 1;
          ctx.summary.unexplained_missing += value ?? 1;
        } else if (code.includes("duplicate")) {
          duplicates += value ?? 1;
          ctx.summary.unexplained_duplicates += value ?? 1;
        } else if (code.includes("double_apply")) {
          doubleApply += value ?? 1;
          ctx.summary.double_apply += value ?? 1;
        }
        ctx.summary.stop_recovery_failures++;
        check.fail(code, `ingestion の停止復帰 ${field} が0ではありません`, { value });
      }
    }
    if (stopRecovery.recovered !== true) {
      ctx.summary.stop_recovery_failures++;
      check.fail("ingestion_stop_recovery_not_completed", "Pipelines/Pipe の停止復帰が完了していません");
    }
  }

  check.metrics = {
    load_history_rows: loadHistory.length,
    pipe_runs: pipeRuns.length,
    failed_pipe_runs: failedRuns.length,
    missing,
    duplicates,
    double_apply: doubleApply,
    failures,
    unresolved,
    retry_observed: retryObserved,
    partial_failure_observed: partial?.observed === true,
  };
  return check;
}

function evaluateEmptyIdle(ingestion, ctx) {
  const check = new Check("ingestion.empty_idle", "空待機中の取り込み用起動0回");
  const idle = ingestion?.empty_idle ?? ingestion?.emptyIdle;
  if (!isObject(idle)) {
    check.fail("missing_empty_idle", "ingestion.empty_idle がありません");
    return check;
  }
  const cycles = numeric(idle.cycles);
  if (cycles === null || cycles < 1) {
    check.fail("empty_idle_cycles", "empty_idle.cycles が1以上ではありません");
  }
  const counters = [
    "engine_starts",
    "inspects",
    "prepares",
    "sends",
    "pipe_runs",
    "ledger_delta",
    "audit_events",
  ];
  let violations = 0;
  for (const field of counters) {
    const value = numeric(idle[field]);
    if (value === null) {
      check.fail(`empty_idle_missing_${field}`, `empty_idle.${field} がありません`);
      continue;
    }
    if (value < 0) {
      check.fail(`empty_idle_invalid_${field}`, `empty_idle.${field} が負数です`);
      continue;
    }
    if (value !== 0) {
      violations += value;
      ctx.summary.empty_start_violations += value;
      check.fail(`empty_idle_${field}`, `空待機中の ${field} が ${value} 回あります`, { [field]: value });
    }
  }
  check.metrics = {
    cycles: cycles ?? null,
    violations,
    ...Object.fromEntries(counters.map((field) => [field, numeric(idle[field])])),
  };
  return check;
}

// ---------------------------------------------------------------------------
// Cost, stop, and teardown

function normalizePhase(value) {
  return String(value ?? "").trim().toLowerCase().replaceAll("-", "_").replaceAll(" ", "_");
}

function normalizeLimitRows(raw) {
  if (isObject(raw) && Array.isArray(raw.columns) && Array.isArray(raw.rows)) {
    const rows = sqlResultToObjects(raw);
    const map = {};
    for (const row of rows ?? []) {
      const name = row.name ?? row.NAME;
      if (!name) continue;
      map[String(name)] = {
        limit: row.limit === null || row.limit === undefined || row.limit === "" ? null : numeric(row.limit),
        used: row.used === null || row.used === undefined || row.used === "" ? null : numeric(row.used),
        unit: row.unit ?? row.UNIT ?? null,
      };
    }
    return map;
  }
  if (Array.isArray(raw)) {
    const map = {};
    for (const row of raw) {
      if (!isObject(row)) continue;
      const name = row.name ?? row.NAME;
      if (!name) continue;
      const limit = row.limit ?? row.LIMIT;
      const used = row.used ?? row.USED;
      map[String(name)] = {
        limit: limit === null || limit === undefined || limit === "" ? null : numeric(limit),
        used: used === null || used === undefined || used === "" ? null : numeric(used),
        unit: row.unit ?? row.UNIT ?? null,
      };
    }
    return map;
  }
  if (isObject(raw)) {
    const map = {};
    for (const [name, value] of Object.entries(raw)) {
      if (!isObject(value)) continue;
      map[name] = {
        limit: value.limit === null || value.limit === undefined || value.limit === "" ? null : numeric(value.limit),
        used: value.used === null || value.used === undefined || value.used === "" ? null : numeric(value.used),
        unit: value.unit ?? null,
      };
    }
    return map;
  }
  return null;
}

function normalizeLimitsSnapshots(cost) {
  const rawList = Array.isArray(cost?.limits) ? cost.limits : [];
  return rawList.map((snapshot) => {
    const source = isObject(snapshot) ? snapshot : {};
    const sourceRows = source.result ?? source.rows ?? source;
    return {
      phase: normalizePhase(source.phase ?? source.name ?? "capture"),
      atMs: toMs(source.at ?? source.captured_at),
      rows: normalizeLimitRows(sourceRows),
    };
  });
}

function limitRow(snapshot, name) {
  const rows = snapshot.rows ?? {};
  const direct = rows[name];
  if (direct !== undefined) return direct;
  const found = Object.keys(rows).find((key) => key.toLowerCase() === name.toLowerCase());
  return found === undefined ? undefined : rows[found];
}

function evaluateCostLimitsBudget(bundle, ctx) {
  const check = new Check("cost.limits_budget", "費用上限・使用量・待機プール既定0・Budget 台帳");
  const cost = bundle?.cost;
  if (!isObject(cost)) {
    check.fail("missing_cost", "cost がありません");
    return check;
  }
  const snapshots = normalizeLimitsSnapshots(cost);
  if (snapshots.length === 0) check.fail("missing_limits", "cost.limits がありません");
  const startPhases = new Set(["start", "initial", "begin", "pre", "before"]);
  const endPhases = new Set(["end", "final", "before_teardown", "pre_teardown", "after_stop", "after"]);
  const starts = snapshots.filter((snapshot) => startPhases.has(snapshot.phase));
  const ends = snapshots.filter((snapshot) => endPhases.has(snapshot.phase));
  if (snapshots.length > 0) {
    if (starts.length === 0) check.fail("missing_limits_start", "cost.limits に開始時点（phase=start）がありません");
    if (ends.length === 0) check.fail("missing_limits_end", "cost.limits に終了時点（phase=end / before_teardown）がありません");
  }
  const requiredRows = [
    "running_instances",
    "daily_run_time",
    "storage",
    "quarantined_storage",
    "oldest_unsettled_operation",
    "warm_pool",
  ];
  const inspectSnapshot = (snapshot, kind) => {
    if (!isObject(snapshot.rows)) {
      check.fail("invalid_limits_snapshot", `limits ${snapshot.phase} の行が解釈できません`);
      return;
    }
    for (const name of requiredRows) {
      if (limitRow(snapshot, name) === undefined) {
        check.fail(`missing_limit_row_${name}`, `SHOW LIMITS ${snapshot.phase} に ${name} がありません`);
      }
    }
    const warm = limitRow(snapshot, "warm_pool");
    if (warm === undefined || warm.limit !== 0 || warm.used !== 0) {
      check.fail("warm_pool_not_zero", `待機プールは既定0である必要があります（${snapshot.phase}: limit=${warm?.limit}, used=${warm?.used}）`, {
        phase: snapshot.phase,
        warm_pool: warm ?? null,
      });
    }
    const running = limitRow(snapshot, "running_instances");
    const quarantined = limitRow(snapshot, "quarantined_storage");
    const oldest = limitRow(snapshot, "oldest_unsettled_operation");
    const idle = (values) => values.every((value) => value === 0 || value === null || value === undefined);
    if (kind === "start") {
      const values = [running?.used, quarantined?.used, oldest?.used];
      if (!idle(values)) {
        check.fail("limits_start_not_idle", "開始時点の SHOW LIMITS が稼働0・隔離0・未決着なしではありません", {
          running_instances: running?.used ?? null,
          quarantined_storage: quarantined?.used ?? null,
          oldest_unsettled_operation: oldest?.used ?? null,
        });
      }
    }
    if (kind === "end") {
      const values = [running?.used, quarantined?.used, oldest?.used];
      if (!idle(values)) {
        check.fail("limits_end_not_idle", "終了時点の SHOW LIMITS が稼働0・隔離0・未決着なしではありません", {
          running_instances: running?.used ?? null,
          quarantined_storage: quarantined?.used ?? null,
          oldest_unsettled_operation: oldest?.used ?? null,
        });
      }
    }
  };
  for (const snapshot of snapshots) {
    const kind = startPhases.has(snapshot.phase) ? "start" : endPhases.has(snapshot.phase) ? "end" : "other";
    inspectSnapshot(snapshot, kind);
    // warm pool must remain zero in every snapshot, even intermediate ones.
  }

  const budgetRaw = Array.isArray(cost.budget) ? cost.budget : isObject(cost.budget) ? [cost.budget] : [];
  if (budgetRaw.length === 0) check.fail("missing_budget", "cost.budget がありません");
  let haltedSeen = false;
  for (const raw of budgetRaw) {
    if (!isObject(raw)) {
      check.fail("invalid_budget_snapshot", "cost.budget の項目がオブジェクトではありません");
      continue;
    }
    const status = isObject(raw.status) ? raw.status : raw;
    const phase = normalizePhase(raw.phase ?? "capture");
    const active = status.active;
    if (!Array.isArray(active)) {
      check.fail("invalid_budget_snapshot", `budget ${phase} に active 配列がありません`);
    } else if (active.length > 0) {
      if (endPhases.has(phase) || phase === "after_stop" || status.halted === true) {
        check.fail("budget_snapshot_active_after_stop", `Budget ${phase} に有効な稼働が ${active.length} 件残っています`, {
          phase,
          active: active.length,
        });
      }
    }
    if (status.halted === true) {
      haltedSeen = true;
      if (Array.isArray(active) && active.length > 0) {
        // Already reported above; keep the code deterministic for halted snapshots.
        check.fail("budget_snapshot_active_after_stop", `停止スイッチ中の Budget ${phase} に有効な稼働が ${active.length} 件あります`, {
          phase,
          active: active.length,
        });
      }
    }
    const overage = numeric(status.costBeyondAllowanceUsd);
    const allowed = numeric(status.config?.overageUsd);
    if (overage !== null && allowed !== null && overage > allowed + 1e-6) {
      check.fail("budget_overage_exceeded", `Budget の超過見積もり ${overage} USD が許容額 ${allowed} USD を超えています`, {
        cost_beyond_allowance_usd: overage,
        overage_usd: allowed,
      });
    }
    for (const field of ["usedSoFar", "committed"]) {
      if (status[field] === undefined) continue;
      for (const metric of ["vcpuSeconds", "memoryGiBSeconds", "diskGBSeconds"]) {
        const value = numeric(status[field]?.[metric]);
        if (value === null || value < 0) {
          check.fail("invalid_budget_snapshot", `Budget ${phase} の ${field}.${metric} が不正です`);
        }
      }
    }
  }
  if (budgetRaw.length > 0 && !haltedSeen) {
    check.fail("missing_halted_budget_snapshot", "停止スイッチ（halted）が有効な Budget 記録がありません");
  }
  const summaryBudget = budgetRaw.length > 0 ? budgetRaw.at(-1) : null;
  check.metrics = {
    limits_snapshots: snapshots.length,
    budget_snapshots: budgetRaw.length,
    halted_seen: haltedSeen,
    last_budget_phase: isObject(summaryBudget) ? normalizePhase(summaryBudget.phase ?? "capture") : null,
  };
  return check;
}

function evaluateCostStops(bundle, ctx) {
  const check = new Check("cost.stops", "費用停止の条件・秒数・検知・通知・独立停止");
  const cost = bundle?.cost;
  const stops = arr(cost?.stops);
  if (stops.length === 0) {
    check.fail("missing_stops", "cost.stops がありません");
    return check;
  }
  const budgetRaw = Array.isArray(cost?.budget) ? cost.budget : isObject(cost?.budget) ? [cost.budget] : [];
  const haltedSeen = budgetRaw.some((raw) => (isObject(raw?.status) ? raw.status : raw)?.halted === true);
  const groups = [
    {
      name: "idle",
      label: "通常停止（アイドル）",
      matches: (kind) => ["idle", "normal", "auto_stop", "auto_suspend"].includes(kind),
    },
    {
      name: "budget_or_halt",
      label: "予算到達・停止スイッチ",
      matches: (kind) => ["budget", "halt", "halted", "budget_exceeded", "monthly_budget"].includes(kind),
    },
    {
      name: "abnormal_exit",
      label: "異常終了後の復帰",
      matches: (kind) => ["abnormal_exit", "abnormal", "crash", "container_exit"].includes(kind),
    },
    {
      name: "stop_failure_or_delay",
      label: "停止失敗・通知遅延の検知",
      matches: (kind) => ["stop_failure", "stop_timeout", "notification_delay", "stop_delay"].includes(kind),
    },
  ];
  const kinds = stops.map((stop) => normalizePhase(stop?.kind));
  for (const group of groups) {
    if (!kinds.some(group.matches)) {
      check.fail(`missing_stop_scenario:${group.name}`, `${group.label} の観測記録がありません`);
    }
  }
  let checked = 0;
  let maxDelay = 0;
  for (const stop of stops) {
    if (!isObject(stop)) {
      check.fail("invalid_stop_record", "cost.stops の項目がオブジェクトではありません");
      continue;
    }
    const kind = normalizePhase(stop.kind);
    const observed = numeric(stop.observed_seconds);
    const limit = numeric(stop.limit_seconds);
    if (observed === null || limit === null || limit <= 0 || observed < 0) {
      check.fail("invalid_stop_record", `停止 ${kind || "?"} の observed_seconds / limit_seconds が不正です`);
      continue;
    }
    checked++;
    if (observed > limit) {
      check.fail("stop_delay_exceeded", `停止 ${kind} の観測 ${observed} 秒が上限 ${limit} 秒を超えています`, {
        kind,
        observed_seconds: observed,
        limit_seconds: limit,
      });
    }
    if (observed > maxDelay) maxDelay = observed;
    if (numeric(stop.running_after) !== 0) {
      const value = numeric(stop.running_after);
      check.fail("stop_left_running_instance", `停止 ${kind} の後に稼働が ${value ?? "不明"} 台残っています`, {
        kind,
        running_after: value,
      });
    }
    if (numeric(stop.active_leases_after) !== 0) {
      const value = numeric(stop.active_leases_after);
      check.fail("stop_left_active_lease", `停止 ${kind} の後に有効な Budget リースが ${value ?? "不明"} 件残っています`, {
        kind,
        active_leases_after: value,
      });
    }
    const isAbnormal = groups[2].matches(kind);
    if (isAbnormal) {
      if (stop.detected !== true) {
        check.fail("abnormal_exit_not_detected", `異常終了 ${kind} が検知されていません`);
      }
      if (stop.recovered !== true) {
        check.fail("abnormal_exit_not_recovered", `異常終了 ${kind} の後に復帰していません`);
      }
    }
    const isBudget = groups[1].matches(kind);
    if (isBudget) {
      if (!nonEmpty(stop.denied_reason)) {
        check.fail("budget_denial_not_verified", `予算停止 ${kind} で新しい起動の拒否理由が記録されていません`);
      }
      if (stop.notified !== true) {
        check.fail("budget_not_notified", `予算停止 ${kind} の運用通知が確認されていません`);
      }
      if (!haltedSeen) {
        // Reported by cost.limits_budget, recorded here for local clarity.
        check.fail("budget_stop_without_halted_snapshot", `予算停止 ${kind} に対応する halted=true の Budget 記録がありません`);
      }
    }
    const isStopFailure = groups[3].matches(kind);
    if (isStopFailure) {
      if (stop.detected !== true) {
        check.fail("stop_failure_not_detected", `停止失敗 ${kind} が検知されていません`);
      }
      if (stop.notified !== true) {
        check.fail("stop_failure_not_notified", `停止失敗 ${kind} の運用通知が確認されていません`);
      }
      if (kind === "stop_failure" && stop.independent_stop !== true) {
        check.fail("missing_independent_stop", `停止失敗 ${kind} で独立した停止手段が使われていません`);
      }
    }
  }
  check.metrics = {
    stops: stops.length,
    checked,
    kinds,
    max_observed_seconds: maxDelay,
    halted_snapshot_seen: haltedSeen,
  };
  return check;
}

function evaluateCostUsageBilling(bundle, ctx) {
  const check = new Check("cost.usage_billing", "使用量の照合・管理分計上・R2 通信量と請求見込み");
  const cost = bundle?.cost;
  const recon = cost?.usage_reconciliation ?? cost?.usageReconciliation;
  if (!isObject(recon)) {
    check.fail("missing_usage_reconciliation", "cost.usage_reconciliation がありません");
  } else {
    const fields = [
      "account_running_seconds",
      "budget_lease_seconds",
      "container_billed_seconds",
      "management_seconds",
      "tolerance_seconds",
    ];
    const values = {};
    for (const field of fields) {
      const value = numeric(recon[field]);
      if (value === null || value < 0) {
        check.fail("invalid_usage_reconciliation", `usage_reconciliation.${field} が不正です`);
      }
      values[field] = value;
    }
    if (recon.included_management !== true) {
      check.fail("management_usage_not_included", "管理用（GC・CLONE など）の使用量が照合に含まれていません");
    }
    if (values.account_running_seconds !== null && values.budget_lease_seconds !== null && values.container_billed_seconds !== null) {
      const observed = [
        values.account_running_seconds,
        values.budget_lease_seconds,
        values.container_billed_seconds,
      ];
      const spread = Math.max(...observed) - Math.min(...observed);
      const tolerance = values.tolerance_seconds;
      if (tolerance === null || spread > tolerance + 1e-6) {
        check.fail("usage_reconciliation_mismatch", `Account・Budget・実体の稼働秒数の差 ${spread} が許容差 ${tolerance} を超えています`, {
          spread_seconds: spread,
          tolerance_seconds: tolerance,
          account_running_seconds: values.account_running_seconds,
          budget_lease_seconds: values.budget_lease_seconds,
          container_billed_seconds: values.container_billed_seconds,
        });
      }
      check.metrics.usage_spread_seconds = spread;
    }
    check.metrics.management_seconds = values.management_seconds;
  }

  const billingRaw = cost?.billing;
  if (!isObject(billingRaw)) {
    check.fail("missing_billing", "cost.billing がありません");
  } else {
    const basis = normState(billingRaw.basis).toLowerCase();
    if (!nonEmpty(billingRaw.basis)) {
      check.fail("missing_billing_basis", "cost.billing.basis（estimated / confirmed）がありません");
    } else if (basis !== "estimated" && basis !== "confirmed") {
      check.fail("invalid_billing_basis", "cost.billing.basis は estimated または confirmed です", { basis: billingRaw.basis });
    }
    const additional = numeric(billingRaw.additional_usd);
    const limit = billingRaw.limit_usd === undefined ? 3 : numeric(billingRaw.limit_usd);
    if (additional === null || additional < 0) {
      check.fail("missing_billing_field:additional_usd", "cost.billing.additional_usd が不正です");
    }
    if (limit === null || limit < 0) {
      check.fail("invalid_billing_field:limit_usd", "cost.billing.limit_usd が不正です");
    } else if (additional !== null && additional >= limit - 1e-9) {
      check.fail("billing_limit_exceeded", `追加費用見込み ${additional} USD が目標 ${limit} USD 未満に収まっていません`, {
        additional_usd: additional,
        limit_usd: limit,
      });
    }
    const requiredBillingFields = [
      "r2_class_a",
      "r2_class_b",
      "r2_bytes",
      "r2_traffic_gb",
      "workers_requests",
      "do_requests",
    ];
    for (const field of requiredBillingFields) {
      const value = numeric(billingRaw[field]);
      if (value === null) {
        check.fail(`missing_billing_field:${field}`, `cost.billing.${field} がありません`);
      } else if (value < 0) {
        check.fail(`invalid_billing_field:${field}`, `cost.billing.${field} が負数です`);
      }
    }
    check.metrics.billing_basis = basis || null;
    check.metrics.billing_provisional = basis === "estimated";
    check.metrics.additional_usd = additional;
    check.metrics.limit_usd = limit;
    check.metrics.r2_traffic_gb = numeric(billingRaw.r2_traffic_gb);
    check.metrics.r2_class_a = numeric(billingRaw.r2_class_a);
    check.metrics.r2_class_b = numeric(billingRaw.r2_class_b);
  }
  return check;
}

function evaluateTeardown(bundle, ctx) {
  const check = new Check("cost.teardown", "撤去・残存資源0・資格情報失効・請求記録");
  const teardown = bundle?.cost?.teardown;
  if (!isObject(teardown)) {
    check.fail("missing_teardown", "cost.teardown がありません");
    return check;
  }
  if (teardown.completed !== true) {
    check.fail("teardown_not_completed", "撤去が完了していません");
  }
  const at = toMs(teardown.at);
  if (at === null) {
    check.fail("teardown_invalid_time", "cost.teardown.at が不正です");
  } else if (ctx.capturedAt !== null && at > ctx.capturedAt) {
    check.fail("teardown_invalid_time", "撤去時刻が captured_at より後です");
  }
  if (numeric(teardown.running_instances) !== 0) {
    check.fail("teardown_not_idle", "撤去後に稼働インスタンスが0ではありません", {
      running_instances: numeric(teardown.running_instances),
    });
  }
  if (numeric(teardown.active_leases) !== 0) {
    check.fail("teardown_not_idle", "撤去後に有効な Budget リースが0ではありません", {
      active_leases: numeric(teardown.active_leases),
    });
  }
  if (numeric(teardown.quarantined_bytes) !== 0) {
    check.fail("teardown_not_idle", "撤去後に隔離保存量が0ではありません", {
      quarantined_bytes: numeric(teardown.quarantined_bytes),
    });
  }
  const oldest = teardown.oldest_unsettled_seconds;
  if (oldest !== null && oldest !== undefined && numeric(oldest) !== 0) {
    check.fail("teardown_not_idle", "撤去後に未決着操作が残っています", { oldest_unsettled_seconds: oldest });
  }
  const checked = arr(teardown.checked_resources).map((value) => String(value));
  for (const resource of REQUIRED_TEARDOWN_RESOURCES) {
    if (!checked.includes(resource)) {
      check.fail(`teardown_resource_not_checked:${resource}`, `撤去確認に ${resource} が含まれていません`);
    }
  }
  const residual = arr(teardown.residual_resources).map(String);
  if (residual.length > 0) {
    check.fail("teardown_residual_resources", `撤去後に残存資源が ${residual.length} 件あります`, { residual });
  }
  if (teardown.tokens_revoked !== true) {
    check.fail("teardown_tokens_not_revoked", "試験用トークンの失効が確認されていません");
  }
  if (teardown.billing_recorded !== true) {
    check.fail("teardown_billing_not_recorded", "撤去前の請求・使用量記録が確認されていません");
  }
  check.metrics = {
    completed: teardown.completed === true,
    residual_resources: residual.length,
    checked_resources: checked.length,
    tokens_revoked: teardown.tokens_revoked === true,
    billing_recorded: teardown.billing_recorded === true,
  };
  return check;
}

// ---------------------------------------------------------------------------
// Management (existing GC / CLONE / restore / replay measurements)

function evaluateManagement(bundle, ctx) {
  const check = new Check("management.gc_clone_restore", "GC・CLONE・別隔離先への復元・小型構成の監査照会/ログ再生");
  const management = bundle?.management;
  if (!isObject(management)) {
    check.fail("missing_management", "management がありません");
    return check;
  }
  const gc = management.gc;
  if (!isObject(gc)) {
    check.fail("invalid_management_gc", "management.gc がありません");
  } else {
    if (gc.completed !== true) check.fail("management_gc_not_completed", "GC が完了していません");
    if (gc.shared_rows_preserved !== true) {
      check.fail("management_gc_shared_rows_not_preserved", "GC 後の共有行が保持されていません");
    }
    const deferred = numeric(gc.deferred);
    if (deferred === null || deferred !== 0) {
      check.fail("management_gc_deferred", "GC の deferred が0ではありません", { deferred });
    }
    const before = numeric(gc.storage_before_bytes);
    const after = numeric(gc.storage_after_bytes);
    const deleted = numeric(gc.deleted);
    if (before === null || after === null || before < 0 || after < 0) {
      check.fail("invalid_management_gc", "GC の保存量が不正です");
    } else if (deleted !== null && deleted > 0 && !(after < before)) {
      check.fail("management_gc_storage_not_reduced", "GC で削除があったのに保存量が減っていません", {
        storage_before_bytes: before,
        storage_after_bytes: after,
        deleted,
      });
    } else if (after > before) {
      check.fail("management_gc_storage_not_reduced", "GC 後に保存量が増えています", {
        storage_before_bytes: before,
        storage_after_bytes: after,
      });
    }
    check.metrics.gc = { before, after, deleted, deferred };
  }
  const clone = management.clone;
  if (!isObject(clone)) {
    check.fail("invalid_management_clone", "management.clone がありません");
  } else {
    if (clone.completed !== true) check.fail("management_clone_not_completed", "CLONE が完了していません");
    if (clone.shared_rows_readable !== true) {
      check.fail("management_clone_unreadable", "CLONE の共有行を読み取れません");
    }
  }
  const restore = management.restore;
  if (!isObject(restore)) {
    check.fail("invalid_management_restore", "management.restore がありません");
  } else {
    if (restore.completed !== true) check.fail("management_restore_not_completed", "別隔離先への復元が完了していません");
    if (restore.target_separate !== true) check.fail("management_restore_not_separate", "復元先が別の隔離先ではありません");
    if (restore.row_and_history_match !== true) {
      check.fail("management_restore_mismatch", "復元先の行・履歴が元と一致しません");
    }
    if (restore.old_sessions_rejected !== true) {
      check.fail("management_restore_old_session", "復元先で旧セッションが拒否されていません");
    }
  }
  const replay = management.audit_replay;
  if (!isObject(replay)) {
    check.fail("invalid_management_replay", "management.audit_replay がありません");
  } else {
    const audit = numeric(replay.audit_query_ms);
    const log = numeric(replay.log_replay_ms);
    const limit = numeric(replay.limit_ms);
    if (audit === null || log === null || limit === null || audit < 0 || log < 0 || limit <= 0) {
      check.fail("invalid_management_replay", "監査照会・ログ再生の計測値または上限が不正です");
    } else {
      if (audit > limit || log > limit) {
        check.fail("management_replay_limit_exceeded", `監査照会 ${audit} ms / ログ再生 ${log} ms が上限 ${limit} ms を超えています`, {
          audit_query_ms: audit,
          log_replay_ms: log,
          limit_ms: limit,
        });
      }
      check.metrics.replay = { audit_query_ms: audit, log_replay_ms: log, limit_ms: limit };
    }
  }
  return check;
}

// ---------------------------------------------------------------------------
// Morning / evening authorization p95

function jstHour(ms) {
  return (new Date(ms).getUTCHours() + 9) % 24;
}

function evaluateP95(bundle, ctx, evidence) {
  const check = new Check("p95.authz", "朝9時台・夜23時台（JST）の認可 p95（単独20ms/並行8本50ms）");
  const criteriaRaw = bundle?.p95?.criteria ?? {};
  const criteria = {
    alone: numeric(criteriaRaw.alone_p95_ms ?? 20) ?? 20,
    load: numeric(criteriaRaw.load_p95_ms ?? 50) ?? 50,
    pairs: numeric(criteriaRaw.pairs ?? 1000) ?? 1000,
    loadConcurrency: numeric(criteriaRaw.load ?? 8) ?? 8,
    path: numeric(criteriaRaw.path ?? 2) ?? 2,
  };
  const probes = arr(bundle?.p95?.probes);
  if (probes.length === 0) {
    check.fail("missing_p95", "p95.probes がありません");
    return check;
  }
  const conditions = new Map();
  const results = [];
  for (const probe of probes) {
    if (!isObject(probe)) {
      check.fail("invalid_p95_probe", "p95.probes の項目がオブジェクトではありません");
      continue;
    }
    const atMs = toMs(probe.at);
    if (atMs === null) {
      check.fail("missing_probe_time", "認可プローブの at が不正です");
      continue;
    }
    const hour = jstHour(atMs);
    const window = hour === 9 ? "morning" : hour === 23 ? "night" : null;
    if (nonEmpty(probe.window)) {
      const explicit = String(probe.window).toLowerCase();
      if ((explicit === "morning" || explicit === "night") && window !== null && explicit !== window) {
        check.fail("probe_window_mismatch", `プローブの時刻（JST ${hour}時台）と window=${explicit} が矛盾します`);
      }
    }
    if (window === null) {
      check.fail("probe_outside_jst_window", `認可プローブが朝9時台・夜23時台（JST）ではありません（JST ${hour}時台）`, {
        jst_hour: hour,
        at: iso(atMs),
      });
    }
    const base = probe.base;
    if (typeof base !== "string" || base.trim() === "") {
      check.fail("missing_probe_base", "認可プローブに base がありません");
    } else {
      let url;
      try {
        url = new URL(base);
      } catch {
        check.fail("invalid_probe_base", "認可プローブの base が URL ではありません");
      }
      if (url) {
        const local = ["localhost", "127.0.0.1", "::1"].includes(url.hostname);
        if (evidence === "measured" && (!base.startsWith("https://") || local)) {
          check.fail("measured_p95_base_not_production", "measured の認可プローブはローカルではない HTTPS の接続先です", {
            local,
          });
        }
      }
    }
    const load = numeric(probe.load);
    let role = null;
    if (load === null) {
      check.fail("invalid_probe_load", "認可プローブに load がありません");
    } else if (load === 0) {
      role = "alone";
    } else if (load === criteria.loadConcurrency) {
      role = "load";
    } else {
      check.fail("load_concurrency_mismatch", `並行負荷が ${load} 本で、基準の ${criteria.loadConcurrency} 本ではありません`, {
        load,
        expected: criteria.loadConcurrency,
      });
    }
    if (role !== null && nonEmpty(probe.role)) {
      const explicitRole = String(probe.role).toLowerCase();
      if (explicitRole !== role) {
        check.fail("load_concurrency_mismatch", `role=${explicitRole} と load=${load} が矛盾します`);
      }
    }
    const resultsList = arr(probe.results);
    const selected = resultsList.find((item) => Number(item?.path) === criteria.path);
    if (!selected) {
      check.fail("missing_path2_result", `path ${criteria.path} の認可プローブ結果がありません`);
      continue;
    }
    const pairs = numeric(selected.pairs ?? probe.pairs);
    if (pairs === null || pairs < criteria.pairs) {
      check.fail("p95_pairs_insufficient", `認可プローブの対数 ${pairs ?? "不明"} が基準 ${criteria.pairs} 未満です`, {
        pairs,
        required_pairs: criteria.pairs,
      });
    }
    const p95 = numeric(selected.server?.added_ms?.p95);
    if (p95 === null) {
      check.fail("missing_server_p95", "サーバー側の追加時間 p95（server.added_ms.p95）がありません");
      continue;
    }
    if (role === "alone" && p95 > criteria.alone + 1e-9) {
      check.fail("p95_alone_exceeded", `単独のサーバー側 p95 ${p95} ms が基準 ${criteria.alone} ms を超えています`, {
        p95,
        limit_ms: criteria.alone,
      });
    }
    if (role === "load") {
      if (p95 > criteria.load + 1e-9) {
        check.fail("p95_load_exceeded", `並行8本のサーバー側 p95 ${p95} ms が基準 ${criteria.load} ms を超えています`, {
          p95,
          limit_ms: criteria.load,
        });
      }
      if (!isObject(probe.load_stats)) {
        check.fail("missing_load_stats", "並行負荷の load_stats がありません");
      } else {
        const errors = numeric(probe.load_stats.errors);
        if (errors === null || errors !== 0) {
          check.fail("load_errors_nonzero", `並行負荷でエラーが ${errors ?? "不明"} 件発生しています`, { errors });
        }
        const requests = numeric(probe.load_stats.requests);
        if (requests === null || requests <= 0) {
          check.fail("load_requests_missing", "並行負荷の要求数が記録されていません");
        }
      }
    }
    const placement = probe.placement;
    const accountColo = placement?.account?.colo;
    const gateColo = placement?.gate?.colo;
    if (!nonEmpty(accountColo) || !nonEmpty(gateColo)) {
      check.fail("missing_placement_colo", "認可プローブに実際の配置（account.colo / gate.colo）がありません", {
        account_colo: accountColo ?? null,
        gate_colo: gateColo ?? null,
      });
    }
    if (window !== null && role !== null) {
      const key = `${window}:${role}`;
      if (!conditions.has(key)) conditions.set(key, []);
      conditions.get(key).push({
        at: iso(atMs),
        p95,
        pairs,
        colos: {
          edge: placement?.edge?.colo ?? null,
          account: accountColo ?? null,
          gate: gateColo ?? null,
        },
      });
    }
    results.push({
      at: iso(atMs),
      jst_hour: hour,
      window,
      role,
      load,
      pairs,
      p95_ms: p95,
      colos: {
        edge: placement?.edge?.colo ?? null,
        account: accountColo ?? null,
        gate: gateColo ?? null,
      },
    });
  }
  for (const window of ["morning", "night"]) {
    for (const role of ["alone", "load"]) {
      const key = `${window}:${role}`;
      if (!conditions.has(key) || conditions.get(key).length === 0) {
        check.fail(`missing_p95_condition:${key}`, `${window} の ${role} 条件の認可プローブがありません`);
      }
    }
  }
  check.metrics = {
    criteria: {
      alone_p95_ms: criteria.alone,
      load_p95_ms: criteria.load,
      pairs: criteria.pairs,
      load: criteria.loadConcurrency,
      path: criteria.path,
    },
    probes: probes.length,
    conditions: Object.fromEntries([...conditions.entries()].map(([key, value]) => [key, value])),
    results,
  };
  return check;
}

// ---------------------------------------------------------------------------
// Top-level evaluation

export function evaluateBundle(bundle) {
  const ctx = createContext(bundle);
  const { check: evidenceCheck, evidence } = evaluateEvidence(bundle, ctx);
  const checks = [evidenceCheck];
  const automation = isObject(bundle?.automation) ? bundle.automation : {};
  const ingestion = isObject(bundle?.ingestion) ? bundle.ingestion : {};
  checks.push(evaluateCronWorkflows(automation, ctx));
  checks.push(evaluateTasks(automation, ctx));
  checks.push(evaluateStreams(automation, ctx));
  checks.push(evaluateStopRecovery(automation, ctx));
  checks.push(evaluateDeliveryPipeline(ingestion, ctx));
  checks.push(evaluateLoadsAndScenarios(ingestion, ctx));
  checks.push(evaluateEmptyIdle(ingestion, ctx));
  checks.push(evaluateCostLimitsBudget(bundle, ctx));
  checks.push(evaluateCostStops(bundle, ctx));
  checks.push(evaluateCostUsageBilling(bundle, ctx));
  checks.push(evaluateTeardown(bundle, ctx));
  checks.push(evaluateManagement(bundle, ctx));
  checks.push(evaluateP95(bundle, ctx, evidence));

  if (ctx.summary.retries_observed < 1) {
    const retryCheck = new Check("automation.retry_evidence", "再試行の観測記録");
    retryCheck.fail("missing_retry_evidence", "再試行の観測記録がありません（Workflow 試行・Task retry・Pipe retry のいずれか）");
    checks.push(retryCheck);
  } else {
    const retryCheck = new Check("automation.retry_evidence", "再試行の観測記録");
    retryCheck.metrics = { retries_observed: ctx.summary.retries_observed };
    checks.push(retryCheck);
  }

  const checkResults = checks.map((check) => (check instanceof Check ? check.result() : check));
  const failures = checkResults.flatMap((check) => arr(check.failures).map((failure) => ({ check: check.id, ...failure })));
  const passedAll = failures.length === 0;
  const verdict = passedAll ? (evidence === "measured" ? "PASS" : "REHEARSAL_PASS") : "FAIL";
  const productionEligible = verdict === "PASS";
  const evidenceNote = evidence === "measured"
    ? "Operator-provided measured capture. This tool reads local files and does not contact Cloudflare."
    : "SYNTHETIC rehearsal only. It validates the verifier and failure detection, and is NOT production evidence.";
  const billingRaw = bundle?.cost?.billing;
  const billingBasis = isObject(billingRaw) ? normState(billingRaw.basis).toLowerCase() || null : null;
  const tail = isObject(bundle?.telemetry?.tail) ? bundle.telemetry.tail : null;
  return {
    schema: REPORT_SCHEMA,
    input_schema: schemaOf(bundle),
    evidence,
    provenance: bundle?.provenance ?? null,
    label: bundle?.label ?? null,
    window: {
      start: ctx.windowStart === null ? null : iso(ctx.windowStart),
      end: ctx.windowEnd === null ? null : iso(ctx.windowEnd),
    },
    verdict,
    production_eligible: productionEligible,
    evidence_note: evidenceNote,
    summary: {
      ...ctx.summary,
      checks_total: checkResults.length,
      checks_failed: checkResults.filter((check) => check.status !== "PASS").length,
      failures_total: failures.length,
    },
    billing: {
      basis: billingBasis,
      provisional: billingBasis === "estimated",
      additional_usd: isObject(billingRaw) ? numeric(billingRaw.additional_usd) : null,
      limit_usd: isObject(billingRaw)
        ? billingRaw.limit_usd === undefined
          ? 3
          : numeric(billingRaw.limit_usd)
        : null,
    },
    telemetry: isObject(tail)
      ? {
          events: numeric(tail.events),
          events_without_cpu_time: numeric(tail.events_without_cpu_time),
          outcomes: isObject(tail.outcomes) ? tail.outcomes : {},
          exceptions: arr(tail.exceptions).length,
          logs: isObject(tail.logs) ? tail.logs : {},
        }
      : null,
    checks: checkResults,
    failures,
  };
}

function schemaOf(bundle) {
  return isObject(bundle) && typeof bundle.schema === "string" ? bundle.schema : null;
}

function createContext(bundle) {
  const windowStart = toMs(bundle?.window?.start);
  const windowEnd = toMs(bundle?.window?.end);
  const capturedAt = toMs(bundle?.captured_at);
  const validWindow = windowStart !== null && windowEnd !== null && windowEnd > windowStart;
  return {
    bundle: isObject(bundle) ? bundle : {},
    windowStart,
    windowEnd,
    capturedAt,
    validWindow,
    summary: {
      unexplained_missing: 0,
      unexplained_duplicates: 0,
      double_apply: 0,
      retries_observed: 0,
      empty_start_violations: 0,
      stop_recovery_failures: 0,
      unexplained_failures: 0,
    },
  };
}

// ---------------------------------------------------------------------------
// Collection from local capture directories

function mergeDeep(target, source) {
  if (!isObject(source)) return cloneValue(source);
  const output = isObject(target) ? { ...target } : {};
  for (const [key, value] of Object.entries(source)) {
    output[key] = isObject(value) && isObject(output[key]) ? mergeDeep(output[key], value) : cloneValue(value);
  }
  return output;
}

function parseJsonFile(file) {
  try {
    return JSON.parse(readFileSync(file, "utf8"));
  } catch (error) {
    throw Error(`cannot read JSON ${basename(file)}: ${String(error.message ?? error)}`);
  }
}

function extractJsonObjects(text) {
  const objects = [];
  let depth = 0;
  let start = -1;
  let inString = false;
  let escaped = false;
  for (let index = 0; index < text.length; index++) {
    const char = text[index];
    if (inString) {
      if (escaped) escaped = false;
      else if (char === "\\") escaped = true;
      else if (char === '"') inString = false;
      continue;
    }
    if (char === '"') {
      inString = true;
      continue;
    }
    if (char === "{") {
      if (depth === 0) start = index;
      depth++;
    } else if (char === "}") {
      depth--;
      if (depth === 0 && start >= 0) {
        const candidate = text.slice(start, index + 1);
        try {
          objects.push(JSON.parse(candidate));
        } catch {
          // Ignore malformed tail fragments.
        }
        start = -1;
      }
      if (depth < 0) depth = 0;
    }
  }
  return objects;
}

function summarizeTail(files) {
  const summary = {
    source_files: files.map((file) => basename(file)),
    events: 0,
    events_without_cpu_time: 0,
    outcomes: {},
    exceptions: [],
    logs: {
      gc_completed: 0,
      gc_deferred: 0,
      pipe_audit_deferred: 0,
      task_audit_deferred: 0,
      warehouse_stop_failed: 0,
      instance_stop_report_failed: 0,
      other_warnings: 0,
    },
  };
  for (const file of files) {
    const text = readFileSync(file, "utf8");
    const events = extractJsonObjects(text);
    for (const event of events) {
      if (!isObject(event)) continue;
      summary.events++;
      const outcome = event.outcome ?? "?";
      summary.outcomes[outcome] = (summary.outcomes[outcome] ?? 0) + 1;
      if (event.cpuTime === null || event.cpuTime === undefined) summary.events_without_cpu_time++;
      if (Array.isArray(event.exceptions)) {
        for (const exception of event.exceptions) {
          summary.exceptions.push({
            name: exception?.name ?? null,
            message: String(exception?.message ?? "").slice(0, 200),
          });
        }
      }
      const logTexts = [];
      const logs = event.logs;
      if (Array.isArray(logs)) {
        for (const log of logs) {
          if (isObject(log)) logTexts.push(JSON.stringify(log.message ?? log));
          else logTexts.push(String(log));
        }
      } else if (isObject(logs)) {
        for (const value of Object.values(logs)) logTexts.push(JSON.stringify(value));
      }
      for (const text of logTexts) {
        if (text.includes("GC completed")) summary.logs.gc_completed++;
        if (text.includes("GC deferred")) summary.logs.gc_deferred++;
        if (text.includes("pipe_audit_deferred")) summary.logs.pipe_audit_deferred++;
        if (text.includes("task_audit_deferred")) summary.logs.task_audit_deferred++;
        if (text.includes("warehouse_stop_failed")) summary.logs.warehouse_stop_failed++;
        if (text.includes("instance_stop_report_failed")) summary.logs.instance_stop_report_failed++;
        if (text.includes("warn") && !text.includes("GC deferred")) summary.logs.other_warnings++;
      }
    }
  }
  return summary;
}

export function collectBundle(inputDir, options = {}) {
  const dir = resolve(inputDir);
  if (!existsSync(dir) || !statSync(dir).isDirectory()) {
    throw Error(`input directory does not exist: ${inputDir}`);
  }
  let bundle = { schema: SCHEMA };
  for (const baseName of ["bundle.json", "observation.json"]) {
    const file = join(dir, baseName);
    if (existsSync(file)) {
      const base = parseJsonFile(file);
      const nested = isObject(base) && isObject(base.bundle) ? base.bundle : base;
      bundle = mergeDeep(bundle, nested);
      break;
    }
  }
  const metaFile = join(dir, "meta.json");
  if (existsSync(metaFile)) {
    const meta = parseJsonFile(metaFile);
    if (!isObject(meta)) throw Error("meta.json must contain an object");
    bundle = mergeDeep(bundle, meta);
  }
  if (options.provenance !== undefined) {
    if (!["measured", "synthetic"].includes(options.provenance)) {
      throw Error("--provenance must be measured or synthetic");
    }
    if (bundle.provenance !== undefined && bundle.provenance !== options.provenance) {
      throw Error(`provenance conflict: meta=${bundle.provenance}, option=${options.provenance}`);
    }
    bundle.provenance = options.provenance;
  }
  if (!nonEmpty(bundle.provenance)) {
    throw Error("provenance is required: provide meta.json or --provenance measured|synthetic");
  }
  if (options.label !== undefined) bundle.label = options.label;
  if (bundle.schema !== undefined && bundle.schema !== SCHEMA) {
    throw Error(`unsupported schema: ${bundle.schema}`);
  }
  bundle.schema = SCHEMA;

  const ignored = [];
  const files = readdirSync(dir).filter((name) => !name.startsWith(".") && statSync(join(dir, name)).isFile());
  const sectionFiles = {
    "automation.json": "automation",
    "ingestion.json": "ingestion",
    "cost.json": "cost",
    "p95.json": "p95",
    "management.json": "management",
    "telemetry.json": "telemetry",
  };
  for (const name of files) {
    const file = join(dir, name);
    if (baseSkip(name)) continue;
    if (sectionFiles[name]) {
      const value = parseJsonFile(file);
      if (!isObject(value)) throw Error(`${name} must contain an object`);
      bundle[sectionFiles[name]] = mergeDeep(bundle[sectionFiles[name]], value);
      continue;
    }
    if (name === "tasks.json") {
      const value = parseJsonFile(file);
      if (!isObject(value)) throw Error("tasks.json must contain an object");
      bundle.automation = mergeDeep(bundle.automation, { tasks: value });
      continue;
    }
    if (name === "streams.json") {
      const value = parseJsonFile(file);
      bundle.automation = mergeDeep(bundle.automation, { tasks: { streams: value } });
      continue;
    }
    if (name === "task-history.json") {
      const parsed = parseJsonFile(file);
      const value = sqlResultToObjects(parsed) ?? parsed;
      if (!Array.isArray(value)) throw Error("task-history.json must be a SQL result or an array");
      bundle.automation = mergeDeep(bundle.automation, { tasks: { history: value } });
      continue;
    }
    if (name === "load-history.json") {
      const parsed = parseJsonFile(file);
      const value = sqlResultToObjects(parsed) ?? parsed;
      if (!Array.isArray(value)) throw Error("load-history.json must be a SQL result or an array");
      bundle.ingestion = mergeDeep(bundle.ingestion, { load_history: value });
      continue;
    }
    if (name === "pipes.json") {
      const value = sqlResultToObjects(parseJsonFile(file)) ?? parseJsonFile(file);
      bundle.ingestion = mergeDeep(bundle.ingestion, { pipes_state: value });
      continue;
    }
    if (name === "deliveries.json") {
      bundle.ingestion = mergeDeep(bundle.ingestion, { deliveries: parseJsonFile(file) });
      continue;
    }
    if (name === "r2-objects.json") {
      bundle.ingestion = mergeDeep(bundle.ingestion, { r2_objects: parseJsonFile(file) });
      continue;
    }
    if (name === "pipe-runs.json") {
      bundle.ingestion = mergeDeep(bundle.ingestion, { pipe_runs: parseJsonFile(file) });
      continue;
    }
    if (name === "ingestion-outputs.json") {
      bundle.ingestion = mergeDeep(bundle.ingestion, { outputs: parseJsonFile(file) });
      continue;
    }
    if (name === "expected-ingestion-outputs.json") {
      bundle.ingestion = mergeDeep(bundle.ingestion, { expected_outputs: parseJsonFile(file) });
      continue;
    }
    if (name === "ingestion-scenarios.json") {
      bundle.ingestion = mergeDeep(bundle.ingestion, { scenarios: parseJsonFile(file) });
      continue;
    }
    if (name === "empty-idle.json") {
      bundle.ingestion = mergeDeep(bundle.ingestion, { empty_idle: parseJsonFile(file) });
      continue;
    }
    if (/^limits(?:-[a-z0-9_]+)?\.json$/i.test(name)) {
      const value = parseJsonFile(file);
      const rawSnapshots = Array.isArray(value)
        ? value
        : Array.isArray(value?.limits)
          ? value.limits
          : [value];
      for (const raw of rawSnapshots) {
        const phase =
          isObject(raw) && typeof raw.phase === "string"
            ? raw.phase
            : name.toLowerCase() === "limits.json"
              ? "capture"
              : name.replace(/^limits-/i, "").replace(/\.json$/i, "");
        const at = isObject(raw) ? raw.at ?? raw.captured_at ?? null : null;
        const sqlResult = isObject(raw) && Array.isArray(raw.columns) && Array.isArray(raw.rows);
        const payload = isObject(raw) && raw.result !== undefined
          ? raw.result
          : sqlResult
            ? raw
            : isObject(raw) && raw.rows !== undefined
              ? raw.rows
              : raw;
        bundle.cost = mergeDeep(bundle.cost, {
          limits: [
            ...arr(bundle.cost?.limits),
            { phase, at, result: payload },
          ],
        });
      }
      continue;
    }
    if (/^budget(?:-[a-z0-9_]+)?\.json$/i.test(name)) {
      const value = parseJsonFile(file);
      const rawSnapshots = Array.isArray(value) ? value : [value];
      for (const raw of rawSnapshots) {
        const phase =
          isObject(raw) && typeof raw.phase === "string"
            ? raw.phase
            : name.toLowerCase() === "budget.json"
              ? "capture"
              : name.replace(/^budget-/i, "").replace(/\.json$/i, "");
        const at = isObject(raw) ? raw.at ?? null : null;
        const status = isObject(raw) && raw.status !== undefined ? raw.status : raw;
        bundle.cost = mergeDeep(bundle.cost, {
          budget: [...arr(bundle.cost?.budget), { phase, at, status }],
        });
      }
      continue;
    }
    if (name === "billing.json") {
      bundle.cost = mergeDeep(bundle.cost, { billing: parseJsonFile(file) });
      continue;
    }
    if (name === "usage-reconciliation.json") {
      bundle.cost = mergeDeep(bundle.cost, { usage_reconciliation: parseJsonFile(file) });
      continue;
    }
    if (name === "stops.json" || name === "cost-stops.json") {
      bundle.cost = mergeDeep(bundle.cost, { stops: parseJsonFile(file) });
      continue;
    }
    if (name === "teardown.json") {
      bundle.cost = mergeDeep(bundle.cost, { teardown: parseJsonFile(file) });
      continue;
    }
    if (/^tail.*\.jsonl$/i.test(name)) {
      continue; // handled below as a group
    }
    if (/^probe.*\.json$/i.test(name) || /authz.*\.json$/i.test(name)) {
      const value = parseJsonFile(file);
      const probes = Array.isArray(value?.probes) ? value.probes : [value];
      bundle.p95 = mergeDeep(bundle.p95, {
        probes: [...arr(bundle.p95?.probes), ...probes],
      });
      continue;
    }
    if (name === "meta.json" || name === "bundle.json" || name === "observation.json") continue;
    ignored.push(name);
  }

  const probesDir = join(dir, "probes");
  if (existsSync(probesDir) && statSync(probesDir).isDirectory()) {
    for (const name of readdirSync(probesDir).filter((entry) => entry.endsWith(".json")).sort()) {
      const value = parseJsonFile(join(probesDir, name));
      const probes = Array.isArray(value?.probes) ? value.probes : [value];
      bundle.p95 = mergeDeep(bundle.p95, {
        probes: [...arr(bundle.p95?.probes), ...probes],
      });
    }
  }
  const tailFiles = files.filter((name) => /^tail.*\.jsonl$/i.test(name)).sort().map((name) => join(dir, name));
  if (tailFiles.length > 0) {
    bundle.telemetry = mergeDeep(bundle.telemetry, { tail: summarizeTail(tailFiles) });
  }

  // Remove empty collection placeholders that were only used for merging.
  if (isObject(bundle.cost)) {
    for (const key of Object.keys(bundle.cost)) {
      if (bundle.cost[key] === undefined) delete bundle.cost[key];
    }
    const phaseRank = (phase) => {
      const name = normalizePhase(phase);
      if (["start", "initial", "begin", "pre", "before"].includes(name)) return 0;
      if (["after_stop", "after_stop_halted"].includes(name)) return 1;
      if (["end", "final", "before_teardown", "pre_teardown", "after"].includes(name)) return 2;
      return 1;
    };
    const stableSortByPhase = (items) =>
      items
        .map((item, index) => ({ item, index }))
        .sort((left, right) => {
          const diff = phaseRank(left.item?.phase) - phaseRank(right.item?.phase);
          return diff !== 0 ? diff : left.index - right.index;
        })
        .map(({ item }) => item);
    if (Array.isArray(bundle.cost.limits)) bundle.cost.limits = stableSortByPhase(bundle.cost.limits);
    if (Array.isArray(bundle.cost.budget)) bundle.cost.budget = stableSortByPhase(bundle.cost.budget);
  }
  return {
    bundle,
    ignored,
    summary: {
      schema: bundle.schema,
      provenance: bundle.provenance,
      label: bundle.label ?? null,
      files_seen: files.length,
      ignored_files: ignored,
      sections: Object.fromEntries(
        ["automation", "ingestion", "cost", "p95", "management", "telemetry"]
          .filter((section) => bundle[section] !== undefined)
          .map((section) => [section, true]),
      ),
    },
  };
}

function baseSkip(name) {
  return name === "meta.json" || name === "bundle.json" || name === "observation.json";
}

// ---------------------------------------------------------------------------
// Rehearsal of the verifier itself

export function rehearseObserve() {
  const cases = [];
  const baseline = makeSyntheticBundle();
  const baselineReport = evaluateBundle(baseline);
  const baselineOk =
    baselineReport.verdict === "REHEARSAL_PASS" &&
    baselineReport.evidence === "synthetic" &&
    baselineReport.production_eligible === false &&
    baselineReport.failures.length === 0;
  cases.push({
    name: "synthetic_baseline",
    description: "Complete synthetic baseline must be REHEARSAL_PASS with production_eligible=false",
    expected: "REHEARSAL_PASS (production_eligible=false)",
    actual_verdict: baselineReport.verdict,
    production_eligible: baselineReport.production_eligible,
    ok: baselineOk,
    failures: baselineReport.failures.map((failure) => failure.code),
  });
  const measuredFixture = makeMeasuredBundle();
  const measuredReport = evaluateBundle(measuredFixture);
  cases.push({
    name: "fixture_modeling_measured_shape",
    description: "Synthetic fixture that models a complete 24h measured-shaped capture; still fixture data, not a real measurement",
    expected: "PASS (production_eligible=true) for verifier logic only",
    actual_verdict: measuredReport.verdict,
    production_eligible: measuredReport.production_eligible,
    ok: measuredReport.verdict === "PASS" && measuredReport.production_eligible === true,
    failures: measuredReport.failures.map((failure) => failure.code),
  });
  for (const variant of makeFailureVariants()) {
    const report = evaluateBundle(variant.build());
    const matched = report.failures.some(
      (failure) => failure.code === variant.expectedFailure || failure.code.startsWith(`${variant.expectedFailure}:`),
    );
    cases.push({
      name: variant.name,
      description: variant.description,
      expected: `FAIL (${variant.expectedFailure})`,
      actual_verdict: report.verdict,
      expected_failure: variant.expectedFailure,
      actual_failures: [...new Set(report.failures.map((failure) => failure.code))],
      ok: report.verdict === "FAIL" && report.production_eligible === false && matched,
    });
  }
  return {
    schema: REHEARSAL_SCHEMA,
    evidence: "synthetic",
    note: "Synthetic fixtures only. This rehearses the verifier and its failure detection. It does not operate production and is not measured evidence.",
    passed: cases.every((item) => item.ok),
    total: cases.length,
    failed: cases.filter((item) => !item.ok).map((item) => item.name),
    cases,
  };
}

// ---------------------------------------------------------------------------
// CLI

function parseArgs(argv) {
  const [command, ...rest] = argv;
  const options = { _: [] };
  for (let index = 0; index < rest.length; index++) {
    const arg = rest[index];
    if (arg.startsWith("--")) {
      const key = arg.slice(2);
      const next = rest[index + 1];
      if (next === undefined || next.startsWith("--")) {
        options[key] = true;
      } else {
        options[key] = next;
        index++;
      }
    } else {
      options._.push(arg);
    }
  }
  return { command, options };
}

function writeJson(path, value) {
  if (path === undefined) return;
  if (path === "-") {
    process.stdout.write(`${JSON.stringify(value, null, 2)}\n`);
    return;
  }
  const resolved = resolve(path);
  mkdirSync(dirname(resolved), { recursive: true });
  writeFileSync(resolved, `${JSON.stringify(value, null, 2)}\n`);
}

function usageText() {
  return [
    "usage:",
    "  node scripts/stage3b-observe.mjs verify --bundle <bundle.json> [--out <report.json>]",
    "  node scripts/stage3b-observe.mjs collect --input <capture-dir> --out <bundle.json> [--provenance measured|synthetic] [--label LABEL]",
    "  node scripts/stage3b-observe.mjs rehearse [--out <report.json>]",
  ].join("\n");
}

export function main(argv = process.argv.slice(2), io = { stdout: process.stdout, stderr: process.stderr }) {
  const { command, options } = parseArgs(argv);
  try {
    if (command === "verify") {
      const bundlePath = options.bundle;
      if (!nonEmpty(bundlePath)) {
        io.stderr.write(`${usageText()}\n`);
        return 2;
      }
      let raw;
      if (bundlePath === "-") raw = readFileSync(0, "utf8");
      else raw = readFileSync(resolve(bundlePath), "utf8");
      const bundle = JSON.parse(raw);
      const report = evaluateBundle(bundle);
      writeJson(options.out, report);
      if (options.out === undefined) io.stdout.write(`${JSON.stringify(report, null, 2)}\n`);
      else io.stdout.write(`${JSON.stringify({ verdict: report.verdict, production_eligible: report.production_eligible, failures: report.failures.length, out: resolve(options.out) })}\n`);
      return report.verdict === "PASS" || report.verdict === "REHEARSAL_PASS" ? 0 : 1;
    }
    if (command === "collect") {
      if (!nonEmpty(options.input) || !nonEmpty(options.out)) {
        io.stderr.write(`${usageText()}\n`);
        return 2;
      }
      const result = collectBundle(options.input, {
        provenance: options.provenance,
        label: options.label,
      });
      writeJson(options.out, result.bundle);
      io.stdout.write(`${JSON.stringify({ out: resolve(options.out), ...result.summary })}\n`);
      return 0;
    }
    if (command === "rehearse") {
      const report = rehearseObserve();
      writeJson(options.out, report);
      if (options.out === undefined) io.stdout.write(`${JSON.stringify(report, null, 2)}\n`);
      else io.stdout.write(`${JSON.stringify({ passed: report.passed, total: report.total, failed: report.failed, out: resolve(options.out) })}\n`);
      return report.passed ? 0 : 1;
    }
    if (command === "help" || command === "--help" || command === "-h") {
      io.stdout.write(`${usageText()}\n`);
      return 0;
    }
    io.stderr.write(`${usageText()}\n`);
    return 2;
  } catch (error) {
    io.stderr.write(`stage3b-observe: ${String(error.message ?? error)}\n`);
    return 2;
  }
}

const isMain = process.argv[1] !== undefined && resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  process.exitCode = main();
}

export { makeSyntheticBundle, makeMeasuredBundle, makeFailureVariants };
