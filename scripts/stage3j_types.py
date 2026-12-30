"""Check the same projection through Native SQL and a dbt-generated model."""

from datetime import date
from decimal import Decimal

import pyarrow as pa

PROJECTION = """SELECT id, GREATEST_IGNORE_NULLS(a,b) AS amount, LEAST(a,b) AS low,
 DATE_TRUNC('month',d) AS bucket, GREATEST_IGNORE_NULLS(z,z) AS event_at
 FROM TYPE_DB.S.j5_src"""


def check(cur, relation):
    sql = f"""SELECT v.amount,v.low,v.bucket,v.event_at FROM {relation} v
    JOIN j5_src s ON s.id=v.id ORDER BY v.id"""
    types = cur.execute(sql).fetch_arrow_table().schema.types
    assert types[:3] == [pa.decimal128(12, 3)] * 2 + [pa.date32()], types
    assert types[3] == pa.struct(
        [
            ("__lh_utc_us", pa.timestamp("us", tz="+00:00")),
            ("__lh_offset_minutes", pa.int32()),
        ]
    ), types
    rows = cur.execute(sql).fetchall()
    assert [(a, b, d, t.isoformat() if t else None) for a, b, d, t in rows] == [
        (Decimal("12.375"), None, date(2024, 2, 1), "2024-02-29T23:10:00+05:30"),
        (
            Decimal("2.001"),
            Decimal("1.999"),
            date(2024, 3, 1),
            "2024-03-01T01:15:00-03:30",
        ),
        (None, None, None, None),
    ], rows


def setup(cur):
    cur.execute(
        "CREATE TABLE j5_src(id BIGINT,a NUMBER(12,3),b NUMBER(12,3),d DATE,z TIMESTAMP_TZ)"
    )
    cur.execute("""INSERT INTO j5_src VALUES
    (1,NULL,12.375,'2024-02-29','2024-02-29T23:10:00+05:30'),
    (2,2.001,1.999,'2024-03-01','2024-03-01T01:15:00-03:30'),
    (3,NULL,NULL,NULL,NULL)""")
    for kind in ("TABLE", "VIEW"):
        name = "j5_" + kind
        cur.execute(f"CREATE {kind} {name} AS {PROJECTION}")
        check(cur, name)


def model(cur, project, profiles, runner):
    (project / "models").mkdir(exist_ok=True)
    (project / "models" / "j5_model.sql").write_text(
        "{{ config(materialized='lh_probe') }}\n"
        + PROJECTION.replace("j5_src", "{{ var('source_table') }}")
    )
    (
        project / "macros" / "materialize.sql"
    ).write_text("""{% materialization lh_probe, adapter='duckdb' %}
    {% call statement('main') %}/*lh*/ CREATE TABLE TYPE_DB.S.{{ this.identifier }} AS {{ sql }}{% endcall %}
    {{ return({'relations':[this]}) }}
    {% endmaterialization %}""")
    result = runner.invoke(
        [
            "run",
            "--select",
            "j5_model",
            "--vars",
            "{source_table: j5_src}",
            "--project-dir",
            str(project),
            "--profiles-dir",
            str(profiles),
        ]
    )
    assert result.success, result.exception
    assert PROJECTION in result.result.results[0].node.compiled_code
    check(cur, "j5_model")
