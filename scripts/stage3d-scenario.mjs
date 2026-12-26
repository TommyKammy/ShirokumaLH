#!/usr/bin/env node
// Stage 3D-03 distribution local scenario hook for scripts/stage3c-live.sh.
//
// Development/test hook for scripts/stage3c-live.sh. The harness supplies the
// fixed local development Lakekeeper/SeaweedFS stack; those development
// credentials are not part of distribution artifacts. This hook creates one
// isolated synthetic database and drops it only after CREATE DATABASE success
// was confirmed. It loads the same version-pinned sample and expected values
// from samples/stage3d/v1, configures permissions, checks Time Travel, CLONE,
// Stream diff, reprocessing, recovery reconciliation and the live clients/bi
// SQLAlchemy + Superset flow.
//
// Secrets are accepted only through the hook environment and passed to the BI
// child process only through a minimal child environment. They are never
// printed, passed on a command line, or written to files.
import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import {
  accessSync, chmodSync, constants, existsSync, mkdirSync, mkdtempSync,
  readFileSync, realpathSync, rmSync, statSync,
} from "node:fs";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath, pathToFileURL } from "node:url";

const MODULE_PATH = fileURLToPath(import.meta.url);
const ROOT = resolve(dirname(MODULE_PATH), "..");
const EDGE_DIR = join(ROOT, "apps", "edge");
const requireFromEdge = createRequire(join(EDGE_DIR, "package.json"));
const arrow = await import(pathToFileURL(requireFromEdge.resolve("apache-arrow")).href);
const { tableFromIPC } = arrow;

export const SAMPLE_ROOT = join(ROOT, "samples", "stage3d");
export const SAMPLE_V1_DIR = join(SAMPLE_ROOT, "v1");
export const SAMPLE_VERSION = "stage3d-sample/v1";
export const EXPECTED_SCHEMA = "stage3d-expected/v1";
export const SAMPLE_DB_PREFIX = "S3D_DB_";
export const ARROW_STREAM = "application/vnd.apache.arrow.stream";
export const SECRET_ENV = Object.freeze([
  "LH_PAT", "LH_PAT2", "LH_ADMIN_TOKEN", "LH_USER_A_TOKEN",
]);
export const REQUIRED_HOOK_ENV = Object.freeze([
  "LH_URL", "LH_TARGET", "LH_PAT", "LH_PAT2", "LH_ADMIN_TOKEN", "LH_TABLE",
  "LH_ROLE_A", "LH_ROLE_B", "LH_USER_A_TOKEN",
]);

const SQL_IDENT_RE = /^[A-Z][A-Z0-9_]{0,119}$/;
const QUALIFIED_RE = /^[A-Z][A-Z0-9_]{0,119}\.[A-Z][A-Z0-9_]{0,119}\.[A-Z][A-Z0-9_]{0,119}$/;
const UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const LOOPBACK_HOSTS = new Set(["localhost", "127.0.0.1", "[::1]"]);
const TOKEN_RE = /^[\x21-\x7e]{1,65536}$/;
const BI_TIMEOUT_MS = 240_000;
const MAX_CHILD_OUTPUT = 2_000_000;

const SAMPLE_COLUMNS = Object.freeze([
  Object.freeze({ name: "ID", type: "BIGINT", nullable: false }),
  Object.freeze({ name: "REGION", type: "VARCHAR", nullable: true }),
  Object.freeze({ name: "AMOUNT", type: "BIGINT", nullable: true }),
]);

/** Redact known secret values and any Bearer credential from diagnostic text. */
export function redactSecrets(text, secrets = []) {
  let out = String(text);
  const values = [...new Set(
    secrets.filter((value) => typeof value === "string" && value.length > 0),
  )].sort((a, b) => b.length - a.length);
  for (const secret of values) out = out.split(secret).join("[redacted]");
  return out.replace(/\b(Bearer\s+)[A-Za-z0-9._~+/=-]+/gi, "$1[redacted]");
}

/** Validate a loopback HTTP origin. */
export function validateLoopbackUrl(raw) {
  if (typeof raw !== "string" || raw.length === 0) throw new Error("LH_URL is required");
  let parsed;
  try {
    parsed = new URL(raw);
  } catch {
    throw new Error("LH_URL must be a valid loopback HTTP origin");
  }
  if (parsed.protocol !== "http:" || !LOOPBACK_HOSTS.has(parsed.hostname) ||
      parsed.username || parsed.password || parsed.pathname !== "/" || parsed.search || parsed.hash) {
    throw new Error("LH_URL must be an http loopback origin without path, query, fragment or credentials");
  }
  return parsed.origin;
}

/** Parse a fully qualified uppercase SQL identifier. */
export function parseQualifiedName(raw, label = "name") {
  if (typeof raw !== "string" || !QUALIFIED_RE.test(raw)) {
    throw new Error(`${label} must be a fully qualified uppercase SQL identifier (DB.SCHEMA.OBJECT)`);
  }
  const [database, schema, object] = raw.split(".");
  return { qualified: raw, database, schema, object };
}

function assertSqlIdentifier(name, label = "identifier") {
  if (typeof name !== "string" || !SQL_IDENT_RE.test(name)) {
    throw new Error(`${label} is not a safe uppercase SQL identifier`);
  }
  return name;
}

function validateToken(name, value, required = true) {
  if (value === undefined && !required) return undefined;
  if (typeof value !== "string" || !TOKEN_RE.test(value)) {
    throw new Error(`${name} must be a non-empty printable bearer token`);
  }
  return value;
}

/** Validate the documented hook child environment. */
export function validateHookEnv(env = process.env) {
  const origin = validateLoopbackUrl(env.LH_URL);
  const target = env.LH_TARGET;
  if (target !== "native" && target !== "workers") {
    throw new Error("LH_TARGET must be native or workers");
  }
  const table = parseQualifiedName(env.LH_TABLE, "LH_TABLE");
  const pat = validateToken("LH_PAT", env.LH_PAT);
  const pat2 = validateToken("LH_PAT2", env.LH_PAT2);
  const adminToken = validateToken("LH_ADMIN_TOKEN", env.LH_ADMIN_TOKEN);
  const userToken = validateToken("LH_USER_A_TOKEN", env.LH_USER_A_TOKEN);
  if (new Set([pat, pat2, adminToken, userToken]).size !== 4) {
    throw new Error("LH_PAT, LH_PAT2, LH_ADMIN_TOKEN and LH_USER_A_TOKEN must be distinct tokens");
  }
  const roleA = assertSqlIdentifier(env.LH_ROLE_A, "LH_ROLE_A");
  const roleB = assertSqlIdentifier(env.LH_ROLE_B, "LH_ROLE_B");
  if (roleA === roleB) throw new Error("LH_ROLE_A and LH_ROLE_B must be distinct roles");
  return { origin, target, table, pat, pat2, adminToken, userToken, roleA, roleB };
}

export function secretValues(env = process.env) {
  const out = [];
  for (const key of SECRET_ENV) {
    const value = env[key];
    if (typeof value === "string" && value.length > 0) out.push(value);
  }
  return out;
}

/** Select the Python interpreter that has clients/bi and Superset installed. */
export function selectBiPython(env = process.env) {
  for (const name of ["LH_3D_BI_PYTHON", "BI_PYTHON", "LH_BI_SUPERSET_PYTHON"]) {
    if (env[name] === undefined) continue;
    const raw = env[name];
    if (typeof raw !== "string" || raw.trim().length === 0) {
      throw new Error(`${name} must be a non-empty executable`);
    }
    const value = raw.trim();
    if (value.includes("/")) {
      const path = resolve(value);
      if (!existsSync(path) || !statSync(path).isFile()) {
        throw new Error(`${name} is not a file`);
      }
      try {
        accessSync(path, constants.X_OK);
      } catch {
        throw new Error(`${name} is not executable`);
      }
      return path;
    }
    if (!/^[A-Za-z0-9._-]+$/.test(value)) {
      throw new Error(`${name} must be an executable path or command name`);
    }
    return value;
  }
  return "python3";
}

function canonicalize(value) {
  if (Array.isArray(value)) return value.map(canonicalize);
  if (value !== null && typeof value === "object") {
    const out = {};
    for (const key of Object.keys(value).sort()) out[key] = canonicalize(value[key]);
    return out;
  }
  return value;
}

function jsonEqual(a, b) {
  return JSON.stringify(canonicalize(a)) === JSON.stringify(canonicalize(b));
}

function isPlainObject(value) {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function requireObject(value, label) {
  if (!isPlainObject(value)) throw new Error(`${label} must be an object`);
  return value;
}

function requirePlainInteger(value, label, { min = Number.MIN_SAFE_INTEGER } = {}) {
  if (!Number.isSafeInteger(value) || value < min) throw new Error(`${label} must be an integer`);
  return value;
}

function requireNonEmptyString(value, label) {
  if (typeof value !== "string" || value.length === 0 || value.length > 512 || value.includes("\u0000")) {
    throw new Error(`${label} must be a non-empty string`);
  }
  return value;
}

function validateRows(rows, label) {
  if (!Array.isArray(rows)) throw new Error(`${label} must be an array`);
  const out = [];
  let previousId = -Infinity;
  for (let i = 0; i < rows.length; i++) {
    const row = rows[i];
    if (!Array.isArray(row) || row.length !== 3) {
      throw new Error(`${label}[${i}] must have three columns (ID, REGION, AMOUNT)`);
    }
    const id = requirePlainInteger(row[0], `${label}[${i}].ID`, { min: 1 });
    if (id <= previousId) throw new Error(`${label} must be sorted by unique ascending ID`);
    previousId = id;
    const region = requireNonEmptyString(row[1], `${label}[${i}].REGION`);
    const amount = requirePlainInteger(row[2], `${label}[${i}].AMOUNT`);
    out.push([id, region, amount]);
  }
  return out;
}

function rowsFromMap(map) {
  return [...map.values()].map((row) => row.slice()).sort((a, b) => a[0] - b[0]);
}

function computeIncrementalState(initialRows, steps) {
  if (!Array.isArray(steps) || steps.length === 0) {
    throw new Error("sample incremental.steps must be a non-empty array");
  }
  const state = new Map(initialRows.map((row) => [row[0], row.slice()]));
  for (let i = 0; i < steps.length; i++) {
    const step = requireObject(steps[i], `sample incremental.steps[${i}]`);
    if (step.kind === "insert") {
      if (!Array.isArray(step.rows) || step.rows.length === 0) {
        throw new Error(`sample incremental.steps[${i}].rows must be a non-empty array`);
      }
      for (let j = 0; j < step.rows.length; j++) {
        const row = step.rows[j];
        if (!Array.isArray(row) || row.length !== 3) {
          throw new Error(`sample incremental.steps[${i}].rows[${j}] must have three columns`);
        }
        const id = requirePlainInteger(row[0], `step insert ID`, { min: 1 });
        if (state.has(id)) throw new Error(`sample insert reuses existing ID ${id}`);
        state.set(id, [
          id,
          requireNonEmptyString(row[1], `step insert REGION`),
          requirePlainInteger(row[2], `step insert AMOUNT`),
        ]);
      }
    } else if (step.kind === "update") {
      const id = requirePlainInteger(step.id, `step update ID`, { min: 1 });
      if (!state.has(id)) throw new Error(`sample update references missing ID ${id}`);
      state.set(id, [
        id,
        requireNonEmptyString(step.region, `step update REGION`),
        requirePlainInteger(step.amount, `step update AMOUNT`),
      ]);
    } else if (step.kind === "delete") {
      const id = requirePlainInteger(step.id, `step delete ID`, { min: 1 });
      if (!state.has(id)) throw new Error(`sample delete references missing ID ${id}`);
      state.delete(id);
    } else {
      throw new Error(`sample incremental step ${i} has unsupported kind`);
    }
  }
  return rowsFromMap(state);
}

function sortDiffRows(rows) {
  return rows.map((row) => ({ ...row })).sort((a, b) => {
    if (a.id !== b.id) return a.id - b.id;
    return a.action < b.action ? -1 : a.action > b.action ? 1 : 0;
  });
}

function validateDiffShape(rows, label) {
  if (!Array.isArray(rows)) throw new Error(`${label} must be an array`);
  return rows.map((row, i) => {
    const obj = requireObject(row, `${label}[${i}]`);
    const id = requirePlainInteger(obj.id, `${label}[${i}].id`, { min: 1 });
    const region = requireNonEmptyString(obj.region, `${label}[${i}].region`);
    const amount = requirePlainInteger(obj.amount, `${label}[${i}].amount`);
    if (obj.action !== "INSERT" && obj.action !== "DELETE") {
      throw new Error(`${label}[${i}].action must be INSERT or DELETE`);
    }
    if (typeof obj.isUpdate !== "boolean") throw new Error(`${label}[${i}].isUpdate must be boolean`);
    return { id, region, amount, action: obj.action, isUpdate: obj.isUpdate };
  });
}

function computeStreamDiff(initialRows, finalRows) {
  const initial = new Map(initialRows.map((row) => [row[0], row]));
  const final = new Map(finalRows.map((row) => [row[0], row]));
  const ids = [...new Set([...initial.keys(), ...final.keys()])].sort((a, b) => a - b);
  const diff = [];
  for (const id of ids) {
    const before = initial.get(id);
    const after = final.get(id);
    if (before && !after) {
      diff.push({ id, region: before[1], amount: before[2], action: "DELETE", isUpdate: false });
    } else if (!before && after) {
      diff.push({ id, region: after[1], amount: after[2], action: "INSERT", isUpdate: false });
    } else if (before && after && (before[1] !== after[1] || before[2] !== after[2])) {
      diff.push({ id, region: before[1], amount: before[2], action: "DELETE", isUpdate: true });
      diff.push({ id, region: after[1], amount: after[2], action: "INSERT", isUpdate: true });
    }
  }
  return diff;
}

function computeDiffCounts(sourceRows, targetRows, label) {
  const source = new Map(validateRows(sourceRows, `${label}.source`).map((row) => [row[0], row]));
  const target = new Map(validateRows(targetRows, `${label}.target`).map((row) => [row[0], row]));
  let sourceOnly = 0;
  let targetOnly = 0;
  let valueDiff = 0;
  for (const id of source.keys()) {
    if (!target.has(id)) {
      sourceOnly++;
      continue;
    }
    const s = source.get(id);
    const t = target.get(id);
    if (s[1] !== t[1] || s[2] !== t[2]) valueDiff++;
  }
  for (const id of target.keys()) if (!source.has(id)) targetOnly++;
  return { sourceOnly, targetOnly, valueDiff };
}

function validateDiffCounts(value, label) {
  const obj = requireObject(value, label);
  return {
    sourceOnly: requirePlainInteger(obj.sourceOnly, `${label}.sourceOnly`, { min: 0 }),
    targetOnly: requirePlainInteger(obj.targetOnly, `${label}.targetOnly`, { min: 0 }),
    valueDiff: requirePlainInteger(obj.valueDiff, `${label}.valueDiff`, { min: 0 }),
  };
}

function aggregateByRegion(rows) {
  const byRegion = new Map();
  for (const row of rows) {
    const [, region, amount] = row;
    const entry = byRegion.get(region) ?? { count: 0, sum: 0 };
    entry.count += 1;
    entry.sum += amount;
    byRegion.set(region, entry);
  }
  return Object.fromEntries(
    [...byRegion.entries()]
      .sort(([a], [b]) => a.localeCompare(b))
      .map(([region, entry]) => [region, [entry.count, entry.sum]]),
  );
}

function validateBiExpectedMap(value, label) {
  const obj = requireObject(value, label);
  const out = {};
  for (const key of Object.keys(obj).sort()) {
    if (typeof key !== "string" || key.length === 0) throw new Error(`${label} has an invalid key`);
    const pair = obj[key];
    if (!Array.isArray(pair) || pair.length !== 2) {
      throw new Error(`${label}.${key} must be a [count, sum] pair`);
    }
    out[key] = [
      requirePlainInteger(pair[0], `${label}.${key}[0]`, { min: 0 }),
      requirePlainInteger(pair[1], `${label}.${key}[1]`),
    ];
  }
  return out;
}

/** Validate a sample/expected pair against the pinned stage3d v1 contract. */
export function validateScenarioBundle(sample, expected) {
  const sampleObj = requireObject(sample, "sample.json");
  if (sampleObj.schema !== SAMPLE_VERSION) {
    throw new Error(`unsupported sample schema: ${String(sampleObj.schema)} (expected ${SAMPLE_VERSION})`);
  }
  if (sampleObj.table !== "SALES") throw new Error("sample table must be SALES");
  if (!jsonEqual(sampleObj.columns, SAMPLE_COLUMNS)) {
    throw new Error("sample columns do not match stage3d-sample/v1");
  }
  const initialRows = validateRows(sampleObj.rows, "sample.rows");
  const finalRows = computeIncrementalState(initialRows, sampleObj.incremental?.steps);
  const streamDiff = computeStreamDiff(initialRows, finalRows);
  const recoveryPreDiff = computeDiffCounts(finalRows, initialRows, "recovery.preDiff");
  const zeroDiff = { sourceOnly: 0, targetOnly: 0, valueDiff: 0 };

  const expectedObj = requireObject(expected, "expected.json");
  if (expectedObj.schema !== EXPECTED_SCHEMA) {
    throw new Error(`unsupported expected schema: ${String(expectedObj.schema)} (expected ${EXPECTED_SCHEMA})`);
  }
  if (expectedObj.sample !== SAMPLE_VERSION) {
    throw new Error("expected.json sample version does not match sample.json");
  }
  const expectedInitial = requireObject(expectedObj.initial, "expected.initial");
  const expectedIncremental = requireObject(expectedObj.incremental, "expected.incremental");
  const expectedReprocess = requireObject(expectedObj.reprocess, "expected.reprocess");
  const expectedRecovery = requireObject(expectedObj.recovery, "expected.recovery");
  const expectedBi = requireObject(expectedObj.bi, "expected.bi");

  const expectedInitialRows = validateRows(expectedInitial.rows, "expected.initial.rows");
  if (!jsonEqual(initialRows, expectedInitialRows)) throw new Error("expected.json mismatch: initial.rows");
  const expectedFinalRows = validateRows(expectedIncremental.finalRows, "expected.incremental.finalRows");
  if (!jsonEqual(finalRows, expectedFinalRows)) throw new Error("expected.json mismatch: incremental.finalRows");
  const expectedStreamDiff = sortDiffRows(validateDiffShape(expectedIncremental.streamDiff, "expected.incremental.streamDiff"));
  if (!jsonEqual(streamDiff, expectedStreamDiff)) throw new Error("expected.json mismatch: incremental.streamDiff");
  if (!jsonEqual(finalRows, validateRows(expectedReprocess.finalRows, "expected.reprocess.finalRows"))) {
    throw new Error("expected.json mismatch: reprocess.finalRows");
  }
  if (!jsonEqual(validateDiffCounts(expectedReprocess.diff, "expected.reprocess.diff"), zeroDiff)) {
    throw new Error("expected.json mismatch: reprocess.diff");
  }
  if (!jsonEqual(validateDiffCounts(expectedRecovery.preDiff, "expected.recovery.preDiff"), recoveryPreDiff)) {
    throw new Error("expected.json mismatch: recovery.preDiff");
  }
  if (!jsonEqual(validateDiffCounts(expectedRecovery.postDiff, "expected.recovery.postDiff"), zeroDiff)) {
    throw new Error("expected.json mismatch: recovery.postDiff");
  }
  if (!jsonEqual(finalRows, validateRows(expectedRecovery.finalRows, "expected.recovery.finalRows"))) {
    throw new Error("expected.json mismatch: recovery.finalRows");
  }

  const insertedRowRaw = expectedBi.insertedRow;
  if (!Array.isArray(insertedRowRaw) || insertedRowRaw.length !== 3) {
    throw new Error("expected.bi.insertedRow must have three columns");
  }
  const insertedId = requirePlainInteger(insertedRowRaw[0], "expected.bi.insertedRow.ID", { min: 1 });
  const maxInitialId = Math.max(...initialRows.map((row) => row[0]));
  if (insertedId !== maxInitialId + 1) {
    throw new Error("expected.bi.insertedRow.ID must be max initial ID + 1");
  }
  const insertedRow = [
    insertedId,
    requireNonEmptyString(insertedRowRaw[1], "expected.bi.insertedRow.REGION"),
    requirePlainInteger(insertedRowRaw[2], "expected.bi.insertedRow.AMOUNT"),
  ];
  const biRowsAfter = validateRows(expectedBi.rowsAfter, "expected.bi.rowsAfter");
  const expectedBiRowsAfter = rowsFromMap(new Map(
    [...initialRows, insertedRow].map((row) => [row[0], row]),
  ));
  if (!jsonEqual(biRowsAfter, expectedBiRowsAfter)) {
    throw new Error("expected.json mismatch: bi.rowsAfter");
  }
  if (!jsonEqual(validateBiExpectedMap(expectedBi.before, "expected.bi.before"), aggregateByRegion(initialRows))) {
    throw new Error("expected.json mismatch: bi.before");
  }
  if (!jsonEqual(validateBiExpectedMap(expectedBi.after, "expected.bi.after"), aggregateByRegion(biRowsAfter))) {
    throw new Error("expected.json mismatch: bi.after");
  }
  return { sample, expected };
}

/** Load and cross-check the version-pinned sample and expected files. */
export function loadScenarioBundle({ dir = SAMPLE_V1_DIR } = {}) {
  const sample = JSON.parse(readFileSync(join(dir, "sample.json"), "utf8"));
  const expected = JSON.parse(readFileSync(join(dir, "expected.json"), "utf8"));
  return validateScenarioBundle(sample, expected);
}

/** Build a unique uppercase SQL identifier fragment for one target. */
export function makeRunTag(target, now = Date.now(), suffix = randomBytes(4).toString("hex")) {
  if (target !== "native" && target !== "workers") throw new Error(`unknown target: ${target}`);
  if (!Number.isSafeInteger(now) || now < 0) throw new Error("invalid run timestamp");
  if (typeof suffix !== "string" || !/^[0-9a-fA-F]{2,32}$/.test(suffix)) {
    throw new Error("invalid run suffix");
  }
  const tag = `S3D_${now.toString(36).toUpperCase()}_${suffix.toUpperCase()}_${target.toUpperCase()}`;
  return assertSqlIdentifier(tag, "run tag");
}

export function sqlStringLiteral(value) {
  if (typeof value !== "string") throw new Error("SQL string literal requires a string");
  return "'" + value.replace(/'/g, "''") + "'";
}

function sqlValueLiteral(value) {
  if (value === null || value === undefined) return "NULL";
  if (typeof value === "boolean") return value ? "TRUE" : "FALSE";
  if (typeof value === "number") {
    if (!Number.isSafeInteger(value)) throw new Error("SQL numeric literal must be an integer");
    return String(value);
  }
  return sqlStringLiteral(value);
}

function validateColumnType(type, label) {
  if (typeof type !== "string" || !/^[A-Z][A-Z0-9_]*(?:\([0-9]+(?:\s*,\s*[0-9]+)?\))?$/.test(type)) {
    throw new Error(`${label} has an unsafe column type`);
  }
  return type;
}

export function buildCreateTableSql(qualified, columns = SAMPLE_COLUMNS) {
  if (!QUALIFIED_RE.test(qualified)) throw new Error("qualified table name is invalid");
  if (!Array.isArray(columns) || columns.length === 0) throw new Error("columns are required");
  const parts = columns.map((column, i) => {
    const obj = requireObject(column, `columns[${i}]`);
    const name = assertSqlIdentifier(obj.name, `columns[${i}].name`);
    const type = validateColumnType(obj.type, `columns[${i}].type`);
    return `${name} ${type}${obj.nullable === false ? " NOT NULL" : ""}`;
  });
  return `CREATE TABLE ${qualified} (${parts.join(", ")})`;
}

export function buildInsertSql(qualified, columns = SAMPLE_COLUMNS, rows) {
  if (!QUALIFIED_RE.test(qualified)) throw new Error("qualified table name is invalid");
  if (!Array.isArray(rows) || rows.length === 0) throw new Error("rows are required");
  const names = columns.map((column) => assertSqlIdentifier(column.name, "column name"));
  const values = rows.map((row, i) => {
    if (!Array.isArray(row) || row.length !== names.length) {
      throw new Error(`row ${i} does not match the column count`);
    }
    return `(${row.map(sqlValueLiteral).join(", ")})`;
  });
  return `INSERT INTO ${qualified} (${names.join(", ")}) VALUES ${values.join(", ")}`;
}

export function buildIncrementalSql(qualified, step) {
  if (!QUALIFIED_RE.test(qualified)) throw new Error("qualified table name is invalid");
  const obj = requireObject(step, "incremental step");
  if (obj.kind === "insert") return buildInsertSql(qualified, SAMPLE_COLUMNS, obj.rows);
  if (obj.kind === "update") {
    const id = requirePlainInteger(obj.id, "update ID", { min: 1 });
    const region = requireNonEmptyString(obj.region, "update REGION");
    const amount = requirePlainInteger(obj.amount, "update AMOUNT");
    return `UPDATE ${qualified} SET REGION = ${sqlStringLiteral(region)}, AMOUNT = ${amount} WHERE ID = ${id}`;
  }
  if (obj.kind === "delete") {
    const id = requirePlainInteger(obj.id, "delete ID", { min: 1 });
    return `DELETE FROM ${qualified} WHERE ID = ${id}`;
  }
  throw new Error(`unsupported incremental step kind: ${String(obj.kind)}`);
}

function normalizeValue(value) {
  if (value === null || value === undefined) return null;
  if (typeof value === "bigint") {
    return value <= BigInt(Number.MAX_SAFE_INTEGER) && value >= BigInt(Number.MIN_SAFE_INTEGER)
      ? Number(value)
      : value.toString();
  }
  if (typeof value === "boolean" || typeof value === "number" || typeof value === "string") return value;
  if (value instanceof Uint8Array) return Buffer.from(value).toString("hex");
  if (value instanceof Date) return value.toISOString();
  return String(value);
}

function arrowRows(table) {
  const fields = table.schema.fields;
  const columns = fields.map((field) => String(field.name).toUpperCase());
  const rows = [];
  for (let i = 0; i < table.numRows; i++) {
    rows.push(fields.map((_, j) => normalizeValue(table.getChildAt(j)?.get(i))));
  }
  return { columns, rows };
}

function jsonRows(body) {
  if (body === null || typeof body !== "object" || Array.isArray(body)) return { columns: [], rows: [] };
  if (!Array.isArray(body.columns) || !Array.isArray(body.rows)) return { columns: [], rows: [] };
  const columns = body.columns.map((column) =>
    String(typeof column === "string" ? column : column?.name ?? "").toUpperCase());
  const rows = body.rows.map((row) => {
    if (Array.isArray(row)) return row.map(normalizeValue);
    return columns.map((name) => normalizeValue(row?.[name] ?? row?.[name.toLowerCase()]));
  });
  return { columns, rows };
}

/** Create the loopback-only SQL API client. */
export function createSqlClient({ origin, fetchImpl = globalThis.fetch, timeoutMs = 120_000 }) {
  const safeOrigin = validateLoopbackUrl(origin);
  if (typeof fetchImpl !== "function") throw new Error("fetch implementation is required");
  return {
    origin: safeOrigin,
    async request(token, sql, { operationId } = {}) {
      if (typeof token !== "string" || token.length === 0) throw new Error("SQL request requires a token");
      if (typeof sql !== "string" || sql.length === 0) throw new Error("SQL request requires SQL");
      const payload = { sql };
      if (operationId !== undefined) {
        if (!UUID_RE.test(operationId)) throw new Error("operation_id must be a UUID");
        payload.operation_id = operationId;
      }
      const init = {
        method: "POST",
        headers: {
          origin: safeOrigin,
          authorization: "Bearer " + token,
          "content-type": "application/json",
        },
        body: JSON.stringify(payload),
        redirect: "error",
      };
      if (timeoutMs > 0 && typeof AbortSignal !== "undefined" && typeof AbortSignal.timeout === "function") {
        init.signal = AbortSignal.timeout(timeoutMs);
      }
      let res;
      try {
        res = await fetchImpl(safeOrigin + "/v1/sql", init);
      } catch (error) {
        throw new Error(`SQL request failed: ${error instanceof Error ? error.message : String(error)}`);
      }
      const bytes = new Uint8Array(await res.arrayBuffer());
      const contentType = (res.headers.get("content-type") ?? "").toLowerCase();
      const headerQueryId = res.headers.get("x-shirokuma-query-id") ?? undefined;
      if (contentType.startsWith(ARROW_STREAM)) {
        let table;
        try {
          table = tableFromIPC(bytes);
        } catch {
          throw new Error(`response with status ${res.status} declared Arrow IPC but could not be decoded`);
        }
        const decoded = arrowRows(table);
        return {
          status: res.status,
          queryId: headerQueryId,
          columns: decoded.columns,
          rows: decoded.rows,
          body: null,
          code: undefined,
          message: undefined,
        };
      }
      let body = null;
      if (bytes.length > 0) {
        const text = new TextDecoder().decode(bytes);
        try {
          body = JSON.parse(text);
        } catch {
          body = text;
        }
      }
      const bodyQueryId = isPlainObject(body) && typeof body.query_id === "string" ? body.query_id : undefined;
      const code = isPlainObject(body) && typeof body.code === "string" ? body.code : undefined;
      const message = isPlainObject(body) && typeof body.message === "string" ? body.message : undefined;
      const decoded = jsonRows(body);
      return {
        status: res.status,
        queryId: headerQueryId ?? bodyQueryId,
        columns: decoded.columns,
        rows: decoded.rows,
        body,
        code,
        message,
      };
    },
  };
}

function describeResult(result) {
  const parts = [`HTTP ${result.status}`];
  if (result.code !== undefined) parts.push(result.code);
  if (typeof result.message === "string" && result.message.length > 0) {
    parts.push(result.message.replace(/\s+/g, " ").slice(0, 200));
  }
  return parts.join(" ");
}

function expectOk(result, label, expectedStatus = 200) {
  if (!result || result.status !== expectedStatus) {
    throw new Error(`${label}: expected HTTP ${expectedStatus}, got ${result ? describeResult(result) : "no response"}`);
  }
  return result;
}

function expectDenied(result, label) {
  const allowedCodes = new Set(["OBJECT_NOT_FOUND", "INSUFFICIENT_PRIVILEGES"]);
  if (!result || !Number.isInteger(result.status) || result.status < 400 || ![401, 403, 404].includes(result.status)) {
    throw new Error(`${label}: expected access denial, got ${result ? describeResult(result) : "no response"}`);
  }
  if (result.code !== undefined && !allowedCodes.has(result.code)) {
    throw new Error(`${label}: unexpected denial code (${describeResult(result)})`);
  }
  return result;
}

function requireQueryId(result, label) {
  if (typeof result.queryId !== "string" || !UUID_RE.test(result.queryId)) {
    throw new Error(`${label}: response is missing a valid x-shirokuma-query-id`);
  }
  return result.queryId;
}

function columnIndex(columns, name, label) {
  const index = columns.findIndex((column) => String(column).toUpperCase() === name.toUpperCase());
  if (index < 0) throw new Error(`${label}: missing column ${name}`);
  return index;
}

function namedRows(result, names, label) {
  const columns = result.columns.map((column) => String(column).toUpperCase());
  const indexes = Object.fromEntries(names.map((name) => [name, columnIndex(columns, name, label)]));
  return result.rows.map((row, i) => {
    if (!Array.isArray(row)) throw new Error(`${label}: row ${i} is not an array`);
    return Object.fromEntries(names.map((name) => [name, row[indexes[name]]]));
  });
}

function scalarValue(result, name, label) {
  const columns = result.columns.map((column) => String(column).toUpperCase());
  const index = columnIndex(columns, name, label);
  if (result.rows.length !== 1) throw new Error(`${label}: expected one row, got ${result.rows.length}`);
  return result.rows[0][index];
}

function expectRowsEqual(actual, expected, label) {
  if (!jsonEqual(actual, expected)) {
    throw new Error(`${label}: rows mismatch (expected ${JSON.stringify(expected).slice(0, 240)}, got ${JSON.stringify(actual).slice(0, 240)})`);
  }
}

function expectDiffEqual(actual, expected, label) {
  if (!jsonEqual(actual, expected)) {
    throw new Error(`${label}: diff mismatch (expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)})`);
  }
}

function validateStreamDiffMatrix(matrix, expectedDiff, label) {
  const columns = ["ID", "REGION", "AMOUNT", "METADATA$ACTION", "METADATA$ISUPDATE", "METADATA$ROW_ID"];
  const rows = namedRows(matrix, columns, label);
  const expected = sortDiffRows(expectedDiff);
  if (rows.length !== expected.length) {
    throw new Error(`${label}: expected ${expected.length} rows, got ${rows.length}`);
  }
  const idToRowId = new Map();
  const rowIdToId = new Map();
  for (let i = 0; i < rows.length; i++) {
    const got = rows[i];
    const want = expected[i];
    const action = String(got["METADATA$ACTION"] ?? "").toUpperCase();
    const isUpdate = got["METADATA$ISUPDATE"];
    if (got.ID !== want.id || got.REGION !== want.region || got.AMOUNT !== want.amount ||
        action !== want.action || isUpdate !== want.isUpdate) {
      throw new Error(`${label}: row ${i} mismatch (got ${JSON.stringify(got)}, expected ${JSON.stringify(want)})`);
    }
    const rowId = got["METADATA$ROW_ID"];
    if (typeof rowId !== "string" || rowId.length === 0) {
      throw new Error(`${label}: row ${i} has no METADATA$ROW_ID`);
    }
    if (idToRowId.has(got.ID) && idToRowId.get(got.ID) !== rowId) {
      throw new Error(`${label}: update pair for ID ${got.ID} lost its row identity`);
    }
    idToRowId.set(got.ID, rowId);
    if (rowIdToId.has(rowId) && rowIdToId.get(rowId) !== got.ID) {
      throw new Error(`${label}: different IDs share a row identity`);
    }
    rowIdToId.set(rowId, got.ID);
  }
  return idToRowId;
}

function validateChangeLogMatrix(matrix, expectedDiff, streamIdentities, label) {
  const columns = ["ID", "REGION", "AMOUNT", "CHANGE_ACTION", "IS_UPDATE", "ROW_ID"];
  const rows = namedRows(matrix, columns, label);
  const expected = sortDiffRows(expectedDiff);
  if (rows.length !== expected.length) {
    throw new Error(`${label}: expected ${expected.length} rows, got ${rows.length}`);
  }
  for (let i = 0; i < rows.length; i++) {
    const got = rows[i];
    const want = expected[i];
    if (got.ID !== want.id || got.REGION !== want.region || got.AMOUNT !== want.amount ||
        String(got.CHANGE_ACTION ?? "").toUpperCase() !== want.action || got.IS_UPDATE !== want.isUpdate) {
      throw new Error(`${label}: row ${i} mismatch`);
    }
    const expectedRowId = streamIdentities.get(got.ID);
    if (typeof got.ROW_ID !== "string" || got.ROW_ID.length === 0 || got.ROW_ID !== expectedRowId) {
      throw new Error(`${label}: row ${i} did not preserve the stream row identity`);
    }
  }
}

/** Build the minimal child environment for clients/bi live mode. */
export function buildBiEnv(parentEnv, values, table, workDir) {
  if (!QUALIFIED_RE.test(table)) throw new Error("BI table must be a fully qualified SQL identifier");
  return {
    PATH: parentEnv.PATH ?? "/usr/bin:/bin",
    HOME: join(workDir, "home"),
    TMPDIR: join(workDir, "tmp"),
    TMP: join(workDir, "tmp"),
    TEMP: join(workDir, "tmp"),
    LANG: "C.UTF-8",
    LC_ALL: "C.UTF-8",
    PYTHONDONTWRITEBYTECODE: "1",
    PYTHONIOENCODING: "utf-8",
    PYTHONWARNINGS: "ignore",
    NO_PROXY: "127.0.0.1,localhost",
    no_proxy: "127.0.0.1,localhost",
    LH_URL: values.origin,
    LH_TARGET: values.target,
    LH_PAT: values.pat,
    LH_ADMIN_TOKEN: values.adminToken,
    LH_TABLE: table,
  };
}

export function parseBiResult(stdout) {
  const lines = String(stdout).split(/\r?\n/);
  for (let i = lines.length - 1; i >= 0; i--) {
    const line = lines[i].trim();
    if (!line.startsWith("RESULT ")) continue;
    try {
      return JSON.parse(line.slice("RESULT ".length));
    } catch {
      throw new Error("BI live output RESULT line is not valid JSON");
    }
  }
  throw new Error("BI live output did not include a RESULT JSON line");
}

function normalizeBiAggregate(value, label) {
  const obj = requireObject(value, label);
  const out = {};
  for (const key of Object.keys(obj).sort()) {
    if (typeof key !== "string" || key.length === 0) throw new Error(`${label} has an invalid key`);
    const pair = obj[key];
    if (!Array.isArray(pair) || pair.length !== 2) {
      throw new Error(`${label}.${key} must be a [count, sum] pair`);
    }
    const normalized = pair.map((item) => {
      if (typeof item === "number" && Number.isFinite(item)) return String(item);
      if (typeof item === "bigint") return item.toString();
      if (typeof item === "string" && /^-?[0-9]+(?:\.[0-9]+)?$/.test(item.trim())) return item.trim();
      throw new Error(`${label}.${key} has an invalid numeric value`);
    });
    out[key] = normalized;
  }
  return out;
}

export function validateBiResult(result, expectedBi, target) {
  if (!isPlainObject(result)) throw new Error(`${target} BI result is missing`);
  if (result.mode !== "live") throw new Error(`${target} BI result mode is not live`);
  for (const key of ["database_id", "dataset_id", "chart_id"]) {
    if (!Number.isInteger(result[key]) || result[key] <= 0) {
      throw new Error(`${target} BI result has an invalid ${key}`);
    }
  }
  if (!Array.isArray(result.screenshots) || result.screenshots.length !== 0) {
    throw new Error(`${target} BI without browser must not return screenshots`);
  }
  if (result.external_blocked !== undefined &&
      (!Array.isArray(result.external_blocked) || result.external_blocked.length !== 0)) {
    throw new Error(`${target} BI without browser must not report external requests`);
  }
  const before = normalizeBiAggregate(result.before, `${target} BI before`);
  const after = normalizeBiAggregate(result.after, `${target} BI after`);
  const wantBefore = normalizeBiAggregate(expectedBi.before, "expected BI before");
  const wantAfter = normalizeBiAggregate(expectedBi.after, "expected BI after");
  if (!jsonEqual(before, wantBefore)) {
    throw new Error(`${target} BI before aggregate mismatch: ${JSON.stringify(before)} != ${JSON.stringify(wantBefore)}`);
  }
  if (!jsonEqual(after, wantAfter)) {
    throw new Error(`${target} BI after aggregate mismatch: ${JSON.stringify(after)} != ${JSON.stringify(wantAfter)}`);
  }
  return {
    before,
    after,
    databaseId: result.database_id,
    datasetId: result.dataset_id,
    chartId: result.chart_id,
  };
}

/** Run the real clients/bi live flow (real Superset + SQLAlchemy + Python). */
export async function runLiveBi({ biPython, values, table, secrets = [], parentEnv = process.env, timeoutMs = BI_TIMEOUT_MS }) {
  if (typeof biPython !== "string" || biPython.length === 0) throw new Error("BI Python interpreter is required");
  const script = join(ROOT, "clients", "bi", "tests", "bi_e2e.py");
  if (!existsSync(script) || !statSync(script).isFile()) {
    throw new Error("BI E2E script is missing: clients/bi/tests/bi_e2e.py");
  }
  const work = mkdtempSync(join(tmpdir(), "lh3d-bi-"));
  chmodSync(work, 0o700);
  mkdirSync(join(work, "home"), { recursive: true, mode: 0o700 });
  mkdirSync(join(work, "tmp"), { recursive: true, mode: 0o700 });
  try {
    const env = buildBiEnv(parentEnv, values, table, work);
    return await new Promise((resolvePromise, rejectPromise) => {
      let child;
      try {
        child = spawn(biPython, [script, "--mode", "live", "--no-browser"], {
          cwd: ROOT,
          env,
          stdio: ["ignore", "pipe", "pipe"],
        });
      } catch (error) {
        rejectPromise(new Error(`BI live check could not start: ${error instanceof Error ? error.message : String(error)}`));
        return;
      }
      let stdout = "";
      let stderr = "";
      let settled = false;
      const finish = (fn, value) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        fn(value);
      };
      const timer = setTimeout(() => {
        try { child.kill("SIGKILL"); } catch { /* ignore */ }
        finish(rejectPromise, new Error(`BI live check timed out after ${timeoutMs} ms`));
      }, timeoutMs);
      child.stdout.setEncoding("utf8");
      child.stderr.setEncoding("utf8");
      child.stdout.on("data", (chunk) => {
        if (stdout.length < MAX_CHILD_OUTPUT) stdout += chunk;
      });
      child.stderr.on("data", (chunk) => {
        if (stderr.length < MAX_CHILD_OUTPUT) stderr += chunk;
      });
      child.once("error", (error) => {
        finish(rejectPromise, new Error(`BI live check could not start: ${error.message}`));
      });
      child.once("close", (code, signal) => {
        const combined = stdout + "\n" + stderr;
        for (const secret of secrets) {
          if (typeof secret === "string" && secret.length > 0 && combined.includes(secret)) {
            finish(rejectPromise, new Error("BI live check output contained a credential"));
            return;
          }
        }
        if (code !== 0 || signal) {
          const tail = redactSecrets(combined, secrets).trim().slice(-2000);
          finish(rejectPromise, new Error(
            `BI live check failed (${signal ? `signal ${signal}` : `status ${code}`})${tail ? ": " + tail : ""}`,
          ));
          return;
        }
        try {
          finish(resolvePromise, parseBiResult(stdout));
        } catch (error) {
          finish(rejectPromise, new Error(
            redactSecrets(error instanceof Error ? error.message : String(error), secrets),
          ));
        }
      });
    });
  } finally {
    rmSync(work, { recursive: true, force: true });
  }
}

/** Execute the scenario against an injected SQL request and BI runner. */
export async function executeScenario({
  values,
  bundle,
  request,
  runBi,
  tag,
  log = () => {},
  sleepFn = sleep,
  taskTimeoutMs = 30_000,
}) {
  const { sample, expected } = bundle;
  const target = values.target;
  const admin = values.adminToken;
  const db = `${SAMPLE_DB_PREFIX}${tag}`;
  assertSqlIdentifier(db, "scenario database");
  const q = (name) => `${db}.S.${name}`;
  const sales = q("SALES");
  const baseline = q("SALES_BASELINE");
  const targetTable = q("SALES_TARGET");
  const biTable = q("BI_SALES");
  const changes = q("SALES_CHANGES");
  const stream = q("SALES_STREAM");
  const task = q("SALES_COLLECT_TASK");
  const sampleSelect = (source) => `SELECT ID, REGION, AMOUNT FROM ${source} ORDER BY ID`;
  const checks = [];
  let databaseCreated = false;
  let failure = null;
  let biSummary = null;

  const sql = async (token, statement, label) => {
    const result = await request(token, statement);
    expectOk(result, label);
    return result;
  };
  const query = async (token, statement, label) => {
    const result = await sql(token, statement, label);
    if (!Array.isArray(result.columns) || !Array.isArray(result.rows)) {
      throw new Error(`${label}: malformed SQL result`);
    }
    return {
      columns: result.columns.map((column) => String(column).toUpperCase()),
      rows: result.rows,
    };
  };
  const assertTableRows = async (token, table, expectedRows, label) => {
    const result = await query(token, sampleSelect(table), label);
    expectRowsEqual(result.rows, expectedRows, label);
    return result;
  };
  const assertStreamHasData = async (want, label) => {
    const result = await query(
      admin,
      `SELECT SYSTEM$STREAM_HAS_DATA('${stream}') AS HAS_DATA`,
      label,
    );
    const value = scalarValue(result, "HAS_DATA", label);
    if (typeof value !== "boolean" || value !== want) {
      throw new Error(`${label}: expected SYSTEM$STREAM_HAS_DATA=${String(want)}, got ${JSON.stringify(value)}`);
    }
  };
  const reconcile = async (source, destination, label) => {
    const counts = {};
    const queries = [
      ["sourceOnly",
        `SELECT COUNT(*) AS N FROM ${source} AS s LEFT JOIN ${destination} AS t ON s.ID = t.ID WHERE t.ID IS NULL`],
      ["targetOnly",
        `SELECT COUNT(*) AS N FROM ${destination} AS t LEFT JOIN ${source} AS s ON t.ID = s.ID WHERE s.ID IS NULL`],
      ["valueDiff",
        `SELECT COUNT(*) AS N FROM ${source} AS s JOIN ${destination} AS t ON s.ID = t.ID WHERE s.REGION <> t.REGION OR s.AMOUNT <> t.AMOUNT`],
    ];
    for (const [name, statement] of queries) {
      const result = await query(admin, statement, `${label} ${name}`);
      const value = Number(scalarValue(result, "N", `${label} ${name}`));
      if (!Number.isSafeInteger(value) || value < 0) {
        throw new Error(`${label} ${name}: invalid count`);
      }
      counts[name] = value;
    }
    return counts;
  };
  const waitForTaskSuccess = async () => {
    const started = Date.now();
    const statement = "SELECT NAME, DATABASE_NAME, SCHEMA_NAME, STATE, RUN_ID, ERROR_CODE FROM TABLE(INFORMATION_SCHEMA.TASK_HISTORY())";
    for (;;) {
      const result = await query(admin, statement, "task history");
      const rows = namedRows(result, ["NAME", "DATABASE_NAME", "SCHEMA_NAME", "STATE", "RUN_ID", "ERROR_CODE"], "task history")
        .filter((row) => row.NAME === "SALES_COLLECT_TASK" && row.DATABASE_NAME === db && row.SCHEMA_NAME === "S");
      const failed = rows.find((row) => row.STATE === "FAILED" || row.STATE === "CANCELLED");
      if (failed) {
        throw new Error(`collect task failed: state=${String(failed.STATE)} error=${String(failed.ERROR_CODE)}`);
      }
      if (rows.length > 1) throw new Error("collect task has duplicate runs");
      if (rows.length === 1 && rows[0].STATE === "SUCCEEDED") {
        if (typeof rows[0].RUN_ID !== "string" || !UUID_RE.test(rows[0].RUN_ID)) {
          throw new Error("collect task run id is missing or malformed");
        }
        return rows[0].RUN_ID;
      }
      if (Date.now() - started > taskTimeoutMs) {
        throw new Error("collect task did not succeed before timeout");
      }
      await sleepFn(250);
    }
  };
  const applyChanges = async (destination, label) => {
    await sql(
      admin,
      `DELETE FROM ${destination} WHERE ID IN (SELECT ID FROM ${changes} WHERE CHANGE_ACTION = 'DELETE')`,
      `${label} delete`,
    );
    await sql(
      admin,
      `MERGE INTO ${destination} AS t USING (SELECT ID, REGION, AMOUNT FROM ${changes} WHERE CHANGE_ACTION = 'INSERT') AS s ON t.ID = s.ID WHEN MATCHED THEN UPDATE SET REGION = s.REGION, AMOUNT = s.AMOUNT WHEN NOT MATCHED THEN INSERT (ID, REGION, AMOUNT) VALUES (s.ID, s.REGION, s.AMOUNT)`,
      `${label} merge`,
    );
  };
  const phase = (name) => {
    checks.push(name);
    log(`[3d ${target}] ${name}`);
  };

  try {
    const context = await query(
      admin,
      "SELECT CURRENT_ROLE() AS R, CURRENT_WAREHOUSE() AS W",
      "admin session context",
    );
    const currentRole = scalarValue(context, "R", "admin session role");
    if (currentRole !== "ACCOUNTADMIN") {
      throw new Error(`LH_ADMIN_TOKEN session role must be ACCOUNTADMIN, got ${String(currentRole)}`);
    }
    const warehouse = scalarValue(context, "W", "admin session warehouse");
    assertSqlIdentifier(warehouse, "admin session warehouse");
    log(`[3d ${target}] sample=${sample.schema} db=${db} warehouse=${warehouse}`);

    try {
      await sql(admin, `CREATE DATABASE ${db}`, "create isolated database");
    } catch (error) {
      const reason = error instanceof Error ? error.message : String(error);
      throw new Error(
        `create isolated database ${db} was not confirmed: ${reason}. ` +
        `No DROP DATABASE was issued because ownership is not confirmed. ` +
        `Confirm with SHOW DATABASES LIKE '${db}' and remove only a synthetic database confirmed as this run's resource.`,
      );
    }
    databaseCreated = true;
    await sql(admin, `CREATE SCHEMA ${db}.S`, "create isolated schema");

    phase("sample, clones and initial expectations");
    await sql(admin, buildCreateTableSql(sales, sample.columns), "create sample table");
    const seed = await sql(
      admin,
      buildInsertSql(sales, sample.columns, sample.rows),
      "seed pinned sample rows",
    );
    const seedQueryId = requireQueryId(seed, "seed pinned sample rows");
    await assertTableRows(admin, sales, expected.initial.rows, "initial sample rows");
    for (const [name, source] of [
      ["SALES_BASELINE", sales],
      ["SALES_TARGET", baseline],
      ["BI_SALES", baseline],
    ]) {
      await sql(admin, `CREATE TABLE ${q(name)} CLONE ${source}`, `create ${name}`);
      await assertTableRows(admin, q(name), expected.initial.rows, `${name} initial rows`);
    }

    phase("permissions for roles A and B");
    for (const [label, token] of [
      ["PAT A", values.pat], ["PAT B", values.pat2], ["user A", values.userToken],
    ]) {
      expectDenied(await request(token, sampleSelect(sales)), `${label} before grant`);
    }
    for (const [role, label] of [[values.roleA, "role A"], [values.roleB, "role B"]]) {
      await sql(admin, `GRANT USAGE ON DATABASE ${db} TO ROLE ${role}`, `grant database usage to ${label}`);
      await sql(admin, `GRANT USAGE ON SCHEMA ${db}.S TO ROLE ${role}`, `grant schema usage to ${label}`);
    }
    await sql(admin, `GRANT SELECT ON TABLE ${sales} TO ROLE ${values.roleA}`, "grant sample read to role A");
    await assertTableRows(values.pat, sales, expected.initial.rows, "PAT A initial rows");
    await assertTableRows(values.userToken, sales, expected.initial.rows, "user A initial rows");
    expectDenied(await request(values.pat2, sampleSelect(sales)), "PAT B before its grant");
    await sql(admin, `GRANT SELECT ON TABLE ${sales} TO ROLE ${values.roleB}`, "grant sample read to role B");
    await assertTableRows(values.pat2, sales, expected.initial.rows, "PAT B initial rows");

    phase("time travel, clone and stream diff");
    await sql(admin, `CREATE STREAM ${stream} ON TABLE ${sales}`, "create stream");
    await assertStreamHasData(false, "stream before changes");
    let firstChangeQueryId;
    let lastChangeQueryId;
    for (const step of sample.incremental.steps) {
      const result = await sql(
        admin,
        buildIncrementalSql(sales, step),
        `incremental ${step.kind}`,
      );
      const queryId = requireQueryId(result, `incremental ${step.kind}`);
      if (firstChangeQueryId === undefined) firstChangeQueryId = queryId;
      lastChangeQueryId = queryId;
    }
    await assertTableRows(admin, sales, expected.incremental.finalRows, "final sample rows");

    await assertTableRows(
      admin,
      `${sales} AT(STATEMENT => '${seedQueryId}')`,
      expected.initial.rows,
      "time travel AT seed statement",
    );
    await assertTableRows(
      admin,
      `${sales} BEFORE(STATEMENT => '${firstChangeQueryId}')`,
      expected.initial.rows,
      "time travel BEFORE first change",
    );
    await assertTableRows(
      admin,
      `${sales} AT(STATEMENT => '${lastChangeQueryId}')`,
      expected.incremental.finalRows,
      "time travel AT last change",
    );

    await sql(admin, `CREATE TABLE ${q("SALES_CLONE")} CLONE ${sales}`, "clone current sample");
    await assertTableRows(admin, q("SALES_CLONE"), expected.incremental.finalRows, "current clone rows");
    await sql(admin, `UPDATE ${q("SALES_CLONE")} SET AMOUNT = 999 WHERE ID = 1`, "update clone independently");
    await assertTableRows(admin, sales, expected.incremental.finalRows, "source after clone update");
    const cloneUpdated = expected.incremental.finalRows.map((row) =>
      row[0] === 1 ? [row[0], row[1], 999] : row);
    await assertTableRows(admin, q("SALES_CLONE"), cloneUpdated, "clone independent update");
    await sql(
      admin,
      `CREATE TABLE ${q("SALES_AT_SEED")} CLONE ${sales} AT(STATEMENT => '${seedQueryId}')`,
      "clone at seed statement",
    );
    await assertTableRows(admin, q("SALES_AT_SEED"), expected.initial.rows, "past clone rows");

    await assertStreamHasData(true, "stream after changes");
    const streamSelect = `SELECT ID, REGION, AMOUNT, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM ${stream} ORDER BY ID, METADATA$ACTION`;
    const streamMatrix = await query(admin, streamSelect, "stream diff");
    const streamIdentities = validateStreamDiffMatrix(streamMatrix, expected.incremental.streamDiff, "stream diff");
    await assertStreamHasData(true, "stream after inspecting diff without consumption");

    await sql(
      admin,
      `CREATE TABLE ${changes} (ID BIGINT, REGION VARCHAR, AMOUNT BIGINT, CHANGE_ACTION VARCHAR, IS_UPDATE BOOLEAN, ROW_ID VARCHAR)`,
      "create change log table",
    );
    await sql(
      admin,
      `CREATE TASK ${task} WAREHOUSE = ${warehouse} AS INSERT INTO ${changes} SELECT ID, REGION, AMOUNT, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM ${stream}`,
      "create collect task",
    );
    await sql(admin, `EXECUTE TASK ${task}`, "execute collect task");
    await waitForTaskSuccess();
    await assertStreamHasData(false, "stream after task consumption");
    const consumed = await query(admin, streamSelect, "consumed stream");
    if (consumed.rows.length !== 0) throw new Error("stream still returned rows after consumption");
    const changesResult = await query(
      admin,
      `SELECT ID, REGION, AMOUNT, CHANGE_ACTION, IS_UPDATE, ROW_ID FROM ${changes} ORDER BY ID, CHANGE_ACTION`,
      "change log rows",
    );
    validateChangeLogMatrix(changesResult, expected.incremental.streamDiff, streamIdentities, "change log rows");

    phase("reprocess, recovery replay and reconciliation");
    await applyChanges(targetTable, "target apply");
    await assertTableRows(admin, targetTable, expected.reprocess.finalRows, "target after apply");
    expectDiffEqual(
      await reconcile(sales, targetTable, "target reconcile"),
      expected.reprocess.diff,
      "target reconcile",
    );
    await applyChanges(targetTable, "target reprocess");
    await assertTableRows(admin, targetTable, expected.reprocess.finalRows, "target after reprocess");
    expectDiffEqual(
      await reconcile(sales, targetTable, "target reprocess reconcile"),
      expected.reprocess.diff,
      "target reprocess reconcile",
    );

    await sql(admin, `CREATE TABLE ${q("SALES_RECOVERED")} CLONE ${baseline}`, "clone recovery baseline");
    await assertTableRows(admin, q("SALES_RECOVERED"), expected.initial.rows, "recovery baseline rows");
    expectDiffEqual(
      await reconcile(sales, q("SALES_RECOVERED"), "recovery pre-diff"),
      expected.recovery.preDiff,
      "recovery pre-diff",
    );
    await applyChanges(q("SALES_RECOVERED"), "recovery replay");
    await assertTableRows(admin, q("SALES_RECOVERED"), expected.recovery.finalRows, "recovered rows after replay");
    expectDiffEqual(
      await reconcile(sales, q("SALES_RECOVERED"), "recovery post-diff"),
      expected.recovery.postDiff,
      "recovery post-diff",
    );
    await assertTableRows(values.pat, sales, expected.incremental.finalRows, "PAT A final rows");

    phase("BI SQLAlchemy aggregate and re-fetch");
    await sql(admin, `GRANT SELECT ON TABLE ${biTable} TO ROLE ${values.roleA}`, "grant BI sample read to role A");
    await assertTableRows(values.pat, biTable, expected.initial.rows, "PAT A BI sample initial rows");
    const biResult = await runBi({ table: biTable, values, bundle });
    biSummary = validateBiResult(biResult, expected.bi, target);
    await assertTableRows(admin, biTable, expected.bi.rowsAfter, "BI sample rows after admin insert");
    await assertTableRows(admin, sales, expected.incremental.finalRows, "source rows isolated from BI update");
    log(
      `[3d ${target}] BI before=${JSON.stringify(biSummary.before)} after=${JSON.stringify(biSummary.after)}`,
    );
  } catch (error) {
    failure = error instanceof Error ? error : new Error(String(error));
  } finally {
    if (databaseCreated) {
      try {
        const dropped = await request(admin, `DROP DATABASE IF EXISTS ${db}`);
        if (dropped.status !== 200) {
          throw new Error(`DROP DATABASE ${db} failed: ${describeResult(dropped)}`);
        }
        const listed = await request(admin, `SHOW DATABASES LIKE '${db}'`);
        if (listed.status !== 200) {
          throw new Error(`SHOW DATABASES ${db} failed: ${describeResult(listed)}`);
        }
        if (!Array.isArray(listed.rows) || listed.rows.length !== 0) {
          throw new Error(`database ${db} is still listed after DROP`);
        }
        log(`[3d ${target}] cleanup: dropped own database ${db}`);
      } catch (error) {
        const message = `cleanup own database ${db} failed: ${error instanceof Error ? error.message : String(error)}`;
        failure = failure ? new Error(`${failure.message}; ${message}`) : new Error(message);
      }
    }
  }
  if (failure) throw failure;
  return { database: db, checks, bi: biSummary };
}

function usage() {
  return [
    "usage: scripts/stage3d-scenario.mjs",
    "",
    "Hook for: LH_3D_BI_PYTHON=<python> SHIROKUMA_3C_HOOK=scripts/stage3d-scenario.mjs bash scripts/stage3c-live.sh --prebuilt",
    "Required hook environment: " + REQUIRED_HOOK_ENV.join(", "),
    "BI interpreter selection: LH_3D_BI_PYTHON, then BI_PYTHON, then LH_BI_SUPERSET_PYTHON, then python3",
    "Pinned sample: samples/stage3d/v1/sample.json (" + SAMPLE_VERSION + ")",
    "Pinned expected: samples/stage3d/v1/expected.json (" + EXPECTED_SCHEMA + ")",
    "Loopback HTTP only; synthetic data only; credentials are never printed.",
    "Exit codes: 0 pass, 1 runtime/cleanup failure, 2 usage/preflight failure.",
    "",
  ].join("\n");
}

/** Run the hook with injectable dependencies for offline tests. */
export async function runHook({ env = process.env, deps = {} } = {}) {
  const secrets = secretValues(env);
  const logSink = deps.log ?? ((line) => process.stdout.write(line + "\n"));
  const errorSink = deps.errorLog ?? ((line) => process.stderr.write(line + "\n"));
  const log = (line) => logSink(redactSecrets(line, secrets));
  const errorLog = (line) => errorSink(redactSecrets(line, secrets));
  let values;
  let bundle;
  let biPython;
  try {
    values = validateHookEnv(env);
    bundle = deps.bundle ?? loadScenarioBundle();
    if (!deps.runBi) {
      biPython = deps.biPython ?? selectBiPython(env);
      const biScript = join(ROOT, "clients", "bi", "tests", "bi_e2e.py");
      if (!existsSync(biScript) || !statSync(biScript).isFile()) {
        throw new Error("BI E2E script is missing: clients/bi/tests/bi_e2e.py");
      }
      if (!existsSync(join(ROOT, "clients", "python", "shirokumalh", "__init__.py"))) {
        throw new Error("Python client is missing: clients/python/shirokumalh");
      }
    }
  } catch (error) {
    errorLog(`NG: [3d preflight] ${error instanceof Error ? error.message : String(error)}`);
    return 2;
  }
  const tag = deps.tag ?? makeRunTag(
    values.target,
    deps.now ?? Date.now(),
    deps.suffix ?? randomBytes(4).toString("hex"),
  );
  const request = deps.request ?? createSqlClient({ origin: values.origin }).request;
  const runBi = deps.runBi ?? (async ({ table }) =>
    runLiveBi({ biPython, values, table, secrets, parentEnv: env }));
  try {
    const result = await executeScenario({
      values,
      bundle,
      request,
      runBi,
      tag,
      log,
      sleepFn: deps.sleepFn ?? sleep,
      taskTimeoutMs: deps.taskTimeoutMs,
    });
    log(
      `OK: [3d ${values.target}] sample=${bundle.sample.schema} db=${result.database} ` +
      `checks=${result.checks.length} cleanup=own-database`,
    );
    return 0;
  } catch (error) {
    errorLog(`NG: [3d ${values.target}] ${error instanceof Error ? error.message : String(error)}`);
    return 1;
  }
}

async function main() {
  const args = process.argv.slice(2);
  if (args.includes("-h") || args.includes("--help")) {
    process.stdout.write(usage());
    return;
  }
  if (args.length > 0) {
    process.stderr.write(`NG: unknown argument: ${args[0]}\n`);
    process.exitCode = 2;
    return;
  }
  process.exitCode = await runHook({});
}

export function isDirectExecution() {
  if (process.argv[1] === undefined) return false;
  try {
    return realpathSync(resolve(process.argv[1])) === realpathSync(MODULE_PATH);
  } catch {
    return false;
  }
}

if (isDirectExecution()) await main();
