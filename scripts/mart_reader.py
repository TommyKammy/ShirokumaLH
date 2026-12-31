"""Resolve the committed pair once per dashboard or SQL refresh."""


def names(generation):
    if type(generation) is not int or generation < 0:
        raise ValueError("Invalid generation")
    return f"PUB_FACT_{generation}", f"PUB_SUMMARY_{generation}"


def pin(c):
    rows = c.execute("SELECT batch_id FROM mart_done ORDER BY batch_id").fetchall()
    if any(type(row[0]) is not int or row[0] != i for i, row in enumerate(rows, 1)):
        raise RuntimeError("Invalid publication history")
    return names(len(rows))
