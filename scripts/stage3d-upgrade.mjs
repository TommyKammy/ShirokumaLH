#!/usr/bin/env node
// Stage 3D-03 local previous-version update verification harness.
//
// This is a local, loopback-only, synthetic-data harness for both the native
// Node edge and the Wrangler dev edge. It uses the fixed isolated local real
// engine endpoints (Lakekeeper http://localhost:38181/catalog and SeaweedFS
// http://localhost:38333, fixed local development values and warehouse
// "shirokuma"). It never reads .env/.dev.vars, never prints secrets and never
// touches production or external services.
//
// The previous source root is supplied with --previous. It must be a separate
// built 3C source root (node_modules, apps/edge/dist/node-server.mjs,
// apps/edge/wasm/core.wasm, apps/web/dist, sources, migrations and an
// executable target/debug/shirokuma-server present). The previous and current
// engine SHA-256 hashes and upgrade stages are recorded; identical binaries are
// allowed. For each target the harness:
//   1. starts the previous engine and edge and prepares real SQL synthetic
//      tables with the previous version;
//   2. stops the previous edge and engine and copies the stopped edge state
//      into a dedicated temporary cold-backup directory (checksum manifest and
//      logical snapshot);
//   3. starts the current engine and edge on the same state and verifies it;
//   4. resumes writes (added rows and a new role/grants);
//   5. restores the cold backup into an empty destination state directory and
//      starts the current edge there;
//   6. compares the resumed source with the restored backup, replays only the
//      added rows with MERGE twice and replays only the added role/grants, then
//      verifies no double application;
//   7. separately applies a real SQL UPDATE/DELETE mixture, confirms the same
//      add-only guard rejects it before replay and leaves the affected rows
//      unchanged;
//   8. drops only this run's synthetic database/warehouse and removes its own
//      processes and temporary directories.
//
// Physical Iceberg catalog/warehouse transfer is intentionally out of scope
// here; it is covered separately by the 3B restore verification.
import { spawn, spawnSync } from "node:child_process";
import { createHash, randomBytes } from "node:crypto";
import {
  accessSync,
  chmodSync,
  closeSync,
  constants,
  existsSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  openSync,
  readdirSync,
  readFileSync,
  readSync,
  realpathSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { createServer as createNetServer } from "node:net";
import { tmpdir } from "node:os";
import { basename, dirname, join, resolve, sep } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { tableFromIPC } from "../apps/edge/node_modules/apache-arrow/Arrow.node.mjs";

const MODULE_PATH = fileURLToPath(import.meta.url);
const ROOT = resolve(dirname(MODULE_PATH), "..");

export const ISOLATED_CATALOG_URI = "http://localhost:38181/catalog";
export const ISOLATED_S3_ENDPOINT = "http://localhost:38333";
export const ISOLATED_S3_REGION = "us-east-1";
export const ISOLATED_S3_ACCESS_KEY_ID = "shirokuma-dev";
export const ISOLATED_S3_SECRET_ACCESS_KEY = "shirokuma-dev-secret";
export const ISOLATED_WAREHOUSE = "shirokuma";
export const ENGINE_RELATIVE_PATH = "target/debug/shirokuma-server";
export const TARGETS = Object.freeze(["native", "workers"]);
export const SCHEMA_NAME = "S";
export const RESTORED_SUFFIX = "_RESTORED";
export const WORK_PREFIX = "shirokuma-3d-upgrade-";

export const TABLE_SPECS = Object.freeze([
  Object.freeze({
    name: "ORDERS",
    columns: Object.freeze(["ID", "REGION", "AMOUNT"]),
    ddl: "ID BIGINT, REGION VARCHAR, AMOUNT BIGINT",
    baseline: Object.freeze([
      Object.freeze([1, "east", 120]),
      Object.freeze([2, "west", 80]),
      Object.freeze([3, "north", 45]),
    ]),
    delta: Object.freeze([
      Object.freeze([101, "east", 30]),
      Object.freeze([102, "south", 65]),
    ]),
  }),
  Object.freeze({
    name: "CUSTOMERS",
    columns: Object.freeze(["ID", "LABEL"]),
    ddl: "ID BIGINT, LABEL VARCHAR",
    baseline: Object.freeze([
      Object.freeze([1, "alice"]),
      Object.freeze([2, "bob"]),
    ]),
    delta: Object.freeze([Object.freeze([101, "carol"])]),
  }),
]);

export class UsageError extends Error {
  constructor(message, exitCode = 2) {
    super(message);
    this.name = "UsageError";
    this.exitCode = exitCode;
  }
}

class StopTarget extends Error {}

export function redactSecrets(text, secrets = []) {
  let out = String(text);
  for (const secret of secrets) {
    if (typeof secret !== "string" || secret.length === 0) continue;
    out = out.split(secret).join("[redacted]");
  }
  return out.replace(/\b(Bearer\s+)[A-Za-z0-9._~+/=-]+/gi, "$1[redacted]");
}

export function assertSqlIdentifier(name, label = "identifier") {
  if (
    typeof name !== "string" ||
    name.length === 0 ||
    name.length > 120 ||
    !/^[A-Z][A-Z0-9_]*$/.test(name)
  ) {
    throw new Error(`${label} is not a safe synthetic SQL identifier`);
  }
  return name;
}

export function makeRunNames(target, now = Date.now(), suffix = randomBytes(3).toString("hex")) {
  if (target !== "native" && target !== "workers") {
    throw new Error(`unknown target: ${target}`);
  }
  if (!/^[0-9a-fA-F]{4,16}$/.test(suffix)) throw new Error("invalid run suffix");
  if (!Number.isSafeInteger(now) || now < 0) throw new Error("invalid run timestamp");
  const code = `${target === "native" ? "N" : "W"}${now.toString(36).toUpperCase()}${suffix.toUpperCase()}`;
  return {
    database: assertSqlIdentifier(`LH3D_D_${code}`, "database"),
    warehouse: assertSqlIdentifier(`LH3D_W_${code}`, "warehouse"),
    roleBase: assertSqlIdentifier(`LH3D_R_${code}`, "base role"),
    roleDelta: assertSqlIdentifier(`LH3D_RX_${code}`, "delta role"),
  };
}

export function sqlLiteral(value) {
  if (value === null || value === undefined) return "NULL";
  if (typeof value === "bigint") return value.toString();
  if (typeof value === "number") {
    if (!Number.isFinite(value)) throw new Error("non-finite SQL number literal");
    return String(value);
  }
  if (typeof value === "boolean") return value ? "TRUE" : "FALSE";
  if (typeof value === "string") return `'${value.replaceAll("'", "''")}'`;
  throw new Error(`unsupported SQL literal type: ${typeof value}`);
}

function qualified(database, schema, table) {
  return `${assertSqlIdentifier(database, "database")}.${assertSqlIdentifier(schema, "schema")}.${assertSqlIdentifier(table, "table")}`;
}

export function buildInsertSql(database, schema, table, columns, rows) {
  if (!Array.isArray(rows) || rows.length === 0) throw new Error("insert rows must not be empty");
  const target = qualified(database, schema, table);
  const names = columns.map((column) => assertSqlIdentifier(column, "column"));
  const tuples = rows.map((row) => {
    if (!Array.isArray(row) || row.length !== names.length) {
      throw new Error("insert row width does not match columns");
    }
    return `(${row.map(sqlLiteral).join(", ")})`;
  });
  return `INSERT INTO ${target} (${names.join(", ")}) VALUES ${tuples.join(", ")}`;
}

export function buildMergeSql(database, schema, table, columns, rows, key = "ID") {
  if (!Array.isArray(rows) || rows.length === 0) throw new Error("merge rows must not be empty");
  const target = qualified(database, schema, table);
  const names = columns.map((column) => assertSqlIdentifier(column, "column"));
  const keyName = assertSqlIdentifier(key, "key");
  const keyIndex = names.indexOf(keyName);
  if (keyIndex < 0) throw new Error("merge key is not in columns");
  for (const row of rows) {
    if (!Array.isArray(row) || row.length !== names.length) {
      throw new Error("merge row width does not match columns");
    }
  }
  const source = rows
    .map(
      (row) =>
        `SELECT ${row
          .map((value, column) => `${sqlLiteral(value)} AS ${names[column]}`)
          .join(", ")}`,
    )
    .join(" UNION ALL ");
  const updateColumns = names.filter((name) => name !== keyName);
  if (updateColumns.length === 0) throw new Error("merge needs a non-key column");
  const sets = updateColumns.map((name) => `${name} = s.${name}`).join(", ");
  const inserts = names.map((name) => `s.${name}`).join(", ");
  return (
    `MERGE INTO ${target} t USING (${source}) s ON t.${keyName} = s.${keyName} ` +
    `WHEN MATCHED THEN UPDATE SET ${sets} ` +
    `WHEN NOT MATCHED THEN INSERT (${names.join(", ")}) VALUES (${inserts})`
  );
}

export function diffRowsByKey(baselineRows, currentRows, keyIndex = 0) {
  const base = new Map();
  for (const row of baselineRows) {
    if (!Array.isArray(row) || row.length <= keyIndex) throw new Error("invalid baseline row");
    const key = String(row[keyIndex]);
    if (base.has(key)) throw new Error(`duplicate baseline key: ${key}`);
    base.set(key, row);
  }
  const current = new Map();
  for (const row of currentRows) {
    if (!Array.isArray(row) || row.length <= keyIndex) throw new Error("invalid current row");
    const key = String(row[keyIndex]);
    if (current.has(key)) throw new Error(`duplicate current key: ${key}`);
    current.set(key, row);
  }
  const added = [];
  const removed = [];
  const changed = [];
  for (const key of [...new Set([...base.keys(), ...current.keys()])].sort()) {
    const before = base.get(key);
    const after = current.get(key);
    if (before === undefined && after !== undefined) added.push(after);
    else if (before !== undefined && after === undefined) removed.push(before);
    else if (before !== undefined && after !== undefined && JSON.stringify(before) !== JSON.stringify(after)) {
      changed.push({ key, before, after });
    }
  }
  return { added, removed, changed };
}

export function diffTableMap(tableSpecs, baselineTables, currentTables) {
  const out = {};
  for (const spec of tableSpecs) {
    out[spec.name] = diffRowsByKey(
      baselineTables[spec.name] ?? [],
      currentTables[spec.name] ?? [],
      0,
    );
  }
  return out;
}

export class AddOnlyDeltaError extends Error {
  constructor(message) {
    super(message);
    this.name = "AddOnlyDeltaError";
  }
}

function canonicalRow(row) {
  return JSON.stringify(row);
}

function canonicalRows(rows) {
  return [...rows].map((row) => [...row]).sort((a, b) => canonicalRow(a).localeCompare(canonicalRow(b)));
}

function tablesEqual(a, b) {
  if (a === null || b === null || typeof a !== "object" || typeof b !== "object") return false;
  const keysA = Object.keys(a).sort();
  const keysB = Object.keys(b).sort();
  if (JSON.stringify(keysA) !== JSON.stringify(keysB)) return false;
  return keysA.every((key) => JSON.stringify(canonicalRows(a[key])) === JSON.stringify(canonicalRows(b[key])));
}

function expectedBaselineTables() {
  const out = {};
  for (const spec of TABLE_SPECS) out[spec.name] = canonicalRows(spec.baseline);
  return out;
}

function expectedResumedTables() {
  const out = {};
  for (const spec of TABLE_SPECS) out[spec.name] = canonicalRows([...spec.baseline, ...spec.delta]);
  return out;
}

function expectedDeltaTables() {
  const out = {};
  for (const spec of TABLE_SPECS) out[spec.name] = canonicalRows(spec.delta);
  return out;
}

function expectedTableNames() {
  return TABLE_SPECS.map((spec) => spec.name).sort();
}

function countRows(tables) {
  return Object.values(tables).reduce((sum, rows) => sum + rows.length, 0);
}

export function listTreeManifest(root) {
  const rootStat = lstatSync(root);
  if (rootStat.isSymbolicLink() || !rootStat.isDirectory()) {
    throw new Error(`backup source is not a directory: ${root}`);
  }
  const files = {};
  const visit = (directory, prefix) => {
    for (const entry of readdirSync(directory).sort()) {
      const absolute = join(directory, entry);
      const relativePath = prefix === "" ? entry : `${prefix}/${entry}`;
      const stat = lstatSync(absolute);
      if (stat.isSymbolicLink()) {
        throw new Error(`unexpected symlink in backup tree: ${relativePath}`);
      }
      if (stat.isDirectory()) {
        visit(absolute, relativePath);
      } else if (stat.isFile()) {
        const data = readFileSync(absolute);
        files[relativePath] = {
          sha256: createHash("sha256").update(data).digest("hex"),
          bytes: data.length,
        };
      } else {
        throw new Error(`unexpected non-regular file in backup tree: ${relativePath}`);
      }
    }
  };
  visit(root, "");
  return {
    files,
    fileCount: Object.keys(files).length,
    totalBytes: Object.values(files).reduce((sum, item) => sum + item.bytes, 0),
  };
}

function sameManifest(a, b) {
  return JSON.stringify(a?.files ?? null) === JSON.stringify(b?.files ?? null);
}

export function copyTreeVerified(source, destination, options = {}) {
  const sourceManifest = listTreeManifest(source);
  if (sourceManifest.fileCount === 0) throw new Error(`backup source is empty: ${source}`);
  if (options.expectedManifest !== undefined && !sameManifest(sourceManifest, options.expectedManifest)) {
    throw new Error("backup source does not match expected manifest");
  }
  if (existsSync(destination)) {
    const stat = lstatSync(destination);
    if (stat.isSymbolicLink() || !stat.isDirectory()) {
      throw new Error(`backup destination is not a directory: ${destination}`);
    }
    if (readdirSync(destination).length !== 0) {
      throw new Error(`backup destination is not empty: ${destination}`);
    }
  } else {
    mkdirSync(destination, { recursive: true, mode: 0o700 });
  }
  chmodSync(destination, 0o700);
  for (const relativePath of Object.keys(sourceManifest.files)) {
    const parts = relativePath.split("/");
    if (parts.some((part) => part === "" || part === "." || part === "..")) {
      throw new Error(`unsafe backup path: ${relativePath}`);
    }
    const from = join(source, ...parts);
    const to = join(destination, ...parts);
    mkdirSync(dirname(to), { recursive: true, mode: 0o700 });
    writeFileSync(to, readFileSync(from), { mode: 0o600 });
  }
  const destinationManifest = listTreeManifest(destination);
  if (!sameManifest(sourceManifest, destinationManifest)) {
    throw new Error("copied backup manifest mismatch");
  }
  return destinationManifest;
}

export function writePrivateJson(path, value) {
  mkdirSync(dirname(path), { recursive: true, mode: 0o700 });
  writeFileSync(path, JSON.stringify(value, null, 2) + "\n", { mode: 0o600 });
  chmodSync(path, 0o600);
}

export function readPrivateJson(path) {
  return JSON.parse(readFileSync(path, "utf8"));
}

export function safeRemoveWorkDir(work) {
  const resolvedWork = resolve(work);
  const base = resolve(tmpdir());
  if (!existsSync(resolvedWork)) return;
  const realWork = realpathSync(resolvedWork);
  const realBase = realpathSync(base);
  if (
    !realWork.startsWith(realBase + sep) ||
    !basename(realWork).startsWith(WORK_PREFIX)
  ) {
    throw new Error(`refusing to remove unexpected directory: ${work}`);
  }
  rmSync(realWork, { recursive: true, force: true });
}

export function findWranglerBin(root) {
  const candidates = [
    join(root, "apps/edge/node_modules/wrangler/bin/wrangler.js"),
    join(root, "node_modules/wrangler/bin/wrangler.js"),
  ];
  for (const candidate of candidates) {
    try {
      const stat = statSync(candidate);
      if (stat.isFile() && stat.size > 0) return candidate;
    } catch {
      // try the next supported local dependency location
    }
  }
  return undefined;
}

export function hashFileSha256(path, chunkSize = 64 * 1024) {
  if (!Number.isInteger(chunkSize) || chunkSize <= 0) {
    throw new Error("hash chunk size must be a positive integer");
  }
  const hash = createHash("sha256");
  const buffer = Buffer.allocUnsafe(chunkSize);
  const fd = openSync(path, "r");
  let bytes = 0;
  try {
    for (;;) {
      const read = readSync(fd, buffer, 0, chunkSize, null);
      if (read === 0) break;
      hash.update(buffer.subarray(0, read));
      bytes += read;
    }
  } finally {
    closeSync(fd);
  }
  return { sha256: hash.digest("hex"), bytes };
}

export function validateSourceRoot(rootInput, label) {
  if (typeof rootInput !== "string" || rootInput.length === 0) {
    throw new UsageError(`${label} root is required`);
  }
  const root = resolve(rootInput);
  let rootStat;
  try {
    rootStat = statSync(root);
  } catch {
    throw new UsageError(`${label} root does not exist: ${rootInput}`);
  }
  if (!rootStat.isDirectory()) throw new UsageError(`${label} root is not a directory: ${rootInput}`);
  const requireFile = (relativePath, nonEmpty = true) => {
    const path = join(root, relativePath);
    let stat;
    try {
      stat = statSync(path);
    } catch {
      throw new UsageError(`${label} root is missing ${relativePath}`);
    }
    if (!stat.isFile()) throw new UsageError(`${label} root ${relativePath} is not a file`);
    if (nonEmpty && stat.size === 0) throw new UsageError(`${label} root ${relativePath} is empty`);
  };
  const requireDir = (relativePath) => {
    const path = join(root, relativePath);
    let stat;
    try {
      stat = statSync(path);
    } catch {
      throw new UsageError(`${label} root is missing ${relativePath}`);
    }
    if (!stat.isDirectory()) throw new UsageError(`${label} root ${relativePath} is not a directory`);
  };
  const hasNodeModules =
    existsSync(join(root, "node_modules")) || existsSync(join(root, "apps/edge/node_modules"));
  if (!hasNodeModules) throw new UsageError(`${label} root is missing node_modules`);
  requireFile("apps/edge/dist/node-server.mjs");
  requireFile("apps/edge/wasm/core.wasm");
  requireFile("apps/edge/src/index.ts");
  requireDir("apps/web/dist");
  requireDir("apps/edge/migrations");
  const wranglerBin = findWranglerBin(root);
  if (wranglerBin === undefined) {
    throw new UsageError(`${label} root is missing wrangler in node_modules`);
  }
  const enginePath = join(root, ENGINE_RELATIVE_PATH);
  let engineStat;
  try {
    engineStat = statSync(enginePath);
  } catch {
    throw new UsageError(`${label} root is missing ${ENGINE_RELATIVE_PATH}`);
  }
  if (!engineStat.isFile() || engineStat.size === 0) {
    throw new UsageError(`${label} root ${ENGINE_RELATIVE_PATH} is not a nonempty file`);
  }
  try {
    accessSync(enginePath, constants.X_OK);
  } catch {
    throw new UsageError(`${label} root ${ENGINE_RELATIVE_PATH} is not executable`);
  }
  const engineDigest = hashFileSha256(enginePath);
  const engine = {
    relativePath: ENGINE_RELATIVE_PATH,
    sha256: engineDigest.sha256,
    bytes: engineDigest.bytes,
  };
  return { root, wranglerBin, engine };
}

export function compareEngines(previousInfo, currentInfo) {
  const previous = previousInfo?.engine;
  const current = currentInfo?.engine;
  if (!previous?.sha256 || !current?.sha256) {
    throw new Error("both previous and current engine hashes are required");
  }
  return {
    previous: {
      relativePath: previous.relativePath ?? ENGINE_RELATIVE_PATH,
      sha256: previous.sha256,
      bytes: previous.bytes,
    },
    current: {
      relativePath: current.relativePath ?? ENGINE_RELATIVE_PATH,
      sha256: current.sha256,
      bytes: current.bytes,
    },
    sameBinary: previous.sha256 === current.sha256,
  };
}

export function buildEngineRecord(previousInfo, currentInfo, stages = []) {
  return {
    ...compareEngines(previousInfo, currentInfo),
    stages: stages.map((stage) => ({ ...stage })),
  };
}

export function assertDistinctRoots(currentRoot, previousRoot) {
  if (realpathSync(currentRoot) === realpathSync(previousRoot)) {
    throw new UsageError("--previous must be a different source root from the current root");
  }
}

export function cleanChildEnv(scratchDir, extra = {}) {
  const base = resolve(scratchDir);
  const tmp = join(base, "tmp");
  const home = join(base, "home");
  mkdirSync(tmp, { recursive: true, mode: 0o700 });
  mkdirSync(join(home, ".config"), { recursive: true, mode: 0o700 });
  const env = {
    PATH: process.env.PATH ?? "/usr/bin:/bin",
    HOME: home,
    TMPDIR: tmp,
    TMP: tmp,
    TEMP: tmp,
    XDG_CONFIG_HOME: join(home, ".config"),
    XDG_CACHE_HOME: join(home, ".cache"),
    CI: "1",
    NO_COLOR: "1",
    TZ: "UTC",
    WRANGLER_SEND_METRICS: "false",
  };
  for (const [key, value] of Object.entries(extra)) {
    if (value !== undefined) env[key] = String(value);
  }
  return env;
}

export function wranglerConfigFor({
  sourceRoot,
  port,
  secret,
  engineUrl,
  adminUser = "ADMIN",
  accountName = "SHIROKUMA",
}) {
  return {
    name: "shirokumalh-edge",
    main: join(sourceRoot, "apps/edge/src/index.ts"),
    compatibility_date: "2026-11-01",
    compatibility_flags: ["nodejs_compat"],
    preview_urls: false,
    limits: { cpu_ms: 10000 },
    vars: {
      ENGINE_URL: engineUrl,
      PUBLIC_URL: `http://localhost:${port}`,
      BETTER_AUTH_SECRET: secret,
      ALLOW_SIGNUP: "1",
      ALLOW_DEV_SESSIONS: "1",
      FIRST_ADMIN: "dev",
      ACCOUNT_NAME: accountName,
      ADMIN_USER: adminUser,
    },
    r2_buckets: [{ binding: "RESULTS", bucket_name: "shirokumalh-results-dev" }],
    d1_databases: [
      {
        binding: "DB",
        database_name: "shirokumalh-auth-dev",
        database_id: "00000000-0000-0000-0000-000000000001",
        migrations_dir: join(sourceRoot, "apps/edge/migrations"),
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
    assets: { directory: join(sourceRoot, "apps/web/dist") },
  };
}

export function writeWranglerConfig(path, options) {
  const config = wranglerConfigFor(options);
  writePrivateJson(path, config);
  return config;
}

function normalizeValue(value) {
  if (typeof value === "bigint") {
    return value <= BigInt(Number.MAX_SAFE_INTEGER) && value >= BigInt(Number.MIN_SAFE_INTEGER)
      ? Number(value)
      : value.toString();
  }
  if (value instanceof Date) return value.toISOString();
  if (value instanceof Uint8Array) return Buffer.from(value).toString("hex");
  if (Array.isArray(value)) return value.map(normalizeValue);
  if (value !== null && typeof value === "object") return String(value);
  return value;
}

function describeResult(result) {
  const parts = [`HTTP ${result?.status ?? "?"}`];
  const body = result?.body;
  if (body && typeof body === "object") {
    if (typeof body.code === "string") parts.push(body.code);
    if (typeof body.message === "string") parts.push(body.message.replace(/\s+/g, " ").slice(0, 240));
  } else if (typeof body === "string" && body.length > 0) {
    parts.push(body.replace(/\s+/g, " ").slice(0, 160));
  }
  return parts.join(" ");
}

function combinedSignal(signal, timeoutMs) {
  const timeout = AbortSignal.timeout(timeoutMs);
  return signal === undefined ? timeout : AbortSignal.any([signal, timeout]);
}

async function delay(ms, signal) {
  if (signal?.aborted) throw new Error("interrupted");
  await sleep(ms, undefined, { signal });
}

function makeClient(baseUrl, abortSignal, secrets) {
  async function request(path, options = {}, { ignoreAbort = false, timeoutMs = 30_000 } = {}) {
    const signal = combinedSignal(ignoreAbort ? undefined : abortSignal, timeoutMs);
    return fetch(baseUrl + path, { ...options, signal });
  }
  async function readResponse(res) {
    const status = res.status;
    const contentType = (res.headers.get("content-type") ?? "").toLowerCase();
    const queryId = res.headers.get("x-shirokuma-query-id") ?? undefined;
    const bytes = new Uint8Array(await res.arrayBuffer());
    if (contentType.includes("application/vnd.apache.arrow.stream")) {
      if (bytes.length === 0) return { status, arrow: true, columns: [], rows: [], queryId };
      const table = tableFromIPC(bytes);
      const columns = table.schema.fields.map((field) => field.name);
      const rows = [];
      for (let index = 0; index < table.numRows; index++) {
        rows.push(
          table.schema.fields.map((_, column) => normalizeValue(table.getChildAt(column)?.get(index))),
        );
      }
      return { status, arrow: true, columns, rows, queryId };
    }
    const text = new TextDecoder().decode(bytes);
    if (contentType.includes("application/json")) {
      let body;
      try {
        body = JSON.parse(text);
      } catch {
        body = undefined;
      }
      const columns = Array.isArray(body?.columns)
        ? body.columns.map((column) => String(typeof column === "string" ? column : column?.name ?? ""))
        : undefined;
      return {
        status,
        body,
        ...(columns === undefined ? {} : { columns }),
        ...(Array.isArray(body?.rows) ? { rows: body.rows.map((row) => (Array.isArray(row) ? row.map(normalizeValue) : row)) } : {}),
        queryId,
      };
    }
    let body = text;
    try {
      body = JSON.parse(text);
    } catch {
      // plain text
    }
    return { status, body, queryId };
  }
  async function session(user) {
    const res = await request("/v1/sessions", {
      method: "POST",
      headers: { origin: baseUrl, "content-type": "application/json" },
      body: JSON.stringify({ user }),
    });
    const result = await readResponse(res);
    if (result.status !== 201 || typeof result.body?.token !== "string" || result.body.token.length === 0) {
      throw new Error(`development SQL session failed: ${describeResult(result)}`);
    }
    secrets.push(result.body.token);
    return result.body.token;
  }
  async function sql(token, statement, options = {}) {
    const res = await request(
      "/v1/sql",
      {
        method: "POST",
        headers: {
          origin: baseUrl,
          "content-type": "application/json",
          authorization: `Bearer ${token}`,
        },
        body: JSON.stringify({
          sql: statement,
          ...(options.operationId === undefined ? {} : { operation_id: options.operationId }),
        }),
      },
      { ignoreAbort: options.ignoreAbort === true },
    );
    return readResponse(res);
  }
  async function ok(token, statement, options = {}) {
    const result = await sql(token, statement, options);
    if (result.status !== 200) {
      throw new Error(
        redactSecrets(
          `${statement.split("\n")[0].slice(0, 100)} failed: ${describeResult(result)}`,
          secrets,
        ),
      );
    }
    return result;
  }
  return { baseUrl, session, sql, ok };
}

function createCollector(target, secrets = []) {
  const checks = [];
  const failures = [];
  let requiredTotal = 0;
  let requiredPassed = 0;
  return {
    target,
    checks,
    failures,
    get requiredTotal() {
      return requiredTotal;
    },
    get requiredPassed() {
      return requiredPassed;
    },
    check(name, ok, detail) {
      const pass = Boolean(ok);
      const safeDetail =
        detail === undefined ? undefined : redactSecrets(String(detail), secrets).slice(0, 500);
      const entry = { name, ok: pass, ...(safeDetail === undefined ? {} : { detail: safeDetail }) };
      checks.push(entry);
      requiredTotal++;
      if (pass) requiredPassed++;
      else failures.push({ check: name, ...(safeDetail === undefined ? {} : { detail: safeDetail }) });
      return pass;
    },
  };
}

export function reportFailed(report) {
  return (report?.failures?.length ?? 0) > 0;
}

function ensure(c, name, ok, detail) {
  if (!c.check(name, ok, detail)) throw new StopTarget(name);
}

export async function cleanupSyntheticResources({
  base,
  adminToken,
  database,
  warehouse,
  createdDatabase = false,
  createdWarehouse = false,
  secrets = [],
  request,
}) {
  if (typeof request !== "function") throw new Error("cleanup request function is required");
  const steps = [];
  if (createdDatabase) {
    const name = assertSqlIdentifier(database, "database");
    steps.push({ kind: "DROP DATABASE", name, sql: `DROP DATABASE ${name}` });
  }
  if (createdWarehouse) {
    const name = assertSqlIdentifier(warehouse, "warehouse");
    steps.push({ kind: "DROP WAREHOUSE", name, sql: `DROP WAREHOUSE ${name}` });
  }
  const notes = [];
  let attempted = 0;
  for (const step of steps) {
    attempted++;
    try {
      const result = await request(base, adminToken, step.sql);
      if (result.status !== 200) {
        notes.push(
          redactSecrets(`cleanup ${step.kind} ${step.name} failed: ${describeResult(result)}`, secrets),
        );
      }
    } catch (error) {
      notes.push(
        redactSecrets(
          `cleanup ${step.kind} ${step.name} failed: ${error instanceof Error ? error.message : String(error)}`,
          secrets,
        ),
      );
    }
  }
  return { attempted, notes };
}

async function freePort(abortSignal) {
  if (abortSignal?.aborted) throw new Error("interrupted");
  return await new Promise((resolvePort, reject) => {
    const server = createNetServer();
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const address = server.address();
      const port = typeof address === "object" && address !== null ? address.port : 0;
      server.close(() => resolvePort(port));
    });
  });
}

async function portAvailable(port) {
  return await new Promise((resolveAvailable) => {
    const server = createNetServer();
    server.once("error", () => resolveAvailable(false));
    server.listen(port, "127.0.0.1", () => server.close(() => resolveAvailable(true)));
  });
}

async function waitPortClosed(port, abortSignal, timeoutMs = 8000) {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    if (abortSignal?.aborted) throw new Error("interrupted");
    if (await portAvailable(port)) return;
    if (Date.now() > deadline) throw new Error(`port ${port} did not close`);
    await delay(100, abortSignal);
  }
}

function spawnManaged(ctx, name, command, args, { cwd, env }) {
  let tail = "";
  let spawnError;
  const append = (chunk) => {
    tail = (tail + chunk.toString()).slice(-16384);
  };
  const child = spawn(command, args, {
    cwd,
    env,
    stdio: ["ignore", "pipe", "pipe"],
    detached: process.platform !== "win32",
  });
  const handle = { name, child, tail: () => redactSecrets(tail, ctx.secrets) };
  child.stdout?.on("data", append);
  child.stderr?.on("data", append);
  handle.exited = new Promise((resolveExit) => {
    let settled = false;
    const finish = (code, signal) => {
      if (settled) return;
      settled = true;
      ctx.processes.delete(handle);
      resolveExit({ code, signal });
    };
    child.once("exit", finish);
    child.once("error", (error) => {
      spawnError = error;
      append(`spawn error: ${error.message}\n`);
      finish(null, null);
    });
  });
  handle.spawnError = () => spawnError;
  ctx.processes.add(handle);
  return handle;
}

function signalProcessGroup(handle, signal) {
  const pid = handle.child.pid;
  if (!Number.isInteger(pid) || pid <= 1) return;
  try {
    if (process.platform === "win32") process.kill(pid, signal);
    else process.kill(-pid, signal);
  } catch (error) {
    if (error?.code === "ESRCH") return;
    try {
      process.kill(pid, signal);
    } catch {
      // own process is already gone or inaccessible
    }
  }
}

function processGroupAlive(handle) {
  const pid = handle.child.pid;
  if (!Number.isInteger(pid) || pid <= 1) return false;
  if (process.platform === "win32") {
    try {
      process.kill(pid, 0);
      return true;
    } catch {
      return false;
    }
  }
  try {
    process.kill(-pid, 0);
    return true;
  } catch (error) {
    return error?.code === "EPERM";
  }
}

async function stopManaged(ctx, handle, timeoutMs = 10_000) {
  if (handle === undefined || handle === null) return;
  if (processGroupAlive(handle)) {
    signalProcessGroup(handle, "SIGTERM");
    const deadline = Date.now() + timeoutMs;
    while (Date.now() < deadline && processGroupAlive(handle)) {
      await sleep(100);
    }
    if (processGroupAlive(handle)) {
      signalProcessGroup(handle, "SIGKILL");
      const killDeadline = Date.now() + 3000;
      while (Date.now() < killDeadline && processGroupAlive(handle)) {
        await sleep(50);
      }
    }
  }
  await Promise.race([handle.exited, sleep(1000)]);
  ctx.processes.delete(handle);
}

async function stopAllProcesses(ctx) {
  for (const handle of [...ctx.processes].reverse()) {
    try {
      await stopManaged(ctx, handle);
    } catch {
      // continue stopping the remaining own processes
    }
  }
}

async function waitForHttp(url, proc, abortSignal, timeoutMs = 120_000) {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    if (abortSignal?.aborted) throw new Error("interrupted");
    if (proc.spawnError()) throw new Error(`${proc.name} failed to start: ${proc.spawnError().message}`);
    if (proc.child.exitCode !== null || proc.child.signalCode !== null) {
      throw new Error(`${proc.name} exited before readiness\n${proc.tail()}`);
    }
    try {
      const res = await fetch(url, { signal: combinedSignal(abortSignal, 1000) });
      await res.body?.cancel().catch(() => {});
      if (res.ok || res.status === 503) return;
    } catch (error) {
      if (abortSignal?.aborted) throw new Error("interrupted");
    }
    if (Date.now() > deadline) {
      throw new Error(`${proc.name} did not become ready: ${url}\n${proc.tail()}`);
    }
    await delay(150, abortSignal);
  }
}

function parseArgs(argv) {
  let previous;
  let help = false;
  for (let index = 0; index < argv.length; index++) {
    const arg = argv[index];
    if (arg === "-h" || arg === "--help") {
      help = true;
      continue;
    }
    if (arg === "--previous") {
      const value = argv[++index];
      if (value === undefined || value === "" || value.startsWith("--")) {
        throw new UsageError("--previous requires a directory argument");
      }
      if (previous !== undefined) throw new UsageError("--previous was given more than once");
      previous = value;
      continue;
    }
    throw new UsageError(`unknown argument: ${arg}`);
  }
  if (help) return { help: true };
  if (previous === undefined) throw new UsageError("--previous <source-root> is required");
  return { help: false, previous };
}

function printUsage() {
  process.stdout.write(
    [
      "Usage: node scripts/stage3d-upgrade.mjs --previous <previous-source-root>",
      "",
      "Local 3D-03 previous-version update test for Native Node and Wrangler dev.",
      "Uses fixed isolated local engine endpoints:",
      `  Lakekeeper: ${ISOLATED_CATALOG_URI}`,
      `  SeaweedFS:  ${ISOLATED_S3_ENDPOINT}`,
      "Synthetic names, loopback listeners, generated per-run secrets and a dedicated temp work dir only.",
      "The previous root must also contain an executable target/debug/shirokuma-server.",
      "Both engine SHA-256 hashes and upgrade stages are recorded; identical binaries are allowed.",
      "The shell wrapper scripts/stage3d-upgrade.sh accepts --prebuilt as well.",
      "",
    ].join("\n"),
  );
}

function makeRunContext({ currentRoot, previousRoot, previousInfo, currentInfo, work }) {
  return {
    currentRoot,
    previousRoot,
    previousInfo,
    currentInfo,
    work,
    secrets: [],
    abortController: new AbortController(),
    processes: new Set(),
    engineStages: [],
    runId: randomBytes(4).toString("hex").toUpperCase(),
  };
}

function recordEngineStage(ctx, target, stage, binary) {
  const info = binary === "previous" ? ctx.previousInfo : ctx.currentInfo;
  const entry = {
    target,
    stage,
    binary,
    sha256: info.engine.sha256,
  };
  ctx.engineStages.push(entry);
  return entry;
}

async function startEngineFor(run, binary) {
  const { ctx } = run;
  const sourceRoot = binary === "previous" ? ctx.previousRoot : ctx.currentRoot;
  const info = binary === "previous" ? ctx.previousInfo : ctx.currentInfo;
  const port = await freePort(ctx.abortController.signal);
  const scratch = join(ctx.work, "engine", `${run.target}-${binary}`);
  mkdirSync(scratch, { recursive: true, mode: 0o700 });
  const env = cleanChildEnv(scratch, {
    SHIROKUMA_LISTEN: `127.0.0.1:${port}`,
    SHIROKUMA_CATALOG_TYPE: "lakekeeper",
    SHIROKUMA_CATALOG_VERSION: "0.15.1",
    SHIROKUMA_CATALOG_URI: ISOLATED_CATALOG_URI,
    SHIROKUMA_WAREHOUSE: ISOLATED_WAREHOUSE,
    SHIROKUMA_S3_ENDPOINT: ISOLATED_S3_ENDPOINT,
    SHIROKUMA_S3_REGION: ISOLATED_S3_REGION,
    SHIROKUMA_S3_ACCESS_KEY_ID: ISOLATED_S3_ACCESS_KEY_ID,
    SHIROKUMA_S3_SECRET_ACCESS_KEY: ISOLATED_S3_SECRET_ACCESS_KEY,
    SHIROKUMA_S3_PATH_STYLE: "true",
  });
  const proc = spawnManaged(
    ctx,
    `engine-${binary}`,
    join(sourceRoot, ENGINE_RELATIVE_PATH),
    [],
    { cwd: scratch, env },
  );
  await waitForHttp(`http://127.0.0.1:${port}/healthz`, proc, ctx.abortController.signal);
  return {
    proc,
    url: `http://127.0.0.1:${port}`,
    port,
    binary,
    sha256: info.engine.sha256,
  };
}

async function ensureTargetEngine(run, binary) {
  if (run.engine !== undefined) return run.engine;
  run.engine = await startEngineFor(run, binary);
  run.engineUrl = run.engine.url;
  return run.engine;
}

async function stopTargetEngine(run, stage) {
  if (run.engine === undefined) return undefined;
  const engine = run.engine;
  try {
    await stopManaged(run.ctx, engine.proc);
    await waitPortClosed(engine.port, run.ctx.abortController.signal);
  } finally {
    run.engine = undefined;
    run.engineUrl = undefined;
  }
  if (stage !== undefined) {
    recordEngineStage(run.ctx, run.target, stage, engine.binary);
  }
  return engine;
}

async function startEdge(run, { sourceRoot, sourceInfo, label, stateDir }) {
  const { ctx, target, targetSecret } = run;
  const port = await freePort(ctx.abortController.signal);
  const scratch = join(run.targetDir, "scratch", label);
  mkdirSync(scratch, { recursive: true, mode: 0o700 });
  mkdirSync(stateDir, { recursive: true, mode: 0o700 });
  let handle;
  if (target === "native") {
    const env = cleanChildEnv(scratch, {
      ENGINE_URL: run.engineUrl,
      PUBLIC_URL: `http://localhost:${port}`,
      SHIROKUMA_EDGE_LISTEN: `127.0.0.1:${port}`,
      SHIROKUMA_EDGE_DATA: stateDir,
      BETTER_AUTH_SECRET: targetSecret,
      ALLOW_SIGNUP: "1",
      ALLOW_DEV_SESSIONS: "1",
      FIRST_ADMIN: "dev",
      ACCOUNT_NAME: "SHIROKUMA",
      ADMIN_USER: "ADMIN",
    });
    handle = spawnManaged(
      ctx,
      `${target}-${label}`,
      process.execPath,
      [join(sourceRoot, "apps/edge/dist/node-server.mjs")],
      { cwd: scratch, env },
    );
  } else {
    const wranglerBin = sourceInfo.wranglerBin;
    const configPath = join(scratch, "wrangler.jsonc");
    writeWranglerConfig(configPath, {
      sourceRoot,
      port,
      secret: targetSecret,
      engineUrl: run.engineUrl,
    });
    const migration = spawnSync(
      process.execPath,
      [
        wranglerBin,
        "d1",
        "migrations",
        "apply",
        "DB",
        "--local",
        "--config",
        configPath,
        "--persist-to",
        stateDir,
      ],
      {
        cwd: scratch,
        env: cleanChildEnv(scratch),
        encoding: "utf8",
        timeout: 120_000,
        maxBuffer: 16 * 1024 * 1024,
      },
    );
    if (migration.error || migration.status !== 0) {
      const detail = redactSecrets(
        `${migration.error ? migration.error.message : ""}\n${migration.stderr ?? ""}\n${migration.stdout ?? ""}`.slice(-2000),
        ctx.secrets,
      );
      throw new Error(`wrangler D1 migrations failed for ${label}: ${detail}`);
    }
    handle = spawnManaged(
      ctx,
      `${target}-${label}`,
      process.execPath,
      [
        wranglerBin,
        "dev",
        "--config",
        configPath,
        "--ip",
        "127.0.0.1",
        "--port",
        String(port),
        "--inspector-port",
        "0",
        "--persist-to",
        stateDir,
      ],
      { cwd: scratch, env: cleanChildEnv(scratch) },
    );
  }
  run.state.handles.push(handle);
  await waitForHttp(`http://127.0.0.1:${port}/healthz`, handle, ctx.abortController.signal);
  const client = makeClient(`http://127.0.0.1:${port}`, ctx.abortController.signal, ctx.secrets);
  return { handle, port, baseUrl: `http://127.0.0.1:${port}`, client, adminToken: undefined };
}

async function stopEdge(run, active) {
  if (active === undefined || active === null) return;
  await stopManaged(run.ctx, active.handle);
  await waitPortClosed(active.port, run.ctx.abortController.signal);
  if (run.state.active === active) run.state.active = undefined;
}

async function openAdminSession(run, active) {
  const token = await active.client.session("ADMIN");
  active.adminToken = token;
  return token;
}

async function activateAdminSession(run, active, admin) {
  const { names } = run;
  await active.client.ok(admin, "USE ROLE ACCOUNTADMIN");
  await active.client.ok(admin, "USE SECONDARY ROLES NONE");
  await active.client.ok(admin, `USE WAREHOUSE ${names.warehouse}`);
  await active.client.ok(admin, `USE DATABASE ${names.database}`);
  await active.client.ok(admin, `USE SCHEMA ${names.database}.${SCHEMA_NAME}`);
}

function uuid7(now = Date.now()) {
  const bytes = randomBytes(16);
  let ms = now;
  for (let index = 5; index >= 0; index--) {
    bytes[index] = ms % 256;
    ms = Math.floor(ms / 256);
  }
  bytes[6] = ((bytes[6] ?? 0) & 0x0f) | 0x70;
  bytes[8] = ((bytes[8] ?? 0) & 0x3f) | 0x80;
  const hex = bytes.toString("hex");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

function resultMatrix(result, label) {
  if (!Array.isArray(result.columns) || !Array.isArray(result.rows)) {
    throw new Error(`${label}: response did not contain rows and columns`);
  }
  return {
    columns: result.columns.map((column) => String(column).toUpperCase()),
    rows: result.rows,
  };
}

function pickColumns(matrix, names, label) {
  const indexes = names.map((name) => {
    const index = matrix.columns.indexOf(name);
    if (index < 0) throw new Error(`${label}: missing column ${name}`);
    return index;
  });
  return matrix.rows.map((row) => indexes.map((index) => normalizeValue(row[index])));
}

async function queryMatrix(client, admin, statement, label) {
  const result = await client.ok(admin, statement);
  return resultMatrix(result, label);
}

async function snapshotTables(client, admin, database, suffix = "") {
  const out = {};
  for (const spec of TABLE_SPECS) {
    const table = assertSqlIdentifier(`${spec.name}${suffix}`, "table");
    const columns = spec.columns.map((column) => assertSqlIdentifier(column, "column"));
    const statement = `SELECT ${columns.join(", ")} FROM ${qualified(database, SCHEMA_NAME, table)} ORDER BY ${columns[0]}`;
    const matrix = await queryMatrix(client, admin, statement, `select ${spec.name}`);
    if (JSON.stringify(matrix.columns) !== JSON.stringify(columns)) {
      throw new Error(`${spec.name}: unexpected columns ${JSON.stringify(matrix.columns)}`);
    }
    out[spec.name] = matrix.rows.map((row) => row.map(normalizeValue));
  }
  return out;
}

async function snapshotObjects(client, admin, database) {
  const matrix = await queryMatrix(
    client,
    admin,
    `SHOW TABLES IN SCHEMA ${assertSqlIdentifier(database, "database")}.${SCHEMA_NAME}`,
    "show tables",
  );
  const names = pickColumns(matrix, ["NAME"], "show tables").map((row) => String(row[0]).toUpperCase());
  return names.sort();
}

async function snapshotManagement(client, admin, allowedRoles) {
  const allow = new Set(allowedRoles.map((role) => assertSqlIdentifier(role, "role")));
  const rolesMatrix = await queryMatrix(client, admin, "SHOW ROLES", "show roles");
  const roleFields = ["NAME", "OWNER", "COMMENT"];
  const roleRows = pickColumns(rolesMatrix, roleFields, "show roles")
    .filter((row) => allow.has(String(row[0])))
    .map((row) => ({
      name: String(row[0]),
      owner: row[1],
      comment: row[2],
    }))
    .sort((a, b) => a.name.localeCompare(b.name));
  const grantFields = ["PRIVILEGE", "GRANTED_ON", "NAME", "GRANTED_TO", "GRANTEE_NAME"];
  const grants = {};
  for (const role of roleRows.map((entry) => entry.name)) {
    const matrix = await queryMatrix(client, admin, `SHOW GRANTS TO ROLE ${role}`, `grants ${role}`);
    grants[role] = pickColumns(matrix, grantFields, `grants ${role}`)
      .map((row) => ({
        privilege: row[0],
        grantedOn: row[1],
        name: row[2],
        grantedTo: row[3],
        granteeName: row[4],
      }))
      .sort((a, b) => JSON.stringify(a).localeCompare(JSON.stringify(b)));
  }
  return { roles: roleRows, grants };
}

export function diffManagementSnapshots(baseline, current) {
  const baseRoles = new Map((baseline?.roles ?? []).map((role) => [role.name, role]));
  const currentRoles = new Map((current?.roles ?? []).map((role) => [role.name, role]));
  const rolesAdded = [];
  const rolesRemoved = [];
  const rolesChanged = [];
  for (const name of [...new Set([...baseRoles.keys(), ...currentRoles.keys()])].sort()) {
    const before = baseRoles.get(name);
    const after = currentRoles.get(name);
    if (before === undefined && after !== undefined) rolesAdded.push(after);
    else if (before !== undefined && after === undefined) rolesRemoved.push(before);
    else if (before !== undefined && after !== undefined && JSON.stringify(before) !== JSON.stringify(after)) {
      rolesChanged.push({ name, before, after });
    }
  }
  const roles = [...new Set([...baseRoles.keys(), ...currentRoles.keys()])].sort();
  const grantsAdded = {};
  const grantsRemoved = {};
  for (const role of roles) {
    const before = baseline?.grants?.[role] ?? [];
    const after = current?.grants?.[role] ?? [];
    const beforeSet = new Set(before.map((row) => JSON.stringify(row)));
    const afterSet = new Set(after.map((row) => JSON.stringify(row)));
    const added = after.filter((row) => !beforeSet.has(JSON.stringify(row)));
    const removed = before.filter((row) => !afterSet.has(JSON.stringify(row)));
    if (added.length > 0) grantsAdded[role] = added;
    if (removed.length > 0) grantsRemoved[role] = removed;
  }
  return { rolesAdded, rolesRemoved, rolesChanged, grantsAdded, grantsRemoved };
}

function deltaGrantStatements(names) {
  const table = (spec) => qualified(names.database, SCHEMA_NAME, spec.name);
  return [
    `GRANT USAGE ON WAREHOUSE ${names.warehouse} TO ROLE ${names.roleDelta}`,
    `GRANT USAGE ON DATABASE ${names.database} TO ROLE ${names.roleDelta}`,
    `GRANT USAGE ON SCHEMA ${names.database}.${SCHEMA_NAME} TO ROLE ${names.roleDelta}`,
    ...TABLE_SPECS.map((spec) => `GRANT SELECT ON TABLE ${table(spec)} TO ROLE ${names.roleDelta}`),
  ];
}

async function seedPreviousTarget(run, client, admin, names) {
  const baselineInserts = [];
  await client.ok(admin, "USE ROLE ACCOUNTADMIN");
  await client.ok(admin, "USE SECONDARY ROLES NONE");
  await client.ok(admin, `CREATE WAREHOUSE ${names.warehouse} AUTO_SUSPEND = 600`);
  run.state.createdWarehouse = true;
  await client.ok(admin, `USE WAREHOUSE ${names.warehouse}`);
  await client.ok(admin, `CREATE DATABASE ${names.database}`);
  run.state.createdDatabase = true;
  await client.ok(admin, `CREATE SCHEMA ${names.database}.${SCHEMA_NAME}`);
  await client.ok(admin, `USE DATABASE ${names.database}`);
  await client.ok(admin, `USE SCHEMA ${names.database}.${SCHEMA_NAME}`);
  await client.ok(admin, `CREATE ROLE ${names.roleBase}`);
  for (const spec of TABLE_SPECS) {
    await client.ok(
      admin,
      `CREATE TABLE ${qualified(names.database, SCHEMA_NAME, spec.name)} (${spec.ddl})`,
    );
  }
  const baseGrants = [
    `GRANT USAGE ON WAREHOUSE ${names.warehouse} TO ROLE ${names.roleBase}`,
    `GRANT USAGE ON DATABASE ${names.database} TO ROLE ${names.roleBase}`,
    `GRANT USAGE ON SCHEMA ${names.database}.${SCHEMA_NAME} TO ROLE ${names.roleBase}`,
    ...TABLE_SPECS.map(
      (spec) =>
        `GRANT SELECT ON TABLE ${qualified(names.database, SCHEMA_NAME, spec.name)} TO ROLE ${names.roleBase}`,
    ),
  ];
  for (const statement of baseGrants) await client.ok(admin, statement);
  for (const spec of TABLE_SPECS) {
    const sql = buildInsertSql(names.database, SCHEMA_NAME, spec.name, spec.columns, spec.baseline);
    const operationId = uuid7();
    baselineInserts.push({ sql, operationId });
    await client.ok(admin, sql, { operationId });
  }
  return baselineInserts;
}

async function resumeWrites(run, client, admin, names) {
  for (const spec of TABLE_SPECS) {
    const sql = buildInsertSql(names.database, SCHEMA_NAME, spec.name, spec.columns, spec.delta);
    await client.ok(admin, sql, { operationId: uuid7() });
  }
  await client.ok(admin, `CREATE ROLE ${names.roleDelta}`, { operationId: uuid7() });
  for (const statement of deltaGrantStatements(names)) {
    await client.ok(admin, statement, { operationId: uuid7() });
  }
}

async function restoreLogicalTables(client, admin, database, baselineTables) {
  for (const spec of TABLE_SPECS) {
    const restored = assertSqlIdentifier(`${spec.name}${RESTORED_SUFFIX}`, "restored table");
    await client.ok(admin, `CREATE TABLE ${qualified(database, SCHEMA_NAME, restored)} (${spec.ddl})`);
    const sql = buildInsertSql(
      database,
      SCHEMA_NAME,
      restored,
      spec.columns,
      baselineTables[spec.name],
    );
    await client.ok(admin, sql);
  }
}

async function replayDeltaRows(client, admin, names, diffByTable, suffix = RESTORED_SUFFIX) {
  const applied = {};
  for (const spec of TABLE_SPECS) {
    const added = diffByTable[spec.name]?.added ?? [];
    if (added.length === 0) {
      applied[spec.name] = 0;
      continue;
    }
    const table = assertSqlIdentifier(`${spec.name}${suffix}`, "restored table");
    const sql = buildMergeSql(names.database, SCHEMA_NAME, table, spec.columns, added, spec.columns[0]);
    await client.ok(admin, sql, { operationId: uuid7() });
    applied[spec.name] = added.length;
  }
  return applied;
}

async function replayManagementDelta(client, admin, names) {
  const createRole = `CREATE ROLE ${names.roleDelta}`;
  const createOp = uuid7();
  await client.ok(admin, createRole, { operationId: createOp });
  await client.ok(admin, createRole, { operationId: createOp });
  for (const statement of deltaGrantStatements(names)) {
    const operationId = uuid7();
    await client.ok(admin, statement, { operationId });
    await client.ok(admin, statement, { operationId });
  }
}

function verifyManagementBaseline(snapshot, names) {
  const roleNames = snapshot.roles.map((role) => role.name);
  return (
    roleNames.includes(names.roleBase) &&
    !roleNames.includes(names.roleDelta) &&
    Array.isArray(snapshot.grants[names.roleBase]) &&
    snapshot.grants[names.roleBase].length > 0
  );
}

function verifyManagementDelta(diff, names) {
  const addedRoleNames = diff.rolesAdded.map((role) => role.name);
  const addedGrantRoles = Object.keys(diff.grantsAdded).sort();
  return (
    JSON.stringify(addedRoleNames) === JSON.stringify([names.roleDelta]) &&
    diff.rolesRemoved.length === 0 &&
    diff.rolesChanged.length === 0 &&
    JSON.stringify(addedGrantRoles) === JSON.stringify([names.roleDelta]) &&
    Object.keys(diff.grantsRemoved).length === 0 &&
    (diff.grantsAdded[names.roleDelta]?.length ?? 0) > 0
  );
}

export function verifyAddOnlyDelta(diff, expected, tableSpecs = TABLE_SPECS) {
  for (const spec of tableSpecs) {
    const part = diff?.[spec.name];
    if (part === undefined) return false;
    if (!Array.isArray(part.added) || !Array.isArray(part.removed) || !Array.isArray(part.changed)) {
      return false;
    }
    if (JSON.stringify(canonicalRows(part.added)) !== JSON.stringify(expected?.[spec.name])) return false;
    if (part.removed.length !== 0 || part.changed.length !== 0) return false;
  }
  return true;
}

export function assertAddOnlyDelta(diff, expected, tableSpecs = TABLE_SPECS) {
  if (!verifyAddOnlyDelta(diff, expected, tableSpecs)) {
    throw new AddOnlyDeltaError(
      "refusing add-only replay: diff contains changed/removed rows or unexpected additions",
    );
  }
}

export async function replayAddOnlyDelta({ diff, expected, apply, tableSpecs = TABLE_SPECS }) {
  assertAddOnlyDelta(diff, expected, tableSpecs);
  if (typeof apply !== "function") throw new TypeError("apply function is required");
  return await apply();
}

export const MIXED_ADDED_ROWS = Object.freeze({
  ORDERS: Object.freeze([Object.freeze([103, "mixed", 77])]),
  CUSTOMERS: Object.freeze([]),
});

export function expectedMixedDeltaTables() {
  const out = {};
  for (const spec of TABLE_SPECS) {
    out[spec.name] = canonicalRows(MIXED_ADDED_ROWS[spec.name] ?? []);
  }
  return out;
}

export function expectedMixedTables() {
  return {
    ORDERS: canonicalRows([
      [1, "updated", 999],
      [2, "west", 80],
      [3, "north", 45],
      [101, "east", 30],
      [102, "south", 65],
      [103, "mixed", 77],
    ]),
    CUSTOMERS: canonicalRows([
      [1, "alice"],
      [101, "carol"],
    ]),
  };
}

async function applyMixedMutations(client, admin, names) {
  const orders = TABLE_SPECS.find((spec) => spec.name === "ORDERS");
  const ordersTable = qualified(names.database, SCHEMA_NAME, orders.name);
  const customersTable = qualified(names.database, SCHEMA_NAME, "CUSTOMERS");
  await client.ok(
    admin,
    `UPDATE ${ordersTable} SET REGION = 'updated', AMOUNT = 999 WHERE ID = 1`,
    { operationId: uuid7() },
  );
  await client.ok(admin, `DELETE FROM ${customersTable} WHERE ID = 2`, {
    operationId: uuid7(),
  });
  await client.ok(
    admin,
    buildInsertSql(
      names.database,
      SCHEMA_NAME,
      orders.name,
      orders.columns,
      MIXED_ADDED_ROWS.ORDERS.map((row) => [...row]),
    ),
    { operationId: uuid7() },
  );
}

async function verifySnapshotAtEdge(c, run, active, admin, label, snapshot) {
  const tables = await snapshotTables(active.client, admin, run.names.database);
  const objects = await snapshotObjects(active.client, admin, run.names.database);
  const management = await snapshotManagement(active.client, admin, [
    run.names.roleBase,
    run.names.roleDelta,
  ]);
  ensure(
    c,
    `${run.target}: ${label}`,
    tablesEqual(tables, snapshot.tables) &&
      JSON.stringify(objects) === JSON.stringify(snapshot.objects) &&
      JSON.stringify(management) === JSON.stringify(snapshot.management),
    `rows=${countRows(tables)} objects=${objects.length}`,
  );
  return { tables, objects, management };
}

async function cleanupTargetResources(run, c) {
  const { ctx, target, state, names } = run;
  if (!state.createdDatabase && !state.createdWarehouse) {
    c.check(`${target}: own synthetic SQL resources cleaned up`, true, "none created");
    return;
  }
  let cleanupEdge = state.active;
  let startedTemporaryEdge = false;
  let startedTemporaryEngine = false;
  try {
    if (cleanupEdge === undefined || cleanupEdge === null) {
      if (run.engine === undefined) {
        let engineFailure;
        try {
          await ensureTargetEngine(run, "current");
          startedTemporaryEngine = true;
        } catch (error) {
          engineFailure = error;
          try {
            await ensureTargetEngine(run, "previous");
            startedTemporaryEngine = true;
          } catch {
            // keep the current-engine failure for diagnostics
          }
        }
        if (run.engine === undefined) {
          c.check(
            `${target}: own synthetic SQL resources cleaned up`,
            false,
            `no engine available to drop synthetic database/warehouse${engineFailure ? `: ${engineFailure.message}` : ""}`,
          );
          return;
        }
      }
      const candidates = [
        { sourceRoot: ctx.currentRoot, sourceInfo: ctx.currentInfo, stateDir: state.sourceStateDir, label: "cleanup-current-source" },
        { sourceRoot: ctx.previousRoot, sourceInfo: ctx.previousInfo, stateDir: state.sourceStateDir, label: "cleanup-previous-source" },
        { sourceRoot: ctx.currentRoot, sourceInfo: ctx.currentInfo, stateDir: state.restoreStateDir, label: "cleanup-current-restore" },
      ];
      let lastFailure;
      for (const candidate of candidates) {
        if (!existsSync(candidate.stateDir)) continue;
        try {
          cleanupEdge = await startEdge(run, candidate);
          startedTemporaryEdge = true;
          break;
        } catch (error) {
          lastFailure = error;
        }
      }
      if (cleanupEdge === undefined || cleanupEdge === null) {
        c.check(
          `${target}: own synthetic SQL resources cleaned up`,
          false,
          `no edge available to drop synthetic database/warehouse${lastFailure ? `: ${lastFailure.message}` : ""}`,
        );
        return;
      }
    }
    let token = cleanupEdge.adminToken;
    if (token === undefined) {
      try {
        token = await cleanupEdge.client.session("ADMIN");
        cleanupEdge.adminToken = token;
      } catch (error) {
        c.check(
          `${target}: own synthetic SQL resources cleaned up`,
          false,
          `admin session unavailable: ${error instanceof Error ? error.message : String(error)}`,
        );
        return;
      }
    }
    const result = await cleanupSyntheticResources({
      base: cleanupEdge.baseUrl,
      adminToken: token,
      database: names.database,
      warehouse: names.warehouse,
      createdDatabase: state.createdDatabase,
      createdWarehouse: state.createdWarehouse,
      secrets: ctx.secrets,
      request: (base, adminToken, statement) =>
        cleanupEdge.client.sql(adminToken, statement, { ignoreAbort: true }),
    });
    state.createdDatabase = false;
    state.createdWarehouse = false;
    const ok = result.notes.length === 0;
    c.check(
      `${target}: own synthetic SQL resources cleaned up`,
      ok,
      ok ? `attempted=${result.attempted}` : result.notes.join("; "),
    );
  } finally {
    if (startedTemporaryEdge && cleanupEdge !== undefined && cleanupEdge !== null) {
      await stopEdge(run, cleanupEdge).catch(() => {});
    }
    if (startedTemporaryEngine) {
      await stopTargetEngine(run).catch(() => {});
    }
  }
}

async function runTarget(ctx, target) {
  const names = makeRunNames(target, Date.now(), randomBytes(3).toString("hex"));
  const c = createCollector(target, ctx.secrets);
  const targetDir = join(ctx.work, target);
  mkdirSync(targetDir, { recursive: true, mode: 0o700 });
  const sourceStateDir = join(targetDir, "source-state");
  const backupDir = join(targetDir, "cold-backup");
  const backupStateDir = join(backupDir, "state");
  const restoreStateDir = join(targetDir, "restore-state");
  const targetSecret = randomBytes(32).toString("hex");
  ctx.secrets.push(targetSecret);
  const state = {
    names,
    sourceStateDir,
    restoreStateDir,
    backupDir,
    handles: [],
    active: undefined,
    createdDatabase: false,
    createdWarehouse: false,
  };
  const run = {
    ctx,
    target,
    names,
    state,
    targetDir,
    targetSecret,
    engine: undefined,
    engineUrl: undefined,
  };
  const engineComparison = compareEngines(ctx.previousInfo, ctx.currentInfo);
  let active;
  try {
    console.error(`[${target}] previous engine and version seed`);
    await ensureTargetEngine(run, "previous");
    recordEngineStage(ctx, target, "previous-write", "previous");
    ensure(
      c,
      `${target}: previous engine started for writes`,
      run.engine.binary === "previous" && run.engine.sha256 === ctx.previousInfo.engine.sha256,
      `stage=previous-write binary=previous sha256=${run.engine.sha256}`,
    );
    active = await startEdge(run, {
      sourceRoot: ctx.previousRoot,
      sourceInfo: ctx.previousInfo,
      label: "previous",
      stateDir: sourceStateDir,
    });
    state.active = active;
    let admin = await openAdminSession(run, active);
    const baselineInserts = await seedPreviousTarget(run, active.client, admin, names);
    const baselineTables = await snapshotTables(active.client, admin, names.database);
    const baselineObjects = await snapshotObjects(active.client, admin, names.database);
    const baselineManagement = await snapshotManagement(active.client, admin, [
      names.roleBase,
      names.roleDelta,
    ]);
    ensure(
      c,
      `${target}: previous version creates real SQL synthetic tables`,
      tablesEqual(baselineTables, expectedBaselineTables()) &&
        JSON.stringify(baselineObjects) === JSON.stringify(expectedTableNames()),
      `rows=${countRows(baselineTables)} objects=${baselineObjects.length} engine=previous sha256=${ctx.previousInfo.engine.sha256}`,
    );
    ensure(
      c,
      `${target}: previous version creates baseline role and grants`,
      verifyManagementBaseline(baselineManagement, names),
      `roles=${baselineManagement.roles.length}`,
    );
    const baselineSnapshot = {
      schema: "stage3d-upgrade-snapshot/v1",
      target,
      stage: "previous-write",
      engines: {
        previousSha256: engineComparison.previous.sha256,
        currentSha256: engineComparison.current.sha256,
        sameBinary: engineComparison.sameBinary,
      },
      tables: baselineTables,
      objects: baselineObjects,
      management: baselineManagement,
    };

    console.error(`[${target}] stop and cold backup`);
    await stopEdge(run, active);
    active = undefined;
    c.check(`${target}: previous edge stopped before cold backup`, true, "stopped");
    const stoppedPreviousEngine = await stopTargetEngine(run, "previous-stopped");
    ensure(
      c,
      `${target}: previous engine stopped before current engine start`,
      stoppedPreviousEngine !== undefined && stoppedPreviousEngine.binary === "previous",
      `stage=previous-stopped binary=previous sha256=${ctx.previousInfo.engine.sha256}`,
    );
    const coldManifest = copyTreeVerified(sourceStateDir, backupStateDir);
    writePrivateJson(join(backupDir, "manifest.json"), coldManifest);
    writePrivateJson(join(backupDir, "snapshot.json"), baselineSnapshot);
    ensure(
      c,
      `${target}: cold backup copied stopped state into dedicated temp directory`,
      coldManifest.fileCount > 0 && coldManifest.totalBytes > 0,
      `files=${coldManifest.fileCount}`,
    );

    console.error(`[${target}] current engine restart and verification`);
    await ensureTargetEngine(run, "current");
    recordEngineStage(ctx, target, "current-restart", "current");
    ensure(
      c,
      `${target}: current engine started after previous engine stopped`,
      run.engine.binary === "current" && run.engine.sha256 === ctx.currentInfo.engine.sha256,
      `stage=current-restart previous=${engineComparison.previous.sha256} current=${engineComparison.current.sha256} sameBinary=${engineComparison.sameBinary}`,
    );
    active = await startEdge(run, {
      sourceRoot: ctx.currentRoot,
      sourceInfo: ctx.currentInfo,
      label: "current-source",
      stateDir: sourceStateDir,
    });
    state.active = active;
    admin = await openAdminSession(run, active);
    await activateAdminSession(run, active, admin);
    const currentBaseline = await verifySnapshotAtEdge(
      c,
      run,
      active,
      admin,
      "current version restarts same state and matches previous snapshot",
      baselineSnapshot,
    );
    for (const item of baselineInserts) {
      await active.client.ok(admin, item.sql, { operationId: item.operationId });
    }
    const afterReplay = await snapshotTables(active.client, admin, names.database);
    ensure(
      c,
      `${target}: previous operation id replay does not double-apply`,
      tablesEqual(afterReplay, baselineTables) &&
        JSON.stringify(currentBaseline.management) === JSON.stringify(baselineManagement),
      `rows=${countRows(afterReplay)}`,
    );

    console.error(`[${target}] resume writes`);
    await resumeWrites(run, active.client, admin, names);
    const sourceResumedTables = await snapshotTables(active.client, admin, names.database);
    const sourceResumedObjects = await snapshotObjects(active.client, admin, names.database);
    const sourceResumedManagement = await snapshotManagement(active.client, admin, [
      names.roleBase,
      names.roleDelta,
    ]);
    ensure(
      c,
      `${target}: resumed writes contain only the expected added rows`,
      tablesEqual(sourceResumedTables, expectedResumedTables()) &&
        JSON.stringify(sourceResumedObjects) === JSON.stringify(baselineObjects),
      `rows=${countRows(sourceResumedTables)}`,
    );
    const sourceManagementDelta = diffManagementSnapshots(baselineManagement, sourceResumedManagement);
    ensure(
      c,
      `${target}: resumed writes add only the expected role and grants`,
      verifyManagementDelta(sourceManagementDelta, names),
      `addedRoles=${sourceManagementDelta.rolesAdded.map((role) => role.name).join(",")}`,
    );
    const sourceResumedSnapshot = {
      tables: sourceResumedTables,
      objects: sourceResumedObjects,
      management: sourceResumedManagement,
    };
    void sourceResumedSnapshot;
    await stopEdge(run, active);
    active = undefined;
    ensure(c, `${target}: source resumed state stopped before restore`, true, "stopped");

    console.error(`[${target}] restore cold backup to empty destination`);
    const restoredManifestOnDisk = readPrivateJson(join(backupDir, "manifest.json"));
    const restoredSnapshot = readPrivateJson(join(backupDir, "snapshot.json"));
    ensure(
      c,
      `${target}: cold backup metadata reloads from disk`,
      sameManifest(restoredManifestOnDisk, coldManifest) &&
        JSON.stringify(restoredSnapshot) === JSON.stringify(baselineSnapshot),
      `files=${coldManifest.fileCount}`,
    );
    const restoredManifest = copyTreeVerified(backupStateDir, restoreStateDir, {
      expectedManifest: restoredManifestOnDisk,
    });
    ensure(
      c,
      `${target}: cold backup restored into empty destination and manifest matches`,
      sameManifest(restoredManifest, restoredManifestOnDisk) && restoredManifest.fileCount > 0,
      `files=${restoredManifest.fileCount}`,
    );
    active = await startEdge(run, {
      sourceRoot: ctx.currentRoot,
      sourceInfo: ctx.currentInfo,
      label: "current-destination",
      stateDir: restoreStateDir,
    });
    state.active = active;
    admin = await openAdminSession(run, active);
    await activateAdminSession(run, active, admin);
    const destInitialObjects = await snapshotObjects(active.client, admin, names.database);
    const destInitialManagement = await snapshotManagement(active.client, admin, [
      names.roleBase,
      names.roleDelta,
    ]);
    ensure(
      c,
      `${target}: restored destination control state matches backup`,
      JSON.stringify(destInitialObjects) === JSON.stringify(restoredSnapshot.objects) &&
        JSON.stringify(destInitialManagement) === JSON.stringify(restoredSnapshot.management),
      `objects=${destInitialObjects.length} roles=${destInitialManagement.roles.length}`,
    );
    await restoreLogicalTables(active.client, admin, names.database, restoredSnapshot.tables);
    const destRestoredTables = await snapshotTables(
      active.client,
      admin,
      names.database,
      RESTORED_SUFFIX,
    );
    ensure(
      c,
      `${target}: restored backup tables match cold backup snapshot`,
      tablesEqual(destRestoredTables, restoredSnapshot.tables),
      `rows=${countRows(destRestoredTables)}`,
    );

    const liveDiff = diffTableMap(TABLE_SPECS, destRestoredTables, sourceResumedTables);
    const expectedDelta = expectedDeltaTables();
    ensure(
      c,
      `${target}: diff between resumed source and restored backup is exactly added rows`,
      verifyAddOnlyDelta(liveDiff, expectedDelta),
      `addedRows=${Object.fromEntries(Object.entries(liveDiff).map(([key, value]) => [key, value.added.length]))}`,
    );
    console.error(`[${target}] replay only added rows and management delta`);
    const appliedFirst = await replayAddOnlyDelta({
      diff: liveDiff,
      expected: expectedDelta,
      apply: () => replayDeltaRows(active.client, admin, names, liveDiff),
    });
    const destAfterFirst = await snapshotTables(
      active.client,
      admin,
      names.database,
      RESTORED_SUFFIX,
    );
    ensure(
      c,
      `${target}: delta rows replayed into restored tables match resumed source`,
      tablesEqual(destAfterFirst, sourceResumedTables),
      `applied=${JSON.stringify(appliedFirst)} rows=${countRows(destAfterFirst)}`,
    );
    const appliedSecond = await replayDeltaRows(active.client, admin, names, liveDiff);
    const destAfterSecond = await snapshotTables(
      active.client,
      admin,
      names.database,
      RESTORED_SUFFIX,
    );
    ensure(
      c,
      `${target}: second delta replay does not double-apply`,
      tablesEqual(destAfterSecond, destAfterFirst) &&
        JSON.stringify(appliedSecond) === JSON.stringify(appliedFirst),
      `rows=${countRows(destAfterSecond)}`,
    );
    const destManagementDelta = diffManagementSnapshots(destInitialManagement, sourceResumedManagement);
    ensure(
      c,
      `${target}: management diff between restored backup and resumed source is only added role and grants`,
      verifyManagementDelta(destManagementDelta, names),
      `addedRoles=${destManagementDelta.rolesAdded.map((role) => role.name).join(",")}`,
    );
    await replayManagementDelta(active.client, admin, names);
    const destFinalManagement = await snapshotManagement(active.client, admin, [
      names.roleBase,
      names.roleDelta,
    ]);
    const deltaRoleCount = destFinalManagement.roles.filter(
      (role) => role.name === names.roleDelta,
    ).length;
    ensure(
      c,
      `${target}: management delta replay matches resumed source without duplicates`,
      JSON.stringify(destFinalManagement) === JSON.stringify(sourceResumedManagement) &&
        deltaRoleCount === 1,
      `roles=${destFinalManagement.roles.length}`,
    );
    const originalViaDestination = await snapshotTables(active.client, admin, names.database);
    ensure(
      c,
      `${target}: restore replay leaves source original tables untouched`,
      tablesEqual(originalViaDestination, sourceResumedTables),
      `rows=${countRows(originalViaDestination)}`,
    );

    console.error(`[${target}] mixed update/delete guard`);
    await applyMixedMutations(active.client, admin, names);
    const mixedSourceTables = await snapshotTables(active.client, admin, names.database);
    ensure(
      c,
      `${target}: real SQL mixed update/delete scenario is applied to source`,
      tablesEqual(mixedSourceTables, expectedMixedTables()),
      `rows=${countRows(mixedSourceTables)}`,
    );
    const destBeforeMixed = await snapshotTables(
      active.client,
      admin,
      names.database,
      RESTORED_SUFFIX,
    );
    const mixedDiff = diffTableMap(TABLE_SPECS, destBeforeMixed, mixedSourceTables);
    const mixedExpectedDelta = expectedMixedDeltaTables();
    const mixedAddOnlyDiff = Object.fromEntries(
      TABLE_SPECS.map((spec) => [
        spec.name,
        { added: mixedDiff[spec.name]?.added ?? [], removed: [], changed: [] },
      ]),
    );
    ensure(
      c,
      `${target}: mixed addition-only diff passes guard with independent mixed expectations`,
      verifyAddOnlyDelta(mixedAddOnlyDiff, mixedExpectedDelta),
      `addedRows=${Object.fromEntries(
        Object.entries(mixedAddOnlyDiff).map(([key, value]) => [key, value.added.length]),
      )}`,
    );
    const mixedChangedRows = TABLE_SPECS.flatMap((spec) => mixedDiff[spec.name]?.changed ?? []);
    const mixedRemovedRows = TABLE_SPECS.flatMap((spec) => mixedDiff[spec.name]?.removed ?? []);
    ensure(
      c,
      `${target}: mixed scenario has one actual changed row and one actual removed row`,
      mixedChangedRows.length === 1 &&
        mixedChangedRows[0]?.key === "1" &&
        mixedRemovedRows.length === 1 &&
        String(mixedRemovedRows[0]?.[0]) === "2",
      `changed=${mixedChangedRows.length} removed=${mixedRemovedRows.length}`,
    );
    let mixedGuardError;
    try {
      await replayAddOnlyDelta({
        diff: mixedDiff,
        expected: mixedExpectedDelta,
        apply: () => replayDeltaRows(active.client, admin, names, mixedDiff),
      });
    } catch (error) {
      mixedGuardError = error;
    }
    ensure(
      c,
      `${target}: mixed update/delete diff is rejected before add-only replay`,
      mixedGuardError instanceof AddOnlyDeltaError,
      mixedGuardError instanceof AddOnlyDeltaError
        ? mixedGuardError.message
        : "add-only guard did not reject the mixed update/delete diff",
    );
    const destAfterMixedAttempt = await snapshotTables(
      active.client,
      admin,
      names.database,
      RESTORED_SUFFIX,
    );
    const sourceAfterMixedAttempt = await snapshotTables(active.client, admin, names.database);
    ensure(
      c,
      `${target}: rejected mixed replay leaves restored destination rows unchanged`,
      tablesEqual(destAfterMixedAttempt, destBeforeMixed),
      `rows=${countRows(destAfterMixedAttempt)}`,
    );
    ensure(
      c,
      `${target}: rejected mixed replay leaves source rows unchanged`,
      tablesEqual(sourceAfterMixedAttempt, mixedSourceTables),
      `rows=${countRows(sourceAfterMixedAttempt)}`,
    );
  } catch (error) {
    if (!(error instanceof StopTarget)) {
      c.check(
        `${target}: flow completed`,
        false,
        redactSecrets(error instanceof Error ? error.message : String(error), ctx.secrets),
      );
    }
  } finally {
    try {
      await cleanupTargetResources(run, c);
    } catch (error) {
      c.check(
        `${target}: own synthetic SQL resources cleaned up`,
        false,
        `cleanup error: ${error instanceof Error ? error.message : String(error)}`,
      );
    }
    if (state.active !== undefined) {
      try {
        await stopEdge(run, state.active);
      } catch {
        // Continue stopping remaining own handles below.
      }
      state.active = undefined;
    }
    for (const handle of [...state.handles]) {
      try {
        await stopManaged(ctx, handle);
      } catch {
        // Each own handle is stopped independently.
      }
    }
    state.handles.length = 0;
    if (active !== undefined) {
      try {
        await stopManaged(ctx, active.handle);
      } catch {
        // already stopped
      }
    }
    try {
      await stopTargetEngine(run);
    } catch {
      // final stopAllProcesses retries any remaining own engine process
    }
  }
  return c;
}

async function main(argv) {
  let parsed;
  try {
    parsed = parseArgs(argv);
  } catch (error) {
    if (error instanceof UsageError) {
      console.error(`NG: ${error.message}`);
      printUsage();
      return error.exitCode;
    }
    throw error;
  }
  if (parsed.help) {
    printUsage();
    return 0;
  }
  let currentInfo;
  let previousInfo;
  try {
    previousInfo = validateSourceRoot(parsed.previous, "previous");
    currentInfo = validateSourceRoot(ROOT, "current");
    assertDistinctRoots(ROOT, parsed.previous);
  } catch (error) {
    if (error instanceof UsageError) {
      console.error(`NG: ${error.message}`);
      return error.exitCode;
    }
    throw error;
  }
  const work = mkdtempSync(join(tmpdir(), WORK_PREFIX));
  chmodSync(work, 0o700);
  const ctx = makeRunContext({
    currentRoot: ROOT,
    previousRoot: previousInfo.root,
    previousInfo,
    currentInfo,
    work,
  });
  ctx.secrets.push(ISOLATED_S3_SECRET_ACCESS_KEY);
  let interrupted = null;
  const onSignal = (signal) => {
    if (interrupted !== null) return;
    interrupted = signal === "SIGINT" ? 130 : 143;
    ctx.abortController.abort(new Error("interrupted"));
  };
  const handlers = {
    SIGINT: () => onSignal("SIGINT"),
    SIGTERM: () => onSignal("SIGTERM"),
  };
  process.on("SIGINT", handlers.SIGINT);
  process.on("SIGTERM", handlers.SIGTERM);
  const results = [];
  let fatalError;
  try {
    console.error(`== stage3d upgrade run ${ctx.runId}`);
    console.error(`== isolated engine ${ISOLATED_CATALOG_URI} / ${ISOLATED_S3_ENDPOINT}`);
    for (const target of TARGETS) {
      const result = await runTarget(ctx, target);
      results.push(result);
      console.error(
        `[${target}] required=${result.requiredPassed}/${result.requiredTotal} failed=${result.failures.length}`,
      );
    }
  } catch (error) {
    fatalError = redactSecrets(
      error instanceof Error ? error.message : String(error),
      ctx.secrets,
    );
  } finally {
    await stopAllProcesses(ctx);
    try {
      safeRemoveWorkDir(work);
    } catch (error) {
      results.push({
        target: "cleanup",
        checks: [],
        failures: [
          {
            check: "remove dedicated temporary work directory",
            detail: redactSecrets(error instanceof Error ? error.message : String(error), ctx.secrets),
          },
        ],
        requiredTotal: 0,
        requiredPassed: 0,
      });
    }
    process.removeListener("SIGINT", handlers.SIGINT);
    process.removeListener("SIGTERM", handlers.SIGTERM);
  }
  const failures = results.flatMap((result) =>
    result.failures.map((failure) => ({ target: result.target, ...failure })),
  );
  if (fatalError !== undefined) {
    failures.push({ target: "run", check: "engine and target harness", detail: fatalError });
  }
  const report = {
    schema: "stage3d-upgrade/v1",
    run: ctx.runId,
    targets: TARGETS,
    engines: buildEngineRecord(previousInfo, currentInfo, ctx.engineStages),
    requiredTotal: results.reduce((sum, result) => sum + result.requiredTotal, 0),
    requiredPassed: results.reduce((sum, result) => sum + result.requiredPassed, 0),
    checks: results.flatMap((result) =>
      result.checks.map((check) => ({ target: result.target, ...check })),
    ),
    failures,
  };
  process.stdout.write(JSON.stringify(report, null, 2) + "\n");
  if (interrupted !== null) return interrupted;
  if (failures.length > 0) return 1;
  return 0;
}

export function isDirectExecution(entryPath = process.argv[1], modulePath = MODULE_PATH) {
  if (
    typeof entryPath !== "string" ||
    entryPath.length === 0 ||
    typeof modulePath !== "string" ||
    modulePath.length === 0
  ) {
    return false;
  }
  try {
    return realpathSync(entryPath) === realpathSync(modulePath);
  } catch {
    try {
      return resolve(entryPath) === resolve(modulePath);
    } catch {
      return false;
    }
  }
}

if (isDirectExecution()) {
  main(process.argv.slice(2)).then(
    (code) => {
      process.exitCode = code;
    },
    (error) => {
      const name = error instanceof Error && error.name ? error.name : "Error";
      console.error(`NG: unexpected harness failure (${name})`);
      process.exitCode = 1;
    },
  );
}

export { main };
