// Invoked from copy-contract.mjs so LH_TEST=copy exercises both runtimes.
import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import { writeFileSync } from "node:fs";
import { admin, query, run, cli, home, login, target } from "./stage-fixture.mjs";

const rows = async (sql, token = admin) => (await query(sql, token)).rows;
const sorted = (list) => [...list].sort((a, b) => JSON.stringify(a).localeCompare(JSON.stringify(b)));
const put = (name, data) => {
  const path = home + "/" + name;
  writeFileSync(path, data);
  cli("PUT file://" + path + " @ST/in AUTO_COMPRESS=FALSE OVERWRITE=TRUE");
};

await run(
  "USE ROLE ACCOUNTADMIN",
  "USE SECONDARY ROLES NONE",
  "USE WAREHOUSE COPY_WH",
  "USE SCHEMA DEMO.S",
  "CREATE TABLE V_EVENTS (id BIGINT, payload VARIANT)",
  "INSERT INTO V_EVENTS VALUES (1, PARSE_JSON('{\"user\":{\"name\":\"Ada\"},\"items\":[10,20]}'))",
);
assert.deepEqual(
  await rows("SELECT payload:user.name::VARCHAR, payload:items[0]::BIGINT FROM V_EVENTS"),
  [["Ada", "10"]],
);
assert.deepEqual(
  await rows(
    "SELECT e.id, f.index, f.value FROM V_EVENTS e, LATERAL FLATTEN(INPUT => e.payload:items) f ORDER BY f.index",
  ),
  [["1", "0", "10"], ["1", "1", "20"]],
);
assert.deepEqual(await rows("SELECT payload FROM V_EVENTS"), [
  ['{"user":{"name":"Ada"},"items":[10,20]}'],
]);
// Aliases, CTEs and casts on variant expressions.
assert.deepEqual(
  await rows("SELECT e.payload:user.name::VARCHAR FROM V_EVENTS e WHERE e.id=1"),
  [["Ada"]],
);
assert.deepEqual(
  await rows(
    "WITH v AS (SELECT payload FROM V_EVENTS WHERE id=1) SELECT payload:user.name::VARCHAR FROM v",
  ),
  [["Ada"]],
);
assert.deepEqual(await rows("SELECT '{\"a\":1}'::VARIANT AS v, 'null'::VARIANT AS n"), [
  ['{"a":1}', "null"],
]);
await assert.rejects(query("SELECT 'null'::OBJECT AS v"), /INVALID_VALUE_FOR_TYPE/);
await assert.rejects(query("SELECT PARSE_JSON('[1]'):[-1] AS v"), /SYNTAX_ERROR|FEATURE_NOT_SUPPORTED/);
// Literals and comments containing path-like text are not rewritten.
assert.deepEqual(await rows("SELECT 'payload:user.name' AS x"), [["payload:user.name"]]);
assert.deepEqual(await rows("SELECT 1 AS x /* payload:user.name */"), [["1"]]);

// PARSE_JSON / TRY_PARSE_JSON / TO_JSON / IS_NULL_VALUE, NULL and JSON null.
for (const sql of [
  "INSERT INTO V_EVENTS VALUES (2, PARSE_JSON(NULL)), (3, PARSE_JSON('')), (4, PARSE_JSON('   ')), (5, PARSE_JSON('null')), (6, PARSE_JSON('\"x\"'))",
  "INSERT INTO V_EVENTS VALUES (7, PARSE_JSON('9007199254740993'))",
  "INSERT INTO V_EVENTS VALUES (8, PARSE_JSON('12345678901234567890.123456789012345678901234567890'))",
  "INSERT INTO V_EVENTS VALUES (9, PARSE_JSON('{\"big\":9007199254740993,\"dec\":12345678901234567890.123456789012345678901234567890}'))",
  "INSERT INTO V_EVENTS VALUES (10, PARSE_JSON('{\"nil\":null,\"arr\":[10,20],\"Mixed\":1,\"mixed\":2,\"a b\":{\"c\":3},\"str\":\"a\\\\nb\"}'))",
]) {
  try {
    await query(sql);
  } catch (e) {
    throw new Error("variant insert failed: " + sql + " :: " + e.message);
  }
}
const nulls = await rows(
  "SELECT id, payload, payload::VARCHAR, IS_NULL_VALUE(payload) FROM V_EVENTS WHERE id IN (2,3,4,5,6) ORDER BY id",
);
assert.deepEqual(nulls, [
  ["2", null, null, null],
  ["3", null, null, null],
  ["4", null, null, null],
  ["5", "null", null, true],
  ["6", '"x"', "x", false],
]);
assert.deepEqual(
  await rows("SELECT payload FROM V_EVENTS WHERE id IN (7,8) ORDER BY id"),
  [["9007199254740993"], ["12345678901234567890.123456789012345678901234567890"]],
);
assert.deepEqual(
  await rows("SELECT payload:big::BIGINT, payload:dec FROM V_EVENTS WHERE id=9"),
  [["9007199254740993", "12345678901234567890.123456789012345678901234567890"]],
);
assert.deepEqual(
  await rows("SELECT payload:str::VARCHAR FROM V_EVENTS WHERE id=10"),
  [["a\nb"]],
);
assert.deepEqual(
  await rows(
    "SELECT payload:\"Mixed\"::BIGINT, payload:\"mixed\"::BIGINT, payload:\"MIXED\"::BIGINT, " +
      "payload:\"a b\".\"c\"::VARCHAR, payload:nil, payload:nil::VARCHAR, " +
      "payload:arr[0]::BIGINT, payload:arr[9]::BIGINT, payload:arr.name::VARCHAR, payload:missing::VARCHAR " +
      "FROM V_EVENTS WHERE id=10",
  ),
  [["1", "2", null, "3", "null", null, "10", null, null, null]],
);
assert.deepEqual(await rows("SELECT TRY_PARSE_JSON('{bad') AS x, TO_JSON(id) AS j FROM V_EVENTS WHERE id=1"), [[null, "1"]]);
assert.deepEqual(await rows("SELECT TO_JSON(payload) FROM V_EVENTS WHERE id=5"), [["null"]]);
assert.deepEqual(
  await rows(
    "SELECT TO_JSON('null'), TO_JSON('123'), TO_JSON('true'), TO_JSON('[1]'), TO_JSON(123), TO_JSON(TRUE), TO_JSON(NULL)",
  ),
  [['"null"', '"123"', '"true"', '"[1]"', "123", "true", null]],
);
assert.deepEqual(await rows("SELECT TO_JSON(TO_JSON(payload)) FROM V_EVENTS WHERE id=5"), [['"null"']]);
await assert.rejects(query("SELECT PARSE_JSON('{bad')"), /INVALID_VALUE_FOR_TYPE/);
await assert.rejects(query("SELECT PARSE_JSON('{\"a\":1,\"a\":2}')"), /INVALID_VALUE_FOR_TYPE/);
await assert.rejects(query("SELECT PARSE_JSON('{\"x\":{\"a\":1,\"a\":2}}')"), /INVALID_VALUE_FOR_TYPE/);
assert.deepEqual(await rows("SELECT TRY_PARSE_JSON('{\"a\":1,\"a\":2}') AS x"), [[null]]);

// Type resolution follows relations, aliases, derived tables, CTEs and views.
await run(
  "CREATE TABLE V_TEXT (id BIGINT, payload VARCHAR)",
  "INSERT INTO V_TEXT VALUES (1, 'null'), (2, '\"quoted\"'), (3, 'plain')",
);
assert.deepEqual(
  await rows("SELECT t.payload::VARCHAR FROM V_EVENTS e JOIN V_TEXT t ON e.id=t.id WHERE e.id=1"),
  [["null"]],
);
assert.deepEqual(
  await rows(
    "SELECT TO_JSON(t.payload), TO_JSON(e.payload) FROM V_TEXT t JOIN V_EVENTS e ON e.id=t.id WHERE e.id=1",
  ),
  [['"null"', '{"user":{"name":"Ada"},"items":[10,20]}']],
);
assert.deepEqual(
  await rows("SELECT k::VARCHAR FROM (SELECT payload:user.name AS k FROM V_EVENTS WHERE id=1) x"),
  [["Ada"]],
);
assert.deepEqual(
  await rows("SELECT payload::VARCHAR FROM (SELECT 'null' AS payload FROM V_EVENTS WHERE id=1) x"),
  [["null"]],
);
assert.deepEqual(
  await rows("WITH c AS (SELECT payload:user.name AS k FROM V_EVENTS WHERE id=1) SELECT k::VARCHAR FROM c"),
  [["Ada"]],
);
assert.deepEqual(
  await rows("SELECT TO_JSON(payload)::VARCHAR FROM V_EVENTS WHERE id=6"),
  [['"x"']],
);
await run(
  "CREATE VIEW V_JSON_TEXT AS SELECT TO_JSON(payload) AS txt FROM V_EVENTS WHERE id=6",
  "CREATE VIEW V_PAYLOAD_VIEW AS SELECT payload, payload:user.name AS name FROM V_EVENTS WHERE id=1",
  "CREATE VIEW V_DIRECT_TEXT AS SELECT payload::VARCHAR AS txt FROM V_EVENTS WHERE id=6",
);
assert.deepEqual(await rows("SELECT txt::VARCHAR FROM V_JSON_TEXT"), [['"x"']]);
assert.deepEqual(
  await rows("SELECT name::VARCHAR, payload:user.name::VARCHAR FROM V_PAYLOAD_VIEW"),
  [["Ada", "Ada"]],
);
assert.deepEqual(await rows("SELECT txt FROM V_DIRECT_TEXT"), [["x"]]);
await run(
  "CREATE TABLE V_CTAS AS SELECT payload, payload:user.name AS name, PARSE_JSON('{\"a\":1}') AS made, " +
    "TRY_PARSE_JSON('bad') AS maybe, TO_JSON(payload) AS txt, payload::VARCHAR AS raw_text FROM V_EVENTS WHERE id=1",
  "CREATE TABLE V_CTAS_TEXT AS SELECT TO_JSON(payload) AS txt FROM V_EVENTS WHERE id=6",
  "CREATE TABLE V_CTAS_CTE AS WITH c AS (SELECT payload:user.name AS k FROM V_EVENTS WHERE id=1) SELECT k FROM c",
);
const ctasTypes = Object.fromEntries(
  (await rows("DESCRIBE TABLE V_CTAS")).map((r) => [r[0], r[1]]),
);
assert.deepEqual(ctasTypes, {
  PAYLOAD: "VARIANT",
  NAME: "VARIANT",
  MADE: "VARIANT",
  MAYBE: "VARIANT",
  TXT: "VARCHAR",
  RAW_TEXT: "VARCHAR",
});
assert.deepEqual(
  await rows("SELECT name::VARCHAR, made:a::BIGINT, raw_text::VARCHAR FROM V_CTAS"),
  [["Ada", "1", '{"user":{"name":"Ada"},"items":[10,20]}']],
);
assert.deepEqual(
  Object.fromEntries((await rows("DESCRIBE TABLE V_CTAS_TEXT")).map((r) => [r[0], r[1]])),
  { TXT: "VARCHAR" },
);
assert.deepEqual(await rows("SELECT txt::VARCHAR FROM V_CTAS_TEXT"), [['"x"']]);
assert.deepEqual(
  Object.fromEntries((await rows("DESCRIBE TABLE V_CTAS_CTE")).map((r) => [r[0], r[1]])),
  { K: "VARIANT" },
);
assert.deepEqual(await rows("SELECT k::VARCHAR FROM V_CTAS_CTE"), [["Ada"]]);
await assert.rejects(
  query("CREATE TABLE V_CTAS_BAD AS SELECT 'bad'::VARIANT AS v FROM V_TEXT"),
  /INVALID_VALUE_FOR_TYPE/,
);
await assert.rejects(
  query("CREATE TABLE V_CTAS_BAD_OBJ AS SELECT '[]'::OBJECT AS v FROM V_TEXT"),
  /INVALID_VALUE_FOR_TYPE/,
);
await run("CREATE TABLE V_PARAM_BASE (id BIGINT)");
for (const sql of [
  "CREATE TABLE V_BAD_PARAM (payload VARIANT(1))",
  "CREATE TABLE V_BAD_PARAM (payload OBJECT(1))",
  "CREATE TABLE V_BAD_PARAM (payload ARRAY(3))",
  "ALTER TABLE V_PARAM_BASE ADD COLUMN payload VARIANT(1)",
  "ALTER TABLE V_PARAM_BASE ALTER COLUMN id SET DATA TYPE ARRAY(3)",
  "CREATE FUNCTION V_BAD_FN(x VARIANT(1)) RETURNS BIGINT AS '1'",
  "CREATE FUNCTION V_BAD_FN2(x BIGINT) RETURNS OBJECT(1) AS '1'",
  "CREATE MASKING POLICY V_BAD_MASK AS (v ARRAY(3)) RETURNS VARIANT -> v",
  "SELECT CAST(1 AS VARIANT(1))",
  "SELECT CAST('{}' AS OBJECT(1))",
  "SELECT CAST('[]' AS ARRAY(3))",
  "CREATE VIEW V_BAD_VIEW AS SELECT CAST(1 AS VARIANT(1)) AS v",
]) {
  await assert.rejects(query(sql), /SYNTAX_ERROR|FEATURE_NOT_SUPPORTED|INVALID_VALUE_FOR_TYPE/, sql);
}

// FLATTEN: TABLE(...) and correlated LATERAL, object and array, empty/scalar/NULL.
assert.deepEqual(
  await rows(
    "SELECT f.key, f.path, f.index, f.value, f.this FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{\"a\":1,\"b\":{\"c\":2}}'))) f ORDER BY f.key",
  ),
  [
    ["a", "['a']", null, "1", '{"a":1,"b":{"c":2}}'],
    ["b", "['b']", null, '{"c":2}', '{"a":1,"b":{"c":2}}'],
  ],
);
assert.deepEqual(
  await rows(
    "SELECT f.key, f.path, f.index, f.value, f.this FROM TABLE(FLATTEN(INPUT => PARSE_JSON('[10,20]'))) f ORDER BY f.index",
  ),
  [
    [null, "[0]", "0", "10", "[10,20]"],
    [null, "[1]", "1", "20", "[10,20]"],
  ],
);
assert.deepEqual(
  await rows(
    "SELECT f.value AS raw_value, f.value::VARCHAR AS text_value FROM TABLE(FLATTEN(INPUT => PARSE_JSON('[\"a\",\"b\"]'))) f ORDER BY f.index",
  ),
  [['"a"', "a"], ['"b"', "b"]],
);
for (const empty of ["[]", "{}", "1", '"x"', "null"]) {
  assert.deepEqual(
    await rows(`SELECT * FROM TABLE(FLATTEN(INPUT => PARSE_JSON('${empty}')))`),
    [],
    empty,
  );
}
await query(
  "CREATE VIEW V_EVENT_NAMES AS SELECT payload:user.name::VARCHAR AS name FROM V_EVENTS WHERE id=1",
);
assert.deepEqual(await rows("SELECT name FROM V_EVENT_NAMES"), [["Ada"]]);
assert.deepEqual(
  await rows("SELECT f.value FROM TABLE(FLATTEN(INPUT => PARSE_JSON('[1]'), MODE => 'ARRAY')) f"),
  [["1"]],
);
assert.deepEqual(
  await rows("SELECT f.value FROM TABLE(FLATTEN(INPUT => PARSE_JSON('[1]'), MODE => 'OBJECT')) f"),
  [],
);
await assert.rejects(
  query("SELECT * FROM TABLE(FLATTEN(INPUT => PARSE_JSON('[1]'), MODE => 'BAD'))"),
  /FEATURE_NOT_SUPPORTED|SYNTAX_ERROR/,
);
// Correlated FLATTEN wildcards expose source + six FLATTEN columns, never internal helpers.
const vFlatPayload = '{"user":{"name":"Ada"},"items":[10,20]}';
await run(
  "CREATE TABLE V_FLAT_SRC (id BIGINT, payload VARIANT)",
  `INSERT INTO V_FLAT_SRC VALUES (1, PARSE_JSON('${vFlatPayload}'))`,
);
assert.deepEqual(
  await rows(
    "SELECT * FROM V_FLAT_SRC e, LATERAL FLATTEN(INPUT => e.payload:items) f ORDER BY f.index",
  ),
  [
    ["1", vFlatPayload, "0", null, "[0]", "0", "10", "[10,20]"],
    ["1", vFlatPayload, "0", null, "[1]", "1", "20", "[10,20]"],
  ],
);
assert.deepEqual(
  await rows(
    "SELECT e.* FROM V_FLAT_SRC e, LATERAL FLATTEN(INPUT => e.payload:items) f ORDER BY f.index",
  ),
  [
    ["1", vFlatPayload],
    ["1", vFlatPayload],
  ],
);
assert.deepEqual(
  await rows(
    "SELECT f.* FROM V_FLAT_SRC e, LATERAL FLATTEN(INPUT => e.payload:items) f ORDER BY f.index",
  ),
  [
    ["0", null, "[0]", "0", "10", "[10,20]"],
    ["0", null, "[1]", "1", "20", "[10,20]"],
  ],
);
assert.deepEqual(
  await rows(
    "WITH c AS (SELECT id, payload FROM V_FLAT_SRC) " +
      "SELECT * FROM c, LATERAL FLATTEN(INPUT => c.payload:items) f ORDER BY f.index",
  ),
  [
    ["1", vFlatPayload, "0", null, "[0]", "0", "10", "[10,20]"],
    ["1", vFlatPayload, "0", null, "[1]", "1", "20", "[10,20]"],
  ],
);

// OBJECT / ARRAY / VARIANT write validation across INSERT, SELECT, UPDATE, MERGE.
await run(
  "CREATE TABLE V_TYPES (payload VARIANT, obj OBJECT, arr ARRAY)",
  "CREATE TABLE V_NOTNULL (payload VARIANT NOT NULL)",
  "CREATE TABLE V_SRC (s VARCHAR)",
  "INSERT INTO V_SRC VALUES ('{\"ok\":1}'), ('bad')",
);
await query(
  "INSERT INTO V_TYPES VALUES (PARSE_JSON('{\"a\":1}'), PARSE_JSON('{\"b\":2}'), PARSE_JSON('[1,2]'))",
);
assert.deepEqual(await rows("SELECT payload, obj, arr FROM V_TYPES"), [
  ['{"a":1}', '{"b":2}', "[1,2]"],
]);
await query("INSERT INTO V_TYPES (payload) VALUES (PARSE_JSON('null'))");
await query("TRUNCATE TABLE V_TYPES");
for (const bad of [
  "INSERT INTO V_TYPES (payload) VALUES ('abc')",
  "INSERT INTO V_TYPES (payload) VALUES ('{\"a\":1,\"a\":2}')",
  "INSERT INTO V_TYPES (payload) VALUES ('{\"x\":{\"a\":1,\"a\":2}}')",
  "INSERT INTO V_TYPES (obj) VALUES (PARSE_JSON('null'))",
  "INSERT INTO V_TYPES (obj) VALUES ('{\"ok\":1,\"ok\":2}')",
  "INSERT INTO V_TYPES (arr) VALUES (PARSE_JSON('{}'))",
  "INSERT INTO V_TYPES (payload) SELECT s FROM V_SRC",
  "INSERT OVERWRITE INTO V_TYPES (payload) SELECT s FROM V_SRC",
  "INSERT INTO V_NOTNULL (payload) VALUES (NULL)",
]) {
  await assert.rejects(query(bad), /INVALID_VALUE_FOR_TYPE|POLICY_VIOLATION/, bad);
}
assert.deepEqual(await rows("SELECT COUNT(*) FROM V_TYPES"), [["0"]]);
await query("INSERT INTO V_NOTNULL (payload) VALUES (PARSE_JSON('null'))");
assert.deepEqual(await rows("SELECT payload FROM V_NOTNULL"), [["null"]]);
await query("TRUNCATE TABLE V_TYPES");
await query(
  "INSERT INTO V_TYPES VALUES (PARSE_JSON('{\"t\":1}'), PARSE_JSON('{\"o\":1}'), PARSE_JSON('[1]'))",
);
await query("UPDATE V_TYPES SET payload = PARSE_JSON('{\"t\":2}') WHERE payload:t::BIGINT = 1");
assert.deepEqual(await rows("SELECT payload FROM V_TYPES"), [['{"t":2}']]);
for (const bad of [
  "UPDATE V_TYPES SET payload = 'bad'",
  "UPDATE V_TYPES SET obj = PARSE_JSON('null')",
]) {
  await assert.rejects(query(bad), /INVALID_VALUE_FOR_TYPE/, bad);
}
assert.deepEqual(await rows("SELECT payload, obj FROM V_TYPES"), [['{"t":2}', '{"o":1}']]);
await query("UPDATE V_TYPES SET payload = NULL");
assert.deepEqual(await rows("SELECT payload FROM V_TYPES"), [[null]]);
await run(
  "CREATE TABLE V_MERGE (id BIGINT, payload VARIANT, obj OBJECT)",
  "CREATE TABLE V_MERGE_SRC (id BIGINT, payload VARIANT, obj OBJECT)",
  "INSERT INTO V_MERGE VALUES (1, PARSE_JSON('{\"a\":1}'), PARSE_JSON('{\"b\":1}'))",
  "INSERT INTO V_MERGE_SRC VALUES (1, PARSE_JSON('{\"a\":2}'), PARSE_JSON('{\"b\":2}')), (2, PARSE_JSON('{\"a\":3}'), PARSE_JSON('{\"b\":3}'))",
);
const merge =
  "MERGE INTO V_MERGE t USING V_MERGE_SRC s ON t.id = s.id " +
  "WHEN MATCHED THEN UPDATE SET payload = s.payload, obj = s.obj " +
  "WHEN NOT MATCHED THEN INSERT (id, payload, obj) VALUES (s.id, s.payload, s.obj)";
await query(merge);
assert.deepEqual(await rows("SELECT id, payload, obj FROM V_MERGE ORDER BY id"), [
  ["1", '{"a":2}', '{"b":2}'],
  ["2", '{"a":3}', '{"b":3}'],
]);
await run(
  "CREATE TABLE V_BAD_SRC (id BIGINT, payload VARCHAR, obj VARCHAR)",
  "INSERT INTO V_BAD_SRC VALUES (1, 'bad', '{}')",
);
await assert.rejects(
  query(
    "MERGE INTO V_MERGE t USING V_BAD_SRC s ON t.id = s.id WHEN MATCHED THEN UPDATE SET payload = s.payload",
  ),
  /INVALID_VALUE_FOR_TYPE/,
);
assert.deepEqual(await rows("SELECT payload FROM V_MERGE WHERE id=1"), [['{"a":2}']]);

// COPY JSON into single VARIANT / OBJECT columns, STRIP_OUTER_ARRAY, column matching, ON_ERROR.
await put("vdata.json", '{"n":9007199254740993,"d":12345678901234567890.12345678901234567890}\n[1,2]\n"text"\nnull\n');
await run("CREATE TABLE V_COPY (payload VARIANT)");
assert.deepEqual(
  await rows("COPY INTO V_COPY FROM @ST/in FILES=('vdata.json') FILE_FORMAT=(TYPE=JSON)"),
  [["in/vdata.json", "LOADED", 4, 4, 0]],
);
assert.deepEqual(
  sorted(await rows("SELECT payload FROM V_COPY")),
  sorted([
    ['"text"'],
    ['{"n":9007199254740993,"d":12345678901234567890.12345678901234567890}'],
    ["[1,2]"],
    ["null"],
  ]),
);
await put("vstrip.json", '[{"a":1},null,[2]]');
await run("CREATE TABLE V_COPY_STRIP (payload VARIANT)");
assert.deepEqual(
  await rows(
    "COPY INTO V_COPY_STRIP FROM @ST/in FILES=('vstrip.json') FILE_FORMAT=(TYPE=JSON STRIP_OUTER_ARRAY=TRUE)",
  ),
  [["in/vstrip.json", "LOADED", 3, 3, 0]],
);
assert.deepEqual(
  sorted(await rows("SELECT payload FROM V_COPY_STRIP")),
  sorted([['{"a":1}'], ["[2]"], ["null"]]),
);
await put("vdup.json", '{"a":1,"a":2}\n{"ok":true}\n{"nested":{"x":1,"x":2}}\n');
await run("CREATE TABLE V_COPY_DUP (payload VARIANT)");
await assert.rejects(
  query("COPY INTO V_COPY_DUP FROM @ST/in FILES=('vdup.json') FILE_FORMAT=(TYPE=JSON)"),
  /INVALID_VALUE_FOR_TYPE/,
);
assert.deepEqual(
  await rows(
    "COPY INTO V_COPY_DUP FROM @ST/in FILES=('vdup.json') FILE_FORMAT=(TYPE=JSON) ON_ERROR=CONTINUE",
  ),
  [["in/vdup.json", "PARTIALLY_LOADED", 3, 1, 2]],
);
assert.deepEqual(await rows("SELECT payload FROM V_COPY_DUP"), [['{"ok":true}']]);
await put("vbad.json", 'not json\n{"ok":1}\n');
await run("CREATE TABLE V_COPY_BAD (payload VARIANT)");
assert.deepEqual(
  await rows(
    "COPY INTO V_COPY_BAD FROM @ST/in FILES=('vbad.json') FILE_FORMAT=(TYPE=JSON) ON_ERROR=CONTINUE",
  ),
  [["in/vbad.json", "PARTIALLY_LOADED", 2, 1, 1]],
);
await put("vobj.json", '{"ok":1}\nnull\n[]\n');
await run("CREATE TABLE V_COPY_OBJ (payload OBJECT)");
assert.deepEqual(
  await rows(
    "COPY INTO V_COPY_OBJ FROM @ST/in FILES=('vobj.json') FILE_FORMAT=(TYPE=JSON) ON_ERROR=CONTINUE",
  ),
  [["in/vobj.json", "PARTIALLY_LOADED", 3, 1, 2]],
);
assert.deepEqual(await rows("SELECT payload FROM V_COPY_OBJ"), [['{"ok":1}']]);
await put(
  "vcols.json",
  '{"ID":1,"PAYLOAD":{"a":1},"OBJ":{"b":2}}\n{"ID":2,"PAYLOAD":null}\n{"ID":3,"OBJ":null}\n',
);
await run("CREATE TABLE V_COPY_COLS (id BIGINT, payload VARIANT, obj OBJECT)");
assert.deepEqual(
  await rows(
    "COPY INTO V_COPY_COLS FROM @ST/in FILES=('vcols.json') FILE_FORMAT=(TYPE=JSON) " +
      "MATCH_BY_COLUMN_NAME=CASE_SENSITIVE ON_ERROR=CONTINUE",
  ),
  [["in/vcols.json", "PARTIALLY_LOADED", 3, 2, 1]],
);
assert.deepEqual(
  await rows(
    "SELECT id, payload, payload IS NULL, obj, obj IS NULL FROM V_COPY_COLS ORDER BY id",
  ),
  [
    ["1", '{"a":1}', false, '{"b":2}', false],
    ["2", "null", false, null, true],
  ],
);
await put(
  "vdupcols.json",
  '{"ID":1,"PAYLOAD":{"a":1}}\n' +
    '{"ID":2,"ID":3,"PAYLOAD":{"b":2}}\n' +
    '{"ID":4,"PAYLOAD":{"c":1},"PAYLOAD":{"d":2}}\n' +
    '{"ID":5,"PAYLOAD":{"a":1,"a":2}}\n' +
    '{"ID":6,"PAYLOAD":{"ok":6}}\n',
);
await run("CREATE TABLE V_COPY_DUPCOLS (id BIGINT, payload VARIANT)");
await assert.rejects(
  query(
    "COPY INTO V_COPY_DUPCOLS FROM @ST/in FILES=('vdupcols.json') " +
      "FILE_FORMAT=(TYPE=JSON) MATCH_BY_COLUMN_NAME=CASE_SENSITIVE",
  ),
  /INVALID_VALUE_FOR_TYPE/,
);
assert.deepEqual(
  await rows(
    "COPY INTO V_COPY_DUPCOLS FROM @ST/in FILES=('vdupcols.json') " +
      "FILE_FORMAT=(TYPE=JSON) MATCH_BY_COLUMN_NAME=CASE_SENSITIVE ON_ERROR=CONTINUE",
  ),
  [["in/vdupcols.json", "PARTIALLY_LOADED", 5, 2, 3]],
);
assert.deepEqual(
  await rows("SELECT id, payload FROM V_COPY_DUPCOLS ORDER BY id"),
  [
    ["1", '{"a":1}'],
    ["6", '{"ok":6}'],
  ],
);
console.log("OK", target, "VARIANT functions, paths, FLATTEN, writes and JSON COPY");

// Browser upload path uses the same INSERT VALUES validation.
const origin = "http://localhost:" + process.argv[2];
const operation = () => {
  const b = randomBytes(16);
  b.writeUIntBE(Date.now(), 0, 6);
  b[6] = 112;
  b[8] = 128;
  return b.toString("hex").replace(/^(.{8})(.{4})(.{4})(.{4})(.{12})$/, "$1-$2-$3-$4-$5");
};
const api = (route, body) =>
  fetch(origin + route, {
    method: "POST",
    headers: { authorization: "Bearer " + admin, "content-type": "application/json", origin },
    body: JSON.stringify(body),
  });
const objectId = async (table) => {
  const response = await api("/v1/sql", { sql: "DESCRIBE TABLE " + table });
  assert.equal(response.status, 200);
  await response.arrayBuffer();
  const id = response.headers.get("x-shirokuma-object-id");
  assert.match(id, /^[0-9a-f]{32}$/);
  return id;
};
const upload = (id, table, payload) =>
  api("/v1/uploads", {
    operation_id: operation(),
    object_id: id,
    table,
    columns: ["PAYLOAD"],
    rows: [[payload]],
  });
await run("CREATE TABLE V_UPLOAD (payload VARIANT)", "CREATE TABLE V_UPLOAD_OBJ (payload OBJECT)");
const uploadVariant = await objectId("V_UPLOAD");
const uploadObject = await objectId("V_UPLOAD_OBJ");
let rejected = await upload(uploadVariant, ["DEMO", "S", "V_UPLOAD"], "bad json");
assert.notEqual(rejected.status, 200);
assert.match(await rejected.text(), /INVALID_VALUE_FOR_TYPE/);
rejected = await upload(uploadObject, ["DEMO", "S", "V_UPLOAD_OBJ"], "null");
assert.notEqual(rejected.status, 200);
assert.match(await rejected.text(), /INVALID_VALUE_FOR_TYPE/);
rejected = await upload(uploadVariant, ["DEMO", "S", "V_UPLOAD"], '{"a":1,"a":2}');
assert.notEqual(rejected.status, 200);
assert.match(await rejected.text(), /INVALID_VALUE_FOR_TYPE/);
let accepted = await upload(
  uploadVariant,
  ["DEMO", "S", "V_UPLOAD"],
  '{"a":1,"n":9007199254740993}',
);
assert.equal(accepted.status, 200);
assert.equal((await accepted.json()).rows, 1);
accepted = await upload(uploadObject, ["DEMO", "S", "V_UPLOAD_OBJ"], '{"ok":true}');
assert.equal(accepted.status, 200);
assert.deepEqual(await rows("SELECT payload FROM V_UPLOAD"), [
  ['{"a":1,"n":9007199254740993}'],
]);
assert.deepEqual(await rows("SELECT payload FROM V_UPLOAD_OBJ"), [['{"ok":true}']]);
console.log("OK", target, "VARIANT browser upload validation and JSON precision");

// Masking and row access on VARIANT: paths, conditions, FLATTEN rows and THIS.
await run(
  "CREATE TABLE V_SECRET (id BIGINT, region VARCHAR, payload VARIANT)",
  "INSERT INTO V_SECRET VALUES " +
    "(1, 'JAPAN', PARSE_JSON('{\"user\":{\"name\":\"Ada\"},\"items\":[1,2,3],\"secret\":\"s1\"}')), " +
    "(2, 'APAC', PARSE_JSON('{\"user\":{\"name\":\"Other\"},\"items\":[9],\"secret\":\"s2\"}')), " +
    "(3, 'JAPAN', PARSE_JSON('{\"items\":[],\"secret\":\"s3\"}'))",
  "CREATE ROW ACCESS POLICY V_RAP AS (row_region VARCHAR) RETURNS BOOLEAN -> row_region = 'JAPAN'",
  "ALTER TABLE V_SECRET ADD ROW ACCESS POLICY V_RAP ON (region)",
  "CREATE MASKING POLICY V_MASK AS (val VARIANT) RETURNS VARIANT -> " +
    "CASE WHEN IS_ROLE_IN_SESSION('V_READER') THEN " +
    "CASE WHEN val:secret::VARCHAR = 's1' THEN PARSE_JSON('{\"masked\":true,\"items\":[7],\"secret\":\"hidden\"}') " +
    "ELSE PARSE_JSON('{\"masked\":true,\"items\":[8],\"secret\":\"hidden2\"}') END ELSE val END",
  "ALTER TABLE V_SECRET MODIFY COLUMN payload SET MASKING POLICY V_MASK",
  "CREATE ROLE V_READER",
  "CREATE USER V_READER_U EXTERNAL_ID=(ISSUER='https://variant.test' SUBJECT='reader') DEFAULT_ROLE=V_READER DEFAULT_SECONDARY_ROLES=()",
  "GRANT ROLE V_READER TO USER V_READER_U",
  "GRANT USAGE ON WAREHOUSE COPY_WH TO ROLE V_READER",
  "GRANT USAGE ON DATABASE DEMO TO ROLE V_READER",
  "GRANT USAGE ON SCHEMA DEMO.S TO ROLE V_READER",
  "GRANT SELECT ON TABLE V_SECRET TO ROLE V_READER",
);
assert.deepEqual(
  await rows(
    "SELECT id, payload:user.name::VARCHAR, payload:secret::VARCHAR FROM V_SECRET ORDER BY id",
  ),
  [["1", "Ada", "s1"], ["3", null, "s3"]],
);
assert.deepEqual(
  await rows(
    "SELECT e.id, f.index, f.value, f.this FROM V_SECRET e, LATERAL FLATTEN(INPUT => e.payload:items) f ORDER BY e.id, f.index",
  ),
  [
    ["1", "0", "1", "[1,2,3]"],
    ["1", "1", "2", "[1,2,3]"],
    ["1", "2", "3", "[1,2,3]"],
  ],
);
const restricted = await login("V_READER_U");
for (const sql of ["USE ROLE V_READER", "USE WAREHOUSE COPY_WH", "USE SCHEMA DEMO.S"]) {
  await query(sql, restricted);
}
assert.deepEqual(
  await rows(
    "SELECT id, payload:user.name::VARCHAR, payload:secret::VARCHAR FROM V_SECRET ORDER BY id",
    restricted,
  ),
  [["1", null, "hidden"], ["3", null, "hidden2"]],
);
assert.deepEqual(
  await rows(
    "SELECT e.id, f.index, f.value, f.this FROM V_SECRET e, LATERAL FLATTEN(INPUT => e.payload:items) f ORDER BY e.id, f.index",
    restricted,
  ),
  [
    ["1", "0", "7", "[7]"],
    ["3", "0", "8", "[8]"],
  ],
);
assert.deepEqual(
  await rows("SELECT id FROM V_SECRET WHERE payload:secret::VARCHAR = 's1'", restricted),
  [],
);
assert.deepEqual(
  await rows("SELECT id FROM V_SECRET WHERE payload:items[0]::BIGINT = 7", restricted),
  [["1"]],
);
console.log("OK", target, "VARIANT masking with paths, conditions, FLATTEN rows and THIS");

// CASE / COALESCE keep the common semi-structured type, including SQL NULL
// branches, nesting, BIGINT, CTAS and view output. Mixed VARCHAR stays VARCHAR.
await run(
  "CREATE TABLE V_CASE_NUM (id BIGINT, p VARIANT)",
  "INSERT INTO V_CASE_NUM VALUES (1, PARSE_JSON('10')), (2, PARSE_JSON('null')), (3, NULL)",
  "CREATE TABLE V_MIXED (id BIGINT, p VARIANT, s VARCHAR)",
  "INSERT INTO V_MIXED VALUES (1, PARSE_JSON('\"abc\"'), 'abc'), (2, PARSE_JSON('null'), 'null')",
  "CREATE TABLE V_CASE_CTAS AS SELECT CASE WHEN id=1 THEN payload ELSE NULL END AS c, " +
    "COALESCE(payload, payload) AS k FROM V_EVENTS WHERE id IN (1,5,6)",
  "CREATE TABLE V_MIXED_CTAS AS SELECT id, CASE WHEN id=1 THEN p ELSE s END AS mixed, " +
    "COALESCE(p, s) AS coalesced FROM V_MIXED",
  "CREATE VIEW V_CASE_VIEW AS SELECT id, CASE WHEN id=1 THEN payload ELSE NULL END AS c, " +
    "COALESCE(payload, payload) AS k FROM V_EVENTS WHERE id IN (1,5,6)",
  "CREATE VIEW V_CASE_VIEW2 AS SELECT id, c, k FROM V_CASE_VIEW",
  "CREATE TABLE V_CASE_VIEW_CTAS AS SELECT id, c::VARCHAR AS c, k::VARCHAR AS k FROM V_CASE_VIEW2",
);
const variantObject = '{"user":{"name":"Ada"},"items":[10,20]}';
assert.deepEqual(
  await rows(
    "SELECT CASE WHEN id=1 THEN payload ELSE payload END::VARCHAR, " +
      "COALESCE(payload, payload)::VARCHAR FROM V_EVENTS WHERE id IN (1,6) ORDER BY id",
  ),
  [
    [variantObject, variantObject],
    ["x", "x"],
  ],
);
assert.deepEqual(
  await rows(
    "SELECT CASE WHEN id=1 THEN payload ELSE NULL END::VARCHAR FROM V_EVENTS WHERE id IN (1,6) ORDER BY id",
  ),
  [[variantObject], [null]],
);
assert.deepEqual(
  await rows(
    "SELECT COALESCE(payload, NULL)::VARCHAR FROM V_EVENTS WHERE id IN (2,5,6) ORDER BY id",
  ),
  [[null], [null], ["x"]],
);
assert.deepEqual(
  await rows(
    "SELECT COALESCE(CASE WHEN id=1 THEN payload ELSE NULL END, payload)::VARCHAR " +
      "FROM V_EVENTS WHERE id IN (1,6) ORDER BY id",
  ),
  [[variantObject], ["x"]],
);
assert.deepEqual(
  await rows(
    "SELECT CASE WHEN id=1 THEN p ELSE p END::BIGINT, COALESCE(p, NULL)::BIGINT FROM V_CASE_NUM WHERE id=1",
  ),
  [["10", "10"]],
);
assert.deepEqual(
  await rows(
    "SELECT CASE WHEN id=1 THEN p ELSE p END::BIGINT, COALESCE(p, NULL)::BIGINT FROM V_CASE_NUM WHERE id=2",
  ),
  [[null, null]],
);
assert.deepEqual(
  Object.fromEntries((await rows("DESCRIBE TABLE V_CASE_CTAS")).map((r) => [r[0], r[1]])),
  { C: "VARIANT", K: "VARIANT" },
);
assert.deepEqual(
  sorted(await rows("SELECT c::VARCHAR, k::VARCHAR FROM V_CASE_CTAS")),
  sorted([
    [variantObject, variantObject],
    [null, null],
    [null, "x"],
  ]),
);
assert.deepEqual(
  Object.fromEntries((await rows("DESCRIBE TABLE V_MIXED_CTAS")).map((r) => [r[0], r[1]])),
  { ID: "BIGINT", MIXED: "VARCHAR", COALESCED: "VARCHAR" },
);
assert.deepEqual(
  await rows(
    "SELECT id, CASE WHEN id=1 THEN p ELSE s END::VARCHAR, COALESCE(p, s)::VARCHAR " +
      "FROM V_MIXED ORDER BY id",
  ),
  [
    ["1", '"abc"', '"abc"'],
    ["2", "null", "null"],
  ],
);
assert.deepEqual(
  await rows("SELECT id, c::VARCHAR, k::VARCHAR FROM V_CASE_VIEW ORDER BY id"),
  [
    ["1", variantObject, variantObject],
    ["5", null, null],
    ["6", null, "x"],
  ],
);
assert.deepEqual(
  await rows("SELECT id, c FROM V_CASE_VIEW_CTAS ORDER BY id"),
  [
    ["1", variantObject],
    ["5", null],
    ["6", null],
  ],
);
console.log("OK", target, "VARIANT CASE/COALESCE casts, CTAS and view output");

// Stream source columns use their declared logical types in SELECT and
// INSERT INTO ... SELECT, and the INSERT advances the stream offset.
await run(
  "CREATE TABLE V_STREAM_SRC (id BIGINT, p VARIANT)",
  "CREATE TABLE V_STREAM_DST (p VARCHAR)",
  "CREATE STREAM V_STREAM ON TABLE V_STREAM_SRC",
  "INSERT INTO V_STREAM_SRC VALUES (1, PARSE_JSON('\"abc\"')), (2, PARSE_JSON('null')), (3, PARSE_JSON('\"keep\"'))",
);
assert.deepEqual(
  await rows("SELECT id, p::VARCHAR FROM V_STREAM ORDER BY id"),
  [
    ["1", "abc"],
    ["2", null],
    ["3", "keep"],
  ],
);
assert.deepEqual(await rows("SELECT SYSTEM$STREAM_HAS_DATA('V_STREAM')"), [[true]]);
assert.deepEqual(await rows("INSERT INTO V_STREAM_DST SELECT p::VARCHAR FROM V_STREAM"), [["3"]]);
assert.deepEqual(await rows("SELECT SYSTEM$STREAM_HAS_DATA('V_STREAM')"), [[false]]);
assert.deepEqual(
  sorted(await rows("SELECT p FROM V_STREAM_DST")),
  sorted([["abc"], ["keep"], [null]]),
);
console.log("OK", target, "VARIANT stream source casts and offset advance");

// Policy argument casts use declared logical types for non-admin readers,
// while ordinary VARCHAR arguments keep their VARCHAR semantics.
await run(
  "CREATE TABLE V_POLICY_TYPES (id BIGINT, payload VARIANT, text VARCHAR)",
  "INSERT INTO V_POLICY_TYPES VALUES " +
    "(1, PARSE_JSON('\"abc\"'), 'abc'), " +
    "(2, PARSE_JSON('null'), 'null'), " +
    "(3, PARSE_JSON('\"keep\"'), 'keep'), " +
    "(4, NULL, 'abc')",
  "CREATE ROW ACCESS POLICY V_POLICY_RAP AS (val VARIANT) RETURNS BOOLEAN -> val::VARCHAR <> 'abc'",
  "ALTER TABLE V_POLICY_TYPES ADD ROW ACCESS POLICY V_POLICY_RAP ON (payload)",
  "CREATE TABLE V_POLICY_MASK (id BIGINT, payload VARIANT)",
  "INSERT INTO V_POLICY_MASK VALUES " +
    "(1, PARSE_JSON('\"abc\"')), (2, PARSE_JSON('null')), (3, PARSE_JSON('\"keep\"'))",
  "CREATE MASKING POLICY V_POLICY_MASK_P AS (val VARIANT) RETURNS VARIANT -> " +
    "CASE WHEN val::VARCHAR = 'abc' THEN PARSE_JSON('\"masked\"') ELSE val END",
  "ALTER TABLE V_POLICY_MASK MODIFY COLUMN payload SET MASKING POLICY V_POLICY_MASK_P",
  "CREATE TABLE V_POLICY_PLAIN (id BIGINT, text VARCHAR)",
  "INSERT INTO V_POLICY_PLAIN VALUES (1, 'abc'), (2, 'null'), (3, 'keep')",
  "CREATE ROW ACCESS POLICY V_POLICY_PLAIN_RAP AS (val VARCHAR) RETURNS BOOLEAN -> val::VARCHAR <> 'abc'",
  "ALTER TABLE V_POLICY_PLAIN ADD ROW ACCESS POLICY V_POLICY_PLAIN_RAP ON (text)",
  "CREATE TABLE V_POLICY_PLAIN_MASK (id BIGINT, text VARCHAR)",
  "INSERT INTO V_POLICY_PLAIN_MASK VALUES (1, 'abc'), (2, 'null'), (3, 'keep')",
  "CREATE MASKING POLICY V_POLICY_PLAIN_MASK_P AS (val VARCHAR) RETURNS VARCHAR -> " +
    "CASE WHEN val::VARCHAR = 'null' THEN '***' ELSE val END",
  "ALTER TABLE V_POLICY_PLAIN_MASK MODIFY COLUMN text SET MASKING POLICY V_POLICY_PLAIN_MASK_P",
  "GRANT SELECT ON TABLE V_POLICY_TYPES TO ROLE V_READER",
  "GRANT SELECT ON TABLE V_POLICY_MASK TO ROLE V_READER",
  "GRANT SELECT ON TABLE V_POLICY_PLAIN TO ROLE V_READER",
  "GRANT SELECT ON TABLE V_POLICY_PLAIN_MASK TO ROLE V_READER",
);
for (const token of [admin, restricted]) {
  assert.deepEqual(
    await rows("SELECT id, payload::VARCHAR, text FROM V_POLICY_TYPES ORDER BY id", token),
    [["3", "keep", "keep"]],
  );
  assert.deepEqual(
    await rows("SELECT id, payload, payload::VARCHAR FROM V_POLICY_MASK ORDER BY id", token),
    [
      ["1", '"masked"', "masked"],
      ["2", "null", null],
      ["3", '"keep"', "keep"],
    ],
  );
  assert.deepEqual(
    await rows("SELECT id, text::VARCHAR FROM V_POLICY_PLAIN ORDER BY id", token),
    [
      ["2", "null"],
      ["3", "keep"],
    ],
  );
  assert.deepEqual(
    await rows("SELECT id, text FROM V_POLICY_PLAIN_MASK ORDER BY id", token),
    [
      ["1", "abc"],
      ["2", "***"],
      ["3", "keep"],
    ],
  );
}
console.log("OK", target, "VARIANT policy arguments with declared types for non-admin readers");

// View row access, DML row checks (INSERT/UPDATE/DELETE, COPY, MERGE) and
// hidden-row updates keep the same declared logical types.
await run(
  "CREATE TABLE V_POLICY_BASE (id BIGINT, payload VARIANT)",
  "INSERT INTO V_POLICY_BASE VALUES " +
    "(1, PARSE_JSON('\"abc\"')), (2, PARSE_JSON('null')), (3, PARSE_JSON('\"keep\"'))",
  "CREATE VIEW V_POLICY_VIEW AS SELECT id, payload AS p FROM V_POLICY_BASE",
  "CREATE ROW ACCESS POLICY V_VIEW_RAP AS (val VARIANT) RETURNS BOOLEAN -> val::VARCHAR <> 'abc'",
  "ALTER VIEW V_POLICY_VIEW ADD ROW ACCESS POLICY V_VIEW_RAP ON (p)",
  "GRANT SELECT ON VIEW V_POLICY_VIEW TO ROLE V_READER",
  "CREATE TABLE V_POLICY_DML (id BIGINT, payload VARIANT)",
  "INSERT INTO V_POLICY_DML VALUES (1, PARSE_JSON('\"abc\"')), (2, PARSE_JSON('\"keep\"'))",
  "CREATE ROW ACCESS POLICY V_DML_RAP AS (val VARIANT) RETURNS BOOLEAN -> val::VARCHAR <> 'abc'",
  "ALTER TABLE V_POLICY_DML ADD ROW ACCESS POLICY V_DML_RAP ON (payload)",
  "CREATE TABLE V_POLICY_COPY (payload VARIANT)",
  "CREATE ROW ACCESS POLICY V_COPY_RAP AS (val VARIANT) RETURNS BOOLEAN -> val::VARCHAR <> 'abc'",
  "ALTER TABLE V_POLICY_COPY ADD ROW ACCESS POLICY V_COPY_RAP ON (payload)",
  "CREATE TABLE V_POLICY_MERGE (id BIGINT, payload VARIANT)",
  "CREATE ROW ACCESS POLICY V_MERGE_RAP AS (val VARIANT) RETURNS BOOLEAN -> val::VARCHAR <> 'abc'",
  "ALTER TABLE V_POLICY_MERGE ADD ROW ACCESS POLICY V_MERGE_RAP ON (payload)",
  "CREATE TABLE V_POLICY_MERGE_SRC (id BIGINT, payload VARIANT)",
  "GRANT SELECT ON TABLE V_POLICY_DML TO ROLE V_READER",
  "GRANT SELECT ON TABLE V_POLICY_COPY TO ROLE V_READER",
  "GRANT SELECT ON TABLE V_POLICY_MERGE TO ROLE V_READER",
);
for (const token of [admin, restricted]) {
  assert.deepEqual(
    await rows("SELECT id, p::VARCHAR FROM V_POLICY_VIEW ORDER BY id", token),
    [["3", "keep"]],
  );
}
assert.equal(Number((await rows("UPDATE V_POLICY_DML SET payload = payload::BIGINT WHERE id=1"))[0][0]), 0);
assert.equal(Number((await rows("UPDATE V_POLICY_DML SET payload = PARSE_JSON('\"changed\"') WHERE id=2"))[0][0]), 1);
assert.deepEqual(await rows("SELECT id, payload::VARCHAR FROM V_POLICY_DML ORDER BY id"), [
  ["2", "changed"],
]);
assert.equal(Number((await rows("DELETE FROM V_POLICY_DML WHERE id=1"))[0][0]), 0);
await assert.rejects(
  query("INSERT INTO V_POLICY_DML VALUES (3, PARSE_JSON('\"abc\"'))"),
  /POLICY_VIOLATION/,
);
await query("INSERT INTO V_POLICY_DML VALUES (3, PARSE_JSON('\"added\"'))");
assert.deepEqual(await rows("SELECT id, payload::VARCHAR FROM V_POLICY_DML ORDER BY id"), [
  ["2", "changed"],
  ["3", "added"],
]);
assert.equal(Number((await rows("DELETE FROM V_POLICY_DML WHERE id=2"))[0][0]), 1);
assert.deepEqual(await rows("SELECT id FROM V_POLICY_DML"), [["3"]]);

await put("vpolicybad.json", '"abc"\n');
await assert.rejects(
  query("COPY INTO V_POLICY_COPY FROM @ST/in FILES=('vpolicybad.json') FILE_FORMAT=(TYPE=JSON)"),
  /POLICY_VIOLATION/,
);
assert.deepEqual(await rows("SELECT * FROM V_POLICY_COPY"), []);
await put("vpolicyok.json", '"ok"\n');
const copied = await rows(
  "COPY INTO V_POLICY_COPY FROM @ST/in FILES=('vpolicyok.json') FILE_FORMAT=(TYPE=JSON)",
);
assert.equal(copied[0][1], "LOADED");
assert.deepEqual(await rows("SELECT payload::VARCHAR FROM V_POLICY_COPY"), [["ok"]]);

await query("INSERT INTO V_POLICY_MERGE_SRC VALUES (1, PARSE_JSON('\"abc\"'))");
await assert.rejects(
  query(
    "MERGE INTO V_POLICY_MERGE t USING V_POLICY_MERGE_SRC s ON t.id=s.id " +
      "WHEN NOT MATCHED THEN INSERT (id, payload) VALUES (s.id, s.payload)",
  ),
  /POLICY_VIOLATION/,
);
assert.deepEqual(await rows("SELECT id FROM V_POLICY_MERGE"), []);
await run(
  "TRUNCATE TABLE V_POLICY_MERGE_SRC",
  "INSERT INTO V_POLICY_MERGE_SRC VALUES (2, PARSE_JSON('\"ok\"'))",
);
await query(
  "MERGE INTO V_POLICY_MERGE t USING V_POLICY_MERGE_SRC s ON t.id=s.id " +
    "WHEN NOT MATCHED THEN INSERT (id, payload) VALUES (s.id, s.payload)",
);
assert.deepEqual(await rows("SELECT id, payload::VARCHAR FROM V_POLICY_MERGE ORDER BY id"), [
  ["2", "ok"],
]);
console.log("OK", target, "VARIANT view, COPY/MERGE/UPDATE policy enforcement and hidden rows");
