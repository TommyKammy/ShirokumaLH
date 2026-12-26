#!/usr/bin/env node
// Unit regressions for the Stage 3B-04 restore verification judgments.
//
// These are synthetic, offline checks. They import the same judgment functions
// used by scripts/stage3b-restore-verify.mjs and prove that changing one field
// (including a table name with the same row count or one audit field) fails.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  FIXED_ALLOWED_READ,
  FIXED_AUDIT_FIELDS,
  FIXED_CREATE_ROLE_ROWS,
  FIXED_DENIED,
  FIXED_TABLE_NAMES,
  OPERATION_RESULT_INVARIANT_FIELDS,
  OPERATION_RESULT_VARIABLE_FIELDS,
  fixedCreateRoleResult,
  judgeAiBudgetDenial,
  judgeAllowedRead,
  judgeAuditRecord,
  judgeDenied,
  judgeOperationConflict,
  judgeOperationResult,
  judgeTableNames,
  judgeTransferMapping,
  normalizeOperationResult,
} from "./stage3b-restore-verify.mjs";

const OPERATION_ID = "019a0000-0000-7000-8000-000000000001";
const OTHER_OPERATION_ID = "019a0000-0000-7000-8000-000000000002";
const QUERY_ID_1 = "11111111-1111-4111-8111-111111111111";
const QUERY_ID_2 = "22222222-2222-4222-8222-222222222222";
const WAREHOUSE = "R3B04_WH_NATIVE_ABC123";
const WAREHOUSE_ID = "0123456789abcdef0123456789abcdef";
const OTHER_WAREHOUSE_ID = "fedcba9876543210fedcba9876543210";

function rawOperation(overrides = {}) {
  const body = {
    route: "control",
    version: 12,
    columns: [{ name: "status", type: "text" }],
    rows: [["Role RESTORED_OP_ROLE successfully created."]],
    operation: OPERATION_ID,
    warehouse: WAREHOUSE,
    warehouse_id: WAREHOUSE_ID,
    ...(overrides.body ?? {}),
  };
  return {
    status: 200,
    body,
    rows: body.rows,
    columns: body.columns.map((column) => column.name),
    queryId: QUERY_ID_1,
    ...overrides,
    ...(overrides.body === undefined ? {} : { body }),
  };
}

function showTables(names, status = 200) {
  return {
    status,
    columns: [
      "created_on",
      "name",
      "database_name",
      "schema_name",
      "kind",
      "comment",
      "owner",
      "retention_time",
    ],
    rows: names.map((name) => [1, name, "R3B04_DB", "S", "TABLE", "", "ACCOUNTADMIN", 1]),
  };
}

function auditResult(row, status = 200) {
  return {
    status,
    columns: ["QUERY_ID", "OPERATION_ID", "ROUTE", "EXECUTION_STATUS"],
    rows: [row],
  };
}

test("operation result keeps invariants and ignores replay variables", () => {
  const expected = fixedCreateRoleResult({
    role: "RESTORED_OP_ROLE",
    operation: OPERATION_ID,
    warehouse: WAREHOUSE,
    warehouseId: WAREHOUSE_ID,
  });
  const original = normalizeOperationResult(rawOperation());
  assert.deepEqual(judgeOperationResult(original, expected), { ok: true, mismatches: [] });
  assert.deepEqual(OPERATION_RESULT_VARIABLE_FIELDS, ["queryId", "version"]);
  assert.deepEqual(OPERATION_RESULT_INVARIANT_FIELDS, [
    "status",
    "route",
    "columns",
    "rows",
    "operation",
    "warehouse",
    "warehouseId",
  ]);

  const replay = normalizeOperationResult(
    rawOperation({
      queryId: QUERY_ID_2,
      body: { version: 99 },
    }),
  );
  assert.notEqual(replay.queryId, original.queryId);
  assert.notEqual(replay.version, original.version);
  assert.deepEqual(judgeOperationResult(replay, expected), { ok: true, mismatches: [] });

  const mutations = {
    status: 500,
    route: "warehouse",
    columns: ["other"],
    rows: [["different result"]],
    operation: OTHER_OPERATION_ID,
    warehouse: "OTHER_WAREHOUSE",
    warehouseId: OTHER_WAREHOUSE_ID,
  };
  for (const [field, value] of Object.entries(mutations)) {
    const mutated = { ...original, [field]: value };
    const judgment = judgeOperationResult(mutated, expected);
    assert.equal(judgment.ok, false, field);
    assert.ok(judgment.mismatches.includes(field), field);
  }

  const badQuery = judgeOperationResult({ ...replay, queryId: "not-a-uuid" }, expected);
  assert.equal(badQuery.ok, false);
  assert.ok(badQuery.mismatches.includes("queryId"));
  const badVersion = judgeOperationResult({ ...replay, version: "99" }, expected);
  assert.equal(badVersion.ok, false);
  assert.ok(badVersion.mismatches.includes("version"));
});

test("CREATE ROLE success rows are fixed independently for each role", () => {
  assert.deepEqual(FIXED_CREATE_ROLE_ROWS, {
    RESTORED_OP_ROLE: [["Role RESTORED_OP_ROLE successfully created."]],
    RE_TRANSFER_ROLE: [["Role RE_TRANSFER_ROLE successfully created."]],
  });
  const restoredExpected = fixedCreateRoleResult({
    role: "RESTORED_OP_ROLE",
    operation: OPERATION_ID,
    warehouse: WAREHOUSE,
    warehouseId: WAREHOUSE_ID,
  });
  const transferExpected = fixedCreateRoleResult({
    role: "RE_TRANSFER_ROLE",
    operation: OTHER_OPERATION_ID,
    warehouse: WAREHOUSE,
    warehouseId: WAREHOUSE_ID,
  });
  const restoredActual = normalizeOperationResult(rawOperation());
  const transferActual = normalizeOperationResult(
    rawOperation({
      body: {
        operation: OTHER_OPERATION_ID,
        rows: [["Role RE_TRANSFER_ROLE successfully created."]],
      },
    }),
  );
  assert.deepEqual(judgeOperationResult(restoredActual, restoredExpected), {
    ok: true,
    mismatches: [],
  });
  assert.deepEqual(judgeOperationResult(transferActual, transferExpected), {
    ok: true,
    mismatches: [],
  });

  const wrongRestored = fixedCreateRoleResult({
    role: "RE_TRANSFER_ROLE",
    operation: OPERATION_ID,
    warehouse: WAREHOUSE,
    warehouseId: WAREHOUSE_ID,
  });
  const wrongRestoredJudgment = judgeOperationResult(restoredActual, wrongRestored);
  assert.equal(wrongRestoredJudgment.ok, false);
  assert.deepEqual(wrongRestoredJudgment.mismatches, ["rows"]);

  const wrongTransfer = fixedCreateRoleResult({
    role: "RESTORED_OP_ROLE",
    operation: OTHER_OPERATION_ID,
    warehouse: WAREHOUSE,
    warehouseId: WAREHOUSE_ID,
  });
  const wrongTransferJudgment = judgeOperationResult(transferActual, wrongTransfer);
  assert.equal(wrongTransferJudgment.ok, false);
  assert.deepEqual(wrongTransferJudgment.mismatches, ["rows"]);

  const genericWrong = {
    ...restoredExpected,
    rows: [["Statement executed successfully."]],
  };
  const genericJudgment = judgeOperationResult(restoredActual, genericWrong);
  assert.equal(genericJudgment.ok, false);
  assert.deepEqual(genericJudgment.mismatches, ["rows"]);
});

test("operation conflicts require the fixed status and code", () => {
  assert.deepEqual(
    judgeOperationConflict({ status: 409, body: { code: "OPERATION_ID_CONFLICT" } }),
    { ok: true, mismatches: [] },
  );
  const wrongCode = judgeOperationConflict({ status: 409, body: { code: "OTHER" } });
  assert.equal(wrongCode.ok, false);
  assert.deepEqual(wrongCode.mismatches, ["code"]);
  const wrongStatus = judgeOperationConflict({ status: 500, body: { code: "OPERATION_ID_CONFLICT" } });
  assert.equal(wrongStatus.ok, false);
  assert.deepEqual(wrongStatus.mismatches, ["status"]);
});

test("table name judgment detects a renamed table with the same count", () => {
  assert.deepEqual(judgeTableNames(showTables([...FIXED_TABLE_NAMES].reverse())), {
    ok: true,
    mismatches: [],
  });
  const renamed = FIXED_TABLE_NAMES.map((name, index) => (index === 0 ? "RENAMED_T" : name));
  const renamedJudgment = judgeTableNames(showTables(renamed));
  assert.equal(renamedJudgment.ok, false);
  assert.deepEqual(renamedJudgment.mismatches, ["names"]);

  const duplicated = [FIXED_TABLE_NAMES[0], ...FIXED_TABLE_NAMES.slice(0, -1)];
  assert.equal(judgeTableNames(showTables(duplicated)).ok, false);
  assert.equal(judgeTableNames(showTables(FIXED_TABLE_NAMES.slice(1))).ok, false);
  assert.ok(judgeTableNames(showTables(FIXED_TABLE_NAMES, 500)).mismatches.includes("status"));
  assert.ok(
    judgeTableNames({ status: 200, columns: ["other"], rows: [] }).mismatches.includes("columns"),
  );
});

test("audit judgment checks all four fixed fields without logging values", () => {
  const expected = {
    QUERY_ID: QUERY_ID_1,
    OPERATION_ID: OPERATION_ID,
    ROUTE: "SQL",
    EXECUTION_STATUS: "SUCCESS",
  };
  const row = [QUERY_ID_1, OPERATION_ID, "SQL", "SUCCESS"];
  assert.deepEqual(judgeAuditRecord(auditResult(row), expected), { ok: true, mismatches: [] });
  assert.deepEqual(FIXED_AUDIT_FIELDS, [
    "QUERY_ID",
    "OPERATION_ID",
    "ROUTE",
    "EXECUTION_STATUS",
  ]);

  const mutations = ["other-query", OTHER_OPERATION_ID, "CLI", "FAIL"];
  for (let index = 0; index < FIXED_AUDIT_FIELDS.length; index++) {
    const changed = [...row];
    changed[index] = mutations[index];
    const judgment = judgeAuditRecord(auditResult(changed), expected);
    assert.equal(judgment.ok, false, FIXED_AUDIT_FIELDS[index]);
    assert.deepEqual(judgment.mismatches, [FIXED_AUDIT_FIELDS[index]]);
  }

  assert.ok(
    judgeAuditRecord({ ...auditResult(row), rows: [] }, expected).mismatches.includes("rows"),
  );
  assert.ok(
    judgeAuditRecord({ ...auditResult(row), rows: [row, row] }, expected).mismatches.includes("rows"),
  );
  assert.ok(judgeAuditRecord(auditResult(row, 500), expected).mismatches.includes("status"));
  assert.ok(
    judgeAuditRecord({ status: 200, columns: ["QUERY_ID"], rows: [[QUERY_ID_1]] }, expected).mismatches.includes(
      "columns",
    ),
  );

  const sensitive = "person@example.com";
  const leaked = judgeAuditRecord(auditResult([sensitive, OPERATION_ID, "SQL", "SUCCESS"]), {
    ...expected,
    QUERY_ID: QUERY_ID_1,
  });
  assert.equal(leaked.ok, false);
  assert.equal(JSON.stringify(leaked).includes(sensitive), false);
});

test("denial and allowed read use fixed expectations", () => {
  assert.deepEqual(
    judgeDenied({ status: 403, body: { code: "INSUFFICIENT_PRIVILEGES" } }),
    { ok: true, mismatches: [] },
  );
  const wrongCode = judgeDenied({ status: 403, body: { code: "person@example.com" } });
  assert.equal(wrongCode.ok, false);
  assert.deepEqual(wrongCode.mismatches, ["code"]);
  assert.equal(JSON.stringify(wrongCode).includes("person@example.com"), false);
  assert.ok(judgeDenied({ status: 401, body: { code: "INSUFFICIENT_PRIVILEGES" } }).mismatches.includes("status"));
  assert.equal(FIXED_DENIED.status, 403);
  assert.equal(FIXED_DENIED.code, "INSUFFICIENT_PRIVILEGES");

  assert.deepEqual(judgeAllowedRead({ status: 200, rows: [[1]] }), { ok: true, mismatches: [] });
  assert.equal(FIXED_ALLOWED_READ.rows[0][0], 1);
  for (const rows of [[[2]], [["1"]], [], [[1], [1]]]) {
    const judgment = judgeAllowedRead({ status: 200, rows });
    assert.equal(judgment.ok, false);
    assert.ok(judgment.mismatches.includes("rows"));
  }
  assert.ok(judgeAllowedRead({ status: 403, rows: [[1]] }).mismatches.includes("status"));
  const sensitiveRows = judgeAllowedRead({ status: 200, rows: [["person@example.com"]] });
  assert.equal(sensitiveRows.ok, false);
  assert.equal(JSON.stringify(sensitiveRows).includes("person@example.com"), false);
});

test("AI budget denial requires its own rejection and no outbound send", () => {
  const denied = { status: 429, body: { code: "RESOURCE_LIMIT_EXCEEDED", message: "Person Name" } };
  assert.deepEqual(judgeAiBudgetDenial(denied, 4, 4), { ok: true, mismatches: [] });
  const wrongCode = judgeAiBudgetDenial(
    { status: 429, body: { code: "AI_UNAVAILABLE", message: "Person Name" } },
    4,
    4,
  );
  assert.equal(wrongCode.ok, false);
  assert.deepEqual(wrongCode.mismatches, ["code"]);
  assert.equal(JSON.stringify(wrongCode).includes("Person Name"), false);
  const wrongStatus = judgeAiBudgetDenial(
    { status: 400, body: { code: "RESOURCE_LIMIT_EXCEEDED" } },
    4,
    4,
  );
  assert.equal(wrongStatus.ok, false);
  assert.deepEqual(wrongStatus.mismatches, ["status"]);
  const sent = judgeAiBudgetDenial(denied, 4, 5);
  assert.equal(sent.ok, false);
  assert.deepEqual(sent.mismatches, ["sends"]);
  const invalidBefore = judgeAiBudgetDenial(denied, 0, 0);
  assert.deepEqual(invalidBefore, { ok: true, mismatches: [] });
  assert.equal(judgeAiBudgetDenial(denied, -1, 0).ok, false);
  assert.equal(judgeAiBudgetDenial({ status: 200, body: {} }, 4, 4).ok, false);
});

test("transfer mapping judgment compares changed identifiers through the mapping", () => {
  const mapping = {
    bucket: "lh3b-native-destination-abcd",
    tables: {
      "R3B04_DB/TABLES/SRC2": "s3://lh3b-native-destination-abcd/1/tables/src2/metadata.json",
    },
    uuids: {
      "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa": "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
    },
  };
  const exported = { manifest: { physical: structuredClone(mapping) }, parts: [] };
  assert.deepEqual(judgeTransferMapping(exported, mapping), { ok: true, mismatches: [] });

  for (const field of ["bucket", "tables", "uuids"]) {
    const changed = structuredClone(mapping);
    if (field === "bucket") changed.bucket = "other-bucket";
    if (field === "tables") changed.tables["R3B04_DB/TABLES/SRC2"] = "s3://other/path.json";
    if (field === "uuids") changed.uuids["aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"] =
      "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
    const judgment = judgeTransferMapping({ manifest: { physical: changed } }, mapping);
    assert.equal(judgment.ok, false, field);
    assert.deepEqual(judgment.mismatches, [field]);
  }
  const missing = judgeTransferMapping({ manifest: { physical: null } }, mapping);
  assert.equal(missing.ok, false);
  assert.deepEqual(missing.mismatches, ["physical"]);
  const sensitive = judgeTransferMapping(
    { manifest: { physical: { ...mapping, tables: { "R3B04_DB/TABLES/SRC2": "person@example.com" } } } },
    mapping,
  );
  assert.equal(JSON.stringify(sensitive).includes("person@example.com"), false);
});
