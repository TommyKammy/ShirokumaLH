#!/usr/bin/env node
// Stage 3B-04 local physical catalog binding.
//
// Creates one dedicated warehouse/bucket pair and moves all user tables from a
// stopped dedicated source warehouse into a new empty dedicated target via the
// existing restore_iceberg.py stage converter, S3 If-None-Match uploads with
// read-back checks, and Iceberg REST registration. Only the local development
// Lakekeeper (localhost:28181) and SeaweedFS (localhost:28333) endpoints and the
// fixed local development credentials documented in deploy/native and
// scripts/stage3b-restore-verify.mjs are used. Source resources are read-only
// and the caller must stop the source warehouse before moveWarehouse. Audit
// artifacts outside the catalog's user tables are not inferred and are handled
// separately by the caller.
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  createReadStream,
  createWriteStream,
  existsSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve, sep } from "node:path";
import { Readable, Transform, Writable } from "node:stream";
import { pipeline } from "node:stream/promises";
import { fileURLToPath } from "node:url";
import { gunzipSync } from "node:zlib";
import { AwsClient } from "../apps/edge/node_modules/aws4fetch/dist/aws4fetch.esm.mjs";

const REPO_ROOT = resolve(fileURLToPath(new URL("..", import.meta.url)));
const MANAGEMENT_BASE = "http://localhost:28181/management/v1";
const CATALOG_BASE = "http://localhost:28181/catalog/v1";
const S3_BASE = "http://localhost:28333";
const WAREHOUSE_S3_ENDPOINT = "http://seaweedfs:8333";
const S3_REGION = "us-east-1";
const S3_ACCESS_KEY_ID = "shirokuma-dev";
const S3_SECRET_ACCESS_KEY = "shirokuma-dev-secret";
const RESTORE_SCRIPT = "deploy/cloudflare/restore_iceberg.py";

const DEDICATED_NAME_RE = /^lh3b-[a-z0-9-]+$/;
const BUCKET_RE = /^[a-z0-9][a-z0-9-]{1,61}[a-z0-9]$/;
const OBJECT_KEY_RE = /^[A-Za-z0-9_./-]+$/;
const TABLE_PART_RE = /^[A-Za-z0-9_]+$/;
const TABLE_KEY_RE = /^([A-Za-z0-9_]+)\/tables\/([A-Za-z0-9_]+)$/;
const SHA256_RE = /^[0-9a-f]{64}$/;
const UUID_RE =
  /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;

function requireDedicatedName(name, label) {
  if (
    typeof name !== "string" ||
    !DEDICATED_NAME_RE.test(name) ||
    !BUCKET_RE.test(name)
  ) {
    throw new Error(
      `invalid ${label}: expected a dedicated random name matching /^lh3b-[a-z0-9-]+$/ and a valid bucket name, got ${JSON.stringify(name)}`,
    );
  }
  return name;
}

function checkObjectKey(key) {
  if (
    typeof key !== "string" ||
    key.length === 0 ||
    !OBJECT_KEY_RE.test(key) ||
    key.split("/").some((part) => part === "" || part === "." || part === "..")
  ) {
    throw new Error(`unsafe object key: ${JSON.stringify(key)}`);
  }
  return key;
}

function parseS3Uri(uri, expectedBucket) {
  if (typeof uri !== "string" || !uri.startsWith("s3://")) {
    throw new Error(`invalid s3 URI: ${JSON.stringify(uri)}`);
  }
  const rest = uri.slice(5);
  const slash = rest.indexOf("/");
  if (slash <= 0) throw new Error(`invalid s3 URI: ${JSON.stringify(uri)}`);
  const bucket = rest.slice(0, slash);
  const key = rest.slice(slash + 1);
  if (!BUCKET_RE.test(bucket)) {
    throw new Error(`invalid bucket in s3 URI: ${JSON.stringify(uri)}`);
  }
  checkObjectKey(key);
  if (expectedBucket !== undefined && bucket !== expectedBucket) {
    throw new Error(
      `foreign bucket ${bucket} in ${uri} (expected ${expectedBucket})`,
    );
  }
  return { bucket, key };
}

function localS3Client() {
  return new AwsClient({
    service: "s3",
    region: S3_REGION,
    accessKeyId: S3_ACCESS_KEY_ID,
    secretAccessKey: S3_SECRET_ACCESS_KEY,
    retries: 0,
  });
}

function objectUrl(bucket, key) {
  return `${S3_BASE}/${encodeURIComponent(bucket)}/${key
    .split("/")
    .map(encodeURIComponent)
    .join("/")}`;
}

function decodeXml(text) {
  return text.replace(
    /&(#x[0-9a-fA-F]+|#\d+|amp|lt|gt|quot|apos);/g,
    (_, entity) => {
      if (entity === "amp") return "&";
      if (entity === "lt") return "<";
      if (entity === "gt") return ">";
      if (entity === "quot") return '"';
      if (entity === "apos") return "'";
      if (entity.startsWith("#x")) {
        return String.fromCodePoint(Number.parseInt(entity.slice(2), 16));
      }
      return String.fromCodePoint(Number.parseInt(entity.slice(1), 10));
    },
  );
}

async function s3Request(client, url, options, label) {
  let res;
  try {
    res = await client.fetch(url, options);
  } catch (error) {
    throw new Error(`${label} failed: ${error.message}`);
  }
  return res;
}

async function responseText(res) {
  try {
    return await res.text();
  } catch {
    return "";
  }
}

async function bucketExists(client, bucket) {
  const res = await s3Request(
    client,
    `${S3_BASE}/${encodeURIComponent(bucket)}`,
    { method: "HEAD" },
    `S3 HEAD bucket ${bucket}`,
  );
  await res.body?.cancel().catch(() => {});
  if (res.status === 200) return true;
  if (res.status === 404) return false;
  throw new Error(`S3 HEAD bucket ${bucket} failed: ${res.status}`);
}

async function createBucket(client, bucket) {
  const res = await s3Request(
    client,
    `${S3_BASE}/${encodeURIComponent(bucket)}`,
    { method: "PUT" },
    `create bucket ${bucket}`,
  );
  if (!res.ok) {
    const text = await responseText(res);
    await res.body?.cancel().catch(() => {});
    if (res.status === 409) throw new Error(`bucket already exists: ${bucket}`);
    throw new Error(
      `create bucket ${bucket} failed: ${res.status} ${text.slice(0, 300)}`,
    );
  }
  await res.body?.cancel().catch(() => {});
}

async function deleteEmptyBucket(client, bucket) {
  const keys = await listBucket(client, bucket);
  if (keys.length !== 0) return false;
  const res = await s3Request(
    client,
    `${S3_BASE}/${encodeURIComponent(bucket)}`,
    { method: "DELETE" },
    `delete bucket ${bucket}`,
  );
  await res.body?.cancel().catch(() => {});
  return res.ok || res.status === 404;
}

async function listBucket(client, bucket, prefix = "") {
  const keys = [];
  let token;
  for (;;) {
    const url = new URL(`${S3_BASE}/${encodeURIComponent(bucket)}`);
    url.searchParams.set("list-type", "2");
    url.searchParams.set("max-keys", "1000");
    if (prefix !== "") url.searchParams.set("prefix", prefix);
    if (token !== undefined) url.searchParams.set("continuation-token", token);
    const res = await s3Request(
      client,
      url.toString(),
      { method: "GET" },
      `list bucket ${bucket}`,
    );
    if (!res.ok) {
      const text = await responseText(res);
      await res.body?.cancel().catch(() => {});
      throw new Error(
        `list bucket ${bucket} failed: ${res.status} ${text.slice(0, 200)}`,
      );
    }
    const xml = await res.text();
    for (const match of xml.matchAll(/<Key>([^<]*)<\/Key>/g)) {
      keys.push(decodeXml(match[1]));
    }
    if (!/<IsTruncated>\s*true\s*<\/IsTruncated>/i.test(xml)) break;
    const next = xml.match(
      /<NextContinuationToken>([^<]*)<\/NextContinuationToken>/,
    );
    if (!next) {
      throw new Error(`list bucket ${bucket}: truncated without continuation token`);
    }
    const decoded = decodeXml(next[1]);
    if (decoded === token) {
      throw new Error(`list bucket ${bucket}: continuation token did not advance`);
    }
    token = decoded;
  }
  return keys;
}

function safeJoin(root, key) {
  checkObjectKey(key);
  const base = resolve(root);
  const path = resolve(base, ...key.split("/"));
  if (!path.startsWith(base + sep)) {
    throw new Error(`path escapes directory for key ${JSON.stringify(key)}`);
  }
  return path;
}

async function downloadObject(client, bucket, key, destination) {
  const res = await s3Request(
    client,
    objectUrl(bucket, key),
    { method: "GET" },
    `download ${bucket}/${key}`,
  );
  if (!res.ok) {
    const text = await responseText(res);
    await res.body?.cancel().catch(() => {});
    throw new Error(
      `GET ${bucket}/${key} failed: ${res.status} ${text.slice(0, 200)}`,
    );
  }
  mkdirSync(dirname(destination), { recursive: true });
  if (!res.body) throw new Error(`GET ${bucket}/${key}: empty response body`);
  const hash = createHash("sha256");
  let bytes = 0;
  const meter = new Transform({
    transform(chunk, _encoding, callback) {
      hash.update(chunk);
      bytes += chunk.length;
      callback(null, chunk);
    },
  });
  await pipeline(
    Readable.fromWeb(res.body),
    meter,
    createWriteStream(destination, { flags: "wx", mode: 0o600 }),
  );
  const lengthHeader = res.headers.get("content-length");
  if (
    lengthHeader !== null &&
    /^\d+$/.test(lengthHeader) &&
    Number(lengthHeader) !== bytes
  ) {
    throw new Error(
      `short read for ${bucket}/${key}: expected ${lengthHeader} bytes, got ${bytes}`,
    );
  }
  return { sha256: hash.digest("hex"), bytes };
}

async function hashLocalFile(path) {
  const hash = createHash("sha256");
  let bytes = 0;
  await pipeline(
    createReadStream(path),
    new Writable({
      write(chunk, _encoding, callback) {
        hash.update(chunk);
        bytes += chunk.length;
        callback();
      },
    }),
  );
  return { sha256: hash.digest("hex"), bytes };
}

async function readRemoteObjectHash(client, bucket, key) {
  const res = await s3Request(
    client,
    objectUrl(bucket, key),
    { method: "GET" },
    `read back ${bucket}/${key}`,
  );
  if (!res.ok) {
    const text = await responseText(res);
    await res.body?.cancel().catch(() => {});
    throw new Error(
      `read back ${bucket}/${key} failed: ${res.status} ${text.slice(0, 200)}`,
    );
  }
  const hash = createHash("sha256");
  let bytes = 0;
  if (!res.body) throw new Error(`read back ${bucket}/${key}: empty response body`);
  await pipeline(
    Readable.fromWeb(res.body),
    new Writable({
      write(chunk, _encoding, callback) {
        hash.update(chunk);
        bytes += chunk.length;
        callback();
      },
    }),
  );
  return { sha256: hash.digest("hex"), bytes };
}

async function putObjectIfAbsent(client, bucket, key, path, size, sha256) {
  const body =
    size === 0 ? Buffer.alloc(0) : Readable.toWeb(createReadStream(path));
  const res = await s3Request(
    client,
    objectUrl(bucket, key),
    {
      method: "PUT",
      body,
      ...(size === 0 ? {} : { duplex: "half" }),
      headers: {
        "if-none-match": "*",
        "content-length": String(size),
        "x-amz-content-sha256": sha256,
        "content-type": "application/octet-stream",
      },
    },
    `PUT ${bucket}/${key}`,
  );
  if (res.ok) {
    await res.body?.cancel().catch(() => {});
    return;
  }
  const text = await responseText(res);
  await res.body?.cancel().catch(() => {});
  if (res.status === 412) {
    throw new Error(`destination object already exists: ${bucket}/${key}`);
  }
  throw new Error(
    `PUT ${bucket}/${key} failed: ${res.status} ${text.slice(0, 300)}`,
  );
}

function readMetadataDocument(path, label) {
  let raw;
  try {
    raw = readFileSync(path);
  } catch (error) {
    throw new Error(`${label}: cannot read metadata: ${error.message}`);
  }
  const compressed = raw.length >= 2 && raw[0] === 0x1f && raw[1] === 0x8b;
  let doc;
  try {
    doc = JSON.parse(
      (compressed ? gunzipSync(raw) : raw).toString("utf8"),
    );
  } catch (error) {
    throw new Error(`${label}: invalid metadata JSON: ${error.message}`);
  }
  if (!doc || typeof doc !== "object" || doc["format-version"] !== 2) {
    throw new Error(`${label}: expected Iceberg format-version 2 metadata`);
  }
  return doc;
}

function canonicalize(value) {
  if (Array.isArray(value)) return value.map(canonicalize);
  if (value && typeof value === "object") {
    const sorted = {};
    for (const key of Object.keys(value).sort()) {
      sorted[key] = canonicalize(value[key]);
    }
    return sorted;
  }
  return value;
}

function canonicalJson(value) {
  return JSON.stringify(canonicalize(value));
}

function firstDifference(actual, expected, path = "$") {
  if (actual === expected) return undefined;
  if (
    actual === null ||
    expected === null ||
    typeof actual !== "object" ||
    typeof expected !== "object"
  ) {
    return `${path}: actual=${JSON.stringify(actual)?.slice(0, 160)} expected=${JSON.stringify(expected)?.slice(0, 160)}`;
  }
  if (Array.isArray(actual) !== Array.isArray(expected)) {
    return `${path}: array/object kind differs`;
  }
  if (Array.isArray(actual)) {
    if (actual.length !== expected.length) {
      return `${path}: length ${actual.length} != ${expected.length}`;
    }
    for (let index = 0; index < actual.length; index++) {
      const difference = firstDifference(actual[index], expected[index], `${path}[${index}]`);
      if (difference !== undefined) return difference;
    }
    return undefined;
  }
  const actualKeys = Object.keys(actual).sort();
  const expectedKeys = Object.keys(expected).sort();
  if (JSON.stringify(actualKeys) !== JSON.stringify(expectedKeys)) {
    return `${path}: keys ${JSON.stringify(actualKeys)} != ${JSON.stringify(expectedKeys)}`;
  }
  for (const key of actualKeys) {
    const difference = firstDifference(actual[key], expected[key], `${path}.${key}`);
    if (difference !== undefined) return difference;
  }
  return undefined;
}

function metadataForComparison(doc) {
  const sortBy = (value, key) => {
    if (!Array.isArray(value)) return value;
    return [...value].sort((a, b) =>
      JSON.stringify(a?.[key] ?? "").localeCompare(JSON.stringify(b?.[key] ?? "")),
    );
  };
  const normalized = { ...doc };
  for (const key of [
    "statistics",
    "partition-statistics",
    "metadata-log",
    "snapshot-log",
    "properties",
    "refs",
  ]) {
    const value = normalized[key];
    const emptyObject =
      value !== null &&
      typeof value === "object" &&
      !Array.isArray(value) &&
      Object.keys(value).length === 0;
    if (
      value === null ||
      (Array.isArray(value) && value.length === 0) ||
      emptyObject
    ) {
      delete normalized[key];
    }
  }
  return canonicalize({
    ...normalized,
    snapshots: sortBy(normalized.snapshots, "snapshot-id"),
    "snapshot-log": sortBy(normalized["snapshot-log"], "snapshot-id"),
    "metadata-log": sortBy(normalized["metadata-log"], "metadata-file"),
    schemas: sortBy(normalized.schemas, "schema-id"),
    "partition-specs": sortBy(normalized["partition-specs"], "spec-id"),
    "sort-orders": sortBy(normalized["sort-orders"], "order-id"),
  });
}

async function lakekeeperRequest(url, options, label) {
  let res;
  try {
    res = await fetch(url, options);
  } catch (error) {
    throw new Error(`${label} failed: ${error.message}`);
  }
  const text = await res.text();
  let body;
  if (text !== "") {
    try {
      body = JSON.parse(text);
    } catch {
      body = undefined;
    }
  }
  return { status: res.status, body, text };
}

async function listWarehouses() {
  const { status, body, text } = await lakekeeperRequest(
    `${MANAGEMENT_BASE}/warehouse`,
    { method: "GET" },
    "list Lakekeeper warehouses",
  );
  if (status !== 200 || !Array.isArray(body?.warehouses)) {
    throw new Error(
      `list Lakekeeper warehouses failed: ${status} ${text.slice(0, 300)}`,
    );
  }
  return body.warehouses;
}

function findWarehouseByName(warehouses, name) {
  const matches = warehouses.filter((w) => w?.name === name);
  if (matches.length > 1) {
    throw new Error(`duplicate Lakekeeper warehouses named ${name}`);
  }
  return matches[0];
}

function warehouseIdOf(warehouse, label) {
  const id = warehouse?.id ?? warehouse?.["warehouse-id"];
  if (typeof id !== "string" || id.length === 0) {
    throw new Error(`${label}: missing Lakekeeper warehouse id`);
  }
  return id;
}

async function pagedCatalog(prefix, path, field, label) {
  const items = [];
  let token;
  for (;;) {
    const url = new URL(
      `${CATALOG_BASE}/${encodeURIComponent(prefix)}/${path}`,
    );
    if (token !== undefined) url.searchParams.set("pageToken", token);
    const { status, body, text } = await lakekeeperRequest(
      url.toString(),
      { method: "GET" },
      label,
    );
    if (status !== 200) {
      throw new Error(`${label} failed: ${status} ${text.slice(0, 300)}`);
    }
    if (!Array.isArray(body?.[field])) {
      throw new Error(`${label}: response has no ${field} array`);
    }
    items.push(...body[field]);
    const next = body["next-page-token"];
    if (typeof next !== "string" || next === "") break;
    if (next === token) {
      throw new Error(`${label}: pagination token did not advance`);
    }
    token = next;
  }
  return items;
}

function validateTablePart(value, label) {
  if (typeof value !== "string" || !TABLE_PART_RE.test(value)) {
    throw new Error(
      `unsupported ${label}: expected [A-Za-z0-9_]+ but got ${JSON.stringify(value)}`,
    );
  }
  return value;
}

async function listSourceTables(sourcePrefix, sourceName) {
  const namespaces = await pagedCatalog(
    sourcePrefix,
    "namespaces",
    "namespaces",
    `list namespaces in ${sourceName}`,
  );
  const entries = [];
  const seen = new Set();
  for (const ident of namespaces) {
    if (!Array.isArray(ident) || ident.length !== 1) {
      throw new Error(
        `unsupported namespace in ${sourceName}: ${JSON.stringify(ident)} (expected a single segment)`,
      );
    }
    const namespace = validateTablePart(ident[0], "namespace");
    const identifiers = await pagedCatalog(
      sourcePrefix,
      `namespaces/${encodeURIComponent(namespace)}/tables`,
      "identifiers",
      `list tables in ${sourceName}.${namespace}`,
    );
    for (const identifier of identifiers) {
      if (
        !identifier ||
        typeof identifier !== "object" ||
        !Array.isArray(identifier.namespace) ||
        identifier.namespace.length !== 1 ||
        identifier.namespace[0] !== namespace
      ) {
        throw new Error(
          `unsupported table identifier in ${sourceName}: ${JSON.stringify(identifier)}`,
        );
      }
      const table = validateTablePart(identifier.name, "table name");
      const logical = `${namespace}/tables/${table}`;
      if (!TABLE_KEY_RE.test(logical)) {
        throw new Error(`invalid logical table key: ${logical}`);
      }
      if (seen.has(logical)) {
        throw new Error(`duplicate source table identifier: ${logical}`);
      }
      seen.add(logical);
      const loaded = await lakekeeperRequest(
        `${CATALOG_BASE}/${encodeURIComponent(sourcePrefix)}/namespaces/${encodeURIComponent(namespace)}/tables/${encodeURIComponent(table)}`,
        { method: "GET" },
        `load source table ${logical}`,
      );
      if (loaded.status !== 200) {
        throw new Error(
          `load source table ${logical} failed: ${loaded.status} ${loaded.text.slice(0, 300)}`,
        );
      }
      const metadataLocation = loaded.body?.["metadata-location"];
      if (typeof metadataLocation !== "string") {
        throw new Error(`source table ${logical} has no metadata-location`);
      }
      const { key } = parseS3Uri(metadataLocation, sourceName);
      if (!key.endsWith(".metadata.json")) {
        throw new Error(
          `source table ${logical} metadata-location is not a .metadata.json URI: ${metadataLocation}`,
        );
      }
      entries.push({
        logical,
        namespace,
        table,
        metadataLocation,
        metadataKey: key,
      });
    }
  }
  entries.sort((a, b) => a.logical.localeCompare(b.logical));
  return entries;
}

async function collectSourceBackup(client, sourceName, tableEntries, work) {
  const sourceDir = join(work, "source");
  const objectsDir = join(sourceDir, "objects");
  mkdirSync(objectsDir, { recursive: true, mode: 0o700 });

  const listed = await listBucket(client, sourceName);
  if (listed.length === 0) {
    throw new Error(`source bucket has no objects: ${sourceName}`);
  }
  const keys = new Set();
  for (const key of listed) {
    checkObjectKey(key);
    if (keys.has(key)) throw new Error(`duplicate listed object key: ${key}`);
    keys.add(key);
  }
  const sortedKeys = [...keys].sort();
  const objects = {};
  for (const key of sortedKeys) {
    const destination = safeJoin(objectsDir, key);
    const result = await downloadObject(client, sourceName, key, destination);
    objects[key] = result.sha256;
  }

  const sortedObjects = {};
  for (const key of Object.keys(objects).sort()) {
    sortedObjects[key] = objects[key];
  }

  const uuids = new Set();
  const tables = {};
  for (const entry of tableEntries) {
    if (!Object.hasOwn(sortedObjects, entry.metadataKey)) {
      throw new Error(
        `source metadata object is missing for ${entry.logical}: ${entry.metadataKey}`,
      );
    }
    const doc = readMetadataDocument(
      safeJoin(objectsDir, entry.metadataKey),
      `source table ${entry.logical}`,
    );
    const uuid = doc["table-uuid"];
    if (typeof uuid !== "string" || !UUID_RE.test(uuid)) {
      throw new Error(
        `source table ${entry.logical} has invalid table-uuid: ${JSON.stringify(uuid)}`,
      );
    }
    if (uuids.has(uuid)) {
      throw new Error(`duplicate source table UUID: ${uuid}`);
    }
    uuids.add(uuid);
    entry.sourceUuid = uuid;
    tables[entry.logical] = entry.metadataLocation;
  }

  const sortedTables = {};
  for (const key of Object.keys(tables).sort()) {
    sortedTables[key] = tables[key];
  }
  const index = {
    bucket: sourceName,
    quiescent: true,
    unsettled: 0,
    tables: sortedTables,
    objects: sortedObjects,
  };
  writeFileSync(
    join(sourceDir, "index.json"),
    JSON.stringify(index, null, 2) + "\n",
    { mode: 0o600 },
  );
  return { sourceDir, objectsDir, objects: sortedObjects };
}

function stageEnv(work) {
  return {
    PATH: process.env.PATH ?? "/usr/bin:/bin",
    HOME: process.env.HOME ?? work,
    TMPDIR: work,
    TMP: work,
    TEMP: work,
    CI: "1",
    NO_COLOR: "1",
    UV_OFFLINE: "1",
  };
}

function runRestoreStage(sourceDir, targetName, stageDir, work) {
  const result = spawnSync(
    "uv",
    [
      "run",
      "--offline",
      "--with",
      "fastavro==1.14.0",
      "python",
      "-B",
      RESTORE_SCRIPT,
      "stage",
      sourceDir,
      targetName,
      stageDir,
    ],
    {
      cwd: REPO_ROOT,
      env: stageEnv(work),
      encoding: "utf8",
      maxBuffer: 64 * 1024 * 1024,
    },
  );
  if (result.error) {
    throw new Error(
      `restore_iceberg.py stage failed to start: ${result.error.message}`,
    );
  }
  if (result.status !== 0) {
    const detail = `${result.stderr ?? ""}\n${result.stdout ?? ""}`
      .trim()
      .slice(-4000);
    throw new Error(
      `restore_iceberg.py stage failed (exit ${result.status}): ${detail}`,
    );
  }
}

function listFilesRecursive(root, label) {
  if (!existsSync(root)) throw new Error(`${label} is missing: ${root}`);
  const rootStat = lstatSync(root);
  if (rootStat.isSymbolicLink() || !rootStat.isDirectory()) {
    throw new Error(`${label} is not a directory: ${root}`);
  }
  const files = [];
  const visit = (directory, prefix) => {
    for (const name of readdirSync(directory).sort()) {
      const absolute = join(directory, name);
      const relativePath = prefix === "" ? name : `${prefix}/${name}`;
      const stat = lstatSync(absolute);
      if (stat.isSymbolicLink()) {
        throw new Error(`unexpected symlink in ${label}: ${relativePath}`);
      }
      if (stat.isDirectory()) {
        visit(absolute, relativePath);
      } else if (stat.isFile()) {
        files.push(relativePath);
      } else {
        throw new Error(
          `unexpected non-regular file in ${label}: ${relativePath}`,
        );
      }
    }
  };
  visit(root, "");
  return files.sort();
}

async function validateStageOutput({
  stageDir,
  sourceName,
  targetName,
  tableEntries,
  sourceUuidByLogical,
}) {
  const indexPath = join(stageDir, "index.json");
  let stage;
  try {
    stage = JSON.parse(readFileSync(indexPath, "utf8"));
  } catch (error) {
    throw new Error(
      `cannot read stage/index.json: ${error.message}`,
    );
  }
  if (!stage || typeof stage !== "object") {
    throw new Error("stage/index.json is not an object");
  }
  if (stage.bucket !== targetName) {
    throw new Error(
      `stage/index.json bucket mismatch: ${JSON.stringify(stage.bucket)} != ${targetName}`,
    );
  }

  const expectedLogical = tableEntries.map((entry) => entry.logical);
  if (
    !stage.tables ||
    typeof stage.tables !== "object" ||
    Array.isArray(stage.tables)
  ) {
    throw new Error("stage/index.json tables is not an object");
  }
  const actualLogical = Object.keys(stage.tables).sort();
  if (JSON.stringify(actualLogical) !== JSON.stringify(expectedLogical)) {
    throw new Error(
      `stage/index.json tables differ from source: ${JSON.stringify(actualLogical)} != ${JSON.stringify(expectedLogical)}`,
    );
  }

  const stageObjectsDir = join(stageDir, "objects");
  if (
    !stage.objects ||
    typeof stage.objects !== "object" ||
    Array.isArray(stage.objects)
  ) {
    throw new Error("stage/index.json objects is not an object");
  }
  const objectKeys = Object.keys(stage.objects).sort();
  if (objectKeys.length === 0) {
    throw new Error("stage/index.json has an empty objects inventory");
  }
  for (const key of objectKeys) {
    checkObjectKey(key);
    if (
      typeof stage.objects[key] !== "string" ||
      !SHA256_RE.test(stage.objects[key])
    ) {
      throw new Error(`stage/index.json has an invalid checksum for ${key}`);
    }
  }
  const stagedFiles = listFilesRecursive(stageObjectsDir, "stage objects");
  if (JSON.stringify(stagedFiles) !== JSON.stringify(objectKeys)) {
    const expected = new Set(objectKeys);
    const actual = new Set(stagedFiles);
    const missing = [...expected].filter((key) => !actual.has(key)).slice(0, 5);
    const extra = [...actual].filter((key) => !expected.has(key)).slice(0, 5);
    throw new Error(
      `stage objects differ from index (missing=${JSON.stringify(missing)}, extra=${JSON.stringify(extra)})`,
    );
  }
  const sizes = {};
  for (const key of objectKeys) {
    const path = safeJoin(stageObjectsDir, key);
    const stat = lstatSync(path);
    if (stat.isSymbolicLink() || !stat.isFile()) {
      throw new Error(`staged object is not a regular file: ${key}`);
    }
    const digest = await hashLocalFile(path);
    if (digest.sha256 !== stage.objects[key]) {
      throw new Error(`staged object checksum mismatch for ${key}`);
    }
    sizes[key] = digest.bytes;
  }

  if (
    !stage.uuids ||
    typeof stage.uuids !== "object" ||
    Array.isArray(stage.uuids)
  ) {
    throw new Error("stage/index.json uuids is not an object");
  }
  const sourceUuids = [...sourceUuidByLogical.values()].sort();
  const mappedUuids = Object.keys(stage.uuids).sort();
  if (JSON.stringify(sourceUuids) !== JSON.stringify(mappedUuids)) {
    throw new Error(
      `stage/index.json uuid mapping keys differ from source table UUIDs`,
    );
  }
  const newUuids = new Set();
  for (const [oldUuid, newUuid] of Object.entries(stage.uuids)) {
    if (!UUID_RE.test(oldUuid) || typeof newUuid !== "string" || !UUID_RE.test(newUuid)) {
      throw new Error(`stage/index.json has an invalid UUID mapping: ${oldUuid} -> ${newUuid}`);
    }
    if (oldUuid === newUuid) {
      throw new Error(`stage/index.json did not change table UUID ${oldUuid}`);
    }
    if (newUuids.has(newUuid)) {
      throw new Error(`stage/index.json has duplicate destination UUID ${newUuid}`);
    }
    newUuids.add(newUuid);
  }

  const normalizedTables = {};
  const targetMetadataByLogical = new Map();
  const targetPrefix = `s3://${targetName}/`;
  const sourcePrefix = `s3://${sourceName}/`;
  for (const entry of tableEntries) {
    const metadataLocation = stage.tables[entry.logical];
    const { key } = parseS3Uri(metadataLocation, targetName);
    if (!key.endsWith(".metadata.json")) {
      throw new Error(
        `stage table ${entry.logical} metadata URI is not .metadata.json: ${metadataLocation}`,
      );
    }
    const doc = readMetadataDocument(
      safeJoin(stageObjectsDir, key),
      `staged target table ${entry.logical}`,
    );
    const sourceUuid = sourceUuidByLogical.get(entry.logical);
    const expectedNewUuid = stage.uuids[sourceUuid];
    if (doc["table-uuid"] !== expectedNewUuid) {
      throw new Error(
        `staged metadata UUID mismatch for ${entry.logical}: ${JSON.stringify(doc["table-uuid"])} != ${expectedNewUuid}`,
      );
    }
    if (
      typeof doc.location !== "string" ||
      !doc.location.startsWith(targetPrefix)
    ) {
      throw new Error(
        `staged metadata location is outside ${targetPrefix}: ${JSON.stringify(doc.location)}`,
      );
    }
    if (canonicalJson(doc).includes(sourcePrefix)) {
      throw new Error(
        `staged metadata for ${entry.logical} still references ${sourcePrefix}`,
      );
    }
    normalizedTables[entry.logical] = metadataLocation;
    targetMetadataByLogical.set(entry.logical, doc);
  }

  const normalizedUuids = {};
  for (const key of Object.keys(stage.uuids).sort()) {
    normalizedUuids[key] = stage.uuids[key];
  }
  const normalizedObjects = {};
  for (const key of objectKeys) normalizedObjects[key] = stage.objects[key];

  return {
    stageObjectsDir,
    sizes,
    result: {
      bucket: targetName,
      tables: normalizedTables,
      uuids: normalizedUuids,
    },
    objects: normalizedObjects,
    targetMetadataByLogical,
  };
}

async function uploadAndVerifyTargetObjects(
  client,
  targetName,
  stageInfo,
) {
  const keys = Object.keys(stageInfo.objects).sort();
  const existing = await listBucket(client, targetName);
  if (existing.length !== 0) {
    throw new Error(
      `destination bucket is not empty: ${targetName} (${existing.length} objects)`,
    );
  }
  for (const key of keys) {
    const path = safeJoin(stageInfo.stageObjectsDir, key);
    await putObjectIfAbsent(
      client,
      targetName,
      key,
      path,
      stageInfo.sizes[key],
      stageInfo.objects[key],
    );
  }
  const listed = (await listBucket(client, targetName)).sort();
  if (JSON.stringify(listed) !== JSON.stringify(keys)) {
    const expected = new Set(keys);
    const actual = new Set(listed);
    const missing = [...expected].filter((key) => !actual.has(key)).slice(0, 5);
    const extra = [...actual].filter((key) => !expected.has(key)).slice(0, 5);
    throw new Error(
      `destination bucket listing differs from stage plan (missing=${JSON.stringify(missing)}, extra=${JSON.stringify(extra)})`,
    );
  }
  for (const key of keys) {
    const remote = await readRemoteObjectHash(client, targetName, key);
    if (
      remote.sha256 !== stageInfo.objects[key] ||
      remote.bytes !== stageInfo.sizes[key]
    ) {
      throw new Error(
        `destination read-back mismatch for ${targetName}/${key}: ${remote.bytes} bytes ${remote.sha256}`,
      );
    }
  }
}

async function ensureNamespace(prefix, namespace) {
  const base = `${CATALOG_BASE}/${encodeURIComponent(prefix)}/namespaces`;
  const url = `${base}/${encodeURIComponent(namespace)}`;
  const head = await lakekeeperRequest(
    url,
    { method: "HEAD" },
    `check namespace ${namespace}`,
  );
  if (head.status === 200 || head.status === 204) return;
  if (head.status !== 404) {
    throw new Error(`check namespace ${namespace} failed: ${head.status}`);
  }
  const created = await lakekeeperRequest(
    base,
    {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ namespace: [namespace] }),
    },
    `create namespace ${namespace}`,
  );
  if (created.status === 200 || created.status === 201) return;
  if (created.status === 409) {
    const recheck = await lakekeeperRequest(
      url,
      { method: "HEAD" },
      `recheck namespace ${namespace}`,
    );
    if (recheck.status === 200 || recheck.status === 204) return;
  }
  throw new Error(
    `create namespace ${namespace} failed: ${created.status} ${created.text.slice(0, 300)}`,
  );
}

async function registerAndVerifyTargetTables({
  prefix,
  targetName,
  tableEntries,
  stageInfo,
}) {
  const byNamespace = new Map();
  for (const entry of tableEntries) {
    if (!byNamespace.has(entry.namespace)) {
      byNamespace.set(entry.namespace, []);
    }
    byNamespace.get(entry.namespace).push(entry);
  }
  const expectedNamespaces = [...byNamespace.keys()].sort();
  for (const namespace of expectedNamespaces) {
    await ensureNamespace(prefix, namespace);
  }
  for (const entry of tableEntries) {
    const metadataLocation = stageInfo.result.tables[entry.logical];
    const registered = await lakekeeperRequest(
      `${CATALOG_BASE}/${encodeURIComponent(prefix)}/namespaces/${encodeURIComponent(entry.namespace)}/register`,
      {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          name: entry.table,
          "metadata-location": metadataLocation,
        }),
      },
      `register table ${entry.logical}`,
    );
    if (registered.status < 200 || registered.status >= 300) {
      throw new Error(
        `register table ${entry.logical} failed: ${registered.status} ${registered.text.slice(0, 300)}`,
      );
    }
  }

  const listedNamespaces = await pagedCatalog(
    prefix,
    "namespaces",
    "namespaces",
    "list destination namespaces",
  );
  const normalizedNamespaces = listedNamespaces
    .map((ident) => {
      if (!Array.isArray(ident) || ident.length !== 1) {
        throw new Error(
          `unexpected destination namespace shape: ${JSON.stringify(ident)}`,
        );
      }
      return ident[0];
    })
    .sort();
  if (JSON.stringify(normalizedNamespaces) !== JSON.stringify(expectedNamespaces)) {
    throw new Error(
      `destination namespaces differ: ${JSON.stringify(normalizedNamespaces)} != ${JSON.stringify(expectedNamespaces)}`,
    );
  }
  for (const namespace of expectedNamespaces) {
    const identifiers = await pagedCatalog(
      prefix,
      `namespaces/${encodeURIComponent(namespace)}/tables`,
      "identifiers",
      `list destination tables in ${namespace}`,
    );
    const expectedTables = byNamespace
      .get(namespace)
      .map((entry) => entry.table)
      .sort();
    const actualTables = identifiers
      .map((identifier) => {
        if (
          !identifier ||
          typeof identifier !== "object" ||
          !Array.isArray(identifier.namespace) ||
          identifier.namespace.length !== 1 ||
          identifier.namespace[0] !== namespace ||
          typeof identifier.name !== "string"
        ) {
          throw new Error(
            `unexpected destination table identifier: ${JSON.stringify(identifier)}`,
          );
        }
        return identifier.name;
      })
      .sort();
    if (JSON.stringify(actualTables) !== JSON.stringify(expectedTables)) {
      throw new Error(
        `destination tables in ${namespace} differ: ${JSON.stringify(actualTables)} != ${JSON.stringify(expectedTables)}`,
      );
    }
  }

  for (const entry of tableEntries) {
    const loaded = await lakekeeperRequest(
      `${CATALOG_BASE}/${encodeURIComponent(prefix)}/namespaces/${encodeURIComponent(entry.namespace)}/tables/${encodeURIComponent(entry.table)}`,
      { method: "GET" },
      `verify destination table ${entry.logical}`,
    );
    if (loaded.status !== 200) {
      throw new Error(
        `verify destination table ${entry.logical} failed: ${loaded.status} ${loaded.text.slice(0, 300)}`,
      );
    }
    const expectedLocation = stageInfo.result.tables[entry.logical];
    if (loaded.body?.["metadata-location"] !== expectedLocation) {
      throw new Error(
        `destination metadata-location mismatch for ${entry.logical}: ${JSON.stringify(loaded.body?.["metadata-location"])} != ${expectedLocation}`,
      );
    }
    const expectedMetadata = stageInfo.targetMetadataByLogical.get(entry.logical);
    if (!loaded.body?.metadata || typeof loaded.body.metadata !== "object") {
      throw new Error(
        `destination load response has no metadata for ${entry.logical}`,
      );
    }
    const actualComparable = metadataForComparison(loaded.body.metadata);
    const expectedComparable = metadataForComparison(expectedMetadata);
    if (canonicalJson(actualComparable) !== canonicalJson(expectedComparable)) {
      const difference = firstDifference(actualComparable, expectedComparable);
      throw new Error(
        `destination metadata mismatch for ${entry.logical}: ${difference ?? "structural difference"}`,
      );
    }
    const sourceUuid = entry.sourceUuid;
    const expectedUuid = stageInfo.result.uuids[sourceUuid];
    if (loaded.body.metadata["table-uuid"] !== expectedUuid) {
      throw new Error(
        `destination table UUID mismatch for ${entry.logical}: ${JSON.stringify(loaded.body.metadata["table-uuid"])} != ${expectedUuid}`,
      );
    }
    if (
      typeof loaded.body.metadata.location !== "string" ||
      !loaded.body.metadata.location.startsWith(`s3://${targetName}/`)
    ) {
      throw new Error(
        `destination table location is outside ${targetName}: ${JSON.stringify(loaded.body.metadata.location)}`,
      );
    }
  }
}

export async function createWarehouse(name) {
  requireDedicatedName(name, "warehouse name");
  const client = localS3Client();
  const warehouses = await listWarehouses();
  if (findWarehouseByName(warehouses, name)) {
    throw new Error(`warehouse already exists: ${name}`);
  }
  if (await bucketExists(client, name)) {
    throw new Error(`bucket already exists: ${name}`);
  }
  await createBucket(client, name);
  try {
    const created = await lakekeeperRequest(
      `${MANAGEMENT_BASE}/warehouse`,
      {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          "warehouse-name": name,
          "storage-profile": {
            type: "s3",
            bucket: name,
            region: S3_REGION,
            endpoint: WAREHOUSE_S3_ENDPOINT,
            "path-style-access": true,
            flavor: "s3-compat",
            "sts-enabled": false,
          },
          "storage-credential": {
            type: "s3",
            "credential-type": "access-key",
            "aws-access-key-id": S3_ACCESS_KEY_ID,
            "aws-secret-access-key": S3_SECRET_ACCESS_KEY,
          },
        }),
      },
      `create Lakekeeper warehouse ${name}`,
    );
    if (created.status !== 201 && created.status !== 200) {
      throw new Error(
        `create Lakekeeper warehouse ${name} failed: ${created.status} ${created.text.slice(0, 300)}`,
      );
    }
    const id = warehouseIdOf(created.body, `create warehouse ${name}`);
    if (created.body?.name !== name) {
      throw new Error(
        `create Lakekeeper warehouse ${name}: unexpected name in response`,
      );
    }
    const bucket = created.body?.["storage-profile"]?.bucket;
    if (bucket !== name) {
      throw new Error(
        `create Lakekeeper warehouse ${name}: unexpected bucket ${JSON.stringify(bucket)}`,
      );
    }
    return { name, bucket: name, warehouseId: id, id };
  } catch (error) {
    try {
      const after = await listWarehouses();
      if (!findWarehouseByName(after, name)) {
        await deleteEmptyBucket(client, name);
      }
    } catch {
      // Keep the original error; avoid deleting anything unless absence is proven.
    }
    throw error;
  }
}

export async function moveWarehouse(sourceName, targetName) {
  requireDedicatedName(sourceName, "source warehouse name");
  requireDedicatedName(targetName, "target warehouse name");
  if (sourceName === targetName) {
    throw new Error("source and target warehouse names must be different");
  }
  const client = localS3Client();
  const warehouses = await listWarehouses();
  const source = findWarehouseByName(warehouses, sourceName);
  if (!source) throw new Error(`source warehouse not found: ${sourceName}`);
  const sourceProfile = source["storage-profile"] ?? source.storageProfile;
  if (!sourceProfile || sourceProfile.bucket !== sourceName) {
    throw new Error(
      `source warehouse bucket mismatch: ${JSON.stringify(sourceProfile?.bucket)} (expected ${sourceName})`,
    );
  }
  const sourcePrefix = warehouseIdOf(source, `source warehouse ${sourceName}`);
  if (findWarehouseByName(warehouses, targetName)) {
    throw new Error(`destination warehouse already exists: ${targetName}`);
  }
  if (await bucketExists(client, targetName)) {
    throw new Error(`destination bucket already exists: ${targetName}`);
  }
  if (!(await bucketExists(client, sourceName))) {
    throw new Error(`source bucket not found: ${sourceName}`);
  }

  const work = mkdtempSync(join(tmpdir(), "shirokuma-3b-catalog-"));
  let targetCreated = false;
  try {
    const tableEntries = await listSourceTables(sourcePrefix, sourceName);
    if (tableEntries.length === 0) {
      throw new Error(`source warehouse has no user tables: ${sourceName}`);
    }
    const sourceInfo = await collectSourceBackup(
      client,
      sourceName,
      tableEntries,
      work,
    );

    const stageDir = join(work, "stage");
    runRestoreStage(sourceInfo.sourceDir, targetName, stageDir, work);
    const sourceUuidByLogical = new Map(
      tableEntries.map((entry) => [entry.logical, entry.sourceUuid]),
    );
    const stageInfo = await validateStageOutput({
      stageDir,
      sourceName,
      targetName,
      tableEntries,
      sourceUuidByLogical,
    });

    const target = await createWarehouse(targetName);
    targetCreated = true;
    await uploadAndVerifyTargetObjects(client, targetName, stageInfo);
    await registerAndVerifyTargetTables({
      prefix: target.warehouseId,
      targetName,
      tableEntries,
      stageInfo,
    });

    const resultTables = {};
    for (const key of Object.keys(stageInfo.result.tables).sort()) {
      resultTables[key] = stageInfo.result.tables[key];
    }
    const resultUuids = {};
    for (const key of Object.keys(stageInfo.result.uuids).sort()) {
      resultUuids[key] = stageInfo.result.uuids[key];
    }
    return { bucket: targetName, tables: resultTables, uuids: resultUuids };
  } catch (error) {
    if (targetCreated && error instanceof Error) {
      throw new Error(
        `${error.message}; destination ${targetName} was already created and may be partially prepared`,
      );
    }
    throw error;
  } finally {
    rmSync(work, { recursive: true, force: true });
  }
}
