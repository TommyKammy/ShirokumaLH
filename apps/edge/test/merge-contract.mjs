// LH_TEST=merge bash scripts/gc-contracts.sh
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { randomBytes } from "node:crypto";
import { tableFromIPC } from "apache-arrow";

const [port, target] = process.argv.slice(2);
const origin = "http://localhost:" + port;
function operation() {
  const b = randomBytes(16);
  b.writeUIntBE(Date.now(), 0, 6);
  b[6] = 112;
  b[8] = 128;
  return b.toString("hex").replace(/^(.{8})(.{4})(.{4})(.{4})(.{12})$/, "$1-$2-$3-$4-$5");
}
async function post(path, body, token) {
  const r = await fetch(origin + path, {
    method: "POST",
    headers: { origin, "content-type": "application/json", ...(token && { authorization: "Bearer " + token }) },
    body: JSON.stringify(body),
  });
  if (!r.ok) {
    const err = await r.json();
    throw Error(err.code + " " + err.message + " " + body.sql);
  }
  return r;
}
async function login(user) {
  const { token } = await (await post("/v1/sessions", { user })).json();
  return async (sql, operation_id) => {
    const r = await post("/v1/sql", { sql, operation_id }, token);
    if (r.headers.get("content-type")?.includes("application/json")) return (await r.json()).rows;
    const t = tableFromIPC(new Uint8Array(await r.arrayBuffer()));
    if (operation_id) assert.equal(r.headers.get("x-shirokuma-operation-id"), operation_id);
    if (sql.startsWith("MERGE"))
      assert.deepEqual(
        t.schema.fields.map((f) => f.name),
        ["number of rows inserted", "number of rows updated", "number of rows deleted"],
      );
    const rows = Array.from({ length: t.numRows }, (_, i) =>
      t.schema.fields.map((_, j) => {
        const v = t.getChildAt(j).get(i);
        return typeof v === "bigint" ? Number(v) : v;
      }),
    );
    Object.defineProperty(rows, "query", { value: r.headers.get("x-shirokuma-query-id") });
    return rows;
  };
}
let beforePrepare,
  lose,
  sent = 0,
  proved = 0;
const proxy = createServer(async (req, res) => {
  const chunks = [];
  for await (const data of req) chunks.push(data);
  const body = Buffer.concat(chunks);
  const msg = req.url.endsWith("/insert") ? JSON.parse(body) : {};
  if (msg.stage === "prepare" && beforePrepare) {
    const next = beforePrepare;
    beforePrepare = undefined;
    await next();
  }
  const r = await fetch("http://127.0.0.1:18280" + req.url, {
    method: req.method,
    headers: { "content-type": req.headers["content-type"] ?? "application/json" },
    body: body.length ? body : undefined,
  });
  const data = new Uint8Array(await r.arrayBuffer());
  if (msg.stage === "send") {
    sent++;
    if (lose === msg.statement) {
      assert.equal(JSON.parse(new TextDecoder().decode(data)).kind, "committed");
      lose = undefined;
      res.writeHead(503).end();
      return;
    }
  }
  if (req.url.endsWith("/reconcile")) proved++;
  res.writeHead(r.status, { "content-type": r.headers.get("content-type") ?? "application/json" }).end(data);
});
await new Promise((resolve) => proxy.listen(18281, "127.0.0.1", resolve));
try {
  const admin = await login("ADMIN");
  const run = async (...commands) => {
    for (const q of commands) await admin(q);
  };
  await run(
    "USE ROLE ACCOUNTADMIN",
    "USE SECONDARY ROLES NONE",
    "CREATE WAREHOUSE W",
    "USE WAREHOUSE W",
    "CREATE DATABASE D",
    "CREATE SCHEMA D.S",
    "USE SCHEMA D.S",
    "CREATE TABLE T (id BIGINT NOT NULL, area VARCHAR, email VARCHAR, amount BIGINT)",
    "CREATE TABLE SRC (id BIGINT, email VARCHAR, amount BIGINT)",
    "CREATE TABLE DST (id BIGINT, email VARCHAR)",
    "INSERT INTO T VALUES(1,'east','secret1',10),(2,'west','secret2',20),(3,'east','secret3',30),(4,'east','secret4',40)",
    "INSERT INTO SRC VALUES(1,'a',11),(3,'c',33),(4,'d',44),(5,'e',55)",
    "CREATE ROW ACCESS POLICY RAP AS (v VARCHAR) RETURNS BOOLEAN -> CURRENT_ROLE()='ACCOUNTADMIN' OR v='east'",
    "CREATE MASKING POLICY MASKED AS (v VARCHAR) RETURNS VARCHAR -> CASE WHEN CURRENT_ROLE()='ACCOUNTADMIN' THEN v ELSE '***' END",
    "ALTER TABLE T ADD ROW ACCESS POLICY RAP ON (area)",
    "ALTER TABLE T MODIFY COLUMN email SET MASKING POLICY MASKED",
    "ALTER TABLE SRC MODIFY COLUMN email SET MASKING POLICY MASKED",
    "CREATE ROLE WRITER",
    "CREATE USER U EXTERNAL_ID=(ISSUER='https://merge.test' SUBJECT='user') DEFAULT_ROLE=WRITER DEFAULT_SECONDARY_ROLES=()",
    "GRANT ROLE WRITER TO USER U",
    ...[
      "USAGE ON WAREHOUSE W",
      "USAGE ON DATABASE D",
      "USAGE ON SCHEMA D.S",
      "SELECT ON TABLE T",
      "INSERT ON TABLE T",
      "SELECT ON TABLE SRC",
      "UPDATE ON TABLE T",
      "INSERT ON TABLE DST",
    ].map((g) => "GRANT " + g + " TO ROLE WRITER"),
  );
  const sql = await login("U");
  await sql("USE WAREHOUSE W");
  await sql("USE SCHEMA D.S");
  const merge =
    "MERGE INTO t AS a USING src AS b ON a.id=b.id AND a.email='***' " +
    "WHEN MATCHED AND b.id=3 THEN DELETE " +
    "WHEN MATCHED AND b.id=4 THEN UPDATE SET email=a.email " +
    "WHEN MATCHED THEN UPDATE SET a.amount=a.amount+b.amount " +
    "WHEN NOT MATCHED THEN INSERT (id,area,email,amount) VALUES(b.id,'east',b.email,b.amount)";
  const denied = /INSUFFICIENT_PRIVILEGES|OBJECT_NOT_FOUND/;
  await assert.rejects(sql(merge), denied);
  await admin("GRANT DELETE ON TABLE T TO ROLE WRITER");
  const op = operation();
  const result = await sql(merge, op);
  assert.deepEqual(result, [[1, 2, 1]]);
  assert.ok(result.query);
  const read = "SELECT * FROM T ORDER BY ID";
  const expected = [
    [1, "east", "secret1", 21],
    [2, "west", "secret2", 20],
    [4, "east", "***", 40],
    [5, "east", "***", 55],
  ];
  assert.deepEqual(await admin(read), expected);
  assert.deepEqual(await admin("SELECT id FROM T BEFORE(STATEMENT => '" + result.query + "') ORDER BY id"), [
    [1],
    [2],
    [3],
    [4],
  ]);
  assert.deepEqual(await sql(merge, op), result);
  await assert.rejects(sql(merge.replace("=3", "=33"), op), /OPERATION_ID_CONFLICT/);
  for (const permission of [
    "DELETE ON TABLE T",
    "INSERT ON TABLE T",
    "UPDATE ON TABLE T",
    "SELECT ON TABLE T",
    "SELECT ON TABLE SRC",
  ]) {
    await admin("REVOKE " + permission + " FROM ROLE WRITER");
    for (const id of [op, operation()]) await assert.rejects(sql(merge, id), denied);
    await admin("GRANT " + permission + " TO ROLE WRITER");
  }
  assert.deepEqual(await admin(read), expected);
  console.log("OK", target, "MERGE ordered actions, raw and masked values, hidden rows, Time Travel, grants, replay");
  await assert.rejects(sql("INSERT OVERWRITE INTO T SELECT * FROM T"), /FEATURE_NOT_SUPPORTED/);
  await assert.rejects(admin("INSERT OVERWRITE INTO T SELECT * FROM T"), /FEATURE_NOT_SUPPORTED/);
  await assert.rejects(
    sql("MERGE INTO T USING SRC ON T.ID=SRC.ID WHEN MATCHED THEN UPDATE SET area='west'"),
    /POLICY_VIOLATION/,
  );
  await assert.rejects(
    sql(
      "MERGE INTO T USING SRC ON T.ID=SRC.ID WHEN MATCHED THEN DELETE WHEN NOT MATCHED THEN INSERT VALUES(7,'west','x',0)",
    ),
    /POLICY_VIOLATION/,
  );
  assert.deepEqual(await admin(read), expected);
  const none = "MERGE INTO T USING SRC ON T.ID=SRC.ID WHEN MATCHED AND SRC.ID=99 THEN DELETE";
  const noOp = operation();
  assert.deepEqual(await sql(none, noOp), [[0, 0, 0]]);
  assert.deepEqual(await sql(none, noOp), [[0, 0, 0]]);
  console.log("OK", target, "policy rejection, rollback, zero-row replay path");
  const overwrite = "INSERT OVERWRITE INTO DST SELECT id,email FROM SRC";
  await assert.rejects(sql(overwrite), denied);
  await admin("GRANT DELETE ON TABLE DST TO ROLE WRITER");
  assert.deepEqual(await sql("INSERT OVERWRITE INTO DST VALUES (0,'old')"), [[1]]);
  const over = operation();
  assert.deepEqual(await sql(overwrite, over), [[4]]);
  assert.deepEqual(await admin("SELECT * FROM DST ORDER BY id"), [
    [1, "***"],
    [3, "***"],
    [4, "***"],
    [5, "***"],
  ]);
  await admin("INSERT INTO DST VALUES (6,'later')");
  assert.deepEqual(await sql(overwrite, over), [[4]]);
  assert.deepEqual(await admin("SELECT COUNT(*) FROM DST"), [[5]]);
  assert.deepEqual(await sql(overwrite + " WHERE FALSE"), [[0]]);
  assert.deepEqual(await admin("SELECT COUNT(*) FROM DST"), [[0]]);
  console.log("OK", target, "INSERT OVERWRITE grants, VALUES, masked SELECT, replay and empty overwrite");

  for (const [kind, q, counts] of [
    ["INSERT OVERWRITE", overwrite, [[4]]],
    [
      "MERGE",
      "MERGE INTO T USING (SELECT 1 AS id) S ON T.ID=S.ID WHEN MATCHED THEN UPDATE SET amount=T.amount+1",
      [[0, 1, 0]],
    ],
  ]) {
    const id = operation(),
      before = sent,
      checks = proved;
    lose = kind;
    await assert.rejects(sql(q, id), /OPERATION_OUTCOME_UNKNOWN/);
    assert.deepEqual(await sql(q, id), counts);
    assert.deepEqual(await sql(q, id), counts);
    assert.equal(sent, before + 1);
    assert.equal(proved, checks + 1);
  }
  assert.deepEqual(await admin("SELECT amount FROM T WHERE ID=1"), [[22]]);
  assert.deepEqual(await admin("SELECT COUNT(*) FROM DST"), [[4]]);
  console.log("OK", target, "MERGE and OVERWRITE recovered lost commit acknowledgments without resending");

  // A target row filtered by the policy must not match, even if its key is present in the source.
  const hidden = "MERGE INTO T t USING (SELECT 2 AS id) s ON t.id=s.id WHEN MATCHED THEN DELETE";
  assert.deepEqual(await sql(hidden), [[0, 0, 0]]);
  assert.deepEqual(await admin("SELECT email FROM T WHERE ID=2"), [["secret2"]]);
  await run(
    "CREATE TABLE M (id BIGINT)",
    "INSERT INTO M VALUES(1)",
    "CREATE ROW ACCESS POLICY MAP AS (v BIGINT) RETURNS BOOLEAN -> EXISTS (SELECT 1 FROM D.S.M m WHERE m.id=v)",
    "ALTER TABLE T DROP ROW ACCESS POLICY RAP",
    "ALTER TABLE T ADD ROW ACCESS POLICY MAP ON (id)",
  );
  beforePrepare = () => admin("DELETE FROM M");
  await assert.rejects(
    sql("MERGE INTO T USING SRC ON T.ID=SRC.ID WHEN MATCHED THEN DELETE"),
    /COMMIT_CONFLICT|CATALOG_VERSION_CHANGED/,
  );
  await admin("ALTER TABLE T DROP ROW ACCESS POLICY MAP");
  assert.deepEqual(await admin("SELECT amount FROM T WHERE ID=1"), [[22]]);
  console.log("OK", target, "invisible matching key and concurrent policy mapping change");
  // Target version must be rechecked after admission, before any overwrite.
  beforePrepare = () => admin("INSERT INTO DST VALUES(8,'newer')");
  await assert.rejects(sql(overwrite, operation()), /CATALOG_VERSION_CHANGED|COMMIT_CONFLICT/);
  assert.deepEqual(await admin("SELECT email FROM DST WHERE id=8"), [["newer"]]);
  for (const permission of ["INSERT ON TABLE DST", "DELETE ON TABLE DST", "SELECT ON TABLE SRC"]) {
    await admin("REVOKE " + permission + " FROM ROLE WRITER");
    await assert.rejects(sql(overwrite, over), denied);
    await admin("GRANT " + permission + " TO ROLE WRITER");
  }
  await run("CREATE TABLE EMPTY_T (id BIGINT)", "CREATE VIEW SOURCE_VIEW AS SELECT id FROM SRC");
  const initial = "MERGE INTO EMPTY_T t USING SOURCE_VIEW s ON t.id=s.id WHEN NOT MATCHED THEN INSERT VALUES(s.id)";
  assert.deepEqual(await admin(initial), [[4, 0, 0]]);
  assert.deepEqual(await admin(initial), [[0, 0, 0]]);
  assert.deepEqual(await admin("SELECT id FROM EMPTY_T ORDER BY id"), [[1], [3], [4], [5]]);
  console.log("OK", target, "concurrent overwrite fence, replay privileges, first MERGE from view");
} finally {
  proxy.close();
}
