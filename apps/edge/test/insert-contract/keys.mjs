import assert from "node:assert/strict";

// Key declarations survive publication and replay, but never filter or reject rows.
export async function checkKeys({phase, target, operationId, sql}) {
  const parent = "INSERT_CONTRACT_DB.S.KEY_PARENT";
  const table = "INSERT_CONTRACT_DB.S.KEY_CHILD";
  const describe = async () => (await sql(`DESCRIBE TABLE ${table}`)).rows
    .map(row => [row[0], row[3], row[5], row[6]]);
  if (phase === "stop") {
    await sql(`CREATE TABLE ${parent} (id BIGINT PRIMARY KEY)`);
    const id = operationId();
    const create = `CREATE TABLE ${table} (
      a BIGINT, b BIGINT, tag VARCHAR UNIQUE, parent_id BIGINT REFERENCES ${parent}(id),
      CONSTRAINT child_pk PRIMARY KEY (a,b))`;
    await sql(create, id);
    await sql(`INSERT INTO ${table} VALUES (1,2,'same',42),(1,2,'same',42),(NULL,2,NULL,NULL)`, operationId());
    await sql(create, id);
    await sql(`ALTER TABLE ${table} RENAME COLUMN a TO renamed`, operationId());
    await sql(`ALTER TABLE ${table} ADD COLUMN marker BIGINT UNIQUE`, operationId());
  }
  assert.deepEqual(await describe(), [
    ["RENAMED","Y","Y","N"], ["B","Y","Y","N"], ["TAG","Y","N","Y"],
    ["PARENT_ID","Y","N","N"], ["MARKER","Y","N","Y"],
  ]);
  assert.deepEqual(await sql(`SELECT COUNT(*) FROM ${table}`), [[3]]);
  if (phase === "resume") {
    await sql(`ALTER TABLE ${table} DROP COLUMN b`, operationId());
    await sql(`ALTER TABLE ${table} ADD COLUMN b BIGINT`, operationId());
    assert.deepEqual(await describe(), [
      ["RENAMED","Y","N","N"], ["TAG","Y","N","Y"], ["PARENT_ID","Y","N","N"],
      ["MARKER","Y","N","Y"], ["B","Y","N","N"],
    ]);
    console.log(`OK: ${target} informational primary, unique and foreign keys, restart and column evolution`);
  }
}
