"""Local column graph and bounded SQL quality checks for Native Workbench."""

import json
import re

import sqlglot
from shirokumalh.quality import origins
from sqlglot import exp
from stage6_ids import checked_id


def name(value, parts=1):
    identifiers = value.split(".") if isinstance(value, str) else []
    if len(identifiers) != parts or any(
        not re.fullmatch("[A-Z_][A-Z0-9_]{0,127}", i) for i in identifiers
    ):
        raise ValueError(f"expected simple uppercase name: {value}")
    return value


def projection(table, kind, sql, query_id):
    """One explicit SELECT from one fully qualified source; reject ambiguous scopes."""
    name(table, 3)
    if kind not in ("VIEW", "CTAS", "dbt"):
        raise ValueError(kind)
    trees = [t for t in sqlglot.parse(sql, read="snowflake") if t]
    if len(trees) != 1 or not isinstance(trees[0], exp.Select):
        raise ValueError("single projection required")
    tree = trees[0]
    if any(
        v and k not in ("expressions", "from_") for k, v in tree.args.items()
    ) or tree.find(exp.Star, exp.Subquery, exp.Window, exp.AggFunc):
        raise ValueError("unsupported query scope")
    source = tree.args.get("from_")
    if not source or not isinstance(source.this, exp.Table):
        raise ValueError("missing relation")
    relation = source.this
    if (
        any(q is not tree for q in tree.find_all(exp.Query))
        or tree.find(exp.Exists, exp.Lambda, exp.Anonymous)
        or any(t is not relation for t in tree.find_all(exp.Table))
        or not all(isinstance(part, exp.Identifier) for part in relation.parts)
    ):
        raise ValueError("expected one base relation")
    if any(v and k not in ("this", "db", "catalog") for k, v in relation.args.items()):
        raise ValueError("unsupported relation")
    for ident in tree.find_all(exp.Identifier):
        if ident.quoted:
            name(ident.name)
    parent = name(".".join(i.name.upper() for i in relation.parts), 3)
    nodes = []
    for item in tree.expressions:
        if not isinstance(item, (exp.Alias, exp.Column)):
            raise ValueError("name every output")  # noqa: TRY004 -- malformed SQL projection
        columns = list(item.find_all(exp.Column))
        if not columns or any(col.table or col.db or col.catalog for col in columns):
            raise ValueError("unresolved column")
        inputs = sorted({parent + "." + name(col.name.upper()) for col in columns})
        nodes.append(
            {
                "column": table + "." + name(item.alias_or_name.upper()),
                "kind": kind,
                "inputs": inputs,
                "queryId": checked_id(query_id),
            }
        )
    if len({n["column"] for n in nodes}) != len(nodes):
        raise ValueError("duplicate projection output")
    return nodes


def graph(nodes, sources):
    edges = {node["column"]: node["inputs"] for node in nodes}
    if len(edges) != len(nodes):
        raise ValueError("duplicate output")
    return {key: origins(key, edges, sources) for key in edges}


def check_sql(table, key, column, kind, reference=None, bounds=None):
    name(table, 3)
    name(key)
    name(column)
    if (reference is not None) != (kind == "reference") or (bounds is not None) != (
        kind == "range"
    ):
        raise ValueError("unexpected rule parameters")
    value = f"t.{column}"
    if kind == "required":
        condition = f"{value} IS NULL"
    elif kind == "unique":
        condition = f"{value} IN (SELECT {column} FROM {table} GROUP BY {column} HAVING COUNT(*)>1)"
    elif kind == "range":
        if not isinstance(bounds, (tuple, list)) or len(bounds) != 2:
            raise ValueError("invalid bounds")
        lo, hi = bounds
        if (
            type(lo) is not int
            or type(hi) is not int
            or lo > hi
            or max(abs(lo), abs(hi)) >= 2**53
        ):
            raise ValueError("invalid integer bounds")
        condition = f"({value} < {lo} OR {value} > {hi})"
    elif kind == "reference":
        parent, field = name(reference, 4).rsplit(".", 1)
        condition = f"{value} IS NOT NULL AND NOT EXISTS (SELECT 1 FROM {parent} p WHERE p.{field}={value})"
    else:
        raise ValueError(kind)
    return f"""SELECT t.{key} AS ROW_KEY, {value} AS OBSERVED, COUNT(*) OVER () AS VIOLATIONS
        FROM {table} t WHERE {condition} ORDER BY ROW_KEY, OBSERVED LIMIT 20"""


def inspect_rule(cursor, table, key, column, kind, **kwargs):
    sql = check_sql(table, key, column, kind, **kwargs)
    rows = cursor.execute(sql).fetchall()
    count = int(rows[0][2]) if rows else 0
    if len(rows) != min(20, count) or any(int(r[2]) != count for r in rows):
        raise ValueError("incomplete violation sample")
    return {
        "key": table + "." + key,
        "target": table + "." + column,
        "kind": kind,
        "count": count,
        "queryId": checked_id(cursor.query_id),
        **{k: v for k, v in kwargs.items() if v is not None},
    }, rows


def run_checks(cursor, sources, nodes, checks):
    """Run on a dedicated Native cursor after publication. Pass projections in build order."""
    known = set(sources)
    if (
        len(known) != len(sources)
        or not checks
        or max(map(len, (sources, nodes, checks))) > 256
    ):
        raise ValueError("invalid report size or duplicate source")
    for source in sources:
        name(source, 4)
    for node in nodes:
        if not set(node["inputs"]) <= known or len(node["inputs"]) > 32:
            raise ValueError("expected bounded projections in build order")
        known.add(node["column"])
    graph(nodes, sources)
    for spec in checks:
        check_sql(**spec)
        inputs = {spec["table"] + "." + spec[field] for field in ("column", "key")}
        if spec["kind"] == "reference":
            inputs.add(spec["reference"])
        if not inputs <= known:
            raise ValueError("unregistered check input")
    cursor.execute("ALTER SESSION SET USE_CACHED_RESULT=TRUE")
    rules = [inspect_rule(cursor, **spec)[0] for spec in checks]
    return {"version": 1, "sources": sources, "nodes": nodes, "rules": rules}


def dynamic_nodes(rows, definitions, sources):
    """Convert SHOW DYNAMIC TABLES to edges in caller-declared build order.

    definitions maps a fully qualified model to its (task ID, creation query ID).
    COUNT(*) row dependencies conservatively include every declared input column.
    """
    known = list(sources)
    nodes = []
    for table, (task_id, qid) in definitions.items():
        db, schema, model = name(table, 3).split(".")
        matches = [
            row
            for row in rows
            if tuple(row[:3]) == ("LH_DT_" + model, db, schema) and row[12] == task_id
        ]
        if len(matches) != 1:
            raise ValueError("missing or replaced dynamic task")
        edges = json.loads(matches[0][-1])
        if not edges:
            raise ValueError("empty lineage")
        outputs = []
        for alias, parents in edges.items():
            inputs = []
            for parent in parents:
                if parent.endswith(".*"):
                    members = [s for s in known if s.startswith(parent[:-1])]
                    if not members:
                        raise ValueError("missing source columns")
                    inputs.extend(members)
                elif parent in known:
                    inputs.append(parent)
                else:
                    raise ValueError("unknown dynamic input")
            column = table + "." + name(alias)
            outputs.append(column)
            nodes.append(
                {
                    "column": column,
                    "inputs": list(dict.fromkeys(inputs)),
                    "kind": "DYNAMIC",
                    "queryId": checked_id(qid),
                }
            )
        known.extend(outputs)
    graph(nodes, sources)
    return nodes
