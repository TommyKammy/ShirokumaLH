// 結果キャッシュ（仕様書 §9.12.1、計画2-06）の両エッジ結合回帰。
// metadata-contract.mjs の末尾から await import され、LH_TEST=metadata で両エッジに流れる。
import assert from "node:assert/strict";
import { setTimeout as sleep } from "node:timers/promises";
import { tableFromIPC } from "apache-arrow";

const [port, target] = process.argv.slice(2);
const origin = "http://localhost:" + port;

async function post(path, body, token) {
  for (let attempt = 0; ; attempt++) {
    const r = await fetch(origin + path, {
      method: "POST",
      headers: { origin, "content-type": "application/json", ...(token ? { authorization: "Bearer " + token } : {}) },
      body: JSON.stringify(body),
    });
    if (!r.ok) {
      const text = await r.text();
      let err = { code: String(r.status), message: text };
      try { err = JSON.parse(text); } catch { /* opaque error */ }
      if (
        r.status === 409 &&
        err.code === "CATALOG_VERSION_CHANGED" &&
        typeof err.message === "string" &&
        err.message.includes("GC publication fence active") &&
        attempt < 60
      ) {
        await sleep(100);
        continue;
      }
      return { status: r.status, error: err };
    }
    return { status: r.status, response: r };
  }
}

async function tx(sql, token, extra = {}) {
  const sent = await post("/v1/sql", { sql, ...extra }, token);
  if (sent.error !== undefined) return { status: sent.status, error: sent.error };
  const res = sent.response;
  const queryId = res.headers.get("x-shirokuma-query-id");
  const headers = Object.fromEntries(res.headers.entries());
  const hit = res.headers.get("x-shirokuma-result-cache");
  const firstPageUrl = res.headers.get("x-shirokuma-first-page");
  if (res.headers.get("content-type")?.includes("application/json")) {
    const body = await res.json();
    return {
      status: sent.status, queryId, headers, hit, firstPageUrl,
      columns: body.columns.map((c) => c.name), rows: body.rows,
    };
  }
  const table = tableFromIPC(new Uint8Array(await res.arrayBuffer()));
  const rows = Array.from({ length: table.numRows }, (_, i) =>
    table.schema.fields.map((_, j) => {
      const v = table.getChildAt(j).get(i);
      return typeof v === "bigint" ? Number(v) : v;
    }),
  );
  return {
    status: sent.status, queryId, headers, hit, firstPageUrl,
    columns: table.schema.fields.map((field) => field.name), rows,
  };
}

async function login(user) {
  const sent = await post("/v1/sessions", { user });
  if (sent.error !== undefined) throw Error(`${user}: ${sent.error.code} ${sent.error.message}`);
  const { token } = await sent.response.json();
  const run = async (sql, extra = {}) => {
    const r = await tx(sql, token, extra);
    if (r.error !== undefined) throw Error(`${r.error.code} ${r.error.message} ${sql}`);
    return r;
  };
  return {
    token,
    tx: (sql, extra = {}) => tx(sql, token, extra),
    ok: async (sql, extra = {}) => {
      const r = await tx(sql, token, extra);
      if (r.error !== undefined) throw Error(`${r.error.code} ${r.error.message} ${sql}`);
      return r;
    },
    rows: async (sql, extra = {}) => (await run(sql, extra)).rows,
  };
}

const admin = await login("ADMIN");
const WH = "RC_WH";
const DB = "RC_DB";
const SCHEMA = "RC_DB.RC_S";
const FACT = "RC_DB.RC_S.RC_FACT";
const MAP = "RC_DB.RC_S.RC_MAP";

async function warehouseState(name) {
  const r = await admin.ok(`SHOW WAREHOUSES LIKE '${name}'`);
  const i = r.columns.indexOf("state");
  return r.rows[0]?.[i];
}

async function waitWarehouse(name, states, timeoutMs = 10_000) {
  const until = Date.now() + timeoutMs;
  while (Date.now() < until) {
    const state = await warehouseState(name);
    if (states.includes(state)) return state;
    await sleep(50);
  }
  throw Error(`warehouse ${name} did not reach ${states.join("|")}`);
}

function parseJsonColumn(value) {
  assert.equal(typeof value, "string", `expected JSON text: ${value}`);
  return JSON.parse(value);
}

function objectsOf(list, name) {
  return list.find((entry) => entry.objectName === name);
}

function columnsOf(entry) {
  return (entry?.columns ?? []).map((column) => column.columnName);
}

await admin.ok("USE ROLE ACCOUNTADMIN");
await admin.ok("USE SECONDARY ROLES NONE");
await admin.ok(`CREATE WAREHOUSE ${WH} AUTO_SUSPEND = 0`);
await admin.ok(`USE WAREHOUSE ${WH}`);
await admin.ok(`CREATE DATABASE ${DB}`);
await admin.ok(`CREATE SCHEMA ${SCHEMA}`);
await admin.ok(`USE SCHEMA ${SCHEMA}`);
await admin.ok("CREATE TABLE RC_FACT (id BIGINT, v VARCHAR)");
await admin.ok("INSERT INTO RC_FACT VALUES (1,'a'),(2,'b'),(3,'c')");
await admin.ok("CREATE TABLE RC_MAP (v BIGINT)");
await admin.ok("INSERT INTO RC_MAP VALUES (1),(2)");
await admin.ok("CREATE TABLE RC_SWITCH (id BIGINT)");
await admin.ok("INSERT INTO RC_SWITCH VALUES (7)");
await admin.ok("CREATE TABLE RC_PAGE (id BIGINT)");
await admin.ok("INSERT INTO RC_PAGE VALUES (1),(2),(3)");
await admin.ok("CREATE TABLE RC_MUT (id BIGINT)");
await admin.ok("INSERT INTO RC_MUT VALUES (1)");
await admin.ok("CREATE TABLE RC_EMPTY (id BIGINT)");

for (const role of ["RC_READ", "RC_SECOND"]) {
  await admin.ok(`CREATE ROLE ${role}`);
  await admin.ok(`GRANT USAGE ON WAREHOUSE ${WH} TO ROLE ${role}`);
  await admin.ok(`GRANT USAGE ON DATABASE ${DB} TO ROLE ${role}`);
  await admin.ok(`GRANT USAGE ON SCHEMA ${SCHEMA} TO ROLE ${role}`);
  for (const table of ["RC_FACT", "RC_SWITCH", "RC_PAGE"]) {
    await admin.ok(`GRANT SELECT ON TABLE ${SCHEMA}.${table} TO ROLE ${role}`);
  }
}
await admin.ok(
  "CREATE USER RC_USER1 EXTERNAL_ID=(ISSUER='https://result-cache.test' SUBJECT='user1') " +
    "DEFAULT_ROLE=RC_READ DEFAULT_SECONDARY_ROLES=()",
);
await admin.ok(
  "CREATE USER RC_USER2 EXTERNAL_ID=(ISSUER='https://result-cache.test' SUBJECT='user2') " +
    "DEFAULT_ROLE=RC_READ DEFAULT_SECONDARY_ROLES=()",
);
await admin.ok("GRANT ROLE RC_READ TO USER RC_USER1");
await admin.ok("GRANT ROLE RC_SECOND TO USER RC_USER1");
await admin.ok("GRANT ROLE RC_READ TO USER RC_USER2");

async function prepareUser(user) {
  const session = await login(user);
  await session.ok("USE ROLE RC_READ");
  await session.ok("USE SECONDARY ROLES NONE");
  await session.ok(`USE WAREHOUSE ${WH}`);
  await session.ok(`USE SCHEMA ${SCHEMA}`);
  return session;
}
const u1 = await prepareUser("RC_USER1");
const u2 = await prepareUser("RC_USER2");

// 1. WH停止中のキャッシュヒット、新ID、HITヘッダー、LAST_QUERY_ID、RESULT_SCAN、監査。
const baseSql = "SELECT id, v FROM RC_FACT ORDER BY id";
const first = await admin.ok(baseSql);
assert.equal(first.hit, null);
assert.deepEqual(first.rows, [[1, "a"], [2, "b"], [3, "c"]]);
await admin.ok(`ALTER WAREHOUSE ${WH} SET AUTO_RESUME = FALSE`);
await admin.ok(`ALTER WAREHOUSE ${WH} SUSPEND`);
await waitWarehouse(WH, ["SUSPENDED"]);

const hit = await admin.ok(baseSql);
assert.equal(hit.hit, "HIT");
assert.notEqual(hit.queryId, first.queryId);
assert.deepEqual(hit.rows, first.rows);
assert.equal(await warehouseState(WH), "SUSPENDED", "cache hit must not start the warehouse");
assert.equal(JSON.stringify(hit.headers).includes(first.queryId), false, "original query ID must not leak");
assert.equal(hit.headers["x-shirokuma-internal-profile"], undefined);
const firstPinned = first.headers["x-shirokuma-pinned"];
assert.ok(firstPinned && firstPinned !== "[]", "initial SELECT must return direct table pins");
assert.equal(hit.headers["x-shirokuma-pinned"], firstPinned, "cache hit must restore the exact pinned header");
const pinnedEntries = JSON.parse(firstPinned);
assert.ok(Array.isArray(pinnedEntries) && pinnedEntries.length > 0);
assert.ok(pinnedEntries.every((entry) => entry?.name === FACT), "only directly referenced table pins may be exposed");

const blocked = await admin.tx("SELECT id FROM RC_FACT WHERE id = 1");
assert.equal(blocked.error?.code, "WAREHOUSE_SUSPENDED", "a non-cached query must still require the stopped warehouse");
assert.equal(await warehouseState(WH), "SUSPENDED");
await admin.ok(`ALTER WAREHOUSE ${WH} RESUME`);
await waitWarehouse(WH, ["STARTED", "RESUMING"]);
assert.deepEqual(await admin.rows("SELECT * FROM TABLE(RESULT_SCAN('" + hit.queryId + "')) ORDER BY 1"), first.rows);

const history = await admin.ok(
  "SELECT QUERY_ID, DIRECT_OBJECTS_ACCESSED, BASE_OBJECTS_ACCESSED " +
    `FROM SHIROKUMA.ACCOUNT_USAGE.ACCESS_HISTORY WHERE QUERY_ID = '${hit.queryId}'`,
);
assert.equal(history.rows.length, 1, "ACCESS_HISTORY must contain the fresh hit query ID");
const direct = parseJsonColumn(history.rows[0][1]);
const base = parseJsonColumn(history.rows[0][2]);
for (const objects of [direct, base]) {
  const fact = objectsOf(objects, FACT);
  assert.ok(fact, `ACCESS_HISTORY missing ${FACT}: ${JSON.stringify(objects)}`);
  assert.deepEqual(columnsOf(fact).sort(), ["ID", "V"]);
}
const scanHistory = await admin.ok(
  "SELECT BYTES_SCANNED FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY " +
    `WHERE QUERY_ID = '${hit.queryId}'`,
);
assert.equal(scanHistory.rows.length, 1);
assert.equal(scanHistory.rows[0][0], 0, "a cache hit must record zero scanned bytes");
const runningHit = await admin.ok(baseSql);
assert.equal(runningHit.hit, "HIT");
assert.deepEqual((await admin.ok("SELECT LAST_QUERY_ID()")).rows, [[runningHit.queryId]]);
console.log(target, "result cache hit without warehouse and audit passed");

// 2. 利用者間で共有しない。主ロール・有効ロールの集合も鍵になる。
const userQuery = "SELECT CURRENT_USER() AS u, id FROM RC_FACT ORDER BY id";
const u1First = await u1.ok(userQuery);
assert.equal(u1First.hit, null);
assert.deepEqual(u1First.rows, [["RC_USER1", 1], ["RC_USER1", 2], ["RC_USER1", 3]]);
assert.equal((await u1.ok(userQuery)).hit, "HIT");
const u2First = await u2.ok(userQuery);
assert.equal(u2First.hit, null);
assert.deepEqual(u2First.rows, [["RC_USER2", 1], ["RC_USER2", 2], ["RC_USER2", 3]]);
assert.equal((await u2.ok(userQuery)).hit, "HIT");

const roleSql = "SELECT CURRENT_ROLE() AS r, id FROM RC_FACT ORDER BY id";
assert.equal((await u1.ok(roleSql)).hit, null);
assert.equal((await u1.ok(roleSql)).hit, "HIT");
await u1.ok("USE ROLE RC_SECOND");
const otherPrimary = await u1.ok(roleSql);
assert.equal(otherPrimary.hit, null, "a different primary role must not reuse the cache");
assert.deepEqual(otherPrimary.rows, [["RC_SECOND", 1], ["RC_SECOND", 2], ["RC_SECOND", 3]]);
assert.equal((await u1.ok(roleSql)).hit, "HIT");
await u1.ok("USE ROLE RC_READ");

await u1.ok("USE SECONDARY ROLES NONE");
assert.equal((await u1.ok(roleSql)).hit, "HIT");
await u1.ok("USE SECONDARY ROLES ALL");
const rolesChanged = await u1.ok(roleSql);
assert.equal(rolesChanged.hit, null, "a different effective role set must not reuse the cache");
assert.equal((await u1.ok(roleSql)).hit, "HIT");
await u1.ok("USE SECONDARY ROLES NONE");
assert.equal((await u1.ok(roleSql)).hit, "HIT");

await admin.ok("REVOKE SELECT ON TABLE RC_FACT FROM ROLE RC_READ");
const denied = await u1.tx("SELECT id FROM RC_FACT ORDER BY id");
assert.ok(denied.error, "revoked SELECT must reject instead of hitting the cache");
assert.match(denied.error.code, /^(OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES)$/);
await admin.ok("GRANT SELECT ON TABLE RC_FACT TO ROLE RC_READ");
const afterGrant = await u1.ok("SELECT id FROM RC_FACT ORDER BY id");
assert.equal(afterGrant.hit, null, "a grant change must not match an older cache entry");
assert.equal((await u1.ok("SELECT id FROM RC_FACT ORDER BY id")).hit, "HIT");
console.log(target, "result cache identity, roles and revoke passed");

// 3. テーブルの確定済み更新で古い結果を再利用しない。
const factQuery = "SELECT id, v FROM RC_FACT ORDER BY id";
const factFirst = await u1.ok(factQuery);
assert.equal(factFirst.hit, null);
assert.deepEqual(factFirst.rows, [[1, "a"], [2, "b"], [3, "c"]]);
assert.equal((await u1.ok(factQuery)).hit, "HIT");
await admin.ok("INSERT INTO RC_FACT VALUES (4,'d')");
const inserted = await u1.ok(factQuery);
assert.equal(inserted.hit, null);
assert.deepEqual(inserted.rows, [[1, "a"], [2, "b"], [3, "c"], [4, "d"]]);
assert.equal((await u1.ok(factQuery)).hit, "HIT");
await admin.ok("UPDATE RC_FACT SET v = 'bb' WHERE id = 2");
const updated = await u1.ok(factQuery);
assert.equal(updated.hit, null);
assert.deepEqual(updated.rows, [[1, "a"], [2, "bb"], [3, "c"], [4, "d"]]);
await admin.ok("DELETE FROM RC_FACT WHERE id = 4");
const deleted = await u1.ok(factQuery);
assert.equal(deleted.hit, null);
assert.deepEqual(deleted.rows, [[1, "a"], [2, "bb"], [3, "c"]]);

const mutQuery = "SELECT id FROM RC_MUT";
assert.deepEqual((await admin.ok(mutQuery)).rows, [[1]]);
assert.equal((await admin.ok(mutQuery)).hit, "HIT");
await admin.ok("UPDATE RC_MUT SET id = 2");
const mutUpdated = await admin.ok(mutQuery);
assert.equal(mutUpdated.hit, null);
assert.deepEqual(mutUpdated.rows, [[2]]);
assert.equal((await admin.ok(mutQuery)).hit, "HIT");
await admin.ok("DELETE FROM RC_MUT");
const mutDeleted = await admin.ok(mutQuery);
assert.equal(mutDeleted.hit, null);
assert.deepEqual(mutDeleted.rows, []);
assert.equal((await admin.ok(mutQuery)).hit, "HIT");
await admin.ok("INSERT INTO RC_MUT VALUES (3)");
assert.equal((await admin.ok(mutQuery)).hit, null);
await admin.ok("TRUNCATE TABLE RC_MUT");
const truncated = await admin.ok(mutQuery);
assert.equal(truncated.hit, null);
assert.deepEqual(truncated.rows, []);
assert.equal((await admin.ok(mutQuery)).hit, "HIT");

// 空の初期状態も保存でき、確定した書込で新しい版になる。
const emptyQuery = "SELECT id FROM RC_EMPTY";
assert.deepEqual((await admin.ok(emptyQuery)).rows, []);
assert.equal((await admin.ok(emptyQuery)).hit, "HIT");
await admin.ok("INSERT INTO RC_EMPTY VALUES (1)");
const emptyInserted = await admin.ok(emptyQuery);
assert.equal(emptyInserted.hit, null);
assert.deepEqual(emptyInserted.rows, [[1]]);
assert.equal((await admin.ok(emptyQuery)).hit, "HIT");
console.log(target, "result cache table mutations (insert/update/delete/truncate) and empty state passed");

// 4. ポリシーとマッピングテーブルがあってもヒットし、マッピングだけの更新で失効する。
await admin.ok(
  "CREATE ROW ACCESS POLICY RC_RAP AS (n BIGINT) RETURNS BOOLEAN -> " +
    "EXISTS (SELECT 1 FROM RC_MAP M WHERE M.v = n)",
);
await admin.ok("ALTER TABLE RC_FACT ADD ROW ACCESS POLICY RC_RAP ON (id)");
const mappedQuery = "SELECT id FROM RC_FACT ORDER BY id";
const mappedFirst = await u1.ok(mappedQuery);
assert.equal(mappedFirst.hit, null);
assert.deepEqual(mappedFirst.rows, [[1], [2]]);
const mappedHit = await u1.ok(mappedQuery);
assert.equal(mappedHit.hit, "HIT", "policies and mapping tables must still allow hits");
assert.deepEqual(mappedHit.rows, [[1], [2]]);
const mappedPinned = mappedHit.headers["x-shirokuma-pinned"];
assert.equal(mappedPinned, mappedFirst.headers["x-shirokuma-pinned"], "policy hit must restore the exact pinned header");
const mappedEntries = JSON.parse(mappedPinned);
assert.ok(Array.isArray(mappedEntries) && mappedEntries.length > 0);
assert.ok(mappedEntries.every((entry) => entry?.name === FACT), "mapping table pins must not be exposed");

await admin.ok("DELETE FROM RC_MAP WHERE v = 1");
await admin.ok("INSERT INTO RC_MAP VALUES (3)");
const mappingChanged = await u1.ok(mappedQuery);
assert.equal(mappingChanged.hit, null, "a mapping table only update must invalidate");
assert.deepEqual(mappingChanged.rows, [[2], [3]]);
assert.equal((await u1.ok(mappedQuery)).hit, "HIT");
assert.deepEqual((await u1.ok(mappedQuery)).rows, [[2], [3]]);

await admin.ok("ALTER ROW ACCESS POLICY RC_RAP SET BODY -> n >= 2");
const policyChanged = await u1.ok(mappedQuery);
assert.equal(policyChanged.hit, null, "a policy change must invalidate");
assert.deepEqual(policyChanged.rows, [[2], [3]]);
assert.equal((await u1.ok(mappedQuery)).hit, "HIT");
await admin.ok("ALTER TABLE RC_FACT DROP ROW ACCESS POLICY RC_RAP");

await admin.ok(
  "CREATE MASKING POLICY RC_MP AS (val VARCHAR) RETURNS VARCHAR -> " +
    "CASE WHEN CURRENT_ROLE() = 'RC_READ' THEN 'masked' ELSE val END",
);
await admin.ok("ALTER TABLE RC_FACT MODIFY COLUMN v SET MASKING POLICY RC_MP");
const maskedQuery = "SELECT id, v FROM RC_FACT ORDER BY id";
const maskedFirst = await u1.ok(maskedQuery);
assert.equal(maskedFirst.hit, null);
assert.deepEqual(maskedFirst.rows, [[1, "masked"], [2, "masked"], [3, "masked"]]);
assert.equal((await u1.ok(maskedQuery)).hit, "HIT");
await admin.ok("ALTER MASKING POLICY RC_MP SET BODY -> 'changed'");
const maskChanged = await u1.ok(maskedQuery);
assert.equal(maskChanged.hit, null);
assert.deepEqual(maskChanged.rows, [[1, "changed"], [2, "changed"], [3, "changed"]]);
assert.equal((await u1.ok(maskedQuery)).hit, "HIT");
await admin.ok("ALTER TABLE RC_FACT MODIFY COLUMN v UNSET MASKING POLICY");
console.log(target, "result cache policy and mapping-only changes passed");

// 5. ビュー・関数の定義変更も検出する。
await admin.ok("CREATE VIEW RC_VIEW AS SELECT id FROM RC_FACT");
const viewQuery = "SELECT id FROM RC_VIEW ORDER BY id";
assert.deepEqual((await admin.ok(viewQuery)).rows, [[1], [2], [3]]);
assert.equal((await admin.ok(viewQuery)).hit, "HIT");
await admin.ok("DROP VIEW RC_VIEW");
await admin.ok("CREATE VIEW RC_VIEW AS SELECT id + 10 AS id FROM RC_FACT");
const viewChanged = await admin.ok(viewQuery);
assert.equal(viewChanged.hit, null);
assert.deepEqual(viewChanged.rows, [[11], [12], [13]]);
assert.equal((await admin.ok(viewQuery)).hit, "HIT");
await admin.ok("CREATE FUNCTION RC_FN(x BIGINT) RETURNS BIGINT AS 'x + 1'");
const fnQuery = "SELECT RC_FN(id) AS n FROM RC_FACT ORDER BY id";
assert.deepEqual((await admin.ok(fnQuery)).rows, [[2], [3], [4]]);
assert.equal((await admin.ok(fnQuery)).hit, "HIT");
await admin.ok("DROP FUNCTION RC_FN(BIGINT)");
await admin.ok("CREATE FUNCTION RC_FN(x BIGINT) RETURNS BIGINT AS 'x + 2'");
const fnChanged = await admin.ok(fnQuery);
assert.equal(fnChanged.hit, null);
assert.deepEqual(fnChanged.rows, [[3], [4], [5]]);
assert.equal((await admin.ok(fnQuery)).hit, "HIT");
console.log(target, "result cache view and function definition changes passed");

// 6. USE_CACHED_RESULT=FALSE は検索と登録を止め、UNSET/TRUEで実効値に従う。
const switchQuery = "SELECT id FROM RC_SWITCH";
await u1.ok("ALTER SESSION SET USE_CACHED_RESULT = FALSE");
assert.equal((await u1.ok(switchQuery)).hit, null);
assert.equal((await u1.ok(switchQuery)).hit, null);
await u1.ok("ALTER SESSION SET USE_CACHED_RESULT = TRUE");
const registered = await u1.ok(switchQuery);
assert.equal(registered.hit, null, "a result computed while disabled is not registered");
assert.equal((await u1.ok(switchQuery)).hit, "HIT");
await u1.ok("ALTER SESSION SET USE_CACHED_RESULT = FALSE");
assert.equal((await u1.ok(switchQuery)).hit, null, "FALSE must stop lookup");
await u1.ok("ALTER SESSION UNSET USE_CACHED_RESULT");
assert.equal((await u1.ok(switchQuery)).hit, "HIT", "UNSET follows the default TRUE");
console.log(target, "result cache USE_CACHED_RESULT switch passed");

// 7. 文脈（タイムゾーン・行数上限）と、SELECT・監査・WH停止だけでは失効しない。
assert.equal((await u1.ok(switchQuery)).hit, "HIT");
await u1.ok("ALTER SESSION SET TIMEZONE = 'Asia/Tokyo'");
const tzChanged = await u1.ok(switchQuery);
assert.equal(tzChanged.hit, null);
assert.equal((await u1.ok(switchQuery)).hit, "HIT");
await u1.ok("ALTER SESSION SET ROWS_PER_RESULTSET = 1");
const limitChanged = await u1.ok(switchQuery);
assert.equal(limitChanged.hit, null);
assert.deepEqual(limitChanged.rows, [[7]]);
assert.equal((await u1.ok(switchQuery)).hit, "HIT");
await u1.ok("ALTER SESSION SET TIMEZONE = 'UTC'");
await u1.ok("ALTER SESSION UNSET ROWS_PER_RESULTSET");
// Other SELECTs, audit reads and warehouse stop do not invalidate the entry.
await u1.ok("SELECT RANDOM()");
await admin.ok("SELECT QUERY_ID FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY WHERE QUERY_ID = '" + hit.queryId + "'");
await admin.ok(`ALTER WAREHOUSE ${WH} SUSPEND`);
await waitWarehouse(WH, ["SUSPENDED"]);
await admin.ok(`ALTER WAREHOUSE ${WH} SET AUTO_RESUME = TRUE`);
await admin.ok(`ALTER WAREHOUSE ${WH} RESUME`);
await waitWarehouse(WH, ["STARTED", "RESUMING"]);
assert.equal((await u1.ok(switchQuery)).hit, "HIT", "ordinary queries, audit and warehouse stop must not invalidate");
console.log(target, "result cache context and non-invalidating operations passed");

// 8. 非決定性はASTで判定し、展開先・文字列リテラルも区別する。
for (const sql of [
  "SELECT RANDOM() AS r",
  "SELECT CURRENT_TIMESTAMP() AS t",
]) {
  assert.equal((await admin.ok(sql)).hit, null, sql);
  assert.equal((await admin.ok(sql)).hit, null, `${sql} must never be cached`);
}
const literalQuery = "SELECT 'RANDOM()' AS text";
assert.equal((await admin.ok(literalQuery)).hit, null);
assert.equal((await admin.ok(literalQuery)).hit, "HIT", "a string literal is not a random function");
await admin.ok("CREATE SEQUENCE RC_SEQ");
assert.equal((await admin.ok("SELECT RC_SEQ.NEXTVAL")).hit, null);
assert.equal((await admin.ok("SELECT RC_SEQ.NEXTVAL")).hit, null);
await admin.ok("CREATE VIEW RC_RAND_VIEW AS SELECT RANDOM() AS r");
assert.equal((await admin.ok("SELECT r FROM RC_RAND_VIEW")).hit, null);
assert.equal((await admin.ok("SELECT r FROM RC_RAND_VIEW")).hit, null);
await admin.ok("CREATE FUNCTION RC_RAND_FN() RETURNS DOUBLE AS 'RANDOM()'");
assert.equal((await admin.ok("SELECT RC_RAND_FN()")).hit, null);
assert.equal((await admin.ok("SELECT RC_RAND_FN()")).hit, null);
await admin.ok(
  "CREATE ROW ACCESS POLICY RC_TIME_RAP AS (n BIGINT) RETURNS BOOLEAN -> CURRENT_TIMESTAMP() IS NOT NULL",
);
await admin.ok("ALTER TABLE RC_SWITCH ADD ROW ACCESS POLICY RC_TIME_RAP ON (id)");
assert.equal((await u1.ok(switchQuery)).hit, null);
assert.equal((await u1.ok(switchQuery)).hit, null);
await admin.ok("ALTER TABLE RC_SWITCH DROP ROW ACCESS POLICY RC_TIME_RAP");
console.log(target, "result cache nondeterministic AST and expansion exclusions passed");

// 9. ページ指定は既存の保存・取得のまま、自動再利用の対象にしない。
const pageSql = "SELECT id FROM RC_PAGE ORDER BY id";
assert.deepEqual((await u1.ok(pageSql)).rows, [[1], [2], [3]]);
assert.equal((await u1.ok(pageSql)).hit, "HIT");
const paged = await u1.ok(pageSql, { page_size: 1 });
assert.equal(paged.hit, null, "a paged query must not reuse the automatic cache");
assert.deepEqual(paged.rows, [[1]]);
assert.ok(paged.firstPageUrl, "a paged query still publishes its first page");
assert.ok(paged.headers["x-shirokuma-next-page"], "a paged query still publishes the next page link");
const nextPage = await fetch(origin + paged.headers["x-shirokuma-next-page"], {
  headers: { authorization: "Bearer " + u1.token },
});
assert.ok(nextPage.ok);
const nextTable = tableFromIPC(new Uint8Array(await nextPage.arrayBuffer()));
assert.equal(nextTable.numRows, 1);
assert.equal(Number(nextTable.getChildAt(0).get(0)), 2);
assert.equal((await u1.ok(pageSql)).hit, "HIT", "a paged query must not destroy the unpaged cache entry");

// 10. USE SCHEMA の変更は、完全修飾 SQL でもキャッシュの文脈になる。
await admin.ok(`USE SCHEMA ${SCHEMA}`);
const qualifiedSql = "SELECT id, v FROM RC_DB.RC_S.RC_FACT ORDER BY id";
const qualifiedFirst = await admin.ok(qualifiedSql);
assert.equal(qualifiedFirst.hit, null);
const qualifiedHit = await admin.ok(qualifiedSql);
assert.equal(qualifiedHit.hit, "HIT");
await admin.ok(`CREATE SCHEMA ${DB}.RC_S2`);
await admin.ok(`USE SCHEMA ${DB}.RC_S2`);
const switched = await admin.ok(qualifiedSql);
assert.equal(switched.hit, null, "USE SCHEMA must change the cache key for fully qualified SQL");
assert.deepEqual(switched.rows, qualifiedHit.rows);
assert.equal((await admin.ok(qualifiedSql)).hit, "HIT");
await admin.ok(`USE SCHEMA ${SCHEMA}`);
console.log(target, "result cache session database/schema context passed");

// 11. 非ASCII識別子のヒットも、内部プロファイルを公開せず監査に引き継ぐ。
await admin.ok('CREATE TABLE RC_DB.RC_S."顧客" ("名" VARCHAR)');
await admin.ok('INSERT INTO RC_DB.RC_S."顧客" VALUES (\'秘密\')');
const unicodeSql = 'SELECT "名" FROM RC_DB.RC_S."顧客"';
const unicodeFirst = await admin.ok(unicodeSql);
assert.equal(unicodeFirst.hit, null);
assert.deepEqual(unicodeFirst.rows, [["秘密"]]);
const unicodeHit = await admin.ok(unicodeSql);
assert.equal(unicodeHit.hit, "HIT");
assert.notEqual(unicodeHit.queryId, unicodeFirst.queryId);
assert.deepEqual(unicodeHit.rows, [["秘密"]]);
assert.equal(unicodeHit.headers["x-shirokuma-internal-profile"], undefined);
assert.equal(
  Object.keys(unicodeHit.headers).some((name) => name.includes("internal")),
  false,
  "internal headers must not be exposed",
);
assert.equal(JSON.stringify(unicodeHit.headers).includes(unicodeFirst.queryId), false, "original query ID must not leak");
assert.equal(JSON.stringify(unicodeHit.headers).includes("顧客"), false, "identifiers must not leak through headers");
const unicodeHistory = await admin.ok(
  "SELECT QUERY_ID, DIRECT_OBJECTS_ACCESSED, BASE_OBJECTS_ACCESSED " +
    `FROM SHIROKUMA.ACCOUNT_USAGE.ACCESS_HISTORY WHERE QUERY_ID = '${unicodeHit.queryId}'`,
);
assert.equal(unicodeHistory.rows.length, 1, "ACCESS_HISTORY must contain the Japanese hit query ID");
for (const column of [1, 2]) {
  const objects = parseJsonColumn(unicodeHistory.rows[0][column]);
  const entry = objectsOf(objects, "RC_DB.RC_S.顧客");
  assert.ok(entry, `ACCESS_HISTORY missing Japanese table: ${JSON.stringify(objects)}`);
  assert.deepEqual(columnsOf(entry), ["名"]);
}
const unicodeScan = await admin.ok(
  "SELECT BYTES_SCANNED FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY " +
    `WHERE QUERY_ID = '${unicodeHit.queryId}'`,
);
assert.equal(unicodeScan.rows.length, 1);
assert.equal(unicodeScan.rows[0][0], 0, "a cache hit must record zero scanned bytes");
console.log(target, "result cache unicode identifiers and audit profile passed");

// 12. 決定的な表読み取りSQL UDFも依存表の確定版つきでキャッシュする。
await admin.ok("CREATE TABLE RC_UDF_M (v BIGINT)");
await admin.ok("INSERT INTO RC_UDF_M VALUES (1)");
await admin.ok(
  "CREATE FUNCTION RC_UDF_LOOKUP(k BIGINT) RETURNS BIGINT AS " +
    "$$(SELECT MAX(v) FROM RC_UDF_M WHERE v <= k)$$",
);
const udfSql = "SELECT RC_UDF_LOOKUP(2) AS V";
const udfFirst = await admin.ok(udfSql);
assert.equal(udfFirst.hit, null);
assert.deepEqual(udfFirst.rows, [[1]]);
const udfHit = await admin.ok(udfSql);
assert.equal(udfHit.hit, "HIT");
assert.deepEqual(udfHit.rows, [[1]]);
await admin.ok("INSERT INTO RC_UDF_M VALUES (2)");
const udfUpdated = await admin.ok(udfSql);
assert.equal(udfUpdated.hit, null);
assert.deepEqual(udfUpdated.rows, [[2]]);
const udfUpdatedHit = await admin.ok(udfSql);
assert.equal(udfUpdatedHit.hit, "HIT");
assert.deepEqual(udfUpdatedHit.rows, [[2]]);
console.log(target, "result cache deterministic table-reading SQL function passed");

console.log(target, "result cache contract passed");
