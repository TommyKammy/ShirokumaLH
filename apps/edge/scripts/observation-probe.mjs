#!/usr/bin/env node
// 3E-01B B0-02: 正規認証の観測用クライアントとオフラインの使用量予行。
// - 接続先は環境変数 SHIROKUMA_EDGE_URL の固定 HTTPS オリジンだけ。リダイレクトは拒否する。
// - 観測専用 SQL セッショントークン（lho.<発行unix-ms>.<token>）は環境変数だけから読む。
// - 引数なしはネットワークを使わず、0/8 並行の消費・DO 予算見積もりだけを出す。
// - 実測は --execute を明示したときだけ。期間・総リクエスト上限・DO 予算・中断を守る。再試行はしない。
// - 送る probe は /v1/observation/authz-probe（path:2, sql:"SELECT 1"）と
//   /v1/observation/placement の固定だけで、並行負荷も同じ固定 probe だけを使う。
// - JSON は既存の scripts/stage3b-observe.mjs（probes/*.json）が読む形と互換にする。
import { writeFileSync } from "node:fs";
import { pathToFileURL } from "node:url";

export const SCHEMA = "observation-probe/v1";
export const ESTIMATE_SCHEMA = "observation-probe-estimate/v1";
export const FIXED_PATH = 2;
export const FIXED_SQL = "SELECT 1";
export const PROBE_PATH = "/v1/observation/authz-probe";
export const PLACEMENT_PATH = "/v1/observation/placement";
export const DEFAULT_PAIRS = 1000;
export const DEFAULT_WARMUP = 100;
export const FORMAL_PAIRS = 1000;
export const FORMAL_WARMUP = 100;
export const FORMAL_LOADS = Object.freeze([0, 8]);
export const B1_SHORT_PAIRS = Object.freeze([50, 100]);
export const LOAD_REQUESTS_MARGIN_PER_CLIENT = 256;
export const DO_QUOTA_LIMIT = 40_000;
export const DEFAULT_MAX_DURATION_SECONDS = 600;
export const DEFAULT_PER_REQUEST_TIMEOUT_MS = 30_000;
// 新経路（sessionIdentity / ownsSession / workbenchSession / 監査 / 配置 / Gate 等）を
// 含む安全側の仮値。B1 で実測して見直す。0 相当は許可しない。
export const DEFAULT_DO_COEFFICIENTS = Object.freeze({
  check_true: 10,
  check_false: 10,
  placement: 10,
});

const USAGE = `usage:
  node apps/edge/scripts/observation-probe.mjs [--estimate] [options]   # ネットワークなしの消費見積もり
  node apps/edge/scripts/observation-probe.mjs --execute [options]      # 明示実行（固定HTTPSオリジン）

common options:
  --pairs N               計測の対数（既定 1000。50/100 は B1 の短縮で正式扱いにしない）
  --warmup N              暖機の対数（既定 100）
  --do-check-true N       check=true の probe 1回あたりの DO 要求係数（既定 10・仮値）
  --do-check-false N      check=false の probe 1回あたりの DO 要求係数（既定 10・仮値）
  --do-placement N        placement 1回あたりの DO 要求係数（既定 10・仮値）
  --do-budget N           DO 要求の条件別予算上限（--execute では必須、40000超は不可）
  --max-requests N        総リクエスト上限（明示実行の既定は計測分＋並行8本は各8*(4*(warmup+pairs)+256)）
                         最大DO見積もりは上限×最大DO係数（再試行なし・二重算入なし）。
                         --execute は当該条件の予算とDO暫定枠40000の小さい方で判定（B1は単条件）。
                         B1を複数回実施する場合は4万枠の持ち越しを台帳で管理する。
  --label TEXT            JSON に残すラベル
  --window morning|night  任意。既存検証器の朝夜判定と矛盾しないことを示す
  --out FILE              結果 JSON の保存先
  --help                  この使い方

estimate only:
  --load 0|8              片方だけ見積もる（無指定は 0 と 8 の両方）

execute only:
  --execute               実行を明示（これがあるときだけネットワークを使う）
  --load 0|8              並行負荷の本数（既定 0）
  --max-duration-seconds N 実行時間の上限秒（既定 600）
  --warehouse-id ID       32桁の16進 warehouse_id（環境変数 SHIROKUMA_OBSERVATION_WAREHOUSE_ID も可）

environment (execute):
  SHIROKUMA_EDGE_URL      固定 HTTPS オリジン（パス・クエリ・ユーザー情報なし）
  SHIROKUMA_SQL_SESSION_TOKEN  正規ログイン後に POST /v1/sessions を
                         X-Shirokuma-Observation: 1 で開いた lho.<unix-ms>.<token>
                         （30分・観測専用。互換の別名: SHIROKUMA_SQL_TOKEN）
  SHIROKUMA_ACCESS_TOKEN  Access の cf-access-token（任意）
  CF_ACCESS_CLIENT_ID / CF_ACCESS_CLIENT_SECRET  Access サービストークン（任意）
`;

export class ProbeError extends Error {
  constructor(code, message) {
    super(message);
    this.name = "ProbeError";
    this.code = code;
  }
}

export class ProbeUsageError extends ProbeError {
  constructor(message) {
    super("usage", message);
    this.name = "ProbeUsageError";
  }
}

class ProbeControlError extends ProbeError {
  constructor(code, message, exitCode = 1) {
    super(code, message);
    this.name = "ProbeControlError";
    this.exitCode = exitCode;
  }
}

class LoadStop extends Error {
  constructor() {
    super("load stopped");
    this.name = "LoadStop";
  }
}

const isObject = (value) => value !== null && typeof value === "object" && !Array.isArray(value);
const round = (value, digits = 1) => Number(value.toFixed(digits));
const round6 = (value) => Number(value.toFixed(6));

function usageMessage(message) {
  return new ProbeUsageError(message);
}

function parseInteger(value, name, min) {
  if (typeof value !== "string" || !/^-?\d+$/.test(value.trim())) {
    throw usageMessage(`${name} must be an integer`);
  }
  const number = Number(value);
  if (!Number.isSafeInteger(number) || number < min) {
    throw usageMessage(`${name} must be an integer >= ${min}`);
  }
  return number;
}

function parseNumber(value, name, { min = 0, exclusiveMin = false } = {}) {
  if (typeof value !== "string" || value.trim() === "") {
    throw usageMessage(`${name} must be a number`);
  }
  const number = Number(value);
  if (!Number.isFinite(number) || (exclusiveMin ? number <= min : number < min)) {
    throw usageMessage(`${name} must be a finite number ${exclusiveMin ? ">" : ">="} ${min}`);
  }
  return number;
}

function parseLoad(value) {
  const number = parseInteger(value, "--load", 0);
  if (![0, 8].includes(number)) throw usageMessage("--load must be 0 or 8");
  return number;
}

export function validateOrigin(value) {
  if (typeof value !== "string" || value.trim() === "") {
    throw usageMessage("SHIROKUMA_EDGE_URL is required (a fixed HTTPS origin)");
  }
  if (value !== value.trim() || /[\u0000-\u001f\u007f\s]/.test(value)) {
    throw usageMessage("SHIROKUMA_EDGE_URL must be a plain origin without whitespace");
  }
  let url;
  try {
    url = new URL(value);
  } catch {
    throw usageMessage("SHIROKUMA_EDGE_URL is not a URL");
  }
  if (url.protocol !== "https:") throw usageMessage("SHIROKUMA_EDGE_URL must be an HTTPS origin");
  if (url.username !== "" || url.password !== "") throw usageMessage("SHIROKUMA_EDGE_URL must not contain user info");
  if (url.pathname !== "/" || url.search !== "" || url.hash !== "") {
    throw usageMessage("SHIROKUMA_EDGE_URL must be an origin without path, query, or fragment");
  }
  return url.origin;
}

export function validateSqlToken(value) {
  if (typeof value !== "string" || value === "") {
    throw usageMessage("a short-lived observation SQL session token is required from the environment");
  }
  if (value.length > 4096 || /[\u0000-\u0020\u007f]/.test(value)) {
    throw usageMessage("the SQL session token contains invalid characters");
  }
  if (value.startsWith("lhp.") || value.startsWith("lhc.")) {
    throw usageMessage("PAT and CLI tokens are not accepted; use an observation SQL session token");
  }
  const match = /^lho\.(\d+)\.([A-Za-z0-9_-]{43})$/.exec(value);
  if (match === null) {
    throw usageMessage("the token must have the full lho.<issued-unix-ms>.<token> observation session form");
  }
  const issuedMs = Number(match[1]);
  if (!Number.isSafeInteger(issuedMs) || issuedMs <= 0) {
    throw usageMessage("the lho token issue timestamp is invalid");
  }
  return value;
}

export function validateWarehouseId(value) {
  if (typeof value !== "string" || !/^[0-9a-f]{32}$/.test(value)) {
    throw usageMessage("warehouse_id must be 32 lowercase hexadecimal characters");
  }
  return value;
}

function readSqlTokenFromEnv(env) {
  const keys = ["SHIROKUMA_SQL_SESSION_TOKEN", "SHIROKUMA_SQL_TOKEN"];
  const present = keys.filter((key) => typeof env?.[key] === "string" && env[key] !== "");
  if (present.length === 0) {
    throw usageMessage("set SHIROKUMA_SQL_SESSION_TOKEN (or SHIROKUMA_SQL_TOKEN) to a short-lived SQL session token");
  }
  if (present.length > 1 && env[present[0]] !== env[present[1]]) {
    throw usageMessage("SHIROKUMA_SQL_SESSION_TOKEN and SHIROKUMA_SQL_TOKEN differ; set only one");
  }
  return validateSqlToken(env[present[0]]);
}

function validateHeaderSecret(value, name) {
  if (typeof value !== "string" || value === "" || /[\r\n\u0000]/.test(value)) {
    throw usageMessage(`${name} contains invalid characters`);
  }
  return value;
}

function normalizeAccess(access) {
  if (access === undefined || access === null || access.kind === "none") return { kind: "none", secrets: [] };
  if (!isObject(access)) throw usageMessage("invalid Access configuration");
  if (access.kind === "cf-access-token") {
    const value = validateHeaderSecret(access.value, "SHIROKUMA_ACCESS_TOKEN");
    return { kind: "cf-access-token", value, secrets: [value] };
  }
  if (access.kind === "service") {
    const id = validateHeaderSecret(access.id, "CF_ACCESS_CLIENT_ID");
    const secret = validateHeaderSecret(access.secret, "CF_ACCESS_CLIENT_SECRET");
    return { kind: "service", id, secret, secrets: [secret] };
  }
  throw usageMessage("invalid Access configuration");
}

function readAccessFromEnv(env) {
  const accessToken = env.SHIROKUMA_ACCESS_TOKEN;
  const clientId = env.CF_ACCESS_CLIENT_ID;
  const clientSecret = env.CF_ACCESS_CLIENT_SECRET;
  if (typeof accessToken === "string" && accessToken !== "") {
    return normalizeAccess({ kind: "cf-access-token", value: accessToken });
  }
  const hasId = typeof clientId === "string" && clientId !== "";
  const hasSecret = typeof clientSecret === "string" && clientSecret !== "";
  if (hasId || hasSecret) {
    if (!hasId || !hasSecret) {
      throw usageMessage("CF_ACCESS_CLIENT_ID and CF_ACCESS_CLIENT_SECRET must be set together");
    }
    return normalizeAccess({ kind: "service", id: clientId, secret: clientSecret });
  }
  return normalizeAccess(null);
}

export function normalizeDoCoefficients(input) {
  if (input === undefined || input === null) return { ...DEFAULT_DO_COEFFICIENTS };
  if (!isObject(input)) throw usageMessage("DO coefficients must be an object");
  const output = { ...DEFAULT_DO_COEFFICIENTS };
  for (const key of ["check_true", "check_false", "placement"]) {
    if (input[key] === undefined) continue;
    const value = typeof input[key] === "string" ? Number(input[key]) : input[key];
    if (typeof value !== "number" || !Number.isFinite(value) || value < 1) {
      throw usageMessage(`DO coefficient ${key} must be a finite number >= 1`);
    }
    output[key] = value;
  }
  return output;
}

export function classifyFormal(pairs, warmup) {
  const reasons = [];
  if (!Number.isSafeInteger(pairs) || pairs < 1) throw usageMessage("pairs must be a positive integer");
  if (!Number.isSafeInteger(warmup) || warmup < 0) throw usageMessage("warmup must be an integer >= 0");
  if (pairs < FORMAL_PAIRS) reasons.push("pairs_below_1000");
  if (warmup < FORMAL_WARMUP) reasons.push("warmup_below_100");
  return {
    eligible: reasons.length === 0,
    qualification: reasons.length === 0 ? "formal" : "non_formal",
    required_pairs: FORMAL_PAIRS,
    required_warmup: FORMAL_WARMUP,
    reasons,
    b1_short: B1_SHORT_PAIRS.includes(pairs),
    b1_short_counts: [...B1_SHORT_PAIRS],
    b1_short_is_formal: false,
  };
}

function validateWorkload({ pairs, warmup, load }) {
  if (!Number.isSafeInteger(pairs) || pairs < 1) throw usageMessage("pairs must be a positive integer");
  if (!Number.isSafeInteger(warmup) || warmup < 0) throw usageMessage("warmup must be an integer >= 0");
  if (![0, 8].includes(load)) throw usageMessage("load must be 0 or 8");
}

/** 1条件のリクエスト数と、DO係数から見積もる DO 要求数を返す。 */
export function calculateUsage({
  pairs = DEFAULT_PAIRS,
  warmup = DEFAULT_WARMUP,
  load = 0,
  loadRequests = 0,
  doCoefficients = DEFAULT_DO_COEFFICIENTS,
  coldProbes = 2,
  placementRequests = 2,
} = {}) {
  validateWorkload({ pairs, warmup, load });
  if (!Number.isFinite(loadRequests) || loadRequests < 0) {
    throw usageMessage("loadRequests must be a finite number >= 0");
  }
  if (!Number.isSafeInteger(coldProbes) || coldProbes < 0) throw usageMessage("coldProbes must be >= 0");
  if (!Number.isSafeInteger(placementRequests) || placementRequests < 0) {
    throw usageMessage("placementRequests must be >= 0");
  }
  const coefficients = normalizeDoCoefficients(doCoefficients);
  const warmupProbes = warmup * 2;
  const measuredProbes = pairs * 2;
  const baseRequests = coldProbes + placementRequests + warmupProbes + measuredProbes;
  const checkTrueProbes = coldProbes + warmup + pairs + loadRequests;
  const checkFalseProbes = warmup + pairs;
  const doCheckTrue = round6(checkTrueProbes * coefficients.check_true);
  const doCheckFalse = round6(checkFalseProbes * coefficients.check_false);
  const doPlacement = round6(placementRequests * coefficients.placement);
  return {
    requests: {
      cold_probes: coldProbes,
      placement: placementRequests,
      warmup_probes: warmupProbes,
      measured_probes: measuredProbes,
      load_probes: round6(loadRequests),
      base_requests: baseRequests,
      total_requests: round6(baseRequests + loadRequests),
    },
    do_requests: {
      check_true_probes: round6(checkTrueProbes),
      check_false_probes: round6(checkFalseProbes),
      placement_requests: placementRequests,
      coefficients,
      check_true: doCheckTrue,
      check_false: doCheckFalse,
      placement: doPlacement,
      total: round6(doCheckTrue + doCheckFalse + doPlacement),
    },
  };
}

function baseRequestCount(pairs, warmup) {
  return 4 + 2 * (warmup + pairs);
}

function plannedLoadRequests(pairs, warmup, load) {
  return load > 0 ? load * 2 * (warmup + pairs) : 0;
}

function defaultMaxRequests(pairs, warmup, load) {
  const base = baseRequestCount(pairs, warmup);
  return load > 0
    ? base + load * (4 * (warmup + pairs) + LOAD_REQUESTS_MARGIN_PER_CLIENT)
    : base;
}

/** 最大送信試行数 × 最大 DO 係数。再試行の上積みはせず二重計上しない。 */
export function estimateMaximumDoRequests({
  pairs = DEFAULT_PAIRS,
  warmup = DEFAULT_WARMUP,
  load = 0,
  maxRequests,
  doCoefficients = DEFAULT_DO_COEFFICIENTS,
} = {}) {
  validateWorkload({ pairs, warmup, load });
  const base = baseRequestCount(pairs, warmup);
  const cap = maxRequests ?? defaultMaxRequests(pairs, warmup, load);
  if (!Number.isSafeInteger(cap) || cap < base) {
    throw usageMessage("maxRequests must be an integer >= the base request count");
  }
  const coefficients = normalizeDoCoefficients(doCoefficients);
  const maxCoefficient = Math.max(coefficients.check_true, coefficients.check_false, coefficients.placement);
  return {
    max_http_requests: cap,
    max_coefficient: maxCoefficient,
    max_do_requests: round6(cap * maxCoefficient),
  };
}

/** ネットワークに触れない消費・予算見積もり。 */
export function planEstimate({
  pairs = DEFAULT_PAIRS,
  warmup = DEFAULT_WARMUP,
  loads = FORMAL_LOADS,
  maxRequests,
  doCoefficients = DEFAULT_DO_COEFFICIENTS,
  doRequestBudget,
} = {}) {
  if (!Number.isSafeInteger(pairs) || pairs < 1) throw usageMessage("pairs must be a positive integer");
  if (!Number.isSafeInteger(warmup) || warmup < 0) throw usageMessage("warmup must be an integer >= 0");
  const loadList = Array.isArray(loads) ? loads : [loads];
  if (loadList.length === 0) throw usageMessage("loads must not be empty");
  for (const load of loadList) {
    if (![0, 8].includes(load)) throw usageMessage("load must be 0 or 8");
  }
  if (maxRequests !== undefined) {
    if (!Number.isSafeInteger(maxRequests) || maxRequests < 1) {
      throw usageMessage("maxRequests must be a positive integer");
    }
  }
  if (doRequestBudget !== undefined) {
    if (typeof doRequestBudget !== "number" || !Number.isFinite(doRequestBudget) || doRequestBudget <= 0) {
      throw usageMessage("doRequestBudget must be a finite number > 0");
    }
  }
  const coefficients = normalizeDoCoefficients(doCoefficients);
  const formal = classifyFormal(pairs, warmup);
  const baseRequests = baseRequestCount(pairs, warmup);
  const conditions = loadList.map((load) => {
    const minimumRequired = baseRequests + (load > 0 ? load : 0);
    const plannedLoad = plannedLoadRequests(pairs, warmup, load);
    const plannedTotal = baseRequests + plannedLoad;
    const cap = maxRequests ?? defaultMaxRequests(pairs, warmup, load);
    const fitsRequestCap = cap >= plannedTotal && cap >= minimumRequired;
    const usage = calculateUsage({
      pairs,
      warmup,
      load,
      loadRequests: plannedLoad,
      doCoefficients: coefficients,
    });
    const maximum = estimateMaximumDoRequests({
      pairs,
      warmup,
      load,
      maxRequests: cap,
      doCoefficients: coefficients,
    });
    const withinDoBudget =
      doRequestBudget === undefined ? null : maximum.max_do_requests <= doRequestBudget;
    return {
      load,
      role: load === 0 ? "alone" : "load",
      request_cap: cap,
      minimum_required_requests: minimumRequired,
      planned_http_requests: plannedTotal,
      fits_request_cap: fitsRequestCap,
      usage: usage.requests,
      do_requests: usage.do_requests,
      max_do_requests: maximum.max_do_requests,
      max_do_requests_detail: maximum,
      within_do_budget: withinDoBudget,
    };
  });
  const conditionLoads = new Set(conditions.map((condition) => condition.load));
  const perRoundRequests = conditions.reduce((sum, condition) => sum + condition.usage.total_requests, 0);
  const morningNightRequests = perRoundRequests * 2;
  const perRoundDo = round6(conditions.reduce((sum, condition) => sum + condition.do_requests.total, 0));
  const perRoundMaxDo = round6(conditions.reduce((sum, condition) => sum + condition.max_do_requests, 0));
  const morningNightMaxDo = round6(perRoundMaxDo * 2);
  const exceedsDoQuota = morningNightMaxDo > DO_QUOTA_LIMIT;
  const productionBlockers = [];
  if (!formal.eligible) productionBlockers.push("non_formal");
  for (const load of FORMAL_LOADS) {
    if (!conditionLoads.has(load)) productionBlockers.push(`missing_condition:load_${load}`);
  }
  if (doRequestBudget === undefined) productionBlockers.push("missing_do_budget");
  for (const condition of conditions) {
    if (!condition.fits_request_cap) productionBlockers.push(`request_cap_insufficient:load_${condition.load}`);
    if (doRequestBudget !== undefined && condition.max_do_requests > doRequestBudget) {
      productionBlockers.push(`do_request_budget_exceeded:load_${condition.load}`);
    }
  }
  if (exceedsDoQuota) productionBlockers.push("do_quota_exceeded");
  const productionFeasible = productionBlockers.length === 0;
  const notes = [
    "ネットワークには接続していません。実行は --execute を明示したときだけです。",
    "正式な測定は warmup 100 対・1000 対・並行 0/8 本を朝夜の2回。50/100 対は B1 の短縮予行であり正式扱いにしません。",
    "DO 係数は新経路の安全側の仮値（各10）。B1 で実測して見直します。0 相当の係数は使えません。",
    "再試行は行いません。全送信試行を上限に数え、最大 DO 見積もりは上限 × 最大係数で二重計上しません。",
    "並行8本の負荷要求は 8 * 2*(warmup+pairs) と見積もり、既定の総リクエスト上限は安全側にその2倍と各ローダー256の余裕を足します。",
    `4万件は HTTP ではなく DO の暫定枠（${DO_QUOTA_LIMIT}）です。朝夜両方の0/8全条件、明示予算、fits_request_cap、formal を満たさない、または不完全な見積もりは本番不可です。`,
    "DO 要求数は入力した係数からの見積もりで、実際の課金・要求数は本番の使用量で照合します。",
  ];
  if (!productionFeasible) {
    notes.push(
      `本番不可: ${productionBlockers.join(", ")}。朝夜両方0/8の最大 DO 見積もりは ${morningNightMaxDo}（暫定枠 ${DO_QUOTA_LIMIT}）。`,
    );
  } else {
    notes.push(
      `見積もり条件は満たしていますが、DO 係数は仮値です。朝夜両方0/8の最大 DO 見積もりは ${morningNightMaxDo}（暫定枠 ${DO_QUOTA_LIMIT}）。`,
    );
  }
  return {
    schema: ESTIMATE_SCHEMA,
    mode: "estimate",
    network: false,
    generated_at: new Date().toISOString(),
    pairs,
    warmup,
    formal: formal.eligible,
    qualification: formal.qualification,
    formal_requirements: {
      required_pairs: formal.required_pairs,
      required_warmup: formal.required_warmup,
      reasons: formal.reasons,
      b1_short: formal.b1_short,
      b1_short_counts: formal.b1_short_counts,
      b1_short_is_formal: formal.b1_short_is_formal,
    },
    do_coefficients: coefficients,
    do_request_budget: doRequestBudget ?? null,
    conditions,
    totals: {
      windows: ["morning", "night"],
      per_round_requests: perRoundRequests,
      morning_night_requests: morningNightRequests,
      per_round_do_requests: perRoundDo,
      morning_night_do_requests: round6(perRoundDo * 2),
      per_round_max_do_requests: perRoundMaxDo,
      morning_night_max_do_requests: morningNightMaxDo,
      do_quota_limit: DO_QUOTA_LIMIT,
      exceeds_do_quota: exceedsDoQuota,
    },
    production_feasible: productionFeasible,
    production_blockers: productionBlockers,
    notes,
  };
}

const OPTION_VALUE_NAMES = new Set([
  "pairs",
  "warmup",
  "load",
  "label",
  "window",
  "out",
  "max-requests",
  "max-duration-seconds",
  "duration-seconds",
  "warehouse-id",
  "do-check-true",
  "do-check-false",
  "do-placement",
  "do-budget",
]);

export function parseCli(argv, env = process.env) {
  if (!Array.isArray(argv)) throw usageMessage("argv must be an array");
  if (argv.length === 0) {
    return { mode: "estimate", plan: planEstimate({ loads: [...FORMAL_LOADS] }), out: undefined };
  }
  let mode = null;
  const opts = {
    pairs: DEFAULT_PAIRS,
    warmup: DEFAULT_WARMUP,
    load: undefined,
    label: "",
    window: undefined,
    out: undefined,
    maxRequests: undefined,
    maxDurationSeconds: DEFAULT_MAX_DURATION_SECONDS,
    warehouseId: undefined,
    doCoefficients: { ...DEFAULT_DO_COEFFICIENTS },
    doRequestBudget: undefined,
  };
  for (let index = 0; index < argv.length; index++) {
    const arg = argv[index];
    if (arg === "--help" || arg === "-h") return { mode: "help" };
    if (arg === "--estimate") {
      if (mode === "execute") throw usageMessage("--estimate and --execute cannot be used together");
      mode = "estimate";
      continue;
    }
    if (arg === "--execute") {
      if (mode === "estimate") throw usageMessage("--estimate and --execute cannot be used together");
      mode = "execute";
      continue;
    }
    if (!arg.startsWith("--")) throw usageMessage(`unexpected argument: ${arg}`);
    let name;
    let value;
    const equals = arg.indexOf("=");
    if (equals >= 0) {
      name = arg.slice(2, equals);
      value = arg.slice(equals + 1);
    } else {
      name = arg.slice(2);
      if (!OPTION_VALUE_NAMES.has(name)) throw usageMessage(`unknown option: --${name}`);
      if (index + 1 >= argv.length) throw usageMessage(`--${name} requires a value`);
      value = argv[++index];
    }
    if (!OPTION_VALUE_NAMES.has(name)) throw usageMessage(`unknown option: --${name}`);
    switch (name) {
      case "pairs":
        opts.pairs = parseInteger(value, "--pairs", 1);
        break;
      case "warmup":
        opts.warmup = parseInteger(value, "--warmup", 0);
        break;
      case "load":
        opts.load = parseLoad(value);
        break;
      case "label":
        if (typeof value !== "string" || value.length > 200 || /[\u0000-\u001f\u007f]/.test(value)) {
          throw usageMessage("--label has invalid characters or is too long");
        }
        opts.label = value;
        break;
      case "window":
        if (!["morning", "night"].includes(value)) throw usageMessage("--window must be morning or night");
        opts.window = value;
        break;
      case "out":
        if (typeof value !== "string" || value === "") throw usageMessage("--out requires a path");
        opts.out = value;
        break;
      case "max-requests":
        opts.maxRequests = parseInteger(value, "--max-requests", 1);
        break;
      case "max-duration-seconds":
      case "duration-seconds":
        opts.maxDurationSeconds = parseNumber(value, `--${name}`, { min: 0, exclusiveMin: true });
        break;
      case "warehouse-id":
        opts.warehouseId = validateWarehouseId(value);
        break;
      case "do-check-true":
        opts.doCoefficients.check_true = parseNumber(value, "--do-check-true", { min: 1 });
        break;
      case "do-check-false":
        opts.doCoefficients.check_false = parseNumber(value, "--do-check-false", { min: 1 });
        break;
      case "do-placement":
        opts.doCoefficients.placement = parseNumber(value, "--do-placement", { min: 1 });
        break;
      case "do-budget":
        opts.doRequestBudget = parseNumber(value, "--do-budget", { min: 0, exclusiveMin: true });
        break;
      default:
        throw usageMessage(`unknown option: --${name}`);
    }
  }
  if (mode === null) mode = "estimate";
  if (mode === "estimate") {
    const plan = planEstimate({
      pairs: opts.pairs,
      warmup: opts.warmup,
      loads: opts.load === undefined ? [...FORMAL_LOADS] : [opts.load],
      maxRequests: opts.maxRequests,
      doCoefficients: opts.doCoefficients,
      doRequestBudget: opts.doRequestBudget,
    });
    return { mode: "estimate", plan, out: opts.out };
  }

  const origin = validateOrigin(env.SHIROKUMA_EDGE_URL);
  const token = readSqlTokenFromEnv(env);
  const access = readAccessFromEnv(env);
  const warehouseId = opts.warehouseId ?? env.SHIROKUMA_OBSERVATION_WAREHOUSE_ID;
  if (warehouseId === undefined || warehouseId === "") {
    throw usageMessage("--warehouse-id or SHIROKUMA_OBSERVATION_WAREHOUSE_ID is required");
  }
  validateWarehouseId(warehouseId);
  const load = opts.load ?? 0;
  const baseRequests = baseRequestCount(opts.pairs, opts.warmup);
  const minimumRequired = baseRequests + (load > 0 ? load : 0);
  const maxRequests = opts.maxRequests ?? defaultMaxRequests(opts.pairs, opts.warmup, load);
  if (maxRequests < minimumRequired) {
    throw usageMessage(`--max-requests must be at least ${minimumRequired} for this workload`);
  }
  if (opts.doRequestBudget === undefined) {
    throw usageMessage("--do-budget is required with --execute");
  }
  if (opts.doRequestBudget > DO_QUOTA_LIMIT) {
    throw usageMessage(`--do-budget ${opts.doRequestBudget} exceeds DO quota ${DO_QUOTA_LIMIT}`);
  }
  const doCoefficients = normalizeDoCoefficients(opts.doCoefficients);
  const maximum = estimateMaximumDoRequests({
    pairs: opts.pairs,
    warmup: opts.warmup,
    load,
    maxRequests,
    doCoefficients,
  });
  const effectiveLimit = Math.min(opts.doRequestBudget, DO_QUOTA_LIMIT);
  if (maximum.max_do_requests > effectiveLimit) {
    throw usageMessage(
      `--do-budget ${opts.doRequestBudget} is below the maximum DO request estimate ${maximum.max_do_requests}`,
    );
  }
  return {
    mode: "execute",
    out: opts.out,
    config: {
      origin,
      token,
      access,
      warehouseId,
      pairs: opts.pairs,
      warmup: opts.warmup,
      load,
      label: opts.label,
      window: opts.window,
      maxRequests,
      maxDurationMs: Math.max(1, Math.round(opts.maxDurationSeconds * 1000)),
      doCoefficients,
      doRequestBudget: opts.doRequestBudget,
    },
  };
}

function redactSecrets(text, secrets) {
  let output = String(text);
  for (const secret of secrets) {
    if (typeof secret === "string" && secret !== "") output = output.split(secret).join("[REDACTED]");
  }
  output = output.replace(/Bearer\s+\S+/gi, "Bearer [REDACTED]");
  return output;
}

function sanitizeValue(value, secrets) {
  if (typeof value === "string") return redactSecrets(value, secrets);
  if (Array.isArray(value)) return value.map((item) => sanitizeValue(item, secrets));
  if (isObject(value)) {
    return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, sanitizeValue(item, secrets)]));
  }
  return value;
}

function errorMessage(error) {
  return error instanceof Error ? error.message : String(error);
}

function makeRequestSignal(parentSignals, timeoutMs, deadlineAt, monotonic) {
  const controller = new AbortController();
  let timedOut = false;
  let deadlineExceeded = false;
  const listeners = [];
  let timer;
  const abort = (reason) => {
    if (!controller.signal.aborted) controller.abort(reason);
  };
  for (const signal of parentSignals) {
    if (!signal) continue;
    const onAbort = () => abort(signal.reason ?? new Error("aborted"));
    if (signal.aborted) {
      onAbort();
      break;
    }
    signal.addEventListener("abort", onAbort, { once: true });
    listeners.push([signal, onAbort]);
  }
  const remaining = deadlineAt - monotonic();
  if (remaining <= 0) {
    timedOut = true;
    deadlineExceeded = true;
    abort(new Error("deadline exceeded"));
  } else {
    const deadlineLimited = remaining <= timeoutMs;
    timer = setTimeout(() => {
      timedOut = true;
      if (deadlineLimited || monotonic() >= deadlineAt) {
        deadlineExceeded = true;
        abort(new Error("deadline exceeded"));
      } else {
        abort(new Error("request timeout"));
      }
    }, Math.max(1, Math.min(timeoutMs, remaining)));
  }
  return {
    signal: controller.signal,
    timedOut: () => timedOut,
    deadlineExceeded: () => deadlineExceeded,
    cleanup() {
      if (timer !== undefined) clearTimeout(timer);
      for (const [signal, listener] of listeners) signal.removeEventListener("abort", listener);
    },
  };
}

function percentile(sorted, p) {
  if (sorted.length === 0) return NaN;
  const index = Math.min(sorted.length - 1, Math.max(0, Math.ceil((p / 100) * sorted.length) - 1));
  return sorted[index];
}

function parseServerMsHeader(value) {
  if (typeof value !== "string" || !/^(?:\d+)(?:\.\d{1,3})?$/.test(value)) return null;
  const number = Number(value);
  if (!Number.isFinite(number) || number < 0) return null;
  return number;
}

function validatePlacementResponse(value) {
  if (!isObject(value)) throw new ProbeError("placement", "placement response is invalid");
  for (const key of ["account", "gate"]) {
    const entry = value[key];
    if (!isObject(entry) || typeof entry.colo !== "string" || entry.colo.trim() === "") {
      throw new ProbeError("placement", "placement response is missing account/gate colo");
    }
  }
  return value;
}

export async function runProbe(config, deps = {}) {
  if (!isObject(config)) throw usageMessage("config is required");
  const origin = validateOrigin(config.origin);
  const token = validateSqlToken(config.token);
  const access = normalizeAccess(config.access);
  const warehouseId = validateWarehouseId(config.warehouseId);
  const pairs = config.pairs ?? DEFAULT_PAIRS;
  const warmup = config.warmup ?? DEFAULT_WARMUP;
  const load = config.load ?? 0;
  validateWorkload({ pairs, warmup, load });
  const maxDurationMs = config.maxDurationMs ?? DEFAULT_MAX_DURATION_SECONDS * 1000;
  if (typeof maxDurationMs !== "number" || !Number.isFinite(maxDurationMs) || maxDurationMs <= 0) {
    throw usageMessage("maxDurationMs must be a finite number > 0");
  }
  const doCoefficients = normalizeDoCoefficients(config.doCoefficients);
  const baseRequests = baseRequestCount(pairs, warmup);
  const minimumRequired = baseRequests + (load > 0 ? load : 0);
  const maxRequests = config.maxRequests ?? defaultMaxRequests(pairs, warmup, load);
  if (!Number.isSafeInteger(maxRequests) || maxRequests < minimumRequired) {
    throw usageMessage(`maxRequests must be an integer >= ${minimumRequired} for this workload`);
  }
  if (
    config.doRequestBudget === undefined ||
    typeof config.doRequestBudget !== "number" ||
    !Number.isFinite(config.doRequestBudget) ||
    config.doRequestBudget <= 0
  ) {
    throw usageMessage("doRequestBudget is required for execute");
  }
  if (config.doRequestBudget > DO_QUOTA_LIMIT) {
    throw usageMessage(`doRequestBudget ${config.doRequestBudget} exceeds DO quota ${DO_QUOTA_LIMIT}`);
  }
  const maximum = estimateMaximumDoRequests({
    pairs,
    warmup,
    load,
    maxRequests,
    doCoefficients,
  });
  const effectiveLimit = Math.min(config.doRequestBudget, DO_QUOTA_LIMIT);
  if (maximum.max_do_requests > effectiveLimit) {
    throw usageMessage(
      `doRequestBudget ${config.doRequestBudget} is below the maximum DO request estimate ${maximum.max_do_requests}`,
    );
  }
  if (config.label !== undefined && typeof config.label !== "string") {
    throw usageMessage("label must be a string");
  }
  if (config.window !== undefined && !["morning", "night"].includes(config.window)) {
    throw usageMessage("window must be morning or night");
  }
  const fetchImpl = deps.fetchImpl ?? globalThis.fetch;
  if (typeof fetchImpl !== "function") throw usageMessage("fetch is not available");
  const externalSignal = deps.signal;
  const clock = deps.clock ?? (() => Date.now());
  const monotonic = deps.monotonic ?? (() => performance.now());
  const random = deps.random ?? Math.random;
  const perRequestTimeoutMs = deps.perRequestTimeoutMs ?? DEFAULT_PER_REQUEST_TIMEOUT_MS;
  const secrets = [token, ...access.secrets];

  const headers = { "content-type": "application/json", authorization: `Bearer ${token}` };
  if (access.kind === "cf-access-token") headers["cf-access-token"] = access.value;
  else if (access.kind === "service") {
    headers["CF-Access-Client-Id"] = access.id;
    headers["CF-Access-Client-Secret"] = access.secret;
  }

  const startedWall = clock();
  const startedAt = monotonic();
  const deadlineAt = startedAt + maxDurationMs;
  let sent = 0;
  let loadAttempts = 0;
  let essentialOutstanding = baseRequests;
  let fatalError = null;
  const failController = new AbortController();
  const setFatal = (error) => {
    if (fatalError === null) {
      fatalError = error;
      failController.abort(error);
    }
    return fatalError;
  };

  const abortedError = () => {
    if (fatalError !== null) return fatalError;
    if (externalSignal?.reason instanceof ProbeControlError) return externalSignal.reason;
    return new ProbeControlError("interrupted", "execution aborted", 130);
  };

  const assertLive = () => {
    if (fatalError !== null) throw fatalError;
    if (externalSignal?.aborted) throw abortedError();
    if (monotonic() >= deadlineAt) throw new ProbeControlError("timeout", "execution time limit reached");
  };

  const acquireRequest = (kind, extraSignal) => {
    if (fatalError !== null) throw fatalError;
    if (externalSignal?.aborted) throw abortedError();
    if (extraSignal?.aborted) throw new LoadStop();
    if (monotonic() >= deadlineAt) throw new ProbeControlError("timeout", "execution time limit reached");
    if (kind === "load") {
      if (sent >= maxRequests - essentialOutstanding) {
        throw setFatal(
          new ProbeError("load_cap", "load concurrency could not be maintained: request limit reached"),
        );
      }
    } else if (sent >= maxRequests) {
      throw new ProbeControlError("request_cap", "total request limit reached");
    }
    sent++;
    if (kind === "load") loadAttempts++;
    if (kind === "essential") {
      essentialOutstanding = Math.max(0, essentialOutstanding - 1);
    }
  };

  const post = async (path, body, kind, extraSignal, options = {}) => {
    const url = new URL(path, origin);
    if (url.origin !== origin || url.pathname !== path || url.search !== "" || url.hash !== "") {
      throw new ProbeError("origin", "refusing a request outside the fixed origin");
    }
    acquireRequest(kind, extraSignal);
    const requestSignal = makeRequestSignal(
      [externalSignal, failController.signal, extraSignal],
      perRequestTimeoutMs,
      deadlineAt,
      monotonic,
    );
    let response;
    let text;
    try {
      response = await fetchImpl(url, {
        method: "POST",
        headers: { ...headers },
        body: JSON.stringify(body),
        redirect: "manual",
        signal: requestSignal.signal,
      });
      text = await response.text();
    } catch {
      if (fatalError !== null) throw fatalError;
      if (externalSignal?.aborted) throw abortedError();
      if (extraSignal?.aborted) throw new LoadStop();
      if (requestSignal.deadlineExceeded() || monotonic() >= deadlineAt) {
        throw new ProbeControlError("timeout", "execution time limit reached");
      }
      if (requestSignal.timedOut()) throw new ProbeControlError("timeout", "request timed out");
      throw new ProbeError("network", `${path} network request failed`);
    } finally {
      requestSignal.cleanup();
    }
    if (response.status >= 300 && response.status < 400) {
      throw new ProbeError("redirect", `${path} redirect rejected (${response.status})`);
    }
    if (!response.ok) {
      throw new ProbeError("http", `${path} HTTP ${response.status}`);
    }
    let parsed;
    try {
      parsed = text === "" ? null : JSON.parse(text);
    } catch {
      throw new ProbeError("response", `${path} returned invalid JSON`);
    }
    if (path === PROBE_PATH && isObject(parsed) && Object.hasOwn(parsed, "__server_ms")) {
      throw new ProbeError("response", `${path} response must not contain __server_ms`);
    }
    const serverHeader =
      typeof response.headers?.get === "function" ? response.headers.get("x-shirokuma-server-ms") : null;
    const serverMs = parseServerMsHeader(serverHeader);
    if (options.requireServerMs === true && serverMs === null) {
      throw new ProbeError("server_timing", `${path} missing or invalid x-shirokuma-server-ms`);
    }
    return { body: parsed, serverMs };
  };

  const probeBody = (check) => ({
    path: FIXED_PATH,
    sql: FIXED_SQL,
    warehouse_id: warehouseId,
    check,
  });

  const execute = async () => {
    const timedRequest = async (path, body, kind, extraSignal, options) => {
      const started = monotonic();
      const result = await post(path, body, kind, extraSignal, options);
      return [monotonic() - started, result];
    };
    const timedProbe = async (check, kind = "essential", extraSignal = undefined) => {
      const [clientMs, result] = await timedRequest(
        PROBE_PATH,
        probeBody(check),
        kind,
        extraSignal,
        { requireServerMs: true },
      );
      return [clientMs, result.serverMs];
    };

    // コールド: 新しいウェアハウスのDOで最初に照合する2回。
    const coldFirst = await timedProbe(true);
    const coldSecond = await timedProbe(true);

    const [placementFirstMs, firstPlacement] = await timedRequest(
      PLACEMENT_PATH,
      { warehouse_id: warehouseId },
      "essential",
      undefined,
      {},
    );
    const placement = validatePlacementResponse(firstPlacement.body);
    const [placementSecondMs, secondPlacement] = await timedRequest(
      PLACEMENT_PATH,
      { warehouse_id: warehouseId },
      "essential",
      undefined,
      {},
    );
    validatePlacementResponse(secondPlacement.body);

    let stop = false;
    const loadStats = { requests: 0, errors: 0 };
    const loadAbort = new AbortController();
    const loadLoop = async () => {
      while (!stop && fatalError === null) {
        try {
          await post(PROBE_PATH, probeBody(true), "load", loadAbort.signal, { requireServerMs: true });
          loadStats.requests++;
        } catch (error) {
          if (stop) break;
          loadStats.errors++;
          const fatal =
            error instanceof ProbeError || error instanceof ProbeControlError
              ? error
              : new ProbeError("load_error", "load request failed");
          setFatal(fatal);
          break;
        }
      }
    };
    const loaders = Array.from({ length: load }, () => loadLoop());

    const measure = async () => {
      const diffs = [];
      const withT = [];
      const withoutT = [];
      const serverDiffs = [];
      const serverWith = [];
      const serverWithout = [];
      const measuredStart = monotonic();
      try {
        for (let index = 0; index < warmup + pairs; index++) {
          assertLive();
          let withResult;
          let withoutResult;
          if (random() < 0.5) {
            withResult = await timedProbe(true);
            withoutResult = await timedProbe(false);
          } else {
            withoutResult = await timedProbe(false);
            withResult = await timedProbe(true);
          }
          if (index < warmup) continue;
          if (!Number.isFinite(withResult[1]) || !Number.isFinite(withoutResult[1])) {
            throw new ProbeError("server_timing", `${PROBE_PATH} missing or invalid x-shirokuma-server-ms`);
          }
          diffs.push(withResult[0] - withoutResult[0]);
          withT.push(withResult[0]);
          withoutT.push(withoutResult[0]);
          serverDiffs.push(withResult[1] - withoutResult[1]);
          serverWith.push(withResult[1]);
          serverWithout.push(withoutResult[1]);
        }
        // 最終応答の後にも期限・中断を確認してから完了扱いにする。
        assertLive();
      } finally {
        stop = true;
        loadAbort.abort();
        await Promise.allSettled(loaders);
      }
      assertLive();
      if (serverDiffs.length !== pairs) {
        throw new ProbeError("server_timing", `${PROBE_PATH} did not return valid timing for every pair`);
      }
      if (load > 0 && (loadStats.errors > 0 || loadStats.requests <= 0)) {
        throw new ProbeError("load_error", "load concurrency was not maintained");
      }
      const sorted = (values) => [...values].sort((a, b) => a - b);
      const formatClient = (value) => Number(value.toFixed(2));
      const formatServer = (value) => Number(value.toFixed(3));
      const pct = (values, format) => {
        const data = sorted(values);
        return {
          p50: format(percentile(data, 50)),
          p95: format(percentile(data, 95)),
          p99: format(percentile(data, 99)),
        };
      };
      return {
        result: {
          path: FIXED_PATH,
          sql: FIXED_SQL,
          pairs,
          warmup,
          seconds: Math.round((monotonic() - measuredStart) / 1000),
          server: {
            added_ms: pct(serverDiffs, formatServer),
            with_ms: pct(serverWith, formatServer),
            without_ms: pct(serverWithout, formatServer),
          },
          added_ms: pct(diffs, formatClient),
          with_ms: pct(withT, formatClient),
          without_ms: pct(withoutT, formatClient),
        },
        loadStats,
      };
    };

    const measured = await measure();
    assertLive();
    const formal = classifyFormal(pairs, warmup);
    const elapsedMs = monotonic() - startedAt;
    const usage = calculateUsage({
      pairs,
      warmup,
      load,
      loadRequests: loadAttempts,
      doCoefficients,
    });
    const startedAtIso = new Date(startedWall).toISOString();
    const atIso = new Date(clock()).toISOString();
    return {
      schema: SCHEMA,
      base: origin,
      label: config.label ?? "",
      ...(config.window === undefined ? {} : { window: config.window }),
      started_at: startedAtIso,
      at: atIso,
      load,
      load_stats: measured.loadStats,
      network_retries: 0,
      placement,
      cold_ms: {
        placement_first: round(placementFirstMs),
        placement_second: round(placementSecondMs),
        gate_first_probe: round(coldFirst[0]),
        gate_second_probe: round(coldSecond[0]),
      },
      results: [measured.result],
      pairs,
      warmup,
      formal: formal.eligible,
      qualification: formal.qualification,
      formal_requirements: {
        required_pairs: formal.required_pairs,
        required_warmup: formal.required_warmup,
        reasons: formal.reasons,
        b1_short: formal.b1_short,
        b1_short_counts: formal.b1_short_counts,
        b1_short_is_formal: formal.b1_short_is_formal,
      },
      limits: {
        max_requests: maxRequests,
        max_duration_seconds: round(maxDurationMs / 1000, 3),
        requests_sent: sent,
        elapsed_ms: round(elapsedMs),
        request_cap_reached: sent >= maxRequests,
      },
      do_coefficients: usage.do_requests.coefficients,
      do_request_budget: config.doRequestBudget,
      usage: {
        requests: usage.requests,
        do_requests: usage.do_requests,
        max_do_requests: maximum.max_do_requests,
        max_do_requests_detail: maximum,
        http_requests_sent: sent,
        network_retries: 0,
        within_do_budget: maximum.max_do_requests <= config.doRequestBudget,
      },
    };
  };

  try {
    const report = await execute();
    return sanitizeValue(report, secrets);
  } catch (error) {
    const safeMessage = redactSecrets(errorMessage(error), secrets);
    let wrapped;
    if (error instanceof ProbeControlError) {
      wrapped = new ProbeControlError(error.code, safeMessage, error.exitCode);
    } else if (error instanceof LoadStop) {
      wrapped = new ProbeError("load_budget", safeMessage);
    } else if (error instanceof ProbeError) {
      wrapped = new ProbeError(error.code, safeMessage);
    } else {
      wrapped = new ProbeError("probe_error", safeMessage);
    }
    wrapped.sent = sent;
    wrapped.started_at = new Date(startedWall).toISOString();
    throw wrapped;
  }
}

export async function runCli(argv, deps = {}) {
  const env = deps.env ?? process.env;
  const stdout = deps.stdout ?? process.stdout;
  const stderr = deps.stderr ?? process.stderr;
  const fetchImpl = deps.fetchImpl ?? globalThis.fetch;
  try {
    const parsed = parseCli(argv, env);
    if (parsed.mode === "help") {
      stdout.write(`${USAGE}`);
      return 0;
    }
    if (parsed.mode === "estimate") {
      const text = `${JSON.stringify(parsed.plan, null, 2)}\n`;
      if (parsed.out !== undefined) writeFileSync(parsed.out, text);
      stdout.write(text);
      return 0;
    }
    const report = await runProbe(parsed.config, {
      fetchImpl,
      signal: deps.signal,
      clock: deps.clock,
      monotonic: deps.monotonic,
      random: deps.random,
      perRequestTimeoutMs: deps.perRequestTimeoutMs,
    });
    const secrets = [
      parsed.config.token,
      ...(parsed.config.access?.value ? [parsed.config.access.value] : []),
      ...(parsed.config.access?.secret ? [parsed.config.access.secret] : []),
    ];
    const text = redactSecrets(`${JSON.stringify(report, null, 2)}\n`, secrets);
    if (parsed.out !== undefined) writeFileSync(parsed.out, text);
    stdout.write(text);
    return 0;
  } catch (error) {
    const message = redactSecrets(errorMessage(error), [
      env.SHIROKUMA_SQL_SESSION_TOKEN,
      env.SHIROKUMA_SQL_TOKEN,
      env.SHIROKUMA_ACCESS_TOKEN,
      env.CF_ACCESS_CLIENT_SECRET,
    ]);
    const safeSent = typeof error?.sent === "number" && Number.isSafeInteger(error.sent) ? error.sent : 0;
    stderr.write(`observation-probe: ${message} (sent=${safeSent})\n`);
    if (error instanceof ProbeUsageError) return 2;
    if (error instanceof ProbeControlError) {
      if (error.code === "interrupted") return error.exitCode === 143 ? 143 : 130;
      return 1;
    }
    return 1;
  }
}

async function main() {
  const controller = new AbortController();
  const onSignal = (name) => {
    const exitCode = name === "SIGINT" ? 130 : 143;
    controller.abort(new ProbeControlError("interrupted", `interrupted by ${name}`, exitCode));
  };
  const onSigint = () => onSignal("SIGINT");
  const onSigterm = () => onSignal("SIGTERM");
  process.once("SIGINT", onSigint);
  process.once("SIGTERM", onSigterm);
  try {
    const code = await runCli(process.argv.slice(2), {
      env: process.env,
      stdout: process.stdout,
      stderr: process.stderr,
      fetchImpl: globalThis.fetch,
      signal: controller.signal,
    });
    process.exitCode = code;
  } finally {
    process.removeListener("SIGINT", onSigint);
    process.removeListener("SIGTERM", onSigterm);
  }
}

const isMain = process.argv[1] !== undefined && pathToFileURL(process.argv[1]).href === import.meta.url;
if (isMain) {
  await main();
}
