"""Read the INSERT intents from the stopped contract edges' authoritative SQLite logs."""
import json
from pathlib import Path
import sqlite3
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tools/idempotency"))
from probe import Catalog


def operation_entries(db, operation):
    return [json.loads(row[0]) for row in db.execute(
        "SELECT entry FROM authz_log WHERE json_extract(entry,'$.operation')=? ORDER BY version",
        [operation])]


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
            query = "SELECT entry FROM authz_log WHERE json_extract(entry,'$.operation')=? ORDER BY version"
            if not db.execute(query, (fixtures[0]["operation"],)).fetchone():
                continue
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
