// Append to a scratch copy of deploy/cloudflare/test-restore-account.mjs to reuse its in-memory DB.
for (const n of [2999, 3000, 3001]) {
  const rows = Array.from({ length: n }, (_, i) => ({
    version: i + 1,
    entry: JSON.stringify({ type: "invalidate_sessions" }),
  }));
  const source = createAccountDb();
  const dest = createAccountDb();
  run(source.db, "INSERT INTO audit_sink VALUES (1,?,0)", namespace);
  const add = source.db.prepare("INSERT INTO authz_log VALUES(?,?)");
  for (const row of rows) add.run(row.version, row.entry);
  const backup = { schema: 1, ns: namespace, rows };
  const read = () => exportAccount(source.storage, namespace);
  const write = () => importAccount(dest.storage, namespace, backup);
  if (n < 3000) {
    assert.deepEqual(structuredClone(read()), backup);
    write();
    assert.deepEqual(structuredClone(exportAccount(dest.storage, namespace)), backup);
  } else {
    assert.throws(read, /expected a small account log/);
    assert.throws(write, /expected a small account log/);
    assert.equal(count(dest.db, "authz_log"), 0);
  }
  console.log({ n, restored: count(dest.db, "authz_log") });
  source.db.close();
  dest.db.close();
}
