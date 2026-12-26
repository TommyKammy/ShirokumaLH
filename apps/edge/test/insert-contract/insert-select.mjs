import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";

export async function checkInsertSelect({ phase, dir, target, operationId, sql, probe, post, token }) {
  const file = `${dir}/select-${target}.json`;
  const db = "INSERT_CONTRACT_DB.S";
  const statement = table => {
    const source = table.endsWith("_SELF") ? table : table.endsWith("_VIEW") ? "SELECT_VIEW"
      : table.endsWith("_POLICY") ? "SELECT_POLICY" : "SELECT_SRC";
    const columns = table.endsWith("_INVALID") ? "id, id" : table.endsWith("_NULLS") ? "NULL"
      : table.endsWith("_CAST") ? "CAST(id AS VARCHAR)" : "*";
    return `INSERT INTO ${db}.${table} (id) SELECT ${columns} FROM ${db}.${source}${table.endsWith("_EMPTY") ? " WHERE id < 0" : ""}`;
  };
  const usage = async () => Object.fromEntries((await sql("SHOW LIMITS")).rows
    .filter(([key]) => ["storage", "quarantined_storage"].includes(key)).map(([key,, value]) => [key, Number(value)]));
  const cases = phase === "stop"
    ? ["ADMIN", "FROZEN", "SELF", "LEASED", "FILES", "CHILD", "CHILD_RESEND", "CLAIMED", "SENT", "REPLY", "VERSION", "EMPTY", "POLICY", "VIEW", "INVALID", "NULLS", "CAST"].map(name => ({ table: "RID_SELECT_" + name, operation: operationId() }))
    : JSON.parse(readFileSync(file));
  if (phase === "stop") {
    await sql(`CREATE TABLE ${db}.SELECT_SRC (id BIGINT)`);
    await sql(`INSERT INTO ${db}.SELECT_SRC VALUES (42), (42)`);
    await sql(`CREATE VIEW ${db}.SELECT_VIEW AS SELECT id FROM ${db}.SELECT_SRC`);
    await sql(`CREATE TABLE ${db}.SELECT_POLICY (id BIGINT)`);
    await sql(`INSERT INTO ${db}.SELECT_POLICY VALUES (42), (42)`);
    await sql(`CREATE TABLE ${db}.SELECT_MAP (k BIGINT)`);
    await sql(`INSERT INTO ${db}.SELECT_MAP VALUES (42)`);
    await sql(`CREATE ROW ACCESS POLICY ${db}.VISIBLE AS (v BIGINT) RETURNS BOOLEAN -> EXISTS (SELECT 1 FROM ${db}.SELECT_MAP m WHERE m.k = v)`);
    await sql(`ALTER TABLE ${db}.SELECT_POLICY ADD ROW ACCESS POLICY ${db}.VISIBLE ON (id)`);
    for (const c of cases) {
      const point = c.table.slice("RID_SELECT_".length).toLowerCase();
      await sql(`CREATE TABLE ${db}.${c.table} (id BIGINT NOT NULL)`);
      if (point === "admin") {
        await post("/v1/dev/users", { name: "SELECT_WRITER" }, { authorization: `Bearer ${token}` });
        for (const command of [
          "CREATE ROLE SELECT_AUTHOR", "GRANT ROLE SELECT_AUTHOR TO USER SELECT_WRITER",
          "GRANT USAGE ON WAREHOUSE INSERT_CONTRACT TO ROLE SELECT_AUTHOR",
          "GRANT USAGE ON DATABASE INSERT_CONTRACT_DB TO ROLE SELECT_AUTHOR",
          `GRANT USAGE ON SCHEMA ${db} TO ROLE SELECT_AUTHOR`,
          `GRANT SELECT ON TABLE ${db}.SELECT_SRC TO ROLE SELECT_AUTHOR`,
          `GRANT INSERT ON TABLE ${db}.${c.table} TO ROLE SELECT_AUTHOR`,
        ]) await sql(command);
        assert.equal(await probe({ ...c, stop: "lost-proof" }), "UNKNOWN");
        await sql(`REVOKE SELECT ON TABLE ${db}.SELECT_SRC FROM ROLE SELECT_AUTHOR`);
        await sql(`REVOKE INSERT ON TABLE ${db}.${c.table} FROM ROLE SELECT_AUTHOR`);
        continue;
      }
      if (c.table.endsWith("_SELF")) {
        const rows = Array.from({ length: 100 }, (_, i) => `(${i})`).join(",");
        await sql(`INSERT INTO ${db}.${c.table} VALUES ${rows}`, operationId());
      }
      if (point === "reply") {
        assert.deepEqual(await sql(statement(c.table), c.operation), [[2]]);
        await sql(`INSERT INTO ${db}.${c.table} VALUES (99)`, operationId());
        continue;
      }
      const stage = point === "child_resend" ? "child" : point;
      const stop = point === "policy" ? "child"
        : ["leased", "files", "child", "claimed", "sent"].includes(stage) ? stage : "admitted";
      assert.equal(await probe({ ...c, stop }), "STOPPED", point);
      if (point === "version") await sql(`INSERT INTO ${db}.${c.table} VALUES (99)`, operationId());
    }
    await sql(`TRUNCATE TABLE ${db}.SELECT_MAP`, operationId());
    await sql(`INSERT INTO ${db}.SELECT_SRC VALUES (99)`);
    await sql(`ALTER TABLE ${db}.SELECT_SRC ADD COLUMN later BIGINT`);
    writeFileSync(file, JSON.stringify(cases));
  } else {
    for (const c of cases) {
      const point = c.table.slice("RID_SELECT_".length).toLowerCase();
      if (["admin", "sent", "claimed", "child"].includes(point)) {
        const command = `ALTER OPERATION '${c.operation}' RECONCILE`;
        const before = await usage();
        if (point === "admin") {
          const writer = (await post("/v1/sessions", { user: "SELECT_WRITER" })).token;
          const limited = sql => post("/v1/sql", { sql }, { authorization: `Bearer ${writer}` });
          await limited("USE ROLE SELECT_AUTHOR");
          await assert.rejects(limited(command), /INSUFFICIENT_PRIVILEGES/);
          assert.equal((await sql(`SHOW OPERATIONS ID = '${c.operation}'`)).rows[0][2], "UNKNOWN");
          await assert.rejects(sql(`INSERT INTO ${db}.${c.table} VALUES (0)`, operationId()), /OPERATION_OUTCOME_UNKNOWN/);
          assert.deepEqual(await usage(), before);
        }
        const state = point === "child" || point === "claimed" ? "FAILED" : "COMMITTED";
        assert.deepEqual((await sql(command)).rows, [[c.operation, state]]);
        const after = await usage();
        assert.deepEqual((await sql(command)).rows, [[c.operation, state]]);
        assert.deepEqual(await usage(), after);
        if (point === "child") {
          assert.deepEqual(after, before);
          assert.deepEqual(await sql(`SELECT * FROM ${db}.${c.table}`), []);
        } else {
          assert.ok(after.quarantined_storage < before.quarantined_storage);
          if (point === "claimed") assert.equal(before.storage - after.storage, before.quarantined_storage - after.quarantined_storage);
          else assert.equal(after.storage, before.storage);
        }
        console.log(`OK: ${target} INSERT SELECT admin ${point} repeated ${state}, storage verified`);
        if (point === "admin") {
          assert.deepEqual(await sql(`SELECT * FROM ${db}.${c.table}`), [[42],[42]]);
          continue;
        }
      }
      const failed = ["version", "claimed", "child", "policy", "invalid", "nulls"].includes(point);
      const count = point === "self" ? 100 : point === "empty" ? 0 : 2;
      const result = failed ? "FAILED" : `COMMITTED:${count}`;
      const query = statement(c.table);
      const beforeRetries = await usage();
      const retries = [sql(query, c.operation), sql(query, c.operation.toUpperCase())];
      if (failed) {
        const errors = await Promise.allSettled(retries);
        assert.ok(errors.every(e => e.status === "rejected"), point);
        assert.equal(errors[0].reason.message, errors[1].reason.message);
        if (point === "child" || point === "claimed") {
          for (const error of errors) assert.match(error.reason.message, /COMMIT_CONFLICT/);
          assert.deepEqual(await usage(), beforeRetries);
          assert.deepEqual((await sql(`ALTER OPERATION '${c.operation}' RECONCILE`)).rows,
            [[c.operation, "FAILED"]]);
        }
      } else {
        assert.deepEqual(await Promise.all(retries), [[[count]], [[count]]], point);
        if (point === "self") await assert.rejects(sql(query + " LIMIT 1", c.operation), /OPERATION_ID_CONFLICT/);
        if (point === "child_resend") {
          const afterRetries = await usage();
          assert.equal(afterRetries.quarantined_storage, beforeRetries.quarantined_storage);
          assert.ok(afterRetries.storage > beforeRetries.storage);
          assert.deepEqual((await sql(`ALTER OPERATION '${c.operation}' RECONCILE`)).rows,
            [[c.operation, "COMMITTED"]]);
        }
      }
      const expected = point === "self" ? Array.from({ length: 200 }, (_, i) => [Math.floor(i / 2)])
        : [...(failed || count === 0 ? [] : [[42], [42]]), ...(["reply","version"].includes(point) ? [[99]] : [])];
      assert.deepEqual(await sql(`SELECT * FROM ${db}.${c.table} ORDER BY id`), expected, point);
      const operations = (await sql(`SHOW OPERATIONS ID = '${c.operation}'`)).rows;
      assert.equal(operations.length, 1);
      assert.equal(operations[0][2], failed ? "FAILED" : "COMMITTED");
      console.log(`OK: ${target} INSERT SELECT ${point} ${result} live=${expected.length}`);
    }
  }
  console.log(`OK: ${target} INSERT SELECT ${phase} admission and self-read`);
}
