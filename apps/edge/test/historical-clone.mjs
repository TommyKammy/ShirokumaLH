import assert from "node:assert/strict";

// Create one shared file and a second file that only the source needs.
// Read before changing retention. The clone must survive collection of the source.
export async function historicalClone(sql, { compact = false } = {}) {
  await sql("CREATE TABLE shared_src (id BIGINT)");
  await sql("INSERT INTO shared_src VALUES (8)");
  const { queryId } = await sql("INSERT INTO shared_src VALUES (9)");
  assert.match(queryId, /^[a-f0-9-]{36}$/i);
  const statement = "(STATEMENT => '" + queryId + "')";
  const before = " BEFORE" + statement;
  const select = "SELECT id FROM shared_src";
  assert.deepEqual((await sql(select + " AT" + statement + " ORDER BY id")).rows, [["8"], ["9"]]);
  assert.deepEqual((await sql(select + before)).rows, [["8"]]);
  await sql("CREATE TABLE shared_dst CLONE shared_src" + before);
  assert.deepEqual((await sql("SELECT id FROM shared_dst")).rows, [["8"]]);
  if (compact) {
    await sql("ALTER TABLE shared_src COMPACT");
    assert.deepEqual(
      (await sql("SELECT id AS at_id FROM shared_src AT" + statement + " ORDER BY id")).rows,
      [["8"], ["9"]],
    );
    assert.deepEqual(
      (await sql("SELECT id AS before_id FROM shared_src BEFORE" + statement + " ORDER BY id")).rows,
      [["8"]],
    );
    assert.deepEqual((await sql("SELECT id AS clone_id FROM shared_dst ORDER BY id")).rows, [["8"]]);
  }
  await sql("ALTER TABLE shared_src SET DATA_RETENTION_TIME_IN_DAYS = 0");
  await sql("DROP TABLE shared_src");
}
