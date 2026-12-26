#!/usr/bin/env node
// Local unit/regression tests for the 3D-03 previous-version update harness.
// These tests do not start the engine/edges, do not touch localhost services
// and never read .env/.dev.vars. Only synthetic values and temp directories.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  chmodSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  statSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import test from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import {
  AddOnlyDeltaError,
  ENGINE_RELATIVE_PATH,
  ISOLATED_CATALOG_URI,
  ISOLATED_S3_ENDPOINT,
  MIXED_ADDED_ROWS,
  RESTORED_SUFFIX,
  SCHEMA_NAME,
  TABLE_SPECS,
  TARGETS,
  WORK_PREFIX,
  assertAddOnlyDelta,
  assertDistinctRoots,
  assertSqlIdentifier,
  buildEngineRecord,
  buildInsertSql,
  buildMergeSql,
  cleanChildEnv,
  cleanupSyntheticResources,
  compareEngines,
  copyTreeVerified,
  diffManagementSnapshots,
  diffRowsByKey,
  diffTableMap,
  expectedMixedDeltaTables,
  expectedMixedTables,
  hashFileSha256,
  listTreeManifest,
  makeRunNames,
  readPrivateJson,
  redactSecrets,
  replayAddOnlyDelta,
  reportFailed,
  safeRemoveWorkDir,
  sqlLiteral,
  validateSourceRoot,
  verifyAddOnlyDelta,
  writePrivateJson,
  writeWranglerConfig,
  wranglerConfigFor,
} from "./stage3d-upgrade.mjs";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");

function withTemp(prefix, work) {
  const temp = mkdtempSync(join(tmpdir(), prefix));
  try {
    return work(temp);
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
}

function makeFakeSourceRoot({ engine = true, engineContent = "#!/bin/sh\nexit 0\n" } = {}) {
  const root = mkdtempSync(join(tmpdir(), "stage3d-upgrade-source-"));
  for (const dir of [
    "apps/edge/dist",
    "apps/edge/wasm",
    "apps/edge/src",
    "apps/edge/migrations",
    "apps/edge/node_modules/wrangler/bin",
    "apps/web/dist",
  ]) {
    mkdirSync(join(root, dir), { recursive: true });
  }
  writeFileSync(join(root, "apps/edge/dist/node-server.mjs"), "export default {};\n");
  writeFileSync(join(root, "apps/edge/wasm/core.wasm"), "synthetic-wasm");
  writeFileSync(join(root, "apps/edge/src/index.ts"), "export default {};\n");
  writeFileSync(join(root, "apps/web/dist/index.html"), "<!doctype html>");
  writeFileSync(join(root, "apps/edge/migrations/0001_test.sql"), "select 1;\n");
  writeFileSync(join(root, "apps/edge/node_modules/wrangler/bin/wrangler.js"), "#!/usr/bin/env node\n");
  if (engine) {
    mkdirSync(join(root, "target/debug"), { recursive: true });
    writeFileSync(join(root, ENGINE_RELATIVE_PATH), engineContent);
    chmodSync(join(root, ENGINE_RELATIVE_PATH), 0o755);
  }
  return root;
}

test("synthetic names, identifiers, literals and SQL builders are safe and deterministic", () => {
  assert.deepEqual(TARGETS, ["native", "workers"]);
  assert.equal(ISOLATED_CATALOG_URI, "http://localhost:38181/catalog");
  assert.equal(ISOLATED_S3_ENDPOINT, "http://localhost:38333");
  assert.equal(SCHEMA_NAME, "S");
  assert.equal(RESTORED_SUFFIX, "_RESTORED");

  const native = makeRunNames("native", 1_800_000_000_000, "a1b2c3");
  const workers = makeRunNames("workers", 1_800_000_000_000, "a1b2c3");
  assert.notDeepEqual(native, workers);
  for (const names of [native, workers]) {
    for (const value of Object.values(names)) assertSqlIdentifier(value);
    assert.match(names.database, /^LH3D_D_/);
    assert.match(names.warehouse, /^LH3D_W_/);
    assert.match(names.roleBase, /^LH3D_R_/);
    assert.match(names.roleDelta, /^LH3D_RX_/);
  }
  assert.throws(() => makeRunNames("cloudflare"), /unknown target/);
  assert.throws(() => makeRunNames("native", 1, "../bad"), /invalid run suffix/);
  assert.throws(() => assertSqlIdentifier("lowercase"), /safe synthetic/);
  assert.throws(() => assertSqlIdentifier("DB.S.T"), /safe synthetic/);

  assert.equal(sqlLiteral(null), "NULL");
  assert.equal(sqlLiteral(12), "12");
  assert.equal(sqlLiteral(12n), "12");
  assert.equal(sqlLiteral(true), "TRUE");
  assert.equal(sqlLiteral("o'hare"), "'o''hare'");
  assert.throws(() => sqlLiteral(Number.NaN), /non-finite/);
  assert.throws(() => sqlLiteral({}), /unsupported SQL literal/);

  const insert = buildInsertSql(
    "LH3D_D_TEST",
    "S",
    "ORDERS",
    ["ID", "REGION", "AMOUNT"],
    [[1, "east", 120], [2, "o'k", 3]],
  );
  assert.match(insert, /^INSERT INTO LH3D_D_TEST\.S\.ORDERS \(ID, REGION, AMOUNT\) VALUES /);
  assert.match(insert, /\(1, 'east', 120\)/);
  assert.match(insert, /\(2, 'o''k', 3\)/);
  assert.throws(() => buildInsertSql("D", "S", "T", ["ID"], []), /must not be empty/);

  const merge = buildMergeSql(
    "LH3D_D_TEST",
    "S",
    "ORDERS_RESTORED",
    ["ID", "REGION", "AMOUNT"],
    [[101, "east", 30], [102, "south", 65]],
  );
  assert.match(merge, /^MERGE INTO LH3D_D_TEST\.S\.ORDERS_RESTORED t USING \(SELECT 101 AS ID/);
  assert.match(merge, /UNION ALL SELECT 102 AS ID, 'south' AS REGION, 65 AS AMOUNT/);
  assert.match(merge, /ON t\.ID = s\.ID WHEN MATCHED THEN UPDATE SET REGION = s\.REGION, AMOUNT = s\.AMOUNT/);
  assert.match(merge, /WHEN NOT MATCHED THEN INSERT \(ID, REGION, AMOUNT\) VALUES \(s\.ID, s\.REGION, s\.AMOUNT\)/);
  assert.throws(() => buildMergeSql("D", "S", "T", ["ID", "V"], [[1, "x"]], "MISSING"), /key is not in columns/);
});

test("row and management diffs report only added rows and added role/grants", () => {
  const baseline = [[1, "alpha"], [2, "beta"]];
  const resumed = [[1, "alpha"], [2, "beta"], [101, "gamma"]];
  const diff = diffRowsByKey(baseline, resumed);
  assert.deepEqual(diff.added, [[101, "gamma"]]);
  assert.deepEqual(diff.removed, []);
  assert.deepEqual(diff.changed, []);
  const changed = diffRowsByKey(baseline, [[1, "alpha"], [2, "changed"], [101, "gamma"]]);
  assert.deepEqual(changed.added, [[101, "gamma"]]);
  assert.equal(changed.changed.length, 1);
  assert.equal(changed.changed[0].key, "2");
  assert.deepEqual(diffRowsByKey(baseline, [[1, "alpha"]]).removed, [[2, "beta"]]);
  assert.throws(() => diffRowsByKey([[1, "a"]], [[1, "a"], [1, "b"]]), /duplicate current key/);

  const baselineTables = Object.fromEntries(TABLE_SPECS.map((spec) => [spec.name, spec.baseline.map((row) => [...row])]));
  const resumedTables = Object.fromEntries(TABLE_SPECS.map((spec) => [spec.name, [...spec.baseline, ...spec.delta].map((row) => [...row])]));
  const tableDiff = diffTableMap(TABLE_SPECS, baselineTables, resumedTables);
  for (const spec of TABLE_SPECS) {
    assert.deepEqual(tableDiff[spec.name].added, spec.delta.map((row) => [...row]));
    assert.deepEqual(tableDiff[spec.name].removed, []);
    assert.deepEqual(tableDiff[spec.name].changed, []);
  }

  const baseManagement = {
    roles: [{ name: "ROLE_A", owner: "ACCOUNTADMIN", comment: null, inSysadminHierarchy: "N", assignedToUsers: 0, grantedToRoles: 0, grantedRoles: 0 }],
    grants: {
      ROLE_A: [{ privilege: "SELECT", grantedOn: "TABLE", name: "DB.S.ORDERS", grantedTo: "ROLE", granteeName: "ROLE_A", grantOption: false }],
    },
  };
  const resumedManagement = {
    roles: [
      ...baseManagement.roles,
      { name: "ROLE_B", owner: "ACCOUNTADMIN", comment: null, inSysadminHierarchy: "N", assignedToUsers: 0, grantedToRoles: 0, grantedRoles: 0 },
    ],
    grants: {
      ROLE_A: [...baseManagement.grants.ROLE_A],
      ROLE_B: [{ privilege: "SELECT", grantedOn: "TABLE", name: "DB.S.ORDERS", grantedTo: "ROLE", granteeName: "ROLE_B", grantOption: false }],
    },
  };
  const managementDiff = diffManagementSnapshots(baseManagement, resumedManagement);
  assert.deepEqual(managementDiff.rolesAdded.map((role) => role.name), ["ROLE_B"]);
  assert.deepEqual(managementDiff.rolesRemoved, []);
  assert.deepEqual(managementDiff.rolesChanged, []);
  assert.deepEqual(Object.keys(managementDiff.grantsAdded), ["ROLE_B"]);
  assert.deepEqual(managementDiff.grantsRemoved, {});
});

test("cold backup copy verifies manifests, rejects symlinks/non-empty destinations and preserves private modes", () => {
  withTemp("stage3d-upgrade-copy-", (temp) => {
    const source = join(temp, "source");
    mkdirSync(join(source, "nested"), { recursive: true, mode: 0o700 });
    writeFileSync(join(source, "account.sqlite"), Buffer.from("synthetic-db"));
    writeFileSync(join(source, "nested", "zero.bin"), Buffer.alloc(0));

    const manifest = listTreeManifest(source);
    assert.equal(manifest.fileCount, 2);
    assert.equal(manifest.totalBytes, Buffer.byteLength("synthetic-db"));
    assert.match(manifest.files["account.sqlite"].sha256, /^[0-9a-f]{64}$/);

    const destination = join(temp, "destination");
    const copied = copyTreeVerified(source, destination);
    assert.deepEqual(copied, manifest);
    assert.equal(readFileSync(join(destination, "nested", "zero.bin")).length, 0);
    assert.equal(statSync(join(destination, "account.sqlite")).mode & 0o777, 0o600);
    assert.equal(statSync(destination).mode & 0o777, 0o700);

    const second = join(temp, "second");
    assert.deepEqual(copyTreeVerified(destination, second, { expectedManifest: manifest }), manifest);
    assert.throws(
      () => copyTreeVerified(source, second, { expectedManifest: manifest }),
      /not empty/,
    );
    assert.throws(
      () => copyTreeVerified(source, join(temp, "bad"), { expectedManifest: { files: { x: { sha256: "0", bytes: 0 } } } }),
      /expected manifest/,
    );

    const linkedSource = join(temp, "linked-source");
    mkdirSync(linkedSource);
    writeFileSync(join(linkedSource, "real"), "data");
    symlinkSync(join(linkedSource, "real"), join(linkedSource, "link"));
    assert.throws(() => listTreeManifest(linkedSource), /symlink/);
    assert.throws(() => copyTreeVerified(linkedSource, join(temp, "linked-dest")), /symlink/);

    const privateJson = join(temp, "private.json");
    writePrivateJson(privateJson, { synthetic: "value" });
    assert.equal(statSync(privateJson).mode & 0o777, 0o600);
    assert.deepEqual(readPrivateJson(privateJson), { synthetic: "value" });
  });
});

test("work directory removal refuses paths outside the dedicated temporary prefix", () => {
  const dedicated = mkdtempSync(join(tmpdir(), WORK_PREFIX));
  writeFileSync(join(dedicated, "file"), "data");
  safeRemoveWorkDir(dedicated);
  assert.equal(existsSync(dedicated), false);

  const other = mkdtempSync(join(tmpdir(), "stage3d-not-ours-"));
  try {
    assert.throws(() => safeRemoveWorkDir(other), /refusing to remove/);
    assert.equal(existsSync(other), true);
  } finally {
    rmSync(other, { recursive: true, force: true });
  }
});

test("secrets, bearer tokens and internal parent environment values are not propagated or printed", () => {
  const out = redactSecrets("setup=SECRET_ONE pat=SECRET_TWO header=Bearer abc.DEF-123 tail", [
    "SECRET_ONE",
    "SECRET_TWO",
  ]);
  assert.equal(out.includes("SECRET_ONE"), false);
  assert.equal(out.includes("SECRET_TWO"), false);
  assert.equal(out.includes("abc.DEF-123"), false);
  assert.match(out, /Bearer \[redacted\]/);
  assert.ok(out.endsWith("tail"));

  withTemp("stage3d-upgrade-env-", (temp) => {
    const parentSentinel = "PARENT_SENTINEL_NOT_FOR_CHILD";
    process.env[parentSentinel] = "must-not-leak";
    try {
      const env = cleanChildEnv(temp, { BETTER_AUTH_SECRET: "synthetic-secret", ENGINE_URL: "http://127.0.0.1:1" });
      assert.equal(env.BETTER_AUTH_SECRET, "synthetic-secret");
      assert.equal(env.ENGINE_URL, "http://127.0.0.1:1");
      assert.equal(Object.hasOwn(env, parentSentinel), false);
      assert.equal(Object.hasOwn(env, "SETUP_TOKEN"), false);
      assert.equal(env.CI, "1");
      assert.ok(env.HOME.startsWith(resolve(temp)));
      assert.ok(env.TMPDIR.startsWith(resolve(temp)));
      assert.equal(existsSync(env.TMPDIR), true);
    } finally {
      delete process.env[parentSentinel];
    }
  });

  assert.equal(reportFailed({ failures: [] }), false);
  assert.equal(reportFailed({ failures: [{ check: "x" }] }), true);
});

test("synthetic resource cleanup attempts each own DDL once, continues after failure and redacts errors", async () => {
  const calls = [];
  const result = await cleanupSyntheticResources({
    base: "http://127.0.0.1:1",
    adminToken: "synthetic-admin-secret",
    database: "LH3D_D_TEST",
    warehouse: "LH3D_W_TEST",
    createdDatabase: true,
    createdWarehouse: true,
    secrets: ["synthetic-admin-secret", "synthetic-leak"],
    request: async (base, token, sql) => {
      calls.push({ base, token, sql });
      if (sql === "DROP DATABASE LH3D_D_TEST") throw new Error("lost synthetic-leak response");
      return { status: 200, body: "" };
    },
  });
  assert.deepEqual(calls.map((call) => call.sql), [
    "DROP DATABASE LH3D_D_TEST",
    "DROP WAREHOUSE LH3D_W_TEST",
  ]);
  assert.equal(calls[0].base, "http://127.0.0.1:1");
  assert.equal(calls[0].token, "synthetic-admin-secret");
  assert.equal(result.attempted, 2);
  assert.equal(result.notes.length, 1);
  assert.match(result.notes[0], /DROP DATABASE LH3D_D_TEST failed/);
  assert.equal(result.notes[0].includes("synthetic-leak"), false);
  assert.match(result.notes[0], /\[redacted\]/);

  const failedCalls = [];
  const failed = await cleanupSyntheticResources({
    base: "http://127.0.0.1:1",
    adminToken: "t",
    database: "LH3D_D_TEST",
    warehouse: "LH3D_W_TEST",
    createdDatabase: true,
    createdWarehouse: true,
    request: async (_base, _token, sql) => {
      failedCalls.push(sql);
      return { status: 500, body: { code: "INTERNAL_ERROR", message: "synthetic failure" } };
    },
  });
  assert.equal(failedCalls.length, 2);
  assert.deepEqual(failedCalls, ["DROP DATABASE LH3D_D_TEST", "DROP WAREHOUSE LH3D_W_TEST"]);
  assert.equal(failed.attempted, 2);
  assert.equal(failed.notes.length, 2);

  const noneCalls = [];
  const none = await cleanupSyntheticResources({
    base: "http://127.0.0.1:1",
    adminToken: "t",
    database: "LH3D_D_TEST",
    warehouse: "LH3D_W_TEST",
    request: async (_base, _token, sql) => {
      noneCalls.push(sql);
      return { status: 200 };
    },
  });
  assert.equal(noneCalls.length, 0);
  assert.equal(none.attempted, 0);
  assert.deepEqual(none.notes, []);
});

test("source roots require engines, record hashes/stages and allow identical binaries", () => {
  const previous = makeFakeSourceRoot({ engineContent: "#!/bin/sh\necho previous\n" });
  const current = makeFakeSourceRoot({ engineContent: "#!/bin/sh\necho previous\n" });
  const different = makeFakeSourceRoot({ engineContent: "#!/bin/sh\necho current\n" });
  const missing = makeFakeSourceRoot({ engine: false });
  const notExecutable = makeFakeSourceRoot();
  try {
    const previousInfo = validateSourceRoot(previous, "previous");
    assert.equal(previousInfo.root, resolve(previous));
    assert.ok(previousInfo.wranglerBin.endsWith("wrangler/bin/wrangler.js"));
    assert.equal(previousInfo.engine.relativePath, ENGINE_RELATIVE_PATH);
    assert.match(previousInfo.engine.sha256, /^[0-9a-f]{64}$/);
    assert.equal(previousInfo.engine.bytes, Buffer.byteLength("#!/bin/sh\necho previous\n"));

    const currentInfo = validateSourceRoot(current, "current");
    assert.equal(currentInfo.engine.sha256, previousInfo.engine.sha256);
    const sameStages = [
      { target: "native", stage: "previous-write", binary: "previous", sha256: previousInfo.engine.sha256 },
      { target: "native", stage: "current-restart", binary: "current", sha256: currentInfo.engine.sha256 },
    ];
    const sameRecord = buildEngineRecord(previousInfo, currentInfo, sameStages);
    assert.equal(sameRecord.sameBinary, true);
    assert.equal(sameRecord.previous.sha256, previousInfo.engine.sha256);
    assert.equal(sameRecord.current.sha256, currentInfo.engine.sha256);
    assert.deepEqual(sameRecord.stages, sameStages);
    assert.notEqual(sameRecord.stages, sameStages);

    const differentInfo = validateSourceRoot(different, "current");
    assert.notEqual(differentInfo.engine.sha256, previousInfo.engine.sha256);
    const differentRecord = compareEngines(previousInfo, differentInfo);
    assert.equal(differentRecord.sameBinary, false);
    assert.equal(differentRecord.previous.sha256, previousInfo.engine.sha256);
    assert.equal(differentRecord.current.sha256, differentInfo.engine.sha256);
    assert.throws(() => compareEngines({}, differentInfo), /both previous and current engine hashes/);

    assert.doesNotThrow(() => assertDistinctRoots(current, previous));
    assert.throws(() => assertDistinctRoots(previous, previous), /different source root/);
    assert.throws(() => validateSourceRoot(missing, "previous"), /missing target\/debug\/shirokuma-server/);
    chmodSync(join(notExecutable, ENGINE_RELATIVE_PATH), 0o644);
    assert.throws(() => validateSourceRoot(notExecutable, "previous"), /not executable/);

    rmSync(join(previous, "apps/edge/wasm/core.wasm"));
    assert.throws(() => validateSourceRoot(previous, "previous"), /missing apps\/edge\/wasm\/core\.wasm/);
    assert.throws(() => validateSourceRoot(join(previous, "does-not-exist"), "previous"), /does not exist/);
  } finally {
    rmSync(previous, { recursive: true, force: true });
    rmSync(current, { recursive: true, force: true });
    rmSync(different, { recursive: true, force: true });
    rmSync(missing, { recursive: true, force: true });
    rmSync(notExecutable, { recursive: true, force: true });
  }
});

test("engine hashing reads in small chunks and matches single-buffer SHA-256", () => {
  withTemp("stage3d-upgrade-hash-", (temp) => {
    const content = Buffer.from(
      Array.from({ length: 4096 }, (_, index) => String.fromCharCode(33 + (index * 31) % 90)).join(""),
      "utf8",
    );
    const path = join(temp, "synthetic-engine");
    writeFileSync(path, content);
    const expected = createHash("sha256").update(content).digest("hex");
    assert.deepEqual(hashFileSha256(path), {
      sha256: expected,
      bytes: content.length,
    });
    for (const chunkSize of [1, 17, 1024, 65536]) {
      assert.deepEqual(hashFileSha256(path, chunkSize), {
        sha256: expected,
        bytes: content.length,
      });
    }
    assert.throws(() => hashFileSha256(path, 0), /positive integer/);
    assert.throws(() => hashFileSha256(path, 1.5), /positive integer/);
  });
});

test("mixed scenario expectations are independent and guard accepts add-only 103 then rejects actual change/remove", async () => {
  const canonical = (rows) =>
    [...rows].map((row) => [...row]).sort((a, b) => JSON.stringify(a).localeCompare(JSON.stringify(b)));
  const resumed = Object.fromEntries(
    TABLE_SPECS.map((spec) => [spec.name, [...spec.baseline, ...spec.delta].map((row) => [...row])]),
  );
  const mixedDiff = diffTableMap(TABLE_SPECS, resumed, expectedMixedTables());
  const normalExpected = Object.fromEntries(
    TABLE_SPECS.map((spec) => [spec.name, canonical(spec.delta)]),
  );
  const mixedExpected = expectedMixedDeltaTables();
  assert.deepEqual(mixedExpected.ORDERS, [[103, "mixed", 77]]);
  assert.deepEqual(mixedExpected.CUSTOMERS, []);
  assert.notDeepEqual(mixedExpected, normalExpected);
  assert.deepEqual(mixedDiff.ORDERS.added, MIXED_ADDED_ROWS.ORDERS.map((row) => [...row]));
  assert.equal(mixedDiff.ORDERS.changed.length, 1);
  assert.equal(mixedDiff.ORDERS.changed[0].key, "1");
  assert.equal(mixedDiff.ORDERS.removed.length, 0);
  assert.equal(mixedDiff.CUSTOMERS.added.length, 0);
  assert.equal(mixedDiff.CUSTOMERS.changed.length, 0);
  assert.equal(mixedDiff.CUSTOMERS.removed.length, 1);
  assert.equal(String(mixedDiff.CUSTOMERS.removed[0][0]), "2");
  assert.equal(
    TABLE_SPECS.flatMap((spec) => mixedDiff[spec.name].changed).length,
    1,
  );
  assert.equal(
    TABLE_SPECS.flatMap((spec) => mixedDiff[spec.name].removed).length,
    1,
  );

  const addOnlyDiff = {
    ORDERS: { added: mixedDiff.ORDERS.added, removed: [], changed: [] },
    CUSTOMERS: { added: mixedDiff.CUSTOMERS.added, removed: [], changed: [] },
  };
  assert.equal(verifyAddOnlyDelta(addOnlyDiff, mixedExpected), true);
  assert.equal(verifyAddOnlyDelta(addOnlyDiff, normalExpected), false);

  let applyCalls = 0;
  const applied = await replayAddOnlyDelta({
    diff: addOnlyDiff,
    expected: mixedExpected,
    apply: async () => {
      applyCalls++;
      return "applied";
    },
  });
  assert.equal(applied, "applied");
  assert.equal(applyCalls, 1);
  await assert.rejects(
    replayAddOnlyDelta({
      diff: mixedDiff,
      expected: mixedExpected,
      apply: async () => {
        applyCalls++;
      },
    }),
    AddOnlyDeltaError,
  );
  assert.equal(applyCalls, 1);
});

test("add-only replay guard rejects mixed update/delete diffs before applying", async () => {
  const canonical = (rows) =>
    [...rows].map((row) => [...row]).sort((a, b) => JSON.stringify(a).localeCompare(JSON.stringify(b)));
  const baseline = Object.fromEntries(
    TABLE_SPECS.map((spec) => [spec.name, spec.baseline.map((row) => [...row])]),
  );
  const resumed = Object.fromEntries(
    TABLE_SPECS.map((spec) => [spec.name, [...spec.baseline, ...spec.delta].map((row) => [...row])]),
  );
  const expected = Object.fromEntries(
    TABLE_SPECS.map((spec) => [spec.name, canonical(spec.delta)]),
  );
  const validDiff = diffTableMap(TABLE_SPECS, baseline, resumed);
  assert.equal(verifyAddOnlyDelta(validDiff, expected), true);
  assert.doesNotThrow(() => assertAddOnlyDelta(validDiff, expected));

  let applyCalls = 0;
  const applied = await replayAddOnlyDelta({
    diff: validDiff,
    expected,
    apply: async () => {
      applyCalls++;
      return "applied";
    },
  });
  assert.equal(applied, "applied");
  assert.equal(applyCalls, 1);

  const mixed = structuredClone(validDiff);
  mixed.ORDERS.changed.push({ key: "1", before: [1, "east", 120], after: [1, "updated", 999] });
  mixed.CUSTOMERS.removed.push([2, "bob"]);
  assert.equal(verifyAddOnlyDelta(mixed, expected), false);
  assert.throws(() => assertAddOnlyDelta(mixed, expected), AddOnlyDeltaError);
  applyCalls = 0;
  await assert.rejects(
    replayAddOnlyDelta({
      diff: mixed,
      expected,
      apply: async () => {
        applyCalls++;
      },
    }),
    AddOnlyDeltaError,
  );
  assert.equal(applyCalls, 0);

  const changedOnly = structuredClone(validDiff);
  changedOnly.ORDERS.changed.push({ key: "1", before: [1, "east", 120], after: [1, "updated", 999] });
  await assert.rejects(
    replayAddOnlyDelta({ diff: changedOnly, expected, apply: async () => { applyCalls++; } }),
    AddOnlyDeltaError,
  );
  const removedOnly = structuredClone(validDiff);
  removedOnly.CUSTOMERS.removed.push([2, "bob"]);
  await assert.rejects(
    replayAddOnlyDelta({ diff: removedOnly, expected, apply: async () => { applyCalls++; } }),
    AddOnlyDeltaError,
  );
  const unexpectedAdded = structuredClone(validDiff);
  unexpectedAdded.ORDERS.added.push([999, "extra", 1]);
  await assert.rejects(
    replayAddOnlyDelta({ diff: unexpectedAdded, expected, apply: async () => { applyCalls++; } }),
    AddOnlyDeltaError,
  );
  const missingTable = structuredClone(validDiff);
  delete missingTable.CUSTOMERS;
  await assert.rejects(
    replayAddOnlyDelta({ diff: missingTable, expected, apply: async () => { applyCalls++; } }),
    AddOnlyDeltaError,
  );
  assert.equal(applyCalls, 0);
});

test("wrangler configuration uses absolute previous-root paths and writes secrets with private permissions", () => {
  const sourceRoot = "/tmp/synthetic-previous-root";
  const config = wranglerConfigFor({
    sourceRoot,
    port: 18999,
    secret: "synthetic-better-auth-secret-value-000000000000",
    engineUrl: "http://127.0.0.1:18001",
  });
  assert.equal(config.main, join(sourceRoot, "apps/edge/src/index.ts"));
  assert.equal(config.assets.directory, join(sourceRoot, "apps/web/dist"));
  assert.equal(config.d1_databases[0].migrations_dir, join(sourceRoot, "apps/edge/migrations"));
  assert.equal(config.vars.ENGINE_URL, "http://127.0.0.1:18001");
  assert.equal(config.vars.PUBLIC_URL, "http://localhost:18999");
  assert.equal(config.vars.ALLOW_DEV_SESSIONS, "1");
  assert.equal(config.vars.FIRST_ADMIN, "dev");
  assert.equal(config.triggers.crons.length, 1);

  withTemp("stage3d-upgrade-config-", (temp) => {
    const path = join(temp, "wrangler.json");
    writeWranglerConfig(path, {
      sourceRoot,
      port: 18999,
      secret: "synthetic-better-auth-secret-value-000000000000",
      engineUrl: "http://127.0.0.1:18001",
    });
    assert.equal(statSync(path).mode & 0o777, 0o600);
    assert.equal(JSON.parse(readFileSync(path, "utf8")).vars.PORT === undefined, true);
  });
});

test("shell wrapper and mjs CLI reject invalid usage without starting services", () => {
  const help = spawnSync("bash", ["scripts/stage3d-upgrade.sh", "--help"], {
    cwd: ROOT,
    encoding: "utf8",
  });
  assert.equal(help.status, 0);
  assert.match(help.stdout, /--previous/);
  assert.match(help.stdout, /--prebuilt/);
  assert.match(help.stdout, /localhost:38181\/catalog/);
  assert.match(help.stdout, /localhost:38333/);
  assert.match(help.stdout, /Native Node/);
  assert.match(help.stdout, /Wrangler dev/);

  const missing = spawnSync("bash", ["scripts/stage3d-upgrade.sh"], {
    cwd: ROOT,
    encoding: "utf8",
  });
  assert.equal(missing.status, 2);
  assert.match(missing.stderr, /--previous/);

  const missingPreviousValue = spawnSync(
    "bash",
    ["scripts/stage3d-upgrade.sh", "--previous", "--prebuilt"],
    {
      cwd: ROOT,
      encoding: "utf8",
    },
  );
  assert.equal(missingPreviousValue.status, 2);
  assert.match(missingPreviousValue.stderr, /--previous requires a directory argument/);

  const unknown = spawnSync("bash", ["scripts/stage3d-upgrade.sh", "--unknown"], {
    cwd: ROOT,
    encoding: "utf8",
  });
  assert.equal(unknown.status, 2);
  assert.match(unknown.stderr, /unknown argument/);

  const badEnv = spawnSync("bash", ["scripts/stage3d-upgrade.sh", "--previous", "/tmp", "--prebuilt"], {
    cwd: ROOT,
    encoding: "utf8",
    env: { ...process.env, SHIROKUMA_3D_PREBUILT: "2" },
  });
  assert.equal(badEnv.status, 2);
  assert.match(badEnv.stderr, /invalid SHIROKUMA_3D_PREBUILT/);

  const nonexistent = spawnSync("bash", ["scripts/stage3d-upgrade.sh", "--previous", "/nonexistent/previous-root", "--prebuilt"], {
    cwd: ROOT,
    encoding: "utf8",
  });
  assert.equal(nonexistent.status, 2);
  assert.match(nonexistent.stderr, /--previous must be a directory/);

  withTemp("stage3d-upgrade-empty-", (temp) => {
    const emptyPrevious = spawnSync("bash", ["scripts/stage3d-upgrade.sh", "--previous", temp, "--prebuilt"], {
      cwd: ROOT,
      encoding: "utf8",
    });
    assert.equal(emptyPrevious.status, 2);
    assert.match(emptyPrevious.stderr, /missing nonempty apps\/edge\/dist\/node-server\.mjs/);
  });

  const noEnginePrevious = makeFakeSourceRoot({ engine: false });
  try {
    const noEngine = spawnSync(
      "bash",
      ["scripts/stage3d-upgrade.sh", "--previous", noEnginePrevious, "--prebuilt"],
      { cwd: ROOT, encoding: "utf8" },
    );
    assert.equal(noEngine.status, 2);
    assert.match(noEngine.stderr, /missing nonempty target\/debug\/shirokuma-server/);
  } finally {
    rmSync(noEnginePrevious, { recursive: true, force: true });
  }

  const mjsHelp = spawnSync(process.execPath, ["scripts/stage3d-upgrade.mjs", "--help"], {
    cwd: ROOT,
    encoding: "utf8",
  });
  assert.equal(mjsHelp.status, 0);
  assert.match(mjsHelp.stdout, /localhost:38181\/catalog/);

  const mjsMissing = spawnSync(process.execPath, ["scripts/stage3d-upgrade.mjs"], {
    cwd: ROOT,
    encoding: "utf8",
  });
  assert.equal(mjsMissing.status, 2);
  assert.match(mjsMissing.stderr, /--previous/);

  const mjsNotFound = spawnSync(process.execPath, ["scripts/stage3d-upgrade.mjs", "--previous", "/nonexistent/upgrade-root"], {
    cwd: ROOT,
    encoding: "utf8",
  });
  assert.equal(mjsNotFound.status, 2);
  assert.match(mjsNotFound.stderr, /does not exist/);

  const mjsMissingPrevValue = spawnSync(
    process.execPath,
    ["scripts/stage3d-upgrade.mjs", "--previous", "--prebuilt"],
    {
      cwd: ROOT,
      encoding: "utf8",
    },
  );
  assert.equal(mjsMissingPrevValue.status, 2);
  assert.match(mjsMissingPrevValue.stderr, /--previous requires a directory argument/);

  const mjsUnknown = spawnSync(process.execPath, ["scripts/stage3d-upgrade.mjs", "--bogus"], {
    cwd: ROOT,
    encoding: "utf8",
  });
  assert.equal(mjsUnknown.status, 2);
  assert.match(mjsUnknown.stderr, /unknown argument/);
});

test("direct symlink execution runs the CLI and rejects invalid arguments with nonzero exit", () => {
  withTemp("stage3d-upgrade-symlink-", (temp) => {
    const link = join(temp, "up-sym.mjs");
    symlinkSync(join(ROOT, "scripts/stage3d-upgrade.mjs"), link);
    const result = spawnSync(process.execPath, [link, "--bad"], {
      cwd: ROOT,
      encoding: "utf8",
    });
    assert.equal(result.status, 2, `stdout=${result.stdout} stderr=${result.stderr}`);
    assert.notEqual(result.status, 0);
    assert.match(result.stderr, /unknown argument/);
    assert.ok(result.stdout.length > 0 || result.stderr.length > 0);

    const help = spawnSync(process.execPath, [link, "--help"], {
      cwd: ROOT,
      encoding: "utf8",
    });
    assert.equal(help.status, 0);
    assert.match(help.stdout, /localhost:38181\/catalog/);
  });
});

test("stdin module import has no exception and does not run the CLI", () => {
  withTemp("stage3d-upgrade-stdin-import-", (temp) => {
    const modulePath = join(ROOT, "scripts/stage3d-upgrade.mjs");
    const link = join(temp, "up-sym.mjs");
    symlinkSync(modulePath, link);
    for (const specifier of [pathToFileURL(modulePath).href, pathToFileURL(link).href]) {
      const result = spawnSync(process.execPath, ["--input-type=module"], {
        cwd: ROOT,
        encoding: "utf8",
        input: `import ${JSON.stringify(specifier)};\n`,
      });
      assert.equal(result.status, 0, `stderr=${result.stderr}`);
      assert.equal(result.stderr, "");
      assert.doesNotMatch(result.stdout, /Usage:/);
    }
  });
});
