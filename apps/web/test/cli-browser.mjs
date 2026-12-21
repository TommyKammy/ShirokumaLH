// モックではなくビルド済みの実行ファイルを毎回新しいプロセスとして起動する。
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { decide } from "./device-browser.mjs";

const cli = fileURLToPath(new URL("../../cli/dist/cli.mjs", import.meta.url));
const interrupt = new URL("../../cli/test/lose-response.mjs", import.meta.url).href;
const tty = fileURLToPath(new URL("../../cli/test/interactive.py", import.meta.url));

export async function cliBrowser(page, url, user, suffix) {
  const dir = await mkdtemp(join(tmpdir(), "shirokumalh-cli-"));
  const scope = "sql:read sql:write sql:admin";
  const env = { ...process.env, SHIROKUMALH_URL: url, SHIROKUMALH_HOME: dir };
  const run = async (args, { input, failure, lost, interactive = false, login = false } = {}) => {
    const node = [process.execPath, ...(lost ? ["--import", interrupt] : []), cli, ...args];
    const child = spawn(interactive ? "python3" : node[0], interactive ? [tty, ...node] : node.slice(1), {
      env: lost ? { ...env, LOST_OPERATION: lost } : env,
      timeout: 60000,
    });
    const done = new Promise((resolve, reject) => {
      child.on("error", reject);
      child.on("close", resolve);
    });
    let out = "", err = "";
    child.stdout.setEncoding("utf8").on("data", (s) => { out += s; });
    child.stdin.end(input);
    let confirmation;
    for await (const chunk of child.stderr.setEncoding("utf8")) {
      err += chunk;
      if (!login || confirmation) continue;
      const code = /^user_code: ([A-Z0-9]{4}-[A-Z0-9]{4})$/m.exec(err)?.[1];
      if (code) {
        assert.equal(/^verification_uri: (.+)$/m.exec(err)?.[1], url + "/?device=1");
        confirmation = decide(page, url, user, code, scope, true);
        try {
          await confirmation;
        } catch (e) {
          child.kill();
          throw e;
        }
      }
    }
    const status = await done;
    assert.ok(!/lhc\.|device_code|access_token/.test(err + out), "credentials in output");
    assert.equal(status, failure ? 1 : 0, login ? "CLI login failed" : err);
    if (login) assert.ok(confirmation);
    if (failure) assert.match(err, failure);
    if (lost) {
      assert.ok(err.includes("operation_id: " + lost));
      assert.match(err, /test: lost committed response/);
    }
    return out;
  };
  const sql = (text) => run(["-e", text]);
  try {
    await run(["login", "--scope", scope], { login: true });
    const wh = "CWH_" + suffix, db = "CDB_" + suffix, role = "CREAD_" + suffix;
    const table = db + ".S.DATA";
    const file = join(dir, "setup.sql");
    await writeFile(file, [
      "USE ROLE ACCOUNTADMIN", "USE SECONDARY ROLES NONE", "CREATE WAREHOUSE " + wh,
      "USE WAREHOUSE " + wh, "CREATE DATABASE " + db, "CREATE SCHEMA " + db + ".S", "USE SCHEMA " + db + ".S",
      "CREATE TABLE DATA (ID BIGINT, NOTE VARCHAR)",
      "CREATE ROLE " + role, 'GRANT ROLE ' + role + ' TO USER "' + user + '"',
      "GRANT USAGE ON WAREHOUSE " + wh + " TO ROLE " + role,
      "GRANT USAGE ON DATABASE " + db + " TO ROLE " + role,
      "GRANT USAGE ON SCHEMA " + db + ".S TO ROLE " + role,
      "GRANT SELECT ON TABLE " + table + " TO ROLE " + role,
    ].join(";\n") + ";\n");
    const ddl = JSON.parse(await run(["--format", "json", "-f", file]));
    assert.equal(ddl.length, 14);
    assert.ok(ddl[7].operation_id);
    const id = Date.now().toString(16).padStart(12, "0");
    const operation = id.slice(0, 8) + "-" + id.slice(8) + "-7" + randomUUID().slice(15);
    const insert = "INSERT INTO DATA VALUES (1,'a;b'), (9007199254740993,'雪,空')";
    await run(["-e", insert, "--operation-id", operation], { lost: operation, failure: /NETWORK_ERROR/ });
    // 端末の保存先だけを引き継ぎ、新たに承認したセッションで照会・再開する。
    await run(["logout"]);
    await run(["login", "--scope", scope], { login: true });
    await sql("USE ROLE ACCOUNTADMIN; USE SECONDARY ROLES NONE; USE WAREHOUSE " + wh + "; USE SCHEMA " + db + ".S");
    const status = JSON.parse(await run(["status", operation, "--format", "json"]));
    assert.equal(status.rows[0][2], "COMMITTED");
    await run(["resume", operation, "-e", insert.replace("a;b", "b")], { failure: /OPERATION_ID_CONFLICT/ });
    await sql("ALTER SESSION SET TIMEZONE = 'Asia/Tokyo'");
    await run(["resume", operation, "-e", insert], { failure: /OPERATION_ID_CONFLICT/ });
    await sql("ALTER SESSION UNSET TIMEZONE");
    const result = JSON.parse(await run(["resume", operation, "-e", insert, "--format", "json"]));
    assert.equal(result.operation_id, operation);
    assert.equal(String(result.rows[0][0]), "2");
    console.log("OK", url, "CLI login, SQL file DDL and DCL, lost INSERT response, relogin, status, SQL and timezone conflicts, same-ID resume");
    await sql("USE ROLE " + role + "; USE WAREHOUSE " + wh);
    const read = "SELECT ID, NOTE FROM " + table + " ORDER BY ID";
    const rows = JSON.parse(await run(["--format", "json", "--page-size", "1"], { input: read }));
    assert.deepEqual(rows.rows, [["1", "a;b"], ["9007199254740993", "雪,空"]]);
    const csv = await run(["--format", "csv", "-e", read]);
    assert.equal(csv.toUpperCase(), 'ID,NOTE\r\n1,A;B\r\n9007199254740993,"雪,空"\r\n');
    assert.ok((await sql(read)).includes("雪,空"));
    await run([], { interactive: true });
    // EOF 時の未完の文も Ctrl+C で中断した行の2文目も送られていないことを実セッションで確認。
    const current = JSON.parse(await run(["--format", "json", "-e", "SELECT CURRENT_ROLE()"]));
    assert.equal(current.rows[0][0], role);
    console.log("OK", url, "CLI interactive PTY, EOF drained queued statements, Ctrl+C stopped next statement, paged JSON, large integers, CSV, table, stdin");
    await sql("USE ROLE ACCOUNTADMIN; CREATE MASKING POLICY " + db + ".S.HIDE AS (v VARCHAR) RETURNS VARCHAR -> " +
      "CASE WHEN CURRENT_ROLE() = 'ACCOUNTADMIN' THEN v ELSE '***' END; " +
      "ALTER TABLE " + table + " MODIFY COLUMN NOTE SET MASKING POLICY " + db + ".S.HIDE; USE ROLE " + role);
    const masked = JSON.parse(await run(["--format", "json", "-e", read]));
    assert.deepEqual(masked.rows, [["1", "***"], ["9007199254740993", "***"]]);
    assert.ok(masked.query_id);
    const history = JSON.parse(await run(["--format", "json", "-e",
      "SELECT QUERY_ID FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY()) " +
      "WHERE ROUTE='CLI' AND EXECUTION_STATUS='SUCCESS' AND QUERY_ID='" + masked.query_id + "'"]));
    assert.deepEqual(history.rows, [[masked.query_id]]);
    console.log("OK", url, "CLI masked SELECT and matching audit ID");
    await sql("USE ROLE ACCOUNTADMIN; REVOKE SELECT ON TABLE " + table + " FROM ROLE " + role);
    await sql("USE ROLE " + role);
    assert.equal(await run(["-e", read], { failure: /OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES/ }), "");
    await sql("USE ROLE ACCOUNTADMIN");
    const events = JSON.parse(await run(["--format", "json", "-e",
      "SELECT EXECUTION_STATUS FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY " +
      "WHERE ROUTE='CLI' AND OPERATION_ID='" + operation + "' AND EXECUTION_STATUS='SUCCESS'"]));
    assert.ok(events.rows.length >= 1);
    const logins = JSON.parse(await run(["--format", "json", "-e",
      "SELECT USER_NAME FROM SHIROKUMA.ACCOUNT_USAGE.LOGIN_HISTORY WHERE ROUTE='CLI' AND EXECUTION_STATUS='SUCCESS'"]));
    assert.ok(logins.rows.filter(([name]) => name === user).length >= 2);
    await run(["logout"]);
    await run(["-e", read], { failure: /login/ });
    console.log("OK", url, "CLI revoke denied subsequent SELECT, audited CLI operation, logout");
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}
