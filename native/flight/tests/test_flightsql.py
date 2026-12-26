from __future__ import annotations

import datetime
import decimal
import http.client
import json
import os
import pathlib
import re
import signal
import socket
import subprocess
import threading
import time
from typing import Any

import pyarrow as pa
import pytest
from adbc_driver_flightsql import DatabaseOptions
import adbc_driver_flightsql.dbapi as flightsql

from mock_edge import FakeEdgeServer, FakeEdgeState

MODULE_DIR = pathlib.Path(__file__).resolve().parents[1]


@pytest.fixture(scope="session")
def flight_binary(tmp_path_factory: pytest.TempPathFactory) -> pathlib.Path:
    out = tmp_path_factory.mktemp("flight-bin") / "shirokuma-flight"
    subprocess.run(["go", "build", "-o", str(out), "."], cwd=MODULE_DIR, check=True)
    return out


def _free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


class Sidecar:
    def __init__(self, binary: pathlib.Path, edge_url: str, extra_args: list[str] | None = None) -> None:
        self.binary = binary
        self.edge_url = edge_url
        self.extra_args = extra_args or []
        self.port = _free_port()
        self.proc: subprocess.Popen[str] | None = None

    def start(self) -> "Sidecar":
        self.proc = subprocess.Popen(
            [
                str(self.binary),
                "-listen",
                f"127.0.0.1:{self.port}",
                "-edge",
                self.edge_url,
                *self.extra_args,
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        deadline = time.time() + 15.0
        while time.time() < deadline:
            if self.proc.poll() is not None:
                stderr = self.proc.stderr.read() if self.proc.stderr else ""
                raise RuntimeError(f"sidecar exited early: {stderr}")
            try:
                with socket.create_connection(("127.0.0.1", self.port), timeout=0.2):
                    return self
            except OSError:
                time.sleep(0.02)
        if self.proc is not None:
            self.proc.kill()
            stderr = self.proc.stderr.read() if self.proc.stderr else ""
        else:
            stderr = ""
        raise RuntimeError(f"sidecar did not start listening on {self.port}: {stderr!r}")

    def stop(self) -> None:
        if self.proc is None:
            return
        if self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=5)
        if self.proc.stderr:
            self.proc.stderr.close()
        if self.proc.stdout:
            self.proc.stdout.close()
        self.proc = None


@pytest.fixture
def edge() -> FakeEdgeServer:
    server = FakeEdgeServer()
    server.start()
    try:
        yield server
    finally:
        server.stop()


@pytest.fixture
def sidecar(flight_binary: pathlib.Path, edge: FakeEdgeServer) -> Sidecar:
    sc = Sidecar(flight_binary, edge.url, ["-page-size", "3"]).start()
    try:
        yield sc
    finally:
        sc.stop()


def _http_request(
    port: int,
    method: str,
    path: str,
    *,
    token: str | None = None,
    body: Any = None,
) -> tuple[int, bytes]:
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    headers: dict[str, str] = {}
    if token is not None:
        headers["Authorization"] = f"Bearer {token}"
    data = None
    if body is not None:
        data = json.dumps(body).encode("utf-8")
        headers["Content-Type"] = "application/json"
    try:
        conn.request(method, path, body=data, headers=headers)
        resp = conn.getresponse()
        payload = resp.read()
        return resp.status, payload
    finally:
        conn.close()


def issue_pat(
    edge: FakeEdgeServer,
    role: str = FakeEdgeState.ANALYST,
    *,
    expires_in_ms: int = 60_000,
    purpose: str = "read",
) -> dict[str, Any]:
    status, body = _http_request(
        edge.port,
        "POST",
        "/v1/pats",
        token=FakeEdgeState.SESSION_TOKEN,
        body={
            "role": role,
            "expires_at": int(time.time() * 1000) + expires_in_ms,
            "purpose": purpose,
        },
    )
    assert status == 201, body
    return json.loads(body)


def revoke_pat(edge: FakeEdgeServer, pat_id: str) -> None:
    status, body = _http_request(
        edge.port,
        "DELETE",
        f"/v1/pats/{pat_id}",
        token=FakeEdgeState.SESSION_TOKEN,
    )
    assert status == 204, body


def connect(port: int, token: str | None) -> Any:
    db_kwargs: dict[str, str] = {}
    if token is not None:
        db_kwargs[DatabaseOptions.AUTHORIZATION_HEADER.value] = f"Bearer {token}"
    return flightsql.connect(
        f"grpc://127.0.0.1:{port}",
        db_kwargs=db_kwargs,
        autocommit=True,
    )


LOWER_UUID_V4_RE = re.compile(
    r"^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$"
)


def assert_client_request_ids(edge: FakeEdgeServer, *, unique: bool = True) -> list[str]:
    sql_requests = [
        r for r in edge.state.requests if r["method"] == "POST" and r["path"] == "/v1/sql"
    ]
    ids = []
    for req in sql_requests:
        body = req["body"]
        assert isinstance(body, dict)
        value = body.get("client_request_id")
        assert isinstance(value, str) and LOWER_UUID_V4_RE.match(value), body
        ids.append(value)
    if unique:
        assert len(set(ids)) == len(ids), ids
    return ids


def run_query(conn: Any, sql: str) -> pa.Table:
    cur = conn.cursor()
    try:
        cur.execute(sql)
        return cur.fetch_arrow_table()
    finally:
        cur.close()


def _collect_table_names(value: Any, out: set[str]) -> None:
    if isinstance(value, dict):
        if isinstance(value.get("table_name"), str):
            out.add(value["table_name"])
        for v in value.values():
            _collect_table_names(v, out)
    elif isinstance(value, list):
        for v in value:
            _collect_table_names(v, out)


def test_typed_arrow_roundtrip_and_json_control_result(
    edge: FakeEdgeServer, sidecar: Sidecar
) -> None:
    pat = issue_pat(edge, FakeEdgeState.ADMIN)
    conn = connect(sidecar.port, pat["token"])
    try:
        table = run_query(conn, "SELECT TYPES")
        assert table.column_names == [
            "ID",
            "NULLABLE_INT",
            "AMOUNT",
            "FLAG",
            "NOTE",
            "BIN",
            "DAY",
            "TS_UTC",
            "TS_LOCAL",
            "PAYLOAD",
        ]
        schema = table.schema
        assert schema.field("ID").type == pa.int64()
        assert schema.field("NULLABLE_INT").type == pa.int64()
        assert schema.field("AMOUNT").type == pa.decimal128(38, 9)
        assert schema.field("FLAG").type == pa.bool_()
        assert schema.field("NOTE").type == pa.string()
        assert schema.field("BIN").type == pa.binary()
        assert schema.field("DAY").type == pa.date32()
        assert schema.field("TS_UTC").type == pa.timestamp("us", tz="UTC")
        assert schema.field("TS_LOCAL").type == pa.timestamp("us", tz="Asia/Tokyo")
        payload_field = schema.field("PAYLOAD")
        assert payload_field.type == pa.string()
        assert payload_field.metadata == {b"shirokuma.logical_type": b"VARIANT"}

        assert table.num_rows == 2
        row0 = table.slice(0, 1).to_pylist()[0]
        row1 = table.slice(1, 1).to_pylist()[0]
        assert row0["ID"] == 1
        assert row0["NULLABLE_INT"] is None
        assert row0["AMOUNT"] == decimal.Decimal("12345678901234567890123456789.123456789")
        assert row0["FLAG"] is True
        assert row0["NOTE"] == "hello"
        assert row0["BIN"] == b"\x00\x01\xff"
        assert row0["DAY"] == datetime.date(2026, 1, 2)
        assert row0["TS_UTC"] == datetime.datetime(
            2026, 1, 2, 3, 4, 5, 678901, tzinfo=datetime.timezone.utc
        )
        assert row0["TS_LOCAL"].utcoffset() == datetime.timedelta(hours=9)
        assert row0["TS_LOCAL"] == datetime.datetime(
            2026,
            1,
            2,
            3,
            4,
            5,
            678901,
            tzinfo=datetime.timezone(datetime.timedelta(hours=9)),
        )
        assert row0["PAYLOAD"] == '{"a":1,"b":null}'
        assert row1["ID"] == 2
        for key in [
            "NULLABLE_INT",
            "AMOUNT",
            "FLAG",
            "NOTE",
            "BIN",
            "DAY",
            "TS_UTC",
            "TS_LOCAL",
            "PAYLOAD",
        ]:
            assert row1[key] is None

        # Control-plane JSON results are converted to Arrow with matching types.
        dbs = run_query(conn, "SHOW DATABASES")
        assert dbs.schema.field("created_on").type == pa.timestamp("us", tz="UTC")
        assert dbs.schema.field("name").type == pa.string()
        assert dbs.schema.field("retention_time").type == pa.int64()
        assert [r["name"] for r in dbs.to_pylist()] == ["SALES", "SECRET"]
        assert dbs.to_pylist()[0]["created_on"] == datetime.datetime(
            2023, 11, 14, 22, 13, 20, tzinfo=datetime.timezone.utc
        )
    finally:
        conn.close()

    sql_requests = [r for r in edge.state.requests if r["method"] == "POST" and r["path"] == "/v1/sql"]
    assert len(sql_requests) == 2
    assert all(r["authorization_present"] for r in sql_requests)
    assert all(r["body"]["page_size"] == 3 for r in sql_requests)
    assert len(assert_client_request_ids(edge)) == 2
    audit = edge.state.sql_audit
    assert [(a["sql"], a["status"]) for a in audit] == [
        ("SELECT TYPES", "SUCCESS"),
        ("SHOW DATABASES", "SUCCESS"),
    ]
    assert all(a["token_id"] == pat["id"] for a in audit)


def test_pagination_fetches_every_page_with_pat(
    edge: FakeEdgeServer, sidecar: Sidecar
) -> None:
    pat = issue_pat(edge, FakeEdgeState.ANALYST)
    conn = connect(sidecar.port, pat["token"])
    try:
        table = run_query(conn, "SELECT PAGED")
        rows = table.to_pylist()
        assert [r["id"] for r in rows] == list(range(10))
        assert [r["label"] for r in rows] == [f"row-{i}" for i in range(10)]
    finally:
        conn.close()

    page_requests = [
        r for r in edge.state.requests if r["method"] == "GET" and r["path"].startswith("/v1/query-results/")
    ]
    # Page 0 is the initial POST /v1/sql response; continuation pages 1..3
    # are fetched individually and re-authorized by the edge.
    assert len(page_requests) == 3
    assert [p["index"] for p in edge.state.page_requests] == [1, 2, 3]
    assert all(p["token_id"] == pat["id"] and p["role"] == FakeEdgeState.ANALYST for p in edge.state.page_requests)
    sql_requests = [r for r in edge.state.requests if r["method"] == "POST" and r["path"] == "/v1/sql"]
    assert len(sql_requests) == 1
    assert sql_requests[0]["body"]["sql"] == "SELECT PAGED"
    assert sql_requests[0]["body"]["page_size"] == 3
    assert_client_request_ids(edge)
    assert [(a["sql"], a["status"], a["page_size"]) for a in edge.state.sql_audit] == [
        ("SELECT PAGED", "SUCCESS", 3)
    ]


def test_metadata_objects_table_schema_and_info(
    edge: FakeEdgeServer, sidecar: Sidecar
) -> None:
    admin_pat = issue_pat(edge, FakeEdgeState.ADMIN)
    analyst_pat = issue_pat(edge, FakeEdgeState.ANALYST)
    admin = connect(sidecar.port, admin_pat["token"])
    analyst = connect(sidecar.port, analyst_pat["token"])
    try:
        assert set(admin.adbc_get_table_types()) == {"TABLE", "VIEW"}
        admin_info = admin.adbc_get_info()
        assert admin_info["vendor_name"] == "ShirokumaLH Flight SQL"
        assert admin_info["vendor_version"] == "3c-03"

        admin_objects = admin.adbc_get_objects(
            depth="all",
            catalog_filter="SALES",
        ).read_all()
        admin_names: set[str] = set()
        _collect_table_names(admin_objects.to_pylist(), admin_names)
        # CUSTOMERS is admin-only; active_orders view is also visible.
        assert "ORDERS" in admin_names
        assert "CUSTOMERS" in admin_names
        assert "ACTIVE_ORDERS" in admin_names

        analyst_objects = analyst.adbc_get_objects(depth="tables").read_all()
        analyst_names: set[str] = set()
        _collect_table_names(analyst_objects.to_pylist(), analyst_names)
        assert "ORDERS" in analyst_names
        assert "ACTIVE_ORDERS" in analyst_names
        assert "CUSTOMERS" not in analyst_names
        assert "SECRET_TABLE" not in analyst_names

        orders_schema = analyst.adbc_get_table_schema(
            "ORDERS", catalog_filter="SALES", db_schema_filter="RAW"
        )
        assert orders_schema.names == ["ID", "AMOUNT", "CREATED", "DAY", "PAYLOAD", "NOTE"]
        fields = {f.name: f for f in orders_schema}
        assert fields["ID"].type == pa.decimal128(38, 0)
        assert fields["ID"].nullable is False
        assert fields["AMOUNT"].type == pa.decimal128(10, 2)
        assert fields["AMOUNT"].nullable is True
        assert fields["CREATED"].type == pa.timestamp("us", tz="UTC")
        assert fields["DAY"].type == pa.date32()
        assert fields["PAYLOAD"].type == pa.string()
        assert fields["PAYLOAD"].metadata == {b"shirokuma.logical_type": b"VARIANT"}
        assert fields["NOTE"].type == pa.string()
    finally:
        admin.close()
        analyst.close()

    audited_sql = [a["sql"] for a in edge.state.sql_audit]
    assert "SHOW DATABASES" in audited_sql
    assert "SHOW SCHEMAS IN ACCOUNT" in audited_sql
    assert "SHOW TABLES IN ACCOUNT" in audited_sql
    assert "SHOW VIEWS IN ACCOUNT" in audited_sql
    assert any(sql.startswith("DESCRIBE TABLE ") for sql in audited_sql)
    assert all(a["status"] == "SUCCESS" for a in edge.state.sql_audit)
    assert {a["role"] for a in edge.state.sql_audit} == {
        FakeEdgeState.ADMIN,
        FakeEdgeState.ANALYST,
    }
    assert len(assert_client_request_ids(edge)) >= 8


def test_revocation_between_pages_rejects_saved_result(
    edge: FakeEdgeServer, sidecar: Sidecar
) -> None:
    pat = issue_pat(edge, FakeEdgeState.ADMIN)
    page0_started = threading.Event()
    release_page0 = threading.Event()

    def hook(index: int, _query_id: str) -> None:
        if index == 1:
            page0_started.set()
            assert release_page0.wait(timeout=5.0)

    edge.state.page_hook = hook
    conn = connect(sidecar.port, pat["token"])
    results: dict[str, Any] = {}

    def worker() -> None:
        cur = conn.cursor()
        try:
            cur.execute("SELECT PAGED")
            results["table"] = cur.fetch_arrow_table()
        except Exception as exc:  # noqa: BLE001
            results["error"] = exc
        finally:
            cur.close()

    thread = threading.Thread(target=worker)
    thread.start()
    try:
        assert page0_started.wait(timeout=5.0)
        revoke_pat(edge, pat["id"])
        release_page0.set()
        thread.join(timeout=10.0)
        assert not thread.is_alive()
        assert "table" not in results
        error = results.get("error")
        assert error is not None
        assert "PAT_REVOKED" in str(error)
        # Every continuation page carries the PAT; page 2 is rejected after revocation.
        page_paths = [r["path"] for r in edge.state.requests if r["path"].startswith("/v1/query-results/")]
        assert any(p.endswith("/pages/1") for p in page_paths)
        assert any(p.endswith("/pages/2") for p in page_paths)
        # A following statement is rejected at the Bearer PAT check without SQL.
        before_sql = len([r for r in edge.state.requests if r["path"] == "/v1/sql"])
        with pytest.raises(Exception) as excinfo:
            run_query(conn, "SELECT TYPES")
        assert "PAT_REVOKED" in str(excinfo.value)
        after_sql = len([r for r in edge.state.requests if r["path"] == "/v1/sql"])
        assert after_sql == before_sql
    finally:
        release_page0.set()
        thread.join(timeout=5.0)
        conn.close()


def test_cancel_running_query(edge: FakeEdgeServer, sidecar: Sidecar) -> None:
    pat = issue_pat(edge, FakeEdgeState.ADMIN)
    conn = connect(sidecar.port, pat["token"])
    cur = conn.cursor()
    results: dict[str, Any] = {}

    def worker() -> None:
        try:
            cur.execute("SELECT SLOW")
            results["table"] = cur.fetch_arrow_table()
        except Exception as exc:  # noqa: BLE001
            results["error"] = exc

    thread = threading.Thread(target=worker)
    thread.start()
    try:
        deadline = time.time() + 5.0
        while time.time() < deadline:
            with edge.state.lock:
                if edge.state.active_queries:
                    break
            time.sleep(0.02)
        assert edge.state.active_queries, "slow query did not reach the edge"
        cur.adbc_cancel()
        thread.join(timeout=10.0)
        assert not thread.is_alive()
        assert "table" not in results
        deadline = time.time() + 5.0
        while time.time() < deadline:
            audit = edge.state.sql_audit
            if any(a["sql"] == "SELECT SLOW" and a["status"] == "CANCELLED" for a in audit):
                break
            time.sleep(0.02)
        # The audit log records both the cancelled statement and the cancel SQL.
        audit = edge.state.sql_audit
        assert any(a["sql"] == "SELECT SLOW" and a["status"] == "CANCELLED" for a in audit), audit
        assert any(a["sql"].startswith("SELECT SYSTEM$CANCEL_QUERY(") and a["status"] == "SUCCESS" for a in audit), audit
        with edge.state.lock:
            assert not edge.state.active_queries
        assert "CANCELLED" in str(results.get("error"))
        ids = assert_client_request_ids(edge)
        assert len(ids) == 2
    finally:
        cur.close()
        conn.close()


def test_cancel_only_matches_client_request_id(edge: FakeEdgeServer, sidecar: Sidecar) -> None:
    pat = issue_pat(edge, FakeEdgeState.ADMIN)
    conn1 = connect(sidecar.port, pat["token"])
    conn2 = connect(sidecar.port, pat["token"])
    cur1 = conn1.cursor()
    cur2 = conn2.cursor()
    results: dict[str, Any] = {}

    def worker(cur: Any, key: str) -> None:
        try:
            cur.execute("SELECT SLOW")
            cur.fetch_arrow_table()
            results[key] = "unexpected success"
        except Exception as exc:  # noqa: BLE001
            results[key] = exc

    t1 = threading.Thread(target=worker, args=(cur1, "one"))
    t2 = threading.Thread(target=worker, args=(cur2, "two"))
    t1.start()
    t2.start()
    try:
        deadline = time.time() + 5.0
        while time.time() < deadline:
            with edge.state.lock:
                if len(edge.state.active_queries) == 2:
                    break
            time.sleep(0.02)
        with edge.state.lock:
            assert len(edge.state.active_queries) == 2
            active = dict(edge.state.active_queries)
            request_ids = {q.get("client_request_id") for q in active.values()}
        assert len(request_ids) == 2
        assert all(isinstance(v, str) and LOWER_UUID_V4_RE.match(v) for v in request_ids)

        cur1.adbc_cancel()
        t1.join(timeout=5.0)
        assert not t1.is_alive()
        assert "CANCELLED" in str(results.get("one"))
        deadline = time.time() + 5.0
        while time.time() < deadline:
            with edge.state.lock:
                remaining = dict(edge.state.active_queries)
                audits = list(edge.state.sql_audit)
            if len(remaining) == 1 and any(a["status"] == "CANCELLED" for a in audits):
                break
            time.sleep(0.02)
        with edge.state.lock:
            remaining = dict(edge.state.active_queries)
            assert len(remaining) == 1
            assert set(remaining) < set(active)
            cancelled_count = sum(
                1
                for a in edge.state.sql_audit
                if a["sql"] == "SELECT SLOW" and a["status"] == "CANCELLED"
            )
        assert cancelled_count == 1
        assert t2.is_alive()

        cur2.adbc_cancel()
        t2.join(timeout=5.0)
        assert not t2.is_alive()
        assert "CANCELLED" in str(results.get("two"))
        deadline = time.time() + 5.0
        while time.time() < deadline:
            with edge.state.lock:
                if not edge.state.active_queries and sum(
                    1
                    for a in edge.state.sql_audit
                    if a["sql"] == "SELECT SLOW" and a["status"] == "CANCELLED"
                ) == 2:
                    break
            time.sleep(0.02)
        with edge.state.lock:
            assert not edge.state.active_queries
            assert sum(
                1
                for a in edge.state.sql_audit
                if a["sql"] == "SELECT SLOW" and a["status"] == "CANCELLED"
            ) == 2
    finally:
        for t in (t1, t2):
            t.join(timeout=5.0)
        for cur, conn in ((cur1, conn1), (cur2, conn2)):
            try:
                cur.close()
            except Exception:
                cur._closed = True
            try:
                conn.close()
            except Exception:
                pass


def test_pat_expiry_revocation_permission_and_error_mapping(
    edge: FakeEdgeServer, sidecar: Sidecar
) -> None:
    # Expiry is enforced by the edge on every RPC; a short-lived PAT stops working.
    short = issue_pat(edge, FakeEdgeState.ADMIN, expires_in_ms=250)
    conn = connect(sidecar.port, short["token"])
    try:
        assert run_query(conn, "SELECT TYPES").num_rows == 2
        time.sleep(0.35)
        before = len([r for r in edge.state.requests if r["path"] == "/v1/sql"])
        with pytest.raises(Exception) as expired:
            run_query(conn, "SELECT TYPES")
        assert "PAT_EXPIRED" in str(expired.value)
        after = len([r for r in edge.state.requests if r["path"] == "/v1/sql"])
        assert after == before
    finally:
        conn.close()

    pat = issue_pat(edge, FakeEdgeState.ADMIN)
    conn = connect(sidecar.port, pat["token"])
    try:
        assert run_query(conn, "SELECT RESTRICTED").to_pylist() == [{"secret": 42}]
        # Permission changes are re-evaluated on the next statement.
        edge.state.deny_role_sql.add(FakeEdgeState.ADMIN)
        with pytest.raises(Exception) as denied:
            run_query(conn, "SELECT RESTRICTED")
        message = str(denied.value)
        assert "INSUFFICIENT_PRIVILEGES" in message
        assert "42501" in message
        edge.state.deny_role_sql.discard(FakeEdgeState.ADMIN)

        with pytest.raises(Exception) as syntax:
            run_query(conn, "SELECT SYNTAX")
        syntax_message = str(syntax.value)
        assert "SYNTAX_ERROR" in syntax_message
        assert "42000" in syntax_message

        # Metadata visibility changes are reflected (no caching in the sidecar).
        dbs1 = run_query(conn, "SHOW DATABASES")
        assert [r["name"] for r in dbs1.to_pylist()] == ["SALES", "SECRET"]
        with edge.state.lock:
            edge.state.visible_dbs[FakeEdgeState.ADMIN] = ["SALES"]
        dbs2 = run_query(conn, "SHOW DATABASES")
        assert [r["name"] for r in dbs2.to_pylist()] == ["SALES"]

        revoke_pat(edge, pat["id"])
        before = len([r for r in edge.state.requests if r["path"] == "/v1/sql"])
        with pytest.raises(Exception) as revoked:
            run_query(conn, "SELECT TYPES")
        assert "PAT_REVOKED" in str(revoked.value)
        after = len([r for r in edge.state.requests if r["path"] == "/v1/sql"])
        assert after == before
    finally:
        conn.close()

    # An analyst PAT cannot read the admin-only table; missing auth fails before SQL.
    analyst_pat = issue_pat(edge, FakeEdgeState.ANALYST)
    analyst = connect(sidecar.port, analyst_pat["token"])
    try:
        with pytest.raises(Exception) as restricted:
            run_query(analyst, "SELECT RESTRICTED")
        assert "INSUFFICIENT_PRIVILEGES" in str(restricted.value)
    finally:
        analyst.close()

    no_auth = connect(sidecar.port, None)
    try:
        with pytest.raises(Exception) as unauth:
            run_query(no_auth, "SELECT TYPES")
        assert "UNAUTHENTICATED" in str(unauth.value)
    finally:
        no_auth.close()


def test_update_statement_row_count_and_pat_issue_validation(
    edge: FakeEdgeServer, sidecar: Sidecar
) -> None:
    # The PAT endpoint is part of the shared contract; read-only is required.
    status, body = _http_request(
        edge.port,
        "POST",
        "/v1/pats",
        token=FakeEdgeState.SESSION_TOKEN,
        body={
            "role": FakeEdgeState.ADMIN,
            "expires_at": int(time.time() * 1000) + 1000,
            "purpose": "write",
        },
    )
    assert status == 400, body

    pat = issue_pat(edge, FakeEdgeState.ADMIN)
    conn = connect(sidecar.port, pat["token"])
    try:
        cur = conn.cursor()
        try:
            cur.execute("INSERT INTO T VALUES (1)")
            table = cur.fetch_arrow_table()
            assert table.column_names == ["number of rows inserted"]
            assert table.to_pylist() == [{"number of rows inserted": 1}]
        finally:
            cur.close()
    finally:
        conn.close()

    audit = edge.state.sql_audit
    assert any(a["sql"] == "INSERT INTO T VALUES (1)" and a["status"] == "SUCCESS" for a in audit)


def test_go_run_cli_startup(edge: FakeEdgeServer) -> None:
    port = _free_port()
    proc = subprocess.Popen(
        [
            "go",
            "run",
            ".",
            "-listen",
            f"127.0.0.1:{port}",
            "-edge",
            edge.url,
        ],
        cwd=MODULE_DIR,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        start_new_session=True,
    )
    try:
        deadline = time.time() + 30.0
        started = False
        while time.time() < deadline:
            if proc.poll() is not None:
                raise RuntimeError(f"go run exited early: {proc.stderr.read() if proc.stderr else ''}")
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                    started = True
                    break
            except OSError:
                time.sleep(0.05)
        assert started, "go run did not open the loopback listener"
        pat = issue_pat(edge, FakeEdgeState.ANALYST)
        conn = connect(port, pat["token"])
        try:
            table = run_query(conn, "SELECT TYPES")
            assert table.num_rows == 2
        finally:
            conn.close()
        sql_calls = [r for r in edge.state.requests if r["method"] == "POST" and r["path"] == "/v1/sql"]
        assert sql_calls and sql_calls[0]["body"]["page_size"] == 10000
    finally:
        if proc.poll() is None:
            try:
                os.killpg(proc.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(proc.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                proc.wait(timeout=5)
        if proc.stderr:
            proc.stderr.close()
        if proc.stdout:
            proc.stdout.close()
