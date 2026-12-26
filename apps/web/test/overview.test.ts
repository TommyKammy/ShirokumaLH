import { describe, expect, it } from "vitest";
import type { Session } from "../src/shared";
import {
  TASKS_SQL,
  aggregateRunCounts,
  assertRunCountsColumn,
  buildRunTrend,
  canViewLimits,
  formatBytes,
  formatDuration,
  formatLimitValue,
  formatPercent,
  formatTimestamp,
  formatUtcDayLabel,
  lastStateLabel,
  limitLabel,
  limitRowRatio,
  limitStatus,
  mergeRunCounts,
  nextOperationAction,
  normalizeQueryId,
  operationSql,
  parseLimits,
  parseOperationRows,
  parseRunCountsResult,
  parseRunCountsRows,
  queryIdFromRows,
  stateLabel,
  summarizeLimits,
  summarizeOperations,
  taskHistorySql,
  timestampMs,
  traceQuerySql,
  warehouseReadiness,
} from "../src/overview-model";

const taskRow = {
  name: "LOAD_DAILY",
  database_name: "ANALYTICS",
  schema_name: "OPS",
  owner: "DATA_OPS",
  state: "STARTED",
  next_scheduled_time: "2026-12-27 06:00:00.000",
  last_state: "SUCCEEDED",
  last_scheduled_time: "2026-12-26 06:00:00.000",
  last_error_code: null,
  can_operate: true,
  clone_source: "RAW.SRC.LOAD_DAILY",
  task_id: "0123456789abcdef0123456789abcdef",
};

const pipeRow = {
  name: "EVENTS_PIPE",
  database_name: "RAW",
  schema_name: "INGEST",
  owner: "PLATFORM",
  state: "SUSPENDED",
  next_scheduled_time: null,
  last_state: "FAILED",
  last_scheduled_time: "2026-12-25 22:15:00.000",
  last_error_code: "COPY_FAILED",
  can_operate: false,
  clone_source: null,
};

const session = (overrides: Partial<Session> = {}) =>
  ({
    user: "ADMIN",
    warehouse: "WH",
    warehouse_id: "w1",
    warehouses: [{ name: "WH", warehouse_id: "w1", privileges: ["USAGE", "OPERATE"] }],
    active_roles: ["ACCOUNTADMIN"],
    available_roles: ["ACCOUNTADMIN"],
    ...overrides,
  }) as Session;

describe("Task・Pipe の実メタデータ", () => {
  it("SHOW の列をそのまま写し、NULL と権限を区別する", () => {
    const task = parseOperationRows("TASK", [taskRow])[0]!;
    const pipe = parseOperationRows("PIPE", [pipeRow])[0]!;
    expect(task).toMatchObject({
      kind: "TASK",
      displayName: "ANALYTICS.OPS.LOAD_DAILY",
      qualified: '"ANALYTICS"."OPS"."LOAD_DAILY"',
      started: true,
      suspended: false,
      canOperate: true,
      cloneSource: "RAW.SRC.LOAD_DAILY",
      lastErrorCode: null,
      taskId: "0123456789abcdef0123456789abcdef",
    });
    expect(pipe).toMatchObject({
      kind: "PIPE",
      displayName: "RAW.INGEST.EVENTS_PIPE",
      state: "SUSPENDED",
      started: false,
      suspended: true,
      nextScheduledTime: null,
      canOperate: false,
      cloneSource: null,
      lastState: "FAILED",
      lastErrorCode: "COPY_FAILED",
      taskId: null,
    });
  });

  it("修飾名を引用し、停止・再開の SQL を種別ごとに作る", () => {
    const pipe = parseOperationRows("PIPE", [
      { ...pipeRow, name: 'a"b', database_name: "DB", schema_name: "S.1" },
    ])[0]!;
    expect(operationSql(pipe, "RESUME")).toBe(
      'ALTER PIPE "DB"."S.1"."a""b" SET PIPE_EXECUTION_PAUSED = FALSE',
    );
    expect(operationSql(pipe, "SUSPEND")).toBe(
      'ALTER PIPE "DB"."S.1"."a""b" SET PIPE_EXECUTION_PAUSED = TRUE',
    );
    expect(nextOperationAction(pipe)).toBe("RESUME");
    const task = parseOperationRows("TASK", [taskRow])[0]!;
    expect(operationSql(task, "SUSPEND")).toBe('ALTER TASK "ANALYTICS"."OPS"."LOAD_DAILY" SUSPEND');
    expect(nextOperationAction(task)).toBe("SUSPEND");
  });

  it("必須列が欠けた応答を表示に使わない", () => {
    expect(() => parseOperationRows("TASK", [{ ...taskRow, state: undefined }])).toThrow("state");
    expect(() => parseOperationRows("PIPE", [{ ...pipeRow, name: "" }])).toThrow("name");
    const [task] = parseOperationRows("TASK", [
      { ...taskRow, can_operate: "false" },
      { ...taskRow, name: "OTHER", can_operate: "Y" },
    ]);
    expect(task?.canOperate).toBe(false);
    expect(parseOperationRows("TASK", [{ ...taskRow, name: "OTHER2", can_operate: "Y" }])[0]?.canOperate).toBe(true);
  });

  it("KPI の件数・最終成功・最終状態を実データから数える", () => {
    const task = parseOperationRows("TASK", [taskRow])[0]!;
    const pipe = parseOperationRows("PIPE", [pipeRow])[0]!;
    const summary = summarizeOperations([task, pipe]);
    expect(summary).toMatchObject({
      total: 2,
      running: 1,
      stopped: 1,
      success: 1,
      failed: 1,
      latestSuccessTime: "2026-12-26 06:00:00.000",
    });
    expect(stateLabel(task.state)).toBe("稼働中");
    expect(stateLabel(pipe.state)).toBe("停止中");
    expect(lastStateLabel("SUCCEEDED")).toBe("成功");
    expect(lastStateLabel(null)).toBe("記録なし");
  });

  it("最終成功の予定時刻は最終結果が成功の項目だけから最新を選ぶ", () => {
    const success = parseOperationRows("TASK", [
      { ...taskRow, name: "SUCCESS", last_state: "SUCCEEDED", last_scheduled_time: 1798295799168000 },
    ])[0]!;
    const failure = parseOperationRows("TASK", [
      {
        ...taskRow,
        name: "FAILURE",
        last_state: "FAILED",
        last_scheduled_time: 1898295799168000,
      },
    ])[0]!;
    const earlier = parseOperationRows("TASK", [
      {
        ...taskRow,
        name: "EARLIER",
        last_state: "SUCCESS",
        last_scheduled_time: 1698295799168000,
      },
    ])[0]!;
    const summary = summarizeOperations([success, failure, earlier]);
    expect(summary.success).toBe(2);
    expect(summary.failed).toBe(1);
    expect(summary.latestSuccessTime).toBe("1798295799168000");
    expect(timestampMs(summary.latestSuccessTime)).toBe(1798295799168);
  });

  it("SHOW の epoch マイクロ秒を数値・文字列ともローカル時刻にする", () => {
    const micros = 1798295799168000;
    const expected = new Date(1798295799168).toLocaleString("ja-JP");
    expect(formatTimestamp(micros)).toBe(expected);
    expect(formatTimestamp(String(micros))).toBe(expected);
    expect(formatTimestamp(micros)).not.toBe(String(micros));
    expect(formatTimestamp(1798295799168)).toBe(expected);
    expect(formatTimestamp(1798295799)).toBe(new Date(1798295799000).toLocaleString("ja-JP"));
    expect(formatTimestamp("1970-01-01 00:00:00.000")).toBe(new Date(0).toLocaleString("ja-JP"));
    expect(formatTimestamp(null)).toBe("—");
    expect(timestampMs(String(micros))).toBe(1798295799168);
    expect(timestampMs(micros)).toBe(1798295799168);
  });

  it("Task 実行履歴の SQL は対象名と固定長の Task ID で照会する", () => {
    const task = parseOperationRows("TASK", [
      { ...taskRow, name: "O'HARA\\TEAM", database_name: "DB", schema_name: "S" },
    ])[0]!;
    const sql = taskHistorySql(task);
    expect(sql).toContain("TABLE(INFORMATION_SCHEMA.TASK_HISTORY())");
    expect(sql).toContain("DATABASE_NAME = 'DB'");
    expect(sql).toContain("SCHEMA_NAME = 'S'");
    expect(sql).toContain("NAME = 'O''HARA\\\\TEAM'");
    expect(sql).toContain("AND TASK_ID = '0123456789abcdef0123456789abcdef'");
    expect(sql).toContain("TASK_ID");
    expect(sql).toContain("ORDER BY SCHEDULED_TIME DESC LIMIT 50");
  });

  it("旧サーバーで task_id 列が欠けても名前だけの履歴照会に切り替えない", () => {
    const legacy = parseOperationRows("TASK", [{ ...taskRow, task_id: undefined }])[0]!;
    expect(legacy.taskId).toBeNull();
    expect(() => taskHistorySql(legacy)).toThrow("Task ID");
    expect(parseOperationRows("PIPE", [pipeRow])[0]?.taskId).toBeNull();
    expect(() =>
      parseOperationRows("TASK", [{ ...taskRow, task_id: "not-a-task-id" }]),
    ).toThrow("task_id");
  });
});

describe("SHOW LIMITS の費用上限", () => {
  const rows = parseLimits([
    { name: "storage", limit: "1048576", used: 524288, unit: "bytes" },
    { name: "daily_run_time", limit: 3600, used: 900, unit: "seconds" },
    { name: "quarantined_storage", limit: null, used: 0, unit: "bytes" },
    { name: "oldest_unsettled_operation", limit: null, used: null, unit: "seconds" },
    { name: "running_instances", limit: 2, used: 0, unit: "instances" },
  ]);

  it("順序と数値・NULL を保ち、上限の消化率が最も高い項目を選ぶ", () => {
    expect(rows.map((row) => row.name)).toEqual([
      "running_instances",
      "daily_run_time",
      "storage",
      "quarantined_storage",
      "oldest_unsettled_operation",
    ]);
    const summary = summarizeLimits(rows);
    expect(summary.status).toBe("within");
    expect(summary.capped).toBe(3);
    expect(summary.primary?.row.name).toBe("storage");
    expect(summary.primary?.ratio).toBe(0.5);
    expect(limitRowRatio(rows[0]!)).toBe(0);
    expect(limitRowRatio(rows[3]!)).toBeNull();
  });

  it("上限到達・上限なし・表示形式を区別する", () => {
    expect(limitStatus(rows)).toBe("within");
    expect(
      limitStatus(parseLimits([{ name: "daily_run_time", limit: 60, used: 60, unit: "seconds" }])),
    ).toBe("reached");
    expect(
      limitStatus(parseLimits([{ name: "storage", limit: null, used: 10, unit: "bytes" }])),
    ).toBe("unbounded");
    expect(formatPercent(0.368)).toBe("36.8%");
    expect(formatPercent(null)).toBe("—");
    expect(formatBytes(0)).toBe("0 B");
    expect(formatBytes(1536)).toBe("1.5 KiB");
    expect(formatLimitValue(3600, "seconds", "daily_run_time")).toBe("3,600 秒");
    expect(formatLimitValue(3661, "seconds", "oldest_unsettled_operation")).toBe("1 時間 1 分 1 秒");
    expect(formatLimitValue(2, "instances")).toBe("2 台");
    expect(formatDuration(65)).toBe("1 分 5 秒");
    expect(limitLabel("daily_run_time")).toBe("日次実行時間");
    expect(limitLabel("unknown_item")).toBe("unknown_item");
  });

  it("ACCOUNTADMIN の有効ロールだけが上限を取得できる", () => {
    expect(canViewLimits(session())).toBe(true);
    expect(canViewLimits(session({ active_roles: ["ANALYST"] }))).toBe(false);
  });
});

describe("倉庫を起動する前の確認", () => {
  const warehouse = (state: string, autoResume: boolean) => [
    { name: "WH", state, auto_resume: autoResume },
  ];

  it("ウェアハウス未選択と権限不足では照会させない", () => {
    expect(warehouseReadiness(session({ warehouse: null, warehouse_id: null }), [])).toMatchObject({
      allowed: false,
      reason: "上部のメニューでウェアハウスを選択してください。",
    });
    expect(
      warehouseReadiness(
        session({ warehouses: [{ name: "WH", warehouse_id: "w1", privileges: ["MONITOR"] }] }),
        warehouse("STARTED", true),
      ),
    ).toMatchObject({ allowed: false, reason: "選択中のウェアハウスを使用する権限がありません。" });
  });

  it("停止中は自動起動の設定と OPERATE 権限で確認方法を分ける", () => {
    const manual = warehouseReadiness(session(), warehouse("SUSPENDED", false));
    expect(manual).toMatchObject({
      allowed: true,
      stopped: true,
      autoResume: false,
      needsResume: true,
      resumeSql: 'ALTER WAREHOUSE "WH" RESUME',
    });
    expect(
      warehouseReadiness(
        session({ warehouses: [{ name: "WH", warehouse_id: "w1", privileges: ["USAGE"] }] }),
        warehouse("SUSPENDED", false),
      ),
    ).toMatchObject({
      allowed: false,
      reason: "停止中のウェアハウスを起動する権限がありません。",
    });
    expect(warehouseReadiness(session(), warehouse("SUSPENDED", true))).toMatchObject({
      allowed: true,
      stopped: true,
      autoResume: true,
      needsResume: false,
      resumeSql: null,
    });
    expect(warehouseReadiness(session(), warehouse("STARTED", true))).toMatchObject({
      allowed: true,
      stopped: false,
      needsResume: false,
    });
  });
});

describe("実行件数推移（run_counts_utc）", () => {
  it("Task・Pipe の日付別件数を合算し、記録のある日だけを保持する", () => {
    const counts = aggregateRunCounts(
      [
        { run_counts_utc: '{"2026-12-26":2,"2026-12-25":1}' },
        { run_counts_utc: '{"2026-12-26":1}' },
      ],
      [{ run_counts_utc: '{"2026-12-26":3,"2026-12-24":4}' }, { run_counts_utc: "{}" }],
    );
    expect([...counts.entries()]).toEqual([
      ["2026-12-26", 6],
      ["2026-12-25", 1],
      ["2026-12-24", 4],
    ]);
    expect(parseRunCountsRows([], TASKS_SQL).size).toBe(0);
    expect(parseRunCountsResult({ columns: ["RUN_COUNTS_UTC"], rows: [] }, TASKS_SQL).size).toBe(0);
  });

  it("列欠落・NULL・不正 JSON・不正な日付や件数は0扱いせず失敗にする", () => {
    expect(() => parseRunCountsRows([{}], TASKS_SQL)).toThrow("run_counts_utc");
    expect(() => parseRunCountsRows([{ run_counts_utc: null }], TASKS_SQL)).toThrow();
    expect(() => parseRunCountsRows([{ run_counts_utc: "not json" }], TASKS_SQL)).toThrow("JSON");
    expect(() => parseRunCountsRows([{ run_counts_utc: "[]" }], TASKS_SQL)).toThrow();
    expect(() => parseRunCountsRows([{ run_counts_utc: '{"2026-02-30":1}' }], TASKS_SQL)).toThrow();
    expect(() => parseRunCountsRows([{ run_counts_utc: '{"2026-12-26":-1}' }], TASKS_SQL)).toThrow();
    expect(() => parseRunCountsRows([{ run_counts_utc: '{"2026-12-26":1.5}' }], TASKS_SQL)).toThrow();
    expect(() => parseRunCountsRows([{ run_counts_utc: '{"2026-12-26":"2"}' }], TASKS_SQL)).toThrow();
    expect(() => assertRunCountsColumn(["name"], TASKS_SQL)).toThrow("run_counts_utc");
    expect(() =>
      parseRunCountsResult({ columns: ["NAME", "STATE"], rows: [] }, TASKS_SQL),
    ).toThrow("run_counts_utc");
    expect(() =>
      aggregateRunCounts([{ run_counts_utc: "{}" }], [{ run_counts_utc: undefined }]),
    ).toThrow("run_counts_utc");
    expect(() => mergeRunCounts(new Map([["2026-12-26", Number.MAX_SAFE_INTEGER]]), new Map([["2026-12-26", 1]]))).toThrow();
  });

  it("今日（UTC）を含む直近14日と前14日を対応させ、欠けた日は0として並べる", () => {
    const counts = new Map([
      ["2026-12-26", 2],
      ["2026-12-25", 5],
      ["2026-12-12", 3],
      ["2025-01-01", 99],
    ]);
    const trend = buildRunTrend(counts, new Date("2026-12-26T15:30:00Z"));
    expect(trend.todayUtc).toBe("2026-12-26");
    expect(trend.firstUtc).toBe("2026-12-13");
    expect(trend.days).toHaveLength(14);
    expect(trend.max).toBe(5);
    expect(trend.totalCurrent).toBe(7);
    expect(trend.totalPrevious).toBe(3);
    expect(trend.hasRecords).toBe(true);
    const today = trend.days[13]!;
    expect(today).toMatchObject({
      date: "2026-12-26",
      label: "12/26",
      previousDate: "2026-12-12",
      previousLabel: "12/12",
      current: 2,
      previous: 3,
      diff: -1,
    });
    expect(trend.days[12]).toMatchObject({
      date: "2026-12-25",
      previousDate: "2026-12-11",
      current: 5,
      previous: 0,
      diff: 5,
    });
    expect(trend.days[0]).toMatchObject({
      date: "2026-12-13",
      previousDate: "2026-11-29",
      current: 0,
      previous: 0,
    });
  });

  it("UTC の日付境界と空の集計を区別する", () => {
    const jst = buildRunTrend(new Map([["2026-12-26", 1]]), "2026-12-27T01:00:00+09:00");
    expect(jst.todayUtc).toBe("2026-12-26");
    expect(jst.days[13]!.current).toBe(1);
    const empty = buildRunTrend(new Map(), new Date("2026-12-26T00:00:00Z"));
    expect(empty.days.every((day) => day.current === 0 && day.previous === 0)).toBe(true);
    expect(empty.hasRecords).toBe(false);
    expect(empty.max).toBe(0);
    expect(formatUtcDayLabel("2026-01-05")).toBe("1/5");
    expect(formatUtcDayLabel("bad")).toBe("bad");
  });
});

describe("CLI・MCP の query_id 追跡", () => {
  const id = "00000000-0000-4000-8000-000000000001";

  it("UUID だけを受け付け、小文字に正規化する", () => {
    expect(normalizeQueryId("  " + id.toUpperCase() + " ")).toBe(id);
    expect(normalizeQueryId("not-a-query-id")).toBeNull();
    expect(normalizeQueryId(id.replace(/-/g, ""))).toBeNull();
  });

  it("本人の履歴に期間内のクエリ ID 条件を渡し、文字列をエスケープして照会する", () => {
    const sql = traceQuerySql("O'HARA\\team", id);
    expect(sql).toContain(
      "QUERY_HISTORY_BY_USER(USER_NAME => 'O''HARA\\\\team', QUERY_ID => '" +
        id +
        "', RESULT_LIMIT => 1000)",
    );
    expect(sql).not.toContain("WHERE QUERY_ID");
    expect(sql).toContain("\nLIMIT 1");
    expect(sql).not.toContain("ACCOUNT_USAGE");
    expect(queryIdFromRows([{ query_id: id.toUpperCase() }, { query_id: "other" }], id)).toEqual({
      query_id: id.toUpperCase(),
    });
    expect(queryIdFromRows([], id)).toBeNull();
  });
});
