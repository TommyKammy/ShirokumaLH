#!/usr/bin/env node
// Stage 3B-04 live local verification for the native and Workers edges.
//
// Uses only the dedicated isolated local Lakekeeper (localhost:28181/catalog)
// and SeaweedFS (localhost:28333) with the fixed local development credentials.
// It creates random dedicated warehouses/buckets, physically moves their tables
// through scripts/stage3b-catalog.mjs, applies the returned real physical
// mapping to both the native edge and the Workers maintenance transfer path,
// and verifies real Time Travel, Stream, WAP, stage, Task/Pipe and AI behavior.
// All listeners are on 127.0.0.1/localhost and temporary directories are
// deleted on exit. Dedicated warehouses/buckets belong to the isolated local
// stack and are cleaned up at the stack level.
import { execFileSync, spawn } from "node:child_process";
import { createHash, randomBytes } from "node:crypto";
import { createServer } from "node:http";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve, sep } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { DatabaseSync } from "node:sqlite";
import { fileURLToPath, pathToFileURL } from "node:url";
import { isDeepStrictEqual } from "node:util";
import { tableFromIPC } from "../apps/edge/node_modules/apache-arrow/Arrow.node.mjs";
import { AwsClient } from "../apps/edge/node_modules/aws4fetch/dist/aws4fetch.esm.mjs";

const root = resolve(fileURLToPath(new URL("..", import.meta.url)));

export const ISOLATED_LAKEKEEPER_ORIGIN = "http://localhost:28181";
export const ISOLATED_CATALOG_URI = `${ISOLATED_LAKEKEEPER_ORIGIN}/catalog`;
export const ISOLATED_S3_ENDPOINT = "http://localhost:28333";
const S3_ENDPOINT = ISOLATED_S3_ENDPOINT;
const S3_ACCESS = "shirokuma-dev";
const S3_SECRET = "shirokuma-dev-secret";
const STAGE_REGION = "us-east-1";
const TASK_MINUTE_MS = 5000;
const runId = randomBytes(4).toString("hex").toUpperCase();
const processes = new Set();
let work = "";
let mockProcess;

const WAREHOUSE_NAME_PATTERN = /^lh3b-[a-z0-9-]+$/;
const BUCKET_PATTERN = /^[a-z0-9][a-z0-9-]{1,61}[a-z0-9]$/;
const TABLE_NAME_PATTERN = /^[A-Za-z0-9_]+\/tables\/[A-Za-z0-9_]+$/;
const LOCATION_PATH_PATTERN = /^[A-Za-z0-9_.-]+$/;
const UUID_PATTERN = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;

export function sha256Hex(data) {
  return createHash("sha256").update(data).digest("hex");
}

export function makeWarehouseName(target, role, salt = randomBytes(4).toString("hex")) {
  if (target !== "native" && target !== "workers") {
    throw new Error(`invalid target for dedicated name: ${JSON.stringify(target)}`);
  }
  if (typeof role !== "string" || !/^[a-z][a-z0-9-]*$/.test(role)) {
    throw new Error(`invalid role for dedicated name: ${JSON.stringify(role)}`);
  }
  if (typeof salt !== "string" || !/^[a-z0-9]{4,32}$/.test(salt)) {
    throw new Error(`invalid salt for dedicated name: ${JSON.stringify(salt)}`);
  }
  const name = `lh3b-${target}-${role}-${salt}`;
  if (!WAREHOUSE_NAME_PATTERN.test(name) || !BUCKET_PATTERN.test(name) || name.length > 63) {
    throw new Error(`invalid dedicated warehouse name: ${name}`);
  }
  return name;
}

export function reportFailed(report) {
  return (report.failures?.length ?? 0) > 0 || (report.gaps?.length ?? 0) > 0;
}

export function stageKeyFromUploadUrl(uploadUrl, bucket) {
  if (typeof uploadUrl !== "string") throw new Error("stage upload URL is missing");
  const url = new URL(uploadUrl);
  if (
    url.protocol !== "http:" ||
    !["localhost", "127.0.0.1"].includes(url.hostname) ||
    url.port !== "28333"
  ) {
    throw new Error(`stage upload URL is not on the isolated S3 endpoint: ${uploadUrl}`);
  }
  const prefix = `/${bucket}/`;
  if (!url.pathname.startsWith(prefix)) {
    throw new Error(`stage upload URL bucket mismatch: ${url.pathname}`);
  }
  const encoded = url.pathname.slice(prefix.length);
  const key = decodeURIComponent(encoded);
  if (
    key.length === 0 ||
    key.split("/").some((part) => part === "" || part === "." || part === "..")
  ) {
    throw new Error(`unsafe stage object key from upload URL: ${JSON.stringify(key)}`);
  }
  return key;
}

export function assertCatalogMapping(mapping, targetBucket) {
  if (typeof targetBucket !== "string" || !WAREHOUSE_NAME_PATTERN.test(targetBucket)) {
    throw new Error(`invalid target warehouse/bucket name: ${JSON.stringify(targetBucket)}`);
  }
  if (typeof mapping !== "object" || mapping === null || Array.isArray(mapping)) {
    throw new Error("invalid catalog physical mapping");
  }
  if (mapping.bucket !== targetBucket) {
    throw new Error(
      `physical mapping bucket mismatch: ${JSON.stringify(mapping.bucket)} != ${JSON.stringify(targetBucket)}`,
    );
  }
  if (
    typeof mapping.tables !== "object" ||
    mapping.tables === null ||
    Array.isArray(mapping.tables) ||
    typeof mapping.uuids !== "object" ||
    mapping.uuids === null ||
    Array.isArray(mapping.uuids)
  ) {
    throw new Error("invalid catalog physical tables/uuids");
  }
  const tableKeys = Object.keys(mapping.tables);
  const uuidKeys = Object.keys(mapping.uuids);
  if (tableKeys.length === 0 || tableKeys.length !== uuidKeys.length) {
    throw new Error("invalid catalog physical mapping counts");
  }
  const tables = {};
  const locations = new Set();
  const prefix = `s3://${targetBucket}/`;
  for (const key of tableKeys) {
    if (!TABLE_NAME_PATTERN.test(key)) throw new Error(`invalid physical table key: ${key}`);
    const value = mapping.tables[key];
    if (
      typeof value !== "string" ||
      !value.startsWith(prefix) ||
      !value.endsWith(".metadata.json")
    ) {
      throw new Error(`invalid physical table location for ${key}: ${JSON.stringify(value)}`);
    }
    const relative = value.slice(prefix.length);
    if (
      relative.length === 0 ||
      relative.split("/").some((part) => part === "" || part === "." || part === ".." || !LOCATION_PATH_PATTERN.test(part)) ||
      locations.has(value)
    ) {
      throw new Error(`invalid physical table location for ${key}: ${JSON.stringify(value)}`);
    }
    locations.add(value);
    tables[key] = value;
  }
  const uuids = {};
  const targetsSeen = new Set();
  const oldKeys = new Set(uuidKeys);
  for (const key of uuidKeys) {
    const value = mapping.uuids[key];
    if (
      !UUID_PATTERN.test(key) ||
      typeof value !== "string" ||
      !UUID_PATTERN.test(value) ||
      key === value ||
      oldKeys.has(value) ||
      targetsSeen.has(value)
    ) {
      throw new Error(`invalid physical UUID mapping: ${JSON.stringify(key)}`);
    }
    targetsSeen.add(value);
    uuids[key] = value;
  }
  return { bucket: mapping.bucket, tables, uuids };
}

export const FIXED_TABLE_NAMES = Object.freeze([
  "BASE_T",
  "CLASS_SAMPLES",
  "CLONE_T",
  "PIPE_DST",
  "SRC2",
  "TASK_DST",
  "WAP_T",
]);
export const OPERATION_RESULT_VARIABLE_FIELDS = Object.freeze(["queryId", "version"]);
export const OPERATION_RESULT_INVARIANT_FIELDS = Object.freeze([
  "status",
  "route",
  "columns",
  "rows",
  "operation",
  "warehouse",
  "warehouseId",
]);
export const FIXED_OPERATION_CONFLICT = Object.freeze({
  status: 409,
  code: "OPERATION_ID_CONFLICT",
});
export const FIXED_DENIED = Object.freeze({
  status: 403,
  code: "INSUFFICIENT_PRIVILEGES",
});
export const FIXED_ALLOWED_READ = Object.freeze({
  status: 200,
  rows: Object.freeze([Object.freeze([1])]),
});
export const FIXED_AI_BUDGET_DENIAL = Object.freeze({
  status: 429,
  code: "RESOURCE_LIMIT_EXCEEDED",
});
export const FIXED_AUDIT_FIELDS = Object.freeze([
  "QUERY_ID",
  "OPERATION_ID",
  "ROUTE",
  "EXECUTION_STATUS",
]);

function mismatchDetail(judgment) {
  return judgment.mismatches.length === 0 ? undefined : `mismatch: ${judgment.mismatches.join(",")}`;
}

export function normalizeOperationResult(result) {
  const body = result?.body;
  const columns =
    result?.columns ??
    (Array.isArray(body?.columns) ? body.columns.map((column) => column?.name ?? null) : null);
  return {
    status: result?.status ?? null,
    route: body?.route ?? null,
    columns,
    rows: result?.rows ?? body?.rows ?? null,
    operation: body?.operation ?? null,
    warehouse: body?.warehouse ?? null,
    warehouseId: body?.warehouse_id ?? null,
    version: body?.version ?? null,
    queryId: result?.queryId ?? null,
  };
}

export const FIXED_CREATE_ROLE_ROWS = Object.freeze({
  RESTORED_OP_ROLE: Object.freeze([
    Object.freeze(["Role RESTORED_OP_ROLE successfully created."]),
  ]),
  RE_TRANSFER_ROLE: Object.freeze([
    Object.freeze(["Role RE_TRANSFER_ROLE successfully created."]),
  ]),
});

export function fixedCreateRoleResult({ role, operation, warehouse, warehouseId }) {
  const rows = FIXED_CREATE_ROLE_ROWS[role];
  if (rows === undefined) throw new Error("missing fixed CREATE ROLE result for role");
  return {
    status: 200,
    route: "control",
    columns: ["status"],
    rows,
    operation,
    warehouse,
    warehouseId,
  };
}

export function judgeOperationResult(actual, expected, options = {}) {
  const fields = options.fields ?? OPERATION_RESULT_INVARIANT_FIELDS;
  const mismatches = [];
  for (const field of fields) {
    if (!isDeepStrictEqual(actual?.[field], expected?.[field])) mismatches.push(field);
  }
  if (options.validateVariables !== false) {
    if (typeof actual?.queryId !== "string" || !UUID_PATTERN.test(actual.queryId)) {
      mismatches.push("queryId");
    }
    if (!Number.isSafeInteger(actual?.version) || actual.version < 0) {
      mismatches.push("version");
    }
  }
  return { ok: mismatches.length === 0, mismatches };
}

export function judgeOperationConflict(result, expected = FIXED_OPERATION_CONFLICT) {
  const mismatches = [];
  if (result?.status !== expected.status) mismatches.push("status");
  if (result?.body?.code !== expected.code) mismatches.push("code");
  return { ok: mismatches.length === 0, mismatches };
}

export function judgeTableNames(result, expectedNames = FIXED_TABLE_NAMES) {
  const mismatches = [];
  if (result?.status !== 200) mismatches.push("status");
  const columns = (result?.columns ?? []).map((name) => String(name).toLowerCase());
  const index = columns.indexOf("name");
  if (index === -1) {
    mismatches.push("columns");
    return { ok: false, mismatches };
  }
  const names = (result?.rows ?? []).map((row) => {
    const value = row?.[index];
    return value === undefined || value === null ? "" : String(value);
  });
  if (!isDeepStrictEqual([...names].sort(), [...expectedNames].sort())) mismatches.push("names");
  return { ok: mismatches.length === 0, mismatches };
}

export function judgeAuditRecord(result, expected) {
  const mismatches = [];
  if (result?.status !== 200) mismatches.push("status");
  const columns = (result?.columns ?? []).map((name) => String(name).toUpperCase());
  const indexes = FIXED_AUDIT_FIELDS.map((field) => columns.indexOf(field));
  if (indexes.some((index) => index === -1)) {
    mismatches.push("columns");
    return { ok: false, mismatches };
  }
  const rows = result?.rows ?? [];
  if (rows.length !== 1) {
    mismatches.push("rows");
  } else {
    for (let index = 0; index < FIXED_AUDIT_FIELDS.length; index++) {
      const field = FIXED_AUDIT_FIELDS[index];
      if (!isDeepStrictEqual(rows[0]?.[indexes[index]], expected?.[field])) {
        mismatches.push(field);
      }
    }
  }
  return { ok: mismatches.length === 0, mismatches };
}

export function judgeDenied(result, expected = FIXED_DENIED) {
  const mismatches = [];
  if (result?.status !== expected.status) mismatches.push("status");
  if (result?.body?.code !== expected.code) mismatches.push("code");
  return { ok: mismatches.length === 0, mismatches };
}

export function judgeAllowedRead(result, expected = FIXED_ALLOWED_READ) {
  const mismatches = [];
  if (result?.status !== expected.status) mismatches.push("status");
  if (!isDeepStrictEqual(result?.rows, expected.rows)) mismatches.push("rows");
  return { ok: mismatches.length === 0, mismatches };
}

export function judgeAiBudgetDenial(
  result,
  sendsBefore,
  sendsAfter,
  expected = FIXED_AI_BUDGET_DENIAL,
) {
  const mismatches = [];
  if (result?.status !== expected.status) mismatches.push("status");
  if (result?.body?.code !== expected.code) mismatches.push("code");
  if (!Number.isSafeInteger(sendsBefore) || sendsBefore < 0) mismatches.push("sends_before");
  if (!Number.isSafeInteger(sendsAfter) || sendsAfter !== sendsBefore) mismatches.push("sends");
  return { ok: mismatches.length === 0, mismatches };
}

export function judgeTransferMapping(exported, mapping) {
  const physical = exported?.manifest?.physical;
  if (physical === null || typeof physical !== "object" || Array.isArray(physical)) {
    return { ok: false, mismatches: ["physical"] };
  }
  const mismatches = [];
  if (physical.bucket !== mapping?.bucket) mismatches.push("bucket");
  if (!isDeepStrictEqual(physical.tables, mapping?.tables)) mismatches.push("tables");
  if (!isDeepStrictEqual(physical.uuids, mapping?.uuids)) mismatches.push("uuids");
  return { ok: mismatches.length === 0, mismatches };
}

function auditRecordSql(queryId) {
  const safe = String(queryId ?? "").replaceAll("'", "''");
  return (
    "SELECT QUERY_ID, OPERATION_ID, ROUTE, EXECUTION_STATUS FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY(RESULT_LIMIT => 500)) WHERE QUERY_ID = '" +
    safe +
    "'"
  );
}

function log(message) {
  console.log(message);
}

function freePort() {
  return new Promise((resolvePort, reject) => {
    const server = createServer();
    server.on("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const address = server.address();
      const port = typeof address === "object" && address !== null ? address.port : 0;
      server.close(() => resolvePort(port));
    });
  });
}

function childEnv(extra = {}) {
  return {
    PATH: process.env.PATH ?? "/usr/bin:/bin",
    HOME: join(work, "home"),
    TMPDIR: join(work, "tmp"),
    TMP: join(work, "tmp"),
    TEMP: join(work, "tmp"),
    XDG_CONFIG_HOME: join(work, "home", ".config"),
    CI: "1",
    NO_COLOR: "1",
    WRANGLER_SEND_METRICS: "false",
    ...extra,
  };
}

function startProcess(name, command, commandArgs, options = {}) {
  const logPath = join(work, `${name}.log`);
  const out = options.logFile ?? undefined;
  const stream = options.capture === false ? "ignore" : undefined;
  const child = spawn(command, commandArgs, {
    cwd: options.cwd ?? root,
    env: childEnv(options.env ?? {}),
    stdio: stream ? "ignore" : ["ignore", "pipe", "pipe"],
  });
  processes.add(child);
  const finishLog = [];
  if (!stream) {
    const handle = (chunk) => {
      const text = chunk.toString();
      finishLog.push(text);
      if (finishLog.length > 200) finishLog.shift();
    };
    child.stdout?.on("data", handle);
    child.stderr?.on("data", handle);
    child.once("error", (error) => {
      finishLog.push(String(error));
    });
  }
  const exited = new Promise((resolveExit) => {
    child.once("exit", (code, signal) => {
      processes.delete(child);
      resolveExit({ code, signal });
    });
  });
  const stop = async () => {
    if (child.exitCode !== null || child.signalCode !== null) return exited;
    child.kill("SIGTERM");
    const timer = setTimeout(() => child.kill("SIGKILL"), 5000);
    try {
      await exited;
    } finally {
      clearTimeout(timer);
    }
  };
  return {
    name,
    child,
    stop,
    exited,
    tail() {
      return finishLog.join("").split("\n").slice(-30).join("\n");
    },
    logPath: out,
  };
}

async function waitForHttp(url, proc, label, timeoutMs = 60_000) {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    if (proc.child.exitCode !== null || proc.child.signalCode !== null) {
      throw new Error(`${label} exited before readiness\n${proc.tail()}`);
    }
    try {
      const res = await fetch(url, { signal: AbortSignal.timeout(1000) });
      if (res.ok || res.status === 503) {
        await res.body?.cancel().catch(() => {});
        return;
      }
      await res.body?.cancel().catch(() => {});
    } catch {
      // not ready yet
    }
    if (Date.now() > deadline) throw new Error(`${label} did not become ready\n${proc.tail()}`);
    await sleep(150);
  }
}

async function stopProcess(proc) {
  if (proc !== undefined) await proc.stop();
}

function uuid7(now = Date.now()) {
  const bytes = randomBytes(16);
  let ms = now;
  for (let i = 5; i >= 0; i--) {
    bytes[i] = ms % 256;
    ms = Math.floor(ms / 256);
  }
  bytes[6] = ((bytes[6] ?? 0) & 0x0f) | 0x70;
  bytes[8] = (bytes[8] ?? 0) & 0x3f | 0x80;
  const hex = bytes.toString("hex");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

function normalizeValue(value) {
  if (typeof value === "bigint") {
    return value <= BigInt(Number.MAX_SAFE_INTEGER) && value >= BigInt(Number.MIN_SAFE_INTEGER)
      ? Number(value)
      : value.toString();
  }
  if (value instanceof Date) return value.toISOString();
  if (Array.isArray(value)) return value.map(normalizeValue);
  return value;
}

function makeClient(baseUrl) {
  async function request(path, options = {}) {
    return fetch(baseUrl + path, {
      ...options,
      headers: {
        origin: baseUrl,
        "content-type": "application/json",
        ...(options.headers ?? {}),
      },
    });
  }
  async function session(user) {
    const res = await request("/v1/sessions", { method: "POST", body: JSON.stringify({ user }) });
    const body = await res.json().catch(() => ({}));
    if (res.status !== 201 || typeof body.token !== "string") {
      throw new Error(`login ${user}: ${res.status} ${JSON.stringify(body)}`);
    }
    return body.token;
  }
  async function sql(token, statement, options = {}) {
    const res = await request("/v1/sql", {
      method: "POST",
      headers: {
        authorization: `Bearer ${token}`,
        ...(options.client === undefined ? {} : { "x-shirokuma-client": options.client }),
      },
      body: JSON.stringify({
        sql: statement,
        ...(options.operationId === undefined ? {} : { operation_id: options.operationId }),
      }),
    });
    const contentType = res.headers.get("content-type") ?? "";
    const queryId = res.headers.get("x-shirokuma-query-id");
    if (contentType.includes("application/json")) {
      const body = await res.json().catch(() => ({}));
      return {
        status: res.status,
        body,
        rows: body.rows ?? undefined,
        columns: body.columns?.map((c) => c.name) ?? undefined,
        queryId,
      };
    }
    if (contentType.includes("application/vnd.apache.arrow.stream")) {
      const table = tableFromIPC(new Uint8Array(await res.arrayBuffer()));
      const rows = [];
      for (let i = 0; i < table.numRows; i++) {
        rows.push(table.schema.fields.map((_, j) => normalizeValue(table.getChildAt(j)?.get(i))));
      }
      return {
        status: res.status,
        body: undefined,
        rows,
        columns: table.schema.fields.map((f) => f.name),
        queryId,
      };
    }
    return { status: res.status, body: await res.text().catch(() => ""), rows: undefined, queryId };
  }
  async function ok(token, statement, options = {}) {
    const result = await sql(token, statement, options);
    if (result.status !== 200) {
      throw new Error(`${statement}: ${result.status} ${JSON.stringify(result.body).slice(0, 500)}`);
    }
    return result;
  }
  async function run(token, ...statements) {
    for (const statement of statements) await ok(token, statement);
  }
  return { baseUrl, request, session, sql, ok, run };
}

function localS3() {
  return new AwsClient({
    service: "s3",
    region: STAGE_REGION,
    accessKeyId: S3_ACCESS,
    secretAccessKey: S3_SECRET,
    retries: 0,
  });
}

function objectUrl(bucket, key) {
  return `${S3_ENDPOINT}/${encodeURIComponent(bucket)}/${key
    .split("/")
    .map(encodeURIComponent)
    .join("/")}`;
}

async function createDedicatedBucket(client, bucket) {
  if (!WAREHOUSE_NAME_PATTERN.test(bucket) || !BUCKET_PATTERN.test(bucket)) {
    throw new Error(`invalid dedicated stage bucket name: ${bucket}`);
  }
  const res = await client.fetch(`${S3_ENDPOINT}/${encodeURIComponent(bucket)}`, { method: "PUT" });
  if (!res.ok) {
    const text = await res.text().catch(() => "");
    await res.body?.cancel().catch(() => {});
    throw new Error(`create dedicated stage bucket ${bucket}: ${res.status} ${text.slice(0, 200)}`);
  }
  await res.body?.cancel().catch(() => {});
}

async function putObject(client, bucket, key, body) {
  const res = await client.fetch(objectUrl(bucket, key), {
    method: "PUT",
    body,
    headers: { "content-type": "application/octet-stream" },
  });
  if (!res.ok) {
    const text = await res.text().catch(() => "");
    await res.body?.cancel().catch(() => {});
    throw new Error(`put object ${bucket}/${key}: ${res.status} ${text.slice(0, 200)}`);
  }
  await res.body?.cancel().catch(() => {});
}

async function getObject(client, bucket, key) {
  const res = await client.fetch(objectUrl(bucket, key), { method: "GET" });
  if (!res.ok) {
    const text = await res.text().catch(() => "");
    await res.body?.cancel().catch(() => {});
    throw new Error(`get object ${bucket}/${key}: ${res.status} ${text.slice(0, 200)}`);
  }
  return Buffer.from(await res.arrayBuffer());
}

async function getObjectOrNull(client, bucket, key) {
  const res = await client.fetch(objectUrl(bucket, key), { method: "GET" });
  if (res.status === 404) {
    await res.body?.cancel().catch(() => {});
    return null;
  }
  if (!res.ok) {
    const text = await res.text().catch(() => "");
    await res.body?.cancel().catch(() => {});
    throw new Error(`get object ${bucket}/${key}: ${res.status} ${text.slice(0, 200)}`);
  }
  return Buffer.from(await res.arrayBuffer());
}

function stageBackupPath(target, label, key) {
  const base = resolve(join(work, `${target}-stage-${label}`));
  const path = resolve(base, ...key.split("/"));
  if (!path.startsWith(base + sep)) throw new Error(`unsafe stage backup path: ${key}`);
  return path;
}

async function backupStageFiles(client, target, label, bucket, files) {
  const saved = [];
  for (const file of files) {
    const data = await getObject(client, bucket, file.key);
    const digest = sha256Hex(data);
    if (digest !== file.sha256) {
      throw new Error(`stage source checksum mismatch for ${file.key}: ${digest} != ${file.sha256}`);
    }
    const path = stageBackupPath(target, label, file.key);
    mkdirSync(dirname(path), { recursive: true, mode: 0o700 });
    writeFileSync(path, data, { mode: 0o600 });
    saved.push({ name: file.name, key: file.key, path, sha256: file.sha256, size: data.length });
  }
  return saved;
}

async function restoreStageFiles(client, target, label, bucket, saved) {
  const results = [];
  for (const file of saved) {
    const data = readFileSync(file.path);
    const digest = sha256Hex(data);
    if (digest !== file.sha256) {
      throw new Error(`stage backup checksum mismatch for ${file.key}: ${digest} != ${file.sha256}`);
    }
    await putObject(client, bucket, file.key, data);
    const readback = await getObject(client, bucket, file.key);
    const readbackDigest = sha256Hex(readback);
    if (readbackDigest !== file.sha256) {
      throw new Error(
        `stage readback mismatch for ${bucket}/${file.key}: ${readbackDigest} != ${file.sha256}`,
      );
    }
    results.push({ ...file, bucket, readbackSha256: readbackDigest });
  }
  return results;
}

async function assertObjectsRetained(client, bucket, saved) {
  for (const file of saved) {
    const data = await getObject(client, bucket, file.key);
    const digest = sha256Hex(data);
    if (digest !== file.sha256) {
      throw new Error(
        `retained object checksum mismatch for ${bucket}/${file.key}: ${digest} != ${file.sha256}`,
      );
    }
  }
}

async function assertObjectsAbsent(client, bucket, saved) {
  const present = [];
  for (const file of saved) {
    if ((await getObjectOrNull(client, bucket, file.key)) !== null) present.push(file.key);
  }
  return present;
}

function rowsText(rows) {
  return JSON.stringify((rows ?? []).map((row) => row.map((value) => String(value))));
}

async function startMockAi(port, token, model) {
  const state = { requests: 0, mode: "with-usage" };
  const server = createServer((req, res) => {
    if (req.method === "GET" && req.url === "/__stats") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify(state));
      return;
    }
    if (req.method !== "POST" || req.url !== "/v1/chat/completions") {
      res.writeHead(404);
      res.end();
      return;
    }
    if (req.headers.authorization !== `Bearer ${token}`) {
      res.writeHead(401);
      res.end();
      return;
    }
    let raw = "";
    req.on("data", (chunk) => { raw += chunk; });
    req.on("end", () => {
      state.requests++;
      const body = raw.length > 0 ? JSON.parse(raw) : {};
      if (body.model !== model) {
        res.writeHead(400);
        res.end();
        return;
      }
      const payload = {
        id: "chatcmpl-local-restore",
        object: "chat.completion",
        model,
        choices: [
          {
            index: 0,
            message: {
              role: "assistant",
              content: JSON.stringify({ rows: [{ id: 0, value: "synthetic reply" }] }),
            },
            finish_reason: "stop",
          },
        ],
      };
      if (state.mode === "with-usage") {
        payload.usage = { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15 };
        state.mode = "no-usage";
      } else {
        state.mode = "with-usage";
      }
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify(payload));
    });
  });
  await new Promise((resolveListen, reject) => {
    server.on("error", reject);
    server.listen(port, "127.0.0.1", resolveListen);
  });
  return {
    state,
    close: () => new Promise((done) => server.close(() => done())),
  };
}

function aiRouteJson(port, model) {
  return JSON.stringify({
    id: "r3b04-live-route",
    version: "live-v1",
    provider: "openai",
    logsDisabled: true,
    cacheDisabled: true,
    retriesDisabled: true,
    timeoutMs: 3000,
    origin: `http://127.0.0.1:${port}`,
    models: [
      {
        name: model,
        purposes: ["COMPLETE"],
        fields: ["text"],
        inputTokenLimit: 100,
        maxTokens: 100,
        inputMicrosPerMillion: 1000,
        outputMicrosPerMillion: 1000,
      },
    ],
  });
}

async function loadCatalogModule() {
  let mod;
  try {
    mod = await import("./stage3b-catalog.mjs");
  } catch (error) {
    throw new Error(
      `scripts/stage3b-catalog.mjs is required for the isolated real transfer run: ${
        error instanceof Error ? error.message : String(error)
      }`,
    );
  }
  if (typeof mod.createWarehouse !== "function" || typeof mod.moveWarehouse !== "function") {
    throw new Error(
      "scripts/stage3b-catalog.mjs must export createWarehouse(name) and moveWarehouse(sourceName, targetName)",
    );
  }
  return mod;
}

async function main() {
  const args = process.argv.slice(2);
  const onlyIndex = args.indexOf("--only");
  const only = onlyIndex === -1 ? undefined : args[onlyIndex + 1];
  const keep = args.includes("--keep");
  if (onlyIndex !== -1 && only !== "native" && only !== "workers") {
    console.error("usage: node scripts/stage3b-restore-verify.mjs [--only native|workers] [--keep]");
    process.exit(2);
  }
  const targets = only === undefined ? ["native", "workers"] : [only];
  work = mkdtempSync(join(tmpdir(), "shirokuma-3b04-"));
  mkdirSync(join(work, "home", ".config"), { recursive: true });
  mkdirSync(join(work, "tmp"), { recursive: true });
  const normalConfigPath = join(work, "wrangler-normal.jsonc");
  const maintenanceConfigPath = join(work, "wrangler-maintenance.jsonc");
  const migrationsDir = join(root, "apps/edge/migrations");
  writeFileSync(
    normalConfigPath,
    JSON.stringify({
      name: "shirokumalh-edge",
      main: join(root, "apps/edge/src/index.ts"),
      compatibility_date: "2026-11-01",
      compatibility_flags: ["nodejs_compat"],
      preview_urls: false,
      limits: { cpu_ms: 10000 },
      vars: {
        ALLOW_SIGNUP: "1",
        ALLOW_DEV_SESSIONS: "1",
        FIRST_ADMIN: "dev",
        ACCOUNT_NAME: "SHIROKUMA",
        ADMIN_USER: "ADMIN",
      },
      r2_buckets: [{ binding: "RESULTS", bucket_name: "shirokumalh-results-dev" }],
      d1_databases: [
        {
          binding: "DB",
          database_name: "shirokumalh-auth-dev",
          database_id: "00000000-0000-0000-0000-000000000001",
          migrations_dir: migrationsDir,
        },
      ],
      durable_objects: {
        bindings: [
          { name: "ACCOUNT", class_name: "AccountDO" },
          { name: "WAREHOUSE_GATE", class_name: "WarehouseGateDO" },
          { name: "WARM_POOL", class_name: "WarmPoolDO" },
          { name: "ENGINE", class_name: "Warehouse", script_name: "shirokumalh-warehouse" },
        ],
      },
      migrations: [
        { tag: "v1", new_sqlite_classes: ["AccountDO", "WarehouseGateDO"] },
        { tag: "v2", new_sqlite_classes: ["WarmPoolDO"] },
      ],
      workflows: [
        { binding: "GC_WORKFLOW", name: "shirokumalh-gc-dev", class_name: "CollectionWorkflow" },
        { binding: "TASK_WORKFLOW", name: "shirokumalh-task-dev", class_name: "TaskWorkflow" },
      ],
      triggers: { crons: ["* * * * *"] },
      assets: { directory: join(root, "apps/web/dist") },
    }, null, 2),
  );
  writeFileSync(
    maintenanceConfigPath,
    JSON.stringify({
      name: "shirokumalh-edge",
      main: join(root, "apps/edge/test/restore-maintenance-worker.ts"),
      compatibility_date: "2026-11-01",
      compatibility_flags: ["nodejs_compat"],
      preview_urls: false,
      limits: { cpu_ms: 10000 },
      durable_objects: { bindings: [{ name: "ACCOUNT", class_name: "AccountDO" }] },
      migrations: [
        { tag: "v1", new_sqlite_classes: ["AccountDO", "WarehouseGateDO"] },
        { tag: "v2", new_sqlite_classes: ["WarmPoolDO"] },
      ],
    }, null, 2),
  );
  try {
    const catalog = await loadCatalogModule();
    const bundlePath = join(work, "restore-storage.mjs");
    const esbuild = join(root, "apps/edge/node_modules/esbuild/bin/esbuild");
    if (!existsSync(esbuild)) throw new Error("missing local esbuild dependency");
    execFileSync(
      esbuild,
      [
        join(root, "apps/edge/test/restore-storage.ts"),
        "--bundle",
        "--platform=node",
        "--format=esm",
        "--packages=external",
        `--outfile=${bundlePath}`,
      ],
      { stdio: "ignore" },
    );
    const storageMod = await import(pathToFileURL(bundlePath).href);
    const serverPath = join(root, "target/debug/shirokuma-server");
    if (!existsSync(serverPath)) {
      throw new Error("target/debug/shirokuma-server is missing; run cargo build -p shirokuma-server");
    }
    const mockPort = await freePort();
    const aiToken = randomBytes(18).toString("hex");
    const aiModel = "r3b04-live-model";
    const mock = await startMockAi(mockPort, aiToken, aiModel);
    mockProcess = mock;
    log(`local AI mock ready on 127.0.0.1:${mockPort}`);

    const results = [];
    for (const target of targets) {
      const result = await verifyTarget(
        target,
        storageMod,
        catalog,
        serverPath,
        normalConfigPath,
        maintenanceConfigPath,
        mockPort,
        aiToken,
        aiModel,
        mock,
      );
      results.push(result);
      log(
        `${target}: required=${result.requiredPassed}/${result.requiredTotal} failed=${result.failures.length} gaps=${result.gaps.length}`,
      );
    }
    const failures = results.flatMap((r) => r.failures.map((f) => ({ target: r.target, ...f })));
    const gaps = results.flatMap((r) => r.gaps.map((g) => ({ target: r.target, ...g })));
    const report = {
      target: targets,
      run: runId,
      requiredTotal: results.reduce((n, r) => n + r.requiredTotal, 0),
      requiredPassed: results.reduce((n, r) => n + r.requiredPassed, 0),
      checks: results.flatMap((r) => r.checks),
      gaps,
      failures,
    };
    console.log(JSON.stringify(report, null, 2));
    if (reportFailed(report)) process.exitCode = 1;
  } finally {
    for (const child of [...processes]) {
      try {
        child.kill("SIGTERM");
      } catch {
        // ignore
      }
    }
    await sleep(200);
    for (const child of [...processes]) {
      try {
        child.kill("SIGKILL");
      } catch {
        // ignore
      }
    }
    if (mockProcess !== undefined) await mockProcess.close().catch(() => {});
    if (keep) {
      console.error(`kept work directory: ${work}`);
    } else {
      rmSync(work, { recursive: true, force: true });
    }
  }
}

function collector(target) {
  const checks = [];
  const failures = [];
  const gaps = [];
  let requiredTotal = 0;
  let requiredPassed = 0;
  return {
    target,
    checks,
    failures,
    gaps,
    get requiredTotal() { return requiredTotal; },
    get requiredPassed() { return requiredPassed; },
    check(name, ok, detail, required = true) {
      const entry = { name, ok, ...(detail === undefined ? {} : { detail }) };
      checks.push(entry);
      if (required) {
        requiredTotal++;
        if (ok) requiredPassed++;
        else failures.push({ check: name, detail });
      } else if (!ok) {
        gaps.push({ check: name, detail });
      }
      return ok;
    },
    gap(name, detail) {
      gaps.push({ check: name, detail });
    },
  };
}

function aiHistoryOf(result) {
  if (result.status !== 200) return { status: result.status, error: result.body?.code };
  const columns = result.columns ?? [];
  const index = columns.findIndex((name) => String(name).toUpperCase() === "ATTEMPT_ID");
  const rows = [...(result.rows ?? [])].sort((a, b) =>
    String(a[index] ?? "").localeCompare(String(b[index] ?? "")),
  );
  return { status: 200, columns, rows };
}

async function verifyTarget(
  target,
  storageMod,
  catalog,
  serverPath,
  normalConfigPath,
  maintenanceConfigPath,
  mockPort,
  aiToken,
  aiModel,
  mock,
) {
  const c = collector(target);
  const ports = {
    nativeSource: await freePort(),
    nativeDestination: await freePort(),
    nativeThird: await freePort(),
    workersSource: await freePort(),
    workersDestination: await freePort(),
    workersThird: await freePort(),
    maintenanceSource: await freePort(),
    maintenanceDestination: await freePort(),
    maintenanceThird: await freePort(),
  };
  const fixtureKey = randomBytes(16).toString("hex");
  const restoreIdDest = randomBytes(16).toString("hex");
  const restoreIdThird = randomBytes(16).toString("hex");
  const stageKey = randomBytes(32).toString("hex");
  const names = {
    source: makeWarehouseName(target, "source"),
    destination: makeWarehouseName(target, "destination"),
    third: makeWarehouseName(target, "third"),
  };
  const stageBuckets = {
    source: makeWarehouseName(target, "stage-source"),
    destination: makeWarehouseName(target, "stage-destination"),
    third: makeWarehouseName(target, "stage-third"),
  };
  const prefix = `r3b04/${runId.toLowerCase()}/${target}`;
  const dbName = `R3B04_${target.toUpperCase()}_${runId}`;
  const whName = `R3B04_WH_${target.toUpperCase()}_${runId}`;
  const s3 = localS3();

  const stageEnv = (stageBucket) => ({
    STAGE_ENDPOINT: S3_ENDPOINT,
    STAGE_REGION,
    STAGE_BUCKET: stageBucket,
    STAGE_ACCESS_KEY_ID: S3_ACCESS,
    STAGE_SECRET_ACCESS_KEY: S3_SECRET,
    STAGE_ENCRYPTION_KEY: stageKey,
  });
  const aiEnv = (budget) => ({
    AI_ROUTE_JSON: aiRouteJson(mockPort, aiModel),
    AI_API_TOKEN: aiToken,
    AI_DAILY_BUDGET_MICROS: budget,
  });
  const baseEnv = (port, stageBucket, engineUrl, budget = "2") => ({
    ENGINE_URL: engineUrl,
    PUBLIC_URL: `http://localhost:${port}`,
    BETTER_AUTH_SECRET: randomBytes(32).toString("hex"),
    ALLOW_SIGNUP: "1",
    ALLOW_DEV_SESSIONS: "1",
    FIRST_ADMIN: "dev",
    ACCOUNT_NAME: "SHIROKUMA",
    ADMIN_USER: "ADMIN",
    DEV_TASK_MINUTE_MS: String(TASK_MINUTE_MS),
    ...stageEnv(stageBucket),
    ...aiEnv(budget),
  });

  const dataDir = (label) => join(work, `${target}-${label}`);
  const persistDir = (label) => join(work, `${target}-${label}-wrangler`);

  async function startEngine(label, warehouseName) {
    const port = await freePort();
    const url = `http://127.0.0.1:${port}`;
    const proc = startProcess(`${target}-engine-${label}`, serverPath, [], {
      cwd: root,
      env: {
        SHIROKUMA_LISTEN: `127.0.0.1:${port}`,
        SHIROKUMA_CATALOG_TYPE: "lakekeeper",
        SHIROKUMA_CATALOG_VERSION: "0.15.1",
        SHIROKUMA_CATALOG_URI: ISOLATED_CATALOG_URI,
        SHIROKUMA_WAREHOUSE: warehouseName,
        SHIROKUMA_S3_ENDPOINT: S3_ENDPOINT,
        SHIROKUMA_S3_REGION: STAGE_REGION,
        SHIROKUMA_S3_ACCESS_KEY_ID: S3_ACCESS,
        SHIROKUMA_S3_SECRET_ACCESS_KEY: S3_SECRET,
        SHIROKUMA_S3_PATH_STYLE: "true",
      },
    });
    await waitForHttp(`${url}/healthz`, proc, `${target} engine ${label}`);
    return { proc, url, port, warehouse: warehouseName };
  }

  async function startNative(label, port, stageBucket, engineUrl, budget = "2", restoreId, taskScheduler = false) {
    mkdirSync(dataDir(label), { recursive: true });
    const proc = startProcess(`${target}-native-${label}`, process.execPath, [
      join(root, "apps/edge/dist/node-server.mjs"),
    ], {
      cwd: join(root, "apps/edge"),
      env: {
        ...baseEnv(port, stageBucket, engineUrl, budget),
        SHIROKUMA_EDGE_LISTEN: `127.0.0.1:${port}`,
        SHIROKUMA_EDGE_DATA: dataDir(label),
        ...(restoreId === undefined ? {} : { ACCOUNT_RESTORE_ID: restoreId }),
        ...(taskScheduler
          ? {
              SHIROKUMA_TASK_COMMAND: serverPath,
              SHIROKUMA_TASK_INTERVAL_SECONDS: "1",
            }
          : {}),
      },
    });
    await waitForHttp(`http://127.0.0.1:${port}/healthz`, proc, `${target} native ${label}`);
    return proc;
  }

  async function startWorkersNormal(
    label,
    port,
    stageBucket,
    engineUrl,
    budget = "2",
    restoreId,
  ) {
    const persist = persistDir(label);
    mkdirSync(persist, { recursive: true });
    const wrangler = join(root, "apps/edge/node_modules/wrangler/bin/wrangler.js");
    execFileSync(process.execPath, [
      wrangler,
      "d1",
      "migrations",
      "apply",
      "DB",
      "--local",
      "--config",
      normalConfigPath,
      "--persist-to",
      persist,
    ], {
      cwd: join(root, "apps/edge"),
      env: childEnv(),
      stdio: "ignore",
    });
    const vars = Object.entries({
      ...baseEnv(port, stageBucket, engineUrl, budget),
      ...(restoreId === undefined ? {} : { ACCOUNT_RESTORE_ID: restoreId }),
    }).flatMap(([key, value]) => ["--var", `${key}:${value}`]);
    const proc = startProcess(`${target}-workers-${label}`, process.execPath, [
      wrangler,
      "dev",
      "--config",
      normalConfigPath,
      "--ip",
      "127.0.0.1",
      "--port",
      String(port),
      "--inspector-port",
      "0",
      "--test-scheduled",
      "--persist-to",
      persist,
      ...vars,
    ], {
      cwd: join(root, "apps/edge"),
      env: {},
    });
    await waitForHttp(`http://127.0.0.1:${port}/healthz`, proc, `${target} Workers ${label}`);
    return proc;
  }

  async function startWorkersMaintenance(label, port, persist) {
    const wrangler = join(root, "apps/edge/node_modules/wrangler/bin/wrangler.js");
    const proc = startProcess(`${target}-maintenance-${label}`, process.execPath, [
      wrangler,
      "dev",
      "--config",
      maintenanceConfigPath,
      "--ip",
      "127.0.0.1",
      "--port",
      String(port),
      "--inspector-port",
      "0",
      "--persist-to",
      persist,
      "--var",
      `RESTORE_FIXTURE_KEY:${fixtureKey}`,
    ], {
      cwd: join(root, "apps/edge"),
      env: {},
    });
    await waitForHttp(`http://127.0.0.1:${port}/__stage3b_restore/health`, proc, `${target} maintenance ${label}`);
    return proc;
  }

  async function maintenanceCall(port, path, body) {
    const res = await fetch(`http://127.0.0.1:${port}/__stage3b_restore/${path}`, {
      method: "POST",
      headers: { "content-type": "application/json", "x-restore-key": fixtureKey },
      body: JSON.stringify(body),
    });
    const text = await res.text();
    let parsed;
    try {
      parsed = JSON.parse(text);
    } catch {
      parsed = { raw: text };
    }
    if (!res.ok) throw new Error(`maintenance ${path}: ${res.status} ${JSON.stringify(parsed).slice(0, 500)}`);
    return parsed;
  }

  async function exportAccount(kind, label, port, persist, physical) {
    if (physical === undefined || physical === null) {
      throw new Error("real physical mapping is required for account export");
    }
    if (kind === "native") {
      const db = new DatabaseSync(join(dataDir(label), "account.sqlite"));
      try {
        const storage = storageMod.sqliteStorage(db);
        const summary = storageMod.destinationSummary(storage);
        if (summary.namespace === null) throw new Error("source audit namespace missing");
        const transfer = storageMod.exportTransfer(storage, summary.namespace, {
          confirmation: storageMod.FIXTURE_STOP_CONFIRMATION,
          rowsPerPart: 64,
          physical,
        });
        return { namespace: summary.namespace, ...transfer };
      } finally {
        db.close();
      }
    }
    const maint = await startWorkersMaintenance(`export-${label}`, port, persist);
    try {
      const info = await maintenanceCall(port, "info", {});
      if (info.summary.namespace === null) throw new Error("source audit namespace missing");
      const transfer = await maintenanceCall(port, "export", {
        namespace: info.summary.namespace,
        confirmation: storageMod.FIXTURE_STOP_CONFIRMATION,
        rowsPerPart: 64,
        physical,
      });
      return { namespace: info.summary.namespace, ...transfer };
    } finally {
      await stopProcess(maint);
    }
  }

  async function importAccount(kind, label, port, persist, transfer, restoreId, fault = false) {
    if (kind === "native") {
      mkdirSync(dataDir(label), { recursive: true });
      const db = new DatabaseSync(join(dataDir(label), "account.sqlite"));
      try {
        const storage = storageMod.sqliteStorage(db);
        const assembled = storageMod.validateTransfer(transfer.manifest, transfer.parts);
        if (fault) {
          storageMod.prepareEmptyDestination(storage, assembled.backup);
          db.exec("CREATE TRIGGER stage3b_fail_import BEFORE INSERT ON authz_log WHEN NEW.version = 2 BEGIN SELECT RAISE(ABORT, 'injected transfer failure'); END");
          let threw = false;
          try {
            storageMod.importValidatedParts(
              storage,
              transfer.namespace,
              transfer.manifest,
              transfer.parts,
              storageMod.FIXTURE_STOP_CONFIRMATION,
            );
          } catch (error) {
            threw = /injected transfer failure/.test(String(error));
          } finally {
            db.exec("DROP TRIGGER IF EXISTS stage3b_fail_import");
          }
          if (!threw) throw new Error("native injected import failure was not observed");
          const afterFault = storageMod.destinationSummary(storage);
          if (afterFault.logRows !== 0 || afterFault.namespace !== null) {
            throw new Error("native failed import was not rolled back");
          }
        }
        storageMod.prepareEmptyDestination(storage, assembled.backup);
        storageMod.importValidatedParts(
          storage,
          transfer.namespace,
          transfer.manifest,
          transfer.parts,
          storageMod.FIXTURE_STOP_CONFIRMATION,
        );
        return storageMod.destinationSummary(storage);
      } finally {
        db.close();
      }
    }
    const maint = await startWorkersMaintenance(`import-${label}`, port, persist);
    try {
      if (fault) {
        let threw = false;
        try {
          await maintenanceCall(port, "import-fault", {
            namespace: transfer.namespace,
            manifest: transfer.manifest,
            parts: transfer.parts,
            confirmation: storageMod.FIXTURE_STOP_CONFIRMATION,
            failVersion: 2,
          });
        } catch (error) {
          threw = /injected transfer failure/.test(String(error));
        }
        if (!threw) throw new Error("Workers injected import failure was not observed");
        const afterFault = await maintenanceCall(port, "summary", {});
        if (afterFault.logRows !== 0 || afterFault.namespace !== null) {
          throw new Error("Workers failed import was not rolled back");
        }
      }
      const result = await maintenanceCall(port, "import", {
        namespace: transfer.namespace,
        manifest: transfer.manifest,
        parts: transfer.parts,
        confirmation: storageMod.FIXTURE_STOP_CONFIRMATION,
      });
      return result.summary;
    } finally {
      await stopProcess(maint);
    }
  }

  async function uploadStageThroughTicket(client, admin, localPath, stagePath, bucket, content) {
    const putTicket = await client.sql(
      admin,
      `PUT file://${localPath} ${stagePath} AUTO_COMPRESS=FALSE`,
      { client: "CLI" },
    );
    if (putTicket.status !== 200 || typeof putTicket.body?.transfer?.url !== "string") {
      throw new Error(`PUT stage ticket failed: ${putTicket.status} ${JSON.stringify(putTicket.body)}`);
    }
    const uploadUrl = putTicket.body.transfer.url;
    const uploaded = await fetch(uploadUrl, {
      method: putTicket.body.transfer.method ?? "PUT",
      body: content,
      headers: putTicket.body.transfer.overwrite === true ? {} : { "if-none-match": "*" },
    });
    if (!uploaded.ok) {
      const text = await uploaded.text().catch(() => "");
      throw new Error(`stage upload failed: ${uploaded.status} ${text.slice(0, 200)}`);
    }
    await uploaded.body?.cancel().catch(() => {});
    const key = stageKeyFromUploadUrl(uploadUrl, bucket);
    return { key, content, sha256: sha256Hex(Buffer.from(content)) };
  }

  async function scenarioSource(client) {
    const admin = await client.session("ADMIN");
    const suffix = `${target}${runId}`.toUpperCase();
    const userName = `U_${suffix}`;
    const userPasswordless = userName;
    await client.run(
      admin,
      "USE ROLE ACCOUNTADMIN",
      "USE SECONDARY ROLES NONE",
      "GRANT MONITOR USAGE ON ACCOUNT TO ROLE ACCOUNTADMIN",
      `CREATE WAREHOUSE ${whName}`,
      `USE WAREHOUSE ${whName}`,
      `CREATE DATABASE ${dbName}`,
      `CREATE SCHEMA ${dbName}.S`,
      `USE SCHEMA ${dbName}.S`,
      `CREATE ROLE R3B04_R`,
      `GRANT USAGE ON WAREHOUSE ${whName} TO ROLE R3B04_R`,
      `GRANT USAGE ON DATABASE ${dbName} TO ROLE R3B04_R`,
      `GRANT USAGE ON SCHEMA ${dbName}.S TO ROLE R3B04_R`,
      `GRANT CREATE TABLE ON SCHEMA ${dbName}.S TO ROLE R3B04_R`,
    );
    const createdUser = await client.request("/v1/dev/users", {
      method: "POST",
      headers: { authorization: `Bearer ${admin}` },
      body: JSON.stringify({ name: userPasswordless, default_role: "R3B04_R", no_secondary_roles: true }),
    });
    if (createdUser.status !== 201) {
      throw new Error(`create user failed: ${createdUser.status} ${await createdUser.text()}`);
    }
    await client.run(admin, `GRANT ROLE R3B04_R TO USER ${userPasswordless}`);
    const user = await client.session(userPasswordless);
    await client.run(
      user,
      "USE ROLE R3B04_R",
      `USE WAREHOUSE ${whName}`,
      `USE SCHEMA ${dbName}.S`,
    );

    const op = uuid7();
    const first = await client.sql(admin, "CREATE ROLE RESTORED_OP_ROLE", { operationId: op });
    if (first.status !== 200) throw new Error(`create role op: ${first.status} ${JSON.stringify(first.body)}`);
    const resend = await client.sql(admin, "CREATE ROLE RESTORED_OP_ROLE", { operationId: op });
    const conflict = await client.sql(admin, "CREATE ROLE CONFLICT_ROLE", { operationId: op });
    const firstResult = normalizeOperationResult(first);
    const warehouseId = typeof firstResult.warehouseId === "string" && /^[0-9a-f]{32}$/.test(firstResult.warehouseId)
      ? firstResult.warehouseId
      : null;
    c.check(
      `${target}: source warehouse object ID has the fixed format`,
      warehouseId !== null,
      warehouseId === null ? "mismatch: warehouseId" : undefined,
    );
    const expectedOperation = fixedCreateRoleResult({
      role: "RESTORED_OP_ROLE",
      operation: op,
      warehouse: whName,
      warehouseId,
    });
    const firstJudgment = judgeOperationResult(firstResult, expectedOperation);
    c.check(
      `${target}: source operation original result is fixed`,
      firstJudgment.ok,
      mismatchDetail(firstJudgment),
    );
    const resendJudgment = judgeOperationResult(normalizeOperationResult(resend), expectedOperation);
    c.check(
      `${target}: source operation resend returns fixed original result`,
      resendJudgment.ok,
      mismatchDetail(resendJudgment),
    );
    const conflictJudgment = judgeOperationConflict(conflict);
    c.check(
      `${target}: source conflicting operation ID rejected`,
      conflictJudgment.ok,
      mismatchDetail(conflictJudgment),
    );
    const grantsSource = (await client.ok(admin, "SHOW GRANTS TO ROLE R3B04_R")).rows;

    const deniedUser = await client.sql(user, "CREATE ROLE denied_role");
    const deniedJudgment = judgeDenied(deniedUser);
    c.check(
      `${target}: source denial is the fixed refusal`,
      deniedJudgment.ok,
      mismatchDetail(deniedJudgment),
    );
    const readUser = await client.sql(user, "SELECT 1 AS n");
    const readJudgment = judgeAllowedRead(readUser);
    c.check(
      `${target}: source allowed read has the fixed row`,
      readJudgment.ok,
      mismatchDetail(readJudgment),
    );

    // Row 2 objects with real physical history, Stream diff and WAP candidate.
    await client.run(
      admin,
      "CREATE TABLE base_t (id BIGINT, v VARCHAR)",
      "INSERT INTO base_t VALUES (1, 'one'), (2, 'two')",
      "CREATE TABLE src2 (id BIGINT, v VARCHAR)",
    );
    const firstInsertOp = uuid7();
    const firstInsert = await client.sql(admin, "INSERT INTO src2 VALUES (1, 'one')", {
      operationId: firstInsertOp,
    });
    const secondInsert = await client.sql(admin, "INSERT INTO src2 VALUES (2, 'two')");
    if (
      firstInsert.status !== 200 ||
      secondInsert.status !== 200 ||
      typeof firstInsert.queryId !== "string" ||
      !UUID_PATTERN.test(firstInsert.queryId)
    ) {
      throw new Error(`insert src2 failed: ${firstInsert.status}/${secondInsert.status}`);
    }
    await client.run(admin, `CREATE TABLE clone_t CLONE src2 AT(STATEMENT => '${firstInsert.queryId}')`);
    await client.run(admin, "CREATE STREAM stream_src ON TABLE src2");
    await client.run(admin, "INSERT INTO src2 VALUES (3, 'three')");
    const streamHasDataSource = await client.ok(
      admin,
      "SELECT SYSTEM$STREAM_HAS_DATA('STREAM_SRC') AS has_data",
    );
    const streamDiffSource = await client.ok(
      admin,
      "SELECT id, v, METADATA$ACTION, METADATA$ISUPDATE FROM stream_src ORDER BY id",
    );
    const timeTravelSource = await client.ok(
      admin,
      `SELECT id FROM src2 AT(STATEMENT => '${secondInsert.queryId}') ORDER BY id`,
    );
    await client.run(
      admin,
      "CREATE TABLE wap_t (id BIGINT, v VARCHAR)",
      "INSERT INTO wap_t VALUES (1, 'one')",
    );
    const wapOp = uuid7();
    const wapWrite = await client.sql(
      admin,
      "WRITE WAP batch1 AS INSERT INTO wap_t VALUES (2, 'two')",
      { operationId: wapOp },
    );
    if (wapWrite.status !== 200) throw new Error(`write WAP failed: ${wapWrite.status} ${JSON.stringify(wapWrite.body)}`);
    const wapsSource = await client.ok(admin, "SHOW WAPS ON wap_t");
    const wapRowsSource = await client.ok(admin, "SELECT id FROM wap_t ORDER BY id");

    // Row 3 stages in dedicated stage buckets, Pipe input and Task definition.
    const externalContent = "1,external\n";
    const externalKey = `${prefix}/external/data.csv`;
    const externalFile = {
      name: "external",
      key: externalKey,
      content: externalContent,
      sha256: sha256Hex(Buffer.from(externalContent)),
    };
    await client.run(
      admin,
      "CREATE STAGE INT_ST",
      `CREATE STAGE EXT_ST URL='s3://${stageBuckets.source}/${prefix}/external/' CREDENTIALS=(AWS_KEY_ID='${S3_ACCESS}' AWS_SECRET_KEY='${S3_SECRET}')`,
    );
    await putObject(s3, stageBuckets.source, externalKey, externalContent);
    const internalUpload = await uploadStageThroughTicket(
      client,
      admin,
      "/tmp/data.csv",
      "@INT_ST/in/",
      stageBuckets.source,
      "1,internal\n",
    );
    const internalFile = { name: "internal", ...internalUpload };
    const listExternalSource = await client.ok(admin, "LIST @EXT_ST");
    const listInternalSource = await client.ok(admin, "LIST @INT_ST");
    await client.run(admin, "CREATE TABLE pipe_dst (id BIGINT, v VARCHAR)", "CREATE STAGE pipe_stage");
    const pipeUpload = await uploadStageThroughTicket(
      client,
      admin,
      "/tmp/pipe.csv",
      "@PIPE_STAGE/in/",
      stageBuckets.source,
      "7,pipe\n",
    );
    const pipeFile = { name: "pipe", ...pipeUpload };
    const listPipeSource = await client.ok(admin, "LIST @PIPE_STAGE");
    await client.run(
      admin,
      "CREATE PIPE p1 AUTO_INGEST=TRUE AS COPY INTO pipe_dst FROM @pipe_stage/in/",
      "ALTER PIPE p1 SET PIPE_EXECUTION_PAUSED=TRUE",
      "CREATE TABLE task_dst (n BIGINT)",
      `CREATE TASK t1 WAREHOUSE = ${whName} SCHEDULE = '1 MINUTES' AS INSERT INTO task_dst VALUES (1)`,
    );
    const pipesSource = (await client.ok(admin, "SHOW PIPES")).rows;

    // Row 4 ML/AI.
    await client.run(
      admin,
      "GRANT CREATE AI MODEL ON ACCOUNT TO ROLE ACCOUNTADMIN",
      "CREATE TABLE class_samples (f1 DOUBLE, f2 DOUBLE, label NUMBER(38,0))",
      `INSERT INTO class_samples VALUES
        (0.1,0.2,0),(0.2,0.1,0),(0.3,0.4,0),(0.4,0.3,0),(0.5,0.6,0),(0.6,0.5,0),
        (0.7,0.8,0),(0.8,0.7,0),(0.9,1.0,0),(1.0,0.9,0),(1.1,1.2,0),(1.2,1.1,0),
        (1.3,1.4,0),(1.4,1.3,0),(1.5,1.6,0),(1.6,1.5,0),
        (2.1,2.2,1),(2.2,2.1,1),(2.3,2.4,1),(2.4,2.3,1),(2.5,2.6,1),(2.6,2.5,1),
        (2.7,2.8,1),(2.8,2.7,1),(2.9,3.0,1),(3.0,2.9,1),(3.1,3.2,1),(3.2,3.1,1),
        (3.3,3.4,1),(3.4,3.3,1),(3.5,3.6,1),(3.6,3.5,1)`,
      `CREATE ML MODEL classifier TYPE = CLASSIFICATION AS SELECT f1, f2, label FROM class_samples`,
    );
    const mlModelsSource = (await client.ok(admin, `SHOW ML MODELS IN SCHEMA ${dbName}.S`)).rows;
    const inferenceSource = await client.sql(
      admin,
      `SELECT * FROM TABLE(CLASSIFICATION(${dbName}.S.CLASSIFIER, '[1.0,2.0]'))`,
    );
    if (inferenceSource.status !== 200) {
      throw new Error(`source ML inference failed: ${inferenceSource.status} ${JSON.stringify(inferenceSource.body)}`);
    }
    await client.run(
      admin,
      `CREATE AI MODEL MY_AI MODEL_NAME = '${aiModel}' PURPOSES = (COMPLETE)`,
      "ALTER ACCOUNT SET AI_ENABLED = TRUE",
      "ALTER ACCOUNT SET AI_DATA_SCOPE = 'MASKED_DATA'",
    );
    const aiFirst = await client.sql(admin, "SELECT AI_COMPLETE('MY_AI', 'synthetic one') AS answer");
    const aiSecond = await client.sql(admin, "SELECT AI_COMPLETE('MY_AI', 'synthetic two') AS answer");
    if (aiFirst.status !== 200 || aiSecond.status !== 200) {
      throw new Error(`source AI setup calls failed: first=${aiFirst.status} second=${aiSecond.status}`);
    }
    const aiSendsBeforeThird = mock.state.requests;
    const aiThird = await client.sql(admin, "SELECT AI_COMPLETE('MY_AI', 'synthetic three') AS answer");
    const aiThirdJudgment = judgeAiBudgetDenial(aiThird, aiSendsBeforeThird, mock.state.requests);
    c.check(
      `${target}: source AI daily budget rejection is specific and unsent`,
      aiThirdJudgment.ok,
      mismatchDetail(aiThirdJudgment),
    );
    const aiStatesSource = aiHistoryOf(
      await client.sql(admin, "SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.AI_USAGE_HISTORY"),
    );
    const auditExpected = {
      QUERY_ID: firstInsert.queryId,
      OPERATION_ID: firstInsertOp,
      ROUTE: "SQL",
      EXECUTION_STATUS: "SUCCESS",
    };
    let auditRecord = { status: 0, columns: [], rows: [] };
    for (let attempt = 0; attempt < 60; attempt++) {
      auditRecord = await client.sql(admin, auditRecordSql(firstInsert.queryId));
      if (auditRecord.status === 200 && (auditRecord.rows ?? []).length > 0) break;
      await sleep(250);
    }
    const auditJudgment = judgeAuditRecord(auditRecord, auditExpected);
    c.check(
      `${target}: source audit four fields are fixed`,
      auditJudgment.ok,
      mismatchDetail(auditJudgment),
    );
    const objectsSource = await client.ok(admin, `SHOW TABLES IN SCHEMA ${dbName}.S`);
    const tableJudgment = judgeTableNames(objectsSource);
    c.check(
      `${target}: source table name set is fixed`,
      tableJudgment.ok,
      mismatchDetail(tableJudgment),
    );
    await client.ok(admin, `ALTER WAREHOUSE ${whName} SUSPEND`);
    return {
      admin,
      user,
      userName,
      op,
      expectedOperation,
      auditExpected,
      firstInsertId: firstInsert.queryId,
      secondInsertId: secondInsert.queryId,
      timeTravelRows: timeTravelSource.rows ?? [],
      streamHasDataSource: { rows: streamHasDataSource.rows ?? [] },
      streamDiffRows: streamDiffSource.rows ?? [],
      wapOp,
      wapRowsSource: wapRowsSource.rows ?? [],
      wapsSource: wapsSource.rows ?? [],
      grantsSource,
      externalFile,
      internalFile,
      pipeFile,
      listExternalSource,
      listInternalSource,
      listPipeSource,
      externalNamesSource: (listExternalSource.rows ?? []).map((row) => String(row[0])),
      internalNamesSource: (listInternalSource.rows ?? []).map((row) => String(row[0])),
      pipeNamesSource: (listPipeSource.rows ?? []).map((row) => String(row[0])),
      pipesSource,
      mlModelsSource,
      inferenceRowsSource: inferenceSource.rows ?? [],
      aiStatesSource,
    };
  }

  async function verifyResume(client, admin, port) {
    async function triggerWorkersTick() {
      const res = await fetch(`http://127.0.0.1:${port}/__scheduled?cron=*+*+*+*+*`);
      if (!res.ok) throw new Error(`scheduled trigger failed: ${res.status}`);
      await res.body?.cancel().catch(() => {});
    }
    async function queryRows(statement) {
      const result = await client.sql(admin, statement);
      if (result.status !== 200) {
        throw new Error(`resume check query failed: ${statement}: ${result.status} ${JSON.stringify(result.body)}`);
      }
      return result.rows ?? [];
    }
    if (target === "workers") await triggerWorkersTick();
    await sleep(target === "workers" ? 1000 : 1500);
    const pausedTask = await queryRows("SELECT COUNT(*) AS n FROM task_dst");
    const pausedPipe = await queryRows("SELECT COUNT(*) AS n FROM pipe_dst");
    c.check(
      `${target}: paused Task/Pipe execute zero work`,
      Number(pausedTask[0]?.[0]) === 0 && Number(pausedPipe[0]?.[0]) === 0,
      `task=${JSON.stringify(pausedTask)} pipe=${JSON.stringify(pausedPipe)}`,
    );
    await client.run(
      admin,
      "ALTER PIPE p1 SET PIPE_EXECUTION_PAUSED = FALSE",
      "ALTER TASK t1 RESUME",
    );
    const deadline = Date.now() + 20_000;
    let taskRows;
    let pipeRows;
    for (;;) {
      const task = await queryRows("SELECT n FROM task_dst ORDER BY n");
      const pipe = await queryRows("SELECT id, v FROM pipe_dst ORDER BY id");
      if (task.length >= 1 && pipe.length >= 1) {
        taskRows = task;
        pipeRows = pipe;
        break;
      }
      if (target === "workers") await triggerWorkersTick();
      if (Date.now() > deadline) {
        throw new Error(`resumed Task/Pipe did not execute: task=${JSON.stringify(task)} pipe=${JSON.stringify(pipe)}`);
      }
      await sleep(target === "workers" ? 400 : 600);
    }
    c.check(
      `${target}: resumed Task executes once`,
      taskRows.length === 1 && String(taskRows[0]?.[0]) === "1",
      JSON.stringify(taskRows),
    );
    c.check(
      `${target}: resumed Pipe ingests staged file once`,
      pipeRows.length === 1 &&
        String(pipeRows[0]?.[0]) === "7" &&
        String(pipeRows[0]?.[1]) === "pipe",
      JSON.stringify(pipeRows),
    );
    if (target === "workers") {
      await triggerWorkersTick();
      await sleep(700);
      await triggerWorkersTick();
      await sleep(700);
    } else {
      await sleep(1500);
    }
    const taskAgain = await queryRows("SELECT n FROM task_dst ORDER BY n");
    const pipeAgain = await queryRows("SELECT id, v FROM pipe_dst ORDER BY id");
    c.check(
      `${target}: repeated ticks after resume do not duplicate Task/Pipe`,
      JSON.stringify(taskAgain) === JSON.stringify(taskRows) &&
        JSON.stringify(pipeAgain) === JSON.stringify(pipeRows),
      `task=${JSON.stringify(taskAgain)} pipe=${JSON.stringify(pipeAgain)}`,
    );
    await client.run(
      admin,
      "ALTER PIPE p1 SET PIPE_EXECUTION_PAUSED = TRUE",
      "ALTER TASK t1 SUSPEND",
    );
    return { taskRows, pipeRows };
  }

  async function verifyDestination(client, facts, options = {}) {
    const { oldToken, isThird = false, expected, port } = options;
    const oldSession = await client.request("/v1/session", {
      method: "GET",
      headers: { authorization: `Bearer ${oldToken}` },
    });
    c.check(
      `${target}: old session rejected (${isThird ? "third" : "destination"})`,
      oldSession.status === 404 || oldSession.status === 401,
      oldSession.status,
    );
    const admin = await client.session("ADMIN");
    const user = await client.session(facts.userName);
    await client.run(
      admin,
      "USE ROLE ACCOUNTADMIN",
      "USE SECONDARY ROLES NONE",
      `USE WAREHOUSE ${whName}`,
      `USE DATABASE ${dbName}`,
      `USE SCHEMA ${dbName}.S`,
    );
    await client.run(
      user,
      "USE ROLE R3B04_R",
      "USE SECONDARY ROLES NONE",
      `USE WAREHOUSE ${whName}`,
      `USE DATABASE ${dbName}`,
      `USE SCHEMA ${dbName}.S`,
    );

    const opRow = await client.sql(admin, `SHOW OPERATIONS ID = '${facts.op}'`);
    c.check(
      `${target}: operation ledger restored`,
      opRow.status === 200 && JSON.stringify(opRow.rows ?? []).includes(facts.op),
      opRow.status,
    );
    const resend = await client.sql(admin, "CREATE ROLE RESTORED_OP_ROLE", { operationId: facts.op });
    const resendJudgment = judgeOperationResult(
      normalizeOperationResult(resend),
      facts.expectedOperation,
    );
    c.check(
      `${target}: same operation ID resend returns fixed original result`,
      resendJudgment.ok,
      mismatchDetail(resendJudgment),
    );
    const conflict = await client.sql(admin, "CREATE ROLE CONFLICT_ROLE", { operationId: facts.op });
    const conflictJudgment = judgeOperationConflict(conflict);
    c.check(
      `${target}: conflicting operation ID rejected`,
      conflictJudgment.ok,
      mismatchDetail(conflictJudgment),
    );

    const grants = await client.ok(admin, "SHOW GRANTS TO ROLE R3B04_R");
    c.check(
      `${target}: grants match`,
      JSON.stringify(grants.rows) === JSON.stringify(facts.grantsSource),
      `${JSON.stringify(grants.rows).slice(0, 300)} != ${JSON.stringify(facts.grantsSource).slice(0, 300)}`,
    );
    const objects = await client.ok(admin, `SHOW TABLES IN SCHEMA ${dbName}.S`);
    const tableJudgment = judgeTableNames(objects);
    c.check(
      `${target}: catalog table name set matches fixed set`,
      tableJudgment.ok,
      mismatchDetail(tableJudgment),
    );
    const denied = await client.sql(user, "CREATE ROLE denied_after_role");
    const deniedJudgment = judgeDenied(denied);
    c.check(
      `${target}: re-login denial matches fixed refusal`,
      deniedJudgment.ok,
      mismatchDetail(deniedJudgment),
    );
    const allowedRead = await client.sql(user, "SELECT 1 AS n");
    const allowedJudgment = judgeAllowedRead(allowedRead);
    c.check(
      `${target}: re-login read allowed with fixed row`,
      allowedJudgment.ok,
      mismatchDetail(allowedJudgment),
    );

    const oldHistory = await client.sql(admin, auditRecordSql(facts.firstInsertId));
    const auditJudgment = judgeAuditRecord(oldHistory, facts.auditExpected);
    c.check(
      `${target}: audit four fields restored`,
      auditJudgment.ok,
      mismatchDetail(auditJudgment),
    );

    const expectedWaps = isThird ? expected.waps : facts.wapsSource;
    const waps = await client.sql(admin, "SHOW WAPS ON wap_t");
    c.check(
      `${target}: WAP control state matches`,
      waps.status === 200 && JSON.stringify(waps.rows ?? []) === JSON.stringify(expectedWaps),
      `${JSON.stringify(waps.rows ?? [])} != ${JSON.stringify(expectedWaps)}`,
    );
    const expectedWapRows = isThird ? expected.wapRows : facts.wapRowsSource;
    const wapRows = await client.sql(admin, "SELECT id FROM wap_t ORDER BY id");
    c.check(
      `${target}: WAP rows match ${isThird ? "published" : "pre-publication"} state`,
      wapRows.status === 200 &&
        JSON.stringify(wapRows.rows ?? []) === JSON.stringify(expectedWapRows),
      `${JSON.stringify(wapRows.rows ?? [])} != ${JSON.stringify(expectedWapRows)}`,
    );

    const expectedPipes = isThird ? expected.pipes : facts.pipesSource;
    const pipes = await client.sql(admin, "SHOW PIPES");
    c.check(
      `${target}: paused Pipe definitions match`,
      pipes.status === 200 && JSON.stringify(pipes.rows ?? []) === JSON.stringify(expectedPipes),
      `${JSON.stringify(pipes.rows ?? [])} != ${JSON.stringify(expectedPipes)}`,
    );
    const taskDef = await client.sql(admin, "SHOW OPERATIONS LIKE 'CREATE TASK'");
    c.check(`${target}: Task definition operation retained`, taskDef.status === 200);

    const listExt = await client.sql(admin, "LIST @EXT_ST");
    c.check(
      `${target}: external stage reconnect with restored sealed credentials`,
      listExt.status === 200 &&
        JSON.stringify((listExt.rows ?? []).map((row) => String(row[0]))) ===
          JSON.stringify(facts.externalNamesSource),
      `${JSON.stringify(listExt.rows ?? [])} != ${JSON.stringify(facts.externalNamesSource)}`,
    );
    const extRead = await client.sql(admin, "SELECT $1 AS id, $2 AS txt FROM @EXT_ST/data.csv");
    c.check(
      `${target}: external stage reads original source bytes`,
      extRead.status === 200 && rowsText(extRead.rows) === JSON.stringify([["1", "external"]]),
      `${extRead.status} ${rowsText(extRead.rows)}`,
    );

    const listInt = await client.sql(admin, "LIST @INT_ST");
    c.check(
      `${target}: internal stage files separately restored`,
      listInt.status === 200 &&
        JSON.stringify((listInt.rows ?? []).map((row) => String(row[0]))) ===
          JSON.stringify(facts.internalNamesSource),
      `${JSON.stringify(listInt.rows ?? [])} != ${JSON.stringify(facts.internalNamesSource)}`,
    );
    const intRead = await client.sql(admin, "SELECT $1 AS id, $2 AS txt FROM @INT_ST/in/data.csv");
    c.check(
      `${target}: internal stage reads separately stored bytes`,
      intRead.status === 200 && rowsText(intRead.rows) === JSON.stringify([["1", "internal"]]),
      `${intRead.status} ${rowsText(intRead.rows)}`,
    );
    const listPipe = await client.sql(admin, "LIST @PIPE_STAGE");
    c.check(
      `${target}: Pipe stage files separately restored`,
      listPipe.status === 200 &&
        JSON.stringify((listPipe.rows ?? []).map((row) => String(row[0]))) ===
          JSON.stringify(facts.pipeNamesSource),
      `${JSON.stringify(listPipe.rows ?? [])} != ${JSON.stringify(facts.pipeNamesSource)}`,
    );
    const pipeRead = await client.sql(admin, "SELECT $1 AS id, $2 AS txt FROM @PIPE_STAGE/in/pipe.csv");
    c.check(
      `${target}: Pipe stage file reads separately stored bytes`,
      pipeRead.status === 200 && rowsText(pipeRead.rows) === JSON.stringify([["7", "pipe"]]),
      `${pipeRead.status} ${rowsText(pipeRead.rows)}`,
    );

    const mlModels = await client.sql(admin, `SHOW ML MODELS IN SCHEMA ${dbName}.S`);
    c.check(
      `${target}: ML model metadata restored`,
      mlModels.status === 200 && JSON.stringify(mlModels.rows ?? []).includes("CLASSIFIER"),
    );
    const aiModels = await client.sql(admin, "SHOW AI MODELS");
    c.check(
      `${target}: AI model metadata restored`,
      aiModels.status === 200 && JSON.stringify(aiModels.rows ?? []).includes("MY_AI"),
    );
    const expectedAi = isThird ? expected.aiStates : facts.aiStatesSource;
    const aiStates = aiHistoryOf(
      await client.sql(admin, "SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.AI_USAGE_HISTORY"),
    );
    c.check(
      `${target}: AI ledger usage/unsettled history restored`,
      aiStates.status === 200 &&
        expectedAi.status === 200 &&
        JSON.stringify(aiStates) === JSON.stringify(expectedAi),
      `dest ${aiStates.status} source ${expectedAi.status} ${JSON.stringify(aiStates.error ?? "")}`,
    );

    const timeTravel = await client.sql(
      admin,
      `SELECT id FROM src2 AT(STATEMENT => '${facts.secondInsertId}') ORDER BY id`,
    );
    c.check(
      `${target}: physical Time Travel rows restored`,
      timeTravel.status === 200 &&
        JSON.stringify(timeTravel.rows ?? []) === JSON.stringify(facts.timeTravelRows),
      `${timeTravel.status} ${JSON.stringify(timeTravel.rows ?? [])} ${timeTravel.body?.code ?? ""}`,
    );
    const streamData = await client.sql(admin, "SELECT SYSTEM$STREAM_HAS_DATA('STREAM_SRC') AS has_data");
    c.check(
      `${target}: physical Stream unconsumed diff present`,
      streamData.status === 200 &&
        JSON.stringify(streamData.rows ?? []) === JSON.stringify(facts.streamHasDataSource.rows),
      `${streamData.status} ${JSON.stringify(streamData.rows ?? [])} ${streamData.body?.code ?? ""}`,
    );
    const streamDiff = await client.sql(
      admin,
      "SELECT id, v, METADATA$ACTION, METADATA$ISUPDATE FROM stream_src ORDER BY id",
    );
    c.check(
      `${target}: physical Stream diff rows restored`,
      streamDiff.status === 200 &&
        JSON.stringify(streamDiff.rows ?? []) === JSON.stringify(facts.streamDiffRows),
      `${streamDiff.status} ${JSON.stringify(streamDiff.rows ?? [])} ${streamDiff.body?.code ?? ""}`,
    );
    const infer = await client.sql(
      admin,
      `SELECT * FROM TABLE(CLASSIFICATION(${dbName}.S.CLASSIFIER, '[1.0,2.0]'))`,
    );
    c.check(
      `${target}: physical ML inference after restore`,
      infer.status === 200 &&
        JSON.stringify(infer.rows ?? []) === JSON.stringify(facts.inferenceRowsSource),
      `${infer.status} ${JSON.stringify(infer.body ?? "").slice(0, 200)}`,
    );

    if (!isThird) {
      const retrain = await client.sql(admin, `ALTER ML MODEL ${dbName}.S.CLASSIFIER RETRAIN`);
      c.check(
        `${target}: ML dependency retrain after restore`,
        retrain.status === 200,
        `${retrain.status} ${retrain.body?.code ?? ""}`,
      );
      const inferAfterRetrain = await client.sql(
        admin,
        `SELECT * FROM TABLE(CLASSIFICATION(${dbName}.S.CLASSIFIER, '[1.0,2.0]'))`,
      );
      c.check(
        `${target}: physical ML inference after retrain`,
        inferAfterRetrain.status === 200 &&
          JSON.stringify(inferAfterRetrain.rows ?? []) === JSON.stringify(facts.inferenceRowsSource),
        `${inferAfterRetrain.status} ${JSON.stringify(inferAfterRetrain.body ?? "").slice(0, 200)}`,
      );

      const before = mock.state.requests;
      const deniedAi = await client.sql(admin, "SELECT AI_COMPLETE('MY_AI', 'blocked after restore') AS answer");
      const aiJudgment = judgeAiBudgetDenial(deniedAi, before, mock.state.requests);
      c.check(
        `${target}: destination AI budget zero rejects with RESOURCE_LIMIT_EXCEEDED without send`,
        aiJudgment.ok,
        mismatchDetail(aiJudgment),
      );

      const auditWap = await client.sql(admin, "AUDIT WAP batch1 ON wap_t EXPECT ROWS = 2");
      c.check(
        `${target}: physical WAP audit after restore`,
        auditWap.status === 200,
        `${auditWap.status} ${auditWap.body?.code ?? ""}`,
      );
      if (auditWap.status === 200) {
        const publishWap = await client.sql(admin, "PUBLISH WAP batch1 ON wap_t");
        c.check(
          `${target}: physical WAP publish after restore`,
          publishWap.status === 200,
          `${publishWap.status} ${publishWap.body?.code ?? ""}`,
        );
        if (publishWap.status === 200) {
          const publishedWaps = await client.sql(admin, "SHOW WAPS ON wap_t");
          const publishedRows = await client.sql(admin, "SELECT id FROM wap_t ORDER BY id");
          c.check(
            `${target}: WAP published state matches`,
            publishedWaps.status === 200 &&
              JSON.stringify(publishedWaps.rows ?? []) === JSON.stringify([["BATCH1", "PUBLISHED"]]),
            `${publishedWaps.status} ${JSON.stringify(publishedWaps.rows ?? [])}`,
          );
          c.check(
            `${target}: WAP published rows visible`,
            publishedRows.status === 200 &&
              rowsText(publishedRows.rows) === JSON.stringify([["1"], ["2"]]),
            `${publishedRows.status} ${rowsText(publishedRows.rows)}`,
          );
        } else {
          c.check(`${target}: WAP published state matches`, false, "publish failed");
          c.check(`${target}: WAP published rows visible`, false, "publish failed");
        }
      } else {
        c.check(`${target}: physical WAP publish after restore`, false, "audit failed");
        c.check(`${target}: WAP published state matches`, false, "audit failed");
        c.check(`${target}: WAP published rows visible`, false, "audit failed");
      }

      const { taskRows, pipeRows } = await verifyResume(client, admin, port);
      const aiStatesAfter = aiHistoryOf(
        await client.sql(admin, "SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.AI_USAGE_HISTORY"),
      );
      const wapsAfter = await client.sql(admin, "SHOW WAPS ON wap_t");
      const wapRowsAfter = await client.sql(admin, "SELECT id FROM wap_t ORDER BY id");
      const pipesAfter = await client.sql(admin, "SHOW PIPES");
      return {
        admin,
        user,
        aiStates: aiStatesAfter,
        waps: wapsAfter.rows ?? [],
        wapRows: wapRowsAfter.rows ?? [],
        pipes: pipesAfter.rows ?? [],
        taskRows,
        pipeRows,
      };
    }

    const taskRows = await client.sql(admin, "SELECT n FROM task_dst ORDER BY n");
    const pipeRows = await client.sql(admin, "SELECT id, v FROM pipe_dst ORDER BY id");
    c.check(
      `${target}: resumed Task rows preserved on second transfer`,
      taskRows.status === 200 &&
        JSON.stringify(taskRows.rows ?? []) === JSON.stringify(expected.taskRows),
      `${JSON.stringify(taskRows.rows ?? [])} != ${JSON.stringify(expected.taskRows)}`,
    );
    c.check(
      `${target}: resumed Pipe rows preserved on second transfer`,
      pipeRows.status === 200 &&
        JSON.stringify(pipeRows.rows ?? []) === JSON.stringify(expected.pipeRows),
      `${JSON.stringify(pipeRows.rows ?? [])} != ${JSON.stringify(expected.pipeRows)}`,
    );
    return { admin, user };
  }

  async function assertMappingManifest(exported, mapping, label) {
    const mappingJudgment = judgeTransferMapping(exported, mapping);
    c.check(
      `${target}: ${label} import manifest carries real physical mapping`,
      mappingJudgment.ok,
      mismatchDetail(mappingJudgment),
    );
    const exportText = JSON.stringify(exported);
    c.check(
      `${target}: ${label} transfer excludes stage, S3 and AI credentials`,
      ![S3_ACCESS, S3_SECRET, stageKey, aiToken].some((secret) => exportText.includes(secret)),
    );
  }

  async function checkRetained(label, client, bucket, saved) {
    let ok = true;
    let detail;
    try {
      await assertObjectsRetained(client, bucket, saved);
    } catch (error) {
      ok = false;
      detail = error instanceof Error ? error.message : String(error);
    }
    c.check(`${target}: ${label} source files retained`, ok, detail);
  }

  async function checkSeparateStageBucket(label, client, bucket, saved) {
    let present = ["<error>"];
    try {
      present = await assertObjectsAbsent(client, bucket, saved);
    } catch (error) {
      c.check(`${target}: ${label} stage bucket is separate from table objects`, false, String(error));
      return;
    }
    c.check(
      `${target}: ${label} stage bucket is separate from table objects`,
      present.length === 0,
      `unexpected keys: ${JSON.stringify(present)}`,
    );
  }

  // ---- Native target ----
  if (target === "native") {
    for (const bucket of Object.values(stageBuckets)) await createDedicatedBucket(s3, bucket);
    await catalog.createWarehouse(names.source);
    let engine = await startEngine("source", names.source);
    let edge = await startNative("source", ports.nativeSource, stageBuckets.source, engine.url, "2");
    const sourceClient = makeClient(`http://127.0.0.1:${ports.nativeSource}`);
    const facts = await scenarioSource(sourceClient);
    await sleep(6500);
    await stopProcess(edge);
    await stopProcess(engine.proc);

    const sourceDbHandle = new DatabaseSync(join(dataDir("source"), "account.sqlite"));
    const sourceDigestBefore = storageMod.destinationSummary(storageMod.sqliteStorage(sourceDbHandle));
    sourceDbHandle.close();

    const sourceStageBackups = await backupStageFiles(
      s3,
      target,
      "source",
      stageBuckets.source,
      [facts.internalFile, facts.pipeFile, facts.externalFile],
    );
    const replicatedFiles = sourceStageBackups.filter((file) => file.name !== "external");
    const sourceExternal = sourceStageBackups.find((file) => file.name === "external");

    const mapping = assertCatalogMapping(
      await catalog.moveWarehouse(names.source, names.destination),
      names.destination,
    );
    c.check(
      "native: real catalog mapping returned for first move",
      mapping.bucket === names.destination &&
        Object.keys(mapping.tables).length > 0 &&
        Object.keys(mapping.uuids).length > 0,
    );
    await checkRetained("first move", s3, stageBuckets.source, sourceStageBackups);
    if (sourceExternal !== undefined) {
      await checkRetained("external source", s3, stageBuckets.source, [sourceExternal]);
    }
    await checkSeparateStageBucket("first move destination", s3, stageBuckets.destination, replicatedFiles);

    const exported = await exportAccount(
      "native",
      "source",
      ports.nativeSource,
      dataDir("source"),
      mapping,
    );
    await assertMappingManifest(exported, mapping, "first");
    const replaced = await importAccount(
      "native",
      "destination",
      ports.nativeDestination,
      dataDir("destination"),
      exported,
      restoreIdDest,
      true,
    );
    c.check(
      "native: faulted first import rolled back then retried",
      replaced.logRows > 0 && replaced.namespace === exported.namespace,
    );
    engine = await startEngine("destination", names.destination);
    await restoreStageFiles(s3, target, "destination", stageBuckets.destination, replicatedFiles);
    edge = await startNative(
      "destination",
      ports.nativeDestination,
      stageBuckets.destination,
      engine.url,
      "0",
      restoreIdDest,
      true,
    );
    const destClient = makeClient(`http://127.0.0.1:${ports.nativeDestination}`);
    const destObserved = await verifyDestination(destClient, facts, {
      oldToken: facts.admin,
      port: ports.nativeDestination,
    });
    const destNewOp = uuid7();
    const destExpectedOperation = fixedCreateRoleResult({
      role: "RE_TRANSFER_ROLE",
      operation: destNewOp,
      warehouse: whName,
      warehouseId: facts.expectedOperation.warehouseId,
    });
    const destRole = await destClient.sql(destObserved.admin, "CREATE ROLE RE_TRANSFER_ROLE", {
      operationId: destNewOp,
    });
    const destRoleJudgment = judgeOperationResult(
      normalizeOperationResult(destRole),
      destExpectedOperation,
    );
    c.check(
      "native: destination write before re-transfer succeeds with fixed result",
      destRoleJudgment.ok,
      mismatchDetail(destRoleJudgment),
    );
    await sleep(6500);
    await stopProcess(edge);
    await stopProcess(engine.proc);

    const destStageBackups = await backupStageFiles(
      s3,
      target,
      "destination",
      stageBuckets.destination,
      replicatedFiles.map((file) => {
        const live = facts[file.name === "internal" ? "internalFile" : "pipeFile"];
        return { name: file.name, key: file.key, content: live.content, sha256: live.sha256 };
      }),
    );
    const mapping2 = assertCatalogMapping(
      await catalog.moveWarehouse(names.destination, names.third),
      names.third,
    );
    c.check(
      "native: real catalog mapping returned for second move",
      mapping2.bucket === names.third &&
        Object.keys(mapping2.tables).length > 0 &&
        Object.keys(mapping2.uuids).length > 0,
    );
    await checkRetained("second move", s3, stageBuckets.destination, destStageBackups);
    await checkSeparateStageBucket("second move third", s3, stageBuckets.third, destStageBackups);

    const second = await exportAccount(
      "native",
      "destination",
      ports.nativeDestination,
      dataDir("destination"),
      mapping2,
    );
    await assertMappingManifest(second, mapping2, "second");
    await importAccount(
      "native",
      "third",
      ports.nativeThird,
      dataDir("third"),
      second,
      restoreIdThird,
    );
    engine = await startEngine("third", names.third);
    await restoreStageFiles(s3, target, "third", stageBuckets.third, destStageBackups);
    edge = await startNative(
      "third",
      ports.nativeThird,
      stageBuckets.third,
      engine.url,
      "0",
      restoreIdThird,
      false,
    );
    const thirdClient = makeClient(`http://127.0.0.1:${ports.nativeThird}`);
    const oldThirdSource = await thirdClient.request("/v1/session", {
      method: "GET",
      headers: { authorization: `Bearer ${facts.admin}` },
    });
    c.check(
      "native: third destination invalidates old source session",
      oldThirdSource.status === 404 || oldThirdSource.status === 401,
    );
    const thirdObserved = await verifyDestination(thirdClient, facts, {
      oldToken: destObserved.admin,
      isThird: true,
      expected: destObserved,
      port: ports.nativeThird,
    });
    const thirdRole = await thirdClient.sql(thirdObserved.admin, "SHOW ROLES LIKE 'RE_TRANSFER_ROLE'");
    c.check(
      "native: second transfer (re-transfer) preserves destination writes",
      (thirdRole.rows ?? []).length === 1,
    );
    const destOpLedger = await thirdClient.sql(thirdObserved.admin, `SHOW OPERATIONS ID = '${destNewOp}'`);
    c.check(
      "native: re-transfer preserves destination operation ledger",
      destOpLedger.status === 200 && JSON.stringify(destOpLedger.rows ?? []).includes(destNewOp),
    );
    const destOpResend = await thirdClient.sql(thirdObserved.admin, "CREATE ROLE RE_TRANSFER_ROLE", {
      operationId: destNewOp,
    });
    const destOpResendJudgment = judgeOperationResult(
      normalizeOperationResult(destOpResend),
      destExpectedOperation,
    );
    c.check(
      "native: re-transfer resend of destination operation returns fixed original result",
      destOpResendJudgment.ok,
      mismatchDetail(destOpResendJudgment),
    );
    const destOpConflict = await thirdClient.sql(thirdObserved.admin, "CREATE ROLE RE_TRANSFER_CONFLICT", {
      operationId: destNewOp,
    });
    const destOpConflictJudgment = judgeOperationConflict(destOpConflict);
    c.check(
      "native: re-transfer rejects conflicting destination operation ID",
      destOpConflictJudgment.ok,
      mismatchDetail(destOpConflictJudgment),
    );
    await stopProcess(edge);
    await stopProcess(engine.proc);

    const afterSource = new DatabaseSync(join(dataDir("source"), "account.sqlite"));
    try {
      const summary = storageMod.destinationSummary(storageMod.sqliteStorage(afterSource));
      c.check(
        "native: source journal remains unchanged",
        summary.logRows === sourceDigestBefore.logRows &&
          summary.lastVersion === sourceDigestBefore.lastVersion,
      );
    } finally {
      afterSource.close();
    }
  }

  // ---- Workers target ----
  if (target === "workers") {
    for (const bucket of Object.values(stageBuckets)) await createDedicatedBucket(s3, bucket);
    await catalog.createWarehouse(names.source);
    let engine = await startEngine("source", names.source);
    let edge = await startWorkersNormal(
      "source",
      ports.workersSource,
      stageBuckets.source,
      engine.url,
      "2",
    );
    const sourceClient = makeClient(`http://127.0.0.1:${ports.workersSource}`);
    const facts = await scenarioSource(sourceClient);
    await sleep(6500);
    await stopProcess(edge);
    await stopProcess(engine.proc);

    const sourceStageBackups = await backupStageFiles(
      s3,
      target,
      "source",
      stageBuckets.source,
      [facts.internalFile, facts.pipeFile, facts.externalFile],
    );
    const replicatedFiles = sourceStageBackups.filter((file) => file.name !== "external");
    const sourceExternal = sourceStageBackups.find((file) => file.name === "external");

    const mapping = assertCatalogMapping(
      await catalog.moveWarehouse(names.source, names.destination),
      names.destination,
    );
    c.check(
      "workers: real catalog mapping returned for first move",
      mapping.bucket === names.destination &&
        Object.keys(mapping.tables).length > 0 &&
        Object.keys(mapping.uuids).length > 0,
    );
    await checkRetained("first move", s3, stageBuckets.source, sourceStageBackups);
    if (sourceExternal !== undefined) {
      await checkRetained("external source", s3, stageBuckets.source, [sourceExternal]);
    }
    await checkSeparateStageBucket("first move destination", s3, stageBuckets.destination, replicatedFiles);

    const exported = await exportAccount(
      "workers",
      "source",
      ports.maintenanceSource,
      persistDir("source"),
      mapping,
    );
    await assertMappingManifest(exported, mapping, "first");
    const replaced = await importAccount(
      "workers",
      "destination",
      ports.maintenanceDestination,
      persistDir("destination"),
      exported,
      restoreIdDest,
      true,
    );
    c.check(
      "workers: faulted first import rolled back then retried",
      replaced.logRows > 0 && replaced.namespace === exported.namespace,
    );
    engine = await startEngine("destination", names.destination);
    await restoreStageFiles(s3, target, "destination", stageBuckets.destination, replicatedFiles);
    edge = await startWorkersNormal(
      "destination",
      ports.workersDestination,
      stageBuckets.destination,
      engine.url,
      "0",
      restoreIdDest,
    );
    const destClient = makeClient(`http://127.0.0.1:${ports.workersDestination}`);
    const destObserved = await verifyDestination(destClient, facts, {
      oldToken: facts.admin,
      port: ports.workersDestination,
    });
    const destNewOp = uuid7();
    const destExpectedOperation = fixedCreateRoleResult({
      role: "RE_TRANSFER_ROLE",
      operation: destNewOp,
      warehouse: whName,
      warehouseId: facts.expectedOperation.warehouseId,
    });
    const destRole = await destClient.sql(destObserved.admin, "CREATE ROLE RE_TRANSFER_ROLE", {
      operationId: destNewOp,
    });
    const destRoleJudgment = judgeOperationResult(
      normalizeOperationResult(destRole),
      destExpectedOperation,
    );
    c.check(
      "workers: destination write before re-transfer succeeds with fixed result",
      destRoleJudgment.ok,
      mismatchDetail(destRoleJudgment),
    );
    await sleep(6500);
    await stopProcess(edge);
    await stopProcess(engine.proc);

    const destStageBackups = await backupStageFiles(
      s3,
      target,
      "destination",
      stageBuckets.destination,
      replicatedFiles.map((file) => {
        const live = facts[file.name === "internal" ? "internalFile" : "pipeFile"];
        return { name: file.name, key: file.key, content: live.content, sha256: live.sha256 };
      }),
    );
    const mapping2 = assertCatalogMapping(
      await catalog.moveWarehouse(names.destination, names.third),
      names.third,
    );
    c.check(
      "workers: real catalog mapping returned for second move",
      mapping2.bucket === names.third &&
        Object.keys(mapping2.tables).length > 0 &&
        Object.keys(mapping2.uuids).length > 0,
    );
    await checkRetained("second move", s3, stageBuckets.destination, destStageBackups);
    await checkSeparateStageBucket("second move third", s3, stageBuckets.third, destStageBackups);

    const second = await exportAccount(
      "workers",
      "destination",
      ports.maintenanceDestination,
      persistDir("destination"),
      mapping2,
    );
    await assertMappingManifest(second, mapping2, "second");
    await importAccount(
      "workers",
      "third",
      ports.maintenanceThird,
      persistDir("third"),
      second,
      restoreIdThird,
    );
    engine = await startEngine("third", names.third);
    await restoreStageFiles(s3, target, "third", stageBuckets.third, destStageBackups);
    edge = await startWorkersNormal(
      "third",
      ports.workersThird,
      stageBuckets.third,
      engine.url,
      "0",
      restoreIdThird,
    );
    const thirdClient = makeClient(`http://127.0.0.1:${ports.workersThird}`);
    const oldThirdSource = await thirdClient.request("/v1/session", {
      method: "GET",
      headers: { authorization: `Bearer ${facts.admin}` },
    });
    c.check(
      "workers: third destination invalidates old source session",
      oldThirdSource.status === 404 || oldThirdSource.status === 401,
    );
    const thirdObserved = await verifyDestination(thirdClient, facts, {
      oldToken: destObserved.admin,
      isThird: true,
      expected: destObserved,
      port: ports.workersThird,
    });
    const thirdRole = await thirdClient.sql(thirdObserved.admin, "SHOW ROLES LIKE 'RE_TRANSFER_ROLE'");
    c.check(
      "workers: second transfer (re-transfer) preserves destination writes",
      (thirdRole.rows ?? []).length === 1,
    );
    const destOpLedger = await thirdClient.sql(thirdObserved.admin, `SHOW OPERATIONS ID = '${destNewOp}'`);
    c.check(
      "workers: re-transfer preserves destination operation ledger",
      destOpLedger.status === 200 && JSON.stringify(destOpLedger.rows ?? []).includes(destNewOp),
    );
    const destOpResend = await thirdClient.sql(thirdObserved.admin, "CREATE ROLE RE_TRANSFER_ROLE", {
      operationId: destNewOp,
    });
    const destOpResendJudgment = judgeOperationResult(
      normalizeOperationResult(destOpResend),
      destExpectedOperation,
    );
    c.check(
      "workers: re-transfer resend of destination operation returns fixed original result",
      destOpResendJudgment.ok,
      mismatchDetail(destOpResendJudgment),
    );
    const destOpConflict = await thirdClient.sql(thirdObserved.admin, "CREATE ROLE RE_TRANSFER_CONFLICT", {
      operationId: destNewOp,
    });
    const destOpConflictJudgment = judgeOperationConflict(destOpConflict);
    c.check(
      "workers: re-transfer rejects conflicting destination operation ID",
      destOpConflictJudgment.ok,
      mismatchDetail(destOpConflictJudgment),
    );
    await stopProcess(edge);
    await stopProcess(engine.proc);
  }

  return c;
}

function isDirectExecution() {
  if (process.argv[1] === undefined) return false;
  try {
    return realpathSync(resolve(process.argv[1])) === realpathSync(fileURLToPath(import.meta.url));
  } catch {
    return false;
  }
}

if (isDirectExecution()) {
  main().catch((error) => {
    console.error(error instanceof Error ? error.stack ?? error.message : String(error));
    for (const child of [...processes]) {
      try {
        child.kill("SIGKILL");
      } catch {
        // ignore
      }
    }
    process.exit(1);
  });
}
