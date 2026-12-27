import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "vitest";
import { evaluateBundle } from "../../../scripts/stage3b-observe.mjs";
import { makeSyntheticBundle } from "../../../scripts/stage3b-observe.fixtures.mjs";
import {
  DEFAULT_DO_COEFFICIENTS,
  ESTIMATE_SCHEMA,
  FIXED_PATH,
  FIXED_SQL,
  PLACEMENT_PATH,
  PROBE_PATH,
  SCHEMA,
  calculateUsage,
  classifyFormal,
  normalizeDoCoefficients,
  parseCli,
  planEstimate,
  runCli,
  runProbe,
  validateOrigin,
  validateSqlToken,
  validateWarehouseId,
} from "./observation-probe.mjs";

const WAREHOUSE_ID = "0123456789abcdef0123456789abcdef";
const ORIGIN = "https://edge.example.test";
const lhoToken = (issuedMs, fill = "A") => `lho.${issuedMs}.${fill.repeat(43)}`;
const TOKEN = lhoToken(1798363200000, "A");
const TOKEN_ALT = lhoToken(1798363200001, "B");
const ACCESS_TOKEN = "access-secret-token-value";
const CLIENT_SECRET = "client-secret-token-value";
const PLACEMENT = {
  request_colo: "NRT",
  edge: { colo: "NRT" },
  account: { colo: "KIX" },
  gate: { colo: "NRT" },
};

function jsonResponse(body, { status = 200, serverMs, headers = {} } = {}) {
  const text = JSON.stringify(body);
  const headerMap = { ...headers };
  if (serverMs !== undefined) headerMap["x-shirokuma-server-ms"] = String(serverMs);
  return {
    status,
    ok: status >= 200 && status < 300,
    headers: {
      get(name) {
        const key = String(name).toLowerCase();
        for (const [entry, value] of Object.entries(headerMap)) {
          if (entry.toLowerCase() === key) return String(value);
        }
        return null;
      },
    },
    async text() {
      return text;
    },
  };
}

function makeMockServer(options = {}) {
  const calls = [];
  const fetchImpl = (url, init) => {
    const parsed = new URL(String(url));
    const body = JSON.parse(init.body);
    const call = { url: parsed, init, body };
    calls.push(call);
    if (options.handler) {
      const replacement = options.handler(call);
      if (replacement !== undefined) return replacement;
    }
    if (parsed.pathname === PLACEMENT_PATH) {
      return jsonResponse(options.placement ?? PLACEMENT);
    }
    if (parsed.pathname === PROBE_PATH) {
      if (body.path !== FIXED_PATH || body.sql !== FIXED_SQL) {
        return jsonResponse({ error: "bad fixed probe" }, { status: 400 });
      }
      const serverMs = body.check ? (options.trueMs ?? 10.5) : (options.falseMs ?? 5.5);
      return jsonResponse({ version: 1 }, { serverMs });
    }
    return jsonResponse({ error: "unexpected path" }, { status: 404 });
  };
  return { calls, fetchImpl };
}

function nowMs() {
  return performance.now();
}

function baseConfig(overrides = {}) {
  return {
    origin: ORIGIN,
    token: TOKEN,
    access: { kind: "cf-access-token", value: ACCESS_TOKEN },
    warehouseId: WAREHOUSE_ID,
    pairs: 1,
    warmup: 0,
    load: 0,
    maxRequests: 6,
    maxDurationMs: 10_000,
    doCoefficients: DEFAULT_DO_COEFFICIENTS,
    doRequestBudget: 40000,
    ...overrides,
  };
}

function capture() {
  return {
    value: "",
    write(chunk) {
      this.value += String(chunk);
    },
  };
}

test("無指定はネットワークを使わずオフライン見積もりを出し、環境の秘密を表示しない", async () => {
  const stdout = capture();
  const stderr = capture();
  let networkCalled = false;
  const code = await runCli([], {
    env: { SHIROKUMA_SQL_SESSION_TOKEN: "ENV-SECRET-SHOULD-NOT-APPEAR" },
    stdout,
    stderr,
    fetchImpl: () => {
      networkCalled = true;
      throw new Error("network must not be called");
    },
  });
  assert.equal(code, 0);
  assert.equal(networkCalled, false);
  assert.equal(stderr.value, "");
  assert.ok(!stdout.value.includes("ENV-SECRET-SHOULD-NOT-APPEAR"));
  const plan = JSON.parse(stdout.value);
  assert.equal(plan.schema, ESTIMATE_SCHEMA);
  assert.equal(plan.mode, "estimate");
  assert.equal(plan.network, false);
  assert.equal(plan.pairs, 1000);
  assert.equal(plan.warmup, 100);
  assert.equal(plan.formal, true);
  assert.equal(plan.qualification, "formal");
  assert.deepEqual(plan.conditions.map((condition) => condition.load), [0, 8]);
  assert.deepEqual(plan.do_coefficients, { check_true: 10, check_false: 10, placement: 10 });
  assert.equal(plan.conditions[0].usage.base_requests, 4 + 2 * (100 + 1000));
  assert.equal(plan.conditions[0].usage.total_requests, 2204);
  assert.equal(plan.conditions[1].usage.load_probes, 8 * 2 * (100 + 1000));
  assert.equal(plan.conditions[1].usage.total_requests, 2204 + 17600);
  assert.equal(plan.conditions[1].request_cap, 2204 + 8 * (4400 + 256));
  assert.equal(plan.conditions[0].max_do_requests, 2204 * 10);
  assert.equal(plan.conditions[1].max_do_requests, (2204 + 8 * (4400 + 256)) * 10);
  assert.ok(plan.conditions[0].fits_request_cap);
  assert.ok(plan.conditions[1].fits_request_cap);
  assert.equal(plan.totals.per_round_requests, 2204 + 19804);
  assert.equal(plan.totals.morning_night_requests, (2204 + 19804) * 2);
  assert.equal(plan.totals.per_round_max_do_requests, (2204 + 39452) * 10);
  assert.equal(plan.totals.morning_night_max_do_requests, ((2204 + 39452) * 10) * 2);
  assert.equal(plan.totals.do_quota_limit, 40000);
  assert.equal(plan.totals.exceeds_do_quota, true);
  assert.equal(plan.production_feasible, false);
  assert.deepEqual(plan.production_blockers, ["missing_do_budget", "do_quota_exceeded"]);
  assert.ok(plan.notes.some((note) => note.includes("50/100")));
  assert.ok(plan.notes.some((note) => note.includes("本番不可")));
  assert.ok(plan.notes.some((note) => note.includes("B1")));
  assert.ok(plan.notes.some((note) => note.includes("DO") && note.includes("40000")));
});

test("DO係数を入力にした使用量・予算見積もりが係数に線形で反映される", () => {
  const coefficients = { check_true: 4, check_false: 2, placement: 5 };
  const usage = calculateUsage({
    pairs: 100,
    warmup: 100,
    load: 0,
    loadRequests: 0,
    doCoefficients: coefficients,
  });
  assert.equal(usage.requests.base_requests, 404);
  assert.equal(usage.requests.total_requests, 404);
  // check=true: コールド2 + 暖機100 + 計測100 = 202、check=false: 暖機100 + 計測100 = 200、placement: 2
  assert.equal(usage.do_requests.check_true_probes, 202);
  assert.equal(usage.do_requests.check_false_probes, 200);
  assert.equal(usage.do_requests.check_true, 808);
  assert.equal(usage.do_requests.check_false, 400);
  assert.equal(usage.do_requests.placement, 10);
  assert.equal(usage.do_requests.total, 1218);

  const raised = calculateUsage({
    pairs: 100,
    warmup: 100,
    load: 0,
    loadRequests: 0,
    doCoefficients: { ...coefficients, check_true: 5 },
  });
  assert.equal(raised.do_requests.total - usage.do_requests.total, 202);

  const plan = planEstimate({
    pairs: 100,
    warmup: 100,
    loads: [0],
    doCoefficients: coefficients,
    doRequestBudget: 1000,
  });
  assert.equal(plan.schema, ESTIMATE_SCHEMA);
  assert.deepEqual(plan.do_coefficients, coefficients);
  assert.equal(plan.conditions[0].do_requests.total, 1218);
  assert.equal(plan.conditions[0].max_do_requests, 404 * 5);
  assert.equal(plan.conditions[0].max_do_requests_detail.max_coefficient, 5);
  assert.equal(plan.conditions[0].within_do_budget, false);
  assert.equal(plan.production_feasible, false);
  assert.ok(plan.production_blockers.includes("non_formal"));
  assert.ok(plan.production_blockers.includes("missing_condition:load_8"));
  assert.ok(plan.production_blockers.includes("do_request_budget_exceeded:load_0"));

  const fitted = planEstimate({
    pairs: 100,
    warmup: 100,
    loads: [0],
    doCoefficients: coefficients,
    doRequestBudget: 404 * 5,
  });
  assert.equal(fitted.conditions[0].within_do_budget, true);
  assert.throws(
    () => normalizeDoCoefficients({ check_true: -1 }),
    /DO coefficient check_true/,
  );
  assert.throws(
    () => normalizeDoCoefficients({ check_true: 0 }),
    /DO coefficient check_true/,
  );
  assert.throws(
    () => normalizeDoCoefficients({ check_true: 0.5 }),
    /DO coefficient check_true.*>= 1/,
  );
  assert.throws(
    () => normalizeDoCoefficients({ placement: Number.NaN }),
    /DO coefficient placement/,
  );
  assert.throws(
    () => normalizeDoCoefficients({ placement: Number.POSITIVE_INFINITY }),
    /DO coefficient placement/,
  );
});

test("production_feasibleはB2の4条件・DO上限・明示予算・fits_request_cap・formalを反映し不完全時は不可", () => {
  const coefficients = { check_true: 1, check_false: 1, placement: 1 };
  const base = {
    pairs: 1000,
    warmup: 100,
    loads: [0, 8],
    doCoefficients: coefficients,
  };
  const quotaOver = planEstimate({ ...base, maxRequests: 19804, doRequestBudget: 40000 });
  assert.ok(quotaOver.production_blockers.includes("do_quota_exceeded"));
  assert.equal(quotaOver.production_feasible, false);

  const missingBudget = planEstimate({ ...base, maxRequests: 19804 });
  assert.ok(missingBudget.production_blockers.includes("missing_do_budget"));
  assert.equal(missingBudget.production_feasible, false);

  const shortCap = planEstimate({ ...base, maxRequests: 2204, doRequestBudget: 40000 });
  assert.ok(shortCap.production_blockers.includes("request_cap_insufficient:load_8"));
  assert.equal(shortCap.production_feasible, false);

  const overBudget = planEstimate({ ...base, maxRequests: 19804, doRequestBudget: 1000 });
  assert.ok(overBudget.production_blockers.includes("do_request_budget_exceeded:load_0"));
  assert.ok(overBudget.production_blockers.includes("do_request_budget_exceeded:load_8"));
  assert.equal(overBudget.production_feasible, false);

  const missingLoad = planEstimate({
    ...base,
    loads: [0],
    maxRequests: 19804,
    doRequestBudget: 40000,
  });
  assert.ok(missingLoad.production_blockers.includes("missing_condition:load_8"));
  assert.equal(missingLoad.production_feasible, false);
});

test("50/100対のB1短縮は正式扱いせず、正式条件は1000対・暖機100", () => {
  for (const pairs of [50, 100]) {
    const formal = classifyFormal(pairs, 100);
    assert.equal(formal.eligible, false);
    assert.equal(formal.qualification, "non_formal");
    assert.equal(formal.b1_short, true);
    assert.equal(formal.b1_short_is_formal, false);
    assert.deepEqual(formal.b1_short_counts, [50, 100]);
    assert.ok(formal.reasons.includes("pairs_below_1000"));
    const plan = planEstimate({ pairs, warmup: 100, loads: [0] });
    assert.equal(plan.formal, false);
    assert.equal(plan.qualification, "non_formal");
    assert.equal(plan.formal_requirements.b1_short, true);
    assert.equal(plan.production_feasible, false);
    assert.ok(plan.production_blockers.includes("non_formal"));
  }
  // B1 縮小案の例: 50対/100対、warmup 各5、上限 初回120/次回2400、係数各10。
  const b1First = planEstimate({
    pairs: 50,
    warmup: 5,
    loads: [0],
    maxRequests: 120,
    doCoefficients: DEFAULT_DO_COEFFICIENTS,
    doRequestBudget: 1200,
  });
  assert.equal(b1First.formal, false);
  assert.equal(b1First.conditions[0].request_cap, 120);
  assert.equal(b1First.conditions[0].planned_http_requests, 114);
  assert.equal(b1First.conditions[0].fits_request_cap, true);
  assert.equal(b1First.conditions[0].max_do_requests, 1200);
  assert.ok(b1First.production_blockers.includes("non_formal"));
  const b1Next = planEstimate({
    pairs: 100,
    warmup: 5,
    loads: [8],
    maxRequests: 2400,
    doCoefficients: DEFAULT_DO_COEFFICIENTS,
    doRequestBudget: 24000,
  });
  assert.equal(b1Next.formal, false);
  assert.equal(b1Next.conditions[0].request_cap, 2400);
  assert.equal(b1Next.conditions[0].planned_http_requests, 4 + 2 * 105 + 8 * 2 * 105);
  assert.equal(b1Next.conditions[0].fits_request_cap, true);
  assert.equal(b1Next.conditions[0].max_do_requests, 24000);
  assert.equal(b1Next.totals.morning_night_max_do_requests, 48000);
  assert.ok(b1Next.production_blockers.includes("do_quota_exceeded"));
  assert.ok(b1Next.production_blockers.includes("missing_condition:load_0"));
  const formal = classifyFormal(1000, 100);
  assert.equal(formal.eligible, true);
  assert.equal(formal.qualification, "formal");
  assert.equal(formal.b1_short, false);
  const weakWarmup = classifyFormal(1000, 99);
  assert.equal(weakWarmup.eligible, false);
  assert.ok(weakWarmup.reasons.includes("warmup_below_100"));
});

test("固定HTTPSオリジン・トークン・warehouse_id・実行上限の検証", () => {
  assert.equal(validateOrigin("https://edge.example.test/"), "https://edge.example.test");
  for (const bad of [
    "http://edge.example.test",
    "https://edge.example.test/path",
    "https://edge.example.test/?x=1",
    "https://edge.example.test/#x",
    "https://user:pass@edge.example.test",
    "https://edge.example.test extra",
    "",
  ]) {
    assert.throws(() => validateOrigin(bad), /SHIROKUMA_EDGE_URL/);
  }
  assert.equal(validateSqlToken(TOKEN), TOKEN);
  assert.throws(() => validateSqlToken("session-secret-token-value"), /lho/);
  assert.throws(() => validateSqlToken(`lho.${"A".repeat(43)}`), /lho/);
  assert.throws(() => validateSqlToken(lhoToken("abc")), /lho/);
  assert.throws(() => validateSqlToken(lhoToken("0")), /timestamp/);
  assert.throws(() => validateSqlToken(`lho.1798363200000.${"A".repeat(42)}`), /lho/);
  assert.throws(() => validateSqlToken(`${TOKEN}.extra`), /lho/);
  assert.throws(() => validateSqlToken("lhp.pat"), /PAT/);
  assert.throws(() => validateSqlToken("lhc.cli"), /CLI/);
  assert.throws(() => validateSqlToken("has space"), /invalid characters/);
  assert.equal(validateWarehouseId(WAREHOUSE_ID), WAREHOUSE_ID);
  assert.throws(() => validateWarehouseId("ABCDEF"), /32 lowercase hexadecimal/);

  const env = {
    SHIROKUMA_EDGE_URL: ORIGIN,
    SHIROKUMA_SQL_SESSION_TOKEN: TOKEN,
    SHIROKUMA_SQL_TOKEN: TOKEN_ALT,
  };
  assert.throws(
    () => parseCli(["--execute", "--warehouse-id", WAREHOUSE_ID], env),
    (error) => /differ/.test(error.message) && !error.message.includes(TOKEN),
  );
  const envAlias = {
    SHIROKUMA_EDGE_URL: ORIGIN,
    SHIROKUMA_SQL_TOKEN: TOKEN_ALT,
    CF_ACCESS_CLIENT_ID: "client-id",
    CF_ACCESS_CLIENT_SECRET: CLIENT_SECRET,
  };
  const parsed = parseCli(
    [
      "--execute",
      "--pairs",
      "1",
      "--warmup",
      "0",
      "--warehouse-id",
      WAREHOUSE_ID,
      "--do-budget",
      "60",
    ],
    envAlias,
  );
  assert.equal(parsed.mode, "execute");
  assert.equal(parsed.config.token, TOKEN_ALT);
  assert.equal(parsed.config.access.kind, "service");
  assert.equal(parsed.config.load, 0);
  assert.equal(parsed.config.maxRequests, 6);
  assert.equal(parsed.config.doRequestBudget, 60);
  // --execute は明示 do-budget 必須。最大 DO 見積もり（上限×最大係数）を超えたら通信前に拒否。
  assert.throws(
    () =>
      parseCli(["--execute", "--pairs", "1", "--warmup", "0", "--warehouse-id", WAREHOUSE_ID], envAlias),
    /--do-budget is required/,
  );
  assert.throws(
    () =>
      parseCli(
        [
          "--execute",
          "--pairs",
          "1",
          "--warmup",
          "0",
          "--warehouse-id",
          WAREHOUSE_ID,
          "--do-budget",
          "59",
        ],
        envAlias,
      ),
    /below the maximum DO request estimate 60/,
  );
  // --do-budget 自体が 40000 を超えたら通信前に拒否する。
  assert.throws(
    () =>
      parseCli(
        [
          "--execute",
          "--pairs",
          "1",
          "--warmup",
          "0",
          "--warehouse-id",
          WAREHOUSE_ID,
          "--do-budget",
          "40001",
        ],
        envAlias,
      ),
    /--do-budget 40001 exceeds DO quota 40000/,
  );
  // B1 は4条件の本測定ではないため、当該条件の予算と4万の小さい方で判定する。
  const b1Parsed = parseCli(
    [
      "--execute",
      "--pairs",
      "100",
      "--warmup",
      "5",
      "--load",
      "8",
      "--max-requests",
      "2400",
      "--warehouse-id",
      WAREHOUSE_ID,
      "--do-budget",
      "24000",
    ],
    envAlias,
  );
  assert.equal(b1Parsed.mode, "execute");
  assert.equal(b1Parsed.config.maxRequests, 2400);
  assert.equal(b1Parsed.config.doRequestBudget, 24000);
  assert.throws(
    () => parseCli(["--do-check-true", "0"], {}),
    /must be a finite number >= 1/,
  );
  assert.throws(
    () => parseCli(["--do-check-false", "0.5"], {}),
    /must be a finite number >= 1/,
  );
  assert.throws(
    () =>
      parseCli(
        ["--execute", "--pairs", "1", "--warmup", "0", "--warehouse-id", WAREHOUSE_ID, "--max-requests", "5"],
        envAlias,
      ),
    /max-requests must be at least 6/,
  );
  assert.throws(() => parseCli(["--load", "4"], {}), /--load must be 0 or 8/);
  assert.throws(() => parseCli(["--unknown", "1"], {}), /unknown option/);
});

test("固定probeとplacementだけを旧版互換ヘッダで送り、サーバp95と配置を記録する", async () => {
  const server = makeMockServer({ trueMs: 10.5, falseMs: 5.5 });
  const fixedClock = Date.parse("2026-12-27T00:15:00.000Z");
  const report = await runProbe(
    baseConfig({ pairs: 2, warmup: 1, maxRequests: 10, label: "local-check" }),
    { fetchImpl: server.fetchImpl, clock: () => fixedClock, random: () => 0.1 },
  );
  assert.equal(server.calls.length, 10);
  assert.equal(report.schema, SCHEMA);
  assert.equal(report.base, ORIGIN);
  assert.equal(report.label, "local-check");
  assert.equal(report.started_at, new Date(fixedClock).toISOString());
  assert.equal(report.at, new Date(fixedClock).toISOString());
  assert.equal(Date.parse(report.started_at) <= Date.parse(report.at), true);
  assert.equal(report.load, 0);
  assert.deepEqual(report.load_stats, { requests: 0, errors: 0 });
  assert.equal(report.results.length, 1);
  assert.equal(report.results[0].path, 2);
  assert.equal(report.results[0].sql, "SELECT 1");
  assert.equal(report.results[0].pairs, 2);
  assert.equal(report.results[0].warmup, 1);
  assert.deepEqual(report.results[0].server.added_ms, { p50: 5, p95: 5, p99: 5 });
  assert.deepEqual(report.results[0].server.with_ms, { p50: 10.5, p95: 10.5, p99: 10.5 });
  assert.deepEqual(report.results[0].server.without_ms, { p50: 5.5, p95: 5.5, p99: 5.5 });
  assert.equal(report.placement.account.colo, "KIX");
  assert.equal(report.placement.gate.colo, "NRT");
  assert.equal(typeof report.cold_ms.gate_first_probe, "number");
  assert.equal(report.formal, false);
  assert.equal(report.limits.requests_sent, 10);
  assert.equal(report.limits.max_requests, 10);
  assert.equal(report.limits.request_cap_reached, true);
  assert.equal(report.usage.requests.total_requests, 10);
  assert.equal(report.usage.http_requests_sent, 10);
  assert.equal(report.usage.do_requests.total, 100);
  assert.equal(report.usage.max_do_requests, 10 * 10);
  assert.equal(report.usage.max_do_requests_detail.max_coefficient, 10);
  assert.equal(report.usage.max_do_requests_detail.max_do_requests, 100);
  assert.equal(report.usage.within_do_budget, true);
  assert.equal(report.network_retries, 0);

  const probeCalls = server.calls.filter((call) => call.url.pathname === PROBE_PATH);
  const placementCalls = server.calls.filter((call) => call.url.pathname === PLACEMENT_PATH);
  assert.equal(probeCalls.length, 8);
  assert.equal(placementCalls.length, 2);
  for (const call of server.calls) {
    assert.equal(call.url.origin, ORIGIN);
    assert.equal(call.init.method, "POST");
    assert.equal(call.init.redirect, "manual");
    assert.equal(call.init.headers["content-type"], "application/json");
    assert.equal(call.init.headers.authorization, `Bearer ${TOKEN}`);
    assert.equal(call.init.headers["cf-access-token"], ACCESS_TOKEN);
  }
  for (const call of probeCalls) {
    assert.deepEqual(Object.keys(call.body).sort(), ["check", "path", "sql", "warehouse_id"]);
    assert.equal(call.body.path, 2);
    assert.equal(call.body.sql, "SELECT 1");
    assert.equal(call.body.warehouse_id, WAREHOUSE_ID);
    assert.equal(typeof call.body.check, "boolean");
  }
  for (const call of placementCalls) {
    assert.deepEqual(Object.keys(call.body), ["warehouse_id"]);
    assert.equal(call.body.warehouse_id, WAREHOUSE_ID);
  }
  const text = JSON.stringify(report);
  assert.ok(!text.includes(TOKEN));
  assert.ok(!text.includes(ACCESS_TOKEN));
});

test("並行8本の負荷も固定probeだけを使い、上限先着や負荷エラーは即時失敗する", async () => {
  const server = makeMockServer();
  const report = await runProbe(
    baseConfig({ pairs: 4, warmup: 0, load: 8, maxRequests: 1000 }),
    { fetchImpl: server.fetchImpl },
  );
  assert.equal(report.load, 8);
  assert.ok(report.load_stats.requests > 0);
  assert.equal(report.load_stats.errors, 0);
  assert.ok(report.limits.requests_sent <= 1000);
  assert.equal(report.limits.max_requests, 1000);
  assert.equal(report.usage.requests.total_requests, report.limits.requests_sent);
  assert.ok(report.usage.requests.load_probes >= report.load_stats.requests);
  assert.equal(server.calls.filter((call) => call.url.pathname === "/v1/sql").length, 0);
  assert.equal(server.calls.filter((call) => call.url.pathname === PLACEMENT_PATH).length, 2);
  for (const call of server.calls.filter((entry) => entry.url.pathname === PROBE_PATH)) {
    assert.deepEqual(Object.keys(call.body).sort(), ["check", "path", "sql", "warehouse_id"]);
    assert.equal(call.body.path, 2);
    assert.equal(call.body.sql, "SELECT 1");
  }

  // 並行負荷の枠が測定途中に尽きたら、load=8 維持不能として即時失敗する。
  const tight = makeMockServer();
  await assert.rejects(
    runProbe(baseConfig({ pairs: 2, warmup: 0, load: 8, maxRequests: 16 }), {
      fetchImpl: tight.fetchImpl,
    }),
    (error) => {
      assert.equal(error.code, "load_cap");
      assert.match(error.message, /request limit/);
      assert.equal(typeof error.sent, "number");
      assert.ok(error.sent > 0 && error.sent <= 16);
      assert.equal(typeof error.started_at, "string");
      return true;
    },
  );
  assert.ok(tight.calls.length < 16);

  // 負荷リクエストのエラーも即時失敗し、新規送信を止める。
  let trueProbes = 0;
  const failing = makeMockServer({
    handler(call) {
      if (call.url.pathname === PROBE_PATH && call.body.check === true) {
        trueProbes++;
        if (trueProbes > 2) return jsonResponse({ error: "load failed" }, { status: 500 });
      }
    },
  });
  await assert.rejects(
    runProbe(baseConfig({ pairs: 50, warmup: 0, load: 8, maxRequests: 1000 }), {
      fetchImpl: failing.fetchImpl,
    }),
    (error) => error.code === "http" && error.sent === failing.calls.length,
  );
  assert.ok(failing.calls.length < 30);

  // 事前に要求した総リクエスト上限の最小未満は、通信前に拒否する。
  const untouched = makeMockServer();
  await assert.rejects(
    runProbe(baseConfig({ pairs: 1, warmup: 0, load: 8, maxRequests: 13 }), {
      fetchImpl: untouched.fetchImpl,
    }),
    (error) => error.code === "usage",
  );
  assert.equal(untouched.calls.length, 0);
});

test("リダイレクトは追わず、エラーで応答本文・URL・秘密を返さない", async () => {
  const bodyMarker = "RESPONSE-BODY-ONLY-MARKER";
  const urlMarker = "secret-url-marker";
  const redirected = makeMockServer({
    handler() {
      return {
        status: 302,
        ok: false,
        headers: { get: () => `https://${urlMarker}.example/${TOKEN}` },
        text: async () => bodyMarker,
      };
    },
  });
  await assert.rejects(
    runProbe(baseConfig(), { fetchImpl: redirected.fetchImpl }),
    (error) => {
      assert.equal(error.code, "redirect");
      assert.match(error.message, /redirect rejected/);
      assert.ok(!error.message.includes(TOKEN));
      assert.ok(!error.message.includes(bodyMarker));
      assert.ok(!error.message.includes(urlMarker));
      return true;
    },
  );
  assert.equal(redirected.calls.length, 1);

  const echoed = makeMockServer({
    handler() {
      return jsonResponse({ error: `bad token ${TOKEN} ${ACCESS_TOKEN} ${bodyMarker}` }, { status: 500 });
    },
  });
  await assert.rejects(
    runProbe(baseConfig(), { fetchImpl: echoed.fetchImpl }),
    (error) => {
      assert.equal(error.code, "http");
      assert.equal(error.message, `${PROBE_PATH} HTTP 500`);
      assert.ok(!error.message.includes(TOKEN));
      assert.ok(!error.message.includes(ACCESS_TOKEN));
      assert.ok(!error.message.includes(bodyMarker));
      return true;
    },
  );

  const network = makeMockServer({
    handler() {
      throw new Error(`failed at https://${urlMarker}.example/?token=${TOKEN}`);
    },
  });
  await assert.rejects(
    runProbe(baseConfig(), { fetchImpl: network.fetchImpl }),
    (error) => {
      assert.equal(error.code, "network");
      assert.equal(error.sent, 1);
      assert.ok(!error.message.includes(TOKEN));
      assert.ok(!error.message.includes(urlMarker));
      assert.ok(!error.message.includes("failed at"));
      return true;
    },
  );
  // 再試行はしない。全送信試行を上限に数え、失敗は即時。
  assert.equal(network.calls.length, 1);

  const stdout = capture();
  const stderr = capture();
  const code = await runCli(
    [
      "--execute",
      "--pairs",
      "1",
      "--warmup",
      "0",
      "--warehouse-id",
      WAREHOUSE_ID,
      "--do-budget",
      "40000",
    ],
    {
      env: {
        SHIROKUMA_EDGE_URL: ORIGIN,
        SHIROKUMA_SQL_SESSION_TOKEN: TOKEN,
        SHIROKUMA_ACCESS_TOKEN: ACCESS_TOKEN,
      },
      stdout,
      stderr,
      fetchImpl: makeMockServer({
        handler() {
          return jsonResponse({ error: `${TOKEN} ${ACCESS_TOKEN} ${bodyMarker}` }, { status: 500 });
        },
      }).fetchImpl,
    },
  );
  assert.equal(code, 1);
  assert.equal(stdout.value, "");
  assert.ok(!stderr.value.includes(TOKEN));
  assert.ok(!stderr.value.includes(ACCESS_TOKEN));
  assert.ok(!stderr.value.includes(bodyMarker));
  assert.match(stderr.value, /observation-probe:/);
  // エラー時も台帳用に安全な送信済件数だけを残す。
  assert.match(stderr.value, /\(sent=1\)/);
});

test("x-shirokuma-server-msが全対で有効でない応答・偽装・placement不備は失敗する", async () => {
  for (const badHeader of [undefined, "", "-1", "abc", "NaN", "20.0004"]) {
    const server = makeMockServer();
    const fetchImpl = (url, init) => {
      const parsed = new URL(String(url));
      const body = JSON.parse(init.body);
      if (parsed.pathname === PROBE_PATH && body.check === false) {
        server.calls.push({ url: parsed, init, body });
        const response = jsonResponse({ version: 1 });
        if (badHeader !== undefined) response.headers = { get: () => badHeader };
        return response;
      }
      return server.fetchImpl(url, init);
    };
    await assert.rejects(
      runProbe(baseConfig({ pairs: 1, warmup: 0 }), { fetchImpl }),
      (error) => error.code === "server_timing" && /x-shirokuma-server-ms/.test(error.message),
    );
  }

  const spoofed = makeMockServer({
    handler(call) {
      if (call.url.pathname === PROBE_PATH && call.body.check === false) {
        return jsonResponse({ version: 1, __server_ms: 1 });
      }
    },
  });
  await assert.rejects(
    runProbe(baseConfig({ pairs: 1, warmup: 0 }), { fetchImpl: spoofed.fetchImpl }),
    (error) => error.code === "response" && /must not contain __server_ms/.test(error.message),
  );

  const badPlacement = makeMockServer({
    placement: { request_colo: "NRT", edge: { colo: "NRT" }, account: { colo: "KIX" } },
  });
  await assert.rejects(
    runProbe(baseConfig({ pairs: 1, warmup: 0 }), { fetchImpl: badPlacement.fetchImpl }),
    (error) => error.code === "placement" && /account\/gate colo/.test(error.message),
  );

  const failedPlacement = makeMockServer({
    handler(call) {
      if (call.url.pathname === PLACEMENT_PATH) {
        return jsonResponse({ error: "placement failure body" }, { status: 503 });
      }
    },
  });
  await assert.rejects(
    runProbe(baseConfig({ pairs: 1, warmup: 0 }), { fetchImpl: failedPlacement.fetchImpl }),
    (error) => error.code === "http" && !error.message.includes("placement failure body"),
  );
});

test("期間上限と中断で止まり、事前中断では通信しない", async () => {
  const slow = {
    calls: 0,
    fetchImpl(url, init) {
      this.calls++;
      return new Promise((_, reject) => {
        const fail = () => reject(Object.assign(new Error("aborted"), { name: "AbortError" }));
        if (init.signal.aborted) fail();
        else init.signal.addEventListener("abort", fail, { once: true });
      });
    },
  };
  const start = nowMs();
  await assert.rejects(
    runProbe(baseConfig({ maxDurationMs: 25 }), {
      fetchImpl: slow.fetchImpl.bind(slow),
      perRequestTimeoutMs: 5_000,
    }),
    (error) => error.code === "timeout" && /time limit/.test(error.message) && error.sent === 1,
  );
  assert.ok(nowMs() - start < 1_000);
  assert.equal(slow.calls, 1);

  const pre = new AbortController();
  pre.abort(new Error("stop"));
  const untouched = makeMockServer();
  await assert.rejects(
    runProbe(baseConfig(), { fetchImpl: untouched.fetchImpl, signal: pre.signal }),
    (error) => error.code === "interrupted" && error.sent === 0,
  );
  assert.equal(untouched.calls.length, 0);

  const stdout = capture();
  const stderr = capture();
  const code = await runCli(
    ["--execute", "--pairs", "1", "--warmup", "0", "--warehouse-id", WAREHOUSE_ID, "--max-requests", "5"],
    {
      env: { SHIROKUMA_EDGE_URL: ORIGIN, SHIROKUMA_SQL_SESSION_TOKEN: TOKEN },
      stdout,
      stderr,
      fetchImpl: () => {
        throw new Error("must not call network");
      },
    },
  );
  assert.equal(code, 2);
  assert.match(stderr.value, /max-requests must be at least 6/);
});

test("CLI実行はサービスAccessヘッダを使い、出力・ファイルに秘密を書かない", async () => {
  const server = makeMockServer();
  const stdout = capture();
  const stderr = capture();
  const code = await runCli(
    [
      "--execute",
      "--pairs",
      "2",
      "--warmup",
      "1",
      "--warehouse-id",
      WAREHOUSE_ID,
      "--label",
      "cli-check",
      "--do-check-true",
      "3",
      "--do-check-false",
      "2",
      "--do-placement",
      "4",
      "--do-budget",
      "40",
    ],
    {
      env: {
        SHIROKUMA_EDGE_URL: ORIGIN,
        SHIROKUMA_SQL_SESSION_TOKEN: TOKEN,
        CF_ACCESS_CLIENT_ID: "client-id",
        CF_ACCESS_CLIENT_SECRET: CLIENT_SECRET,
      },
      stdout,
      stderr,
      fetchImpl: server.fetchImpl,
      clock: () => Date.parse("2026-12-27T00:15:00.000Z"),
      random: () => 0.25,
    },
  );
  assert.equal(code, 0);
  assert.equal(stderr.value, "");
  const report = JSON.parse(stdout.value);
  assert.equal(report.label, "cli-check");
  assert.deepEqual(report.do_coefficients, { check_true: 3, check_false: 2, placement: 4 });
  assert.equal(report.usage.do_requests.total, 29);
  assert.equal(report.usage.max_do_requests, 40);
  assert.equal(report.usage.max_do_requests_detail.max_coefficient, 4);
  assert.equal(report.usage.within_do_budget, true);
  assert.match(report.started_at, /^\d{4}-\d{2}-\d{2}T/);
  assert.match(report.at, /^\d{4}-\d{2}-\d{2}T/);
  assert.ok(!stdout.value.includes(TOKEN));
  assert.ok(!stdout.value.includes(CLIENT_SECRET));
  for (const call of server.calls) {
    assert.equal(call.init.headers.authorization, `Bearer ${TOKEN}`);
    assert.equal(call.init.headers["CF-Access-Client-Id"], "client-id");
    assert.equal(call.init.headers["CF-Access-Client-Secret"], CLIENT_SECRET);
    assert.equal(call.init.headers["cf-access-token"], undefined);
  }

  // do-budget が最大 DO 見積もりを下回ると、通信前に拒否して何も送らない。
  const rejectedOut = capture();
  const rejectedErr = capture();
  let called = false;
  const rejected = await runCli(
    [
      "--execute",
      "--pairs",
      "2",
      "--warmup",
      "1",
      "--warehouse-id",
      WAREHOUSE_ID,
      "--do-check-true",
      "3",
      "--do-check-false",
      "2",
      "--do-placement",
      "4",
      "--do-budget",
      "39",
    ],
    {
      env: {
        SHIROKUMA_EDGE_URL: ORIGIN,
        SHIROKUMA_SQL_SESSION_TOKEN: TOKEN,
      },
      stdout: rejectedOut,
      stderr: rejectedErr,
      fetchImpl: () => {
        called = true;
        throw new Error("must not send");
      },
    },
  );
  assert.equal(rejected, 2);
  assert.equal(called, false);
  assert.equal(rejectedOut.value, "");
  assert.match(rejectedErr.value, /below the maximum DO request estimate 40/);
  assert.match(rejectedErr.value, /\(sent=0\)/);
  assert.ok(!rejectedErr.value.includes(TOKEN));

  const dir = mkdtempSync(join(tmpdir(), "observation-probe-test-"));
  try {
    const out = capture();
    const err = capture();
    const outPath = join(dir, "estimate.json");
    const exit = await runCli(["--estimate", "--pairs", "50", "--out", outPath], {
      env: {},
      stdout: out,
      stderr: err,
      fetchImpl: () => {
        throw new Error("must not call network");
      },
    });
    assert.equal(exit, 0);
    assert.equal(err.value, "");
    assert.equal(readFileSync(outPath, "utf8"), out.value);
    const estimate = JSON.parse(out.value);
    assert.equal(estimate.formal, false);
    assert.equal(estimate.formal_requirements.b1_short, true);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("サーバp95は3桁精度を維持し、20.004を20.00に丸めない", async () => {
  const server = makeMockServer({ trueMs: 25.004, falseMs: 5 });
  const report = await runProbe(baseConfig({ pairs: 1, warmup: 0 }), {
    fetchImpl: server.fetchImpl,
  });
  assert.equal(report.results[0].server.added_ms.p95, 20.004);
  assert.equal(report.results[0].server.with_ms.p95, 25.004);
  assert.equal(report.results[0].server.without_ms.p95, 5);
  const bundle = makeSyntheticBundle();
  const probe = structuredClone(bundle.p95.probes.find((entry) => entry.load === 0));
  probe.results[0].server.added_ms.p95 = report.results[0].server.added_ms.p95;
  bundle.p95 = { ...bundle.p95, probes: [probe, ...bundle.p95.probes.filter((entry) => entry.load !== 0)] };
  const result = evaluateBundle(bundle);
  assert.ok(result.failures.some((failure) => failure.code === "p95_alone_exceeded"));
});

test("最終応答後の期限・中断を再確認し、started_atとat(終了)を返す", async () => {
  const deadlineServer = {
    calls: 0,
    fetchImpl(url, init) {
      this.calls++;
      const parsed = new URL(String(url));
      const body = JSON.parse(init.body);
      if (parsed.pathname === PLACEMENT_PATH) {
        return { status: 200, ok: true, headers: { get: () => null }, text: async () => JSON.stringify(PLACEMENT) };
      }
      if (body.check === false) now = 1000;
      return jsonResponse({ version: 1 }, { serverMs: body.check ? 10 : 5 });
    },
  };
  let now = 0;
  await assert.rejects(
    runProbe(baseConfig({ pairs: 1, warmup: 0, maxDurationMs: 1_000 }), {
      fetchImpl: deadlineServer.fetchImpl.bind(deadlineServer),
      monotonic: () => now,
      random: () => 0.1,
      perRequestTimeoutMs: 5_000,
    }),
    (error) => error.code === "timeout" && error.sent === 6,
  );
  assert.equal(deadlineServer.calls, 6);

  const controller = new AbortController();
  let abortCalls = 0;
  const abortServer = {
    fetchImpl(url, init) {
      abortCalls++;
      const parsed = new URL(String(url));
      const body = JSON.parse(init.body);
      if (parsed.pathname === PLACEMENT_PATH) {
        return { status: 200, ok: true, headers: { get: () => null }, text: async () => JSON.stringify(PLACEMENT) };
      }
      if (body.check === false) controller.abort(new Error("late stop"));
      return jsonResponse({ version: 1 }, { serverMs: body.check ? 10 : 5 });
    },
  };
  await assert.rejects(
    runProbe(baseConfig({ pairs: 1, warmup: 0 }), {
      fetchImpl: abortServer.fetchImpl,
      signal: controller.signal,
      monotonic: () => 0,
      random: () => 0.1,
      perRequestTimeoutMs: 5_000,
    }),
    (error) => error.code === "interrupted" && error.sent === 6,
  );
  assert.equal(abortCalls, 6);

  let clockStep = 0;
  const started = Date.parse("2026-12-27T00:15:00.000Z");
  const server = makeMockServer();
  const report = await runProbe(baseConfig({ pairs: 1, warmup: 0 }), {
    fetchImpl: server.fetchImpl,
    clock: () => started + (clockStep++) * 1000,
    random: () => 0.1,
  });
  assert.equal(report.started_at, new Date(started).toISOString());
  assert.equal(report.at, new Date(started + 1000).toISOString());
  assert.ok(Date.parse(report.started_at) <= Date.parse(report.at));
});

test("負荷の末尾中断分もsentとusageに数える", { timeout: 10_000 }, async () => {
  const makeAbortable = (body, reqSignal) =>
    new Promise((resolve, reject) => {
      if (reqSignal.aborted) {
        reject(Object.assign(new Error("aborted"), { name: "AbortError" }));
        return;
      }
      const onAbort = () => {
        clearTimeout(timer);
        reject(Object.assign(new Error("aborted"), { name: "AbortError" }));
      };
      const timer = setTimeout(() => {
        reqSignal.removeEventListener("abort", onAbort);
        resolve(body);
      }, 5);
      reqSignal.addEventListener("abort", onAbort, { once: true });
    });
  const fetchImpl = (url, init) => {
    const parsed = new URL(String(url));
    const payload = JSON.parse(init.body);
    if (parsed.pathname === PLACEMENT_PATH) {
      return { status: 200, ok: true, headers: { get: () => null }, text: async () => JSON.stringify(PLACEMENT) };
    }
    if (payload.check === true) {
      return makeAbortable(jsonResponse({ version: 1 }, { serverMs: 10 }), init.signal);
    }
    return jsonResponse({ version: 1 }, { serverMs: 5 });
  };
  const report = await runProbe(baseConfig({ pairs: 8, warmup: 0, load: 8, maxRequests: 1000 }), {
    fetchImpl,
    random: () => 0.1,
  });
  assert.ok(report.load_stats.requests > 0);
  assert.ok(
    report.usage.requests.load_probes > report.load_stats.requests,
    "tail-aborted load attempts are included in usage",
  );
  assert.equal(report.usage.requests.total_requests, report.limits.requests_sent);
  assert.ok(report.usage.http_requests_sent <= 1000);
});

test("B1縮小案の両ケースを既定係数10で実行できる", { timeout: 20_000 }, async () => {
  // 50対・warmup5・load0・上限120・予算1200（最大DO 120×10=1200）
  const firstServer = makeMockServer();
  const first = await runProbe(
    baseConfig({
      pairs: 50,
      warmup: 5,
      load: 0,
      maxRequests: 120,
      doRequestBudget: 1200,
      doCoefficients: DEFAULT_DO_COEFFICIENTS,
    }),
    { fetchImpl: firstServer.fetchImpl },
  );
  assert.equal(first.formal, false);
  assert.equal(first.qualification, "non_formal");
  assert.equal(first.limits.max_requests, 120);
  assert.equal(first.limits.requests_sent, 114);
  assert.equal(first.usage.max_do_requests, 1200);
  assert.equal(first.do_request_budget, 1200);
  assert.equal(first.usage.within_do_budget, true);
  assert.equal(first.load_stats.requests, 0);

  // 100対・warmup5・load8・上限2400・予算24000（最大DO 2400×10=24000）
  const paced = makeMockServer();
  const fetchImpl = async (url, init) => {
    await new Promise((resolve) => setImmediate(resolve));
    if (init.signal?.aborted) {
      throw Object.assign(new Error("aborted"), { name: "AbortError" });
    }
    return paced.fetchImpl(url, init);
  };
  const second = await runProbe(
    baseConfig({
      pairs: 100,
      warmup: 5,
      load: 8,
      maxRequests: 2400,
      doRequestBudget: 24000,
      doCoefficients: DEFAULT_DO_COEFFICIENTS,
    }),
    { fetchImpl, random: () => 0.1 },
  );
  assert.equal(second.formal, false);
  assert.equal(second.load, 8);
  assert.equal(second.limits.max_requests, 2400);
  assert.ok(second.limits.requests_sent <= 2400);
  assert.equal(second.usage.max_do_requests, 24000);
  assert.equal(second.do_request_budget, 24000);
  assert.equal(second.usage.within_do_budget, true);
  assert.ok(second.load_stats.requests > 0);
  assert.equal(second.load_stats.errors, 0);
  assert.equal(second.usage.requests.total_requests, second.limits.requests_sent);
  assert.equal(second.usage.requests.load_probes, second.limits.requests_sent - 214);

  const tooLarge = makeMockServer();
  await assert.rejects(
    runProbe(baseConfig({ pairs: 1, warmup: 0, maxRequests: 6, doRequestBudget: 40001 }), {
      fetchImpl: tooLarge.fetchImpl,
    }),
    (error) => error.code === "usage" && /exceeds DO quota 40000/.test(error.message),
  );
  assert.equal(tooLarge.calls.length, 0);
});

test("既存の stage3b-observe 検証器の朝夜p95判定と互換", { timeout: 60_000 }, async () => {
  const reports = [];
  const times = [
    [Date.parse("2026-12-27T00:15:00.000Z"), 0],
    [Date.parse("2026-12-27T00:20:00.000Z"), 8],
    [Date.parse("2026-12-27T14:15:00.000Z"), 0],
    [Date.parse("2026-12-27T14:20:00.000Z"), 8],
  ];
  for (const [at, load] of times) {
    const server = makeMockServer({ trueMs: 9.5, falseMs: 4.5 });
    const report = await runProbe(
      baseConfig({
        pairs: 1000,
        warmup: 100,
        load,
        maxRequests: undefined,
        doCoefficients: { check_true: 1, check_false: 1, placement: 1 },
        label: `${load === 0 ? "alone" : "load"}-compat`,
      }),
      {
        fetchImpl: server.fetchImpl,
        clock: () => at,
      },
    );
    assert.equal(report.formal, true);
    assert.equal(report.qualification, "formal");
    assert.equal(typeof report.started_at, "string");
    assert.equal(typeof report.at, "string");
    assert.equal(report.usage.requests.total_requests, report.limits.requests_sent);
    if (load === 8) {
      assert.ok(report.load_stats.requests > 0);
      assert.equal(report.load_stats.errors, 0);
      assert.ok(report.usage.requests.load_probes >= report.load_stats.requests);
    }
    reports.push(report);
  }
  const bundle = makeSyntheticBundle();
  bundle.p95 = { ...bundle.p95, probes: reports };
  const result = evaluateBundle(bundle);
  const p95Check = result.checks.find((check) => check.id === "p95.authz");
  assert.ok(p95Check, "p95.authz check must exist");
  assert.equal(p95Check.status, "PASS");
  assert.equal(result.verdict, "REHEARSAL_PASS");
  assert.equal(result.production_eligible, false);
});
