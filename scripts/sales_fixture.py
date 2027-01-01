"""Deterministic local Native sales data for scale probes."""


def load(c, size, *, categories=False):
    key = "category" if categories else "bucket"
    group = "id%4" if categories else "CAST(FLOOR(id/10000) AS BIGINT)"
    c.execute(
        f"CREATE TABLE sales(id BIGINT,{key} BIGINT,cents BIGINT, units BIGINT, tag BIGINT)"
    )
    digits = ",".join(f"({i})" for i in range(10))
    step = 500000 if size <= 10000000 else 1000000
    source = " CROSS JOIN ".join(f"digits d{i}" for i in range(6))
    val = "+".join(f"{10**i}*d{i}.n" for i in range(6))
    for start in range(0, size, step):
        c.execute(f"""INSERT INTO sales WITH digits AS (SELECT * FROM (VALUES {digits}) t(n)), seq AS
        (SELECT {start}+{val} AS id FROM {source} WHERE {val}<{step})
        SELECT id,{group},id%997,id%7,0 FROM seq ORDER BY id""")
        if start % 10000000 == 0:
            print("loaded", start + step, flush=True)
    return size // step
