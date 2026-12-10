"""Read the INSERT intents from the stopped contract edges' authoritative SQLite logs."""
import json
from pathlib import Path
import sqlite3
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tools/idempotency"))
from probe import Catalog


def check_creation(db, target, root, catalog, phase):
    case = json.loads((root / f"create-{target}.json").read_text())

    def entries(operation):
        return [json.loads(row[0]) for row in db.execute(
            "SELECT entry FROM authz_log WHERE json_extract(entry,'$.operation')=? ORDER BY version",
            [operation])]

    assert [e["type"] for e in entries(case["operation"])] == ["prepare_create", "finish_create"]
    assert [e["type"] for e in entries(case["noop"])] == ["prepare_create"]
    pin, = [e["pin"] for e in entries(case["insert"]) if e["type"] == "admit_insert"]
    ns, name = pin["namespace"], pin["table"]
    status, listing = catalog.call("GET", catalog.table(ns, "").rstrip("/"))
    assert status == 200 and not listing.get("next-page-token"), listing
    assert listing["identifiers"] == [{"namespace": [ns], "name": name}], listing
    metadata = catalog.load(ns, name)
    assert metadata["table-uuid"] == json.loads(case["pin"])[0]["version"]["table_uuid"]
    key = f"shirokuma.op.{case['operation'].replace('-', '')}.0"
    assert metadata["properties"].get(key) == "create"
    print(f"OK: {target} {phase} one physical CREATE, one journal claim, UUID {metadata['table-uuid']}")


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
