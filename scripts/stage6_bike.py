"""UCI Bike Sharing (H. Fanaee-T, DOI 10.24432/C5W894, CC BY 4.0).
Project hour.csv to calendar and rental columns. No source data in git.
"""

import csv
import hashlib
import io
import zipfile
from datetime import date
from pathlib import Path
from tempfile import TemporaryDirectory

import duckdb

SHA = "b70182d0d0508e9abbb79306ce5c0cec34869000f8220175ac83d11dbe845401"


def verify(c, archive):
    data = Path(archive).read_bytes()
    if hashlib.sha256(data).hexdigest() != SHA:
        raise ValueError("Expected the original UCI Bike Sharing ZIP")
    with zipfile.ZipFile(io.BytesIO(data)) as z:
        raw = z.read("hour.csv")
    rows = list(csv.DictReader(io.StringIO(raw.decode("ascii"))))
    if len(rows) != 17379:
        raise AssertionError(len(rows))
    c.execute("""CREATE TABLE bike (id BIGINT, ride_day DATE, hr BIGINT,
        workingday BIGINT, casual BIGINT, registered BIGINT, cnt BIGINT)""")
    for start in range(0, len(rows), 500):
        values = []
        for row in rows[start : start + 500]:
            day = date.fromisoformat(row["dteday"])
            metrics = ",".join(
                str(int(row[k]))
                for k in ("hr", "workingday", "casual", "registered", "cnt")
            )
            values.append(f"({int(row['instant'])},DATE '{day}',{metrics})")
        c.execute("INSERT INTO bike VALUES " + ",".join(values))
    with TemporaryDirectory() as tmp, duckdb.connect() as db:
        csv_path = Path(tmp) / "hour.csv"
        csv_path.write_bytes(raw)
        db.read_csv(str(csv_path)).create("raw_bike")
        db.execute("""CREATE VIEW bike AS SELECT instant AS id, dteday AS ride_day,
            hr, workingday, casual, registered, cnt FROM raw_bike""")
        for query in (
            "SELECT * FROM bike ORDER BY id",
            "SELECT workingday,hr,COUNT(*),SUM(cnt) FROM bike GROUP BY workingday,hr ORDER BY workingday,hr",
            """SELECT DATE_TRUNC('month',ride_day),SUM(casual),SUM(registered),SUM(cnt)
            FROM bike GROUP BY DATE_TRUNC('month',ride_day) ORDER BY 1""",
            "SELECT id FROM bike WHERE cnt <> casual + registered ORDER BY id",
        ):
            expected = db.execute(query).fetchall()
            actual = c.execute(query).fetchall()
            if actual != expected:
                raise AssertionError(
                    (
                        query,
                        len(actual),
                        len(expected),
                        next(
                            (
                                (i, a, b)
                                for i, (a, b) in enumerate(
                                    zip(actual, expected, strict=False)
                                )
                                if a != b
                            ),
                            None,
                        ),
                    )
                )
            print("PASS bike", len(actual), query)
