import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import {
  type AiLedgerSql,
  type AiLedgerTransaction,
  type AiMeta,
  type AiSettleResult,
  AiLedger,
} from "../src/ai/ledger";

const DAY = 86_400_000;
const BASE = Date.UTC(2026, 11, 24, 12, 0, 0);

function openLedger(database: DatabaseSync): AiLedger {
  const sql: AiLedgerSql = (text, ...args) => database.prepare(text).all(...args);
  const transaction: AiLedgerTransaction = (work) => {
    database.exec("BEGIN IMMEDIATE");
    try {
      const result = work();
      database.exec("COMMIT");
      return result;
    } catch (error) {
      if (database.isOpen) database.exec("ROLLBACK");
      throw error;
    }
  };
  return new AiLedger(sql, transaction);
}

function meta(overrides: Partial<AiMeta> = {}): AiMeta {
  return {
    attemptId: "attempt-1",
    requestId: "request-1",
    queryId: "query-1",
    userId: "user-1",
    primaryRoleId: "role-1",
    caller: "SQL",
    modelId: "model-1",
    purpose: "COMPLETE",
    route: "route-1",
    pricingVersion: "pricing-v1",
    at: BASE,
    ...overrides,
  };
}

function settlement(overrides: Partial<AiSettleResult> = {}): AiSettleResult {
  return {
    state: "SUCCEEDED",
    inputTokens: 10,
    outputTokens: 5,
    neurons: null,
    estimatedMicros: 30,
    errorCode: null,
    ...overrides,
  };
}

function pending(overrides: Partial<AiSettleResult> = {}): AiSettleResult {
  return {
    state: "SETTLEMENT_PENDING",
    inputTokens: null,
    outputTokens: null,
    neurons: null,
    estimatedMicros: null,
    errorCode: null,
    ...overrides,
  };
}

let db: DatabaseSync;
let ledger: AiLedger;

beforeEach(() => {
  db = new DatabaseSync(":memory:");
  ledger = openLedger(db);
});

afterEach(() => {
  if (db.isOpen) db.close();
});

describe("AI 予算台帳", () => {
  it("上限近くの競合予約を原子的に判定し、拒否を記録する", () => {
    expect(ledger.reserve(meta({ attemptId: "attempt-a" }), 60, 100)).toBe(true);
    expect(ledger.reserve(meta({ attemptId: "attempt-b", requestId: "request-2" }), 50, 100)).toBe(false);
    const rows = ledger.history("user-1", false);
    expect(rows.find((row) => row.attemptId === "attempt-a")).toMatchObject({
      state: "RESERVED",
      reservedMicros: 60,
      estimatedMicros: null,
      errorCode: null,
    });
    expect(rows.find((row) => row.attemptId === "attempt-b")).toMatchObject({
      state: "REJECTED",
      reservedMicros: 0,
      estimatedMicros: 0,
      errorCode: "RESOURCE_LIMIT_EXCEEDED",
    });
    expect(ledger.reserve(meta({ attemptId: "attempt-c" }), 40, 100)).toBe(true);
    expect(ledger.reserve(meta({ attemptId: "attempt-d" }), 1, 100)).toBe(false);
    expect(db.prepare("SELECT settled_micros, held_micros FROM ai_ledger_day").all()).toEqual([
      { settled_micros: 0, held_micros: 100 },
    ]);
  });

  it("BigInt の境界と UTC 日の境界を扱う", () => {
    const max = Number.MAX_SAFE_INTEGER;
    const dayBoundary = Date.UTC(2026, 11, 24);
    expect(ledger.reserve(meta({ attemptId: "max-1", at: dayBoundary }), max, max)).toBe(true);
    expect(ledger.reserve(meta({ attemptId: "max-2", at: dayBoundary + DAY - 1 }), 1, max)).toBe(false);
    expect(() => ledger.reserve(meta({ attemptId: "neg" }), -1, max)).toThrow();
    expect(() => ledger.reserve(meta({ attemptId: "frac" }), 1.5, max)).toThrow();
    expect(() => ledger.reserve(meta({ attemptId: "unsafe" }), max + 1, max)).toThrow();
    expect(ledger.reserve(meta({ attemptId: "next-day", at: dayBoundary + DAY }), 1, 1)).toBe(true);
    expect(db.prepare("SELECT utc_day, settled_micros, held_micros FROM ai_ledger_day ORDER BY utc_day").all())
      .toEqual([
        { utc_day: dayBoundary / DAY, settled_micros: 0, held_micros: max },
        { utc_day: dayBoundary / DAY + 1, settled_micros: 0, held_micros: 1 },
      ]);
    ledger.settle("max-1", settlement({ inputTokens: max, outputTokens: 0, neurons: null, estimatedMicros: max }));
    expect(db.prepare("SELECT settled_micros, held_micros FROM ai_ledger_day WHERE utc_day = ?").all(dayBoundary / DAY))
      .toEqual([{ settled_micros: max, held_micros: 0 }]);
  });

  it("ゼロ予約と予算ゼロを拒否し、拒否行は 0 を明示する", () => {
    expect(() => ledger.reserve(meta({ attemptId: "zero" }), 0, 100)).toThrow("Invalid AI ledger input.");
    expect(ledger.history("user-1", false)).toEqual([]);
    expect(() => ledger.reserve(meta({ attemptId: "zero-zero" }), 0, 0)).toThrow("Invalid AI ledger input.");
    expect(ledger.reserve(meta({ attemptId: "no-budget" }), 1, 0)).toBe(false);
    expect(ledger.history("user-1", false).find((row) => row.attemptId === "no-budget")).toMatchObject({
      state: "REJECTED",
      reservedMicros: 0,
      estimatedMicros: 0,
      errorCode: "RESOURCE_LIMIT_EXCEEDED",
    });
    ledger.reject(meta({ attemptId: "preflight" }), "INSUFFICIENT_PRIVILEGES");
    expect(ledger.history("user-1", false).find((row) => row.attemptId === "preflight")).toMatchObject({
      state: "REJECTED",
      reservedMicros: 0,
      estimatedMicros: 0,
      errorCode: "INSUFFICIENT_PRIVILEGES",
    });
  });

  it("予約額を超える精算と矛盾する状態・エラーコードを拒否して保留を維持する", () => {
    expect(ledger.reserve(meta({ attemptId: "held" }), 50, 100)).toBe(true);
    expect(ledger.reserve(meta({ attemptId: "fill" }), 50, 100)).toBe(true);
    expect(() => ledger.settle("held", settlement({ estimatedMicros: 51 })))
      .toThrow("exceeds reservation");
    expect(() => ledger.settle("held", settlement({ estimatedMicros: 50, errorCode: "AI_UNAVAILABLE" })))
      .toThrow("Invalid AI ledger input.");
    expect(() => ledger.settle("held", settlement({ state: "FAILED", errorCode: null })))
      .toThrow("Invalid AI ledger input.");
    expect(() => ledger.settle("held", {
      state: "FAILED",
      inputTokens: 1,
      outputTokens: 1,
      neurons: null,
      estimatedMicros: 1,
    } as unknown as AiSettleResult)).toThrow("Invalid AI ledger input.");
    expect(ledger.history("user-1", false).find((row) => row.attemptId === "held")).toMatchObject({
      state: "RESERVED",
      reservedMicros: 50,
      estimatedMicros: null,
      errorCode: null,
    });
    expect(db.prepare("SELECT settled_micros, held_micros FROM ai_ledger_day").all()).toEqual([
      { settled_micros: 0, held_micros: 100 },
    ]);
    expect(ledger.reserve(meta({ attemptId: "over" }), 1, 100)).toBe(false);
    ledger.settle("held", settlement({ estimatedMicros: 40 }));
    expect(ledger.history("user-1", false).find((row) => row.attemptId === "held")).toMatchObject({
      state: "SUCCEEDED",
      reservedMicros: 50,
      estimatedMicros: 40,
      errorCode: null,
    });
    expect(db.prepare("SELECT settled_micros, held_micros FROM ai_ledger_day").all()).toEqual([
      { settled_micros: 40, held_micros: 50 },
    ]);
  });

  it("確定済みの同一精算は冪等で、矛盾する精算は拒否する", () => {
    expect(ledger.reserve(meta({ attemptId: "attempt-1" }), 100, 200)).toBe(true);
    const result = settlement({ inputTokens: 12, outputTokens: 8, neurons: 4, estimatedMicros: 30, errorCode: null });
    ledger.settle("attempt-1", result);
    ledger.settle("attempt-1", result);
    expect(() => ledger.settle("attempt-1", settlement({ ...result, estimatedMicros: 31 })))
      .toThrow("Conflicting AI ledger settlement.");
    expect(() => ledger.settle("attempt-1", settlement({ ...result, state: "FAILED", errorCode: "AI_UNAVAILABLE" })))
      .toThrow("Conflicting AI ledger settlement.");
    expect(() => ledger.settle("attempt-1", { ...result, inputTokens: 13 }))
      .toThrow("Conflicting AI ledger settlement.");
    expect(() => ledger.settle("attempt-1", { ...result, errorCode: "AI_RESPONSE_INVALID" }))
      .toThrow("Invalid AI ledger input.");
    expect(ledger.history("user-1", false)[0]).toMatchObject({
      attemptId: "attempt-1",
      reservedMicros: 100,
      ...result,
    });
    expect(db.prepare("SELECT settled_micros, held_micros FROM ai_ledger_day").all()).toEqual([
      { settled_micros: 30, held_micros: 0 },
    ]);
  });

  it("再起動と UTC 日の切り替えを越えて保留額を保持する", () => {
    const dir = mkdtempSync(join(tmpdir(), "shirokuma-ai-ledger-"));
    const path = join(dir, "account.sqlite");
    let fileDb: DatabaseSync | undefined;
    try {
      fileDb = new DatabaseSync(path);
      let fileLedger = openLedger(fileDb);
      const day1 = Date.UTC(2026, 11, 24, 23, 59, 59, 999);
      const day2 = day1 + 1;
      expect(fileLedger.reserve(meta({ attemptId: "pending-1", at: day1 }), 80, 100)).toBe(true);
      fileLedger.settle("pending-1", pending({ inputTokens: 7, errorCode: "AI_UNAVAILABLE" }));
      fileDb.close();
      fileDb = new DatabaseSync(path);
      fileLedger = openLedger(fileDb);
      expect(fileLedger.history("user-1", false).find((row) => row.attemptId === "pending-1")).toMatchObject({
        state: "SETTLEMENT_PENDING",
        reservedMicros: 80,
        inputTokens: 7,
        outputTokens: null,
        neurons: null,
        estimatedMicros: null,
        errorCode: "AI_UNAVAILABLE",
      });
      expect(fileLedger.reserve(meta({ attemptId: "same-day", at: day1 }), 21, 100)).toBe(false);
      expect(fileLedger.reserve(meta({ attemptId: "next-day", at: day2 }), 30, 100)).toBe(true);
      expect(fileDb.prepare("SELECT utc_day, settled_micros, held_micros FROM ai_ledger_day ORDER BY utc_day").all())
        .toEqual([
          { utc_day: Date.UTC(2026, 11, 24) / DAY, settled_micros: 0, held_micros: 80 },
          { utc_day: Date.UTC(2026, 11, 25) / DAY, settled_micros: 0, held_micros: 30 },
        ]);
    } finally {
      if (fileDb?.isOpen) fileDb.close();
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("照合後の精算は元の UTC 日に反映し、翌日分を変えない", () => {
    const day1 = Date.UTC(2026, 11, 24);
    const day2 = day1 + DAY;
    expect(ledger.reserve(meta({ attemptId: "old", at: day1 }), 80, 100)).toBe(true);
    ledger.settle("old", pending({ errorCode: "AI_RESPONSE_INVALID" }));
    expect(ledger.reserve(meta({ attemptId: "new", at: day2 }), 90, 100)).toBe(true);
    ledger.settle("old", settlement({ inputTokens: 20, outputTokens: 10, neurons: null, estimatedMicros: 30 }));
    expect(db.prepare("SELECT utc_day, settled_micros, held_micros FROM ai_ledger_day ORDER BY utc_day").all())
      .toEqual([
        { utc_day: day1 / DAY, settled_micros: 30, held_micros: 0 },
        { utc_day: day2 / DAY, settled_micros: 0, held_micros: 90 },
      ]);
    expect(ledger.reserve(meta({ attemptId: "old-fill", at: day1 }), 70, 100)).toBe(true);
    expect(ledger.reserve(meta({ attemptId: "old-over", at: day1 }), 1, 100)).toBe(false);
    expect(ledger.reserve(meta({ attemptId: "new-over", at: day2 }), 11, 100)).toBe(false);
    expect(ledger.history("user-1", false).find((row) => row.attemptId === "old")).toMatchObject({
      state: "SUCCEEDED",
      reservedMicros: 80,
      estimatedMicros: 30,
      inputTokens: 20,
      outputTokens: 10,
    });
  });

  it("既存の試行 ID の再利用や矛盾する ID を拒否する", () => {
    expect(ledger.reserve(meta({ attemptId: "dup" }), 20, 100)).toBe(true);
    expect(() => ledger.reserve(meta({ attemptId: "dup" }), 20, 100)).toThrow("already exists");
    expect(() => ledger.reject(meta({ attemptId: "dup" }), "AI_UNAVAILABLE")).toThrow("already exists");
    ledger.reject(meta({ attemptId: "rejected" }), "AI_UNAVAILABLE");
    expect(() => ledger.reject(meta({ attemptId: "rejected" }), "AI_UNAVAILABLE")).toThrow("already exists");
    expect(() => ledger.reserve(meta({ attemptId: "rejected" }), 1, 100)).toThrow("already exists");
    expect(() => ledger.settle("missing", settlement())).toThrow("not found");
    expect(() => ledger.settle("rejected", settlement())).toThrow("was rejected");
    expect(ledger.reserve(meta({ attemptId: "full" }), 100, 100)).toBe(false);
    expect(() => ledger.reserve(meta({ attemptId: "full" }), 100, 100)).toThrow("already exists");
    expect(ledger.history("user-1", false).find((row) => row.attemptId === "full")).toMatchObject({
      state: "REJECTED",
      reservedMicros: 0,
      estimatedMicros: 0,
      errorCode: "RESOURCE_LIMIT_EXCEEDED",
    });
  });

  it("記録失敗時は予約と日次合計を同じトランザクションで戻す", () => {
    expect(ledger.reserve(meta({ attemptId: "base" }), 10, 100)).toBe(true);
    db.exec(`CREATE TRIGGER reject_reserved BEFORE INSERT ON ai_ledger
      WHEN NEW.state = 'RESERVED' BEGIN SELECT RAISE(ABORT, 'forced rollback'); END`);
    expect(() => ledger.reserve(meta({ attemptId: "rolled-back" }), 20, 100)).toThrow("forced rollback");
    expect(ledger.history("user-1", false).map((row) => row.attemptId)).toEqual(["base"]);
    expect(db.prepare("SELECT settled_micros, held_micros FROM ai_ledger_day").all()).toEqual([
      { settled_micros: 0, held_micros: 10 },
    ]);
    db.exec("DROP TRIGGER reject_reserved");
    db.exec(`CREATE TRIGGER reject_entry_update BEFORE UPDATE ON ai_ledger
      BEGIN SELECT RAISE(ABORT, 'forced settle rollback'); END`);
    expect(() => ledger.settle("base", settlement({ estimatedMicros: 5 }))).toThrow("forced settle rollback");
    expect(ledger.history("user-1", false)[0]).toMatchObject({
      attemptId: "base",
      state: "RESERVED",
      estimatedMicros: null,
    });
    expect(db.prepare("SELECT settled_micros, held_micros FROM ai_ledger_day").all()).toEqual([
      { settled_micros: 0, held_micros: 10 },
    ]);
  });

  it("結果不明は予約額を全額保持し、確定した失敗は使用量で精算する", () => {
    expect(ledger.reserve(meta({ attemptId: "unknown" }), 60, 100)).toBe(true);
    expect(() => ledger.settle("unknown", pending({ estimatedMicros: 10 }))).toThrow();
    ledger.settle("unknown", pending({ inputTokens: 5, errorCode: "AI_UNAVAILABLE" }));
    expect(ledger.reserve(meta({ attemptId: "extra" }), 41, 100)).toBe(false);
    expect(ledger.reserve(meta({ attemptId: "fit" }), 40, 100)).toBe(true);
    ledger.settle("unknown", pending({ inputTokens: 5, errorCode: "AI_UNAVAILABLE" }));
    expect(() => ledger.settle("unknown", pending({ inputTokens: 6, errorCode: "AI_UNAVAILABLE" })))
      .toThrow("Conflicting AI ledger settlement.");
    expect(ledger.history("user-1", false).find((row) => row.attemptId === "unknown")).toMatchObject({
      state: "SETTLEMENT_PENDING",
      reservedMicros: 60,
      inputTokens: 5,
      estimatedMicros: null,
      errorCode: "AI_UNAVAILABLE",
    });
    ledger.settle("fit", settlement({
      state: "FAILED",
      inputTokens: 12,
      outputTokens: 3,
      neurons: null,
      estimatedMicros: 20,
      errorCode: "AI_RESPONSE_INVALID",
    }));
    expect(ledger.history("user-1", false).find((row) => row.attemptId === "fit")).toMatchObject({
      state: "FAILED",
      reservedMicros: 40,
      inputTokens: 12,
      outputTokens: 3,
      estimatedMicros: 20,
      errorCode: "AI_RESPONSE_INVALID",
    });
    expect(db.prepare("SELECT settled_micros, held_micros FROM ai_ledger_day").all()).toEqual([
      { settled_micros: 20, held_micros: 60 },
    ]);
    expect(ledger.reserve(meta({ attemptId: "unsent" }), 20, 100)).toBe(true);
    ledger.settle("unsent", settlement({
      state: "FAILED",
      inputTokens: 0,
      outputTokens: 0,
      neurons: 0,
      estimatedMicros: 0,
      errorCode: "AI_UNAVAILABLE",
    }));
    expect(ledger.history("user-1", false).find((row) => row.attemptId === "unsent")).toMatchObject({
      state: "FAILED",
      reservedMicros: 20,
      estimatedMicros: 0,
      errorCode: "AI_UNAVAILABLE",
    });
    expect(db.prepare("SELECT settled_micros, held_micros FROM ai_ledger_day").all()).toEqual([
      { settled_micros: 20, held_micros: 60 },
    ]);
    expect(ledger.reserve(meta({ attemptId: "after-unsent" }), 20, 100)).toBe(true);
  });

  it("履歴は本人分と MONITOR の全件を新しい順に返し、固定列だけを含める", () => {
    const t = Date.UTC(2026, 11, 24, 10);
    ledger.reserve(meta({ attemptId: "a-old", userId: "user-a", at: t }), 10, 200);
    ledger.reserve(meta({
      attemptId: "b-1",
      userId: "user-b",
      at: t + 1000,
      queryId: null,
      modelId: null,
      caller: "WORKBENCH",
    }), 10, 200);
    ledger.reject(meta({
      attemptId: "a-new",
      userId: "user-a",
      at: t + 2000,
      modelId: null,
      route: null,
      pricingVersion: null,
      caller: "CLI",
    }), "AI_UNAVAILABLE");
    ledger.reject(meta({
      attemptId: "c-1",
      userId: "user-c",
      at: t + 3000,
      caller: "MCP",
      purpose: "ASSISTANT",
    }), "INSUFFICIENT_PRIVILEGES");
    const own = ledger.history("user-a", false);
    expect(own.map((row) => row.attemptId)).toEqual(["a-new", "a-old"]);
    expect(own[0]).toEqual({
      attemptId: "a-new",
      requestId: "request-1",
      queryId: "query-1",
      userId: "user-a",
      primaryRoleId: "role-1",
      caller: "CLI",
      modelId: null,
      purpose: "COMPLETE",
      route: null,
      pricingVersion: null,
      at: t + 2000,
      state: "REJECTED",
      reservedMicros: 0,
      inputTokens: null,
      outputTokens: null,
      neurons: null,
      estimatedMicros: 0,
      errorCode: "AI_UNAVAILABLE",
    });
    expect(Object.keys(own[0]!).sort()).toEqual([
      "attemptId", "requestId", "queryId", "userId", "primaryRoleId", "caller",
      "modelId", "purpose", "route", "pricingVersion", "at", "state",
      "reservedMicros", "inputTokens", "outputTokens", "neurons", "estimatedMicros", "errorCode",
    ].sort());
    const all = ledger.history("user-a", true);
    expect(all.map((row) => row.attemptId)).toEqual(["c-1", "a-new", "b-1", "a-old"]);
    expect(all.find((row) => row.attemptId === "b-1")).toMatchObject({
      queryId: null,
      modelId: null,
      caller: "WORKBENCH",
    });
    expect(all.find((row) => row.attemptId === "c-1")).toMatchObject({
      caller: "MCP",
      purpose: "ASSISTANT",
      errorCode: "INSUFFICIENT_PRIVILEGES",
    });
    expect(ledger.history("user-b", true).map((row) => row.attemptId)).toEqual(["c-1", "a-new", "b-1", "a-old"]);
  });

  it("UUID・32 hex の ID と null の任意項目を受け入れる", () => {
    const uuid = "123e4567-e89b-12d3-a456-426614174000";
    const hex = "0123456789abcdef0123456789abcdef";
    expect(ledger.reserve(meta({
      attemptId: hex,
      requestId: uuid,
      queryId: null,
      userId: uuid,
      primaryRoleId: hex,
      caller: "MCP",
      modelId: null,
      purpose: "ASSISTANT",
      route: null,
      pricingVersion: null,
    }), 10, 100)).toBe(true);
    expect(ledger.history(uuid, false)).toHaveLength(1);
  });

  it("安全でない入力と追加属性を拒否し、入力をエラーに含めない", () => {
    const secret = "SELECT secret FROM private_table";
    const invalidMeta: unknown[] = [
      null,
      [],
      { ...meta(), payload: secret },
      { ...meta(), attemptId: secret },
      meta({ attemptId: "bad id" }),
      meta({ attemptId: "bad'id" }),
      meta({ attemptId: "a".repeat(65) }),
      { ...meta(), requestId: "" },
      { ...meta(), userId: "bad/id" },
      meta({ primaryRoleId: "bad id" }),
      { ...meta(), queryId: "bad id" },
      { ...meta(), modelId: "a".repeat(65) },
      { ...meta(), caller: "WEB" },
      { ...meta(), purpose: "complete" },
      { ...meta(), purpose: secret },
      { ...meta(), route: "https://evil.example" },
      { ...meta(), route: "r".repeat(129) },
      { ...meta(), pricingVersion: "v1/v2" },
      meta({ at: -1 }),
      meta({ at: 1.5 }),
      meta({ at: Number.NaN }),
      meta({ at: Number.MAX_SAFE_INTEGER + 1 }),
    ];
    for (const value of invalidMeta) {
      expect(() => ledger.reserve(value as AiMeta, 10, 100)).toThrow("Invalid AI ledger input.");
    }
    let message = "";
    try {
      ledger.reserve(meta({ attemptId: secret }), 10, 100);
    } catch (error) {
      message = error instanceof Error ? error.message : String(error);
    }
    expect(message).toBe("Invalid AI ledger input.");
    const invalidNumbers: unknown[] = [-1, 1.5, Number.NaN, Number.POSITIVE_INFINITY, Number.MAX_SAFE_INTEGER + 1, "10"];
    for (const amount of invalidNumbers) {
      expect(() => ledger.reserve(meta({ attemptId: "amount-bad" }), amount as number, 100))
        .toThrow("Invalid AI ledger input.");
      expect(() => ledger.reserve(meta({ attemptId: "limit-bad" }), 10, amount as number))
        .toThrow("Invalid AI ledger input.");
    }
    for (const code of ["", "RAW SQL", "AI_UNAVAILABLE ", "PROVIDER_ERROR", null]) {
      expect(() => ledger.reject(meta({ attemptId: "bad-code" }), code as string))
        .toThrow("Invalid AI ledger input.");
    }
    expect(() => ledger.reject(
      { ...meta({ attemptId: "reject-extra" }), payload: secret } as unknown as AiMeta,
      "AI_UNAVAILABLE",
    )).toThrow("Invalid AI ledger input.");
    expect(ledger.history("user-1", false)).toEqual([]);

    expect(ledger.reserve(meta({ attemptId: "target" }), 10, 100)).toBe(true);
    const validSettlement = settlement();
    const invalidResults: unknown[] = [
      null,
      [],
      { ...validSettlement, payload: secret },
      { ...validSettlement, state: "RESERVED" },
      { ...validSettlement, state: "REJECTED" },
      { ...validSettlement, estimatedMicros: null },
      { ...validSettlement, state: "SETTLEMENT_PENDING", estimatedMicros: 1 },
      { ...validSettlement, inputTokens: -1 },
      { ...validSettlement, outputTokens: 1.5 },
      { ...validSettlement, neurons: Number.MAX_SAFE_INTEGER + 1 },
      { ...validSettlement, estimatedMicros: Number.NaN },
      { ...validSettlement, errorCode: "RAW" },
      { state: "SUCCEEDED", inputTokens: 1, outputTokens: 1, neurons: null, estimatedMicros: 1 },
    ];
    for (const value of invalidResults) {
      expect(() => ledger.settle("target", value as AiSettleResult)).toThrow("Invalid AI ledger input.");
    }
    expect(() => ledger.settle("bad id", validSettlement)).toThrow("Invalid AI ledger input.");
    expect(ledger.history("user-1", false).find((row) => row.attemptId === "target")).toMatchObject({
      state: "RESERVED",
      estimatedMicros: null,
    });
    expect(() => ledger.history("", false)).toThrow("Invalid AI ledger input.");
    expect(() => ledger.history("bad id", true)).toThrow("Invalid AI ledger input.");
    expect(() => ledger.history("user-1", 1 as unknown as boolean)).toThrow("Invalid AI ledger input.");
    expect(ledger.history("user-1", false)).toHaveLength(1);
  });
});
