"""Read the four physical Iceberg tables directly while SQL processes are down."""

import json
import sys
from pathlib import Path

from pyiceberg.table import StaticTable
from stage3i_external import clients, pin, tables
from stage3l_publish import TABLES, expected


def run(path, version):
    cat, db = clients()
    db.close()

    def value(table):
        rows = table.scan(selected_fields=("VAL",)).to_arrow().to_pylist()
        assert len(rows) == 1
        return rows[0]["VAL"]

    current = [pin(cat, i) for i in tables(cat)]
    current = [t for t in current if "VAL" in {f.name for f in t.schema().fields}]

    def ordered(group):
        assert len(group) == len(TABLES)
        mapped = {}
        for t in group:
            (marker,) = [
                f.name for f in t.schema().fields if f.name.startswith("MARKER_")
            ]
            mapped[marker] = value(t)
        return tuple(mapped["MARKER_" + k.upper()] for k in TABLES)

    values = ordered(current)
    assert values == expected(version), values
    if version < 9:
        path.write_text(json.dumps([version, [t.metadata_location for t in current]]))
    else:
        old, locations = json.loads(path.read_text())
        pinned = [
            StaticTable.from_metadata(location, properties=cat.properties)
            for location in locations
        ]
        assert ordered(pinned) == expected(old)
    print("EXTERNAL", version, values, flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions required")
    run(Path(sys.argv[1]), int(sys.argv[2]))
