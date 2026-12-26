"""Read the INSERT intents from the stopped contract edges' authoritative SQLite logs."""
import json
from pathlib import Path
import sqlite3
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tools/idempotency"))
from probe import Catalog


def operation_entries(db, operation):
    return [json.loads(row[0]) for row in db.execute(
        "SELECT entry FROM authz_log WHERE json_extract(entry,'$.operation')=? COLLATE NOCASE ORDER BY version",
        [operation])]


def check_statement_snapshots(db, target, root, catalog, phase):
    receipts = json.loads((root / f"snapshots-{target}.json").read_text())
    first = operation_entries(db, receipts["first"]["operation"])
    pin, = [entry["pin"] for entry in first if entry["type"] == "admit_insert"]
    meta = catalog.load(pin["namespace"], pin["table"])
    assert meta["table-uuid"] == pin["table_uuid"]
    chain = {}
    for name in ("first", "second", "update", "delete", "truncate"):
        key = "shirokuma.op." + receipts[name]["operation"].replace("-", "") + ".0"
        snapshot, = [item for item in meta["snapshots"] if key in item["summary"]]
        chain[name] = [meta["table-uuid"], snapshot["snapshot-id"], snapshot.get("parent-snapshot-id"),
                       snapshot["schema-id"], snapshot["timestamp-ms"]]
    assert len(meta["snapshots"]) == len(chain)
    assert meta["current-snapshot-id"] == chain["truncate"][1]

    # Publication and reconciliation are pending at the first checkpoint. The
    # lost replies become visible only after recovery proves the commits.
    ctas = json.loads((root / f"ctas-{target}.json").read_text())
    updates = json.loads((root / f"update-{target}.json").read_text())
    settled = phase == "resume"
    expected = {ctas["cases"]["CTAS_DATA"]: settled, ctas["cases"]["CTAS_REVOKED"]: False,
                ctas["conditional"]["CTAS_IF_RACE"]: False}
    expected.update({
        case["operation"]: settled and case["point"] in ("sent", "admin", "child_resend")
        for case in updates
        if case["point"] in ("sent", "admin", "claimed", "zero", "child", "child_resend")
    })

    # No history endpoint or second on-disk copy of the account journal.
    with subprocess.Popen(["cargo", "test", "-q", "-p", "shirokuma-adapters-cloudflare",
                           "--test", "statement_snapshots", "--", "--ignored"],
                          stdin=subprocess.PIPE, text=True) as check:
        print(json.dumps([receipts, expected, chain]), file=check.stdin)
        for (entry,) in db.execute("SELECT entry FROM authz_log ORDER BY version"):
            print(entry, file=check.stdin)
    if check.returncode:
        raise AssertionError(f"{target} statement snapshots failed")
    print(f"OK: {target} {phase} statement IDs, Iceberg history, retry, recovery and unpublished CTAS")


def check_creation(db, target, root, catalog, phase):
    case = json.loads((root / f"create-{target}.json").read_text())

    assert [e["type"] for e in operation_entries(db, case["operation"])] == ["prepare_create", "finish_create"]
    assert [e["type"] for e in operation_entries(db, case["noop"])] == ["prepare_create"]
    pin, = [e["pin"] for e in operation_entries(db, case["insert"]) if e["type"] == "admit_insert"]
    ns, name = pin["namespace"], pin["table"]
    status, listing = catalog.call("GET", catalog.table(ns, "").rstrip("/"))
    assert status == 200 and not listing.get("next-page-token"), listing
    assert listing["identifiers"] == [{"namespace": [ns], "name": name}], listing
    metadata = catalog.load(ns, name)
    assert metadata["table-uuid"] == json.loads(case["pin"])[0]["version"]["table_uuid"]
    key = f"shirokuma.op.{case['operation'].replace('-', '')}.0"
    assert metadata["properties"].get(key) == "create"
    assert "shirokuma.row-id.field-id" in metadata["properties"]
    print(f"OK: {target} {phase} one physical CREATE, one journal claim, UUID {metadata['table-uuid']}")


def check_admin_creation(db, target, root, catalog, phase):
    admin = json.loads((root / f"admin-create-{target}.json").read_text())
    pin, = [e["pin"] for e in operation_entries(db, admin["anchor"]) if e["type"] == "admit_insert"]
    ns = pin["namespace"]
    status, listing = catalog.call("GET", catalog.table(ns, "").rstrip("/"))
    assert status == 200 and not listing.get("next-page-token"), listing
    physical = {}
    for ident in listing["identifiers"]:
        if ident["name"] == pin["table"]:
            continue
        meta = catalog.load(ns, ident["name"])
        for name, op in admin["cases"].items():
            if meta["properties"].get(f"shirokuma.op.{op.replace('-', '')}.0") == "create":
                assert name not in physical, name
                physical[name] = meta["table-uuid"]
    assert len(listing["identifiers"]) == 4 and set(physical) == {"SOLO", "RACE", "REVOKED"}
    saved = root / f"admin-physical-{target}.json"
    if phase == "stop":
        saved.write_text(json.dumps(physical))
    else:
        assert json.loads(saved.read_text()) == physical
        for name, op in admin["cases"].items():
            recorded = operation_entries(db, op)
            assert sum(e["type"] == "prepare_create" for e in recorded) == 1
            proofs = [e["proof"] for e in recorded if e["type"] in ("finish_create", "admin_create_proof")]
            if name == "NO_PROOF":
                assert proofs and all(p is None for p in proofs)
            else:
                proof, = proofs
                assert proof["table_uuid"] == physical[name]
        print(f"OK: {target} admin recovery preserved all three physical UUIDs and created no table without evidence")


def check_create_evidence(db, target, root, catalog, phase, fixture):
    case = json.loads((root / f"{fixture}-{target}.json").read_text())
    pin, = [e["pin"] for e in operation_entries(db, case["anchor"]) if e["type"] == "admit_insert"]
    ns = pin["namespace"]
    status, listing = catalog.call("GET", catalog.table(ns, "").rstrip("/"))
    assert status == 200 and not listing.get("next-page-token"), listing
    physical = {}
    for ident in listing["identifiers"]:
        meta = catalog.load(ns, ident["name"])
        for name, op in case["cases"].items():
            if meta["properties"].get(f"shirokuma.op.{op.replace('-', '')}.0") == "create":
                assert name not in physical, name
                physical[name] = [meta["table-uuid"], meta.get("current-snapshot-id")]
    assert physical.keys() == case["cases"].keys()
    if fixture == "replace":
        for name, original_op in case["originals"].items():
            old, = [e["pin"] for e in operation_entries(db, original_op) if e["type"] == "admit_insert"]
            assert old["table_uuid"] != physical[name][0]
        for name, later_op in case["later"].items():
            later, = [e["pin"] for e in operation_entries(db, later_op) if e["type"] == "admit_insert"]
            assert later["table_uuid"] == physical[name][0]
    before = root / f"{fixture}-physical-{target}.json"
    if phase == "stop":
        before.write_text(json.dumps(physical))
    else:
        assert json.loads(before.read_text()) == physical
        for name, op in case["cases"].items():
            records = operation_entries(db, op)
            assert sum(e["type"] == "prepare_create" for e in records) == 1
            proof, = [e["proof"] for e in records if e["type"] in ("finish_create", "admin_create_proof")]
            assert proof["table_uuid"] == physical[name][0]
        if fixture == "like":
            assert [e["type"] for e in operation_entries(db, case["noopId"])] == ["prepare_create"]
        print(f"OK: {target} {fixture} one physical table per send, stable UUIDs and snapshots, one decision per operation")


def ctas_cases(db, target, root, catalog, phase):
    case = json.loads((root / f"ctas-{target}.json").read_text())
    pin, = [e["pin"] for e in operation_entries(db, case["anchor"]) if e["type"] == "admit_insert"]
    ns = pin["namespace"]
    status, listing = catalog.call("GET", catalog.table(ns, "").rstrip("/"))
    assert status == 200 and not listing.get("next-page-token"), listing
    tables = [(ident["name"], catalog.load(ns, ident["name"])) for ident in listing["identifiers"]]
    noop = case["noop"]
    entries = operation_entries(db, noop)
    assert [e["type"] for e in entries] == ["admit_ctas"]
    assert entries[0]["input"] is None
    marker = "shirokuma.op." + noop.replace("-", "") + ".0"
    assert all(marker not in m["properties"] for _, m in tables)
    for name, op in (case["cases"] | case["swaps"] | case["conditional"]).items():
        key = f"shirokuma.op.{op.replace('-', '')}"
        (table, metadata), = [(t, m) for t, m in tables if m["properties"].get(key + ".0") == "create"]
        snapshots = [snap for snap in metadata.get("snapshots", []) if snap["summary"].get(key + ".1") == "ctas"]
        expected = phase != "stop" or name not in ("CTAS_ZERO", "CTAS_CREATED", "CTAS_SWAP_CREATED", "CTAS_IF_CREATED")
        assert len(snapshots) == int(expected), (name, snapshots)
        entries = operation_entries(db, op)
        assert sum(e["type"] == "admit_ctas" for e in entries) == 1
        steps = [e["step"] for e in entries if e["type"] == "step_ctas"]
        assert sum(step["stage"] == "claim_create" for step in steps) == 1
        assert sum(step["stage"] == "prepared" for step in steps) == int(expected)
        if phase != "stop":
            assert sum(step["stage"] == "finish" for step in steps) == 1
        previous = next(e["input"]["previous"] for e in entries if e["type"] == "admit_ctas") if name in case["swaps"] else None
        yield {"previous":previous, "target":target, "operation":op, "point":name, "seed":0,
               "pin":{"namespace":ns,"table":table,"table_uuid":metadata["table-uuid"]}, "body":None}


root, phase = Path(sys.argv[1]), sys.argv[2]
catalog = Catalog()
cases = []
for target in ("Wrangler", "native"):
    fixtures = [f for f in json.loads((root / f"insert-{target}.json").read_text())
                if f["table"].startswith("RID_")]
    fixtures.extend({**f, "seed": 0, "point": "truncate_reply"} for f in
                    json.loads((root / f"truncate-{target}.json").read_text()) if f["point"] == "reply")
    assert fixtures, target
    paths = ([root / "node-data/account.sqlite"] if target == "native"
             else list((root / "wrangler").glob("v3/do/*-AccountDO/*.sqlite")))
    for path in paths:
        with sqlite3.connect(f"{path.as_uri()}?mode=rw", uri=True) as db:
            # SQLite may need to open its WAL sidecars after the process stopped.
            db.execute("PRAGMA query_only=ON")
            if not db.execute("SELECT 1 FROM sqlite_master WHERE name='authz_log'").fetchone():
                continue
            query = "SELECT entry FROM authz_log WHERE json_extract(entry,'$.operation')=? COLLATE NOCASE ORDER BY version"
            if not db.execute(query, (fixtures[0]["operation"],)).fetchone():
                continue
            rewrites = [(kind, f) for kind in ("delete", "update")
                        for f in json.loads((root / f"{kind}-{target}.json").read_text())]
            for kind, fixture in rewrites:
                records = operation_entries(db, fixture["operation"])
                pin, = [e["pin"] for e in records if e["type"] == "admit_insert"]
                bindings = json.loads(pin["input"]["plan"])["scope"]["bindings"]
                frozen = bindings[0]["frozen"]
                assert frozen["table_uuid"] == pin["table_uuid"]
                assert frozen["schema_id"] == pin["schema_id"]
                assert frozen["snapshot_id"] == int(pin["snapshot_id"])
                if fixture["point"] in ("admin", "admin_all", "sent"):
                    snapshot = catalog.load(pin["namespace"], pin["table"])["current-snapshot-id"]
                    saved = root / f"{kind}-{target}-{fixture['point']}.json"
                    if phase == "stop":
                        saved.write_text(json.dumps(snapshot))
                    else:
                        assert snapshot == json.loads(saved.read_text())
                if fixture["point"] == "filter":
                    source = bindings[1]
                    assert source["frozen"]["snapshot_id"] != catalog.load(source["namespace"], source["table"])["current-snapshot-id"]
                actions = [e["action"] for e in records if e["type"] == "insert_step"]
                bodies = [a["body"] for a in actions if a["stage"] == "prepared"]
                assert len(bodies) <= 1
                assert sum(a["stage"] == "claim" for a in actions) <= 1
                meta = catalog.load(pin["namespace"], pin["table"])
                has_ids = "shirokuma.row-id.field-id" in meta["properties"]
                assert has_ids == (fixture["point"] != "legacy"), fixture["table"]
                if fixture["point"] != "legacy":
                    cases.append({**fixture, "target": target, "pin": pin, "seed": 0,
                                  "point": fixture["table"],
                                  "body": bodies[0] if bodies else None})
            for fixture in json.loads((root / f"select-{target}.json").read_text()):
                records = operation_entries(db, fixture["operation"])
                pin, = [e["pin"] for e in records if e["type"] == "admit_insert"]
                bindings = json.loads(pin["input"]["plan"])["scope"]["bindings"]
                assert bindings[0]["frozen"]["table_uuid"] == pin["table_uuid"]
                point = fixture["table"].removeprefix("RID_SELECT_")
                if point in ("ADMIN", "SENT", "CLAIMED", "CHILD"):
                    proofs = operation_entries(db, fixture["operation"].replace("-", ""))
                    assert sum(e["type"] == "data_proof" for e in proofs) == int(phase != "stop" and point != "CHILD")
                if point in ("CHILD", "CHILD_RESEND"):
                    stages = [e["action"]["stage"] for e in records if e["type"] == "insert_step"]
                    assert stages.count("proof") == int(phase != "stop" and point != "CHILD")
                if point in ("ADMIN", "SENT"):
                    meta = catalog.load(pin["namespace"], pin["table"])
                    snapshot = meta["current-snapshot-id"]
                    saved = root / f"select-snapshot-{target}-{point}.json"
                    if phase == "stop":
                        saved.write_text(json.dumps(snapshot))
                    else:
                        assert snapshot == json.loads(saved.read_text())
                if point == "VIEW":
                    bindings += json.loads(pin["input"]["plan"])["scope"]["views"][0]["bindings"]
                assert len(bindings) == (1 if point == "SELF" else 2)
                source = bindings[-1]["frozen"]
                assert isinstance(source["snapshot_id"], int)
                if len(bindings) == 2 and point != "POLICY":
                    meta = catalog.load(bindings[-1]["namespace"], bindings[-1]["table"])
                    assert source["snapshot_id"] != meta["current-snapshot-id"]
                    assert source["schema_id"] != meta["current-schema-id"]
                bodies = [e["action"]["body"] for e in records if e["type"] == "insert_step"
                          and e["action"]["stage"] == "prepared"]
                assert len(bodies) <= 1
                cases.append({**fixture, "target": target, "pin": pin, "seed": 0,
                              "point": fixture["table"],
                              "body": bodies[0] if bodies else None})
            for fixture in json.loads((root / f"columns-{target}.json").read_text()):
                point, op = fixture["point"], fixture["operation"]
                if point == "REJECT":  # This case deliberately appends another row after rejection.
                    continue
                pin, = [e["pin"] for e in operation_entries(db, fixture["insert"]) if e["type"] == "admit_insert"]
                meta = catalog.load(pin["namespace"], pin["table"])
                key = f"shirokuma.op.{op.replace('-', '')}.0"
                if phase != "stop":
                    sent = point not in ("BEFORE", "NOPROOF")
                    expected_claims = 0 if point == "BEFORE" else 1
                else:
                    sent = point not in ("BEFORE", "RESEND", "NOPROOF")
                    expected_claims = 0 if point in ("BEFORE", "RESEND") else 1
                assert (key in meta["properties"]) == sent
                claims = [e for e in operation_entries(db, op) if e["type"] == "claim_columns"]
                assert len(claims) == expected_claims
                schemas = {s["schema-id"]: {f["name"]: f["id"] for f in s["fields"]} for s in meta["schemas"]}
                original, current = schemas[0], schemas[meta["current-schema-id"]]
                assert original["ID"] == current["ID"]
                if point == "REQUIRED":
                    assert current["VAL"] == original["VAL"]
                    assert claims[0]["plan"]["checked_snapshot"] == str(meta["current-snapshot-id"])
                    schema, = [s for s in meta["schemas"] if s["schema-id"] == meta["current-schema-id"]]
                    field, = [f for f in schema["fields"] if f["id"] == current["VAL"]]
                    assert field["required"] is True
                    assert meta["properties"][key].startswith("set-not-null ")
                if point == "RENAME":
                    assert original["VAL"] == current["RENAMED"]
                if point in ("DROP", "REVOKED"):
                    if point == "REVOKED" and phase != "stop":
                        assert current["VAL"] != original["VAL"]
                    else:
                        assert "VAL" not in current
                cases.append({"operation": op, "target": target, "pin": pin, "seed": 1, "point": "RID_COL_" + point})
            cases.extend(ctas_cases(db, target, root, catalog, phase))
            check_statement_snapshots(db, target, root, catalog, phase)
            check_creation(db, target, root, catalog, phase)
            check_admin_creation(db, target, root, catalog, phase)
            for fixture_name in ("like", "replace"):
                check_create_evidence(db, target, root, catalog, phase, fixture_name)
            for fixture in fixtures:
                entries = [json.loads(row[0]) for row in db.execute(query, (fixture["operation"],))]
                pins = [e["pin"] for e in entries if e["type"] == "admit_insert"]
                assert len(pins) == 1, fixture
                bodies = [e["action"]["body"] for e in entries if e["type"] == "insert_step"
                          and e["action"]["stage"] in ("prepared", "prepared_status")]
                assert len(bodies) <= 1, fixture
                cases.append({**fixture, "target": target, "pin": pins[0],
                              "body": bodies[0] if bodies else None})
            break
    else:
        raise AssertionError(f"missing contract ledger for {target}")
(root / f"row-id-{phase}.json").write_text(json.dumps(cases))
