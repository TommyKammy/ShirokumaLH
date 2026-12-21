// Maintenance build only. No HTTP handler or entry point in the shipped Worker.
// Caller fences writers and verifies that the operation ledger has settled.
function check(ok, message) {
  if (!ok) throw Error(message);
}

function validate({ schema, ns, rows }, namespace) {
  check(schema === 1 && /^audit_[0-9a-f]{32}$/.test(ns) && ns === namespace, "wrong account schema or audit namespace");
  check(Array.isArray(rows) && rows.length > 0 && rows.length < 3000, "expected a small account log");
  for (const [i, row] of rows.entries()) {
    check(row.version === i + 1 && typeof JSON.parse(row.entry).type === "string", "invalid account log");
  }
}

function ready(storage) {
  const sql = (statement, ...args) => storage.sql.exec(statement, ...args).toArray();
  check(sql("SELECT version FROM account_schema WHERE id=1")[0]?.version === 1, "unsupported schema");
  check(!sql("SELECT 1 FROM audit_inflight LIMIT 1").length &&
        !sql("SELECT 1 FROM audit_outbox LIMIT 1").length, "audit pending");
  return sql;
}

export function exportAccount(storage, namespace) {
  const sql = ready(storage);
  const backup = {
    schema: 1,
    ns: sql("SELECT namespace FROM audit_sink WHERE id=1")[0]?.namespace,
    rows: sql("SELECT version, entry FROM authz_log ORDER BY version"),
  };
  validate(backup, namespace);
  return backup;
}

// Invoke only in the isolated destination, before enabling ACCOUNT_RESTORE_ID.
// Restart with the normal Worker and a fresh restore ID before serving requests.
export function importAccount(storage, namespace, backup) {
  validate(backup, namespace);
  storage.transactionSync(() => {
    const sql = ready(storage);
    check(!sql("SELECT 1 FROM authz_log LIMIT 1").length &&
          !sql("SELECT 1 FROM audit_sink LIMIT 1").length &&
          !sql("SELECT 1 FROM sqlite_master WHERE name='account_restores'").length,
          "destination not empty");
    for (const { version, entry } of backup.rows) {
      sql("INSERT INTO authz_log(version, entry) VALUES(?, ?)", version, entry);
    }
    // The new empty outbox starts its own sequence.
    sql("INSERT INTO audit_sink(id, namespace, cutoff) VALUES(1, ?, 0)", namespace);
    const actual = exportAccount(storage, namespace);
    check(actual.rows.length === backup.rows.length &&
          actual.rows.every((r, i) => r.entry === backup.rows[i].entry), "account readback mismatch");
  });
}
