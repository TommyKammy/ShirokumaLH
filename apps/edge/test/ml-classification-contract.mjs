// ML分類モデル（docs/spec/ml-classification.md）のWorkers/Node両エッジ実SQL契約。
// ml-timeseries-contract.mjs から既存のログイン・スキーマ・ロールを再利用して実行する。
import assert from "node:assert/strict";

const CLASSIFICATION_COLUMNS = [
  "PREDICTED_CLASS",
  "PROBABILITY_0",
  "PROBABILITY_1",
  "FEATURE_IMPORTANCES",
];
const INVALID_INPUT =
  /^(SYNTAX_ERROR|INVALID_PARAMETER_VALUE|INVALID_VALUE_FOR_TYPE|NUMERIC_VALUE_OUT_OF_RANGE|FEATURE_NOT_SUPPORTED|RESOURCE_LIMIT_EXCEEDED|POLICY_VIOLATION)$/;
const INVALID_FUNCTION_ARG =
  /^(SYNTAX_ERROR|INVALID_PARAMETER_VALUE|INVALID_VALUE_FOR_TYPE|NUMERIC_VALUE_OUT_OF_RANGE|FEATURE_NOT_SUPPORTED)$/;
const NOT_FOUND = /^OBJECT_NOT_FOUND$/;
const NOT_PRIVILEGED = /^(INSUFFICIENT_PRIVILEGES|OBJECT_NOT_FOUND)$/;
const KIND_MISMATCH =
  /^(OBJECT_NOT_FOUND|INVALID_PARAMETER_VALUE|INVALID_VALUE_FOR_TYPE|FEATURE_NOT_SUPPORTED)$/;
const INVALID_INFERENCE =
  /^(SYNTAX_ERROR|INVALID_PARAMETER_VALUE|INVALID_VALUE_FOR_TYPE|NUMERIC_VALUE_OUT_OF_RANGE|FEATURE_NOT_SUPPORTED|OBJECT_NOT_FOUND)$/;

function sqlLiteral(value) {
  if (value === null) return "NULL";
  if (typeof value === "number") {
    assert.ok(Number.isFinite(value), `non-finite SQL number: ${value}`);
    return Object.is(value, -0) ? "0" : String(value);
  }
  if (typeof value === "bigint") return value.toString();
  if (typeof value === "object" && value !== null && typeof value.raw === "string") {
    return value.raw;
  }
  return "'" + String(value).replace(/'/g, "''") + "'";
}

function valuesSql(rows) {
  return rows
    .map((row) => "(" + row.map(sqlLiteral).join(",") + ")")
    .join(",");
}

function rowNumber(index) {
  return ((index % 7) - 3) / 2;
}

function makeClassificationData() {
  let state = 0x27c1a551 >>> 0;
  const rand = () => {
    state = (Math.imul(state, 1664525) + 1013904223) >>> 0;
    return state / 4294967296;
  };
  const round = (value) => Math.round(value * 1e6) / 1e6;
  const class0 = [];
  const class1 = [];
  while (class0.length < 500 || class1.length < 500) {
    const x1 = round((rand() * 2 - 1) * 2);
    const x2 = round((rand() * 2 - 1) * 2);
    const x3 = round((rand() * 2 - 1) * 2);
    const noise = round((rand() * 2 - 1) * 0.25);
    const label = 1.8 * x1 - 1.25 * x2 + 0.55 * x3 + noise >= 0 ? 1 : 0;
    const features = [x1, x2, x3, 3.25];
    if (label === 0 && class0.length < 500) class0.push({ features, label });
    if (label === 1 && class1.length < 500) class1.push({ features, label });
  }
  return {
    class0,
    class1,
    train: [...class0.slice(0, 400), ...class1.slice(0, 400)],
    evalRows: [...class0.slice(400, 500), ...class1.slice(400, 500)],
  };
}

function makeBasicLabelRows(labels) {
  return Array.from({ length: 16 }, (_, i) => [
    ((i % 7) - 3) / 2,
    ((i % 5) - 2) / 2,
    labels[i % labels.length],
  ]);
}

function makeWideRows(featureCount) {
  return Array.from({ length: 32 }, (_, j) => {
    const label = j < 16 ? 0 : 1;
    const features = Array.from({ length: featureCount }, (_, k) => {
      const value =
        (((j * (k + 3) + k * 5) % 19) - 9) / 6 + (label === 1 ? 0.2 : -0.2);
      return Math.round(value * 1e6) / 1e6;
    });
    return [...features, label];
  });
}

function makeConstRows() {
  return Array.from({ length: 32 }, (_, i) => [1.5, -2.25, i % 2]);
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

function showModelRow(result, name) {
  const expected = name.toUpperCase();
  const matches = (value) => {
    const text = String(value ?? "").toUpperCase();
    return text === expected || text.endsWith("." + expected);
  };
  const nameIndex = result.columns.findIndex((column) => String(column).toLowerCase() === "name");
  return result.rows.find((row) => (nameIndex >= 0 ? matches(row[nameIndex]) : row.some(matches)));
}

function showColumnIndex(result, name) {
  return result.columns.findIndex((column) => String(column).toLowerCase() === name);
}

function describeProperties(result) {
  const properties = new Map();
  for (const row of result.rows) {
    if (row.length >= 2) properties.set(String(row[0]).toUpperCase(), String(row[1] ?? ""));
  }
  return properties;
}

function classifySql(model, featuresJson) {
  assert.equal(typeof featuresJson, "string", "features must be a JSON string");
  return `SELECT * FROM TABLE(CLASSIFICATION(${model}, '${featuresJson.replace(/'/g, "''")}'))`;
}

function parseImportances(text, featureCount, label, { allowZero = false } = {}) {
  assert.equal(typeof text, "string", `${label}: FEATURE_IMPORTANCES must be a JSON string`);
  let parsed;
  try {
    parsed = JSON.parse(text);
  } catch (error) {
    assert.fail(`${label}: FEATURE_IMPORTANCES is not JSON: ${text}: ${error}`);
  }
  assert.ok(Array.isArray(parsed), `${label}: FEATURE_IMPORTANCES must be a JSON array`);
  assert.equal(parsed.length, featureCount, `${label}: FEATURE_IMPORTANCES length`);
  let sum = 0;
  for (let i = 0; i < featureCount; i++) {
    const value = parsed[i];
    assert.equal(typeof value, "number", `${label}: importance[${i}] must be a number`);
    assert.ok(Number.isFinite(value), `${label}: importance[${i}] must be finite`);
    assert.ok(value >= 0 && value <= 1 + 1e-9, `${label}: importance[${i}] out of range: ${value}`);
    sum += value;
  }
  if (sum <= 1e-9) {
    for (let i = 0; i < featureCount; i++) {
      assert.ok(Math.abs(parsed[i]) <= 1e-9, `${label}: zero-sum importance[${i}] must be 0`);
    }
  } else {
    assert.ok(Math.abs(sum - 1) <= 1e-6, `${label}: importance sum must be 1, got ${sum}`);
  }
  if (allowZero) assert.ok(sum <= 1e-9, `${label}: expected all-zero importances, got ${sum}`);
  return { values: parsed, sum };
}

function parseClassificationResult(result, featureCount, label, options = {}) {
  assert.deepEqual(
    result.columns.map((column) => String(column).toUpperCase()),
    CLASSIFICATION_COLUMNS,
    `${label}: columns`,
  );
  assert.equal(result.rows.length, 1, `${label}: row count`);
  const [predicted, probability0, probability1, importancesText] = result.rows[0];
  assert.equal(typeof predicted, "number", `${label}: PREDICTED_CLASS number`);
  assert.ok(predicted === 0 || predicted === 1, `${label}: PREDICTED_CLASS 0 or 1, got ${predicted}`);
  for (const [column, value] of [
    ["PROBABILITY_0", probability0],
    ["PROBABILITY_1", probability1],
  ]) {
    assert.equal(typeof value, "number", `${label}: ${column} number`);
    assert.ok(Number.isFinite(value), `${label}: ${column} finite`);
    assert.ok(value >= 0 && value <= 1, `${label}: ${column} in [0,1], got ${value}`);
  }
  assert.ok(
    Math.abs(probability0 + probability1 - 1) <= 1e-6,
    `${label}: probability sum must be 1, got ${probability0 + probability1}`,
  );
  assert.equal(
    predicted,
    probability1 >= 0.5 ? 1 : 0,
    `${label}: PREDICTED_CLASS must follow P(class 1) >= 0.5`,
  );
  const importances = parseImportances(
    importancesText,
    featureCount,
    label,
    options,
  );
  return {
    predicted,
    probability0,
    probability1,
    importances: importances.values,
    importanceSum: importances.sum,
  };
}

function assertClose(actual, expected, tolerance, label) {
  assert.ok(
    Math.abs(actual - expected) <= tolerance,
    `${label}: expected ${expected}, got ${actual} (tolerance ${tolerance})`,
  );
}

function percentile(values, ratio) {
  const sorted = [...values].sort((a, b) => a - b);
  const position = (sorted.length - 1) * ratio;
  const lower = Math.floor(position);
  const upper = Math.ceil(position);
  return sorted[lower] + (sorted[upper] - sorted[lower]) * (position - lower);
}

export async function runClassificationContract(ctx) {
  const {
    target,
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
    roles,
  } = ctx;
  const { R_MAIN, R_SECOND, R_MAP, R_NARROW } = roles;

  const mainModel = `${SC}.CLASS_C`;
  const orderModel = `${SC}.CLASS_ORDER`;
  const forecastModel = `${SC}.CLASS_FORECAST`;
  const twoModel = `${SC}.CLASS_TWO`;
  const oneModel = `${SC}.CLASS_ONE`;
  const wideModel = `${SC}.CLASS_WIDE_C`;
  const constModel = `${SC}.CLASS_CONST_C`;
  const maskedModel = `${SC}.CLASS_MASKED_C`;
  const maskBaseModel = `${SC}.CLASS_MASK_BASE`;
  const rapModel = `${SC}.CLASS_RAP_C`;

  const data = makeClassificationData();
  const mainTrainRows = data.train.map((row) => [...row.features, row.label]);
  const smallRows = [...data.class0.slice(0, 8), ...data.class1.slice(0, 8)].map((row) => [
    row.features[0],
    row.features[1],
    row.features[3],
    row.label,
  ]);
  const maskTrainRows = [...data.class0.slice(0, 100), ...data.class1.slice(0, 100)].map((row) => [
    ...row.features,
    row.label,
  ]);
  const rapBaseRows = [...data.class0.slice(100, 200), ...data.class1.slice(100, 200)];
  const rapRows = [
    ...rapBaseRows.map((row) => [...row.features, row.label, "east"]),
    ...rapBaseRows.map((row) => [...row.features, 1 - row.label, "west"]),
  ];
  const wideRows = makeWideRows(16);
  const tooWideRows = makeWideRows(17);
  const constRows = makeConstRows();
  const basicRows = makeBasicLabelRows([0, 1]);
  const nullFeatureRows = basicRows.map((row, i) => [row[0], i === 5 ? null : row[1], row[2]]);
  const nullLabelRows = basicRows.map((row, i) => [row[0], row[1], i === 5 ? null : row[2]]);
  const nanRow = [{ raw: "CAST('NaN' AS DOUBLE)" }, basicRows[5][1], basicRows[5][2]];
  const infRow = [{ raw: "CAST('Infinity' AS DOUBLE)" }, basicRows[5][1], basicRows[5][2]];
  const nanRows = basicRows.map((row, i) => (i === 5 ? nanRow : row));
  const infRows = basicRows.map((row, i) => (i === 5 ? infRow : row));
  const finiteBasicRows = basicRows.filter((_, i) => i !== 5);
  const badFeatureTypeRows = Array.from({ length: 16 }, (_, i) => [
    `f${i % 2}`,
    rowNumber(i),
    i % 2,
  ]);
  const badLabelDoubleRows = basicRows.map((row) => [row[0], row[1], Number(row[2])]);
  const badLabelDecimalRows = basicRows.map((row) => [row[0], row[1], row[2]]);
  const badLabelVarcharRows = basicRows.map((row) => [row[0], row[1], String(row[2])]);
  const badLabelValueRows = makeBasicLabelRows([0, 1, 2]);
  const oneClassRows = makeBasicLabelRows([0]);
  const tooShortRows = basicRows.slice(0, 15);
  const bigRows = Array.from({ length: 4097 }, (_, i) => [
    ((i % 11) - 5) / 3,
    ((i % 7) - 3) / 2,
    i % 2,
  ]);

  const wideColumns = Array.from(
    { length: 16 },
    (_, k) => `F${String(k + 1).padStart(2, "0")} DOUBLE`,
  ).join(", ");
  const tooWideColumns = Array.from(
    { length: 17 },
    (_, k) => `F${String(k + 1).padStart(2, "0")} DOUBLE`,
  ).join(", ");
  const wide17Select = Array.from(
    { length: 17 },
    (_, k) => `F${String(k + 1).padStart(2, "0")}`,
  ).join(", ");
  const wide16Select = Array.from(
    { length: 16 },
    (_, k) => `F${String(k + 1).padStart(2, "0")}`,
  ).join(", ");

  const tableNames = [
    "CLASS_SAMPLES",
    "CLASS_SMALL",
    "CLASS_WIDE",
    "CLASS_TOO_WIDE",
    "CLASS_CONST",
    "CLASS_MASKED",
    "CLASS_RAP",
    "CLASS_EMPTY",
    "CLASS_TOO_SHORT",
    "CLASS_TOO_LONG",
    "CLASS_NULL_FEATURE",
    "CLASS_NULL_LABEL",
    "CLASS_NAN",
    "CLASS_INF",
    "CLASS_BAD_FEATURE_TYPE",
    "CLASS_BAD_LABEL_DOUBLE",
    "CLASS_BAD_LABEL_DECIMAL",
    "CLASS_BAD_LABEL_VARCHAR",
    "CLASS_BAD_LABEL_VALUE",
    "CLASS_ONE_CLASS",
  ];

  await runAll(
    admin,
    `CREATE TABLE ${SC}.CLASS_SAMPLES (F1 DOUBLE, F2 DOUBLE, F3 DOUBLE, FLAT DOUBLE, LABEL NUMBER(38,0))`,
    `CREATE TABLE ${SC}.CLASS_SMALL (F1 DOUBLE, F2 DOUBLE, FLAT DOUBLE, LABEL DECIMAL(10,0))`,
    `CREATE TABLE ${SC}.CLASS_WIDE (${wideColumns}, LABEL BIGINT)`,
    `CREATE TABLE ${SC}.CLASS_TOO_WIDE (${tooWideColumns}, LABEL BIGINT)`,
    `CREATE TABLE ${SC}.CLASS_CONST (F1 DOUBLE, F2 DOUBLE, LABEL NUMBER(38,0))`,
    `CREATE TABLE ${SC}.CLASS_MASKED (F1 DOUBLE, F2 DOUBLE, F3 DOUBLE, FLAT DOUBLE, LABEL NUMBER(38,0))`,
    `CREATE TABLE ${SC}.CLASS_RAP (F1 DOUBLE, F2 DOUBLE, F3 DOUBLE, FLAT DOUBLE, LABEL NUMBER(38,0), REGION VARCHAR)`,
    `CREATE TABLE ${SC}.CLASS_EMPTY (F1 DOUBLE, F2 DOUBLE, LABEL NUMBER(38,0))`,
    `CREATE TABLE ${SC}.CLASS_TOO_SHORT (F1 DOUBLE, F2 DOUBLE, LABEL NUMBER(38,0))`,
    `CREATE TABLE ${SC}.CLASS_TOO_LONG (F1 DOUBLE, F2 DOUBLE, LABEL NUMBER(38,0))`,
    `CREATE TABLE ${SC}.CLASS_NULL_FEATURE (F1 DOUBLE, F2 DOUBLE, LABEL NUMBER(38,0))`,
    `CREATE TABLE ${SC}.CLASS_NULL_LABEL (F1 DOUBLE, F2 DOUBLE, LABEL NUMBER(38,0))`,
    `CREATE TABLE ${SC}.CLASS_NAN (F1 DOUBLE, F2 DOUBLE, LABEL NUMBER(38,0))`,
    `CREATE TABLE ${SC}.CLASS_INF (F1 DOUBLE, F2 DOUBLE, LABEL NUMBER(38,0))`,
    `CREATE TABLE ${SC}.CLASS_BAD_FEATURE_TYPE (F1 VARCHAR, F2 DOUBLE, LABEL NUMBER(38,0))`,
    `CREATE TABLE ${SC}.CLASS_BAD_LABEL_DOUBLE (F1 DOUBLE, F2 DOUBLE, LABEL DOUBLE)`,
    `CREATE TABLE ${SC}.CLASS_BAD_LABEL_DECIMAL (F1 DOUBLE, F2 DOUBLE, LABEL NUMBER(10,2))`,
    `CREATE TABLE ${SC}.CLASS_BAD_LABEL_VARCHAR (F1 DOUBLE, F2 DOUBLE, LABEL VARCHAR)`,
    `CREATE TABLE ${SC}.CLASS_BAD_LABEL_VALUE (F1 DOUBLE, F2 DOUBLE, LABEL NUMBER(38,0))`,
    `CREATE TABLE ${SC}.CLASS_ONE_CLASS (F1 DOUBLE, F2 DOUBLE, LABEL NUMBER(38,0))`,
  );

  async function insertRows(table, rows, chunkSize = 200) {
    for (let start = 0; start < rows.length; start += chunkSize) {
      await admin(
        `INSERT INTO ${table} VALUES ${valuesSql(rows.slice(start, start + chunkSize))}`,
      );
    }
  }

  // メインの学習表には学習用800行だけを入れる（評価用200行は入れない）。
  await insertRows(`${SC}.CLASS_SAMPLES`, mainTrainRows);
  await insertRows(`${SC}.CLASS_SMALL`, smallRows, 16);
  await insertRows(`${SC}.CLASS_WIDE`, wideRows, 32);
  await insertRows(`${SC}.CLASS_TOO_WIDE`, tooWideRows, 32);
  await insertRows(`${SC}.CLASS_CONST`, constRows, 32);
  await insertRows(`${SC}.CLASS_MASKED`, maskTrainRows);
  await insertRows(`${SC}.CLASS_RAP`, rapRows, 200);
  await insertRows(`${SC}.CLASS_NULL_FEATURE`, nullFeatureRows, 16);
  await insertRows(`${SC}.CLASS_NULL_LABEL`, nullLabelRows, 16);
  // 小数リテラルは DECIMAL に解決されるため、DOUBLE の非有限値と同じ VALUES に
  // 混在すると共通型が DECIMAL になり NUMERIC_VALUE_OUT_OF_RANGE で挿入が拒否される。
  // 挿入時の拒否を確認し、学習時の拒否試験用には有限行と非有限行を分けて入れる。
  await reject(
    admin,
    `INSERT INTO ${SC}.CLASS_NAN VALUES ${valuesSql(nanRows)}`,
    /^NUMERIC_VALUE_OUT_OF_RANGE$/,
    "classification NaN mixed numeric insert rejected",
  );
  await reject(
    admin,
    `INSERT INTO ${SC}.CLASS_INF VALUES ${valuesSql(infRows)}`,
    /^NUMERIC_VALUE_OUT_OF_RANGE$/,
    "classification Infinity mixed numeric insert rejected",
  );
  await insertRows(`${SC}.CLASS_NAN`, finiteBasicRows, 16);
  await insertRows(`${SC}.CLASS_INF`, finiteBasicRows, 16);
  await admin(`INSERT INTO ${SC}.CLASS_NAN VALUES ${valuesSql([nanRow])}`);
  await admin(`INSERT INTO ${SC}.CLASS_INF VALUES ${valuesSql([infRow])}`);
  for (const table of ["CLASS_NAN", "CLASS_INF"]) {
    const count = await admin(`SELECT COUNT(*) FROM ${SC}.${table}`);
    assert.equal(Number(count.rows[0][0]), 16, `${table} fixture must contain 16 rows`);
  }
  await insertRows(`${SC}.CLASS_BAD_FEATURE_TYPE`, badFeatureTypeRows, 16);
  await insertRows(`${SC}.CLASS_BAD_LABEL_DOUBLE`, badLabelDoubleRows, 16);
  await insertRows(`${SC}.CLASS_BAD_LABEL_DECIMAL`, badLabelDecimalRows, 16);
  await insertRows(`${SC}.CLASS_BAD_LABEL_VARCHAR`, badLabelVarcharRows, 16);
  await insertRows(`${SC}.CLASS_BAD_LABEL_VALUE`, badLabelValueRows, 16);
  await insertRows(`${SC}.CLASS_ONE_CLASS`, oneClassRows, 16);
  await insertRows(`${SC}.CLASS_TOO_SHORT`, tooShortRows, 15);
  await insertRows(`${SC}.CLASS_TOO_LONG`, bigRows, 512);
  const mainCount = await admin(`SELECT COUNT(*) FROM ${SC}.CLASS_SAMPLES`);
  assert.equal(Number(mainCount.rows[0][0]), 800, "training table must contain exactly 800 rows");

  await runAll(
    admin,
    `CREATE VIEW ${SC}.CLASS_VIEW AS SELECT F1, F2, FLAT, LABEL FROM ${SC}.CLASS_SAMPLES`,
    ...tableNames.map(
      (table) => `GRANT SELECT ON TABLE ${SC}.${table} TO ROLE ${R_MAIN}`,
    ),
    `GRANT SELECT ON VIEW ${SC}.CLASS_VIEW TO ROLE ${R_MAIN}`,
    `GRANT SELECT ON TABLE ${SC}.CLASS_SAMPLES TO ROLE ${roles.R_NOCREATE}`,
    `GRANT SELECT ON TABLE ${SC}.CLASS_MASKED TO ROLE ${R_MAP}`,
    `GRANT SELECT ON TABLE ${SC}.CLASS_RAP TO ROLE ${R_MAP}`,
    `CREATE MASKING POLICY ${SC}.CLASS_MASK_F1 AS (v DOUBLE) RETURNS DOUBLE -> CASE WHEN CURRENT_ROLE()='ACCOUNTADMIN' THEN v ELSE v + 1000.0 END`,
    `ALTER TABLE ${SC}.CLASS_MASKED MODIFY COLUMN F1 SET MASKING POLICY ${SC}.CLASS_MASK_F1`,
    `ALTER TABLE ${SC}.CLASS_RAP ADD ROW ACCESS POLICY ${SC}.RAP ON (REGION)`,
  );

  await reject(
    main,
    `DESCRIBE ML MODEL ${SC}.CLASS_MISSING`,
    NOT_FOUND,
    "missing classification model describe",
  );
  await reject(
    main,
    `ALTER ML MODEL ${SC}.CLASS_MISSING RETRAIN`,
    NOT_FOUND,
    "missing classification model retrain",
  );
  await reject(
    main,
    `DROP ML MODEL ${SC}.CLASS_MISSING`,
    NOT_FOUND,
    "missing classification model drop",
  );
  await reject(
    main,
    classifySql(`${SC}.CLASS_MISSING`, "[1,2,3,4]"),
    NOT_FOUND,
    "missing classification model inference",
  );

  await reject(
    nocreate,
    `CREATE ML MODEL ${SC}.CLASS_NO_CREATE TYPE = CLASSIFICATION AS SELECT F1, F2, LABEL FROM ${SC}.CLASS_SAMPLES`,
    /^INSUFFICIENT_PRIVILEGES$/,
    "classification create without CREATE ML MODEL",
  );
  await reject(
    noselect,
    `CREATE ML MODEL ${SC}.CLASS_NO_SELECT TYPE = CLASSIFICATION AS SELECT F1, F2, LABEL FROM ${SC}.CLASS_SAMPLES`,
    NOT_PRIVILEGED,
    "classification create without input SELECT",
  );

  const invalidCreates = [
    ["zero features", "BAD_CLASS_ZERO", `SELECT LABEL FROM ${SC}.CLASS_SMALL`],
    ["star projection", "BAD_CLASS_STAR", `SELECT * FROM ${SC}.CLASS_SMALL`],
    ["duplicate feature", "BAD_CLASS_DUP", `SELECT F1, F1, LABEL FROM ${SC}.CLASS_SMALL`],
    ["column alias", "BAD_CLASS_COL_ALIAS", `SELECT F1 AS X1, F2, LABEL FROM ${SC}.CLASS_SMALL`],
    [
      "implicit column alias",
      "BAD_CLASS_COL_ALIAS2",
      `SELECT F1 X1, F2, LABEL FROM ${SC}.CLASS_SMALL`,
    ],
    [
      "table alias column list",
      "BAD_CLASS_ALIAS_LIST",
      `SELECT s.F1, s.F2, s.LABEL FROM ${SC}.CLASS_SMALL AS s(F1, F2, LABEL)`,
    ],
    [
      "wrong column qualifier",
      "BAD_CLASS_WRONG_QUAL",
      `SELECT x.F1, s.F2, s.LABEL FROM ${SC}.CLASS_SMALL AS s`,
    ],
    ["expression", "BAD_CLASS_EXPR", `SELECT F1 * 2, F2, LABEL FROM ${SC}.CLASS_SMALL`],
    [
      "label not last",
      "BAD_CLASS_LABEL_MIDDLE",
      `SELECT F1, LABEL, F2 FROM ${SC}.CLASS_SMALL`,
    ],
    ["filter", "BAD_CLASS_FILTER", `SELECT F1, F2, LABEL FROM ${SC}.CLASS_SMALL WHERE LABEL = 1`],
    [
      "join",
      "BAD_CLASS_JOIN",
      `SELECT s.F1, s.F2, s.LABEL FROM ${SC}.CLASS_SMALL s JOIN ${SC}.CLASS_SMALL t ON s.LABEL = t.LABEL`,
    ],
    ["view", "BAD_CLASS_VIEW", `SELECT F1, F2, FLAT, LABEL FROM ${SC}.CLASS_VIEW`],
    [
      "time travel",
      "BAD_CLASS_TT",
      `SELECT F1, F2, LABEL FROM ${SC}.CLASS_SMALL AT(OFFSET => 0)`,
    ],
    [
      "cte",
      "BAD_CLASS_CTE",
      `WITH x AS (SELECT F1, F2, LABEL FROM ${SC}.CLASS_SMALL) SELECT F1, F2, LABEL FROM x`,
    ],
    [
      "subquery",
      "BAD_CLASS_SUBQUERY",
      `SELECT F1, F2, LABEL FROM (SELECT F1, F2, LABEL FROM ${SC}.CLASS_SMALL) AS q`,
    ],
    ["limit", "BAD_CLASS_LIMIT", `SELECT F1, F2, LABEL FROM ${SC}.CLASS_SMALL LIMIT 16`],
    ["order by", "BAD_CLASS_ORDER", `SELECT F1, F2, LABEL FROM ${SC}.CLASS_SMALL ORDER BY F1`],
    [
      "missing column",
      "BAD_CLASS_MISSING_COL",
      `SELECT F1, NO_SUCH_COLUMN, LABEL FROM ${SC}.CLASS_SMALL`,
    ],
    [
      "nonnumeric feature",
      "BAD_CLASS_FEATURE_TYPE",
      `SELECT F1, F2, LABEL FROM ${SC}.CLASS_BAD_FEATURE_TYPE`,
    ],
    [
      "double label",
      "BAD_CLASS_LABEL_DOUBLE",
      `SELECT F1, F2, LABEL FROM ${SC}.CLASS_BAD_LABEL_DOUBLE`,
    ],
    [
      "decimal scale label",
      "BAD_CLASS_LABEL_DECIMAL",
      `SELECT F1, F2, LABEL FROM ${SC}.CLASS_BAD_LABEL_DECIMAL`,
    ],
    [
      "varchar label",
      "BAD_CLASS_LABEL_VARCHAR",
      `SELECT F1, F2, LABEL FROM ${SC}.CLASS_BAD_LABEL_VARCHAR`,
    ],
    [
      "label value 2",
      "BAD_CLASS_LABEL_VALUE",
      `SELECT F1, F2, LABEL FROM ${SC}.CLASS_BAD_LABEL_VALUE`,
    ],
    [
      "single class",
      "BAD_CLASS_ONE_CLASS",
      `SELECT F1, F2, LABEL FROM ${SC}.CLASS_ONE_CLASS`,
    ],
    ["empty", "BAD_CLASS_EMPTY", `SELECT F1, F2, LABEL FROM ${SC}.CLASS_EMPTY`],
    ["too short", "BAD_CLASS_SHORT", `SELECT F1, F2, LABEL FROM ${SC}.CLASS_TOO_SHORT`],
    ["over 4096 rows", "BAD_CLASS_LONG", `SELECT F1, F2, LABEL FROM ${SC}.CLASS_TOO_LONG`],
    [
      "null feature",
      "BAD_CLASS_NULL_FEATURE",
      `SELECT F1, F2, LABEL FROM ${SC}.CLASS_NULL_FEATURE`,
    ],
    [
      "null label",
      "BAD_CLASS_NULL_LABEL",
      `SELECT F1, F2, LABEL FROM ${SC}.CLASS_NULL_LABEL`,
    ],
    ["NaN feature", "BAD_CLASS_NAN", `SELECT F1, F2, LABEL FROM ${SC}.CLASS_NAN`],
    ["Infinite feature", "BAD_CLASS_INF", `SELECT F1, F2, LABEL FROM ${SC}.CLASS_INF`],
    [
      "17 features",
      "BAD_CLASS_17",
      `SELECT ${wide17Select}, LABEL FROM ${SC}.CLASS_TOO_WIDE`,
    ],
  ];
  for (const [label, name, select] of invalidCreates) {
    await reject(
      main,
      `CREATE ML MODEL ${SC}.${name} TYPE = CLASSIFICATION AS ${select}`,
      INVALID_INPUT,
      `invalid classification create: ${label}`,
    );
  }

  await reject(
    main,
    `CREATE ML MODEL ${SC}.BAD_CLASS_SEASON TYPE = CLASSIFICATION SEASON_LENGTH = 7 AS SELECT F1, F2, LABEL FROM ${SC}.CLASS_SMALL`,
    /^(FEATURE_NOT_SUPPORTED|INVALID_PARAMETER_VALUE|SYNTAX_ERROR)$/,
    "classification rejects SEASON_LENGTH",
  );
  await reject(
    main,
    `CREATE ML MODEL ${SC}.BAD_CLASS_BAD_TYPE TYPE = BOGUS AS SELECT F1, F2, LABEL FROM ${SC}.CLASS_SMALL`,
    INVALID_INPUT,
    "classification unknown model type",
  );
  await reject(
    main,
    `CREATE OR REPLACE ML MODEL ${SC}.BAD_CLASS_REPLACE TYPE = CLASSIFICATION AS SELECT F1, F2, LABEL FROM ${SC}.CLASS_SMALL`,
    INVALID_INPUT,
    "classification CREATE OR REPLACE",
  );
  await reject(
    main,
    `CREATE ML MODEL ${SC}.BAD_CLASS_MULTI TYPE = CLASSIFICATION AS SELECT F1, F2, LABEL FROM ${SC}.CLASS_SMALL; SELECT 1`,
    /^(SYNTAX_ERROR|FEATURE_NOT_SUPPORTED|INVALID_PARAMETER_VALUE)$/,
    "classification multi-statement create",
  );
  await reject(
    main,
    `CREATE ML MODEL ${SC}.BAD_CLASS_MISSING_TABLE TYPE = CLASSIFICATION AS SELECT F1, F2, LABEL FROM ${SC}.NO_SUCH_CLASS_TABLE`,
    NOT_FOUND,
    "classification missing input table",
  );

  const failedNames = [
    ...invalidCreates.map(([, name]) => name),
    "BAD_CLASS_SEASON",
    "BAD_CLASS_BAD_TYPE",
    "BAD_CLASS_REPLACE",
    "BAD_CLASS_MULTI",
    "BAD_CLASS_MISSING_TABLE",
    "CLASS_NO_CREATE",
    "CLASS_NO_SELECT",
  ];
  const afterInvalid = await main(`SHOW ML MODELS IN SCHEMA ${SC}`);
  for (const name of failedNames) {
    assert(!modelShown(afterInvalid, name), `failed classification create published ${name}`);
  }

  const mainCreateStarted = performance.now();
  await main(
    `CREATE ML MODEL ${SC}.CLASS_C TYPE = CLASSIFICATION AS SELECT s.F1, s.F2, s.F3, s.FLAT, s.LABEL FROM ${SC}.CLASS_SAMPLES AS s`,
  );
  const mainCreateMs = performance.now() - mainCreateStarted;
  await main(
    `CREATE ML MODEL ${SC}.CLASS_ORDER TYPE = CLASSIFICATION AS SELECT FLAT, F3, F2, F1, LABEL FROM ${SC}.CLASS_SAMPLES`,
  );
  await reject(
    main,
    `CREATE ML MODEL ${SC}.CLASS_C TYPE = CLASSIFICATION AS SELECT F1, F2, F3, FLAT, LABEL FROM ${SC}.CLASS_SAMPLES`,
    /^OBJECT_ALREADY_EXISTS$/,
    "duplicate classification model name",
  );

  const shown = await main(`SHOW ML MODELS IN SCHEMA ${SC}`);
  const shownRow = showModelRow(shown, "CLASS_C");
  assert.ok(shownRow, "SHOW missing classification model");
  const kindIndex = showColumnIndex(shown, "kind");
  const seasonIndex = showColumnIndex(shown, "season_length");
  assert.ok(kindIndex >= 0 && seasonIndex >= 0, "SHOW missing kind/season_length columns");
  assert.equal(String(shownRow[kindIndex]).toUpperCase(), "CLASSIFICATION", "SHOW classification kind");
  assert.equal(Number(shownRow[seasonIndex]), 7, "classification SHOW season_length compat is 7");
  assert(
    modelShown(await main("SHOW ML MODELS"), "CLASS_C"),
    "SHOW ML MODELS missing classification model",
  );
  const described = await main(`DESCRIBE ML MODEL ${SC}.CLASS_C`);
  const descProps = describeProperties(described);
  const describedName = (descProps.get("NAME") ?? "").toUpperCase();
  assert.ok(
    describedName === "CLASS_C" || describedName.endsWith(".CLASS_C"),
    `DESCRIBE classification name: ${describedName}`,
  );
  assert.equal(
    (descProps.get("KIND") ?? "").toUpperCase(),
    "CLASSIFICATION",
    "DESCRIBE classification kind",
  );
  assert.equal(descProps.get("SEASON_LENGTH"), "7", "classification DESCRIBE season_length compat is 7");
  for (const key of descProps.keys()) {
    assert.ok(
      !/ARTIFACT|COEFFICIENT|STANDARD|DEFINITION|IMPORTANCE/.test(key),
      `DESCRIBE exposed internal classification field: ${key}`,
    );
  }

  const baselineSamples = new Map();
  const evalRoundTripsMs = [];
  const confusion = { tn: 0, fp: 0, fn: 0, tp: 0 };
  const misclassified = [];
  let correct = 0;
  let predictedClass0 = 0;
  let predictedClass1 = 0;
  let minProbSum = Number.POSITIVE_INFINITY;
  let maxProbSum = Number.NEGATIVE_INFINITY;
  let firstImportances = null;
  for (let i = 0; i < data.evalRows.length; i++) {
    const row = data.evalRows[i];
    const roundTripStarted = performance.now();
    const response = await main(classifySql(mainModel, JSON.stringify(row.features)));
    evalRoundTripsMs.push(performance.now() - roundTripStarted);
    const result = parseClassificationResult(
      response,
      4,
      `classification eval[${i}]`,
    );
    if (result.predicted === 0 && row.label === 0) confusion.tn++;
    else if (result.predicted === 1 && row.label === 0) confusion.fp++;
    else if (result.predicted === 0 && row.label === 1) confusion.fn++;
    else confusion.tp++;
    if (result.predicted !== row.label && misclassified.length < 3) {
      misclassified.push({
        index: i,
        expected: row.label,
        predicted: result.predicted,
        probability1: result.probability1,
      });
    }
    if (result.predicted === row.label) correct++;
    if (result.predicted === 0) predictedClass0++;
    else predictedClass1++;
    const sum = result.probability0 + result.probability1;
    minProbSum = Math.min(minProbSum, sum);
    maxProbSum = Math.max(maxProbSum, sum);
    if (firstImportances === null) {
      firstImportances = result.importances;
      assert.ok(
        Math.abs(firstImportances[3]) <= 1e-9,
        `constant feature importance must be 0: ${firstImportances[3]}`,
      );
      for (let j = 0; j < 3; j++) {
        assert.ok(
          firstImportances[j] > 0,
          `informative feature[${j}] importance must be positive: ${firstImportances[j]}`,
        );
      }
    } else {
      for (let j = 0; j < 4; j++) {
        assertClose(
          result.importances[j],
          firstImportances[j],
          1e-9,
          `classification importance stability column ${j}`,
        );
      }
    }
    if ([0, 50, 100, 150].includes(i)) baselineSamples.set(i, result);
  }
  const evalCount = data.evalRows.length;
  assert.equal(evalCount, 200, "classification eval row count");
  const class0Count = data.evalRows.filter((row) => row.label === 0).length;
  const class1Count = data.evalRows.filter((row) => row.label === 1).length;
  assert.equal(class0Count, 100, "eval class 0 count");
  assert.equal(class1Count, 100, "eval class 1 count");
  const accuracy = correct / evalCount;
  const majority = Math.max(class0Count, class1Count) / evalCount;
  assert.ok(accuracy >= 0.85, `classification accuracy must be >= 0.85, got ${accuracy}`);
  assert.ok(
    accuracy > majority,
    `classification accuracy must exceed majority baseline ${majority}, got ${accuracy}`,
  );
  assert.ok(predictedClass0 > 0 && predictedClass1 > 0, "classification must predict both classes");
  assert.equal(evalRoundTripsMs.length, evalCount, "classification eval round-trip count");
  assert.equal(
    confusion.tn + confusion.fp + confusion.fn + confusion.tp,
    evalCount,
    "classification confusion matrix total",
  );
  assert.equal(
    confusion.tn + confusion.tp,
    correct,
    "classification confusion matrix correct count",
  );
  const evalP50Ms = percentile(evalRoundTripsMs, 0.5);
  const evalP95Ms = percentile(evalRoundTripsMs, 0.95);
  console.log(
    target,
    `classification train_rows=${mainTrainRows.length} eval_rows=${evalCount} correct=${correct}`,
    `accuracy=${accuracy.toFixed(4)} majority=${majority.toFixed(4)}`,
    `prob_sum=[${minProbSum.toFixed(9)},${maxProbSum.toFixed(9)}]`,
    `importances=${JSON.stringify(firstImportances.map((value) => Number(value.toFixed(6))))}`,
  );
  console.log(
    target,
    `classification create_ms=${mainCreateMs.toFixed(3)}`,
    `eval_roundtrip_ms n=${evalCount} p50=${evalP50Ms.toFixed(3)} p95=${evalP95Ms.toFixed(3)}`,
  );
  console.log(
    target,
    `classification confusion TN=${confusion.tn} FP=${confusion.fp} FN=${confusion.fn} TP=${confusion.tp}`,
  );
  if (misclassified.length > 0) {
    console.log(
      target,
      "classification misclassified",
      misclassified
        .map(
          (item) =>
            `row=${item.index} expected=${item.expected} predicted=${item.predicted} P1=${item.probability1.toFixed(6)}`,
        )
        .join("; "),
    );
  }

  for (const [index, row] of [0, 1, 100, 101].entries()) {
    const sample = data.evalRows[row];
    const base = parseClassificationResult(
      await main(classifySql(mainModel, JSON.stringify(sample.features))),
      4,
      `column order base[${index}]`,
    );
    const orderFeatures = [
      sample.features[3],
      sample.features[2],
      sample.features[1],
      sample.features[0],
    ];
    const ordered = parseClassificationResult(
      await main(classifySql(orderModel, JSON.stringify(orderFeatures))),
      4,
      `column order model[${index}]`,
    );
    assert.equal(ordered.predicted, base.predicted, `column order predicted[${index}]`);
    assertClose(ordered.probability0, base.probability0, 1e-4, `column order p0[${index}]`);
    assertClose(ordered.probability1, base.probability1, 1e-4, `column order p1[${index}]`);
    const expectedImportances = [
      base.importances[3],
      base.importances[2],
      base.importances[1],
      base.importances[0],
    ];
    for (let j = 0; j < 4; j++) {
      assertClose(
        ordered.importances[j],
        expectedImportances[j],
        1e-4,
        `column order importance[${index}][${j}]`,
      );
    }
    assert.ok(
      Math.abs(ordered.importances[0]) <= 1e-9,
      `column order constant feature importance must be 0: ${ordered.importances[0]}`,
    );
  }
  console.log(target, "classification column order preserved for features and importances");

  await main(
    `CREATE ML MODEL ${SC}.CLASS_FORECAST TYPE = FORECAST AS SELECT ts, y FROM ${SC}.SALES`,
  );
  await main(`ALTER ML MODEL ${SC}.CLASS_C RETRAIN`);
  await reject(
    main,
    classifySql(forecastModel, "[1,2,3,4]"),
    KIND_MISMATCH,
    "classification function on forecast model",
  );
  await reject(
    main,
    `SELECT * FROM TABLE(FORECAST(${mainModel}, 1))`,
    KIND_MISMATCH,
    "forecast function on classification model",
  );
  await reject(
    main,
    `SELECT * FROM TABLE(ANOMALY_DETECTION(${mainModel}, 1, 1.0))`,
    KIND_MISMATCH,
    "anomaly function on classification model",
  );

  await admin(
    `CREATE ML MODEL ${SC}.CLASS_TWO TYPE = CLASSIFICATION AS SELECT F1, F2, LABEL FROM ${SC}.CLASS_SMALL`,
  );
  parseClassificationResult(
    await admin(classifySql(twoModel, "[1.25,-0.5]")),
    2,
    "two-feature decimal-label model",
  );
  await admin(
    `CREATE ML MODEL ${SC}.CLASS_ONE TYPE = CLASSIFICATION AS SELECT F1, LABEL FROM ${SC}.CLASS_SMALL`,
  );
  parseClassificationResult(
    await admin(classifySql(oneModel, "[0.5]")),
    1,
    "one-feature model",
  );
  await admin(
    `CREATE ML MODEL ${SC}.CLASS_WIDE_C TYPE = CLASSIFICATION AS SELECT ${wide16Select}, LABEL FROM ${SC}.CLASS_WIDE`,
  );
  parseClassificationResult(
    await admin(classifySql(wideModel, JSON.stringify(wideRows[0].slice(0, 16)))),
    16,
    "sixteen-feature model",
  );
  await admin(
    `CREATE ML MODEL ${SC}.CLASS_CONST_C TYPE = CLASSIFICATION AS SELECT F1, F2, LABEL FROM ${SC}.CLASS_CONST`,
  );
  const constResult = parseClassificationResult(
    await admin(classifySql(constModel, "[1.5,-2.25]")),
    2,
    "all-constant model",
    { allowZero: true },
  );
  for (const value of constResult.importances) {
    assert.ok(Math.abs(value) <= 1e-9, `all-constant importance must be 0: ${value}`);
  }
  console.log(
    target,
    "classification feature dimension boundaries (1, 2, 16) and zero-importance fallback passed",
  );

  await main(`ALTER ML MODEL ${SC}.CLASS_C RETRAIN`);
  const badFeatureArgs = [
    ["missing arg", `SELECT * FROM TABLE(CLASSIFICATION(${mainModel}))`],
    ["too many args", `SELECT * FROM TABLE(CLASSIFICATION(${mainModel}, '[1,2,3,4]', 1))`],
    ["non-string number", `SELECT * FROM TABLE(CLASSIFICATION(${mainModel}, 1))`],
    ["null literal", `SELECT * FROM TABLE(CLASSIFICATION(${mainModel}, NULL))`],
    ["boolean literal", `SELECT * FROM TABLE(CLASSIFICATION(${mainModel}, TRUE))`],
    ["identifier argument", `SELECT * FROM TABLE(CLASSIFICATION(${mainModel}, FEATURES))`],
    [
      "expression argument",
      `SELECT * FROM TABLE(CLASSIFICATION(${mainModel}, CAST('[1,2,3,4]' AS VARCHAR)))`,
    ],
    ["empty string", classifySql(mainModel, "")],
    ["invalid JSON", classifySql(mainModel, "not-json")],
    ["JSON object", classifySql(mainModel, '{"features":[1,2,3,4]}')],
    ["JSON scalar", classifySql(mainModel, "1")],
    ["empty array", classifySql(mainModel, "[]")],
    ["short array", classifySql(mainModel, "[1,2,3]")],
    ["long array", classifySql(mainModel, "[1,2,3,4,5]")],
    [
      "17 array",
      classifySql(mainModel, "[1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1]"),
    ],
    ["nested array", classifySql(mainModel, "[[1,2],3,4]")],
    ["string element", classifySql(mainModel, '[1,2,"3",4]')],
    ["null element", classifySql(mainModel, "[1,2,null,4]")],
    ["boolean element", classifySql(mainModel, "[1,2,true,4]")],
    ["malformed array", classifySql(mainModel, "[1,2,3,]")],
    ["trailing text", classifySql(mainModel, "[1,2,3,4] extra")],
    ["non-finite exponent", classifySql(mainModel, "[1,2,3,1e999]")],
    ["NaN token", classifySql(mainModel, "[NaN,2,3,4]")],
    ["Infinity token", classifySql(mainModel, "[Infinity,2,3,4]")],
  ];
  for (const [label, sql] of badFeatureArgs) {
    await reject(main, sql, INVALID_FUNCTION_ARG, `classification inference ${label}`);
  }
  parseClassificationResult(
    await main(classifySql(mainModel, "[ 1.25, -0.5, 0.25, 3.25 ]")),
    4,
    "spaced feature JSON",
  );

  const badInferenceForms = [
    [
      "projected columns",
      `SELECT PREDICTED_CLASS FROM TABLE(CLASSIFICATION(${mainModel}, '[1,2,3,4]'))`,
    ],
    ["filter", `${classifySql(mainModel, "[1,2,3,4]")} WHERE 1 = 1`],
    ["alias", `SELECT * FROM TABLE(CLASSIFICATION(${mainModel}, '[1,2,3,4]')) AS t`],
    ["multi-statement", `${classifySql(mainModel, "[1,2,3,4]")}; SELECT 1`],
    [
      "string model name",
      `SELECT * FROM TABLE(CLASSIFICATION('${mainModel}', '[1,2,3,4]'))`,
    ],
  ];
  for (const [label, sql] of badInferenceForms) {
    await reject(main, sql, INVALID_INFERENCE, `classification inference shape: ${label}`);
  }
  console.log(target, "classification invalid columns, types, and inference arguments rejected");

  await main(`ALTER ML MODEL ${SC}.CLASS_C RETRAIN`);
  await reject(
    main2,
    classifySql(mainModel, JSON.stringify(data.evalRows[0].features)),
    NOT_FOUND,
    "classification inference by another user with the same roles",
  );
  console.log(target, "classification other user with same roles rejected");

  await main(`ALTER ML MODEL ${SC}.CLASS_C RETRAIN`);
  await runAll(main, `USE ROLE ${R_SECOND}`, `USE SECONDARY ROLES ${R_MAIN}`);
  await reject(
    main,
    classifySql(mainModel, JSON.stringify(data.evalRows[0].features)),
    NOT_FOUND,
    "classification inference with primary and secondary roles swapped",
  );
  await runAll(main, `USE ROLE ${R_MAIN}`, `USE SECONDARY ROLES ${R_SECOND}`);
  parseClassificationResult(
    await main(classifySql(mainModel, JSON.stringify(data.evalRows[0].features))),
    4,
    "classification after restoring primary and secondary roles",
  );
  await main(`ALTER ML MODEL ${SC}.CLASS_C RETRAIN`);
  await main("USE SECONDARY ROLES NONE");
  await reject(
    main,
    classifySql(mainModel, JSON.stringify(data.evalRows[0].features)),
    NOT_FOUND,
    "classification inference with reduced active roles",
  );
  await main(`USE SECONDARY ROLES ${R_SECOND}`);
  parseClassificationResult(
    await main(classifySql(mainModel, JSON.stringify(data.evalRows[0].features))),
    4,
    "classification after restoring secondary role set",
  );
  console.log(
    target,
    "classification primary/secondary role swap and narrower active roles rejected",
  );

  await main(`GRANT USAGE ON ML MODEL ${SC}.CLASS_C TO ROLE ${R_NARROW}`);
  await main(`ALTER ML MODEL ${SC}.CLASS_C RETRAIN`);
  const narrowShow = await narrow(`SHOW ML MODELS IN SCHEMA ${SC}`);
  assert(modelShown(narrowShow, "CLASS_C"), "USAGE holder cannot see classification model in SHOW");
  assert(!modelShown(narrowShow, "CLASS_ORDER"), "SHOW exposed classification model without USAGE");
  assert.ok(
    (await narrow(`DESCRIBE ML MODEL ${SC}.CLASS_C`)).rows.length > 0,
    "classification USAGE holder DESCRIBE failed",
  );
  await reject(
    narrow,
    `DESCRIBE ML MODEL ${SC}.CLASS_ORDER`,
    NOT_FOUND,
    "classification DESCRIBE without USAGE",
  );
  await reject(
    narrow,
    classifySql(mainModel, JSON.stringify(data.evalRows[0].features)),
    NOT_FOUND,
    "classification inference from narrower role",
  );
  await reject(
    narrow,
    `ALTER ML MODEL ${SC}.CLASS_C RETRAIN`,
    NOT_PRIVILEGED,
    "classification non-owner retrain",
  );
  await reject(
    narrow,
    `DROP ML MODEL ${SC}.CLASS_C`,
    NOT_PRIVILEGED,
    "classification non-owner drop",
  );
  const hiddenShow = await nocreate(`SHOW ML MODELS IN SCHEMA ${SC}`);
  assert(
    !modelShown(hiddenShow, "CLASS_C"),
    "classification SHOW exposed model to role without USAGE",
  );
  await reject(
    nocreate,
    `DESCRIBE ML MODEL ${SC}.CLASS_C`,
    NOT_FOUND,
    "classification DESCRIBE without model USAGE",
  );
  await reject(
    nocreate,
    classifySql(mainModel, JSON.stringify(data.evalRows[0].features)),
    NOT_FOUND,
    "classification inference without model USAGE",
  );
  await reject(
    admin,
    `ALTER ML MODEL ${SC}.CLASS_C RETRAIN`,
    NOT_PRIVILEGED,
    "classification admin non-owner retrain",
  );
  await reject(
    admin,
    `DROP ML MODEL ${SC}.CLASS_C`,
    NOT_PRIVILEGED,
    "classification admin non-owner drop",
  );
  await main(`REVOKE USAGE ON ML MODEL ${SC}.CLASS_C FROM ROLE ${R_NARROW}`);
  const revokedShow = await narrow(`SHOW ML MODELS IN SCHEMA ${SC}`);
  assert(!modelShown(revokedShow, "CLASS_C"), "classification model still shown after USAGE revocation");
  await reject(
    narrow,
    `DESCRIBE ML MODEL ${SC}.CLASS_C`,
    NOT_FOUND,
    "classification DESCRIBE after USAGE revocation",
  );
  await reject(
    narrow,
    classifySql(mainModel, JSON.stringify(data.evalRows[0].features)),
    NOT_FOUND,
    "classification inference after USAGE revocation",
  );
  console.log(
    target,
    "classification metadata visibility, non-owner management, and USAGE revocation passed",
  );

  await main(`ALTER ML MODEL ${SC}.CLASS_C RETRAIN`);
  await runAll(
    admin,
    `REVOKE SELECT ON TABLE ${SC}.CLASS_SAMPLES FROM ROLE ${R_MAIN}`,
    `REVOKE SELECT ON TABLE ${SC}.CLASS_SAMPLES FROM ROLE ${R_SECOND}`,
  );
  await reject(
    main,
    classifySql(mainModel, JSON.stringify(data.evalRows[0].features)),
    NOT_FOUND,
    "classification inference after input SELECT revoked",
  );
  await reject(
    main,
    `ALTER ML MODEL ${SC}.CLASS_C RETRAIN`,
    NOT_PRIVILEGED,
    "classification retrain after input SELECT revoked",
  );
  await runAll(
    admin,
    `GRANT SELECT ON TABLE ${SC}.CLASS_SAMPLES TO ROLE ${R_MAIN}`,
    `GRANT SELECT ON TABLE ${SC}.CLASS_SAMPLES TO ROLE ${R_SECOND}`,
  );
  await main(`ALTER ML MODEL ${SC}.CLASS_C RETRAIN`);
  parseClassificationResult(
    await main(classifySql(mainModel, JSON.stringify(data.evalRows[0].features))),
    4,
    "classification after SELECT regrant",
  );
  console.log(
    target,
    "classification input SELECT revocation rejected inference and retrain; regrant recovered",
  );

  const maskPoints = [0, 1, 2, 3, 4, 100, 101, 102, 103, 104].map((i) => data.evalRows[i]);
  await admin(
    `CREATE ML MODEL ${SC}.CLASS_MASK_BASE TYPE = CLASSIFICATION AS SELECT F1, F2, F3, FLAT, LABEL FROM ${SC}.CLASS_MASKED`,
  );
  const maskBaseResults = [];
  for (const [i, row] of maskPoints.entries()) {
    maskBaseResults.push(
      parseClassificationResult(
        await admin(classifySql(maskBaseModel, JSON.stringify(row.features))),
        4,
        `mask base[${i}]`,
      ),
    );
  }
  await map(
    `CREATE ML MODEL ${SC}.CLASS_MASKED_C TYPE = CLASSIFICATION AS SELECT F1, F2, F3, FLAT, LABEL FROM ${SC}.CLASS_MASKED`,
  );
  assert.ok(
    maskBaseResults.some((result) => result.predicted === 1) &&
      maskBaseResults.some((result) => result.predicted === 0),
    "mask base model should predict both classes on selected points",
  );
  async function assertMaskedModel(offset, label) {
    let rawDiffers = false;
    for (let i = 0; i < maskPoints.length; i++) {
      const row = maskPoints[i];
      const shifted = [
        row.features[0] + offset,
        row.features[1],
        row.features[2],
        row.features[3],
      ];
      const masked = parseClassificationResult(
        await map(classifySql(maskedModel, JSON.stringify(shifted))),
        4,
        `${label} shifted[${i}]`,
      );
      const baseline = maskBaseResults[i];
      assert.equal(masked.predicted, baseline.predicted, `${label}[${i}] predicted class`);
      assertClose(masked.probability0, baseline.probability0, 1e-4, `${label}[${i}] p0`);
      assertClose(masked.probability1, baseline.probability1, 1e-4, `${label}[${i}] p1`);
      for (let j = 0; j < 4; j++) {
        assertClose(
          masked.importances[j],
          baseline.importances[j],
          1e-4,
          `${label}[${i}] importance[${j}]`,
        );
      }
      if (baseline.predicted === 1) {
        const raw = parseClassificationResult(
          await map(classifySql(maskedModel, JSON.stringify(row.features))),
          4,
          `${label} raw[${i}]`,
        );
        if (raw.predicted !== baseline.predicted) rawDiffers = true;
      }
    }
    assert.ok(rawDiffers, `${label}: masked model must not match unmasked model on raw features`);
  }
  await assertMaskedModel(1000, "mask +1000");
  await admin(
    `ALTER MASKING POLICY ${SC}.CLASS_MASK_F1 SET BODY -> CASE WHEN CURRENT_ROLE()='ACCOUNTADMIN' THEN v ELSE v + 2000.0 END`,
  );
  await reject(
    map,
    classifySql(maskedModel, JSON.stringify(maskPoints[0].features)),
    NOT_FOUND,
    "classification inference after masking policy change",
  );
  await map(`ALTER ML MODEL ${SC}.CLASS_MASKED_C RETRAIN`);
  await assertMaskedModel(2000, "mask +2000");
  console.log(
    target,
    "classification masking applied during training and policy change invalidated model with retrain recovery",
  );

  await admin(`DELETE FROM ${SC}.RAP_MAP WHERE role_name = '${R_MAP}'`);
  await admin(`INSERT INTO ${SC}.RAP_MAP VALUES ('${R_MAP}', 'east')`);
  await map(
    `CREATE ML MODEL ${SC}.CLASS_RAP_C TYPE = CLASSIFICATION AS SELECT F1, F2, F3, FLAT, LABEL FROM ${SC}.CLASS_RAP`,
  );
  const rapPoints = [0, 1, 2, 100, 101, 102].map((i) => data.evalRows[i]);
  const rapBaseline = [];
  for (const [i, row] of rapPoints.entries()) {
    rapBaseline.push(
      parseClassificationResult(
        await map(classifySql(rapModel, JSON.stringify(row.features))),
        4,
        `RAP east-only[${i}]`,
      ),
    );
  }
  await admin(`INSERT INTO ${SC}.RAP_MAP VALUES ('${R_MAP}', 'west')`);
  await reject(
    map,
    classifySql(rapModel, JSON.stringify(rapPoints[0].features)),
    NOT_FOUND,
    "classification inference after RAP mapping change",
  );
  await map(`ALTER ML MODEL ${SC}.CLASS_RAP_C RETRAIN`);
  let probabilityChanged = false;
  for (let i = 0; i < rapPoints.length; i++) {
    const after = parseClassificationResult(
      await map(classifySql(rapModel, JSON.stringify(rapPoints[i].features))),
      4,
      `RAP both-regions[${i}]`,
    );
    if (Math.abs(after.probability1 - rapBaseline[i].probability1) > 0.05) {
      probabilityChanged = true;
    }
  }
  assert.ok(
    probabilityChanged,
    "RAP retrain must see newly mapped rows and change predictions",
  );
  console.log(
    target,
    "classification RAP mapping change invalidated inference and retrain saw added rows",
  );
  await admin(`DELETE FROM ${SC}.RAP_MAP WHERE role_name = '${R_MAP}'`);
  await reject(
    map,
    classifySql(rapModel, JSON.stringify(rapPoints[0].features)),
    NOT_FOUND,
    "classification inference after RAP mapping removal",
  );
  await reject(
    map,
    `ALTER ML MODEL ${SC}.CLASS_RAP_C RETRAIN`,
    INVALID_INPUT,
    "classification retrain with no visible rows",
  );
  assert(
    modelShown(await map(`SHOW ML MODELS IN SCHEMA ${SC}`), "CLASS_RAP_C"),
    "failed RAP retrain removed classification model",
  );
  assert.ok(
    (await map(`DESCRIBE ML MODEL ${SC}.CLASS_RAP_C`)).rows.length > 0,
    "failed RAP retrain removed classification model metadata",
  );
  await admin(`INSERT INTO ${SC}.RAP_MAP VALUES ('${R_MAP}', 'east')`);
  await map(`ALTER ML MODEL ${SC}.CLASS_RAP_C RETRAIN`);
  for (let i = 0; i < rapPoints.length; i++) {
    const restored = parseClassificationResult(
      await map(classifySql(rapModel, JSON.stringify(rapPoints[i].features))),
      4,
      `RAP restored[${i}]`,
    );
    assert.equal(restored.predicted, rapBaseline[i].predicted, `RAP restored predicted[${i}]`);
    assertClose(restored.probability0, rapBaseline[i].probability0, 1e-4, `RAP restored p0[${i}]`);
    assertClose(restored.probability1, rapBaseline[i].probability1, 1e-4, `RAP restored p1[${i}]`);
  }
  console.log(
    target,
    "classification failed RAP retrain preserved model and mapping restore recovered",
  );

  await admin(`INSERT INTO ${SC}.CLASS_SAMPLES VALUES (1.0, 2.0, 3.0, 3.25, NULL)`);
  await reject(
    main,
    classifySql(mainModel, JSON.stringify(data.evalRows[0].features)),
    NOT_FOUND,
    "classification inference after input table change",
  );
  await reject(
    main,
    `ALTER ML MODEL ${SC}.CLASS_C RETRAIN`,
    INVALID_INPUT,
    "classification retrain with NULL label",
  );
  assert(
    modelShown(await main(`SHOW ML MODELS IN SCHEMA ${SC}`), "CLASS_C"),
    "failed classification retrain removed model",
  );
  const describedAfterFailure = describeProperties(
    await main(`DESCRIBE ML MODEL ${SC}.CLASS_C`),
  );
  assert.equal(
    (describedAfterFailure.get("KIND") ?? "").toUpperCase(),
    "CLASSIFICATION",
    "failed retrain corrupted classification metadata",
  );
  await admin(`DELETE FROM ${SC}.CLASS_SAMPLES WHERE LABEL IS NULL`);
  await main(`ALTER ML MODEL ${SC}.CLASS_C RETRAIN`);
  for (const [idx, baseline] of baselineSamples.entries()) {
    const restored = parseClassificationResult(
      await main(classifySql(mainModel, JSON.stringify(data.evalRows[idx].features))),
      4,
      `main restored[${idx}]`,
    );
    assert.equal(restored.predicted, baseline.predicted, `main restored predicted[${idx}]`);
    assertClose(restored.probability0, baseline.probability0, 1e-3, `main restored p0[${idx}]`);
    assertClose(restored.probability1, baseline.probability1, 1e-3, `main restored p1[${idx}]`);
    for (let j = 0; j < 4; j++) {
      assertClose(
        restored.importances[j],
        baseline.importances[j],
        1e-3,
        `main restored importance[${idx}][${j}]`,
      );
    }
  }
  console.log(
    target,
    "classification failed retrain preserved model and restored input recovered",
  );

  await admin(`INSERT INTO ${SC}.CLASS_SAMPLES VALUES (3.5, -3.5, 1.5, 3.25, 1)`);
  await reject(
    main,
    classifySql(mainModel, JSON.stringify(data.evalRows[0].features)),
    NOT_FOUND,
    "classification inference after valid input row change",
  );
  await main(`ALTER ML MODEL ${SC}.CLASS_C RETRAIN`);
  parseClassificationResult(
    await main(classifySql(mainModel, JSON.stringify([3.5, -3.5, 1.5, 3.25]))),
    4,
    "classification retrain after valid input row change",
  );
  console.log(
    target,
    "classification input row change invalidated inference and retrain recovered",
  );

  await main(`DROP ML MODEL ${SC}.CLASS_C`);
  await reject(
    main,
    classifySql(mainModel, JSON.stringify(data.evalRows[0].features)),
    NOT_FOUND,
    "dropped classification model inference",
  );
  const afterDrop = await main(`SHOW ML MODELS IN SCHEMA ${SC}`);
  assert(!modelShown(afterDrop, "CLASS_C"), "CLASS_C still listed after DROP");
  await reject(
    main,
    `DESCRIBE ML MODEL ${SC}.CLASS_C`,
    NOT_FOUND,
    "dropped classification model describe",
  );
  console.log(target, "classification owner DROP removes model and inference fails");

  const regressionRows = [
    ...Array.from({ length: 8 }, () => [
      { raw: "CAST('-1e-200' AS DOUBLE)" },
      5.0,
      0,
    ]),
    ...Array.from({ length: 8 }, () => [
      { raw: "CAST('1e-200' AS DOUBLE)" },
      5.0,
      1,
    ]),
  ];
  await runAll(
    admin,
    `CREATE TABLE ${SC}.CASE_SAMPLES ("a" DOUBLE, "A" DOUBLE, LABEL NUMBER(38,0))`,
    `INSERT INTO ${SC}.CASE_SAMPLES VALUES ${valuesSql(regressionRows)}`,
    `GRANT SELECT ON TABLE ${SC}.CASE_SAMPLES TO ROLE ${R_MAIN}`,
  );
  await main(
    `CREATE ML MODEL ${SC}.CASE_C TYPE = CLASSIFICATION AS SELECT "a", "A", LABEL FROM ${SC}.CASE_SAMPLES`,
  );
  const negative = parseClassificationResult(
    await main(classifySql(`${SC}.CASE_C`, JSON.stringify([-1e-200, 5.0]))),
    2,
    "quoted case-sensitive tiny feature class 0",
  );
  const positive = parseClassificationResult(
    await main(classifySql(`${SC}.CASE_C`, JSON.stringify([1e-200, 5.0]))),
    2,
    "quoted case-sensitive tiny feature class 1",
  );
  assert.equal(negative.predicted, 0, "tiny negative feature predicted class");
  assert.equal(positive.predicted, 1, "tiny positive feature predicted class");
  assert.ok(
    negative.probability1 < 0.5 && Math.abs(negative.probability1 - 0.5) > 1e-6,
    `tiny negative feature probability collapsed: ${negative.probability1}`,
  );
  assert.ok(
    positive.probability1 > 0.5 && Math.abs(positive.probability1 - 0.5) > 1e-6,
    `tiny positive feature probability collapsed: ${positive.probability1}`,
  );
  assert.ok(
    positive.probability1 - negative.probability1 > 0.1,
    "tiny feature probabilities must separate the two classes",
  );
  for (const [label, result] of [["class 0", negative], ["class 1", positive]]) {
    assertClose(result.importances[0], 1, 1e-9, `${label} importance for quoted a`);
    assertClose(result.importances[1], 0, 1e-9, `${label} importance for quoted A`);
  }
  console.log(
    target,
    "classification quoted case-sensitive columns and tiny feature scale regression passed",
  );
  console.log("OK", target, "ML classification contract passed");
}
