"""Retrieve only caller-visible Native metrics. Keep the original cursor's query ID."""

import json
import re


def checked_id(qid):
    if not isinstance(qid, str) or not re.fullmatch(r"[a-zA-Z0-9_-]{1,128}", qid):
        raise ValueError("invalid client query ID")
    return qid


def diagnose(cursor, qid):
    """Use a separate history cursor with an active warehouse."""
    qid = checked_id(qid)
    rows = cursor.execute(
        f"SELECT QUERY_ID, PROFILE FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY_BY_USER(QUERY_ID => '{qid}'))"
    ).fetchall()
    if len(rows) != 1 or rows[0][0] != qid:
        raise ValueError("history mismatch")
    plan = json.loads(rows[0][1]) if rows[0][1] else {}
    # Do not total redacted or partial plans, or infer zero for missing counters.
    return {
        "query_id": qid,
        "edge": plan.get("edge"),
        "operators": [
            {
                k: node[k]
                for k in ("op", "depth", "rows", "bytes", "elapsed_ns", "spill_bytes")
                if k in node
            }
            for node in plan.get("nodes") or []
        ],
    }


def verify_ids(cursor, client, ids):
    if not ids or len(set(ids)) != len(ids):
        raise ValueError("missing or duplicate query IDs")
    cursor.execute("USE WAREHOUSE WH")
    for qid in ids:
        info = diagnose(cursor, qid)
        print("TRACK", client, qid, json.dumps(info), flush=True)
