import assert from "node:assert/strict";

// Public SQL only. Read the same history again after both edges restart.
export async function checkAudit({ phase, target, sql, post, token }) {
  const usage = "SHIROKUMA.ACCOUNT_USAGE.";
  const receipt = " FROM " + usage + "QUERY_HISTORY WHERE QUERY_TAG='audit.receipt.1a06'";
  const state = await sql("SELECT EXECUTION_STATUS, ERROR_CODE, END_TIME IS NULL" + receipt);
  assert.deepEqual(state, phase === "stop" ? [["UNKNOWN", "AUDIT_RESULT_PENDING", true]] : [["SUCCESS", null, false]]);
  const [[eventId, queryId]] = await sql("SELECT EVENT_ID, QUERY_ID" + receipt);
  assert.ok(eventId);
  if (phase === "stop") {
    assert.equal(queryId, null);
    // 未確定の終了時刻は NULL。25時間前の受付が新しい結果を押しのけない。
    const [[recent]] = await sql("SELECT EVENT_ID FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY(RESULT_LIMIT => 1))");
    assert.notEqual(recent, eventId);
  }
  if (phase === "resume") {
    assert.ok(queryId && queryId !== eventId);
    assert.deepEqual(await sql("SELECT EVENT_ID" + receipt + " AND EXECUTION_STATUS='UNKNOWN'"), []);
  }
  console.log("OK: " + target + " recovered audit receipt " + phase + " " + state[0][0]);
  const adminTag = "audit.admin.1a06";
  const readerTag = "audit.reader.1a06";
  const history = "TABLE(INFORMATION_SCHEMA.QUERY_HISTORY(RESULT_LIMIT => 100))";
  const own = "SELECT DISTINCT USER_NAME FROM " + history;
  const visible = own + " WHERE QUERY_TAG = '" + adminTag + "'";
  const stored = () => sql("SELECT QUERY_ID,USER_NAME,ROLE_NAME,WAREHOUSE_NAME,ROUTE,EXECUTION_STATUS,QUERY_TEXT" +
    " FROM " + usage + "QUERY_HISTORY WHERE QUERY_TAG = '" + readerTag + "'");
  const marker = "DO_NOT_STORE_1A06";
  if (phase === "stop") {
    // tests/contracts/admin.test.ts has already rotated the administrator, opened their
    // session, then disabled and dropped them. History must survive both drop and restart.
    const logins = await sql("SELECT EVENT_TYPE,USER_NAME,ROUTE,EXECUTION_STATUS,ERROR_CODE FROM " +
      usage + "LOGIN_HISTORY WHERE ROUTE = 'WEB'");
    const recovered = logins.filter(([type]) => type === "ADMIN_RECOVERED");
    assert.equal(recovered.length, 1);
    const [, owner, , status] = recovered[0];
    assert.match(owner, /^RESCUE_/);
    assert.equal(status, "SUCCESS");
    assert.ok(logins.some(([type, user, , result]) => type === "LOGIN" && user === owner && result === "SUCCESS"));
    assert.ok(logins.some(([type, , , result]) => type === "SETUP" && result === "FAIL"));
    assert.ok(logins.some(([type, , , result, code]) =>
      type === "LOGIN" && result === "FAIL" && code === "REGISTRATION_PENDING"));
    console.log("OK: " + target + " WEB failed setup, admin recovery, successful and pending logins after drop/restart");
    await post("/v1/dev/users", { name: "AUDIT_READER", no_secondary_roles: true }, { authorization: "Bearer " + token });
    await sql("CREATE ROLE AUDIT_ROLE");
    await sql("GRANT USAGE ON WAREHOUSE INSERT_CONTRACT TO ROLE AUDIT_ROLE");
    await sql("GRANT ROLE AUDIT_ROLE TO USER AUDIT_READER");
    const reader = await post("/v1/sessions", { user: "AUDIT_READER" }, { "x-shirokuma-client": "CLI" });
    const limited = (sql) => post("/v1/sql", { sql }, {
      authorization: "Bearer " + reader.token, "x-shirokuma-client": "CLI",
    });
    await limited("USE ROLE AUDIT_ROLE");
    await limited("USE WAREHOUSE INSERT_CONTRACT");
    await sql("ALTER SESSION SET QUERY_TAG = '" + adminTag + "'");
    await sql("SELECT 1 AS ADMIN_MARKER");
    await sql("ALTER SESSION UNSET QUERY_TAG");
    await limited("ALTER SESSION SET QUERY_TAG = '" + readerTag + "'");
    await limited("SELECT '" + marker + "' AS AUDIT_MARKER /* " + marker + " */");
    await assert.rejects(limited("CREATE STAGE bad CREDENTIALS = (AWS_SECRET_KEY = '" + marker + "')"));
    await limited("ALTER SESSION UNSET QUERY_TAG");
    for (const view of ["QUERY_HISTORY", "LOGIN_HISTORY", "GRANTS_TO_ROLES", "GRANTS_TO_USERS"]) {
      await assert.rejects(limited("SELECT * FROM " + usage + view), /OBJECT_NOT_FOUND/);
    }
    assert.deepEqual(await limited(own), [["AUDIT_READER"]]);
    const byUser = "SELECT DISTINCT USER_NAME FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY_BY_USER(USER_NAME => 'ADMIN'))";
    const byWarehouse = "SELECT DISTINCT WAREHOUSE_NAME FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY_BY_WAREHOUSE(WAREHOUSE_NAME => 'INSERT_CONTRACT'))";
    assert.deepEqual(await limited(byUser), []);
    assert.deepEqual(await limited(byWarehouse), [["INSERT_CONTRACT"]]);
    assert.deepEqual(await limited(visible), []);
    await sql("GRANT MONITOR ON WAREHOUSE INSERT_CONTRACT TO ROLE AUDIT_ROLE");
    assert.deepEqual(await limited(visible), [["ADMIN"]]);
    assert.deepEqual(await limited(byUser), [["ADMIN"]]);
    // 同じウェアハウスを選択していた管理者の制御文まで見えない。
    assert.deepEqual(await limited("SELECT GRANTEE_NAME FROM " + history + " WHERE EVENT_TYPE='GRANT_ROLE'"), []);
    await assert.rejects(limited("SELECT * FROM " + usage + "QUERY_HISTORY"), /OBJECT_NOT_FOUND/);
    await sql("REVOKE MONITOR ON WAREHOUSE INSERT_CONTRACT FROM ROLE AUDIT_ROLE");
    assert.deepEqual(await limited(visible), []);
    assert.deepEqual(await limited(byUser), []);
    await sql("REVOKE ROLE AUDIT_ROLE FROM USER AUDIT_READER");
  }

  const rows = await stored();
  assert.equal(JSON.stringify(rows).includes(marker), false, "credential, literal or comment found in stored history");
  const success = rows.filter(r => r[6]?.includes("AUDIT_MARKER"));
  assert.equal(success.length, 1);
  assert.ok(success[0][0]);
  assert.deepEqual(success[0].slice(1, 6), ["AUDIT_READER", "AUDIT_ROLE", "INSERT_CONTRACT", "CLI", "SUCCESS"]);
  assert.equal(rows.filter(r => r[5] === "FAIL").length, 1);
  assert.deepEqual(await sql("SELECT ROUTE, EXECUTION_STATUS FROM " + usage + "LOGIN_HISTORY WHERE USER_NAME='AUDIT_READER'"),
    [["CLI", "SUCCESS"]]);
  assert.deepEqual(await sql("SELECT EVENT_TYPE FROM " + usage + "GRANTS_TO_ROLES WHERE GRANTEE_NAME='AUDIT_ROLE'" +
    " AND PRIVILEGE='MONITOR' AND OBJECT_NAME='INSERT_CONTRACT' ORDER BY EVENT_TYPE"), [["GRANT_ROLE"], ["REVOKE_ROLE"]]);
  assert.deepEqual(await sql("SELECT EVENT_TYPE FROM " + usage + "GRANTS_TO_USERS WHERE GRANTEE_NAME='AUDIT_READER'" +
    " AND OBJECT_NAME='AUDIT_ROLE' ORDER BY EVENT_TYPE"), [["GRANT_USER"], ["REVOKE_USER"]]);
  console.log("OK: " + target + " audit " + phase + " login, query tags, credential redaction and GRANT/REVOKE" +
    (phase === "stop" ? ", ACCOUNT_USAGE denial and MONITOR visibility/revocation" : " after restart"));
}
