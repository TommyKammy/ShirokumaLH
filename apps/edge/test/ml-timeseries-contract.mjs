// LH_TEST=ml bash scripts/gc-contracts.sh
// MLモデル（時系列の予測・異常検知・分類、docs/spec/ml-timeseries.md / docs/spec/ml-classification.md）のWorkers/Node両エッジ実SQL契約。
// 分類契約（ml-classification-contract.mjs）も同じ実行内で呼ぶ。
import assert from "node:assert/strict";
import { setTimeout as sleep } from "node:timers/promises";
import { tableFromIPC } from "apache-arrow";
import { runClassificationContract } from "./ml-classification-contract.mjs";

const [port, target] = process.argv.slice(2);
assert.ok(port && target, "usage: ml-timeseries-contract.mjs <port> <target>");
const origin = "http://localhost:" + port;

async function post(path, body, token) {
  for (let attempt = 0; ; attempt++) {
    const r = await fetch(origin + path, {
      method: "POST",
      headers: { origin, "content-type": "application/json", ...(token && { authorization: "Bearer " + token }) },
      body: JSON.stringify(body),
    });
    if (!r.ok) {
      const text = await r.text();
      let err = { code: String(r.status), message: text };
      try { err = JSON.parse(text); } catch { /* opaque error */ }
      if (
        r.status === 409 &&
        err.code === "CATALOG_VERSION_CHANGED" &&
        typeof err.message === "string" &&
        err.message.includes("GC publication fence active") &&
        attempt < 60
      ) {
        await sleep(100);
        continue;
      }
      return { status: r.status, error: err };
    }
    return { status: r.status, response: r };
  }
}

async function tx(sql, token) {
  const sent = await post("/v1/sql", { sql }, token);
  if (sent.error !== undefined) return { status: sent.status, error: sent.error };
  const res = sent.response;
  const queryId = res.headers.get("x-shirokuma-query-id");
  if (res.headers.get("content-type")?.includes("application/json")) {
    const body = await res.json();
    return {
      status: sent.status,
      queryId,
      columns: (body.columns ?? []).map((column) => (typeof column === "string" ? column : column.name)),
      rows: body.rows ?? [],
    };
  }
  const table = tableFromIPC(new Uint8Array(await res.arrayBuffer()));
  const rows = Array.from({ length: table.numRows }, (_, i) =>
    table.schema.fields.map((_, j) => {
      const value = table.getChildAt(j).get(i);
      return typeof value === "bigint" ? Number(value) : value;
    }),
  );
  return {
    status: sent.status,
    queryId,
    columns: table.schema.fields.map((field) => field.name),
    rows,
  };
}

async function login(user) {
  const sent = await post("/v1/sessions", { user });
  if (sent.error !== undefined) throw Error(`${user}: ${sent.error.code} ${sent.error.message}`);
  const { token } = await sent.response.json();
  const call = async (sql) => {
    const result = await tx(sql, token);
    if (result.error !== undefined) throw Error(`${result.error.code} ${result.error.message} ${sql}`);
    return result;
  };
  call.tx = (sql) => tx(sql, token);
  call.token = token;
  return call;
}

async function runAll(session, ...statements) {
  for (const sql of statements) await session(sql);
}

async function reject(session, sql, codePattern, label = sql) {
  const result = await session.tx(sql);
  assert.ok(result.error !== undefined, `${label}: expected rejection, got ${JSON.stringify(result.rows)}`);
  const code = String(result.error.code ?? "");
  assert.match(code, codePattern, `${label}: ${code} ${result.error.message}`);
  return result;
}

const WH = "ML_WH";
const DB = "ML_DB";
const SC = DB + ".S";
const SEASON = 7;
const STEP = 3600;
const BASE_TS = 1_700_000_000;
const TRAIN_N = 112; // season 7 の16周期
const HOLDOUT_N = 14; // 未来2周期を学習から除外する
const TOTAL_N = TRAIN_N + HOLDOUT_N;
const BAD_LIMIT_N = 4097;

const R_MAIN = "ML_R_MAIN";
const R_SECOND = "ML_R_SECOND";
const R_MAP = "ML_R_MAP";
const R_NARROW = "ML_R_NARROW";
const R_NOCREATE = "ML_R_NOCREATE";
const R_NOSELECT = "ML_R_NOSELECT";
const U_MAIN = "ML_U_MAIN";
const U_MAIN2 = "ML_U_MAIN2";
const U_MAP = "ML_U_MAP";
const U_NARROW = "ML_U_NARROW";
const U_NOCREATE = "ML_U_NOCREATE";
const U_NOSELECT = "ML_U_NOSELECT";

const FORECAST_COLUMNS = ["TIMESTAMP", "FORECAST", "LOWER_BOUND", "UPPER_BOUND"];
const ANOMALY_COLUMNS = [...FORECAST_COLUMNS, "IS_ANOMALY"];

function tsAt(i) {
  return BASE_TS + i * STEP;
}

// 固定の周期7の季節性に、決定的な微小ノイズ（±0.64）を加えた系列。
function yAt(i) {
  const phase = (i % SEASON) / SEASON;
  const seasonal = 100 + 25 * Math.sin(2 * Math.PI * phase) + 10 * Math.cos(4 * Math.PI * phase);
  const noise = ((((i * 37 + 11) % 17) - 8) / 10) * 0.8;
  return Math.round((seasonal + noise) * 1000) / 1000;
}

function sqlNumber(value) {
  assert.equal(typeof value, "number");
  assert.ok(Number.isFinite(value), `non-finite SQL number: ${value}`);
  return Object.is(value, -0) ? "0" : String(value);
}

function valuesSql(rows) {
  return rows
    .map(
      (row) =>
        "(" +
        row
          .map((value) => {
            if (value === null) return "NULL";
            if (typeof value === "number") return sqlNumber(value);
            if (typeof value === "bigint") return value.toString();
            return "'" + String(value).replace(/'/g, "''") + "'";
          })
          .join(",") +
        ")",
    )
    .join(",");
}

function modelShown(result, name) {
  const expected = name.toUpperCase();
  const matches = (value) => {
    const text = String(value ?? "").toUpperCase();
    return text === expected || text.endsWith("." + expected);
  };
  const nameIndex = result.columns.findIndex((column) => String(column).toLowerCase() === "name");
  if (nameIndex >= 0) return result.rows.some((row) => matches(row[nameIndex]));
  return result.rows.some((row) => row.some(matches));
}

function describeValues(result) {
  return result.rows.flat().map((value) => String(value ?? "").toUpperCase());
}

function assertForecastRows(result, count, firstTs, label = "forecast") {
  assert.deepEqual(
    result.columns.map((column) => String(column).toUpperCase()),
    FORECAST_COLUMNS,
    `${label}: columns`,
  );
  assert.equal(result.rows.length, count, `${label}: row count`);
  let previous = null;
  for (let i = 0; i < result.rows.length; i++) {
    const [ts, forecast, lower, upper] = result.rows[i];
    assert.equal(Number.isInteger(ts), true, `${label}[${i}]: integer timestamp`);
    assert.equal(ts, firstTs + i * STEP, `${label}[${i}]: timestamp grid`);
    if (previous !== null) assert.ok(ts > previous, `${label}[${i}]: ascending timestamp`);
    previous = ts;
    for (const [column, value] of [
      ["FORECAST", forecast],
      ["LOWER_BOUND", lower],
      ["UPPER_BOUND", upper],
    ]) {
      assert.equal(typeof value, "number", `${label}[${i}] ${column}: number`);
      assert.ok(Number.isFinite(value), `${label}[${i}] ${column}: finite`);
    }
    assert.ok(lower <= forecast && forecast <= upper, `${label}[${i}]: lower <= forecast <= upper`);
  }
}

function parseAnomalyRow(result, expectedTs, label = "anomaly") {
  assert.deepEqual(
    result.columns.map((column) => String(column).toUpperCase()),
    ANOMALY_COLUMNS,
    `${label}: columns`,
  );
  assert.equal(result.rows.length, 1, `${label}: row count`);
  const [ts, forecast, lower, upper, isAnomaly] = result.rows[0];
  assert.equal(ts, expectedTs, `${label}: timestamp`);
  for (const [column, value] of [
    ["FORECAST", forecast],
    ["LOWER_BOUND", lower],
    ["UPPER_BOUND", upper],
  ]) {
    assert.equal(typeof value, "number", `${label} ${column}: number`);
    assert.ok(Number.isFinite(value), `${label} ${column}: finite`);
  }
  assert.ok(lower <= forecast && forecast <= upper, `${label}: lower <= forecast <= upper`);
  assert.equal(typeof isAnomaly, "boolean", `${label}: IS_ANOMALY boolean`);
  return { ts, forecast, lower, upper, isAnomaly };
}

const INVALID_INPUT = /^(SYNTAX_ERROR|INVALID_PARAMETER_VALUE|INVALID_VALUE_FOR_TYPE|NUMERIC_VALUE_OUT_OF_RANGE|FEATURE_NOT_SUPPORTED|RESOURCE_LIMIT_EXCEEDED|POLICY_VIOLATION)$/;
const INVALID_FUNCTION_ARG = /^(SYNTAX_ERROR|INVALID_PARAMETER_VALUE|INVALID_VALUE_FOR_TYPE|NUMERIC_VALUE_OUT_OF_RANGE|FEATURE_NOT_SUPPORTED)$/;

const admin = await login("ADMIN");
await runAll(
  admin,
  "USE ROLE ACCOUNTADMIN",
  "USE SECONDARY ROLES NONE",
  `CREATE WAREHOUSE ${WH}`,
  `USE WAREHOUSE ${WH}`,
  `CREATE DATABASE ${DB}`,
  `CREATE SCHEMA ${SC}`,
  `USE SCHEMA ${SC}`,
  `CREATE TABLE ${SC}.SALES (ts BIGINT, y DOUBLE)`,
  `CREATE TABLE ${SC}.DUP_SERIES (ts BIGINT, y DOUBLE)`,
  `CREATE TABLE ${SC}.GAP_SERIES (ts BIGINT, y DOUBLE)`,
  `CREATE TABLE ${SC}.NULL_SERIES (ts BIGINT, y DOUBLE)`,
  `CREATE TABLE ${SC}.EMPTY_SERIES (ts BIGINT, y DOUBLE)`,
  `CREATE TABLE ${SC}.BAD_TIME_TYPE (ts DOUBLE, y DOUBLE)`,
  `CREATE TABLE ${SC}.BAD_VALUE_TYPE (ts BIGINT, y VARCHAR)`,
  `CREATE TABLE ${SC}.TOO_SHORT (ts BIGINT, y DOUBLE)`,
  `CREATE TABLE ${SC}.BIG_SERIES (ts BIGINT, y DOUBLE)`,
  `CREATE TABLE ${SC}.OVERFLOW_SERIES (ts BIGINT, y DOUBLE)`,
  `CREATE TABLE ${SC}.MASK_SALES (ts BIGINT, y DOUBLE)`,
  `CREATE TABLE ${SC}.RAP_SALES (ts BIGINT, y DOUBLE, region VARCHAR)`,
  `CREATE TABLE ${SC}.RAP_MAP (role_name VARCHAR, region VARCHAR)`,
  `CREATE TABLE ${SC}.OTHER (ts BIGINT, y DOUBLE)`,
  `CREATE TABLE ${SC}.NUMBER_SALES (ts NUMBER(38,0), y DOUBLE)`,
);

const trainRows = Array.from({ length: TRAIN_N }, (_, i) => [tsAt(i), yAt(i)]);
// 時刻順に並べ替える処理を確かめるため、学習表は逆順で入れる。
await admin(`INSERT INTO ${SC}.SALES VALUES ${valuesSql([...trainRows].reverse())}`);
await admin(`INSERT INTO ${SC}.MASK_SALES VALUES ${valuesSql([...trainRows].reverse())}`);
await admin(`INSERT INTO ${SC}.NUMBER_SALES VALUES ${valuesSql(trainRows)}`);
const allRows = Array.from(
  { length: TOTAL_N },
  (_, i) => [tsAt(i), yAt(i), i < TRAIN_N ? "east" : "west"],
);
await admin(`INSERT INTO ${SC}.RAP_SALES VALUES ${valuesSql(allRows)}`);
await admin(
  `INSERT INTO ${SC}.RAP_MAP VALUES ${valuesSql([
    [R_MAP, "east"],
    [R_NARROW, "west"],
    ["ACCOUNTADMIN", "east"],
    ["ACCOUNTADMIN", "west"],
  ])}`,
);

const duplicateRows = Array.from({ length: 111 }, (_, i) => [tsAt(i), yAt(i)]);
duplicateRows.push([tsAt(110), yAt(110) + 1]);
const gapRows = Array.from({ length: 111 }, (_, i) => [tsAt(i), yAt(i)]);
gapRows.push([tsAt(112), yAt(112)]);
await runAll(
  admin,
  `INSERT INTO ${SC}.DUP_SERIES VALUES ${valuesSql(duplicateRows)}`,
  `INSERT INTO ${SC}.GAP_SERIES VALUES ${valuesSql(gapRows)}`,
  `INSERT INTO ${SC}.NULL_SERIES VALUES ${valuesSql(
    trainRows.map(([ts, y], i) => [ts, i === 5 ? null : y]),
  )}`,
  `INSERT INTO ${SC}.BAD_TIME_TYPE VALUES ${valuesSql(
    trainRows.map(([ts, y]) => [ts + 0.5, y]),
  )}`,
  `INSERT INTO ${SC}.BAD_VALUE_TYPE VALUES ${valuesSql(
    trainRows.map(([ts], i) => [ts, `v${i}`]),
  )}`,
  `INSERT INTO ${SC}.TOO_SHORT VALUES ${valuesSql(
    Array.from({ length: 27 }, (_, i) => [tsAt(i), yAt(i)]),
  )}`,
  `INSERT INTO ${SC}.OTHER VALUES ${valuesSql([[tsAt(0), yAt(0)]])}`,
);

const I64_MAX = 9223372036854775807n;
const overflowLast = I64_MAX - 1800n;
const overflowRows = Array.from({ length: TRAIN_N }, (_, i) => [
  overflowLast - BigInt(TRAIN_N - 1 - i) * BigInt(STEP),
  yAt(i),
]);
await admin(`INSERT INTO ${SC}.OVERFLOW_SERIES VALUES ${valuesSql(overflowRows)}`);
for (let start = 0; start < BAD_LIMIT_N; start += 512) {
  const rows = [];
  for (let i = start; i < Math.min(BAD_LIMIT_N, start + 512); i++) {
    rows.push([tsAt(i), yAt(i)]);
  }
  await admin(`INSERT INTO ${SC}.BIG_SERIES VALUES ${valuesSql(rows)}`);
}

await runAll(
  admin,
  `CREATE VIEW ${SC}.SALES_VIEW AS SELECT ts, y FROM ${SC}.SALES`,
  `CREATE MASKING POLICY ${SC}.MASK_Y AS (v DOUBLE) RETURNS DOUBLE -> CASE WHEN CURRENT_ROLE()='ACCOUNTADMIN' THEN v ELSE v + 1000.0 END`,
  `ALTER TABLE ${SC}.MASK_SALES MODIFY COLUMN y SET MASKING POLICY ${SC}.MASK_Y`,
  `CREATE ROW ACCESS POLICY ${SC}.RAP AS (region_arg VARCHAR) RETURNS BOOLEAN -> EXISTS (SELECT 1 FROM ${SC}.RAP_MAP m WHERE m.role_name = CURRENT_ROLE() AND m.region = region_arg)`,
  `ALTER TABLE ${SC}.RAP_SALES ADD ROW ACCESS POLICY ${SC}.RAP ON (region)`,
);

await runAll(
  admin,
  `CREATE ROLE ${R_MAIN}`,
  `CREATE ROLE ${R_SECOND}`,
  `CREATE ROLE ${R_MAP}`,
  `CREATE ROLE ${R_NARROW}`,
  `CREATE ROLE ${R_NOCREATE}`,
  `CREATE ROLE ${R_NOSELECT}`,
  `CREATE USER ${U_MAIN} EXTERNAL_ID=(ISSUER='https://ml-timeseries.test' SUBJECT='main') DEFAULT_ROLE=${R_MAIN} DEFAULT_SECONDARY_ROLES=()`,
  `CREATE USER ${U_MAIN2} EXTERNAL_ID=(ISSUER='https://ml-timeseries.test' SUBJECT='main2') DEFAULT_ROLE=${R_MAIN} DEFAULT_SECONDARY_ROLES=()`,
  `CREATE USER ${U_MAP} EXTERNAL_ID=(ISSUER='https://ml-timeseries.test' SUBJECT='map') DEFAULT_ROLE=${R_MAP} DEFAULT_SECONDARY_ROLES=()`,
  `CREATE USER ${U_NARROW} EXTERNAL_ID=(ISSUER='https://ml-timeseries.test' SUBJECT='narrow') DEFAULT_ROLE=${R_NARROW} DEFAULT_SECONDARY_ROLES=()`,
  `CREATE USER ${U_NOCREATE} EXTERNAL_ID=(ISSUER='https://ml-timeseries.test' SUBJECT='nocreate') DEFAULT_ROLE=${R_NOCREATE} DEFAULT_SECONDARY_ROLES=()`,
  `CREATE USER ${U_NOSELECT} EXTERNAL_ID=(ISSUER='https://ml-timeseries.test' SUBJECT='noselect') DEFAULT_ROLE=${R_NOSELECT} DEFAULT_SECONDARY_ROLES=()`,
  `GRANT ROLE ${R_MAIN} TO USER ${U_MAIN}`,
  `GRANT ROLE ${R_SECOND} TO USER ${U_MAIN}`,
  `GRANT ROLE ${R_MAIN} TO USER ${U_MAIN2}`,
  `GRANT ROLE ${R_SECOND} TO USER ${U_MAIN2}`,
  `GRANT ROLE ${R_MAP} TO USER ${U_MAP}`,
  `GRANT ROLE ${R_NARROW} TO USER ${U_NARROW}`,
  `GRANT ROLE ${R_NOCREATE} TO USER ${U_NOCREATE}`,
  `GRANT ROLE ${R_NOSELECT} TO USER ${U_NOSELECT}`,
);

for (const role of [R_MAIN, R_SECOND, R_MAP, R_NARROW, R_NOCREATE, R_NOSELECT]) {
  await runAll(
    admin,
    `GRANT USAGE ON WAREHOUSE ${WH} TO ROLE ${role}`,
    `GRANT USAGE ON DATABASE ${DB} TO ROLE ${role}`,
    `GRANT USAGE ON SCHEMA ${SC} TO ROLE ${role}`,
  );
}
await runAll(
  admin,
  `GRANT CREATE ML MODEL ON SCHEMA ${SC} TO ROLE ${R_MAIN}`,
  `GRANT CREATE ML MODEL ON SCHEMA ${SC} TO ROLE ${R_MAP}`,
  `GRANT CREATE ML MODEL ON SCHEMA ${SC} TO ROLE ${R_NOSELECT}`,
  `GRANT SELECT ON TABLE ${SC}.SALES TO ROLE ${R_MAIN}`,
  `GRANT SELECT ON TABLE ${SC}.NUMBER_SALES TO ROLE ${R_MAIN}`,
  `GRANT SELECT ON TABLE ${SC}.SALES TO ROLE ${R_SECOND}`,
  `GRANT SELECT ON TABLE ${SC}.SALES TO ROLE ${R_NOCREATE}`,
  `GRANT SELECT ON VIEW ${SC}.SALES_VIEW TO ROLE ${R_MAIN}`,
  `GRANT SELECT ON TABLE ${SC}.OTHER TO ROLE ${R_MAIN}`,
  ...["DUP_SERIES", "GAP_SERIES", "NULL_SERIES", "EMPTY_SERIES", "BAD_TIME_TYPE", "BAD_VALUE_TYPE", "TOO_SHORT", "BIG_SERIES", "OVERFLOW_SERIES"].map(
    (table) => `GRANT SELECT ON TABLE ${SC}.${table} TO ROLE ${R_MAIN}`,
  ),
  `GRANT SELECT ON TABLE ${SC}.MASK_SALES TO ROLE ${R_MAP}`,
  `GRANT SELECT ON TABLE ${SC}.RAP_SALES TO ROLE ${R_MAP}`,
  `GRANT SELECT ON TABLE ${SC}.RAP_SALES TO ROLE ${R_NARROW}`,
);

const main = await login(U_MAIN);
await runAll(
  main,
  `USE ROLE ${R_MAIN}`,
  `USE SECONDARY ROLES ${R_SECOND}`,
  `USE WAREHOUSE ${WH}`,
  `USE SCHEMA ${SC}`,
);
const main2 = await login(U_MAIN2);
await runAll(
  main2,
  `USE ROLE ${R_MAIN}`,
  `USE SECONDARY ROLES ${R_SECOND}`,
  `USE WAREHOUSE ${WH}`,
  `USE SCHEMA ${SC}`,
);
const map = await login(U_MAP);
await runAll(map, `USE ROLE ${R_MAP}`, "USE SECONDARY ROLES NONE", `USE WAREHOUSE ${WH}`, `USE SCHEMA ${SC}`);
const narrow = await login(U_NARROW);
await runAll(
  narrow,
  `USE ROLE ${R_NARROW}`,
  "USE SECONDARY ROLES NONE",
  `USE WAREHOUSE ${WH}`,
  `USE SCHEMA ${SC}`,
);
const nocreate = await login(U_NOCREATE);
await runAll(
  nocreate,
  `USE ROLE ${R_NOCREATE}`,
  "USE SECONDARY ROLES NONE",
  `USE WAREHOUSE ${WH}`,
  `USE SCHEMA ${SC}`,
);
const noselect = await login(U_NOSELECT);
await runAll(
  noselect,
  `USE ROLE ${R_NOSELECT}`,
  "USE SECONDARY ROLES NONE",
  `USE WAREHOUSE ${WH}`,
  `USE SCHEMA ${SC}`,
);

assert.equal((await main(`SHOW ML MODELS IN SCHEMA ${SC}`)).rows.length, 0, "schema starts without ML models");
await reject(main, `DESCRIBE ML MODEL ${SC}.MISSING`, /^OBJECT_NOT_FOUND$/, "missing describe");
await reject(main, `ALTER ML MODEL ${SC}.MISSING RETRAIN`, /^OBJECT_NOT_FOUND$/, "missing retrain");
await reject(main, `DROP ML MODEL ${SC}.MISSING`, /^OBJECT_NOT_FOUND$/, "missing drop");

await reject(
  nocreate,
  `CREATE ML MODEL ${SC}.NO_CREATE TYPE = FORECAST AS SELECT ts, y FROM ${SC}.SALES`,
  /^INSUFFICIENT_PRIVILEGES$/,
  "create without CREATE ML MODEL",
);
await reject(
  noselect,
  `CREATE ML MODEL ${SC}.NO_SELECT TYPE = FORECAST AS SELECT ts, y FROM ${SC}.SALES`,
  /^(OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES)$/,
  "create without input SELECT",
);

const invalidCreates = [
  ["expression", "BAD_EXPR", `SELECT ts, y * 2 FROM ${SC}.SALES`, ""],
  ["filter", "BAD_FILTER", `SELECT ts, y FROM ${SC}.SALES WHERE y > 0`, ""],
  ["join", "BAD_JOIN", `SELECT s.ts, s.y FROM ${SC}.SALES s JOIN ${SC}.OTHER o ON s.ts = o.ts`, ""],
  ["view", "BAD_VIEW", `SELECT ts, y FROM ${SC}.SALES_VIEW`, ""],
  ["time travel", "BAD_TT", `SELECT ts, y FROM ${SC}.SALES AT(OFFSET => 0)`, ""],
  ["single column", "BAD_ONE", `SELECT ts FROM ${SC}.SALES`, ""],
  ["three columns", "BAD_THREE", `SELECT ts, y, ts FROM ${SC}.SALES`, ""],
  ["reversed columns", "BAD_ORDER", `SELECT y, ts FROM ${SC}.SALES`, ""],
  ["non-integer time", "BAD_TIME", `SELECT ts, y FROM ${SC}.BAD_TIME_TYPE`, ""],
  ["non-numeric value", "BAD_VALUE", `SELECT ts, y FROM ${SC}.BAD_VALUE_TYPE`, ""],
  ["duplicate timestamps", "BAD_DUP", `SELECT ts, y FROM ${SC}.DUP_SERIES`, ""],
  ["missing point", "BAD_GAP", `SELECT ts, y FROM ${SC}.GAP_SERIES`, ""],
  ["null value", "BAD_NULL", `SELECT ts, y FROM ${SC}.NULL_SERIES`, ""],
  ["empty table", "BAD_EMPTY", `SELECT ts, y FROM ${SC}.EMPTY_SERIES`, ""],
  ["too few cycles", "BAD_SHORT", `SELECT ts, y FROM ${SC}.TOO_SHORT`, ""],
  ["over 4096 points", "BAD_BIG", `SELECT ts, y FROM ${SC}.BIG_SERIES`, ""],
  ["season 0", "BAD_SEASON0", `SELECT ts, y FROM ${SC}.SALES`, "SEASON_LENGTH = 0 "],
  ["season 1", "BAD_SEASON1", `SELECT ts, y FROM ${SC}.SALES`, "SEASON_LENGTH = 1 "],
  ["season 65", "BAD_SEASON65", `SELECT ts, y FROM ${SC}.SALES`, "SEASON_LENGTH = 65 "],
];
for (const [label, name, select, seasonClause] of invalidCreates) {
  await reject(
    main,
    `CREATE ML MODEL ${SC}.${name} TYPE = FORECAST ${seasonClause}AS ${select}`,
    INVALID_INPUT,
    `invalid create input: ${label}`,
  );
}
await reject(
  main,
  `CREATE ML MODEL ${SC}.BAD_MULTI TYPE = FORECAST AS SELECT ts, y FROM ${SC}.SALES; SELECT 1`,
  /^(SYNTAX_ERROR|FEATURE_NOT_SUPPORTED|INVALID_PARAMETER_VALUE)$/,
  "multi-statement create",
);
await reject(
  main,
  `CREATE ML MODEL ${SC}.BAD_ALIAS TYPE = FORECAST AS SELECT s.ts, s.y FROM ${SC}.SALES AS s(y, ts)`,
  /^FEATURE_NOT_SUPPORTED$/,
  "table alias column list",
);

const invalidQualifierCreates = [
  ["alias mismatch", `SELECT wrong.ts, s.y FROM ${SC}.SALES AS s`],
  ["value alias mismatch", `SELECT s.ts, wrong.y FROM ${SC}.SALES AS s`],
  ["different table", `SELECT other.ts, y FROM ${SC}.SALES`],
  ["different qualified table", `SELECT ${SC}.OTHER.ts, y FROM ${SC}.SALES`],
  ["quoted alias case", `SELECT "s".ts, s.y FROM ${SC}.SALES AS s`],
  ["quoted table case", `SELECT "sales".ts, "sales".y FROM ${SC}.SALES`],
  ["quoted schema case", `SELECT "ml_db"."s"."sales".ts, "ml_db"."s"."sales".y FROM ${SC}.SALES`],
];
const invalidQualifierNames = [];
for (const kind of ["FORECAST", "ANOMALY_DETECTION"]) {
  const tag = kind === "FORECAST" ? "F" : "A";
  for (const [index, [label, select]] of invalidQualifierCreates.entries()) {
    const name = `BAD_QUAL_${tag}_${index}`;
    invalidQualifierNames.push(name);
    await reject(
      main,
      `CREATE ML MODEL ${SC}.${name} TYPE = ${kind} AS ${select}`,
      /^(INVALID_PARAMETER_VALUE|FEATURE_NOT_SUPPORTED)$/,
      `invalid ${kind} column qualification: ${label}`,
    );
  }
}

await reject(
  main,
  `CREATE ML MODEL ${SC}.BAD_CLASS_SEASON TYPE = CLASSIFICATION SEASON_LENGTH = 7 AS SELECT ts, y FROM ${SC}.SALES`,
  /^(FEATURE_NOT_SUPPORTED|INVALID_PARAMETER_VALUE|SYNTAX_ERROR)$/,
  "classification rejects SEASON_LENGTH",
);

const overflowCreate = await main.tx(
  `CREATE ML MODEL ${SC}.OVERFLOW_F TYPE = FORECAST SEASON_LENGTH = 7 AS SELECT ts, y FROM ${SC}.OVERFLOW_SERIES`,
);
if (overflowCreate.error !== undefined) {
  assert.match(
    String(overflowCreate.error.code),
    /^(INVALID_PARAMETER_VALUE|INVALID_VALUE_FOR_TYPE|NUMERIC_VALUE_OUT_OF_RANGE|FEATURE_NOT_SUPPORTED)$/,
    `overflow create: ${overflowCreate.error.message}`,
  );
} else {
  await reject(
    main,
    `SELECT * FROM TABLE(FORECAST(${SC}.OVERFLOW_F, 14))`,
    /^(NUMERIC_VALUE_OUT_OF_RANGE|INVALID_PARAMETER_VALUE|INVALID_VALUE_FOR_TYPE|FEATURE_NOT_SUPPORTED)$/,
    "overflowing forecast grid",
  );
  await main(`DROP ML MODEL ${SC}.OVERFLOW_F`);
}

const afterInvalid = await main(`SHOW ML MODELS IN SCHEMA ${SC}`);
for (const [, name] of invalidCreates) {
  assert(!modelShown(afterInvalid, name), `failed create published ${name}`);
}
for (const name of invalidQualifierNames) {
  assert(!modelShown(afterInvalid, name), `failed create published ${name}`);
}
assert(!modelShown(afterInvalid, "BAD_CLASS_SEASON"), "failed create published BAD_CLASS_SEASON");
assert(!modelShown(afterInvalid, "NO_CREATE") && !modelShown(afterInvalid, "NO_SELECT"));

await main(
  `CREATE ML MODEL ${SC}.NUMBER_F TYPE = FORECAST SEASON_LENGTH = 7 AS SELECT s.ts, s.y FROM ${SC}.NUMBER_SALES AS s`,
);
assertForecastRows(
  await main(`SELECT * FROM TABLE(FORECAST(${SC}.NUMBER_F, 1))`),
  1,
  tsAt(TRAIN_N),
  "NUMBER(38,0) time column with plain alias",
);

await main(
  `CREATE ML MODEL ${SC}.F TYPE = FORECAST SEASON_LENGTH = 7 AS SELECT ts, y FROM ${SC}.SALES`,
);
await main(
  `CREATE ML MODEL ${SC}.A TYPE = ANOMALY_DETECTION AS SELECT ts, y FROM ${SC}.SALES`,
);
await reject(
  main,
  `CREATE ML MODEL ${SC}.F TYPE = FORECAST AS SELECT ts, y FROM ${SC}.SALES`,
  /^OBJECT_ALREADY_EXISTS$/,
  "duplicate model name",
);

const shown = await main(`SHOW ML MODELS IN SCHEMA ${SC}`);
assert(modelShown(shown, "F") && modelShown(shown, "A"), "SHOW ML MODELS IN SCHEMA missing models");
const shownAll = await main("SHOW ML MODELS");
assert(modelShown(shownAll, "F") && modelShown(shownAll, "A"), "SHOW ML MODELS missing models");
const describedForecast = await main(`DESCRIBE ML MODEL ${SC}.F`);
assert.ok(describedForecast.rows.length > 0, "DESCRIBE ML MODEL returned no rows");
const forecastDescription = describeValues(describedForecast);
assert.ok(forecastDescription.includes("FORECAST"), "DESCRIBE missing model kind");
assert.ok(
  forecastDescription.some((value) => value === "F" || value.endsWith(".F")),
  "DESCRIBE missing model name",
);
const describedAnomaly = await main(`DESCRIBE ML MODEL ${SC}.A`);
assert.ok(describeValues(describedAnomaly).includes("ANOMALY_DETECTION"), "DESCRIBE anomaly kind");

const holdout = await main(`SELECT * FROM TABLE(FORECAST(${SC}.F, 14))`);
assertForecastRows(holdout, HOLDOUT_N, tsAt(TRAIN_N), "holdout forecast");
let inInterval = 0;
let absoluteError = 0;
let seasonalNaiveError = 0;
for (let i = 0; i < HOLDOUT_N; i++) {
  const actual = yAt(TRAIN_N + i);
  const [, forecast, lower, upper] = holdout.rows[i];
  if (actual >= lower && actual <= upper) inInterval++;
  absoluteError += Math.abs(forecast - actual);
  seasonalNaiveError += Math.abs(yAt(TRAIN_N + i - SEASON) - actual);
  assert.ok(forecast > 0 && forecast < 300, `unexpected unmasked forecast scale: ${forecast}`);
}
const mae = absoluteError / HOLDOUT_N;
const seasonalNaiveMae = seasonalNaiveError / HOLDOUT_N;
assert.ok(Number.isFinite(mae) && Number.isFinite(seasonalNaiveMae), "non-finite holdout error");
console.log(
  target,
  `forecast holdout count=${HOLDOUT_N} in_interval=${inInterval}/${HOLDOUT_N}`,
  `coverage=${(inInterval / HOLDOUT_N).toFixed(4)}`,
  `mae=${mae.toFixed(4)} seasonal_naive_mae=${seasonalNaiveMae.toFixed(4)}`,
);

const singleForecast = await main(`SELECT * FROM TABLE(FORECAST(${SC}.F, 1))`);
assertForecastRows(singleForecast, 1, tsAt(TRAIN_N), "forecast 1 period");
for (const periods of [64, 65, 120]) {
  const forecast = await main(`SELECT * FROM TABLE(FORECAST(${SC}.F, ${periods}))`);
  assertForecastRows(forecast, periods, tsAt(TRAIN_N), `forecast ${periods} periods`);
}
for (const periods of ["0", "121", "1.5", "-1", "NULL"]) {
  await reject(
    main,
    `SELECT * FROM TABLE(FORECAST(${SC}.F, ${periods}))`,
    INVALID_FUNCTION_ARG,
    `forecast periods ${periods}`,
  );
}
await reject(
  main,
  `SELECT * FROM TABLE(FORECAST(${SC}.A, 1))`,
  /^(OBJECT_NOT_FOUND|INVALID_PARAMETER_VALUE|INVALID_VALUE_FOR_TYPE)$/,
  "forecast on anomaly model",
);
await reject(
  main,
  `SELECT * FROM TABLE(ANOMALY_DETECTION(${SC}.F, ${tsAt(TRAIN_N)}, ${sqlNumber(yAt(TRAIN_N))}))`,
  /^(OBJECT_NOT_FOUND|INVALID_PARAMETER_VALUE|INVALID_VALUE_FOR_TYPE)$/,
  "anomaly detection on forecast model",
);

const nextTs = tsAt(TRAIN_N);
const nextActual = yAt(TRAIN_N);
const anomalyBase = parseAnomalyRow(
  await main(
    `SELECT * FROM TABLE(ANOMALY_DETECTION(${SC}.A, ${nextTs}, ${sqlNumber(nextActual)}))`,
  ),
  nextTs,
  "anomaly observed holdout",
);
assert.equal(
  anomalyBase.isAnomaly,
  nextActual < anomalyBase.lower || nextActual > anomalyBase.upper,
  "anomaly flag must match interval bounds",
);
const normalAnomaly = parseAnomalyRow(
  await main(
    `SELECT * FROM TABLE(ANOMALY_DETECTION(${SC}.A, ${nextTs}, ${sqlNumber(anomalyBase.forecast)}))`,
  ),
  nextTs,
  "normal point at forecast",
);
assert.equal(normalAnomaly.isAnomaly, false, "forecast center must be inside interval");
for (const [label, value, expected] of [
  ["lower boundary", normalAnomaly.lower, false],
  ["upper boundary", normalAnomaly.upper, false],
  ["below lower", normalAnomaly.lower - 1000, true],
  ["above upper", normalAnomaly.upper + 1000, true],
]) {
  const parsed = parseAnomalyRow(
    await main(
      `SELECT * FROM TABLE(ANOMALY_DETECTION(${SC}.A, ${nextTs}, ${sqlNumber(value)}))`,
    ),
    nextTs,
    label,
  );
  assert.equal(parsed.isAnomaly, expected, `${label}: IS_ANOMALY`);
  assert.ok(Math.abs(parsed.forecast - normalAnomaly.forecast) <= 1e-9, `${label}: forecast changed`);
  assert.ok(Math.abs(parsed.lower - normalAnomaly.lower) <= 1e-9, `${label}: lower changed`);
  assert.ok(Math.abs(parsed.upper - normalAnomaly.upper) <= 1e-9, `${label}: upper changed`);
}
for (const horizon of [64, 65, 120]) {
  const horizonTs = tsAt(TRAIN_N + horizon - 1);
  parseAnomalyRow(
    await main(`SELECT * FROM TABLE(ANOMALY_DETECTION(${SC}.A, ${horizonTs}, 100.0))`),
    horizonTs,
    `horizon point ${horizon}`,
  );
}
for (const [label, timestamp, value] of [
  ["past timestamp", tsAt(TRAIN_N - 1), "100.0"],
  ["off-grid timestamp", nextTs + 1, "100.0"],
  ["beyond horizon", tsAt(TRAIN_N + 120), "100.0"],
  ["null value", nextTs, "NULL"],
  ["non-finite value", nextTs, "CAST('NaN' AS DOUBLE)"],
]) {
  await reject(
    main,
    `SELECT * FROM TABLE(ANOMALY_DETECTION(${SC}.A, ${timestamp}, ${value}))`,
    INVALID_FUNCTION_ARG,
    `anomaly ${label}`,
  );
}

await main(`ALTER ML MODEL ${SC}.F RETRAIN`);
const hiddenShow = await nocreate(`SHOW ML MODELS IN SCHEMA ${SC}`);
assert(!modelShown(hiddenShow, "F") && !modelShown(hiddenShow, "A"), "role without USAGE saw models");
await reject(nocreate, `DESCRIBE ML MODEL ${SC}.F`, /^OBJECT_NOT_FOUND$/, "describe without USAGE");
await reject(
  nocreate,
  `SELECT * FROM TABLE(FORECAST(${SC}.F, 1))`,
  /^OBJECT_NOT_FOUND$/,
  "forecast without USAGE",
);

await main(`ALTER ML MODEL ${SC}.F RETRAIN`);
await reject(
  main2,
  `SELECT * FROM TABLE(FORECAST(${SC}.F, 1))`,
  /^OBJECT_NOT_FOUND$/,
  "other user with the same roles",
);
await reject(
  main2,
  `SELECT * FROM TABLE(ANOMALY_DETECTION(${SC}.A, ${nextTs}, ${sqlNumber(nextActual)}))`,
  /^OBJECT_NOT_FOUND$/,
  "other user anomaly with the same roles",
);

await main(`ALTER ML MODEL ${SC}.F RETRAIN`);
await runAll(main, `USE ROLE ${R_SECOND}`, `USE SECONDARY ROLES ${R_MAIN}`);
await reject(
  main,
  `SELECT * FROM TABLE(FORECAST(${SC}.F, 1))`,
  /^OBJECT_NOT_FOUND$/,
  "primary and secondary roles swapped",
);
await runAll(main, `USE ROLE ${R_MAIN}`, `USE SECONDARY ROLES ${R_SECOND}`);
assertForecastRows(
  await main(`SELECT * FROM TABLE(FORECAST(${SC}.F, 1))`),
  1,
  tsAt(TRAIN_N),
  "after restoring primary and secondary roles",
);
await main(`ALTER ML MODEL ${SC}.F RETRAIN`);
await main("USE SECONDARY ROLES NONE");
await reject(
  main,
  `SELECT * FROM TABLE(FORECAST(${SC}.F, 1))`,
  /^OBJECT_NOT_FOUND$/,
  "secondary role set reduced",
);
await main(`USE SECONDARY ROLES ${R_SECOND}`);
assertForecastRows(
  await main(`SELECT * FROM TABLE(FORECAST(${SC}.F, 1))`),
  1,
  tsAt(TRAIN_N),
  "after restoring secondary role set",
);
console.log(target, "other user, primary/secondary swap, and narrower active roles rejected");

await main(`ALTER ML MODEL ${SC}.F RETRAIN`);
assertForecastRows(
  await main(`SELECT * FROM TABLE(FORECAST(${SC}.F, 1))`),
  1,
  tsAt(TRAIN_N),
  "before input table change",
);
await admin(`INSERT INTO ${SC}.SALES VALUES (${tsAt(TRAIN_N)}, ${sqlNumber(nextActual)})`);
await reject(
  main,
  `SELECT * FROM TABLE(FORECAST(${SC}.F, 1))`,
  /^OBJECT_NOT_FOUND$/,
  "input table change invalidated inference",
);
await main(`ALTER ML MODEL ${SC}.F RETRAIN`);
assertForecastRows(
  await main(`SELECT * FROM TABLE(FORECAST(${SC}.F, 1))`),
  1,
  tsAt(TRAIN_N + 1),
  "after input table retrain",
);
console.log(target, "input table change invalidated inference and retrain recovered");

await map(
  `CREATE ML MODEL ${SC}.MASKED_F TYPE = FORECAST SEASON_LENGTH = 7 AS SELECT ts, y FROM ${SC}.MASK_SALES`,
);
const maskedForecast = await map(`SELECT * FROM TABLE(FORECAST(${SC}.MASKED_F, 7))`);
assertForecastRows(maskedForecast, 7, tsAt(TRAIN_N), "masked forecast");
for (const [, forecast] of maskedForecast.rows) {
  assert.ok(forecast > 800 && forecast < 1600, `masking policy not applied during training: ${forecast}`);
}
console.log(target, `masking applied during training forecast=${maskedForecast.rows[0][1].toFixed(3)}`);
await map(`ALTER ML MODEL ${SC}.MASKED_F RETRAIN`);
await admin(
  `ALTER MASKING POLICY ${SC}.MASK_Y SET BODY -> CASE WHEN CURRENT_ROLE()='ACCOUNTADMIN' THEN v ELSE v + 2000.0 END`,
);
await reject(
  map,
  `SELECT * FROM TABLE(FORECAST(${SC}.MASKED_F, 1))`,
  /^OBJECT_NOT_FOUND$/,
  "masking policy change invalidated inference",
);
await map(`ALTER ML MODEL ${SC}.MASKED_F RETRAIN`);
const remaskedForecast = await map(`SELECT * FROM TABLE(FORECAST(${SC}.MASKED_F, 7))`);
assertForecastRows(remaskedForecast, 7, tsAt(TRAIN_N), "remasked forecast");
for (const [, forecast] of remaskedForecast.rows) {
  assert.ok(forecast > 1800 && forecast < 2600, `updated masking policy not applied: ${forecast}`);
}
console.log(
  target,
  `masking policy change invalidated and retrain recovered forecast=${remaskedForecast.rows[0][1].toFixed(3)}`,
);

await map(
  `CREATE ML MODEL ${SC}.RAP_F TYPE = FORECAST SEASON_LENGTH = 7 AS SELECT ts, y FROM ${SC}.RAP_SALES`,
);
const rapForecast = await map(`SELECT * FROM TABLE(FORECAST(${SC}.RAP_F, 14))`);
assertForecastRows(rapForecast, 14, tsAt(TRAIN_N), "row access policy filtered forecast");
console.log(target, "row access policy filtered training rows; first timestamp", rapForecast.rows[0][0]);
await map(`ALTER ML MODEL ${SC}.RAP_F RETRAIN`);
await admin(`INSERT INTO ${SC}.RAP_MAP VALUES ('${R_MAP}', 'west')`);
await reject(
  map,
  `SELECT * FROM TABLE(FORECAST(${SC}.RAP_F, 1))`,
  /^OBJECT_NOT_FOUND$/,
  "mapping table change invalidated inference",
);
await map(`ALTER ML MODEL ${SC}.RAP_F RETRAIN`);
assertForecastRows(
  await map(`SELECT * FROM TABLE(FORECAST(${SC}.RAP_F, 14))`),
  14,
  tsAt(TOTAL_N),
  "forecast after mapping expansion",
);
console.log(target, "mapping table change invalidated existing model and retrain saw added rows");
await map(`ALTER ML MODEL ${SC}.RAP_F RETRAIN`);
await admin(`DELETE FROM ${SC}.RAP_MAP WHERE role_name = '${R_MAP}'`);
await reject(
  map,
  `SELECT * FROM TABLE(FORECAST(${SC}.RAP_F, 1))`,
  /^OBJECT_NOT_FOUND$/,
  "mapping removal invalidated inference",
);
await reject(
  map,
  `ALTER ML MODEL ${SC}.RAP_F RETRAIN`,
  INVALID_INPUT,
  "retrain with no visible rows",
);
await admin(`INSERT INTO ${SC}.RAP_MAP VALUES ('${R_MAP}', 'east')`);
await map(`ALTER ML MODEL ${SC}.RAP_F RETRAIN`);
assertForecastRows(
  await map(`SELECT * FROM TABLE(FORECAST(${SC}.RAP_F, 14))`),
  14,
  tsAt(TRAIN_N),
  "forecast after mapping restore",
);
console.log(target, "failed retrain preserved model and mapping restore recovered");

await map(`GRANT USAGE ON ML MODEL ${SC}.RAP_F TO ROLE ${R_NARROW}`);
await map(`ALTER ML MODEL ${SC}.RAP_F RETRAIN`);
await reject(
  narrow,
  `SELECT * FROM TABLE(FORECAST(${SC}.RAP_F, 1))`,
  /^OBJECT_NOT_FOUND$/,
  "narrower role inference",
);
const narrowShow = await narrow(`SHOW ML MODELS IN SCHEMA ${SC}`);
assert(modelShown(narrowShow, "RAP_F"), "USAGE holder cannot see model in SHOW");
assert(
  !modelShown(narrowShow, "F") && !modelShown(narrowShow, "MASKED_F"),
  "SHOW exposed models without USAGE",
);
assert.ok((await narrow(`DESCRIBE ML MODEL ${SC}.RAP_F`)).rows.length > 0, "USAGE holder DESCRIBE failed");
await reject(narrow, `DESCRIBE ML MODEL ${SC}.F`, /^OBJECT_NOT_FOUND$/, "DESCRIBE without USAGE");
await reject(
  narrow,
  `ALTER ML MODEL ${SC}.RAP_F RETRAIN`,
  /^(INSUFFICIENT_PRIVILEGES|OBJECT_NOT_FOUND)$/,
  "non-owner retrain",
);
await reject(
  narrow,
  `DROP ML MODEL ${SC}.RAP_F`,
  /^(INSUFFICIENT_PRIVILEGES|OBJECT_NOT_FOUND)$/,
  "non-owner drop",
);
await map(`REVOKE USAGE ON ML MODEL ${SC}.RAP_F FROM ROLE ${R_NARROW}`);
await map(`ALTER ML MODEL ${SC}.RAP_F RETRAIN`);
await reject(
  narrow,
  `SELECT * FROM TABLE(FORECAST(${SC}.RAP_F, 1))`,
  /^OBJECT_NOT_FOUND$/,
  "inference after USAGE revocation",
);
assert(!modelShown(await narrow(`SHOW ML MODELS IN SCHEMA ${SC}`), "RAP_F"), "revoked model still shown");
await reject(
  narrow,
  `DESCRIBE ML MODEL ${SC}.RAP_F`,
  /^OBJECT_NOT_FOUND$/,
  "DESCRIBE after USAGE revocation",
);
console.log(target, "narrower role, metadata visibility, non-owner management, and USAGE revocation passed");

await main(`ALTER ML MODEL ${SC}.F RETRAIN`);
assertForecastRows(
  await main(`SELECT * FROM TABLE(FORECAST(${SC}.F, 1))`),
  1,
  tsAt(TRAIN_N + 1),
  "fresh main before SELECT revocation",
);
await runAll(
  admin,
  `REVOKE SELECT ON TABLE ${SC}.SALES FROM ROLE ${R_MAIN}`,
  `REVOKE SELECT ON TABLE ${SC}.SALES FROM ROLE ${R_SECOND}`,
);
await reject(
  main,
  `SELECT * FROM TABLE(FORECAST(${SC}.F, 1))`,
  /^OBJECT_NOT_FOUND$/,
  "existing inference after input SELECT revoked",
);
await reject(
  main,
  `ALTER ML MODEL ${SC}.F RETRAIN`,
  /^(INSUFFICIENT_PRIVILEGES|OBJECT_NOT_FOUND)$/,
  "retrain after input SELECT revoked",
);
await runAll(
  admin,
  `GRANT SELECT ON TABLE ${SC}.SALES TO ROLE ${R_MAIN}`,
  `GRANT SELECT ON TABLE ${SC}.SALES TO ROLE ${R_SECOND}`,
);
await main(`ALTER ML MODEL ${SC}.F RETRAIN`);
assertForecastRows(
  await main(`SELECT * FROM TABLE(FORECAST(${SC}.F, 1))`),
  1,
  tsAt(TRAIN_N + 1),
  "after SELECT regrant retrain",
);
console.log(
  target,
  "existing inference rejected and retrain failed after SELECT revocation; regrant and retrain recovered",
);

const cloneSrc = `${DB}.CLONE_SRC`;
const cloneDst = `${DB}.CLONE_DST`;
await runAll(admin, `CREATE SCHEMA ${cloneSrc}`, `CREATE TABLE ${cloneSrc}.TS (ts BIGINT, y DOUBLE)`);
await admin(`INSERT INTO ${cloneSrc}.TS VALUES ${valuesSql(trainRows)}`);
await admin(
  `CREATE ML MODEL ${cloneSrc}.CLONE_F TYPE = FORECAST SEASON_LENGTH = 7 AS SELECT ts, y FROM ${cloneSrc}.TS`,
);
assertForecastRows(
  await admin(`SELECT * FROM TABLE(FORECAST(${cloneSrc}.CLONE_F, 1))`),
  1,
  tsAt(TRAIN_N),
  "clone source forecast",
);
await admin(`CREATE SCHEMA ${cloneDst} CLONE ${cloneSrc}`);
assert(
  !modelShown(await admin(`SHOW ML MODELS IN SCHEMA ${cloneDst}`), "CLONE_F"),
  "schema CLONE copied the ML model",
);
await reject(
  admin,
  `DESCRIBE ML MODEL ${cloneDst}.CLONE_F`,
  /^OBJECT_NOT_FOUND$/,
  "cloned model describe",
);
await reject(
  admin,
  `SELECT * FROM TABLE(FORECAST(${cloneDst}.CLONE_F, 1))`,
  /^OBJECT_NOT_FOUND$/,
  "cloned model forecast",
);
assertForecastRows(
  await admin(`SELECT * FROM TABLE(FORECAST(${cloneSrc}.CLONE_F, 1))`),
  1,
  tsAt(TRAIN_N),
  "clone source after clone",
);
console.log(target, "schema CLONE excluded the ML model");

await reject(
  admin,
  `DROP ML MODEL ${SC}.F`,
  /^(OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES)$/,
  "non-owner admin drop",
);
await main(`DROP ML MODEL ${SC}.A`);
await reject(
  main,
  `SELECT * FROM TABLE(ANOMALY_DETECTION(${SC}.A, ${tsAt(TRAIN_N)}, 100.0))`,
  /^OBJECT_NOT_FOUND$/,
  "dropped anomaly model inference",
);
const afterDropAnomaly = await main(`SHOW ML MODELS IN SCHEMA ${SC}`);
assert(!modelShown(afterDropAnomaly, "A") && modelShown(afterDropAnomaly, "F"), "A still listed after DROP");
await main(`DROP ML MODEL ${SC}.F`);
await reject(
  main,
  `SELECT * FROM TABLE(FORECAST(${SC}.F, 1))`,
  /^OBJECT_NOT_FOUND$/,
  "dropped forecast model inference",
);
assert(!modelShown(await main(`SHOW ML MODELS IN SCHEMA ${SC}`), "F"), "F still listed after DROP");
console.log(target, "owner DROP removes model and inference fails");

await runClassificationContract({
  target,
  WH,
  DB,
  SC,
  admin,
  main,
  main2,
  map,
  narrow,
  nocreate,
  noselect,
  reject,
  runAll,
  roles: { R_MAIN, R_SECOND, R_MAP, R_NARROW, R_NOCREATE, R_NOSELECT },
});

console.log("OK", target, "ML time-series contract passed");
