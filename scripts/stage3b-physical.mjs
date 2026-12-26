#!/usr/bin/env node
// Stage 3B physical restore trial (3B-03/04 local completion).
//
// Uses only prebuilt local artifacts and the existing fixed local development
// services at localhost:8181 (Lakekeeper) and localhost:8333 (SeaweedFS).
// Creates a random synthetic table and a shared (zero-copy) CLONE in the real
// local engine, moves them with deploy/cloudflare/restore_iceberg.py to two
// separate new empty buckets, reads back the actual manifest and Parquet
// objects, and verifies physical rows via DuckDB. It never touches existing
// data outside its random namespace/roots and new temporary buckets, and
// cleans up everything it creates.
import { spawn, spawnSync } from "node:child_process";
import { createServer } from "node:http";
import { randomBytes, randomUUID, createHash } from "node:crypto";
import {
  copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { setTimeout as sleep } from "node:timers/promises";
import { gunzipSync } from "node:zlib";
import { AwsClient } from "../apps/edge/node_modules/aws4fetch/dist/aws4fetch.esm.mjs";

const root = resolve(fileURLToPath(new URL("..", import.meta.url)));

const LAKEKEEPER = "http://localhost:8181";
const S3_ENDPOINT = "http://localhost:8333";
const S3_ACCESS = "shirokuma-dev";
const S3_SECRET = "shirokuma-dev-secret";
const S3_REGION = "us-east-1";
const WAREHOUSE_NAME = "shirokuma";
const SOURCE_BUCKET = "warehouse";
const TABLE_KEY_RE = /^[A-Za-z0-9_]+\/tables\/[A-Za-z0-9_]+$/;
const KEY_RE = /^[A-Za-z0-9_./-]+$/;
const CHECKSUM_RE = /^[0-9a-f]{64}$/;
const BUCKET_RE = /^[a-z0-9][a-z0-9-]{1,61}[a-z0-9]$/;

export function sha256(data) {
  return createHash("sha256").update(data).digest("hex");
}

export function parseS3Uri(uri, expectedBucket) {
  if (typeof uri !== "string" || !uri.startsWith("s3://")) throw new Error(`invalid s3 URI: ${uri}`);
  const rest = uri.slice(5);
  const slash = rest.indexOf("/");
  if (slash <= 0) throw new Error(`invalid s3 URI: ${uri}`);
  const bucket = rest.slice(0, slash);
  const key = rest.slice(slash + 1);
  if (!BUCKET_RE.test(bucket)) throw new Error(`invalid bucket in URI: ${uri}`);
  if (!key || !KEY_RE.test(key) || key.split("/").some((part) => part === "" || part === "." || part === "..")) {
    throw new Error(`unsafe key in URI: ${uri}`);
  }
  if (expectedBucket !== undefined && bucket !== expectedBucket) {
    throw new Error(`foreign bucket ${bucket} (expected ${expectedBucket}) in ${uri}`);
  }
  return { bucket, key };
}

export function assertDedicatedPrefix(prefix) {
  if (typeof prefix !== "string" || !prefix.endsWith("/")) {
    throw new Error(`dedicated prefix must end with '/': ${prefix}`);
  }
  const trimmed = prefix.slice(0, -1);
  if (!trimmed || !KEY_RE.test(trimmed) || trimmed.split("/").some((part) => part === "" || part === "." || part === "..")) {
    throw new Error(`invalid dedicated prefix: ${prefix}`);
  }
  return prefix;
}

export function assertKeysUnderPrefix(prefix, keys) {
  assertDedicatedPrefix(prefix);
  if (!Array.isArray(keys)) throw new Error("key listing must be an array");
  const outside = keys.filter((key) => {
    if (typeof key !== "string" || !key.startsWith(prefix) || key.length === prefix.length) return true;
    if (!KEY_RE.test(key)) return true;
    return key.split("/").some((part) => part === "" || part === "." || part === "..");
  });
  if (outside.length > 0) {
    throw new Error(
      `refusing cleanup: keys outside dedicated prefix ${prefix}: ${outside.slice(0, 5).join(", ")}`,
    );
  }
}

export function makeTableKey(namespace, table) {
  const key = `${namespace}/tables/${table}`;
  if (!TABLE_KEY_RE.test(key)) throw new Error(`invalid table key: ${key}`);
  return key;
}

export function buildBackupIndex({ bucket, tables, objects }) {
  if (!BUCKET_RE.test(bucket)) throw new Error(`invalid bucket: ${bucket}`);
  if (typeof tables !== "object" || tables === null || Object.keys(tables).length === 0) {
    throw new Error("empty tables inventory");
  }
  for (const [name, uri] of Object.entries(tables)) {
    if (!TABLE_KEY_RE.test(name)) throw new Error(`invalid table key: ${name}`);
    if (!uri.endsWith(".metadata.json")) throw new Error(`invalid table metadata URI: ${uri}`);
    parseS3Uri(uri, bucket);
  }
  if (typeof objects !== "object" || objects === null || Object.keys(objects).length === 0) {
    throw new Error("empty object inventory");
  }
  const sortedObjects = {};
  for (const [key, checksum] of Object.entries(objects).sort(([a], [b]) => a.localeCompare(b))) {
    if (!KEY_RE.test(key) || key.split("/").some((part) => part === "" || part === "." || part === "..")) {
      throw new Error(`unsafe object key: ${key}`);
    }
    if (!CHECKSUM_RE.test(checksum)) throw new Error(`invalid checksum for ${key}`);
    sortedObjects[key] = checksum;
  }
  return { bucket, quiescent: true, unsettled: 0, tables, objects: sortedObjects };
}

function log(message) {
  console.error(`[3b-physical] ${message}`);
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

function minimalChildEnv(extra = {}) {
  return {
    PATH: process.env.PATH ?? "/usr/bin:/bin",
    HOME: process.env.HOME ?? "/tmp",
    TMPDIR: extra.TMPDIR ?? tmpdir(),
    TMP: extra.TMPDIR ?? tmpdir(),
    TEMP: extra.TMPDIR ?? tmpdir(),
    CI: "1",
    NO_COLOR: "1",
    ...extra,
  };
}

function startProcess(name, command, args, env) {
  const recent = [];
  const child = spawn(command, args, {
    cwd: root,
    env,
    stdio: ["ignore", "pipe", "pipe"],
  });
  const capture = (chunk) => {
    recent.push(chunk.toString());
    if (recent.length > 120) recent.shift();
  };
  child.stdout?.on("data", capture);
  child.stderr?.on("data", capture);
  const exited = new Promise((resolveExit) => {
    child.once("exit", (code, signal) => resolveExit({ code, signal }));
  });
  return {
    name,
    child,
    exited,
    tail() { return recent.join("").slice(-4000); },
    async stop() {
      if (child.exitCode !== null || child.signalCode !== null) return exited;
      child.kill("SIGTERM");
      const timer = setTimeout(() => child.kill("SIGKILL"), 4000);
      try {
        return await exited;
      } finally {
        clearTimeout(timer);
      }
    },
  };
}

async function waitForHttp(url, proc, label, timeoutMs = 30000) {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    if (proc.child.exitCode !== null || proc.child.signalCode !== null) {
      throw new Error(`${label} exited before readiness\n${proc.tail()}`);
    }
    try {
      const res = await fetch(url, { signal: AbortSignal.timeout(1000) });
      if (res.ok) {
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

async function fetchJson(url, options = {}) {
  const res = await fetch(url, {
    ...options,
    headers: { "content-type": "application/json", ...(options.headers ?? {}) },
  });
  const text = await res.text();
  let body;
  try {
    body = text ? JSON.parse(text) : undefined;
  } catch {
    body = text;
  }
  return { status: res.status, body, headers: res.headers };
}

async function lakekeeperWarehouse() {
  const res = await fetchJson(`${LAKEKEEPER}/management/v1/warehouse`);
  if (res.status !== 200) throw new Error(`Lakekeeper warehouse query failed: ${res.status}`);
  const found = (res.body?.warehouses ?? []).find((w) => w.name === WAREHOUSE_NAME);
  if (!found) throw new Error(`local Lakekeeper warehouse ${WAREHOUSE_NAME} not found`);
  if (found["storage-profile"]?.bucket !== SOURCE_BUCKET) {
    throw new Error(`unexpected source bucket: ${found["storage-profile"]?.bucket}`);
  }
  const prefix = found.id ?? found["warehouse-id"];
  if (typeof prefix !== "string" || !prefix) throw new Error("Lakekeeper warehouse id missing");
  return { prefix, warehouse: found };
}

async function lakeLoadTable(prefix, namespace, table) {
  const res = await fetchJson(
    `${LAKEKEEPER}/catalog/v1/${prefix}/namespaces/${encodeURIComponent(namespace)}/tables/${encodeURIComponent(table)}`,
  );
  return res;
}

async function lakeDropTable(prefix, namespace, table) {
  const res = await fetch(
    `${LAKEKEEPER}/catalog/v1/${prefix}/namespaces/${encodeURIComponent(namespace)}/tables/${encodeURIComponent(table)}?purgeRequested=false`,
    { method: "DELETE" },
  );
  await res.body?.cancel().catch(() => {});
  return res.status;
}

async function lakeDropNamespace(prefix, namespace) {
  const res = await fetch(
    `${LAKEKEEPER}/catalog/v1/${prefix}/namespaces/${encodeURIComponent(namespace)}`,
    { method: "DELETE" },
  );
  await res.body?.cancel().catch(() => {});
  return res.status;
}

function localS3Client() {
  return new AwsClient({
    service: "s3",
    region: S3_REGION,
    accessKeyId: S3_ACCESS,
    secretAccessKey: S3_SECRET,
    retries: 0,
  });
}

function decodeXml(text) {
  return text
    .replaceAll("&amp;", "&")
    .replaceAll("&lt;", "<")
    .replaceAll("&gt;", ">")
    .replaceAll("&quot;", '"')
    .replaceAll("&apos;", "'");
}

async function listBucket(client, bucket, prefix = "") {
  const keys = [];
  let token;
  for (;;) {
    const url = new URL(`${S3_ENDPOINT}/${bucket}`);
    url.searchParams.set("list-type", "2");
    url.searchParams.set("max-keys", "1000");
    if (prefix) url.searchParams.set("prefix", prefix);
    if (token) url.searchParams.set("continuation-token", token);
    const res = await client.fetch(url.toString(), { method: "GET" });
    if (!res.ok) {
      const text = await res.text().catch(() => "");
      throw new Error(`list ${bucket}/${prefix}: ${res.status} ${text.slice(0, 200)}`);
    }
    const xml = await res.text();
    for (const match of xml.matchAll(/<Key>([^<]+)<\/Key>/g)) keys.push(decodeXml(match[1]));
    if (!/<IsTruncated>true<\/IsTruncated>/i.test(xml)) break;
    const next = xml.match(/<NextContinuationToken>([^<]+)<\/NextContinuationToken>/);
    if (!next) throw new Error(`truncated list ${bucket} has no continuation token`);
    token = decodeXml(next[1]);
  }
  return keys;
}

function objectUrl(bucket, key) {
  return `${S3_ENDPOINT}/${bucket}/${key.split("/").map(encodeURIComponent).join("/")}`;
}

async function getObject(client, bucket, key) {
  const res = await client.fetch(objectUrl(bucket, key), { method: "GET" });
  if (!res.ok) {
    const text = await res.text().catch(() => "");
    throw new Error(`get ${bucket}/${key}: ${res.status} ${text.slice(0, 200)}`);
  }
  return Buffer.from(await res.arrayBuffer());
}

async function deleteObject(client, bucket, key) {
  const res = await client.fetch(objectUrl(bucket, key), { method: "DELETE" });
  await res.body?.cancel().catch(() => {});
  return res.status;
}

function decodeMetadata(raw) {
  const compressed = raw.length >= 2 && raw[0] === 0x1f && raw[1] === 0x8b;
  return JSON.parse((compressed ? gunzipSync(raw) : raw).toString("utf8"));
}

function pythonEnv() {
  return minimalChildEnv({ UV_OFFLINE: "1" });
}

function runUvPython(args, label) {
  const result = spawnSync(
    "uv",
    ["run", "--offline", "--with", "fastavro==1.14.0", "python", "-B", ...args],
    { cwd: root, env: pythonEnv(), encoding: "utf8", maxBuffer: 64 * 1024 * 1024 },
  );
  if (result.error) throw new Error(`${label}: ${result.error.message}`);
  if (result.status !== 0) {
    throw new Error(
      `${label} failed (exit ${result.status})\n${result.stderr?.slice(-3000) ?? ""}\n${result.stdout?.slice(-1000) ?? ""}`,
    );
  }
  return result.stdout;
}

function runRestoreStage(sourceDir, targetBucket, outputDir, label) {
  runUvPython(
    [
      "deploy/cloudflare/restore_iceberg.py",
      "stage",
      sourceDir,
      targetBucket,
      outputDir,
      "--part-bytes",
      "4096",
      "--part-objects",
      "4",
    ],
    label,
  );
}

function writeObjects(objectsDir, objects) {
  for (const [key, data] of objects) {
    const path = join(objectsDir, key);
    mkdirSync(dirname(path), { recursive: true });
    writeFileSync(path, data);
  }
}

function listFilesRecursive(base) {
  const out = [];
  const walk = (dir) => {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const path = join(dir, entry.name);
      if (entry.isSymbolicLink()) throw new Error(`unexpected symlink in local bucket: ${path}`);
      if (entry.isDirectory()) walk(path);
      else if (entry.isFile()) out.push(path);
      else throw new Error(`unexpected entry in local bucket: ${path}`);
    }
  };
  walk(base);
  return out;
}

async function uploadAndReadBack(client, stageOutput, bucket, bucketDir, backupDir, label) {
  const index = JSON.parse(readFileSync(join(stageOutput, "index.json"), "utf8"));
  if (index.bucket !== bucket) throw new Error(`${label}: stage index bucket mismatch`);
  // The prompt permits representing each separate empty destination bucket as
  // a fresh local directory. It is created empty and only then filled.
  mkdirSync(bucketDir, { recursive: false });
  const before = listFilesRecursive(bucketDir);
  if (before.length !== 0) throw new Error(`${label}: destination bucket directory is not empty`);
  const expectedKeys = Object.keys(index.objects).sort();
  for (const key of expectedKeys) {
    const local = join(stageOutput, "objects", key);
    const data = readFileSync(local);
    if (sha256(data) !== index.objects[key]) throw new Error(`${label}: local staged object mismatch ${key}`);
    const dst = join(bucketDir, key);
    mkdirSync(dirname(dst), { recursive: true });
    copyFileSync(local, dst);
  }
  const bucketKeys = listFilesRecursive(bucketDir)
    .map((path) => path.slice(bucketDir.length + 1).split("\\").join("/"))
    .sort();
  if (JSON.stringify(bucketKeys) !== JSON.stringify(expectedKeys)) {
    throw new Error(`${label}: destination bucket listing differs from stage index`);
  }
  const readback = new Map();
  const hashes = {};
  for (const key of bucketKeys) {
    const data = readFileSync(join(bucketDir, key));
    const digest = sha256(data);
    if (digest !== index.objects[key]) throw new Error(`${label}: read-back checksum mismatch ${key}`);
    readback.set(key, data);
    hashes[key] = digest;
  }
  writeObjects(join(backupDir, "objects"), [...readback.entries()].sort(([a], [b]) => a.localeCompare(b)));
  const backupIndex = buildBackupIndex({ bucket, tables: index.tables, objects: hashes });
  writeFileSync(join(backupDir, "index.json"), JSON.stringify(backupIndex));
  return { index, backupIndex };
}

export async function main() {
  const runId = randomBytes(5).toString("hex");
  const work = mkdtempSync(join(tmpdir(), "shirokuma-3bphys-"));
  const tmp = join(work, "tmp");
  mkdirSync(tmp, { recursive: true });
  mkdirSync(join(work, "home"), { recursive: true });
  const processes = [];
  const state = {
    prefix: undefined,
    namespace: `d_${randomUUID().replaceAll("-", "")}`,
    sourceTable: `t_${randomUUID().replaceAll("-", "")}`,
    cloneTable: `t_${randomUUID().replaceAll("-", "")}`,
    roots: new Set(),
    roots: new Set(),
    destBuckets: [],
    work,
  };
  const s3 = localS3Client();
  let report;
  let failure;
  let engine = null;
  try {
    const warehouseInfo = await lakekeeperWarehouse();
    state.prefix = warehouseInfo.prefix;
    log(`local Lakekeeper warehouse ready (prefix ${state.prefix.slice(0, 8)}…)`);

    // Refuse to run if the random names already exist; never reuse or alter existing resources.
    const nsCheck = await fetch(
      `${LAKEKEEPER}/catalog/v1/${state.prefix}/namespaces/${encodeURIComponent(state.namespace)}`,
    );
    await nsCheck.body?.cancel().catch(() => {});
    if (nsCheck.status !== 404) throw new Error(`random namespace unexpectedly exists (${nsCheck.status})`);
    for (const table of [state.sourceTable, state.cloneTable]) {
      const check = await lakeLoadTable(state.prefix, state.namespace, table);
      if (check.status !== 404) throw new Error(`random table ${table} unexpectedly exists (${check.status})`);
    }

    const engineBin = existsSync(join(root, "target/debug/shirokuma-server"))
      ? join(root, "target/debug/shirokuma-server")
      : join(root, "target/release/shirokuma-server");
    if (!existsSync(engineBin)) throw new Error("prebuilt target/debug or target/release shirokuma-server not found");
    const enginePort = await freePort();
    const engineUrl = `http://127.0.0.1:${enginePort}`;
    engine = startProcess(
      "engine",
      engineBin,
      [],
      minimalChildEnv({
        TMPDIR: tmp,
        HOME: join(work, "home"),
        SHIROKUMA_LISTEN: `127.0.0.1:${enginePort}`,
        SHIROKUMA_CATALOG_TYPE: "lakekeeper",
        SHIROKUMA_CATALOG_VERSION: "0.15.1",
        SHIROKUMA_CATALOG_URI: `${LAKEKEEPER}/catalog`,
        SHIROKUMA_WAREHOUSE: WAREHOUSE_NAME,
        SHIROKUMA_S3_ENDPOINT: S3_ENDPOINT,
        SHIROKUMA_S3_REGION: S3_REGION,
        SHIROKUMA_S3_ACCESS_KEY_ID: S3_ACCESS,
        SHIROKUMA_S3_SECRET_ACCESS_KEY: S3_SECRET,
        SHIROKUMA_S3_PATH_STYLE: "true",
      }),
    );
    processes.push(engine);
    await waitForHttp(`${engineUrl}/healthz`, engine, "local engine");
    log(`local engine ready on dynamic port ${enginePort}`);

    const opCreate = randomUUID();
    const created = await fetchJson(`${engineUrl}/v1/tables`, {
      method: "POST",
      body: JSON.stringify({
        namespace: state.namespace,
        table: state.sourceTable,
        row_identity: true,
        operation_id: opCreate,
        columns: [
          { name: "ID", logical_type: "BIGINT" },
          { name: "LABEL", logical_type: "VARCHAR" },
        ],
      }),
    });
    if (created.status !== 201) throw new Error(`create table failed: ${created.status} ${JSON.stringify(created.body)}`);
    log(`created synthetic table ${state.namespace}/${state.sourceTable}`);

    const binding = { name: "PHYS.S.T", namespace: state.namespace, table: state.sourceTable };
    async function insert(sql, label) {
      const res = await fetch(`${engineUrl}/v1/statements`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ sql, bindings: [binding], operation_id: randomUUID() }),
      });
      const buffer = await res.arrayBuffer();
      if (res.status !== 200) {
        throw new Error(`${label} failed: ${res.status} ${Buffer.from(buffer).toString("utf8").slice(0, 500)}`);
      }
      const snapshot = res.headers.get("x-shirokuma-committed-snapshot");
      if (!snapshot) throw new Error(`${label}: missing committed snapshot header`);
      return snapshot;
    }
    const batch1 = [
      ["1", "one"], ["2", "two"], ["3", "three"],
    ];
    const batch2 = [
      ["4", "four"], ["5", "five"],
    ];
    const batch3 = [
      ["6", "six"], ["7", "seven"],
    ];
    await insert(
      "INSERT INTO PHYS.S.T VALUES (1, 'one'), (2, 'two'), (3, 'three')",
      "insert batch 1",
    );
    await insert(
      "INSERT INTO PHYS.S.T VALUES (4, 'four'), (5, 'five')",
      "insert batch 2",
    );
    log("inserted two synthetic batches through the real engine");

    const evidence = `shirokuma.op.${randomBytes(16).toString("hex")}.0`;
    const cloneTable = {
      namespace: state.namespace,
      table: state.sourceTable,
      target_namespace: state.namespace,
      target: state.cloneTable,
      evidence,
      schema_id: null,
      history: null,
    };
    const plan = await fetchJson(`${engineUrl}/v1/clone`, {
      method: "POST",
      body: JSON.stringify({ stage: "plan", table: cloneTable }),
    });
    if (plan.status !== 200 || !plan.body?.plan) {
      throw new Error(`clone plan failed: ${plan.status} ${JSON.stringify(plan.body)}`);
    }
    const planDoc = plan.body.plan;
    const rootUri = parseS3Uri(planDoc.root, SOURCE_BUCKET);
    state.roots.add(rootUri.key.replace(/\/+$/, "") + "/");
    const register = await fetchJson(`${engineUrl}/v1/clone`, {
      method: "POST",
      body: JSON.stringify({ stage: "register", table: cloneTable, plan: planDoc }),
    });
    if (register.status !== 200 || register.body?.failure || register.body?.rejected) {
      throw new Error(`clone register failed: ${register.status} ${JSON.stringify(register.body)}`);
    }
    const inspect = await fetchJson(`${engineUrl}/v1/clone`, {
      method: "POST",
      body: JSON.stringify({ stage: "inspect", table: cloneTable, plan: planDoc }),
    });
    if (inspect.status !== 200 || inspect.body?.confirmed !== true) {
      throw new Error(`clone inspect failed: ${inspect.status} ${JSON.stringify(inspect.body)}`);
    }
    log(`created shared CLONE ${state.cloneTable} via real engine registerTable`);

    await insert("INSERT INTO PHYS.S.T VALUES (6, 'six'), (7, 'seven')", "insert batch 3");
    const expectedSnapshots = {
      "1": batch1,
      "2": [...batch1, ...batch2],
      "3": [...batch1, ...batch2, ...batch3],
    };
    const expectedCurrent = {
      source: expectedSnapshots["3"],
      clone: expectedSnapshots["2"],
    };

    const sourceTable = await lakeLoadTable(state.prefix, state.namespace, state.sourceTable);
    const cloneTableLoaded = await lakeLoadTable(state.prefix, state.namespace, state.cloneTable);
    if (sourceTable.status !== 200 || cloneTableLoaded.status !== 200) {
      throw new Error(`Lakekeeper load table failed: ${sourceTable.status}/${cloneTableLoaded.status}`);
    }
    const sourceMetadataUri = sourceTable.body?.["metadata-location"];
    const cloneMetadataUri = cloneTableLoaded.body?.["metadata-location"];
    const sourceMetadata = decodeMetadata(await getObject(s3, SOURCE_BUCKET, parseS3Uri(sourceMetadataUri, SOURCE_BUCKET).key));
    const cloneMetadata = decodeMetadata(await getObject(s3, SOURCE_BUCKET, parseS3Uri(cloneMetadataUri, SOURCE_BUCKET).key));
    if (sourceMetadata["table-uuid"] !== planDoc.source_uuid) {
      throw new Error("source table metadata UUID does not match clone plan");
    }
    if (cloneMetadata["table-uuid"] !== planDoc.uuid) {
      throw new Error("clone table metadata UUID does not match clone plan");
    }
    const sourceRoot = parseS3Uri(sourceMetadata.location, SOURCE_BUCKET).key.replace(/\/+$/, "") + "/";
    const cloneRoot = parseS3Uri(cloneMetadata.location, SOURCE_BUCKET).key.replace(/\/+$/, "") + "/";
    state.roots.add(sourceRoot);
    state.roots.add(cloneRoot);

    const keys = new Set();
    for (const prefix of [sourceRoot, cloneRoot]) {
      for (const key of await listBucket(s3, SOURCE_BUCKET, prefix)) keys.add(key);
    }
    if (keys.size === 0) throw new Error("no source objects found under real table roots");
    const sourceBackup = join(work, "source");
    const downloaded = new Map();
    const sourceHashes = {};
    for (const key of [...keys].sort()) {
      const data = await getObject(s3, SOURCE_BUCKET, key);
      if (!KEY_RE.test(key) || key.split("/").some((part) => part === "" || part === "." || part === "..")) {
        throw new Error(`unsafe source key: ${key}`);
      }
      downloaded.set(key, data);
      sourceHashes[key] = sha256(data);
    }
    writeObjects(join(sourceBackup, "objects"), [...downloaded.entries()]);
    const sourceIndex = buildBackupIndex({
      bucket: SOURCE_BUCKET,
      tables: {
        [makeTableKey(state.namespace, state.sourceTable)]: sourceMetadataUri,
        [makeTableKey(state.namespace, state.cloneTable)]: cloneMetadataUri,
      },
      objects: sourceHashes,
    });
    writeFileSync(join(sourceBackup, "index.json"), JSON.stringify(sourceIndex));
    log(`downloaded ${downloaded.size} actual source objects from bucket ${SOURCE_BUCKET}`);

    const dest1 = `s3bphys-${runId}-d1`;
    const dest2 = `s3bphys-${runId}-d2`;
    const bucketsRoot = join(work, "buckets");
    mkdirSync(bucketsRoot);
    state.destBuckets.push(dest1, dest2);
    log(`prepared separate empty local buckets ${dest1} and ${dest2}`);

    const stage1Dir = join(work, "stage1");
    runRestoreStage(sourceBackup, dest1, stage1Dir, "restore_iceberg stage 1");
    const backup1Dir = join(work, "dest1");
    const first = await uploadAndReadBack(
      s3, stage1Dir, dest1, join(bucketsRoot, dest1), backup1Dir, "first destination",
    );
    log(`first transfer uploaded and read back ${Object.keys(first.backupIndex.objects).length} objects`);

    const stage2Dir = join(work, "stage2");
    runRestoreStage(backup1Dir, dest2, stage2Dir, "restore_iceberg stage 2");
    const backup2Dir = join(work, "dest2");
    const second = await uploadAndReadBack(
      s3, stage2Dir, dest2, join(bucketsRoot, dest2), backup2Dir, "second destination",
    );
    log(`second transfer uploaded and read back ${Object.keys(second.backupIndex.objects).length} objects`);

    const limitations = [
      {
        item: "alternate Lakekeeper registration and engine SQL re-read after transfer",
        status: "out_of_scope",
        reason:
          "This trial is limited to actual Iceberg file read-back in separate local destination directories. Catalog re-registration and SQL re-read on the isolated stack are handled by scripts/stage3b-catalog.mjs.",
      },
    ];
    const verifierConfig = {
      tables: {
        source: makeTableKey(state.namespace, state.sourceTable),
        clone: makeTableKey(state.namespace, state.cloneTable),
      },
      stages: {
        source: { backup: sourceBackup, bucket: SOURCE_BUCKET },
        dest1: { backup: backup1Dir, bucket: dest1, stage_output: stage1Dir },
        dest2: { backup: backup2Dir, bucket: dest2, stage_output: stage2Dir },
      },
      expected_snapshots: expectedSnapshots,
      expected_current: expectedCurrent,
      limitations,
    };
    const verifierConfigPath = join(work, "verify.json");
    writeFileSync(verifierConfigPath, JSON.stringify(verifierConfig));
    const rawReport = runUvPython(
      ["scripts/stage3b-physical.py", "verify", "--config", verifierConfigPath],
      "physical verifier",
    );
    const verification = JSON.parse(rawReport.trim());
    if (!verification.ok) {
      throw new Error(`physical verifier failed: ${JSON.stringify(verification.failures)}`);
    }
    report = {
      ok: true,
      run: runId,
      environment: {
        engine: engineBin,
        lakekeeper: LAKEKEEPER,
        s3: S3_ENDPOINT,
        warehouse: WAREHOUSE_NAME,
        source_bucket: SOURCE_BUCKET,
        destination_buckets: [dest1, dest2],
        destination_representation: "separate fresh empty local directories used as buckets",
        temporary_root_removed: true,
      },
      synthetic: {
        namespace: state.namespace,
        tables: {
          source: { namespace: state.namespace, table: state.sourceTable, metadata: sourceMetadataUri },
          clone: { namespace: state.namespace, table: state.cloneTable, metadata: cloneMetadataUri },
        },
        shared_clone_method: "engine registerTable",
        expected_rows: { source: 7, clone: 5 },
      },
      destination_objects: {
        dest1: Object.keys(first.backupIndex.objects).length,
        dest2: Object.keys(second.backupIndex.objects).length,
      },
      verification,
    };
  } catch (error) {
    failure = error;
  } finally {
    const cleanupErrors = [];
    for (const proc of processes) {
      try {
        await proc.stop();
      } catch (error) {
        cleanupErrors.push(`${proc.name} stop: ${String(error)}`);
      }
    }
    // Recover any roots from our synthetic tables before dropping their catalog entries.
    if (state.prefix) {
      for (const table of [state.sourceTable, state.cloneTable]) {
        try {
          const loaded = await lakeLoadTable(state.prefix, state.namespace, table);
          if (loaded.status === 200) {
            let location = loaded.body?.metadata?.location;
            if (!location) {
              const metadataUri = loaded.body?.["metadata-location"];
              if (typeof metadataUri === "string") {
                const { key } = parseS3Uri(metadataUri, SOURCE_BUCKET);
                location = decodeMetadata(await getObject(s3, SOURCE_BUCKET, key)).location;
              }
            }
            if (typeof location === "string") {
              const { key } = parseS3Uri(location, SOURCE_BUCKET);
              state.roots.add(key.replace(/\/+$/, "") + "/");
            }
          }
        } catch (error) {
          cleanupErrors.push(`record root ${table}: ${String(error)}`);
        }
      }
      for (const table of [state.cloneTable, state.sourceTable]) {
        try {
          const status = await lakeDropTable(state.prefix, state.namespace, table);
          if (![200, 202, 204, 404].includes(status)) cleanupErrors.push(`drop table ${table}: ${status}`);
        } catch (error) {
          cleanupErrors.push(`drop table ${table}: ${String(error)}`);
        }
      }
      try {
        const status = await lakeDropNamespace(state.prefix, state.namespace);
        if (![200, 202, 204, 404].includes(status)) cleanupErrors.push(`drop namespace: ${status}`);
      } catch (error) {
        cleanupErrors.push(`drop namespace: ${String(error)}`);
      }
    }
    for (const prefix of [...state.roots].sort()) {
      try {
        assertDedicatedPrefix(prefix);
        const keys = await listBucket(s3, SOURCE_BUCKET, prefix);
        // Inspect the whole listing before deleting anything: every returned
        // key must belong to the complete dedicated table/root prefix obtained
        // for this trial. A mismatch refuses the entire prefix cleanup.
        assertKeysUnderPrefix(prefix, keys);
        for (const key of keys) {
          const status = await deleteObject(s3, SOURCE_BUCKET, key);
          if (![200, 204, 404].includes(status)) cleanupErrors.push(`delete source ${key}: ${status}`);
        }
      } catch (error) {
        cleanupErrors.push(`clean source root ${prefix}: ${String(error)}`);
      }
    }
    try {
      rmSync(work, { recursive: true, force: true });
    } catch (error) {
      cleanupErrors.push(`remove temp dir: ${String(error)}`);
    }
    if (cleanupErrors.length > 0) {
      const cleanupFailure = new Error(`cleanup failed: ${cleanupErrors.join("; ")}`);
      if (failure) failure = new Error(`${failure.message}\n${cleanupFailure.message}`);
      else failure = cleanupFailure;
    }
  }
  if (failure) throw failure;
  return report;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main()
    .then((report) => {
      console.log(JSON.stringify(report, null, 2));
    })
    .catch((error) => {
      console.error(`[3b-physical] failed: ${error instanceof Error ? error.message : String(error)}`);
      process.exitCode = 1;
    });
}
