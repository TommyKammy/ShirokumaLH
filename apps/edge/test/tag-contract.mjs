// タグとタグベースのマスキング、ACCESS_HISTORY の実SQL結合試験（仕様書 §9.10.1、§8.6）。
// 単独: node apps/edge/test/tag-contract.mjs <port> <target> [work]
// scripts/contracts.sh は両エッジ（Workers / native）で同じ試験を流す。
import assert from "node:assert/strict";
import { tableFromIPC } from "apache-arrow";

const [port, target] = process.argv.slice(2);
const origin = "http://localhost:" + port;
const RUN = Date.now().toString(36).toUpperCase();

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
      try { err = JSON.parse(text); } catch { /* opaque */ }
      if (
        r.status === 409 &&
        err.code === "CATALOG_VERSION_CHANGED" &&
        typeof err.message === "string" &&
        err.message.includes("GC publication fence active") &&
        attempt < 60
      ) {
        await new Promise((resolve) => setTimeout(resolve, 100));
        continue;
      }
      return { status: r.status, error: err };
    }
    return { status: r.status, response: r };
  }
}

async function tx(sql, token) {
  const r = await post("/v1/sql", { sql }, token);
  if (r.error !== undefined) return { status: r.status, error: r.error };
  const queryId = r.response.headers.get("x-shirokuma-query-id");
  const headers = Object.fromEntries(r.response.headers.entries());
  if (r.response.headers.get("content-type")?.includes("application/json")) {
    const j = await r.response.json();
    return { status: r.status, queryId, headers, columns: j.columns.map((c) => c.name), rows: j.rows };
  }
  const t = tableFromIPC(new Uint8Array(await r.response.arrayBuffer()));
  const rows = Array.from({ length: t.numRows }, (_, i) =>
    t.schema.fields.map((_, j) => {
      const v = t.getChildAt(j).get(i);
      return typeof v === "bigint" ? Number(v) : v;
    }),
  );
  return { status: r.status, queryId, headers, columns: t.schema.fields.map((f) => f.name), rows };
}

async function login(user) {
  const r = await post("/v1/sessions", { user });
  if (r.error) throw Error(`${r.error.code} ${r.error.message}`);
  const token = (await r.response.json()).token;
  const call = async (sql) => {
    const res = await tx(sql, token);
    if (res.error !== undefined) throw Error(`${res.error.code ?? res.status} ${res.error.message ?? ""}: ${sql}`);
    return res.rows;
  };
  call.tx = (sql) => tx(sql, token);
  call.token = token;
  return call;
}

const cell = (res, name, row = 0) => {
  const i = res.columns.findIndex((c) => c.toUpperCase() === name.toUpperCase());
  assert.ok(i >= 0, `missing column ${name} in ${res.columns}`);
  return res.rows[row]?.[i];
};
const asJson = (text) => {
  assert.equal(typeof text, "string", `expected JSON text, got ${JSON.stringify(text)}`);
  return JSON.parse(text);
};
const objectOf = (list, name) => list.find((o) => o.objectName === name);
const columnNames = (object) => (object ? object.columns.map((c) => c.columnName) : []);

const admin = await login("ADMIN");
await admin("USE ROLE ACCOUNTADMIN");
await admin("USE SECONDARY ROLES NONE");
const wh = `TAG_WH_${RUN}`;
const db = `TAG_DB_${RUN}`;
const role = `TAG_ROLE_${RUN}`;
const user = `TAG_USER_${RUN}`;
await admin(`CREATE WAREHOUSE ${wh} AUTO_SUSPEND = 0`);
await admin(`USE WAREHOUSE ${wh}`);
await admin(`CREATE DATABASE ${db}`);
await admin(`CREATE SCHEMA ${db}.S`);
await admin(`USE SCHEMA ${db}.S`);
await admin("CREATE TABLE CUSTOMERS (ID BIGINT, EMAIL VARCHAR, NOTE VARCHAR)");
await admin("INSERT INTO CUSTOMERS VALUES (1, 'secret1@x.test', 'note1'), (2, 'secret2@x.test', 'note2')");
await admin("CREATE TABLE VT (ID BIGINT, A VARCHAR, B VARCHAR, C VARCHAR)");
await admin("INSERT INTO VT VALUES (1, 'a1', 'b1', 'c1'), (2, 'a2', 'b2', 'c2')");
assert.equal((await admin.tx("CREATE VIEW V_VIEW AS SELECT A AS X, B AS Y, C AS Z FROM VT")).status, 200);
await admin("CREATE TABLE WRITE_OUT (ID BIGINT, A VARCHAR, B VARCHAR, C VARCHAR)");
await admin("CREATE MASKING POLICY HIDE_TAG AS (v VARCHAR) RETURNS VARCHAR -> CASE WHEN CURRENT_ROLE()='ACCOUNTADMIN' THEN v ELSE '***' END");
await admin("CREATE MASKING POLICY HIDE_DIRECT AS (v VARCHAR) RETURNS VARCHAR -> CASE WHEN CURRENT_ROLE()='ACCOUNTADMIN' THEN v ELSE 'DIRECT' END");
await admin("CREATE TAG SENSITIVITY");
await admin("ALTER TABLE CUSTOMERS SET TAG SENSITIVITY = 'internal'");
await admin("ALTER TABLE CUSTOMERS MODIFY COLUMN EMAIL SET TAG SENSITIVITY = 'pii'");
await admin("ALTER TAG SENSITIVITY SET MASKING POLICY HIDE_TAG");

// 管理者以外のマスク実値と、直接付与の優先・解除。
await admin(`CREATE ROLE ${role}`);
await admin(`CREATE USER ${user} EXTERNAL_ID=(ISSUER='https://tag.test' SUBJECT='${RUN}') DEFAULT_ROLE=${role} DEFAULT_SECONDARY_ROLES=()`);
await admin(`GRANT ROLE ${role} TO USER ${user}`);
await admin(`GRANT USAGE ON WAREHOUSE ${wh} TO ROLE ${role}`);
await admin(`GRANT USAGE ON DATABASE ${db} TO ROLE ${role}`);
await admin(`GRANT USAGE ON SCHEMA ${db}.S TO ROLE ${role}`);
await admin(`GRANT SELECT ON TABLE CUSTOMERS TO ROLE ${role}`);
// reader にはビューだけを見せる（ビューが参照する元表 VT の SELECT は与えない）。
await admin(`GRANT SELECT ON VIEW V_VIEW TO ROLE ${role}`);
const reader = await login(user);
await reader(`USE WAREHOUSE ${wh}`);
await reader(`USE SCHEMA ${db}.S`);
assert.deepEqual(await reader("SELECT ID, EMAIL, NOTE FROM CUSTOMERS ORDER BY ID"), [
  [1, "***", "***"],
  [2, "***", "***"],
]);
assert.deepEqual(await admin("SELECT ID, EMAIL, NOTE FROM CUSTOMERS ORDER BY ID"), [
  [1, "secret1@x.test", "note1"],
  [2, "secret2@x.test", "note2"],
]);
await admin("ALTER TABLE CUSTOMERS MODIFY COLUMN EMAIL SET MASKING POLICY HIDE_DIRECT");
assert.deepEqual(await reader("SELECT ID, EMAIL, NOTE FROM CUSTOMERS ORDER BY ID"), [
  [1, "DIRECT", "***"],
  [2, "DIRECT", "***"],
]);
await admin("ALTER TABLE CUSTOMERS MODIFY COLUMN EMAIL UNSET MASKING POLICY");
assert.deepEqual(await reader("SELECT ID, EMAIL, NOTE FROM CUSTOMERS WHERE ID = 1"), [[1, "***", "***"]]);

// 参照ビュー: タグ値、従来の表関数、ACCOUNT_USAGE の区別。
const tagTable = await admin.tx(`SELECT * FROM TABLE(INFORMATION_SCHEMA.TAG_REFERENCES('${db}.S.CUSTOMERS', 'TABLE'))`);
assert.equal(cell(tagTable, "TAG_VALUE"), "internal");
assert.equal(cell(tagTable, "OBJECT_DOMAIN"), "TABLE");
const tagColumn = await admin.tx(`SELECT * FROM TABLE(INFORMATION_SCHEMA.TAG_REFERENCES('${db}.S.CUSTOMERS.EMAIL', 'COLUMN'))`);
assert.equal(cell(tagColumn, "TAG_VALUE"), "pii");
const accountTags = await admin.tx("SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.TAG_REFERENCES");
assert.ok(accountTags.rows.some((r) => r.some((v) => v === "pii")));
const accountPolicies = await admin.tx("SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.POLICY_REFERENCES");
assert.ok(
  accountPolicies.rows.some((r) => r.includes("TAG_MASKING_POLICY") && r.includes(`${db}.S.SENSITIVITY`)),
  "tag-derived masking policy is distinguishable",
);

// ビューの一部列 + 別名 + 条件列。未参照列は記録せず、直接対象と元表を区別する。
const viewQuery = await reader.tx("SELECT v.X AS ALIAS FROM V_VIEW v WHERE v.Y = 'b1'");
assert.deepEqual(viewQuery.rows, [["a1"]]);
assert.ok(typeof viewQuery.queryId === "string" && viewQuery.queryId.length > 0);
assert.equal(JSON.stringify(viewQuery.headers).includes("VT"), false);
assert.equal(JSON.stringify(viewQuery.headers).includes("BASE_OBJECTS_ACCESSED"), false);
assert.equal(viewQuery.headers["x-shirokuma-internal-profile"], undefined);

// 書き込み列: INSERT ... SELECT の読み取り元と書き込み先、UPDATE/DELETE の変更列。
const writeInsert = await admin.tx("INSERT INTO WRITE_OUT (ID, A) SELECT ID, A FROM VT WHERE ID = 1");
assert.equal(cell(writeInsert, "number of rows inserted"), 1);
const writeUpdate = await admin.tx("INSERT INTO WRITE_OUT (ID, A, B) VALUES (2, 'a2', 'b2')");
assert.equal(cell(writeUpdate, "number of rows inserted"), 1);
const writeModify = await admin.tx("UPDATE WRITE_OUT SET B = 'changed' WHERE ID = 2");
assert.equal(cell(writeModify, "number of rows updated"), 1);
const writeDelete = await admin.tx("DELETE FROM WRITE_OUT WHERE ID = 2");
assert.equal(cell(writeDelete, "number of rows deleted"), 1);
for (const res of [writeInsert, writeUpdate, writeModify, writeDelete]) {
  assert.ok(typeof res.queryId === "string" && res.queryId.length > 0);
}
// ビュー経由の読み取りと、COUNT(*) の列なし。
const countQuery = await admin.tx("SELECT COUNT(*) FROM VT");

// 非 ASCII のオブジェクト名・列名が ACCESS_HISTORY で化けない。
await admin('CREATE TABLE "顧客" ("ID" BIGINT, "名" VARCHAR)');
await admin("INSERT INTO \"顧客\" VALUES (1, '秘密')");
const unicodeQuery = await admin.tx('SELECT "名" FROM "顧客"');
assert.deepEqual(unicodeQuery.rows, [["秘密"]]);
assert.equal(unicodeQuery.headers["x-shirokuma-internal-profile"], undefined);
assert.equal(JSON.stringify(unicodeQuery.headers).includes("objectDomain"), false);

// 列が多い表でも、内部プロファイルのサイズで通常のクエリが失敗せず、全列が記録される。
const wideColumns = 420;
const wideDefs = Array.from({ length: wideColumns }, (_, i) => `C${String(i).padStart(3, "0")} VARCHAR`);
await admin(`CREATE TABLE WIDE (${wideDefs.join(", ")})`);
await admin("INSERT INTO WIDE (C000) VALUES ('x')");
const wideQuery = await admin.tx("SELECT * FROM WIDE");
assert.equal(wideQuery.rows.length, 1);
assert.equal(wideQuery.rows[0].length, wideColumns);

// CTAS は読み取り元の列と、新規テーブルの出力列を記録する。
await admin("CREATE TABLE CTAS_SRC (ID BIGINT, PHONE VARCHAR, EXTRA VARCHAR)");
await admin("INSERT INTO CTAS_SRC VALUES (1, '555-0100', 'ignored'), (2, '555-0101', 'ignored')");
const ctas = await admin.tx("CREATE TABLE CTAS_OUT AS SELECT PHONE AS P FROM CTAS_SRC WHERE ID = 1");
assert.equal(ctas.status, 200);
assert.ok(typeof ctas.queryId === "string" && ctas.queryId.length > 0);
assert.deepEqual(await admin("SELECT P FROM CTAS_OUT"), [["555-0100"]]);

// 内部名と同じ名前でも、利用者が作った管理テーブル・ビューは常に記録する。
const underDb = `__${db}`;
await admin(`CREATE DATABASE "${underDb}"`);
await admin(`CREATE SCHEMA "${underDb}".S`);
await admin(`CREATE TABLE "${underDb}".S.UNDER_T (ID BIGINT, V VARCHAR)`);
await admin(`INSERT INTO "${underDb}".S.UNDER_T VALUES (1, 'x')`);
await admin(`CREATE VIEW "${underDb}".S.HISTORY_INTERNAL AS SELECT ID, V FROM "${underDb}".S.UNDER_T`);
await admin(`CREATE VIEW "${underDb}".S.INFORMATION_SCHEMA AS SELECT ID, V FROM "${underDb}".S.UNDER_T`);
await admin(`USE SCHEMA ${db}.S`);
await admin("CREATE TABLE HISTORY_INTERNAL (ID BIGINT, V VARCHAR)");
await admin("INSERT INTO HISTORY_INTERNAL VALUES (1, 'x')");
await admin("CREATE TABLE INFORMATION_SCHEMA (ID BIGINT, V VARCHAR)");
await admin("INSERT INTO INFORMATION_SCHEMA VALUES (1, 'x')");
const underTableQuery = await admin.tx(`SELECT V FROM "${underDb}".S.UNDER_T WHERE ID = 1`);
assert.deepEqual(underTableQuery.rows, [["x"]]);
const underHistoryViewQuery = await admin.tx(`SELECT ID, V FROM "${underDb}".S.HISTORY_INTERNAL`);
assert.deepEqual(underHistoryViewQuery.rows, [[1, "x"]]);
const underInfoViewQuery = await admin.tx(`SELECT ID, V FROM "${underDb}".S.INFORMATION_SCHEMA`);
assert.deepEqual(underInfoViewQuery.rows, [[1, "x"]]);
const historyInternalQuery = await admin.tx(`SELECT V FROM ${db}.S.HISTORY_INTERNAL WHERE ID = 1`);
assert.deepEqual(historyInternalQuery.rows, [["x"]]);
const informationSchemaQuery = await admin.tx(`SELECT V FROM ${db}.S.INFORMATION_SCHEMA WHERE ID = 1`);
assert.deepEqual(informationSchemaQuery.rows, [["x"]]);

// Stream は直接参照を STREAM（メタデータ列を含む）、元表を TABLE（利用者列だけ）で記録する。
await admin("CREATE TABLE STREAM_SRC (ID BIGINT, V VARCHAR, N BIGINT)");
await admin("CREATE STREAM STREAM_S ON TABLE STREAM_SRC");
await admin("INSERT INTO STREAM_SRC VALUES (1, 'a', 10), (2, 'b', 20)");
const streamMetaQuery = await admin.tx(
  "SELECT ID, V, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM STREAM_S WHERE N = 10 ORDER BY ID",
);
assert.equal(streamMetaQuery.rows.length, 1);
assert.equal(streamMetaQuery.rows[0][0], 1);
const streamCountQuery = await admin.tx("SELECT COUNT(*) FROM STREAM_S");
assert.deepEqual(streamCountQuery.rows, [[2]]);
const streamMetadataOnlyQuery = await admin.tx("SELECT METADATA$ACTION FROM STREAM_S");
assert.equal(streamMetadataOnlyQuery.rows.length, 2);
await admin("CREATE TABLE STREAM_OUT (ID BIGINT, V VARCHAR, ACT VARCHAR, UPD BOOLEAN, RID VARCHAR)");
const streamInsertQuery = await admin.tx(
  "INSERT INTO STREAM_OUT (ID, V, ACT, UPD, RID) SELECT ID, V, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM STREAM_S",
);
assert.equal(cell(streamInsertQuery, "number of rows inserted"), 2);

// 履歴の可視性: 管理者限定。一般利用者には応答・ヘッダー・履歴に権限外の元表名を出さない。
const denied = await reader.tx("SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.ACCESS_HISTORY");
assert.equal(denied.error?.code, "OBJECT_NOT_FOUND");
const deniedTags = await reader.tx("SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.TAG_REFERENCES");
assert.equal(deniedTags.error?.code, "OBJECT_NOT_FOUND");
const viewTx = await reader.tx("SELECT ALIAS FROM (SELECT X AS ALIAS FROM V_VIEW WHERE Y = 'b2') q");
assert.deepEqual(viewTx.rows, [["a2"]]);
assert.equal(JSON.stringify(viewTx.headers).includes("VT"), false);
assert.equal(viewTx.headers["x-shirokuma-internal-profile"], undefined);

// 管理者は ACCESS_HISTORY を読める。監査はその文の門で先に書き出される。
const history = await admin.tx(
  "SELECT QUERY_ID, DIRECT_OBJECTS_ACCESSED, BASE_OBJECTS_ACCESSED, OBJECTS_MODIFIED, USER_NAME, QUERY_START_TIME FROM SHIROKUMA.ACCOUNT_USAGE.ACCESS_HISTORY",
);
const findHistory = (queryId) => {
  const i = history.columns.indexOf("QUERY_ID");
  const row = history.rows.find((r) => r[i] === queryId);
  assert.ok(row, `ACCESS_HISTORY missing ${queryId}`);
  const at = (name) => row[history.columns.indexOf(name)];
  return {
    direct: asJson(at("DIRECT_OBJECTS_ACCESSED")),
    base: asJson(at("BASE_OBJECTS_ACCESSED")),
    modified: asJson(at("OBJECTS_MODIFIED")),
    user: at("USER_NAME"),
    started: at("QUERY_START_TIME"),
  };
};
const viewHistory = findHistory(viewQuery.queryId);
assert.equal(viewHistory.user, user);
assert.ok(viewHistory.started !== null && viewHistory.started !== undefined);
const directView = objectOf(viewHistory.direct, `${db}.S.V_VIEW`);
assert.deepEqual(columnNames(directView).sort(), ["X", "Y"]);
assert.equal(directView.objectDomain, "VIEW");
assert.equal(objectOf(viewHistory.direct, `${db}.S.VT`), undefined, "view's base table must not be direct");
const baseTable = objectOf(viewHistory.base, `${db}.S.VT`);
assert.deepEqual(columnNames(baseTable).sort(), ["A", "B"]);
assert.equal(baseTable.objectDomain, "TABLE");
assert.deepEqual(viewHistory.modified, []);

const insertHistory = findHistory(writeInsert.queryId);
const readCustomer = objectOf(insertHistory.base, `${db}.S.VT`);
assert.deepEqual(columnNames(readCustomer).sort(), ["A", "ID"]);
const modifiedOut = objectOf(insertHistory.modified, `${db}.S.WRITE_OUT`);
assert.deepEqual(columnNames(modifiedOut).sort(), ["A", "ID"]);

const valuesHistory = findHistory(writeUpdate.queryId);
assert.deepEqual(valuesHistory.direct, []);
assert.deepEqual(valuesHistory.base, []);
const valuesOut = objectOf(valuesHistory.modified, `${db}.S.WRITE_OUT`);
assert.deepEqual(columnNames(valuesOut).sort(), ["A", "B", "ID"]);

const updateHistory = findHistory(writeModify.queryId);
assert.deepEqual(columnNames(objectOf(updateHistory.base, `${db}.S.WRITE_OUT`)), ["ID"]);
assert.deepEqual(columnNames(objectOf(updateHistory.modified, `${db}.S.WRITE_OUT`)), ["B"]);

const deleteHistory = findHistory(writeDelete.queryId);
assert.deepEqual(columnNames(objectOf(deleteHistory.base, `${db}.S.WRITE_OUT`)), ["ID"]);
assert.deepEqual(columnNames(objectOf(deleteHistory.modified, `${db}.S.WRITE_OUT`)), []);

const countHistory = findHistory(countQuery.queryId);
assert.deepEqual(columnNames(objectOf(countHistory.base, `${db}.S.VT`)), []);

const unicodeHistory = findHistory(unicodeQuery.queryId);
assert.deepEqual(columnNames(objectOf(unicodeHistory.base, `${db}.S.顧客`)), ["名"]);

const wideHistory = findHistory(wideQuery.queryId);
assert.equal(columnNames(objectOf(wideHistory.base, `${db}.S.WIDE`)).length, wideColumns);

const ctasHistory = findHistory(ctas.queryId);
assert.deepEqual(columnNames(objectOf(ctasHistory.base, `${db}.S.CTAS_SRC`)).sort(), ["ID", "PHONE"]);
assert.deepEqual(columnNames(objectOf(ctasHistory.modified, `${db}.S.CTAS_OUT`)), ["P"]);
assert.equal(objectOf(ctasHistory.base, `${db}.S.CTAS_OUT`), undefined);

const underTableHistory = findHistory(underTableQuery.queryId);
assert.deepEqual(columnNames(objectOf(underTableHistory.direct, `${underDb}.S.UNDER_T`)).sort(), ["ID", "V"]);
assert.deepEqual(columnNames(objectOf(underTableHistory.base, `${underDb}.S.UNDER_T`)).sort(), ["ID", "V"]);
const underHistoryViewHistory = findHistory(underHistoryViewQuery.queryId);
const underHistoryDirect = objectOf(underHistoryViewHistory.direct, `${underDb}.S.HISTORY_INTERNAL`);
assert.equal(underHistoryDirect?.objectDomain, "VIEW");
assert.deepEqual(columnNames(underHistoryDirect).sort(), ["ID", "V"]);
assert.deepEqual(columnNames(objectOf(underHistoryViewHistory.base, `${underDb}.S.UNDER_T`)).sort(), ["ID", "V"]);
const underInfoViewHistory = findHistory(underInfoViewQuery.queryId);
const underInfoDirect = objectOf(underInfoViewHistory.direct, `${underDb}.S.INFORMATION_SCHEMA`);
assert.equal(underInfoDirect?.objectDomain, "VIEW");
assert.deepEqual(columnNames(underInfoDirect).sort(), ["ID", "V"]);
assert.deepEqual(columnNames(objectOf(underInfoViewHistory.base, `${underDb}.S.UNDER_T`)).sort(), ["ID", "V"]);
const historyInternalHistory = findHistory(historyInternalQuery.queryId);
assert.deepEqual(columnNames(objectOf(historyInternalHistory.direct, `${db}.S.HISTORY_INTERNAL`)).sort(), ["ID", "V"]);
assert.deepEqual(columnNames(objectOf(historyInternalHistory.base, `${db}.S.HISTORY_INTERNAL`)).sort(), ["ID", "V"]);
const informationSchemaHistory = findHistory(informationSchemaQuery.queryId);
assert.deepEqual(columnNames(objectOf(informationSchemaHistory.direct, `${db}.S.INFORMATION_SCHEMA`)).sort(), ["ID", "V"]);
assert.deepEqual(columnNames(objectOf(informationSchemaHistory.base, `${db}.S.INFORMATION_SCHEMA`)).sort(), ["ID", "V"]);

const streamMetaHistory = findHistory(streamMetaQuery.queryId);
const streamDirect = objectOf(streamMetaHistory.direct, `${db}.S.STREAM_S`);
assert.equal(streamDirect?.objectDomain, "STREAM");
assert.deepEqual(columnNames(streamDirect).sort(), [
  "ID",
  "METADATA$ACTION",
  "METADATA$ISUPDATE",
  "METADATA$ROW_ID",
  "N",
  "V",
]);
const streamBase = objectOf(streamMetaHistory.base, `${db}.S.STREAM_SRC`);
assert.equal(streamBase?.objectDomain, "TABLE");
assert.deepEqual(columnNames(streamBase).sort(), ["ID", "N", "V"]);
assert.equal(columnNames(streamBase).some((name) => name.startsWith("METADATA$")), false);
const streamCountHistory = findHistory(streamCountQuery.queryId);
const streamCountDirect = objectOf(streamCountHistory.direct, `${db}.S.STREAM_S`);
assert.equal(streamCountDirect?.objectDomain, "STREAM");
assert.deepEqual(columnNames(streamCountDirect), []);
const streamCountBase = objectOf(streamCountHistory.base, `${db}.S.STREAM_SRC`);
assert.equal(streamCountBase?.objectDomain, "TABLE");
assert.deepEqual(columnNames(streamCountBase), []);
const streamMetadataHistory = findHistory(streamMetadataOnlyQuery.queryId);
const streamMetadataDirect = objectOf(streamMetadataHistory.direct, `${db}.S.STREAM_S`);
assert.deepEqual(columnNames(streamMetadataDirect), ["METADATA$ACTION"]);
const streamMetadataBase = objectOf(streamMetadataHistory.base, `${db}.S.STREAM_SRC`);
assert.equal(streamMetadataBase?.objectDomain, "TABLE");
assert.deepEqual(columnNames(streamMetadataBase), []);
const streamInsertHistory = findHistory(streamInsertQuery.queryId);
const streamInsertDirect = objectOf(streamInsertHistory.direct, `${db}.S.STREAM_S`);
assert.equal(streamInsertDirect?.objectDomain, "STREAM");
assert.deepEqual(columnNames(streamInsertDirect).sort(), [
  "ID",
  "METADATA$ACTION",
  "METADATA$ISUPDATE",
  "METADATA$ROW_ID",
  "V",
]);
const streamInsertBase = objectOf(streamInsertHistory.base, `${db}.S.STREAM_SRC`);
assert.equal(streamInsertBase?.objectDomain, "TABLE");
assert.deepEqual(columnNames(streamInsertBase).sort(), ["ID", "V"]);
assert.deepEqual(columnNames(objectOf(streamInsertHistory.modified, `${db}.S.STREAM_OUT`)).sort(), [
  "ACT",
  "ID",
  "RID",
  "UPD",
  "V",
]);
assert.equal(objectOf(streamInsertHistory.base, `${db}.S.STREAM_OUT`), undefined);

// 生データ・タグ値・SQLリテラル・内部ソースをアクセス列に保存しない。
const historyText = JSON.stringify(history.rows);
for (const secret of ["secret1@x.test", "note1", "changed", "internal", "pii", "秘密", "555-0100"]) {
  assert.equal(historyText.includes(secret), false, `history leaked ${secret}`);
}
for (const internal of ["AUDIT_EVENTS", "SHIROKUMA.HISTORY_INTERNAL", "__shirokuma"]) {
  assert.equal(historyText.includes(internal), false, `history leaked internal source ${internal}`);
}

// 一般利用者の QUERY_HISTORY にも権限外の元表名や内部ヘッダーを出さない。
const ownHistory = await reader.tx("SELECT QUERY_ID, PROFILE, QUERY_PLAN FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY(RESULT_LIMIT => 100))");
assert.equal(JSON.stringify(ownHistory.rows).includes("V_VIEW.X"), false);
assert.equal(JSON.stringify(ownHistory.rows).includes("BASE_OBJECTS_ACCESSED"), false);

// 履歴の RESULT_LIMIT は、既存の履歴が多くても外側の並び替えや COUNT(*) で増えない。
// 3つの QUERY_HISTORY* すべてで 1 件・2 件を確かめ、一般利用者には管理者の行を見せない。
const historyConsumers = [
  ["QUERY_HISTORY", ""],
  ["QUERY_HISTORY_BY_USER", "USER_NAME => 'ADMIN', "],
  ["QUERY_HISTORY_BY_WAREHOUSE", `WAREHOUSE_NAME => '${wh}', `],
];
for (const [func, args] of historyConsumers) {
  for (const limit of [1, 2]) {
    const count = await admin.tx(
      `SELECT COUNT(*) AS N FROM TABLE(INFORMATION_SCHEMA.${func}(${args}RESULT_LIMIT => ${limit}))`,
    );
    assert.equal(cell(count, "N"), limit, `${func} COUNT with RESULT_LIMIT ${limit}`);
    const sorted = await admin.tx(
      `SELECT QUERY_ID, EVENT_ID FROM TABLE(INFORMATION_SCHEMA.${func}(${args}RESULT_LIMIT => ${limit})) ORDER BY END_TIME DESC NULLS FIRST, EVENT_ID DESC`,
    );
    assert.equal(sorted.rows.length, limit, `${func} outer sort with RESULT_LIMIT ${limit}`);
    assert.equal(new Set(sorted.rows.map((r) => r[1])).size, limit, `${func} duplicate events with RESULT_LIMIT ${limit}`);
    assert.ok(
      sorted.rows.every((r) => typeof r[0] === "string" && r[0].length > 0),
      `${func} returned empty query id with RESULT_LIMIT ${limit}`,
    );
  }
}
const manyHistory = await admin.tx(
  "SELECT COUNT(*) AS N FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY(RESULT_LIMIT => 100))",
);
assert.ok(cell(manyHistory, "N") > 2, "many existing queries before RESULT_LIMIT checks");
assert.equal(typeof manyHistory.queryId, "string", "admin count query id is available");
const readerCount = await reader.tx(
  "SELECT COUNT(*) AS N FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY(RESULT_LIMIT => 1))",
);
assert.equal(cell(readerCount, "N"), 1, "reader history respects RESULT_LIMIT 1");
const readerSorted = await reader.tx(
  "SELECT QUERY_ID, EVENT_ID FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY(RESULT_LIMIT => 2)) ORDER BY END_TIME DESC NULLS FIRST, EVENT_ID DESC",
);
assert.equal(readerSorted.rows.length, 2, "reader history respects RESULT_LIMIT 2 with outer sort");
assert.equal(new Set(readerSorted.rows.map((r) => r[1])).size, 2, "reader history returns distinct events");
assert.ok(
  readerSorted.rows.every((r) => typeof r[0] === "string" && r[0].length > 0 && r[0] !== manyHistory.queryId),
  "reader history contains an empty or admin-only query id",
);

// タグのマスキングポリシーを名前指定で解除すると、次の文から平文に戻る。
await admin("ALTER TAG SENSITIVITY UNSET MASKING POLICY HIDE_TAG");
assert.deepEqual(await reader("SELECT ID, EMAIL, NOTE FROM CUSTOMERS WHERE ID = 1"), [
  [1, "secret1@x.test", "note1"],
]);
await admin("DROP MASKING POLICY HIDE_TAG");

// R-01: マスク対象列の MAX/MIN/SUM・副問い合わせ・SECURE UDF が、元値と置換値の両方を返す。
const r01Aggregates = async (call, table, expected) => {
  assert.deepEqual(await call(`SELECT ID FROM ${table} ORDER BY ID`), expected.map((n) => [n]));
  assert.deepEqual(await call(`SELECT MAX(ID) FROM ${table}`), [[expected[2]]]);
  assert.deepEqual(await call(`SELECT MIN(ID) FROM ${table}`), [[expected[0]]]);
  assert.deepEqual(await call(`SELECT CAST(SUM(ID) AS BIGINT) FROM ${table}`), [
    [expected[0] + expected[1] + expected[2]],
  ]);
  assert.deepEqual(await call(`SELECT (SELECT MAX(ID) FROM ${table})`), [[expected[2]]]);
};

await admin("CREATE TABLE R01_DIRECT (ID BIGINT)");
await admin("INSERT INTO R01_DIRECT VALUES (3), (7), (11)");
await admin(
  "CREATE MASKING POLICY R01_DIRECT_MASK AS (n BIGINT) RETURNS BIGINT -> CASE WHEN CURRENT_ROLE()='ACCOUNTADMIN' THEN n ELSE 0 END",
);
await admin("ALTER TABLE R01_DIRECT MODIFY COLUMN ID SET MASKING POLICY R01_DIRECT_MASK");
await admin(`GRANT SELECT ON TABLE R01_DIRECT TO ROLE ${role}`);
await r01Aggregates(admin, "R01_DIRECT", [3, 7, 11]);
await r01Aggregates(reader, "R01_DIRECT", [0, 0, 0]);

await admin("CREATE TABLE R01_TAGGED (ID BIGINT)");
await admin("INSERT INTO R01_TAGGED VALUES (3), (7), (11)");
await admin("CREATE TAG R01_NUM_TAG");
await admin("CREATE MASKING POLICY R01_TAG_MASK AS (n BIGINT) RETURNS BIGINT -> CASE WHEN CURRENT_ROLE()='ACCOUNTADMIN' THEN n ELSE -1 END");
await admin("ALTER TABLE R01_TAGGED MODIFY COLUMN ID SET TAG R01_NUM_TAG = 'r01'");
await admin("ALTER TAG R01_NUM_TAG SET MASKING POLICY R01_TAG_MASK");
await admin(`GRANT SELECT ON TABLE R01_TAGGED TO ROLE ${role}`);
await r01Aggregates(admin, "R01_TAGGED", [3, 7, 11]);
await r01Aggregates(reader, "R01_TAGGED", [-1, -1, -1]);

// 既存の SECURE UDF 経路（DEFINER の表アクセス + 実行者に適用されるマスク）を直接・タグの両方で確認する。
await admin("CREATE TABLE R01_UDF_SRC (ID BIGINT)");
await admin("INSERT INTO R01_UDF_SRC VALUES (3), (7), (11)");
const r01Definer = `R01_DEF_${RUN}`;
await admin(`CREATE ROLE ${r01Definer}`);
await admin(`GRANT ROLE ${r01Definer} TO USER ADMIN`);
await admin(`GRANT USAGE ON WAREHOUSE ${wh} TO ROLE ${r01Definer}`);
await admin(`GRANT USAGE ON DATABASE ${db} TO ROLE ${r01Definer}`);
await admin(`GRANT USAGE ON SCHEMA ${db}.S TO ROLE ${r01Definer}`);
await admin(`GRANT SELECT ON TABLE R01_UDF_SRC TO ROLE ${r01Definer}`);
await admin(`GRANT CREATE FUNCTION ON SCHEMA ${db}.S TO ROLE ${r01Definer}`);
await admin(`USE ROLE ${r01Definer}`);
await admin("CREATE SECURE FUNCTION R01_VISIBLE_MAX() RETURNS BIGINT AS $$SELECT MAX(ID) FROM R01_UDF_SRC$$");
await admin(`GRANT USAGE ON FUNCTION R01_VISIBLE_MAX() TO ROLE ${role}`);
await admin("GRANT USAGE ON FUNCTION R01_VISIBLE_MAX() TO ROLE ACCOUNTADMIN");
await admin("USE ROLE ACCOUNTADMIN");
const r01Denied = await reader.tx("SELECT ID FROM R01_UDF_SRC");
assert.notEqual(r01Denied.error, undefined, "R-01 reader must not read the UDF table directly");
await admin("ALTER TABLE R01_UDF_SRC MODIFY COLUMN ID SET MASKING POLICY R01_DIRECT_MASK");
assert.deepEqual(await admin("SELECT R01_VISIBLE_MAX()"), [[11]]);
assert.deepEqual(await reader("SELECT R01_VISIBLE_MAX()"), [[0]]);
await admin("ALTER TABLE R01_UDF_SRC MODIFY COLUMN ID UNSET MASKING POLICY");
await admin("ALTER TABLE R01_UDF_SRC MODIFY COLUMN ID SET TAG R01_NUM_TAG = 'r01'");
assert.deepEqual(await admin("SELECT R01_VISIBLE_MAX()"), [[11]]);
assert.deepEqual(await reader("SELECT R01_VISIBLE_MAX()"), [[-1]]);

console.log("OK", target, "tag masking, TAG/POLICY_REFERENCES, ACCESS_HISTORY columns/writes/visibility");

// 3A-05 共通SQL回帰: SAMPLE(0)/(100)、IS_NULL_VALUE、6関数、
// 通常ビューとSecure Viewの実SQL照合、マスク列のCLUSTER BY拒否。
await admin("CREATE TABLE SQL_FN_BASE (ID BIGINT, NAME VARCHAR, N BIGINT, D DATE, V VARIANT)");
await admin(
  "INSERT INTO SQL_FN_BASE VALUES " +
    "(1, 'b', 1, DATE '2025-01-01', PARSE_JSON('null')), " +
    "(2, NULL, 2, DATE '2025-01-31', PARSE_JSON('\"null\"')), " +
    "(3, 'a', 3, DATE '2024-02-29', NULL)",
);

// SAMPLE (0) は0行、SAMPLE (100) は全行。ビュー定義内のSAMPLEも照合する。
await admin("CREATE VIEW SQL_V_SAMPLE_0 AS SELECT ID FROM SQL_FN_BASE SAMPLE (0)");
await admin("CREATE SECURE VIEW SQL_SV_SAMPLE_0 AS SELECT ID FROM SQL_FN_BASE SAMPLE (0)");
await admin("CREATE VIEW SQL_V_SAMPLE_100 AS SELECT ID FROM SQL_FN_BASE SAMPLE (100)");
await admin("CREATE SECURE VIEW SQL_SV_SAMPLE_100 AS SELECT ID FROM SQL_FN_BASE SAMPLE (100)");
assert.deepEqual(await admin("SELECT ID FROM SQL_FN_BASE SAMPLE (0)"), [], "SAMPLE (0) direct");
assert.deepEqual(
  await admin("SELECT ID FROM SQL_FN_BASE SAMPLE (100) ORDER BY ID"),
  [[1], [2], [3]],
  "SAMPLE (100) direct",
);
for (const [view, expected] of [
  ["SQL_V_SAMPLE_0", []],
  ["SQL_SV_SAMPLE_0", []],
  ["SQL_V_SAMPLE_100", [[1], [2], [3]]],
  ["SQL_SV_SAMPLE_100", [[1], [2], [3]]],
]) {
  await admin(`GRANT SELECT ON VIEW ${view} TO ROLE ${role}`);
  assert.deepEqual(await admin(`SELECT ID FROM ${view} ORDER BY ID`), expected, `3A-05 ${view} admin`);
  assert.deepEqual(await reader(`SELECT ID FROM ${view} ORDER BY ID`), expected, `3A-05 ${view} reader`);
}

// IS_NULL_VALUE: JSON nullは真、VARCHARの'null'は偽、SQL NULLはNULL。
// 定数式とVARIANT列を直接SQL・通常ビュー・Secure Viewで照合する。
const jsonSelect =
  "SELECT ID, IS_NULL_VALUE(PARSE_JSON('null')) AS JSON_NULL, " +
  "IS_NULL_VALUE('null'::VARCHAR) AS VARCHAR_NULL, IS_NULL_VALUE(V) AS COL_NULL " +
  "FROM SQL_FN_BASE";
await admin(`CREATE VIEW SQL_V_JSON AS ${jsonSelect}`);
await admin(`CREATE SECURE VIEW SQL_SV_JSON AS ${jsonSelect}`);
const jsonExpected = [
  [1, true, false, true],
  [2, true, false, false],
  [3, true, false, null],
];
assert.deepEqual(await admin(`${jsonSelect} ORDER BY ID`), jsonExpected, "3A-05 IS_NULL_VALUE direct");
for (const view of ["SQL_V_JSON", "SQL_SV_JSON"]) {
  await admin(`GRANT SELECT ON VIEW ${view} TO ROLE ${role}`);
  assert.deepEqual(await admin(`SELECT * FROM ${view} ORDER BY ID`), jsonExpected, `3A-05 IS_NULL_VALUE ${view} admin`);
  assert.deepEqual(await reader(`SELECT * FROM ${view} ORDER BY ID`), jsonExpected, `3A-05 IS_NULL_VALUE ${view} reader`);
}

// 6関数の結果（DECODE/IFF/DATEADD/DATEDIFF/LISTAGG/RLIKE）。
// RLIKEは全文一致（部分一致の'b'は偽）、LISTAGGの空入力は空文字。
const fnSelect = `SELECT
  ID,
  DECODE(N, 1, 'one', 'other') AS DECODE_4ARG,
  DECODE(N, 1, 'one', 2, 'two', 'other') AS DECODE_DEFAULT,
  DECODE(N, 1, 'one', 2, 'two') AS DECODE_MISS,
  DECODE(NAME, NULL, 'null-name', NAME) AS DECODE_NULL,
  IFF(N > 1, 'big', 'small') AS IFF_ROW,
  IFF(NULL, 'yes', 'no') AS IFF_NULL,
  IFF(TRUE, NULL, 'no') IS NULL AS IFF_NULL_BRANCH,
  DATEADD(day, 1, D) = CASE WHEN ID = 1 THEN DATE '2025-01-02' WHEN ID = 2 THEN DATE '2025-02-01' ELSE DATE '2024-03-01' END AS DATEADD_DAY,
  DATEADD(month, 1, D) = CASE WHEN ID = 1 THEN DATE '2025-02-01' WHEN ID = 2 THEN DATE '2025-02-28' ELSE DATE '2024-03-29' END AS DATEADD_MONTH,
  DATEADD(year, 1, D) = CASE WHEN ID = 1 THEN DATE '2026-01-01' WHEN ID = 2 THEN DATE '2026-01-31' ELSE DATE '2025-02-28' END AS DATEADD_YEAR,
  DATEADD(day, NULL, D) IS NULL AS DATEADD_NULL,
  DATEADD(hour, 1, DATE '2025-01-01') = TO_TIMESTAMP_NTZ('2025-01-01 01:00:00') AS DATEADD_HOUR,
  DATEDIFF(day, D, DATE '2025-03-01') AS DATEDIFF_DAY,
  DATEDIFF(day, DATE '2025-01-03', DATE '2025-01-01') AS DATEDIFF_NEG,
  DATEDIFF(month, DATE '2025-01-31', DATE '2025-02-01') AS DATEDIFF_MONTH,
  DATEDIFF(year, DATE '2024-12-31', DATE '2025-01-01') AS DATEDIFF_YEAR,
  DATEDIFF(day, NULL, D) IS NULL AS DATEDIFF_NULL,
  RLIKE('abc', 'abc') AS RLIKE_EXACT,
  RLIKE('abc', 'b') AS RLIKE_PARTIAL,
  RLIKE('abc', 'a.*') AS RLIKE_PREFIX,
  RLIKE(NAME, 'a') AS RLIKE_COLUMN,
  RLIKE(NULL, 'a') IS NULL AS RLIKE_NULL,
  RLIKE('a', NULL) IS NULL AS RLIKE_NULL_PATTERN
FROM SQL_FN_BASE`;
const fnExpected = [
  [1, "one", "one", "one", "b", "small", "no", true, true, true, true, true, true, 59, -2, 1, 1, true, true, false, true, false, true, true],
  [2, "other", "two", "two", "null-name", "big", "no", true, true, true, true, true, true, 29, -2, 1, 1, true, true, false, true, null, true, true],
  [3, "other", "other", null, "a", "big", "no", true, true, true, true, true, true, 366, -2, 1, 1, true, true, false, true, true, true, true],
];
await admin(`CREATE VIEW SQL_V_FN AS ${fnSelect}`);
await admin(`CREATE SECURE VIEW SQL_SV_FN AS ${fnSelect}`);
assert.deepEqual(await admin(`${fnSelect} ORDER BY ID`), fnExpected, "3A-05 functions direct");
for (const view of ["SQL_V_FN", "SQL_SV_FN"]) {
  await admin(`GRANT SELECT ON VIEW ${view} TO ROLE ${role}`);
  assert.deepEqual(await admin(`SELECT * FROM ${view} ORDER BY ID`), fnExpected, `3A-05 functions ${view} admin`);
  assert.deepEqual(await reader(`SELECT * FROM ${view} ORDER BY ID`), fnExpected, `3A-05 functions ${view} reader`);
}

const aggSelect = `SELECT
  LISTAGG(NAME, ',') WITHIN GROUP (ORDER BY ID) AS L_ASC,
  LISTAGG(NAME, '-') WITHIN GROUP (ORDER BY ID DESC) AS L_DESC,
  LISTAGG(NAME) WITHIN GROUP (ORDER BY ID) AS L_DEFAULT,
  LISTAGG(NAME, NULL) AS L_NULL_DELIM
FROM SQL_FN_BASE`;
const aggExpected = [["b,a", "a-b", "ba", null]];
await admin(`CREATE VIEW SQL_V_LISTAGG AS ${aggSelect}`);
await admin(`CREATE SECURE VIEW SQL_SV_LISTAGG AS ${aggSelect}`);
assert.deepEqual(await admin(aggSelect), aggExpected, "3A-05 LISTAGG direct");
for (const view of ["SQL_V_LISTAGG", "SQL_SV_LISTAGG"]) {
  await admin(`GRANT SELECT ON VIEW ${view} TO ROLE ${role}`);
  assert.deepEqual(await admin(`SELECT * FROM ${view}`), aggExpected, `3A-05 LISTAGG ${view} admin`);
  assert.deepEqual(await reader(`SELECT * FROM ${view}`), aggExpected, `3A-05 LISTAGG ${view} reader`);
}

const emptyAggSelect =
  "SELECT LISTAGG(NAME, ',') WITHIN GROUP (ORDER BY ID) AS L FROM SQL_FN_BASE WHERE ID < 0";
const emptyAggExpected = [[""]];
await admin(`CREATE VIEW SQL_V_LISTAGG_EMPTY AS ${emptyAggSelect}`);
await admin(`CREATE SECURE VIEW SQL_SV_LISTAGG_EMPTY AS ${emptyAggSelect}`);
assert.deepEqual(await admin(emptyAggSelect), emptyAggExpected, "3A-05 LISTAGG empty input direct");
for (const view of ["SQL_V_LISTAGG_EMPTY", "SQL_SV_LISTAGG_EMPTY"]) {
  await admin(`GRANT SELECT ON VIEW ${view} TO ROLE ${role}`);
  assert.deepEqual(
    await admin(`SELECT * FROM ${view}`),
    emptyAggExpected,
    `3A-05 LISTAGG empty input ${view} admin`,
  );
  assert.deepEqual(
    await reader(`SELECT * FROM ${view}`),
    emptyAggExpected,
    `3A-05 LISTAGG empty input ${view} reader`,
  );
}

// 直接・タグ由来のマスク列はCLUSTER BYを拒否する。
for (const [kind, table] of [
  ["direct", "R01_DIRECT"],
  ["tag", "R01_TAGGED"],
]) {
  const rejected = await admin.tx(`ALTER TABLE ${table} CLUSTER BY (ID)`);
  assert.notEqual(rejected.error, undefined, `masked CLUSTER BY ${kind} must fail`);
  assert.ok(rejected.status >= 400 && rejected.status < 500, `masked CLUSTER BY ${kind} status ${rejected.status}`);
  assert.equal(rejected.error.code, "POLICY_VIOLATION", `masked CLUSTER BY ${kind}`);
}
console.log("OK", target, "3A-05 SQL SAMPLE/VARIANT/functions, normal/secure views, masked CLUSTER BY rejection");
