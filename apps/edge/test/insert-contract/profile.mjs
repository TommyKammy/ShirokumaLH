import assert from "node:assert/strict";

const protectedError = "An error occurred while evaluating a protected object.";

function checkNodes(text, planOnly, owner) {
  const { nodes } = JSON.parse(text);
  assert.ok(Array.isArray(nodes) && nodes.length > 0);
  assert.ok(nodes.some(n => n.op === "Protected"), "missing protection boundary");
  const expanded = nodes.some((n, i) => n.op === "Protected" && nodes[i + 1]?.depth > n.depth);
  assert.equal(expanded, owner, "visibility of operators inside protected subtree");
  for (const node of nodes) {
    assert.equal(typeof node.op, "string");
    assert.ok(Number.isInteger(node.depth) && node.depth >= 0);
    if (planOnly) assert.ok(!("rows" in node) && !("bytes" in node), "saved plan contains execution metrics");
  }
  assert.doesNotMatch(text, /PF_|private-cast|private-mask|INSERT_CONTRACT|select\s/i);
}

// Run during probe.mjs "stop", after checkAudit. Four independent identities. All roles
// have USAGE; MONITOR grants history access, never ownership of a protection boundary.
export async function checkProfile({ sql, post, token, target }) {
  const schema = "INSERT_CONTRACT_DB.S";
  const source = schema + ".PF_SOURCE";
  const view = schema + ".PF_READ";
  const broken = schema + ".PF_BAD";
  const tag = "profile.nested.1a06";
  const history = "SELECT PROFILE, BYTES_SCANNED, ERROR_CODE, ERROR_MESSAGE, QUERY_PLAN " +
    "FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY(RESULT_LIMIT => 100)) WHERE QUERY_TAG = '" + tag + "'";
  const runAs = async role => {
    const session = await post("/v1/sessions", { user: role + "_USER" });
    const run = sql => post("/v1/sql", { sql }, { authorization: "Bearer " + session.token });
    await run("USE ROLE " + role);
    await run("USE WAREHOUSE INSERT_CONTRACT");
    return run;
  };

  for (const role of ["PF_VIEW", "PF_MASK", "PF_ROW", "PF_RUN", "PF_MON", "PF_PART", "PF_FULL"]) {
    await sql("CREATE ROLE " + role);
    await sql("GRANT USAGE ON DATABASE INSERT_CONTRACT_DB TO ROLE " + role);
    await sql("GRANT USAGE ON SCHEMA " + schema + " TO ROLE " + role);
    if (["PF_VIEW", "PF_MASK", "PF_ROW"].includes(role)) continue;
    const name = role + "_USER";
    await post("/v1/dev/users", { name, no_secondary_roles: true }, { authorization: "Bearer " + token });
    await sql("GRANT ROLE " + role + " TO USER " + name);
    await sql("GRANT USAGE ON WAREHOUSE INSERT_CONTRACT TO ROLE " + role);
    if (role !== "PF_RUN") await sql("GRANT MONITOR ON WAREHOUSE INSERT_CONTRACT TO ROLE " + role);
  }

  // ACCOUNTADMIN owns the table, PF_VIEW owns the outer Secure Views, PF_MASK and
  // PF_ROW own the inner policies. PF_PART owns both policies but not the outer view.
  await sql("CREATE TABLE " + source + " (id BIGINT, payload VARCHAR, raw_value VARCHAR)");
  await sql("INSERT INTO " + source + " VALUES (1, 'private-mask', 'private-cast'), (2, 'other', '12')");
  await sql("CREATE ROW ACCESS POLICY " + schema + ".PF_VISIBLE AS (n BIGINT) RETURNS BOOLEAN -> n = 1");
  await sql("CREATE MASKING POLICY " + schema + ".PF_REDACT AS (v VARCHAR) RETURNS VARCHAR -> " +
    "CASE WHEN v IS NULL THEN NULL ELSE 'masked' END");
  await sql("GRANT OWNERSHIP ON ROW ACCESS POLICY " + schema + ".PF_VISIBLE TO ROLE PF_ROW");
  await sql("GRANT OWNERSHIP ON MASKING POLICY " + schema + ".PF_REDACT TO ROLE PF_MASK");
  await sql("ALTER TABLE " + source + " ADD ROW ACCESS POLICY " + schema + ".PF_VISIBLE ON (id)");
  await sql("ALTER TABLE " + source + " MODIFY COLUMN payload SET MASKING POLICY " + schema + ".PF_REDACT");
  await sql("GRANT SELECT ON TABLE " + source + " TO ROLE PF_VIEW");
  await sql("CREATE SECURE VIEW " + view + " AS SELECT id, payload FROM " + source);
  await sql("CREATE SECURE VIEW " + broken + " AS SELECT CAST(raw_value AS BIGINT) AS n, payload FROM " + source);
  for (const name of [view, broken]) {
    await sql("GRANT OWNERSHIP ON VIEW " + name + " TO ROLE PF_VIEW");
    for (const role of ["PF_RUN", "PF_MON", "PF_PART"]) {
      await sql("GRANT SELECT ON VIEW " + name + " TO ROLE " + role);
    }
  }
  for (const role of ["PF_PART", "PF_FULL"]) {
    await sql("GRANT ROLE PF_MASK TO ROLE " + role);
    await sql("GRANT ROLE PF_ROW TO ROLE " + role);
  }
  await sql("GRANT ROLE PF_VIEW TO ROLE PF_FULL");

  const failure = "SELECT n, payload FROM " + broken;
  const liveError = async (run, owner) => {
    await assert.rejects(run(failure), error => {
      assert.equal(error.message.includes(protectedError), !owner, "live error visibility");
      if (!owner) assert.doesNotMatch(error.message, /private-cast|PF_SOURCE|PF_REDACT|PF_VISIBLE/i);
      return true;
    });
  };

  const run = await runAs("PF_RUN");
  await run("ALTER SESSION SET QUERY_TAG = '" + tag + "'");
  assert.deepEqual(await run("SELECT id, payload FROM " + view), [[1, "masked"]]);
  await liveError(run, false);

  const verify = async (reader, owner) => {
    const rows = await reader(history);
    assert.equal(rows.length, 2);
    assert.doesNotMatch(JSON.stringify(rows), /private-cast|private-mask|PF_SOURCE|PF_BAD|PF_REDACT|PF_VISIBLE/i);
    const [profile, bytes, , message, plan] = rows.find(r => r[2] === null);
    assert.equal(message, null);
    checkNodes(profile, false, owner);
    checkNodes(plan, true, owner);
    if (owner) assert.ok(Number.isSafeInteger(bytes) && bytes >= 0);
    else assert.equal(bytes, null);
    const [, , errorCode, errorMessage] = rows.find(r => r[2] !== null);
    assert.match(errorCode, /^[A-Z][A-Z0-9_]*$/);
    assert.equal(errorMessage, owner ? "Protected query failed." : protectedError);
  };

  // A new session excludes the history requests themselves from the tagged events.
  for (const role of ["PF_RUN", "PF_MON", "PF_PART", "PF_FULL"]) {
    const reader = await runAs(role);
    await verify(reader, role === "PF_FULL");
    await liveError(reader, role === "PF_FULL");
    if (role === "PF_FULL") {
      await sql("REVOKE ROLE PF_VIEW FROM ROLE PF_FULL");
      await verify(reader, false);
      await sql("GRANT ROLE PF_VIEW TO ROLE PF_FULL");
      await verify(reader, true);
      for (const name of [view, broken]) {
        await sql("GRANT OWNERSHIP ON VIEW " + name + " TO ROLE ACCOUNTADMIN COPY CURRENT GRANTS");
      }
      await verify(reader, false);
    }
  }
  // Preserve direct table pins beside a protected view. A second hidden scan
  // prevents reporting the visible table's byte count as a complete total.
  const direct = schema + ".PF_DIRECT";
  await sql("CREATE TABLE " + direct + " (id BIGINT)");
  await sql("INSERT INTO " + direct + " VALUES (1)");
  assert.deepEqual(await sql("SELECT d.id FROM " + direct + " d JOIN " + view + " v ON d.id=v.id"), [[1]]);
  await sql("ALTER SESSION SET QUERY_TAG = 'profile.incomplete.1a06'");
  await sql("SELECT d.id, h.query_id FROM " + direct +
    " d CROSS JOIN TABLE(INFORMATION_SCHEMA.QUERY_HISTORY(RESULT_LIMIT => 1)) h");
  await sql("ALTER SESSION UNSET QUERY_TAG");
  assert.deepEqual(await sql("SELECT BYTES_SCANNED FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY " +
    "WHERE QUERY_TAG='profile.incomplete.1a06' AND QUERY_TEXT LIKE 'SELECT d.id%'"), [[null]]);
  console.log("OK: " + target + " nested secure view, row and mask policy profile, plan, bytes and error visibility before/after revocation");
}
