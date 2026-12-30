"""Gap 18: lossless JSON, JSON null, SQL NULL and missing keys."""

from datetime import datetime
from decimal import Decimal


def cases():
    big = "12345678901234567890123456789012345678"
    obj = """PARSE_JSON('{"a":null,"b":"null","c":2}')"""
    null = "PARSE_JSON('null')"
    array = "PARSE_JSON('[1,null,3]')"
    result = {}

    def add(expr, value):
        result[expr] = ("SELECT " + expr, [(value,)])

    for path, value in [("a", True), ("b", False), ("c", False), ("missing", None)]:
        add(f"IS_NULL_VALUE({obj}:{path})", value)
        add(f"STRIP_NULL_VALUE({obj}:{path}) IS NULL", value is not False)
    add("STRIP_NULL_VALUE(NULL) IS NULL", True)
    add(f"TO_JSON(STRIP_NULL_VALUE({array}))", "[1,null,3]")
    add(f"TO_JSON(STRIP_NULL_VALUE({obj}:b))", '"null"')
    add(f"TO_JSON(STRIP_NULL_VALUE(PARSE_JSON('{big}')))", big)
    for name, keep in [
        ("OBJECT_CONSTRUCT", False),
        ("OBJECT_CONSTRUCT_KEEP_NULL", True),
    ]:
        add(f"TO_JSON({name}('a',NULL))", '{"a":null}' if keep else "{}")
        add(f"TO_JSON({name}(NULL,1))", "{}")
        add(f"TO_JSON({name}('a',{null}))", '{"a":null}')
        add(f"TO_JSON({name}('a','null'))", '{"a":"null"}')
        add(f"TO_JSON({name}('a',{array}))", '{"a":[1,null,3]}')
        add(
            f"TO_JSON({name}('雪',CAST('{big}' AS NUMBER(38,0))))", '{"雪":' + big + "}"
        )
        add(f"IS_NULL_VALUE({name}('a',NULL):a)", True if keep else None)
    add(f"TO_JSON(OBJECT_DELETE({obj},'a','b'))", '{"c":2}')
    add(f"TO_JSON(OBJECT_DELETE({obj},'c','b'))", '{"a":null}')
    add("TO_JSON(OBJECT_DELETE(OBJECT_CONSTRUCT('a',1),'q'))", '{"a":1}')
    add(f"TO_JSON(ARRAY_CAT({array},{array}))", "[1,null,3,1,null,3]")
    add(f"ARRAY_CAT(NULL,{array}) IS NULL", True)
    add(f"ARRAY_SIZE(ARRAY_CAT({array},PARSE_JSON('[]')))", 3)
    add(
        f"TO_JSON(ARRAY_CONSTRUCT_COMPACT(NULL,{null},'null',true))",
        '[null,"null",true]',
    )
    add(f"TO_JSON(ARRAY_CONSTRUCT_COMPACT({array},NULL,1))", "[[1,null,3],1]")
    add("TO_JSON(ARRAY_CONSTRUCT_COMPACT(NULL,NULL))", "[]")
    add(
        "TO_JSON(ARRAY_CONSTRUCT_COMPACT(OBJECT_CONSTRUCT_KEEP_NULL('a',NULL)))",
        '[{"a":null}]',
    )
    add(f"PARSE_JSON('{big}')::NUMBER(38,0)", Decimal(big))
    add(
        "PARSE_JSON('12345678901234567890.123456789012345678')::NUMBER(38,18)",
        Decimal("12345678901234567890.123456789012345678"),
    )
    for stamp in ("2024-02-29T23:59:59.123456+05:30", "2024-03-01T00:00:00-03:30"):
        add(
            f"""TO_TIMESTAMP_TZ(PARSE_JSON('"{stamp}"')::VARCHAR)""",
            datetime.fromisoformat(stamp),
        )
    add(f"TO_JSON(ARRAY_CONSTRUCT_COMPACT(NVL2(1,{null},PARSE_JSON('1'))))", "[null]")
    add(f"TO_JSON(OBJECT_CONSTRUCT('a',NVL2(1,{null},PARSE_JSON('1'))))", '{"a":null}')
    key = """PARSE_JSON('"a"')"""
    add(f"TO_JSON(OBJECT_DELETE(OBJECT_CONSTRUCT('a',1),{key}))", "{}")
    add(f"TO_JSON(OBJECT_CONSTRUCT_KEEP_NULL({key},NULL))", '{"a":null}')
    return result


def commerce(cur):
    """Compare nested batches with a relational ledger and independent totals."""
    import json

    cur.execute("CREATE TABLE json_orders(id BIGINT, doc VARIANT)")
    cur.execute(
        "CREATE TABLE expected_lines(id BIGINT, line_no BIGINT, sku VARCHAR, qty BIGINT, cents BIGINT, refunded BIGINT)"
    )
    # Ordered, partially returned twice, cancelled in full and untouched.
    lines = [
        (1, "雪", 5, 1250, [1, 2]),
        (1, "氷", 2, 375, []),
        (1, "雪", 2, 500, [1]),
        (2, "雪", 1, 1250, [1]),
        (2, "氷", 3, 375, [3]),
        (3, "氷", 4, 375, []),
        (3, "雪", 1, 1250, []),
    ]
    for order in (1, 2, 3):
        items = [
            {"sku": sku, "qty": q, "cents": c, "returns": [{"qty": r} for r in rs]}
            for i, sku, q, c, rs in lines
            if i == order
        ]
        doc = json.dumps(
            {
                "items": items,
                "stamp": "2024-02-29T23:59:59.123456+05:30",
                "order_number": 12345678901234567890123456789012345678,
            },
            ensure_ascii=False,
        )
        cur.execute(f"INSERT INTO json_orders SELECT {order}, PARSE_JSON('{doc}')")
    stored = cur.execute(
        """SELECT doc:order_number::NUMBER(38,0) AS n, TO_TIMESTAMP_TZ(doc:stamp::VARCHAR) AS z FROM json_orders"""
    ).fetchall()
    assert len(stored) == 3 and all(
        isinstance(n, Decimal)
        and n == 12345678901234567890123456789012345678
        and z.isoformat() == "2024-02-29T23:59:59.123456+05:30"
        for n, z in stored
    ), stored
    cur.execute("""INSERT INTO expected_lines VALUES
        (1,0,'雪',5,1250,3),(1,1,'氷',2,375,0),(1,2,'雪',2,500,1),(2,0,'雪',1,1250,1),
        (2,1,'氷',3,375,3),(3,0,'氷',4,375,0),(3,1,'雪',1,1250,0)""")
    cur.execute("""CREATE TABLE json_lines AS SELECT o.id AS id,p.index AS line_no,
        p.value:sku::VARCHAR AS sku,MAX(p.value:qty::BIGINT) AS qty,
        MAX(p.value:cents::BIGINT) AS cents,COALESCE(SUM(r.value:qty::BIGINT),0) AS refunded
        FROM json_orders o, LATERAL FLATTEN(INPUT=>o.doc:items) p,
        LATERAL FLATTEN(INPUT=>p.value:returns, OUTER=>TRUE) r
        GROUP BY o.id,p.index,p.value:sku::VARCHAR""")

    def read(table, sql):
        return cur.execute(sql.format(table=table)).fetchall()

    detail = "SELECT id,line_no,sku,qty,cents,refunded FROM {table} ORDER BY id,line_no"
    mart = """SELECT sku,SUM(qty*cents),SUM(refunded*cents),
        SUM((qty-refunded)*cents),SUM(refunded-qty) FROM {table} GROUP BY sku ORDER BY sku"""
    for sql in (detail, mart):
        rows = read("json_lines", sql)
        expected = read("expected_lines", sql)
        assert rows == expected, (rows, expected)
    assert rows == [("氷", 3375, 1125, 2250, -6), ("雪", 9750, 5500, 4250, -4)], rows
    print("OK JSON commerce", rows)
