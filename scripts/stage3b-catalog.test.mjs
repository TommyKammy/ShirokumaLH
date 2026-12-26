#!/usr/bin/env node
// Regression tests for scripts/stage3b-catalog.mjs.
//
// The live portion uses only the local development Lakekeeper
// (localhost:28181), SeaweedFS (localhost:28333) and the prebuilt local
// shirokuma-server with the fixed local development values. Every test creates
// random lh3b-* resources and removes only those resources on exit.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createHash, randomBytes, randomUUID } from "node:crypto";
import { existsSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { createServer as createNetServer } from "node:net";
import { setTimeout as sleep } from "node:timers/promises";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { gunzipSync } from "node:zlib";
import { AwsClient } from "../apps/edge/node_modules/aws4fetch/dist/aws4fetch.esm.mjs";
import { tableFromIPC } from "../apps/edge/node_modules/apache-arrow/Arrow.node.mjs";
import { createWarehouse, moveWarehouse } from "./stage3b-catalog.mjs";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const ENGINE = join(ROOT, "target/debug/shirokuma-server");
const LAKEKEEPER = "http://localhost:28181";
const MANAGEMENT = `${LAKEKEEPER}/management/v1`;
const CATALOG = `${LAKEKEEPER}/catalog/v1`;
const S3 = "http://localhost:28333";
const S3_REGION = "us-east-1";
const S3_ACCESS = "shirokuma-dev";
const S3_SECRET = "shirokuma-dev-secret";
const UUID_RE =
  /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;

function s3Client() {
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

function sha256(data) {
  return createHash("sha256").update(data).digest("hex");
}

async function httpJson(url, options = {}) {
  const res = await fetch(url, options);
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

async function localServicesReady() {
  try {
    const [warehouses, s3] = await Promise.all([
      fetch(`${MANAGEMENT}/warehouse`, { signal: AbortSignal.timeout(1500) }),
      fetch(`http://localhost:28333/`, { signal: AbortSignal.timeout(1500) }),
    ]);
    await warehouses.body?.cancel().catch(() => {});
    await s3.body?.cancel().catch(() => {});
    return warehouses.status === 200 && s3.status > 0;
  } catch {
    return false;
  }
}

async function listWarehousesRaw() {
  const res = await httpJson(`${MANAGEMENT}/warehouse`);
  assert.equal(res.status, 200, `list warehouses: ${res.status}`);
  return res.body?.warehouses ?? [];
}

async function pagedCatalog(prefix, path, field) {
  const items = [];
  let token;
  for (;;) {
    const url = new URL(`${CATALOG}/${prefix}/${path}`);
    if (token !== undefined) url.searchParams.set("pageToken", token);
    const res = await httpJson(url.toString());
    assert.equal(res.status, 200, `catalog ${path}: ${res.status} ${res.text}`);
    items.push(...(res.body?.[field] ?? []));
    const next = res.body?.["next-page-token"];
    if (typeof next !== "string" || next === "") return items;
    token = next;
  }
}

async function s3ListBucket(client, bucket, prefix = "") {
  const keys = [];
  let token;
  for (;;) {
    const url = new URL(`${S3}/${bucket}`);
    url.searchParams.set("list-type", "2");
    url.searchParams.set("max-keys", "1000");
    if (prefix !== "") url.searchParams.set("prefix", prefix);
    if (token !== undefined) url.searchParams.set("continuation-token", token);
    const res = await client.fetch(url.toString(), { method: "GET" });
    const xml = await res.text();
    if (res.status === 404) return [];
    assert.equal(res.status, 200, `list ${bucket}: ${xml.slice(0, 200)}`);
    for (const match of xml.matchAll(/<Key>([^<]*)<\/Key>/g)) {
      keys.push(decodeXml(match[1]));
    }
    if (!/<IsTruncated>\s*true\s*<\/IsTruncated>/i.test(xml)) return keys;
    const next = xml.match(
      /<NextContinuationToken>([^<]*)<\/NextContinuationToken>/,
    );
    assert.ok(next, `truncated listing for ${bucket} without continuation token`);
    token = decodeXml(next[1]);
  }
}

function objectUrl(bucket, key) {
  return `${S3}/${bucket}/${key
    .split("/")
    .map(encodeURIComponent)
    .join("/")}`;
}

async function s3Get(client, bucket, key) {
  const res = await client.fetch(objectUrl(bucket, key), { method: "GET" });
  if (!res.ok) throw new Error(`GET ${bucket}/${key}: ${res.status}`);
  return Buffer.from(await res.arrayBuffer());
}

async function s3Put(client, bucket, key, body) {
  const res = await client.fetch(objectUrl(bucket, key), {
    method: "PUT",
    body,
    headers: { "content-type": "application/octet-stream" },
  });
  const text = await res.text().catch(() => "");
  assert.ok(res.ok, `PUT ${bucket}/${key}: ${res.status} ${text.slice(0, 200)}`);
}

async function s3Delete(client, bucket, key) {
  const res = await client.fetch(objectUrl(bucket, key), { method: "DELETE" });
  await res.body?.cancel().catch(() => {});
  assert.ok(res.ok || res.status === 404, `DELETE ${bucket}/${key}: ${res.status}`);
}

async function snapshotBucket(client, bucket) {
  const keys = (await s3ListBucket(client, bucket)).sort();
  const result = {};
  for (const key of keys) {
    const data = await s3Get(client, bucket, key);
    result[key] = { sha256: sha256(data), size: data.length };
  }
  return result;
}

async function findWarehouse(name) {
  return (await listWarehousesRaw()).find((warehouse) => warehouse.name === name);
}

async function captureTables(warehouseName) {
  const warehouse = await findWarehouse(warehouseName);
  assert.ok(warehouse, `warehouse exists: ${warehouseName}`);
  const id = warehouse.id ?? warehouse["warehouse-id"];
  const result = {};
  const namespaces = await pagedCatalog(id, "namespaces", "namespaces");
  for (const ident of namespaces) {
    assert.equal(ident.length, 1);
    const namespace = ident[0];
    const identifiers = await pagedCatalog(
      id,
      `namespaces/${encodeURIComponent(namespace)}/tables`,
      "identifiers",
    );
    for (const identifier of identifiers) {
      const table = identifier.name;
      const loaded = await httpJson(
        `${CATALOG}/${id}/namespaces/${encodeURIComponent(namespace)}/tables/${encodeURIComponent(table)}`,
      );
      assert.equal(loaded.status, 200, `load ${warehouseName}.${namespace}.${table}`);
      result[`${namespace}/tables/${table}`] = {
        metadataLocation: loaded.body["metadata-location"],
        tableUuid: loaded.body.metadata?.["table-uuid"],
      };
    }
  }
  return result;
}

function parseS3Uri(uri) {
  assert.ok(typeof uri === "string" && uri.startsWith("s3://"), `s3 uri: ${uri}`);
  const rest = uri.slice(5);
  const slash = rest.indexOf("/");
  assert.ok(slash > 0, `s3 uri has key: ${uri}`);
  return { bucket: rest.slice(0, slash), key: rest.slice(slash + 1) };
}

async function readMetadata(client, metadataLocation) {
  const { bucket, key } = parseS3Uri(metadataLocation);
  const raw = await s3Get(client, bucket, key);
  const compressed = raw.length >= 2 && raw[0] === 0x1f && raw[1] === 0x8b;
  return JSON.parse((compressed ? gunzipSync(raw) : raw).toString("utf8"));
}

function freePort() {
  return new Promise((resolvePort, reject) => {
    const server = createNetServer();
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const address = server.address();
      const port = typeof address === "object" && address !== null ? address.port : 0;
      server.close(() => resolvePort(port));
    });
  });
}

async function startEngine(warehouseName) {
  assert.ok(existsSync(ENGINE), `missing prebuilt engine: ${ENGINE}`);
  const port = await freePort();
  const recent = [];
  const child = spawn(ENGINE, [], {
    cwd: ROOT,
    env: {
      PATH: process.env.PATH ?? "/usr/bin:/bin",
      HOME: process.env.HOME ?? "/tmp",
      TMPDIR: process.env.TMPDIR ?? "/tmp",
      SHIROKUMA_LISTEN: `127.0.0.1:${port}`,
      SHIROKUMA_CATALOG_TYPE: "lakekeeper",
      SHIROKUMA_CATALOG_VERSION: "0.15.1",
      SHIROKUMA_CATALOG_URI: `${LAKEKEEPER}/catalog`,
      SHIROKUMA_WAREHOUSE: warehouseName,
      SHIROKUMA_S3_ENDPOINT: S3,
      SHIROKUMA_S3_REGION: S3_REGION,
      SHIROKUMA_S3_ACCESS_KEY_ID: S3_ACCESS,
      SHIROKUMA_S3_SECRET_ACCESS_KEY: S3_SECRET,
      SHIROKUMA_S3_PATH_STYLE: "true",
    },
    stdio: ["ignore", "pipe", "pipe"],
  });
  const capture = (chunk) => {
    recent.push(chunk.toString());
    if (recent.length > 80) recent.shift();
  };
  child.stdout.on("data", capture);
  child.stderr.on("data", capture);
  const exited = new Promise((resolveExit) => {
    child.once("exit", (code, signal) => resolveExit({ code, signal }));
  });
  const handle = {
    child,
    exited,
    base: `http://127.0.0.1:${port}`,
    tail: () => recent.join("").slice(-2000),
    async stop() {
      if (child.exitCode !== null || child.signalCode !== null) return exited;
      child.kill("SIGTERM");
      const timer = setTimeout(() => child.kill("SIGKILL"), 5000);
      try {
        return await exited;
      } finally {
        clearTimeout(timer);
      }
    },
  };
  const deadline = Date.now() + 15_000;
  while (Date.now() < deadline) {
    if (child.exitCode !== null || child.signalCode !== null) {
      throw new Error(`engine exited before ready: ${handle.tail()}`);
    }
    try {
      const res = await fetch(`${handle.base}/healthz`);
      await res.body?.cancel().catch(() => {});
      if (res.ok) return handle;
    } catch {
      // keep waiting for the local listener
    }
    await sleep(100);
  }
  await handle.stop();
  throw new Error(`engine did not become ready: ${handle.tail()}`);
}

async function engineCreateTable(handle, namespace, table) {
  const res = await httpJson(`${handle.base}/v1/tables`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      namespace,
      table,
      row_identity: true,
      operation_id: randomUUID(),
      columns: [
        { name: "ID", logical_type: "BIGINT" },
        { name: "LABEL", logical_type: "VARCHAR" },
      ],
    }),
  });
  assert.equal(res.status, 201, `create table: ${res.status} ${res.text}`);
}

async function engineInsert(handle, namespace, table, values) {
  const binding = { name: "Q.S.T", namespace, table };
  const res = await fetch(`${handle.base}/v1/statements`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      sql: `INSERT INTO Q.S.T VALUES ${values}`,
      bindings: [binding],
      operation_id: randomUUID(),
    }),
  });
  const body = await res.arrayBuffer();
  assert.equal(res.status, 200, `insert: ${res.status} ${Buffer.from(body).toString("utf8").slice(0, 300)}`);
}

async function engineClone(handle, source, targetNamespace, targetTable) {
  const table = {
    namespace: source.namespace,
    table: source.table,
    target_namespace: targetNamespace,
    target: targetTable,
    evidence: `shirokuma.op.${randomBytes(16).toString("hex")}.0`,
    schema_id: null,
    history: null,
  };
  const plan = await httpJson(`${handle.base}/v1/clone`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ stage: "plan", table }),
  });
  assert.equal(plan.status, 200, `clone plan: ${plan.status} ${plan.text}`);
  assert.ok(plan.body?.plan, "clone plan must return a plan");
  const registered = await httpJson(`${handle.base}/v1/clone`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ stage: "register", table, plan: plan.body.plan }),
  });
  assert.equal(registered.status, 200, `clone register: ${registered.status} ${registered.text}`);
  assert.ok(
    !registered.body?.failure && !registered.body?.rejected,
    `clone register rejected: ${registered.text}`,
  );
  const inspected = await httpJson(`${handle.base}/v1/clone`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ stage: "inspect", table, plan: plan.body.plan }),
  });
  assert.equal(inspected.status, 200, `clone inspect: ${inspected.status} ${inspected.text}`);
  assert.equal(inspected.body?.confirmed, true, `clone inspect: ${inspected.text}`);
}

function normalizeArrowValue(value) {
  if (typeof value === "bigint") {
    return value <= BigInt(Number.MAX_SAFE_INTEGER) && value >= BigInt(Number.MIN_SAFE_INTEGER)
      ? Number(value)
      : value.toString();
  }
  return value;
}

async function engineSelect(handle, namespace, table) {
  const binding = { name: "Q.S.T", namespace, table };
  const res = await fetch(`${handle.base}/v1/statements`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      sql: 'SELECT "ID", "LABEL" FROM Q.S.T ORDER BY "ID"',
      bindings: [binding],
      operation_id: randomUUID(),
    }),
  });
  const raw = new Uint8Array(await res.arrayBuffer());
  assert.equal(res.status, 200, `select: ${res.status} ${Buffer.from(raw).toString("utf8").slice(0, 300)}`);
  const arrowTable = tableFromIPC(raw);
  const rows = [];
  for (let i = 0; i < arrowTable.numRows; i++) {
    rows.push(
      arrowTable.schema.fields.map((_, column) => normalizeArrowValue(arrowTable.getChildAt(column)?.get(i))),
    );
  }
  return rows;
}

async function cleanupName(client, name) {
  const errors = [];
  try {
    const warehouses = await listWarehousesRaw();
    for (const warehouse of warehouses.filter((item) => item.name === name)) {
      const id = warehouse.id ?? warehouse["warehouse-id"];
      try {
        const namespaces = await pagedCatalog(id, "namespaces", "namespaces");
        for (const ident of namespaces) {
          if (!Array.isArray(ident) || ident.length !== 1) continue;
          const namespace = ident[0];
          const identifiers = await pagedCatalog(
            id,
            `namespaces/${encodeURIComponent(namespace)}/tables`,
            "identifiers",
          );
          for (const identifier of identifiers) {
            const res = await httpJson(
              `${CATALOG}/${id}/namespaces/${encodeURIComponent(namespace)}/tables/${encodeURIComponent(identifier.name)}?purgeRequested=false`,
              { method: "DELETE" },
            );
            if (![200, 202, 204, 404].includes(res.status)) {
              errors.push(`drop table ${identifier.name}: ${res.status} ${res.text.slice(0, 120)}`);
            }
          }
          const res = await httpJson(
            `${CATALOG}/${id}/namespaces/${encodeURIComponent(namespace)}`,
            { method: "DELETE" },
          );
          if (![200, 202, 204, 404].includes(res.status)) {
            errors.push(`drop namespace ${namespace}: ${res.status} ${res.text.slice(0, 120)}`);
          }
        }
        const deleted = await httpJson(`${MANAGEMENT}/warehouse/${id}`, { method: "DELETE" });
        if (![200, 202, 204, 404].includes(deleted.status)) {
          errors.push(`delete warehouse ${name}: ${deleted.status} ${deleted.text.slice(0, 120)}`);
        }
      } catch (error) {
        errors.push(`cleanup warehouse ${name}: ${error.message}`);
      }
    }
  } catch (error) {
    errors.push(`list warehouses for cleanup ${name}: ${error.message}`);
  }
  try {
    for (const key of await s3ListBucket(client, name)) {
      await s3Delete(client, name, key);
    }
    const res = await client.fetch(`${S3}/${name}`, { method: "DELETE" });
    await res.body?.cancel().catch(() => {});
    if (!res.ok && res.status !== 404) errors.push(`delete bucket ${name}: ${res.status}`);
  } catch (error) {
    errors.push(`cleanup bucket ${name}: ${error.message}`);
  }
  return errors;
}

const LIVE = await localServicesReady();
const CAN_RUN_LIVE = LIVE && existsSync(ENGINE);

test("validates dedicated names before using network services", async () => {
  const badNames = [
    "",
    "shirokuma",
    "warehouse",
    "lh3b-",
    "lh3b-Bad",
    "lh3b-abc-",
    `lh3b-${"a".repeat(60)}`,
  ];
  for (const name of badNames) {
    await assert.rejects(
      () => createWarehouse(name),
      /invalid warehouse name/,
      `createWarehouse rejects ${JSON.stringify(name)}`,
    );
  }
  await assert.rejects(
    () => moveWarehouse("shirokuma", "lh3b-ok"),
    /invalid source warehouse name/,
  );
  await assert.rejects(
    () => moveWarehouse("lh3b-ok", "shirokuma"),
    /invalid target warehouse name/,
  );
  await assert.rejects(
    () => moveWarehouse("lh3b-same", "lh3b-same"),
    /must be different/,
  );
});

test(
  "creates dedicated warehouses and transfers all tables twice without changing sources",
  {
    skip: !LIVE
      ? "local Lakekeeper/SeaweedFS are not reachable"
      : !existsSync(ENGINE)
        ? `missing prebuilt local engine ${ENGINE}`
        : false,
    timeout: 180_000,
  },
  async () => {
    const id = randomBytes(4).toString("hex");
    const sourceName = `lh3b-${id}-src`;
    const dest1Name = `lh3b-${id}-d1`;
    const dest2Name = `lh3b-${id}-d2`;
    const existingName = `lh3b-${id}-existing`;
    const bucketOnlyName = `lh3b-${id}-bucket`;
    const junkSourceName = `lh3b-${id}-junk`;
    const junkTargetName = `lh3b-${id}-junkdst`;
    const allNames = [
      sourceName,
      dest1Name,
      dest2Name,
      existingName,
      bucketOnlyName,
      junkSourceName,
      junkTargetName,
    ];
    const client = s3Client();
    const activeEngines = new Set();
    let testError;
    try {
      const sourceInfo = await createWarehouse(sourceName);
      assert.deepEqual(
        { name: sourceInfo.name, bucket: sourceInfo.bucket },
        { name: sourceName, bucket: sourceName },
      );
      assert.match(sourceInfo.warehouseId, UUID_RE);
      assert.equal(sourceInfo.id, sourceInfo.warehouseId);
      await assert.rejects(
        () => createWarehouse(sourceName),
        /warehouse already exists/,
      );
      const existingInfo = await createWarehouse(existingName);
      assert.equal(existingInfo.name, existingName);
      const bucketRes = await client.fetch(`${S3}/${bucketOnlyName}`, { method: "PUT" });
      await bucketRes.body?.cancel().catch(() => {});
      assert.equal(bucketRes.status, 200, "create bucket-only destination fixture");

      const namespaces = [`d_${randomUUID().replaceAll("-", "")}`, `d_${randomUUID().replaceAll("-", "")}`];
      const tableNames = [`t_${randomUUID().replaceAll("-", "")}`, `t_${randomUUID().replaceAll("-", "")}`];
      const cloneTable = `t_${randomUUID().replaceAll("-", "")}`;
      const logical = [
        `${namespaces[0]}/tables/${tableNames[0]}`,
        `${namespaces[0]}/tables/${cloneTable}`,
        `${namespaces[1]}/tables/${tableNames[1]}`,
      ].sort();

      let engine = await startEngine(sourceName);
      activeEngines.add(engine);
      await engineCreateTable(engine, namespaces[0], tableNames[0]);
      await engineInsert(engine, namespaces[0], tableNames[0], "(1, 'one'), (2, 'two')");
      await engineClone(
        engine,
        { namespace: namespaces[0], table: tableNames[0] },
        namespaces[0],
        cloneTable,
      );
      await engineInsert(engine, namespaces[0], tableNames[0], "(3, 'three')");
      await engineCreateTable(engine, namespaces[1], tableNames[1]);
      await engineInsert(engine, namespaces[1], tableNames[1], "(10, 'ten')");
      await engine.stop();
      activeEngines.delete(engine);

      const sourceTablesBefore = await captureTables(sourceName);
      assert.deepEqual(Object.keys(sourceTablesBefore).sort(), logical);
      const sourceSnapshotBefore = await snapshotBucket(client, sourceName);
      assert.ok(Object.keys(sourceSnapshotBefore).length > 0, "source has physical objects");
      const sourceUuids = Object.fromEntries(
        logical.map((key) => [key, sourceTablesBefore[key].tableUuid]),
      );
      for (const key of logical) {
        assert.match(sourceUuids[key], UUID_RE);
        assert.ok(sourceTablesBefore[key].metadataLocation.startsWith(`s3://${sourceName}/`));
      }

      await assert.rejects(
        () => moveWarehouse(sourceName, existingName),
        /destination warehouse already exists/,
      );
      assert.deepEqual(await snapshotBucket(client, existingName), {});
      await assert.rejects(
        () => moveWarehouse(sourceName, bucketOnlyName),
        /destination bucket already exists/,
      );
      assert.equal(await findWarehouse(bucketOnlyName), undefined);
      assert.deepEqual(await snapshotBucket(client, bucketOnlyName), {});
      assert.deepEqual(await snapshotBucket(client, sourceName), sourceSnapshotBefore);
      assert.deepEqual(await captureTables(sourceName), sourceTablesBefore);

      // Exact inventory: a dedicated source containing an unreferenced object
      // must be refused by restore_iceberg stage before any target is created.
      await createWarehouse(junkSourceName);
      engine = await startEngine(junkSourceName);
      activeEngines.add(engine);
      const junkNamespace = `d_${randomUUID().replaceAll("-", "")}`;
      const junkTable = `t_${randomUUID().replaceAll("-", "")}`;
      await engineCreateTable(engine, junkNamespace, junkTable);
      await engineInsert(engine, junkNamespace, junkTable, "(1, 'one')");
      await engine.stop();
      activeEngines.delete(engine);
      await s3Put(client, junkSourceName, "unreferenced/probe.bin", Buffer.from("extra"));
      const junkSnapshotBefore = await snapshotBucket(client, junkSourceName);
      await assert.rejects(
        () => moveWarehouse(junkSourceName, junkTargetName),
        /unreferenced or unsupported files/,
      );
      assert.equal(await findWarehouse(junkTargetName), undefined);
      const targetHead = await client.fetch(`${S3}/${junkTargetName}`, { method: "HEAD" });
      await targetHead.body?.cancel().catch(() => {});
      assert.equal(targetHead.status, 404, "failed stage must not create the target bucket");
      assert.deepEqual(await snapshotBucket(client, junkSourceName), junkSnapshotBefore);

      const first = await moveWarehouse(sourceName, dest1Name);
      assert.deepEqual(Object.keys(first).sort(), ["bucket", "tables", "uuids"]);
      assert.equal(first.bucket, dest1Name);
      assert.deepEqual(Object.keys(first.tables).sort(), logical);
      assert.deepEqual(Object.keys(first.uuids).sort(), [...new Set(Object.values(sourceUuids))].sort());
      for (const key of logical) {
        assert.ok(first.tables[key].startsWith(`s3://${dest1Name}/`));
        assert.match(first.tables[key], /\.metadata\.json$/);
        const oldUuid = sourceUuids[key];
        const newUuid = first.uuids[oldUuid];
        assert.match(newUuid, UUID_RE);
        assert.notEqual(newUuid, oldUuid);
      }
      assert.equal(new Set(Object.values(first.uuids)).size, logical.length);

      assert.deepEqual(await snapshotBucket(client, sourceName), sourceSnapshotBefore);
      assert.deepEqual(await captureTables(sourceName), sourceTablesBefore);

      const dest1Tables = await captureTables(dest1Name);
      assert.deepEqual(Object.keys(dest1Tables).sort(), logical);
      const dest1Snapshot = await snapshotBucket(client, dest1Name);
      assert.deepEqual(
        Object.keys(dest1Snapshot).sort(),
        Object.keys(sourceSnapshotBefore).sort(),
        "stage preserves object keys",
      );
      for (const key of logical) {
        assert.equal(dest1Tables[key].metadataLocation, first.tables[key]);
        assert.equal(dest1Tables[key].tableUuid, first.uuids[sourceUuids[key]]);
        const doc = await readMetadata(client, dest1Tables[key].metadataLocation);
        assert.equal(doc["table-uuid"], first.uuids[sourceUuids[key]]);
        assert.ok(doc.location.startsWith(`s3://${dest1Name}/`));
        assert.ok(!JSON.stringify(doc).includes(`s3://${sourceName}/`));
      }
      for (const key of Object.keys(sourceSnapshotBefore)) {
        if (key.endsWith(".parquet")) {
          assert.equal(dest1Snapshot[key].sha256, sourceSnapshotBefore[key].sha256, `Parquet preserved for ${key}`);
        }
      }

      const dest1SnapshotBefore = await snapshotBucket(client, dest1Name);
      const dest1TablesBefore = await captureTables(dest1Name);
      await assert.rejects(
        () => moveWarehouse(sourceName, dest1Name),
        /destination warehouse already exists/,
      );
      assert.deepEqual(await snapshotBucket(client, dest1Name), dest1SnapshotBefore);
      assert.deepEqual(await captureTables(dest1Name), dest1TablesBefore);
      assert.deepEqual(await snapshotBucket(client, sourceName), sourceSnapshotBefore);

      const second = await moveWarehouse(dest1Name, dest2Name);
      assert.deepEqual(Object.keys(second).sort(), ["bucket", "tables", "uuids"]);
      assert.equal(second.bucket, dest2Name);
      assert.deepEqual(Object.keys(second.tables).sort(), logical);
      const firstNewUuids = Object.values(first.uuids).sort();
      assert.deepEqual(Object.keys(second.uuids).sort(), firstNewUuids);
      const allPreviousUuids = new Set([...Object.values(sourceUuids), ...Object.values(first.uuids)]);
      for (const key of logical) {
        const oldUuid = sourceUuids[key];
        const new1 = first.uuids[oldUuid];
        const new2 = second.uuids[new1];
        assert.match(new2, UUID_RE);
        assert.notEqual(new2, new1);
        assert.ok(!allPreviousUuids.has(new2));
        assert.notEqual(new2, oldUuid);
        assert.ok(second.tables[key].startsWith(`s3://${dest2Name}/`));
      }
      assert.equal(new Set(Object.values(second.uuids)).size, logical.length);
      assert.deepEqual(await snapshotBucket(client, dest1Name), dest1SnapshotBefore);
      assert.deepEqual(await captureTables(dest1Name), dest1TablesBefore);
      assert.deepEqual(await snapshotBucket(client, sourceName), sourceSnapshotBefore);
      assert.deepEqual(await captureTables(sourceName), sourceTablesBefore);

      const dest2Tables = await captureTables(dest2Name);
      const dest2Snapshot = await snapshotBucket(client, dest2Name);
      assert.deepEqual(Object.keys(dest2Snapshot).sort(), Object.keys(sourceSnapshotBefore).sort());
      for (const key of logical) {
        const new1 = first.uuids[sourceUuids[key]];
        const new2 = second.uuids[new1];
        assert.equal(dest2Tables[key].metadataLocation, second.tables[key]);
        assert.equal(dest2Tables[key].tableUuid, new2);
        const doc = await readMetadata(client, dest2Tables[key].metadataLocation);
        assert.equal(doc["table-uuid"], new2);
        assert.ok(doc.location.startsWith(`s3://${dest2Name}/`));
        const serialized = JSON.stringify(doc);
        assert.ok(!serialized.includes(`s3://${sourceName}/`));
        assert.ok(!serialized.includes(`s3://${dest1Name}/`));
      }
      for (const key of Object.keys(sourceSnapshotBefore)) {
        if (key.endsWith(".parquet")) {
          assert.equal(dest2Snapshot[key].sha256, sourceSnapshotBefore[key].sha256, `Parquet preserved on second move for ${key}`);
        }
      }

      engine = await startEngine(dest2Name);
      activeEngines.add(engine);
      const rows1 = await engineSelect(engine, namespaces[0], tableNames[0]);
      const cloneRows = await engineSelect(engine, namespaces[0], cloneTable);
      const rows2 = await engineSelect(engine, namespaces[1], tableNames[1]);
      assert.deepEqual(rows1, [[1, "one"], [2, "two"], [3, "three"]]);
      assert.deepEqual(cloneRows, [[1, "one"], [2, "two"]]);
      assert.deepEqual(rows2, [[10, "ten"]]);
      await engine.stop();
      activeEngines.delete(engine);
    } catch (error) {
      testError = error;
    } finally {
      for (const engine of activeEngines) {
        try {
          await engine.stop();
        } catch {
          // Best effort before cleanup checks below.
        }
      }
    }
    const cleanupErrors = [];
    for (const name of allNames) {
      cleanupErrors.push(...(await cleanupName(client, name)));
    }
    assert.deepEqual(cleanupErrors, [], `cleanup errors: ${cleanupErrors.join("; ")}`);
    if (testError) throw testError;
  },
);
