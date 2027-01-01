"""Stage 7 Native regressions invoked from the isolated --5-sql suite."""


def nullability(c):
    c.execute("CREATE TABLE lhs(id BIGINT NOT NULL, n BIGINT)")
    c.execute("CREATE TABLE rhs(id BIGINT NOT NULL)")
    c.execute("INSERT INTO lhs VALUES (1, 2),(2, NULL)")
    c.execute("INSERT INTO rhs VALUES (1),(3)")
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
