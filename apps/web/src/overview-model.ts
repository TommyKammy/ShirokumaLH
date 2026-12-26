import { literal, quote } from "./client";
import type { Session } from "./shared";
import { formatTimestamp, timestampMs } from "./time";

export { formatTimestamp, timestampMs };

export type Row = Record<string, unknown>;
export type OperationKind = "TASK" | "PIPE";
export type OperationAction = "RESUME" | "SUSPEND";
export type TimestampValue = string | number | null;

export const TASKS_SQL = "SHOW TASKS IN ACCOUNT";
export const PIPES_SQL = "SHOW PIPES IN ACCOUNT";
export const LIMITS_SQL = "SHOW LIMITS";
export const ACCOUNT_CHECK_SQL =
  "SELECT CURRENT_ACCOUNT() AS ACCOUNT_NAME, CURRENT_USER() AS USER_NAME, CURRENT_ROLE() AS ROLE_NAME";

export interface AccountItem {
  key: string;
  kind: OperationKind;
  name: string;
  database: string;
  schema: string;
  displayName: string;
  qualified: string;
  owner: string | null;
  state: string;
  started: boolean;
  suspended: boolean;
  nextScheduledTime: TimestampValue;
  lastState: string | null;
  lastScheduledTime: TimestampValue;
  lastErrorCode: string | null;
  canOperate: boolean;
  cloneSource: string | null;
  taskId: string | null;
}

export interface OperationSummary {
  total: number;
  running: number;
  stopped: number;
  success: number;
  failed: number;
  skipped: number;
  other: number;
  latestSuccessTime: TimestampValue;
}

export interface LimitRow {
  name: string;
  limit: number | null;
  used: number | null;
  unit: string;
}

export type LimitStatus = "within" | "reached" | "unbounded";

export interface LimitSummary {
  status: LimitStatus;
  primary: { row: LimitRow; ratio: number } | null;
  capped: number;
}

export interface WarehouseReadiness {
  allowed: boolean;
  stopped: boolean;
  autoResume: boolean;
  needsResume: boolean;
  resumeSql: string | null;
  reason: string | null;
  note: string;
}

export const LIMIT_LABELS: Record<string, string> = {
  running_instances: "同時起動インスタンス",
  daily_run_time: "日次実行時間",
  storage: "保存量",
  quarantined_storage: "隔離保存量",
  oldest_unsettled_operation: "最古の未決着操作",
  warm_pool: "待機プール",
};

export const LIMIT_ORDER = [
  "running_instances",
  "daily_run_time",
  "storage",
  "quarantined_storage",
  "oldest_unsettled_operation",
  "warm_pool",
];

function requiredText(row: Row, key: string, source: string) {
  const value = row[key];
  if (typeof value !== "string" || !value.trim()) {
    throw new Error(source + " の " + key + " 列を確認できません。");
  }
  return value;
}

function optionalText(value: unknown) {
  if (value == null) return null;
  const text = String(value).trim();
  return text ? text : null;
}

function timestampValue(value: unknown): TimestampValue {
  if (value == null) return null;
  if (typeof value === "string") return value || null;
  if (typeof value === "number" || typeof value === "bigint") return String(value);
  const text = String(value).trim();
  return text ? text : null;
}

function booleanValue(value: unknown) {
  if (typeof value === "boolean") return value;
  if (typeof value === "number") return value !== 0;
  if (typeof value === "string") {
    const normalized = value.trim().toLowerCase();
    return (
      normalized === "true" ||
      normalized === "1" ||
      normalized === "t" ||
      normalized === "y" ||
      normalized === "yes"
    );
  }
  return false;
}

function numberValue(value: unknown): number | null {
  if (value == null || value === "") return null;
  const number = typeof value === "number" ? value : Number(value);
  return Number.isFinite(number) && number >= 0 ? number : null;
}

const taskIdPattern = /^[0-9a-f]{32}$/;

function optionalTaskId(row: Row, source: string) {
  const raw = row.task_id;
  if (raw == null) return null;
  if (typeof raw !== "string") {
    throw new Error(source + " の task_id 列を確認できません。");
  }
  const text = raw.trim().toLowerCase();
  if (!text) return null;
  if (!taskIdPattern.test(text)) {
    throw new Error(source + " の task_id 列が固定長の16進文字列ではありません。");
  }
  return text;
}

export function parseOperationRows(kind: OperationKind, rows: Row[]): AccountItem[] {
  const source = kind === "TASK" ? TASKS_SQL : PIPES_SQL;
  return rows.map((row) => {
    const name = requiredText(row, "name", source);
    const database = requiredText(row, "database_name", source);
    const schema = requiredText(row, "schema_name", source);
    const state = requiredText(row, "state", source).toUpperCase();
    const qualified = [database, schema, name].map(quote).join(".");
    const lastState = optionalText(row.last_state);
    return {
      key: kind + ":" + qualified,
      kind,
      name,
      database,
      schema,
      displayName: [database, schema, name].join("."),
      qualified,
      owner: optionalText(row.owner),
      state,
      started: state === "STARTED",
      suspended: state === "SUSPENDED",
      nextScheduledTime: timestampValue(row.next_scheduled_time),
      lastState: lastState ? lastState.toUpperCase() : null,
      lastScheduledTime: timestampValue(row.last_scheduled_time),
      lastErrorCode: optionalText(row.last_error_code),
      canOperate: booleanValue(row.can_operate),
      cloneSource: optionalText(row.clone_source),
      taskId: kind === "TASK" ? optionalTaskId(row, source) : null,
    };
  });
}

export function summarizeOperations(items: AccountItem[]): OperationSummary {
  let running = 0;
  let stopped = 0;
  let success = 0;
  let failed = 0;
  let skipped = 0;
  let other = 0;
  let latestSuccessTime: TimestampValue = null;
  let latestSuccessMs = -Infinity;
  for (const item of items) {
    if (item.state === "STARTED") running++;
    else if (item.state === "SUSPENDED") stopped++;
    const last = item.lastState ?? "";
    if (last === "SUCCEEDED" || last === "SUCCESS") {
      success++;
      const ms = timestampMs(item.lastScheduledTime);
      if (ms !== null && (latestSuccessTime === null || ms > latestSuccessMs)) {
        latestSuccessMs = ms;
        latestSuccessTime = item.lastScheduledTime;
      } else if (latestSuccessTime === null) {
        latestSuccessTime = item.lastScheduledTime;
      }
    } else if (last === "FAILED" || last === "FAIL") failed++;
    else if (last === "SKIPPED") skipped++;
    else if (last) other++;
  }
  return {
    total: items.length,
    running,
    stopped,
    success,
    failed,
    skipped,
    other,
    latestSuccessTime,
  };
}

export function nextOperationAction(item: AccountItem): OperationAction | null {
  if (item.state === "STARTED") return "SUSPEND";
  if (item.state === "SUSPENDED") return "RESUME";
  return null;
}

export function operationSql(item: AccountItem, action: OperationAction) {
  if (item.kind === "TASK") {
    return "ALTER TASK " + item.qualified + " " + action;
  }
  return (
    "ALTER PIPE " +
    item.qualified +
    " SET PIPE_EXECUTION_PAUSED = " +
    (action === "SUSPEND" ? "TRUE" : "FALSE")
  );
}

export function taskHistorySql(item: AccountItem) {
  const taskId = item.taskId?.trim().toLowerCase() ?? "";
  if (!taskIdPattern.test(taskId)) {
    throw new Error("Task ID を確認できないため実行履歴を照会できません。");
  }
  return (
    "SELECT NAME, DATABASE_NAME, SCHEMA_NAME, RUN_ID, SCHEDULED_TIME, STATE, ERROR_CODE, TASK_ID " +
    "FROM TABLE(INFORMATION_SCHEMA.TASK_HISTORY()) " +
    "WHERE DATABASE_NAME = " +
    literal(item.database) +
    " AND SCHEMA_NAME = " +
    literal(item.schema) +
    " AND NAME = " +
    literal(item.name) +
    " AND TASK_ID = " +
    literal(taskId) +
    " ORDER BY SCHEDULED_TIME DESC LIMIT 50"
  );
}

export function parseLimits(rows: Row[]): LimitRow[] {
  const parsed = rows.map((row) => {
    const name = requiredText(row, "name", LIMITS_SQL);
    return {
      name,
      limit: numberValue(row.limit),
      used: numberValue(row.used),
      unit: optionalText(row.unit) ?? "",
    };
  });
  const rank = new Map(LIMIT_ORDER.map((name, index) => [name, index]));
  return parsed.sort(
    (a, b) => (rank.get(a.name) ?? LIMIT_ORDER.length) - (rank.get(b.name) ?? LIMIT_ORDER.length),
  );
}

export function canViewLimits(session: Pick<Session, "active_roles">) {
  return session.active_roles.includes("ACCOUNTADMIN");
}

export function limitStatus(limits: LimitRow[]): LimitStatus {
  if (
    limits.some(
      (row) => row.limit !== null && row.limit > 0 && row.used !== null && row.used >= row.limit,
    )
  ) {
    return "reached";
  }
  if (limits.some((row) => row.limit !== null && row.limit > 0)) return "within";
  return "unbounded";
}

export function summarizeLimits(limits: LimitRow[]): LimitSummary {
  const capped = limits
    .filter((row) => row.limit !== null && row.limit > 0 && row.used !== null)
    .map((row) => ({ row, ratio: (row.used as number) / (row.limit as number) }));
  capped.sort((a, b) => b.ratio - a.ratio);
  return {
    status: limitStatus(limits),
    primary: capped[0] ?? null,
    capped: capped.length,
  };
}

export function limitRowRatio(row: LimitRow): number | null {
  if (row.limit === null || row.limit <= 0 || row.used === null) return null;
  return row.used / row.limit;
}

export function formatPercent(ratio: number | null) {
  if (ratio === null || !Number.isFinite(ratio)) return "—";
  return (ratio * 100).toFixed(1) + "%";
}

export function formatDuration(seconds: number) {
  const whole = Math.max(0, Math.floor(seconds));
  const parts = [
    Math.floor(whole / 3600) + " 時間",
    (Math.floor(whole / 60) % 60) + " 分",
    (whole % 60) + " 秒",
  ];
  return parts.slice(whole >= 3600 ? 0 : whole >= 60 ? 1 : 2).join(" ");
}

export function formatBytes(value: number) {
  if (!Number.isFinite(value) || value < 0) return "—";
  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  let amount = value;
  let index = 0;
  while (amount >= 1024 && index < units.length - 1) {
    amount /= 1024;
    index++;
  }
  const text =
    index === 0
      ? Math.round(amount).toLocaleString("ja-JP")
      : amount.toLocaleString("ja-JP", { maximumFractionDigits: 1 });
  return text + " " + units[index];
}

export function formatLimitValue(value: number | null, unit: string, name = "") {
  if (value === null) return "—";
  if (unit === "bytes") return formatBytes(value);
  if (unit === "seconds") {
    return name === "oldest_unsettled_operation"
      ? formatDuration(value)
      : value.toLocaleString("ja-JP") + " 秒";
  }
  if (unit === "instances") return value.toLocaleString("ja-JP") + " 台";
  return value.toLocaleString("ja-JP") + (unit ? " " + unit : "");
}

export function limitLabel(name: string) {
  return LIMIT_LABELS[name] ?? name;
}

export function stateLabel(state: string) {
  if (state === "STARTED") return "稼働中";
  if (state === "SUSPENDED") return "停止中";
  return state || "不明";
}

export function lastStateLabel(state: string | null) {
  if (!state) return "記録なし";
  if (state === "SUCCEEDED" || state === "SUCCESS") return "成功";
  if (state === "FAILED" || state === "FAIL") return "失敗";
  if (state === "SKIPPED") return "スキップ";
  if (state === "RUNNING") return "実行中";
  if (state === "CANCELLED") return "中断";
  return state;
}

export interface RunTrendDay {
  date: string;
  label: string;
  previousDate: string;
  previousLabel: string;
  current: number;
  previous: number;
  diff: number;
}

export interface RunTrend {
  todayUtc: string;
  firstUtc: string;
  days: RunTrendDay[];
  max: number;
  totalCurrent: number;
  totalPrevious: number;
  hasRecords: boolean;
}

function validUtcDate(text: string) {
  if (!/^\d{4}-\d{2}-\d{2}$/.test(text)) return false;
  const [year, month, day] = text.split("-").map(Number) as [number, number, number];
  const date = new Date(Date.UTC(year, month - 1, day));
  return (
    date.getUTCFullYear() === year &&
    date.getUTCMonth() === month - 1 &&
    date.getUTCDate() === day
  );
}

export function assertRunCountsColumn(columns: string[], source: string) {
  if (!columns.some((column) => column.toLowerCase() === "run_counts_utc")) {
    throw new Error(source + " に実行件数の集計列（run_counts_utc）がありません。");
  }
}

export function parseRunCountsRows(rows: Row[], source: string) {
  const counts = new Map<string, number>();
  for (const row of rows) {
    if (!Object.prototype.hasOwnProperty.call(row, "run_counts_utc")) {
      throw new Error(source + " に実行件数の集計列（run_counts_utc）がありません。");
    }
    const raw = row.run_counts_utc;
    if (typeof raw !== "string") {
      throw new Error(source + " の実行件数（run_counts_utc）を読み取れません。");
    }
    let parsed: unknown;
    try {
      parsed = JSON.parse(raw);
    } catch {
      throw new Error(source + " の実行件数（run_counts_utc）が JSON として不正です。");
    }
    if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
      throw new Error(source + " の実行件数（run_counts_utc）が日付ごとの JSON オブジェクトではありません。");
    }
    for (const [day, value] of Object.entries(parsed as Record<string, unknown>)) {
      if (!validUtcDate(day)) {
        throw new Error(source + " の実行件数に不正な UTC 日付があります: " + day);
      }
      if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0) {
        throw new Error(source + " の実行件数が 0 以上の整数ではありません: " + day);
      }
      const total = (counts.get(day) ?? 0) + value;
      if (!Number.isSafeInteger(total)) {
        throw new Error(source + " の実行件数が大きすぎます: " + day);
      }
      counts.set(day, total);
    }
  }
  return counts;
}

export function parseRunCountsResult(result: { columns: string[]; rows: Row[] }, source: string) {
  assertRunCountsColumn(result.columns, source);
  return parseRunCountsRows(result.rows, source);
}

export function mergeRunCounts(...sources: Map<string, number>[]) {
  const merged = new Map<string, number>();
  for (const source of sources) {
    for (const [day, value] of source) {
      const total = (merged.get(day) ?? 0) + value;
      if (!Number.isSafeInteger(total)) {
        throw new Error("実行件数が大きすぎます: " + day);
      }
      merged.set(day, total);
    }
  }
  return merged;
}

export function aggregateRunCounts(taskRows: Row[], pipeRows: Row[]) {
  return mergeRunCounts(
    parseRunCountsRows(taskRows, TASKS_SQL),
    parseRunCountsRows(pipeRows, PIPES_SQL),
  );
}

export function formatUtcDayLabel(day: string) {
  if (!validUtcDate(day)) return day;
  const [, month, date] = day.split("-") as [string, string, string];
  return Number(month) + "/" + Number(date);
}

export function buildRunTrend(counts: Map<string, number>, now: Date | number | string = new Date()): RunTrend {
  const current = now instanceof Date ? now : new Date(now);
  if (!Number.isFinite(current.getTime())) throw new Error("基準日を確認できません。");
  const todayUtcMs = Date.UTC(current.getUTCFullYear(), current.getUTCMonth(), current.getUTCDate());
  const dayText = (ms: number) => new Date(ms).toISOString().slice(0, 10);
  const days: RunTrendDay[] = [];
  for (let offset = 13; offset >= 0; offset--) {
    const dateMs = todayUtcMs - offset * 86_400_000;
    const date = dayText(dateMs);
    const previousDate = dayText(dateMs - 14 * 86_400_000);
    const currentCount = counts.get(date) ?? 0;
    const previousCount = counts.get(previousDate) ?? 0;
    days.push({
      date,
      label: formatUtcDayLabel(date),
      previousDate,
      previousLabel: formatUtcDayLabel(previousDate),
      current: currentCount,
      previous: previousCount,
      diff: currentCount - previousCount,
    });
  }
  return {
    todayUtc: dayText(todayUtcMs),
    firstUtc: days[0]?.date ?? dayText(todayUtcMs - 13 * 86_400_000),
    days,
    max: Math.max(0, ...days.flatMap((day) => [day.current, day.previous])),
    totalCurrent: days.reduce((sum, day) => sum + day.current, 0),
    totalPrevious: days.reduce((sum, day) => sum + day.previous, 0),
    hasRecords: days.some((day) => counts.has(day.date) || counts.has(day.previousDate)),
  };
}

export function warehouseReadiness(
  session: Pick<Session, "warehouse" | "warehouse_id" | "warehouses">,
  warehouses: Row[],
): WarehouseReadiness {
  const warehouse = session.warehouse;
  if (!warehouse) {
    return {
      allowed: false,
      stopped: false,
      autoResume: true,
      needsResume: false,
      resumeSql: null,
      reason: "上部のメニューでウェアハウスを選択してください。",
      note: "照会にはウェアハウスを使用します。",
    };
  }
  const info = warehouses.find((row) => String(row.name ?? "") === warehouse);
  const state = info ? String(info.state ?? "").toUpperCase() : "";
  const stopped = state === "SUSPENDED";
  const rawAutoResume = info?.auto_resume;
  const autoResume =
    rawAutoResume === undefined
      ? true
      : !["false", "no", "n", "0"].includes(String(rawAutoResume).trim().toLowerCase());
  const privileges =
    session.warehouses.find((item) => item.warehouse_id === session.warehouse_id)?.privileges ?? [];
  const usage = privileges.includes("USAGE");
  const operate = privileges.includes("OPERATE");
  if (!usage) {
    return {
      allowed: false,
      stopped,
      autoResume,
      needsResume: false,
      resumeSql: null,
      reason: "選択中のウェアハウスを使用する権限がありません。",
      note: "権限のあるウェアハウスに切り替えてください。",
    };
  }
  if (stopped && !autoResume && !operate) {
    return {
      allowed: false,
      stopped,
      autoResume,
      needsResume: false,
      resumeSql: null,
      reason: "停止中のウェアハウスを起動する権限がありません。",
      note: "OPERATE 権限のあるウェアハウスに切り替えてください。",
    };
  }
  const needsResume = stopped && !autoResume;
  return {
    allowed: true,
    stopped,
    autoResume,
    needsResume,
    resumeSql: needsResume ? "ALTER WAREHOUSE " + quote(warehouse) + " RESUME" : null,
    reason: null,
    note: needsResume
      ? warehouse + " は停止中です。照会の前に起動します。"
      : stopped
        ? warehouse + " は停止中です。照会すると起動します。"
        : warehouse + " を使用します。停止中の場合は起動することがあります。",
  };
}

const queryIdPattern = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

export function normalizeQueryId(value: string) {
  const trimmed = value.trim().toLowerCase();
  return queryIdPattern.test(trimmed) ? trimmed : null;
}

export function traceQuerySql(user: string, queryId: string) {
  return (
    "SELECT EVENT_ID, QUERY_ID, OPERATION_ID, USER_NAME, ROLE_NAME, WAREHOUSE_NAME, QUERY_TAG, " +
    "START_TIME, END_TIME, EVENT_TYPE, ROUTE, EXECUTION_STATUS, ERROR_CODE, ERROR_MESSAGE, " +
    "OBJECT_NAME, PRIVILEGE, GRANTEE_NAME, QUERY_TEXT, BYTES_SCANNED, QUERY_PLAN\n" +
    "FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY_BY_USER(USER_NAME => " +
    literal(user) +
    ", QUERY_ID => " +
    literal(queryId) +
    ", RESULT_LIMIT => 1000))\n" +
    "LIMIT 1"
  );
}

export function queryIdFromRows(rows: Row[], queryId: string) {
  const wanted = queryId.toLowerCase();
  return rows.find((row) => String(row.query_id ?? "").toLowerCase() === wanted) ?? null;
}
