"""Cold-start the real edge with the durable log left by a pre-send crash."""
import json
import sqlite3
import sys
import time
import uuid
from pathlib import Path
from urllib.request import Request, urlopen

mode, root, workers_port, native_port = sys.argv[1:]
root = Path(root)
fixtures = json.loads((root / "intents.json").read_text())


def post(port, path, data, token=None):
    base = f"http://localhost:{port}"
    headers = {"Content-Type": "application/json", "Origin": base}
    if token:
        headers["Authorization"] = "Bearer " + token
    request = Request(base + path, json.dumps(data).encode(), headers)
    with urlopen(request, timeout=45) as result:
        return json.load(result)


def database(target):
    paths = ([root / "node-data/account.sqlite"] if target == "native"
             else list((root / "wrangler").glob("v3/do/*-AccountDO/*.sqlite")))
    for path in paths:
        with sqlite3.connect(path) as db:
            exists = db.execute("SELECT 1 FROM sqlite_master WHERE name='authz_log'").fetchone()
            if exists:
                # Only the authoritative account contains this persisted session command.
                row = db.execute("SELECT json_extract(entry,'$.session') FROM authz_log "
                                 "WHERE json_extract(entry,'$.sql')='CREATE WAREHOUSE RECOVERY_CONTRACT INITIALLY_SUSPENDED = TRUE' "
                                 "ORDER BY version DESC LIMIT 1").fetchone()
                if row:
                    return path, row[0]
    raise AssertionError(f"missing recovery contract session in {target}")


for target, port in [("workers", workers_port), ("native", native_port)]:
    state_path = root / f"private-{target}-recovery.json"
    cases = [item for item in fixtures if item["target"] == target]
    if mode == "setup":
        token = post(port, "/v1/sessions", {"user": "ADMIN"})["token"]
        for sql in ["CREATE WAREHOUSE RECOVERY_CONTRACT INITIALLY_SUSPENDED = TRUE",
                    "USE WAREHOUSE RECOVERY_CONTRACT"]:
            reply = post(port, "/v1/sql", {"sql": sql}, token)
        state_path.write_text(json.dumps([token, reply["warehouse_id"]]))
        continue
    token, warehouse = json.loads(state_path.read_text())
    if mode in ("seed", "audit-complete"):
        path, session = database(target)
        receipt_path = root / f"{target}-audit.json"
        with sqlite3.connect(path) as db:
            if mode == "audit-complete":
                # The original writer finally replied after the provisional event was delivered.
                receipt = json.loads(receipt_path.read_text())
                assert db.execute("SELECT COUNT(*) FROM audit_inflight WHERE event_id = ?",
                                  [receipt["event_id"]]).fetchone() == (0,)
                receipt.update(execution_status="SUCCESS", end_time=int(time.time() * 1000), query_id=str(uuid.uuid4()))
                db.execute("INSERT INTO audit_outbox(payload) VALUES (?)", [json.dumps(receipt)])
                continue
            # Cold start after a dispatch with no terminal record. Backdate only this test receipt.
            start_ms = int(time.time() * 1000) - 25 * 3600 * 1000
            event_id = str(uuid.uuid4())
            receipt = dict(event_id=event_id, query_id=event_id, event_type="QUERY", route="SQL",
                           operation_id="", user_id="", user_name="ADMIN", role_name="ACCOUNTADMIN",
                           warehouse_id="", warehouse_name="", query_tag="audit.receipt.1a06",
                           query_text="SELECT ?", execution_status="UNKNOWN", error_code="",
                           object_name="", grantee_name="", privilege="", profile="",
                           start_time=start_ms, end_time=0, bytes_scanned=-1)
            receipt_path.write_text(json.dumps(receipt))
            db.execute("INSERT INTO audit_inflight(event_id, started_ms, payload) VALUES (?,?,?)",
                       [event_id, start_ms, json.dumps(receipt)])
            for case in cases:
                intent = {**case["intent"], "warehouse": warehouse}
                assert intent["bytes"] > 0
                entry = {"type": "claim_data_intent", "session": session, "intent": intent,
                         "now": int(time.time() * 1000) - 2000}
                db.execute("INSERT INTO authz_log(version,entry) SELECT MAX(version)+1,? FROM authz_log",
                           [json.dumps(entry)])
        continue

    def sql(command):
        return post(port, "/v1/sql", {"sql": command}, token)["rows"]

    def limits():
        return {row[0]: row[2] for row in sql("SHOW LIMITS")}

    sql("CREATE WAREHOUSE RECOVERY_ALTERNATE INITIALLY_SUSPENDED = TRUE")
    sql("USE WAREHOUSE RECOVERY_ALTERNATE")
    sql("DROP WAREHOUSE RECOVERY_CONTRACT")
    remaining = sum(case["intent"]["bytes"] for case in cases)
    before = limits()
    assert before["quarantined_storage"] == remaining and before["oldest_unsettled_operation"] >= 2
    for case in cases:
        op = case["intent"]["operation"]
        expected = "COMMITTED" if case["scenario"] == "lost_reply" else "FAILED"
        for _ in range(2):
            assert sql(f"ALTER OPERATION '{op}' RECONCILE") == [[op, expected]]
        assert sql(f"SHOW OPERATIONS ID = '{op}'")[0][2] == expected
        remaining -= case["intent"]["bytes"]
        assert limits()["quarantined_storage"] == remaining
    assert limits()["oldest_unsettled_operation"] is None
    print(f"OK: {target}: empty fence, other writer, lost commit reply, repeated reconciliation and released quarantine")
