#!/usr/bin/env python3
"""End-to-end BI fixture/live check for ShirokumaLH + SQLAlchemy + Superset.

Install the local package first (regular PEP 517 install; no external fetch):

    uv pip install --python "$BI_PYTHON" --no-deps --no-build-isolation --offline clients/bi

Fixture mode (default, no external services or secrets on disk):

    "$BI_PYTHON" clients/bi/tests/bi_e2e.py --mode fixture

Real Python-client fixture mode:

    "$BI_PYTHON" clients/bi/tests/bi_e2e.py --mode fixture --fixture-client real

Live mode consumes the child environment supplied by scripts/stage3c-live*:

    LH_URL LH_TARGET=native|workers LH_PAT LH_PAT2 LH_ADMIN_TOKEN LH_TABLE

The live flow runs against the real SQL API and the real ``clients/python``
``shirokumalh`` client once that integration is ready.  Tokens are passed only
through child environments and are never printed or written into the Superset
metadata DB, URIs, or screenshots.  Screenshots default to a temporary
directory created with ``tempfile.mkdtemp`` unless ``--evidence-dir`` or
``LH_BI_EVIDENCE_DIR`` is given.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from decimal import Decimal, InvalidOperation
from pathlib import Path
from typing import Any
from urllib.parse import urlencode, urlparse

HERE = Path(__file__).resolve().parent
BI_DIR = HERE.parent
REPO_ROOT = BI_DIR.parents[1]
TESTS_DIR = HERE
STUBS_DIR = HERE / "stubs"

if str(TESTS_DIR) not in sys.path:
    sys.path.insert(0, str(TESTS_DIR))

import requests  # noqa: E402

from superset_harness import SupersetFixtureServer  # noqa: E402


# ---------------------------------------------------------------------------
# Small helpers
# ---------------------------------------------------------------------------
def require(condition: Any, message: str) -> None:
    if not condition:
        raise AssertionError(message)


def sanitize(text: str, secrets_list: list[str]) -> str:
    result = str(text)
    for secret in secrets_list:
        if secret:
            result = result.replace(secret, "[REDACTED]")
    return result


def quote_ident(name: str) -> str:
    return '"' + name.replace('"', '""') + '"'


def qualified_sql(parts: tuple[str, str, str]) -> str:
    return ".".join(quote_ident(part) for part in parts)


def split_qualified_name(name: str) -> tuple[str, str, str]:
    parts: list[str] = []
    current: list[str] = []
    in_quote = False
    i = 0
    while i < len(name):
        ch = name[i]
        if ch == '"':
            if in_quote and i + 1 < len(name) and name[i + 1] == '"':
                current.append('"')
                i += 2
                continue
            in_quote = not in_quote
        elif ch == "." and not in_quote:
            parts.append("".join(current).strip())
            current = []
        else:
            current.append(ch)
        i += 1
    if current or name.endswith("."):
        parts.append("".join(current).strip())
    parts = [part.strip().strip('"') if part.startswith('"') and part.endswith('"') else part for part in parts]
    if len(parts) != 3 or not all(parts):
        raise ValueError("LH_TABLE must be a fully qualified three-part name CATALOG.SCHEMA.TABLE")
    return parts[0], parts[1], parts[2]


def normalize_number(value: Any) -> Decimal | None:
    if value is None:
        return None
    try:
        return Decimal(str(value))
    except (InvalidOperation, ValueError):
        return None


def normalize_group_key(value: Any) -> str | None:
    if value is None:
        return None
    if isinstance(value, bytes):
        return value.hex()
    return str(value)


def sql_literal(value: Any) -> str:
    if value is None:
        return "NULL"
    if isinstance(value, bool):
        return "TRUE" if value else "FALSE"
    if isinstance(value, (int, float, Decimal)):
        return format(value, "f") if isinstance(value, Decimal) else str(value)
    return "'" + str(value).replace("'", "''") + "'"


def default_insert_literal(column_name: str, type_name: str, nullable: bool) -> str:
    """Deterministic value for a required or selected column in synthetic data."""
    t = (type_name or "").strip().upper()
    if t.startswith(("NUMBER", "DECIMAL", "NUMERIC", "INT", "BIGINT", "SMALLINT", "TINYINT", "BYTEINT", "FLOAT", "DOUBLE", "REAL")):
        return "1"
    if t.startswith(("BOOLEAN", "BOOL")):
        return "TRUE"
    if t.startswith("DATE"):
        return "CAST('2026-01-01' AS DATE)"
    if t.startswith("TIME") and not t.startswith("TIMESTAMP"):
        return "CAST('00:00:00' AS TIME)"
    if t.startswith("TIMESTAMP"):
        return "CAST('2026-01-01 00:00:00' AS TIMESTAMP)"
    if t.startswith(("BINARY", "VARBINARY")):
        return "TO_BINARY('00', 'HEX')"
    if t.startswith(("VARIANT", "OBJECT")):
        return "PARSE_JSON('{}')"
    if t.startswith("ARRAY"):
        return "PARSE_JSON('[]')"
    # VARCHAR/CHAR(1) and unknown text-like columns fit a two-character value.
    if t.startswith(("VARCHAR", "STRING", "TEXT", "CHAR", "CHARACTER")):
        return "'lh'"
    return "'lh'"


def is_numeric_type(type_name: str) -> bool:
    return bool(
        re.match(
            r"^\s*(?:NUMBER|DECIMAL|DEC|NUMERIC|INT|INTEGER|BIGINT|SMALLINT|TINYINT|BYTEINT|FLOAT\d*|DOUBLE|REAL)\b",
            str(type_name or ""),
            re.I,
        )
    )


def is_string_type(type_name: str) -> bool:
    return bool(
        re.match(r"^\s*(?:VARCHAR|STRING|TEXT|CHAR|CHARACTER)\b", str(type_name or ""), re.I)
    )


def arrow_rows(table: Any) -> tuple[list[str], list[list[Any]]]:
    names = [str(name) for name in table.column_names]
    columns = [table.column(i).to_pylist() for i in range(table.num_columns)]
    if not columns:
        return names, []
    return names, [list(row) for row in zip(*columns)]


def col_index(names: list[str], wanted: str, fallback: int | None = None) -> int:
    for index, name in enumerate(names):
        if name.lower() == wanted.lower():
            return index
    if fallback is not None and fallback < len(names):
        return fallback
    raise AssertionError(f"column {wanted!r} is missing from Arrow/result columns")


def dict_row(names: list[str], row: list[Any], mapping: dict[str, str]) -> dict[str, Any]:
    out: dict[str, Any] = {}
    for alias, actual in mapping.items():
        idx = col_index(names, actual)
        out[alias] = row[idx] if idx < len(row) else None
    return out


# ---------------------------------------------------------------------------
# Superset REST API client (admin UI JWT only in memory)
# ---------------------------------------------------------------------------
class SupersetApi:
    def __init__(self, base_url: str, username: str, password: str) -> None:
        self.base_url = base_url.rstrip("/")
        self._username = username
        self._password = password
        self._token: str | None = None
        self._http = requests.Session()
        self._http.trust_env = False
        self.responses: list[str] = []

    def __repr__(self) -> str:
        return f"<SupersetApi {self.base_url}>"

    def login(self) -> None:
        response = self._http.post(
            self.base_url + "/api/v1/security/login",
            json={
                "username": self._username,
                "password": self._password,
                "provider": "db",
                "refresh": True,
            },
            timeout=60,
        )
        require(response.status_code == 200, f"Superset login failed with HTTP {response.status_code}")
        body = response.json()
        require(isinstance(body.get("access_token"), str) and body["access_token"], "Superset login did not return access_token")
        self._token = body["access_token"]

    def _headers(self) -> dict[str, str]:
        require(self._token is not None, "Superset API is not logged in")
        return {"Authorization": "Bearer " + self._token, "Accept": "application/json"}

    def _check(self, response: requests.Response, expected: int | tuple[int, ...], label: str) -> Any:
        expected_tuple = (expected,) if isinstance(expected, int) else expected
        text = response.text
        self.responses.append(text[:20000])
        if response.status_code not in expected_tuple:
            raise AssertionError(
                f"{label}: expected HTTP {expected_tuple}, got {response.status_code}: {text[:1000]}"
            )
        try:
            return response.json()
        except ValueError:
            return text

    def request(self, method: str, path: str, expected: int | tuple[int, ...] = 200, **kwargs: Any) -> Any:
        response = self._http.request(
            method,
            self.base_url + path,
            headers=self._headers(),
            timeout=120,
            **kwargs,
        )
        if method == "POST" and path == "/api/v1/chart/data":
            ids = response.headers.get("X-Fixture-Query-Ids", "")
            self.chart_ids = [qid for qid in ids.split(",") if qid]
        return self._check(response, expected, f"{method} {path}")

    def create_database(self, database_name: str, sqlalchemy_uri: str) -> dict[str, Any]:
        payload = {
            "database_name": database_name,
            "sqlalchemy_uri": sqlalchemy_uri,
            "expose_in_sqllab": True,
            "allow_run_async": False,
            "allow_file_upload": False,
            "allow_ctas": False,
            "allow_cvas": False,
            "allow_dml": False,
            "extra": json.dumps(
                {
                    "engine_params": {},
                    "metadata_params": {},
                    "metadata_cache_timeout": {},
                    "schemas_allowed_for_file_upload": [],
                }
            ),
        }
        result = self.request("POST", "/api/v1/database/", expected=201, json=payload)
        return result

    def catalogs(self, database_id: int) -> list[str]:
        body = self.request("GET", f"/api/v1/database/{database_id}/catalogs/")
        return [str(item) for item in body.get("result", [])]

    def schemas(self, database_id: int, catalog: str) -> list[str]:
        body = self.request(
            "GET",
            f"/api/v1/database/{database_id}/schemas/",
            params={"q": f"(catalog:{catalog})"},
        )
        return [str(item) for item in body.get("result", [])]

    def tables(self, database_id: int, catalog: str, schema: str) -> list[str]:
        body = self.request(
            "GET",
            f"/api/v1/database/{database_id}/tables/",
            params={"q": f"(schema_name:{schema},catalog_name:{catalog})"},
        )
        return [str(item["value"]) for item in body.get("result", []) if isinstance(item, dict) and "value" in item]

    def create_dataset(self, database_id: int, catalog: str, schema: str, table: str) -> dict[str, Any]:
        body = self.request(
            "POST",
            "/api/v1/dataset/",
            expected=201,
            json={
                "database": database_id,
                "catalog": catalog,
                "schema": schema,
                "table_name": table,
            },
        )
        return body

    def get_dataset(self, dataset_id: int) -> dict[str, Any]:
        return self.request("GET", f"/api/v1/dataset/{dataset_id}")["result"]

    def refresh_dataset(self, dataset_id: int) -> None:
        self.request("PUT", f"/api/v1/dataset/{dataset_id}/refresh")

    def create_chart(self, dataset_id: int, chart_name: str, params: dict[str, Any], query_context: dict[str, Any]) -> int:
        body = self.request(
            "POST",
            "/api/v1/chart/",
            expected=201,
            json={
                "slice_name": chart_name,
                "viz_type": "table",
                "datasource_id": dataset_id,
                "datasource_type": "table",
                "params": json.dumps(params),
                "query_context": json.dumps(query_context),
            },
        )
        return int(body["id"])

    def get_chart(self, chart_id: int) -> dict[str, Any]:
        return self.request("GET", f"/api/v1/chart/{chart_id}")["result"]

    def chart_data(self, chart_id: int, *, force: bool = True) -> dict[str, Any]:
        return self.post_chart_data(self.get_chart(chart_id)["query_context"], force=force)

    def post_chart_data(self, saved_context: str, *, force: bool, where: str | None = None) -> dict[str, Any]:
        query_context = json.loads(saved_context)
        if where is not None:
            query, = query_context["queries"]
            require(not query["extras"].get("where"), "cannot replace a saved filter")
            query["extras"]["where"] = where
        query_context["force"] = force
        query_context["result_type"] = "full"
        query_context["result_format"] = "json"
        body = self.request("POST", "/api/v1/chart/data", json=query_context)
        results = body.get("result")
        require(isinstance(results, list) and results, "chart data response has no result")
        first = results[0]
        require(first.get("status") == "success", f"chart data status was {first.get('status')}: {first.get('error')}")
        return first


# ---------------------------------------------------------------------------
# Python client (documented contract) usage
# ---------------------------------------------------------------------------
def admin_arrow_table(lh_module: Any, api_url: str, token: str, sql: str) -> Any:
    connection = lh_module.connect(api_url, token=token)
    try:
        cursor = connection.cursor().execute(sql)
        return cursor.fetch_arrow_table()
    finally:
        connection.close()


def describe_table(lh_module: Any, api_url: str, token: str, table_parts: tuple[str, str, str]) -> list[dict[str, Any]]:
    table = admin_arrow_table(lh_module, api_url, token, "DESCRIBE TABLE " + qualified_sql(table_parts))
    names, rows = arrow_rows(table)
    result: list[dict[str, Any]] = []
    name_idx = col_index(names, "name", 0)
    type_idx = col_index(names, "type", 1)
    null_idx = col_index(names, "null?", 3)
    for row in rows:
        if row[name_idx] is None:
            continue
        null_text = str(row[null_idx]).strip().upper() if null_idx < len(row) and row[null_idx] is not None else "Y"
        result.append(
            {
                "name": str(row[name_idx]),
                "type": str(row[type_idx] or ""),
                "nullable": null_text in {"Y", "YES", "TRUE", "1"},
            }
        )
    return result


def choose_profile(columns: list[dict[str, Any]]) -> dict[str, Any]:
    require(columns, "table has no columns")
    by_name = {col["name"].upper(): col for col in columns}
    id_col = None
    if "ID" in by_name and is_numeric_type(by_name["ID"]["type"]):
        id_col = by_name["ID"]
    if id_col is None:
        id_col = next((col for col in columns if is_numeric_type(col["type"])), None)
    require(id_col is not None, "table needs at least one integer/numeric column (ID)")
    metric_candidates = [
        col for col in columns if col["name"] != id_col["name"] and is_numeric_type(col["type"])
    ]
    metric_col = metric_candidates[0] if metric_candidates else id_col
    group_col = next(
        (
            col
            for col in columns
            if col["name"] not in {id_col["name"], metric_col["name"]} and is_string_type(col["type"])
        ),
        None,
    )
    metric_label = f"SUM({metric_col['name']})"
    return {
        "columns": columns,
        "id_col": id_col,
        "metric_col": metric_col,
        "group_col": group_col,
        "metric_label": metric_label,
        "metric_option": "metric_" + re.sub(r"[^A-Za-z0-9_]", "_", metric_col["name"]).lower(),
    }


def build_chart_payload(dataset_id: int, profile: dict[str, Any]) -> tuple[dict[str, Any], dict[str, Any]]:
    group = profile["group_col"]["name"] if profile["group_col"] else None
    metric_col = profile["metric_col"]["name"]
    metric_type = profile["metric_col"]["type"]
    label = profile["metric_label"]
    adhoc_metric = {
        "expressionType": "SIMPLE",
        "column": {"column_name": metric_col, "type": metric_type},
        "aggregate": "SUM",
        "label": label,
        "hasCustomLabel": True,
        "optionName": profile["metric_option"],
    }
    metrics = ["count", adhoc_metric]
    params: dict[str, Any] = {
        "datasource": f"{dataset_id}__table",
        "viz_type": "table",
        "query_mode": "aggregate",
        "groupby": [group] if group else [],
        "metrics": metrics,
        "all_columns": [],
        "percent_metrics": [],
        "adhoc_filters": [],
        "row_limit": 100,
        "order_by_cols": [],
        "show_cell_bars": True,
        "color_pn": True,
        "table_timestamp_format": "smart_date",
    }
    query: dict[str, Any] = {
        "columns": [group] if group else [],
        "metrics": metrics,
        "orderby": [["count", False]] if group else [],
        "row_limit": 100,
        "time_range": "No filter",
        "filters": [],
        "extras": {"having": "", "where": ""},
        "granularity": None,
        "is_timeseries": False,
    }
    query_context = {
        "datasource": {"id": dataset_id, "type": "table"},
        "force": False,
        "queries": [query],
        "result_type": "full",
        "result_format": "json",
        "form_data": params,
    }
    return params, query_context


def reference_sql(table_parts: tuple[str, str, str], profile: dict[str, Any]) -> str:
    group = profile["group_col"]["name"] if profile["group_col"] else None
    metric = profile["metric_col"]["name"]
    select_parts = []
    if group:
        select_parts.append(f"{quote_ident(group)} AS \"group_key\"")
    select_parts.append('COUNT(*) AS "count"')
    select_parts.append(f'SUM({quote_ident(metric)}) AS "sum_metric"')
    sql = f"SELECT {', '.join(select_parts)} FROM {qualified_sql(table_parts)}"
    if group:
        sql += f" GROUP BY {quote_ident(group)}"
    return sql


def normalize_aggregate_rows(names: list[str], rows: list[list[Any]], profile: dict[str, Any], *, source: str) -> dict[str | None, tuple[Decimal | None, Decimal | None]]:
    group = profile["group_col"]["name"] if profile["group_col"] else None
    metric_label = profile["metric_label"]
    out: dict[str | None, tuple[Decimal | None, Decimal | None]] = {}
    if source == "reference":
        if group:
            key_idx = col_index(names, "group_key")
        else:
            key_idx = None
        count_idx = col_index(names, "count")
        sum_idx = col_index(names, "sum_metric")
    else:
        key_idx = col_index(names, group) if group else None
        count_idx = col_index(names, "count")
        sum_idx = col_index(names, metric_label)
    for row in rows:
        key = normalize_group_key(row[key_idx]) if key_idx is not None else None
        out[key] = (normalize_number(row[count_idx]), normalize_number(row[sum_idx]))
    return out


def aggregate_reference(lh_module: Any, api_url: str, admin_token: str, table_parts: tuple[str, str, str], profile: dict[str, Any]) -> dict[str | None, tuple[Decimal | None, Decimal | None]]:
    table = admin_arrow_table(lh_module, api_url, admin_token, reference_sql(table_parts, profile))
    names, rows = arrow_rows(table)
    return normalize_aggregate_rows(names, rows, profile, source="reference")


def chart_aggregate(chart_result: dict[str, Any], profile: dict[str, Any]) -> dict[str | None, tuple[Decimal | None, Decimal | None]]:
    names = [str(name) for name in chart_result.get("colnames", [])]
    data = chart_result.get("data") or []
    rows: list[list[Any]] = []
    for item in data:
        rows.append([item.get(name) for name in names])
    return normalize_aggregate_rows(names, rows, profile, source="chart")


def next_id_value(lh_module: Any, api_url: str, admin_token: str, table_parts: tuple[str, str, str], profile: dict[str, Any]) -> int:
    id_name = profile["id_col"]["name"]
    sql = (
        f"SELECT COALESCE(MAX({quote_ident(id_name)}), 0) + 1 AS \"next_id\" "
        f"FROM {qualified_sql(table_parts)}"
    )
    table = admin_arrow_table(lh_module, api_url, admin_token, sql)
    names, rows = arrow_rows(table)
    require(rows, "next ID query returned no rows")
    idx = col_index(names, "next_id", 0)
    value = rows[0][idx]
    require(value is not None, "next ID was NULL")
    return int(Decimal(str(value)))


def update_via_admin(
    lh_module: Any,
    api_url: str,
    admin_token: str,
    table_parts: tuple[str, str, str],
    profile: dict[str, Any],
) -> dict[str, Any]:
    columns = describe_table(lh_module, api_url, admin_token, table_parts)
    desc_by_name = {col["name"]: col for col in columns}
    new_id = next_id_value(lh_module, api_url, admin_token, table_parts, profile)
    id_name = profile["id_col"]["name"]
    metric_name = profile["metric_col"]["name"]
    group_name = profile["group_col"]["name"] if profile["group_col"] else None
    insert_cols: list[str] = [id_name]
    insert_vals: list[str] = [str(new_id)]
    added_names = {id_name}

    def add_value(name: str, literal: str) -> None:
        if name not in added_names:
            insert_cols.append(name)
            insert_vals.append(literal)
            added_names.add(name)

    if group_name:
        info = desc_by_name.get(group_name, {"type": profile["group_col"]["type"], "nullable": True})
        add_value(group_name, default_insert_literal(group_name, info["type"], bool(info.get("nullable", True))))
    if metric_name != id_name:
        info = desc_by_name.get(metric_name, {"type": profile["metric_col"]["type"], "nullable": True})
        if is_numeric_type(info["type"]):
            add_value(metric_name, "7")
        else:
            add_value(metric_name, default_insert_literal(metric_name, info["type"], bool(info.get("nullable", True))))
    for info in columns:
        name = info["name"]
        if name in added_names:
            continue
        if not info.get("nullable", True):
            add_value(name, default_insert_literal(name, info["type"], False))
    sql = (
        f"INSERT INTO {qualified_sql(table_parts)} "
        f"({', '.join(quote_ident(name) for name in insert_cols)}) "
        f"VALUES ({', '.join(insert_vals)})"
    )
    connection = lh_module.connect(api_url, token=admin_token)
    try:
        cursor = connection.cursor().execute(sql)
        query_id = getattr(cursor, "query_id", None)
        summary = cursor.fetch_arrow_table()
        names, rows = arrow_rows(summary)
    finally:
        connection.close()
    require(bool(query_id), "admin INSERT did not expose a query_id through the Python client contract")
    return {
        "inserted_id": new_id,
        "columns": insert_cols,
        "summary_columns": names,
        "summary_rows": rows,
        "query_id": query_id,
    }


# ---------------------------------------------------------------------------
# Browser evidence
# ---------------------------------------------------------------------------
def run_browser_evidence(
    *,
    base_url: str,
    user: str,
    password: str,
    chart_id: int,
    phase: str,
    evidence_dir: Path,
    expected: list[str],
    secrets_list: list[str],
    dashboard_id: int | None = None,
    dashboard_rows: list[str] | None = None,
) -> dict[str, Any]:
    browser_script = HERE / "browser_evidence.mjs"
    require(browser_script.exists(), "browser_evidence.mjs is missing")
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin:/usr/sbin:/sbin"),
        "TMPDIR": os.environ.get("TMPDIR", "/tmp"),
        "HOME": str(evidence_dir / "chrome-home"),
        "LH_BI_BASE_URL": base_url,
        "LH_BI_CHROME": os.environ.get("LH_BI_CHROME", ""),
        "LH_BI_USER": user,
        "LH_BI_PASSWORD": password,
        "LH_BI_CHART_ID": str(chart_id),
        "LH_BI_DASHBOARD_ID": str(dashboard_id or ""),
        "LH_BI_PHASE": phase,
        "LH_BI_EVIDENCE_DIR": str(evidence_dir),
        "LH_BI_EXPECT": json.dumps(expected),
        "LH_BI_DASHBOARD_ROWS": json.dumps(dashboard_rows or []),
    }
    (evidence_dir / "chrome-home").mkdir(parents=True, exist_ok=True)
    process = subprocess.run(
        ["node", str(browser_script)],
        env=env,
        capture_output=True,
        text=True,
        timeout=180,
    )
    if process.returncode != 0:
        raise AssertionError(
            f"Playwright evidence failed (phase={phase}, rc={process.returncode}): "
            + sanitize((process.stdout + "\n" + process.stderr)[-1500:], secrets_list)
        )
    lines = [line for line in process.stdout.splitlines() if line.strip()]
    require(lines, "Playwright evidence produced no JSON output")
    result = json.loads(lines[-1])
    require(isinstance(result, dict), "Playwright evidence output is not a JSON object")
    require(not result.get("errors"), f"Playwright page errors: {result.get('errors')}")
    require(result.get("chart_text_found") is True, f"chart text was not found in page (phase={phase})")
    page_text = str(result.get("page_text") or "")
    for needle in expected:
        require(needle in page_text, f"expected visible text {needle!r} was not found in page (phase={phase})")
    blocked = result.get("external_blocked") or []
    for origin in blocked:
        require(
            str(origin).startswith("https://apachesuperset.gateway.scarf.sh/"),
            f"unexpected external request attempted (blocked): {origin}",
        )
    screenshot = Path(str(result.get("screenshot") or ""))
    require(screenshot.exists() and screenshot.stat().st_size > 1000, "screenshot evidence was not written")
    sha256 = hashlib.sha256(screenshot.read_bytes()).hexdigest()
    serialized = json.dumps(result)
    for secret in secrets_list:
        if secret:
            require(secret not in serialized, "credential leaked into browser evidence output")
            require(secret not in page_text, "credential leaked into browser page text")
    return {
        "phase": phase,
        "screenshot": str(screenshot),
        "screenshot_bytes": screenshot.stat().st_size,
        "screenshot_sha256": sha256,
        "external_blocked": blocked,
        "chart_text_found": True,
        "url": result.get("url"),
        "display_ms": result.get("display_ms"),
    }


# ---------------------------------------------------------------------------
# Main shared flow
# ---------------------------------------------------------------------------
@dataclass
class FlowResult:
    database_id: int
    dataset_id: int
    chart_id: int
    before: dict[str, Any]
    after: dict[str, Any]
    screenshots: list[dict[str, Any]]
    external_blocked: list[str]
    fixtures: dict[str, Any]


def run_flow(
    *,
    lh_module: Any,
    api_url: str,
    pat: str,
    admin_token: str,
    table_parts: tuple[str, str, str],
    superset_server: Any,
    evidence_dir: Path | None,
    browser: bool,
    fixture: Any | None,
    sqlalchemy_uri: str,
) -> FlowResult:
    secrets_list = [pat, admin_token, getattr(superset_server, "admin_password", ""), getattr(superset_server, "secret_key", "")]
    require(pat not in sqlalchemy_uri, "PAT must not appear in the SQLAlchemy URI")
    require(admin_token not in sqlalchemy_uri, "admin token must not appear in the SQLAlchemy URI")
    parsed_uri = urlparse(sqlalchemy_uri)
    require(parsed_uri.password is None and parsed_uri.username is None, "SQLAlchemy URI must not contain userinfo")
    require(parsed_uri.scheme == "shirokumalh", "SQLAlchemy URI scheme must be shirokumalh")

    catalog, schema, table_name = table_parts
    api = SupersetApi(superset_server.base_url, superset_server.admin_user, superset_server.admin_password)
    api.login()
    print("OK 1: Superset admin API login (JWT kept in memory)")

    db_result = api.create_database("ShirokumaLH BI fixture" if fixture is not None else "ShirokumaLH BI live", sqlalchemy_uri)
    database_id = int(db_result["id"])
    returned_uri = str((db_result.get("result") or {}).get("sqlalchemy_uri", ""))
    require(returned_uri == sqlalchemy_uri, "Superset did not echo the token-free SQLAlchemy URI unchanged")
    for secret in secrets_list:
        if secret:
            require(secret not in json.dumps(db_result), "credential leaked into database API response")
    print(f"OK 2: Superset database created id={database_id} (URI has no token/password)")

    catalogs_list = api.catalogs(database_id)
    require(catalog in catalogs_list, f"catalog {catalog!r} not listed by Superset: {catalogs_list}")
    schemas_list = api.schemas(database_id, catalog)
    require(schema in schemas_list, f"schema {schema!r} not listed by Superset: {schemas_list}")
    tables_list = api.tables(database_id, catalog, schema)
    require(table_name in tables_list, f"table {table_name!r} not listed by Superset: {tables_list}")
    print(f"OK 3: metadata table selection saw catalogs={len(catalogs_list)}, schemas={len(schemas_list)}, tables={len(tables_list)}")

    dataset_body = api.create_dataset(database_id, catalog, schema, table_name)
    dataset_id = int(dataset_body["id"])
    dataset_data = dataset_body.get("data") or {}
    dataset_columns = dataset_data.get("columns") or []
    require(dataset_columns, "Superset dataset has no reflected columns")
    reflected = [
        {"name": str(col.get("column_name")), "type": str(col.get("type") or "")}
        for col in dataset_columns
        if col.get("column_name")
    ]
    profile = choose_profile(reflected)
    metric_names = {str(metric.get("metric_name")) for metric in (dataset_data.get("metrics") or [])}
    if "count" not in metric_names:
        # Default metrics list may be omitted in response; dataset GET exposes them.
        dataset_full = api.get_dataset(dataset_id)
        metric_names = {str(metric.get("metric_name")) for metric in (dataset_full.get("metrics") or [])}
        dataset_columns = dataset_full.get("columns") or dataset_columns
    require("count" in metric_names, "Superset dataset is missing the default count metric")
    print(
        f"OK 4: dataset created id={dataset_id} columns={[c['name'] for c in reflected]} "
        f"profile id={profile['id_col']['name']} group={(profile['group_col'] or {}).get('name')} "
        f"metric={profile['metric_label']}"
    )

    params, query_context = build_chart_payload(dataset_id, profile)
    chart_id = api.create_chart(dataset_id, "ShirokumaLH aggregate by group", params, query_context)
    initial_chart = api.chart_data(chart_id, force=True)
    initial_chart_map = chart_aggregate(initial_chart, profile)
    query_sql = str(initial_chart.get("query") or "")
    for part in table_parts:
        require(f'"{part}"' in query_sql, f"chart query was not fully qualified with {part!r}")
    print(f"OK 5: chart created id={chart_id}; initial aggregate rows={len(initial_chart_map)}")

    if fixture is not None:
        kinds = {str(item.get("auth")) for item in fixture.requests}
        require(kinds == {"read"}, f"Superset fixture requests must all use the read-only PAT, saw auth kinds {sorted(kinds)}")
        require(not any(item.get("status") == 401 for item in fixture.requests), "fixture recorded a 401 during the read flow")
        print("OK 6: fixture log confirms every Superset request used Authorization Bearer PAT (read-only)")

    before_ref = aggregate_reference(lh_module, api_url, admin_token, table_parts, profile)
    require(initial_chart_map == before_ref, f"chart aggregate {initial_chart_map} != reference {before_ref}")
    print(f"OK 7: chart aggregate matches independent reference query: {format_map(before_ref)}")

    screenshots: list[dict[str, Any]] = []
    blocked_all: list[str] = []
    if browser and evidence_dir is not None:
        expected_before = expected_visible_tokens(before_ref, profile)
        evidence_before = run_browser_evidence(
            base_url=superset_server.base_url,
            user=superset_server.admin_user,
            password=superset_server.admin_password,
            chart_id=chart_id,
            phase="before",
            evidence_dir=evidence_dir,
            expected=expected_before,
            secrets_list=secrets_list,
        )
        screenshots.append(evidence_before)
        blocked_all.extend(evidence_before["external_blocked"])
        print(
            f"OK 8: Playwright before screenshot={evidence_before['screenshot']} "
            f"bytes={evidence_before['screenshot_bytes']} sha256={evidence_before['screenshot_sha256'][:16]}..."
        )

    update_info = update_via_admin(lh_module, api_url, admin_token, table_parts, profile)
    after_ref = aggregate_reference(lh_module, api_url, admin_token, table_parts, profile)
    require(after_ref != before_ref, "data update did not change the aggregate result")
    total_before = sum(int(v[0] or 0) for v in before_ref.values())
    total_after = sum(int(v[0] or 0) for v in after_ref.values())
    require(total_after >= total_before + 1, "data update did not increase the row count")
    print(
        f"OK 9: admin INSERT via Python client contract changed aggregate: "
        f"{format_map(before_ref)} -> {format_map(after_ref)} (query_id={update_info['query_id']})"
    )

    api.refresh_dataset(dataset_id)
    after_chart = api.chart_data(chart_id, force=True)
    after_chart_map = chart_aggregate(after_chart, profile)
    require(after_chart_map == after_ref, f"post-refresh chart aggregate {after_chart_map} != reference {after_ref}")
    require(after_chart_map != before_ref, "post-refresh chart aggregate did not change")
    print("OK 10: dataset refresh + chart API re-fetch returned the updated aggregate")

    if browser and evidence_dir is not None:
        expected_after = expected_visible_tokens(after_ref, profile)
        new_keys = sorted(set(after_ref) - set(before_ref))
        if new_keys:
            expected_after.extend(str(key) for key in new_keys if key is not None)
        evidence_after = run_browser_evidence(
            base_url=superset_server.base_url,
            user=superset_server.admin_user,
            password=superset_server.admin_password,
            chart_id=chart_id,
            phase="after",
            evidence_dir=evidence_dir,
            expected=expected_after,
            secrets_list=secrets_list,
        )
        screenshots.append(evidence_after)
        blocked_all.extend(evidence_after["external_blocked"])
        print(
            f"OK 11: Playwright after screenshot={evidence_after['screenshot']} "
            f"bytes={evidence_after['screenshot_bytes']} sha256={evidence_after['screenshot_sha256'][:16]}..."
        )

    # Secrets must not be present in metadata DB, server logs, or API/browser text.
    metadata_db = Path(superset_server.metadata_db)
    if metadata_db.exists():
        raw_db = metadata_db.read_bytes()
        for secret in secrets_list:
            if secret:
                require(secret.encode("utf-8") not in raw_db, "credential was found in the Superset metadata DB")
        require(b"shirokumalh://" in raw_db, "token-free Shirokumalh URI was not persisted in the metadata DB")
    server_log = superset_server.read_output()
    for secret in secrets_list:
        if secret:
            require(secret not in server_log, "credential leaked into Superset server output")
    for response_text in api.responses:
        for secret in secrets_list:
            if secret:
                require(secret not in response_text, "credential leaked into Superset API response")
    print("OK 12: metadata DB bytes, server output, and API responses contain no credential values")

    return FlowResult(
        database_id=database_id,
        dataset_id=dataset_id,
        chart_id=chart_id,
        before={str(k): [str(v[0]) if v[0] is not None else None, str(v[1]) if v[1] is not None else None] for k, v in before_ref.items()},
        after={str(k): [str(v[0]) if v[0] is not None else None, str(v[1]) if v[1] is not None else None] for k, v in after_ref.items()},
        screenshots=screenshots,
        external_blocked=sorted(set(blocked_all)),
        fixtures={
            "requests": len(fixture.requests),
            "auth_kinds": sorted({str(item.get("auth")) for item in fixture.requests}),
        }
        if fixture is not None
        else {},
    )


def format_map(rows: dict[str | None, tuple[Decimal | None, Decimal | None]]) -> str:
    return ", ".join(
        f"{key!r}: count={cnt}, sum={total}"
        for key, (cnt, total) in sorted(rows.items(), key=lambda item: (item[0] is None, str(item[0])))
    )


def expected_visible_tokens(rows: dict[str | None, tuple[Decimal | None, Decimal | None]], profile: dict[str, Any]) -> list[str]:
    tokens: list[str] = []
    if profile["group_col"]:
        for key in rows:
            if key is not None:
                tokens.append(str(key))
    for cnt, total in rows.values():
        if cnt is not None:
            tokens.append(str(int(cnt)))
        if total is not None:
            tokens.append(str(int(total)) if total == int(total) else str(total))
    # Keep unique non-empty tokens; avoid tiny strings as sole evidence is fine
    # because the screenshot and chart API assertions also cover values.
    return list(dict.fromkeys(token for token in tokens if token))


# ---------------------------------------------------------------------------
# CLI modes
# ---------------------------------------------------------------------------
def build_live_uri(lh_url: str, table_parts: tuple[str, str, str]) -> str:
    parsed = urlparse(lh_url)
    require(parsed.scheme in ("http", "https") and parsed.hostname, "LH_URL must be an http(s) URL with a host")
    host = parsed.hostname
    if ":" in host and not host.startswith("["):
        host = f"[{host}]"
    netloc = host + (f":{parsed.port}" if parsed.port else "")
    query: list[tuple[str, str]] = [("protocol", parsed.scheme), ("token_env", "LH_PAT")]
    if parsed.path and parsed.path not in ("", "/"):
        query.append(("path", parsed.path.rstrip("/")))
    catalog, schema, _ = table_parts
    uri = f"shirokumalh://{netloc}/{catalog}/{schema}?{urlencode(query)}"
    return uri


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mode", choices=("fixture", "live"), default="fixture")
    parser.add_argument(
        "--fixture-client",
        choices=("stub", "real"),
        default="stub",
        help="fixture mode: use the local contract stub (default) or the real clients/python package",
    )
    parser.add_argument("--no-browser", action="store_true", help="skip Playwright display evidence")
    parser.add_argument(
        "--evidence-dir",
        default=os.environ.get("LH_BI_EVIDENCE_DIR"),
        help="directory for Playwright screenshots (no credentials written); default: temporary directory",
    )
    args = parser.parse_args(argv)
    bi_python = os.environ.get("LH_BI_SUPERSET_PYTHON", sys.executable)
    if args.evidence_dir:
        evidence_dir = Path(args.evidence_dir)
    else:
        evidence_dir = Path(tempfile.mkdtemp(prefix="lh-bi-evidence-"))
    fixture = None
    superset_server: SupersetFixtureServer | None = None
    secrets_list: list[str] = []
    try:
        if args.mode == "fixture":
            from fixture_sql_api import CATALOG, SCHEMA, FixtureSqlApi

            if args.fixture_client == "real":
                python_client_path = REPO_ROOT / "clients" / "python"
                require(
                    (python_client_path / "shirokumalh").exists(),
                    "fixture real client requested but clients/python/shirokumalh is missing",
                )
                if str(python_client_path) not in sys.path:
                    sys.path.insert(0, str(python_client_path))
                fixture_pythonpaths = [python_client_path]
            else:
                if str(STUBS_DIR) not in sys.path:
                    sys.path.insert(0, str(STUBS_DIR))
                fixture_pythonpaths = None
            import shirokumalh as lh_module

            fixture = FixtureSqlApi().start()
            pat = fixture.issue_pat()
            admin_token = fixture.issue_admin_token()
            secrets_list = [pat, admin_token]
            table_parts = (CATALOG, SCHEMA, "SALES")
            api_url = fixture.url
            parsed = urlparse(api_url)
            port_part = f":{parsed.port}" if parsed.port else ""
            sqlalchemy_uri = f"shirokumalh://{parsed.hostname}{port_part}/{CATALOG}/{SCHEMA}?protocol=http"
            superset_server = SupersetFixtureServer(
                bi_python=bi_python,
                pat=pat,
                shirokumalh_pythonpaths=fixture_pythonpaths,
            )
            superset_server.start()
            secrets_list.extend([superset_server.admin_password, superset_server.secret_key])
            print(
                f"fixture mode ({args.fixture_client} client): local SQL API + Apache Superset 6.1.0 "
                f"at {superset_server.base_url}"
            )
        else:
            lh_url = os.environ.get("LH_URL")
            pat = os.environ.get("LH_PAT")
            admin_token = os.environ.get("LH_ADMIN_TOKEN")
            lh_table = os.environ.get("LH_TABLE")
            target = os.environ.get("LH_TARGET", "")
            require(lh_url and pat and admin_token and lh_table, "live mode requires LH_URL, LH_PAT, LH_ADMIN_TOKEN, LH_TABLE")
            table_parts = split_qualified_name(lh_table)
            api_url = lh_url
            secrets_list = [pat, admin_token]
            python_client_path = REPO_ROOT / "clients" / "python"
            if not (python_client_path / "shirokumalh").exists():
                raise AssertionError(
                    "live mode requires the Python client contract at clients/python/shirokumalh"
                )
            if str(python_client_path) not in sys.path:
                sys.path.insert(0, str(python_client_path))
            import shirokumalh as lh_module

            sqlalchemy_uri = build_live_uri(lh_url, table_parts)
            live_paths = [python_client_path]
            superset_server = SupersetFixtureServer(
                bi_python=bi_python,
                pat=pat,
                shirokumalh_pythonpaths=live_paths,
            )
            superset_server.start()
            secrets_list.extend([superset_server.admin_password, superset_server.secret_key])
            print(f"live mode: target={target or 'unspecified'} Superset={superset_server.base_url} table={'.'.join(table_parts)}")
        result = run_flow(
            lh_module=lh_module,
            api_url=api_url,
            pat=pat,
            admin_token=admin_token,
            table_parts=table_parts,
            superset_server=superset_server,
            evidence_dir=evidence_dir,
            browser=not args.no_browser,
            fixture=fixture,
            sqlalchemy_uri=sqlalchemy_uri,
        )
        print("RESULT " + json.dumps(
            {
                "mode": args.mode,
                "database_id": result.database_id,
                "dataset_id": result.dataset_id,
                "chart_id": result.chart_id,
                "before": result.before,
                "after": result.after,
                "screenshots": result.screenshots,
                "external_blocked": result.external_blocked,
                "fixture": result.fixtures,
            },
            ensure_ascii=False,
            sort_keys=True,
        ))
        return 0
    except Exception as exc:
        message = sanitize(str(exc), secrets_list)
        print("FAILED: " + message, file=sys.stderr)
        if superset_server is not None:
            log = sanitize(superset_server.read_output(), secrets_list)
            if log:
                print("Superset log tail:\n" + "\n".join(log.splitlines()[-30:]), file=sys.stderr)
        return 1
    finally:
        if superset_server is not None:
            superset_server.stop()
        if fixture is not None:
            fixture.close()


if __name__ == "__main__":
    raise SystemExit(main())
