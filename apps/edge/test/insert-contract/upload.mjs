import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";

// A complete upload uses the public session, table description, write and history endpoints.
export async function checkUpload({ phase, dir, target, operationId, base, token, sql, post }) {
  const file = dir + "/upload-" + target + ".json";
  const table = ["INSERT_CONTRACT_DB", "S", "UPLOAD_TARGET"];
  const path = table.join(".");
  const headers = { authorization: "Bearer " + token, "content-type": "application/json", origin: base };
  const upload = data => post("/v1/uploads", data, headers);
  const describe = async () => {
    const r = await fetch(base + "/v1/sql", {
      method: "POST", headers, body: JSON.stringify({ sql: "DESCRIBE TABLE " + path }),
    });
    assert.ok(r.ok);
    await r.json();
    const id = r.headers.get("x-shirokuma-object-id");
    assert.match(id, /^[a-f0-9]{32}$/);
    return id;
  };
  const values = [[1, "O'Brien \\n '' 雪"], [2, "'); DROP TABLE unsafe; --"], [3, null]];
  if (phase === "stop") {
    await sql("CREATE TABLE " + path + " (id BIGINT, note VARCHAR)");
    const first = await describe();
    await sql("DROP TABLE " + path);
    await sql("CREATE TABLE " + path + " (id BIGINT, note VARCHAR)");
    const object_id = await describe();
    assert.notEqual(first, object_id);
    const body = { operation_id: operationId(), object_id, table, columns: ["ID", "NOTE"], rows: values.map(([id, note]) => [String(id), note]) };
    await assert.rejects(upload({ ...body, object_id: first }), /CATALOG_VERSION_CHANGED/);
    await sql("CREATE ROW ACCESS POLICY INSERT_CONTRACT_DB.S.UPLOAD_BOUND AS (v BIGINT) RETURNS BOOLEAN -> v < 10");
    await sql("ALTER TABLE " + path + " ADD ROW ACCESS POLICY INSERT_CONTRACT_DB.S.UPLOAD_BOUND ON (id)");
    await assert.rejects(upload({ ...body, operation_id: operationId(), rows: [["1", "ok"], ["10", "bad"]] }), /HTTP 4/);
    assert.deepEqual(await sql("SELECT id FROM " + path), []);
    writeFileSync(file, JSON.stringify(body));
  }
  const body = JSON.parse(readFileSync(file));
  const success = { operation_id: body.operation_id, object_id: body.object_id, rows: 3 };
  assert.deepEqual(await upload(body), success);
  assert.deepEqual(await upload(body), success);
  await assert.rejects(upload({ ...body, rows: [["1", "changed"]] }), /OPERATION_ID_CONFLICT/);
  assert.deepEqual(await sql("SELECT id, note FROM " + path + " ORDER BY id"), values);
  assert.equal((await sql("SHOW OPERATIONS ID = '" + body.operation_id + "'")).rows[0][2], "COMMITTED");
  const events = await sql("SELECT DISTINCT USER_NAME, ROUTE, EVENT_TYPE, OBJECT_NAME, QUERY_TEXT FROM " +
    "SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY WHERE OPERATION_ID = '" + body.operation_id + "' AND EXECUTION_STATUS = 'SUCCESS'");
  assert.deepEqual(events, [["ADMIN", "WEB", "UPLOAD", body.object_id, null]]);
  console.log("OK: " + target + " upload " + phase + ", object pin, row policy, value round-trip, audit and UUIDv7 replay");
}
