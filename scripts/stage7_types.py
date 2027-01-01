"""Stage 7 Native regressions invoked from the isolated --5-sql suite."""


def nullability(c):
    c.execute("CREATE TABLE lhs(id BIGINT NOT NULL, n BIGINT)")
    c.execute("CREATE TABLE rhs(id BIGINT NOT NULL)")
    c.execute("INSERT INTO lhs VALUES (1, 2),(2, NULL)")
    c.execute("INSERT INTO rhs VALUES (1),(3)")
    key_type = c.execute("DESC TABLE lhs").fetchone()[1]
    for name, join in (
        ("using_key", "LEFT JOIN rhs USING(id)"),
        ("natural_key", "NATURAL LEFT JOIN rhs"),
    ):
        c.execute(
            f"CREATE VIEW {name} AS SELECT id, rhs.id AS right_id FROM lhs {join}"
        )
        desc = c.execute("DESC VIEW " + name).fetchall()
        if [(r[1], r[3]) for r in desc] != [(key_type, "N"), (key_type, "Y")]:
            raise AssertionError((name, desc))
    cases = [
        ("SELECT id,n FROM lhs", [False, True], [(1, 2), (2, None)]),
        ("INNER", [False, False], [(1, 1)]),
        ("LEFT", [False, True], [(1, 1), (2, None)]),
        ("RIGHT", [True, False], [(1, 1), (None, 3)]),
        ("FULL OUTER", [True, True], [(1, 1), (2, None), (None, 3)]),
    ]
    for i, (kind, flags, want) in enumerate(cases):
        sql = (
            kind
            if i == 0
            else f"SELECT l.id AS x,r.id AS y FROM lhs l {kind} JOIN rhs r ON l.id=r.id"
        )
        c.execute(f"CREATE VIEW nv{i} AS {sql}")
        c.execute(f"CREATE TABLE nt{i} AS {sql}")
        for obj in (f"VIEW nv{i}", f"TABLE nt{i}"):
            desc = c.execute("DESC " + obj).fetchall()
            if [r[3] for r in desc] != ["Y" if n else "N" for n in flags]:
                raise AssertionError((kind, obj, desc))
        for q in (sql, f"SELECT * FROM nv{i}", f"SELECT * FROM nt{i}"):
            rows = c.execute(q).fetchall()
            if (
                sorted(rows, key=str) != sorted(want, key=str)
                or [f.nullable for f in c.arrow_table.schema] != flags
                or [x[6] for x in c.description] != flags
            ):
                raise AssertionError((q, rows, c.description))
    print(
        "PASS nullability on direct columns and four joins across SELECT, VIEW and CTAS"
    )


def dynamic_round(c):
    from decimal import Decimal as D

    import pyarrow as pa

    c.execute("CREATE TABLE nums(id BIGINT, n NUMBER(38,2), k BIGINT)")
    c.execute("""INSERT INTO nums VALUES (1,2.50,0),(2,-2.50,0),(3,125.00,-1),
        (4,9007199254740993.15,1),(5,1.23,38),(6,1.00,NULL),(7,NULL,2)""")
    query = """SELECT id,ROUND(n,k,'HALF_TO_EVEN') AS e,ROUND(n,k) AS a FROM nums"""
    c.execute("CREATE VIEW nr AS " + query)
    c.execute("CREATE TABLE nr_copy AS SELECT * FROM nr")
    want = [
        (1, D(2), D(3)),
        (2, D(-2), D(-3)),
        (3, D(120), D(130)),
        (4, D("9007199254740993.20"), D("9007199254740993.20")),
        (5, D("1.23"), D("1.23")),
        (6, None, None),
        (7, None, None),
    ]
    for obj in ("VIEW nr", "TABLE nr_copy"):
        if [r[1].replace(" ", "") for r in c.execute("DESC " + obj).fetchall()][1:] != [
            "NUMBER(38,2)"
        ] * 2:
            raise AssertionError(obj)
    for sql in (query, "SELECT * FROM nr", "SELECT * FROM nr_copy"):
        rows = c.execute(sql + " ORDER BY id").fetchall()
        if rows != want or c.arrow_table.schema.types[1:] != [pa.decimal128(38, 2)] * 2:
            raise AssertionError((sql, rows, c.arrow_table.schema))
    print("PASS dynamic decimal ROUND values and result scales")


def dst(c):
    import shirokumalh as lh

    c.execute("ALTER SESSION SET TIMEZONE='America/New_York'")
    try:
        c.execute("CREATE TABLE walls(id BIGINT, txt VARCHAR)")
        c.execute("""INSERT INTO walls VALUES (1,'2024-11-03 01:30:00'),(2,'2024-11-03T01:30:00-05:00'),
            (3,'2024-03-10 02:30:00'),(4,'bad'),(5,NULL)""")
        q = "SELECT id,TRY_TO_TIMESTAMP_LTZ(txt) AS z FROM walls"
        c.execute("CREATE VIEW wall_v AS " + q)
        c.execute("CREATE TABLE wall_t AS SELECT * FROM wall_v")
        for sql in (q, "SELECT * FROM wall_v", "SELECT * FROM wall_t"):
            rows = c.execute(sql + " ORDER BY id").fetchall()
            actual = [v.isoformat() if v is not None else None for _, v in rows]
            if actual != [
                "2024-11-03T01:30:00-04:00",
                "2024-11-03T01:30:00-05:00",
                None,
                None,
                None,
            ]:
                raise AssertionError((sql, actual))
        for expr in ("'2024-11-03 01:30:00'", "TIMESTAMP '2024-11-03 01:30:00'"):
            result = c.execute(f"SELECT TO_TIMESTAMP_LTZ({expr})").fetchone()[0]
            if result.isoformat() != "2024-11-03T01:30:00-04:00":
                raise AssertionError(result)
        if c.execute(
            "SELECT TRY_TO_TIMESTAMP_LTZ(TIMESTAMP '2024-03-10 02:30:00')"
        ).fetchone() != (None,):
            raise AssertionError("NTZ gap was not converted to NULL")
        try:
            c.execute("SELECT TO_TIMESTAMP_LTZ('2024-03-10 02:30:00')")
        except lh.Error as exc:
            if "nonexistent" not in str(exc).lower():
                raise
        else:
            raise AssertionError("nonexistent local time accepted")
    finally:
        c.execute("ALTER SESSION SET TIMEZONE='UTC'")
    print("PASS DST gaps, folds and explicit offsets across SELECT, VIEW and CTAS")


def integer_round(c):
    """Gap 26: integer operands must not be coerced through binary floats."""
    from decimal import Decimal

    import pyarrow as pa
    import shirokumalh as lh

    cases = [
        ("9007199254740993", 9007199254740993),
        ("CAST('-9223372036854775808' AS BIGINT),-1", -9223372036854775810),
        ("NULL::BIGINT,1,'HALF_TO_EVEN'", None),
        ("25::BIGINT,NULL,'HALF_AWAY_FROM_ZERO'", None),
        ("9223372036854775807,0", 9223372036854775807),
        ("9223372036854775807,-1", 9223372036854775810),
        ("(-9223372036854775807),-1", -9223372036854775810),
        ("90071992547409925,-1", 90071992547409930),
        ("90071992547409925,-1,'HALF_TO_EVEN'", 90071992547409920),
        ("(-25),-1,'HALF_TO_EVEN'", -20),
        ("(-25),-1,'HALF_AWAY_FROM_ZERO'", -30),
        ("25::BIGINT,38", 25),
        ("25::BIGINT,-38", 0),
        ("NULL::BIGINT,2", None),
        ("1::BIGINT,NULL", None),
        ("1::BIGINT,39", "range"),
        ("1::BIGINT,-39", "range"),
    ]
    misses = []
    for args, expected in cases:
        try:
            value = c.execute(f"SELECT ROUND({args}) AS v").fetchone()[0]
        except lh.Error as exc:
            if expected != "range" or exc.code != "NUMERIC_VALUE_OUT_OF_RANGE":
                misses.append((args, str(exc)))
        else:
            if (
                value != expected
                or (value is not None and not isinstance(value, Decimal))
                or c.arrow_table.schema.types != [pa.decimal128(38, 0)]
            ):
                misses.append((args, value, str(c.arrow_table.schema)))
    print("GAP 26", len(cases), len(misses), misses, flush=True)
    if misses:
        raise AssertionError(misses)
    c.execute("CREATE TABLE int_scale(id BIGINT,n BIGINT,k BIGINT)")
    c.execute(
        "INSERT INTO int_scale VALUES(1,90071992547409925,-1),(2,-25,-1),(3,1,NULL),(4,NULL,1)"
    )
    query = "SELECT id,ROUND(n,k) AS a,ROUND(n,k,'HALF_TO_EVEN') AS e FROM int_scale"
    c.execute("CREATE VIEW int_v AS " + query)
    c.execute("CREATE TABLE int_t AS SELECT * FROM int_v")
    for sql in (query, "SELECT * FROM int_v", "SELECT * FROM int_t"):
        rows = c.execute(sql + " ORDER BY id").fetchall()
        if (
            rows
            != [
                (1, 90071992547409930, 90071992547409920),
                (2, -30, -20),
                (3, None, None),
                (4, None, None),
            ]
            or c.arrow_table.schema.types[1:] != [pa.decimal128(38, 0)] * 2
        ):
            raise AssertionError((sql, rows, c.arrow_table.schema))
    for obj in ("VIEW int_v", "TABLE int_t"):
        if [r[1].replace(" ", "") for r in c.execute("DESC " + obj).fetchall()][1:] != [
            "NUMBER(38,0)"
        ] * 2:
            raise AssertionError(obj)
    for scale in (-39, 39):
        try:
            c.execute(
                f"SELECT ROUND(n,k,'HALF_TO_EVEN') FROM (VALUES(15,{scale})) t(n,k)"
            ).fetchall()
        except lh.Error as exc:
            if exc.code != "NUMERIC_VALUE_OUT_OF_RANGE":
                raise
        else:
            raise AssertionError(scale)
    for alias in ("INT", "INTEGER", "SMALLINT", "TINYINT", "BYTEINT"):
        view = "round_" + alias
        c.execute(
            f"CREATE VIEW {view} AS SELECT ROUND(CAST(n AS {alias}),k,'HALF_AWAY_FROM_ZERO') AS a FROM int_scale WHERE id=2"
        )
        if c.execute("DESC VIEW " + view).fetchone()[1].replace(
            " ", ""
        ) != "NUMBER(38,0)" or c.execute("SELECT * FROM " + view).fetchall() != [
            (-30,)
        ]:
            raise AssertionError(alias)
    print("PASS integer aliases, metadata and dynamic range")


def integer_aliases(c):
    """Gap 27. Signed aliases use the same local range as Iceberg Long."""
    import pyarrow as pa

    checked = 0
    for name, limit in (
        ("BYTEINT", 128),
        ("TINYINT", 128),
        ("SMALLINT", 32768),
        ("INT", 2**31),
        ("INTEGER", 2**31),
        ("BIGINT", 2**63 - 1),
    ):
        for literal, expected in (
            (str(limit), limit),
            (str(-limit - 1), -limit - 1),
            ("9223372036854775807", 2**63 - 1),
            ("9223372036854775808", None),
            ("-9223372036854775809", None),
        ):
            sql = f"SELECT TRY_CAST('{literal}' AS {name}) AS v"
            rows = c.execute(sql).fetchall()
            if rows != [(expected,)] or c.arrow_table.schema.types != [pa.int64()]:
                raise AssertionError((sql, rows, c.arrow_table.schema))
            checked += 1
    c.execute(
        "CREATE VIEW wide_alias AS SELECT CAST(2147483648 AS INT) AS x, CAST(-129 AS BYTEINT) AS y"
    )
    c.execute("CREATE TABLE wide_copy AS SELECT * FROM wide_alias")
    for table in ("wide_alias", "wide_copy"):
        if (
            c.execute(f"SELECT * FROM {table}").fetchall() != [(2147483648, -129)]
            or c.arrow_table.schema.types != [pa.int64()] * 2
        ):
            raise AssertionError(table)
    print("GAP 27", checked, "PASS + VIEW/CTAS", flush=True)


def wide_integers(c):
    """Gap 28. Conversion aliases preserve 38 digits through the catalog."""
    from decimal import Decimal

    import pyarrow as pa

    maximum = "9" * 38
    overflow = "1" + "0" * 38
    cases = []
    for name in ("NUMBER", "NUMERIC", "DECIMAL"):
        for prefix in ("TO_", "TRY_TO_"):
            fn = prefix + name
            for raw in (maximum, "-" + maximum, "9223372036854775808"):
                cases.append((f"{fn}('{raw}')", Decimal(raw), 0))
            cases.append(
                (
                    f"{fn}('123456789012345678901234567890123456.78',38,2)",
                    Decimal("123456789012345678901234567890123456.78"),
                    2,
                )
            )
            if prefix == "TRY_TO_":
                cases.append((f"{fn}('{overflow}',38,0)", None, 0))
                cases.append((f"{fn}('-{overflow}',38,0)", None, 0))
    query = "SELECT " + ",".join(
        f"{expr} AS n{i}" for i, (expr, _, _) in enumerate(cases)
    )
    c.execute("CREATE VIEW exact_v AS " + query)
    c.execute("CREATE TABLE exact_t AS SELECT * FROM exact_v")
    for source in ("VIEW exact_v", "TABLE exact_t"):
        types = [
            row[1].replace(" ", "") for row in c.execute("DESC " + source).fetchall()
        ]
        if types != [f"NUMBER(38,{s})" for _, _, s in cases]:
            raise AssertionError((source, types))
    for sql in (query, "SELECT * FROM exact_v", "SELECT * FROM exact_t"):
        rows = c.execute(sql).fetchall()
        if rows != [tuple(v for _, v, _ in cases)] or c.arrow_table.schema.types != [
            pa.decimal128(38, s) for _, _, s in cases
        ]:
            raise AssertionError((sql, rows, c.arrow_table.schema))
    print("GAP 28", len(cases), "PASS + VIEW/CTAS", flush=True)


def integer_profile(c):
    """Gap 29. Explicit cast profile, with a 64-bit default for legacy clients."""
    from decimal import Decimal

    import pyarrow as pa

    hi = "9" * 38
    overflow = "1" + "0" * 38
    cases = []
    for alias in ("INT", "INTEGER", "BIGINT", "SMALLINT", "TINYINT", "BYTEINT"):
        cases.extend(
            [
                (f"CAST('{hi}' AS {alias})", Decimal(hi)),
                (f"'-{hi}'::{alias}", Decimal("-" + hi)),
                (f"TRY_CAST('9223372036854775808' AS {alias})", Decimal(2**63)),
                (f"TRY_CAST('{overflow}' AS {alias})", None),
                (f"TRY_CAST(NULL AS {alias})", None),
            ]
        )
    query = "SELECT " + ",".join(f"{expr} AS n{i}" for i, (expr, _) in enumerate(cases))
    c.execute("ALTER SESSION SET INTEGER_MODE = 'NUMBER38'")
    try:
        if c.execute(
            "/* dbt */ SELECT TRY_CAST('9223372036854775808' AS INT)"
        ).fetchone() != (Decimal(2**63),):
            raise AssertionError("tagged SELECT")
        c.execute("CREATE WAREHOUSE FORECAST")
        c.execute("CREATE TABLE integer_direct AS " + query)
        c.execute("CREATE VIEW integer_v AS " + query)
        c.execute("CREATE TABLE integer_t AS SELECT * FROM integer_v")
        for sql in (
            query,
            "SELECT * FROM integer_v",
            "SELECT * FROM integer_t",
            "SELECT * FROM integer_direct",
        ):
            if c.execute(sql).fetchall() != [
                tuple(v for _, v in cases)
            ] or c.arrow_table.schema.types != [pa.decimal128(38, 0)] * len(cases):
                raise AssertionError((sql, c.arrow_table.schema))
        for obj in ("VIEW integer_v", "TABLE integer_t", "TABLE integer_direct"):
            actual = [
                r[1].replace(" ", "") for r in c.execute("DESC " + obj).fetchall()
            ]
            if actual != ["NUMBER(38,0)"] * len(cases):
                raise AssertionError((obj, actual))
    finally:
        c.execute("ALTER SESSION SET INTEGER_MODE = 'LONG'")
    if c.execute("SELECT TRY_CAST('9223372036854775808' AS INT)").fetchone() != (None,):
        raise AssertionError("integer mode leak")
    print("GAP 29", len(cases), "PASS + VIEW/CTAS", flush=True)


def integer_storage(c):
    """Gap 30: six aliases, exact storage, implicit assignment and arithmetic."""
    from decimal import Decimal

    import pyarrow as pa

    aliases = ("INT", "INTEGER", "BIGINT", "SMALLINT", "TINYINT", "BYTEINT")
    high = 10**37 + 123
    cols = ",".join(f"n{i} {a}" for i, a in enumerate(aliases))
    c.execute("ALTER SESSION SET INTEGER_MODE = 'NUMBER38'")
    try:
        c.execute(f"CREATE TABLE wide_store ({cols})")
        types = [
            r[1].replace(" ", "") for r in c.execute("DESC TABLE wide_store").fetchall()
        ]
        if types != ["NUMBER(38,0)"] * 6:
            raise AssertionError(types)
        c.execute("INSERT INTO wide_store VALUES (" + ",".join([str(high)] * 6) + ")")
        c.execute(
            "INSERT INTO wide_store VALUES (" + ",".join([f"'{-high}'"] * 6) + ")"
        )
        c.execute("INSERT INTO wide_store VALUES (NULL,NULL,NULL,NULL,NULL,NULL)")
        exprs = [
            f"n{i}{op}" for i in range(6) for op in ("", "+1", "-1", "*2", " + '2'")
        ]
        rows = c.execute(
            "SELECT " + ",".join(exprs) + " FROM wide_store ORDER BY n0 NULLS LAST"
        ).fetchall()
        for row, x in zip(rows, (-high, high, None), strict=True):
            want = (
                [None] * 5
                if x is None
                else [Decimal(z) for z in (x, x + 1, x - 1, x * 2, x + 2)]
            )
            if list(row) != want * 6:
                raise AssertionError((row[:5], want))
        if c.arrow_table.schema.types != [pa.decimal128(38, 0)] * 30:
            raise AssertionError(c.arrow_table.schema)
        import shirokumalh as lh

        c.execute("UPDATE wide_store SET n0=n0+1 WHERE n0>0")
        if c.execute("SELECT n0 FROM wide_store WHERE n0>0").fetchone() != (
            Decimal(high + 1),
        ):
            raise AssertionError("wide UPDATE")
        actual = c.execute("SELECT n1/1000000 FROM wide_store WHERE n1>0").fetchone()
        if actual != (Decimal(str(high) + "e-6"),):
            raise AssertionError(actual)
        for sql in (
            "SELECT n1*10 FROM wide_store",
            "INSERT INTO wide_store(n0) VALUES ('" + "9" * 39 + "')",
        ):
            try:
                c.execute(sql).fetchall()
            except lh.Error as exc:
                expected = (
                    "NUMERIC_VALUE_OUT_OF_RANGE"
                    if sql.startswith("SELECT")
                    else "INVALID_VALUE_FOR_TYPE"
                )
                if exc.code != expected:
                    raise
            else:
                raise AssertionError("overflow accepted " + sql)
        if c.execute("SELECT COUNT(*) FROM wide_store").fetchone() != (3,):
            raise AssertionError("failed insert changed row count")
        if c.execute(
            "SELECT 9223372036854775807 + 1, 4000000000 * 4000000000"
        ).fetchone() != (Decimal(2**63), Decimal(16 * 10**18)):
            raise AssertionError("literal arithmetic")
        if c.execute(
            "SELECT n1 % ('2'), n1 + (-'2') FROM wide_store WHERE n1>0"
        ).fetchone() != (Decimal(1), Decimal(high - 2)):
            raise AssertionError("nested integer operands")
        print("GAP 30 30 PASS", flush=True)
    finally:
        c.execute("RESET PUBLICATION SESSION")
