"""Resolve the committed tables once per dashboard or SQL refresh."""

import re

DEFAULT_TABLES = ("FACT", "SUMMARY")


def names(generation, *, tables=DEFAULT_TABLES):
    if type(generation) is not int or generation < 0:
        raise ValueError("Invalid generation")
    if (
        not isinstance(tables, tuple)
        or not tables
        or any(
            type(t) is not str or not re.fullmatch("[a-zA-Z_][a-zA-Z_0-9]*", t)
            for t in tables
        )
    ):
        raise ValueError("Expected simple table identifiers")
    targets = tuple(f"PUB_{t.upper()}_{generation}" for t in tables)
    if len(set(targets)) != len(targets):
        raise ValueError("Duplicate table")
    return targets


def pin(c, *, generation=None, qualified=False, tables=DEFAULT_TABLES):
    table = "GD.S.MART_DONE" if qualified else "mart_done"
    rows = c.execute(f"SELECT batch_id FROM {table} ORDER BY batch_id").fetchall()
    if any(type(row[0]) is not int or row[0] != i for i, row in enumerate(rows, 1)):
        raise RuntimeError("Invalid publication history")
    if generation is None:
        generation = len(rows)
    targets = names(generation, tables=tables)
    if generation > len(rows):
        raise ValueError("Generation not published")
    return targets
