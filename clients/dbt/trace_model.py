"""Value dependencies for the local dbt project's explicit, flat projections."""

import json
from pathlib import Path

from sqlglot import exp, parse_one
from sqlglot.lineage import lineage


def record(directory):
    directory = Path(directory)
    manifest, results = [
        json.loads((directory / name).read_text())
        for name in ("manifest.json", "run_results.json")
    ]
    invocation = results["metadata"]["invocation_id"]
    if not invocation or invocation != manifest["metadata"]["invocation_id"]:
        raise ValueError("mixed dbt invocations")
    events = []
    for result in results["results"]:
        node = manifest["nodes"][result["unique_id"]]
        parents = node["depends_on"].get("nodes", [])
        event = {
            "node": node["unique_id"],
            "parents": parents,
            "status": result["status"],
            "query": result["adapter_response"]["query_id"],
        }
        if node["resource_type"] == "model":
            sql = node["compiled_code"]
            tree = parse_one(sql)
            columns = {}
            for name in tree.named_selects:
                branches = lineage(name, sql, schema={}).walk()
                columns[name] = sorted(
                    {
                        n.expression.name + "." + n.name.split(".")[-1]
                        for n in branches
                        if isinstance(n.expression, exp.Table)
                    }
                )
            event.update(table=node["alias"], columns=columns)
        events.append(event)
    # Expand value dependencies across the models built by this invocation.
    models = {e["table"]: e["columns"] for e in events if "table" in e}

    def origins(column, path):
        if column in path:
            raise ValueError("cyclic column dependency")
        table, field = column.split(".", 1)
        if table not in models:
            return {column}
        return set().union(*(origins(c, path | {column}) for c in models[table][field]))

    for event in events:
        if "table" in event:
            event["origins"] = {
                field: sorted(origins(event["table"] + "." + field, set()))
                for field in event["columns"]
            }
    (directory / "lineage.json").write_text(
        json.dumps({"invocation": invocation, "events": events}, indent=2) + "\n"
    )
    return events
