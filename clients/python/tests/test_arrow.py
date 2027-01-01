from __future__ import annotations

import datetime as dt
from decimal import Decimal

import pyarrow as pa
import pytest

import shirokumalh as lh
from mock_server import PAGED_QID, WAREHOUSE_ID, arrow_reply, json_reply
from test_dbapi import connect


def test_arrow_types_roundtrip(server):
    with connect(server) as conn:
        cur = conn.cursor()
        cur.execute("SELECT types")
        table = cur.fetch_arrow_table()
        assert isinstance(table, pa.Table)
        assert table.num_rows == 2
        schema = table.schema
        assert schema.field("n").type == pa.int64()
        assert schema.field("d").type == pa.decimal128(38, 6)
        assert schema.field("f").type == pa.float64()
        assert schema.field("b").type == pa.bool_()
        assert schema.field("s").type == pa.string()
        assert schema.field("bin").type == pa.binary()
        assert schema.field("day").type == pa.date32()
        assert schema.field("ts_utc").type == pa.timestamp("us", tz="UTC")
        assert schema.field("ts_ntz").type == pa.timestamp("us")
        assert schema.field("variant").type == pa.string()
        assert pa.types.is_fixed_size_list(schema.field("vec").type)

        assert table.column("n").to_pylist() == [9007199254740993, None]
        assert table.column("d").to_pylist() == [
            Decimal("123456789012345678901234567890.123456"),
            None,
        ]
        assert table.column("f").to_pylist() == [1.25, None]
        assert table.column("b").to_pylist() == [True, None]
        assert table.column("s").to_pylist() == ["日本語;'\"", None]
        assert table.column("bin").to_pylist() == [b"\x00\xff", None]
        assert table.column("day").to_pylist() == [dt.date(2025, 1, 2), None]
        assert table.column("ts_utc").to_pylist() == [
            dt.datetime(2026, 1, 2, 3, 4, 5, 123456, tzinfo=dt.timezone.utc),
            None,
        ]
        assert table.column("ts_ntz").to_pylist() == [
            dt.datetime(2026, 1, 2, 3, 4, 5, 123456),
            None,
        ]
        assert table.column("variant").to_pylist() == ['{"a":[1,2],"s":"日本語"}', None]
        assert table.column("vec").to_pylist() == [[1.0, 2.5], None]

        rows = cur.fetchall()
        assert len(rows) == 2
        assert rows[0] == (
            9007199254740993,
            Decimal("123456789012345678901234567890.123456"),
            1.25,
            True,
            "日本語;'\"",
            b"\x00\xff",
            dt.date(2025, 1, 2),
            dt.datetime(2026, 1, 2, 3, 4, 5, 123456, tzinfo=dt.timezone.utc),
            dt.datetime(2026, 1, 2, 3, 4, 5, 123456),
            '{"a":[1,2],"s":"日本語"}',
            [1.0, 2.5],
        )
        assert rows[1] == (None,) * 11
        assert cur.description[1][4] == 38
        assert cur.description[1][5] == 6


def test_duplicate_column_names_preserved_by_position(server):
    with connect(server) as conn:
        cur = conn.cursor()
        cur.execute("SELECT duplicates")
        table = cur.fetch_arrow_table()
        assert table.column_names == ["x", "x"]
        assert cur.fetchall() == [(1, 2), (3, 4)]


def test_empty_control_result_converted_to_arrow(server):
    server.state.error_routes["SELECT empty_control"] = json_reply(
        200,
        {"columns": [], "rows": []},
        headers={"x-shirokuma-query-id": "empty-control-qid"},
    )
    with connect(server) as conn:
        cur = conn.cursor()
        cur.execute("SELECT empty_control")
        table = cur.fetch_arrow_table()
        assert isinstance(table, pa.Table)
        assert table.num_rows == 0
        assert table.num_columns == 0
        assert cur.fetchall() == []


def test_control_json_result_converted_to_arrow(server):
    with connect(server) as conn:
        cur = conn.cursor()
        cur.execute("SHOW TABLES")
        table = cur.fetch_arrow_table()
        assert isinstance(table, pa.Table)
        assert table.schema.field("name").type == pa.string()
        assert table.schema.field("rows").type == pa.int64()
        assert table.schema.field("ok").type == pa.bool_()
        assert table.schema.field("created").type == pa.timestamp("us", tz="UTC")
        assert table.num_rows == 2
        assert table.column("rows").to_pylist() == [9007199254740993, None]
        assert table.column("created").to_pylist() == [
            dt.datetime(2025, 1, 1, 0, 0, 0, 123456, tzinfo=dt.timezone.utc),
            None,
        ]
        assert cur.fetchall() == [
            (
                "T1",
                9007199254740993,
                True,
                dt.datetime(2025, 1, 1, 0, 0, 0, 123456, tzinfo=dt.timezone.utc),
            ),
            (None, None, False, None),
        ]


def test_pagination_follows_next_links_with_bearer_token(server):
    server.state.paged_rows = 25
    with connect(server) as conn:
        cur = conn.cursor()
        cur.execute("SELECT paged", page_size=7)
        assert cur.query_id == PAGED_QID
        table = cur.fetch_arrow_table()
        assert isinstance(table, pa.Table)
        assert table.num_rows == 25
        assert table.column("id").to_pylist() == list(range(25))
        assert table.column("label").to_pylist() == [f"row-{i:05d}" for i in range(25)]
        assert cur.fetchall() == [(i, f"row-{i:05d}") for i in range(25)]

    assert len(server.state.page_requests) == 3
    assert [req["path"] for req in server.state.page_requests] == [
        f"/v1/query-results/{WAREHOUSE_ID}/{PAGED_QID}/pages/{i}" for i in (1, 2, 3)
    ]
    assert all(req["authorization"] == server.state.session_token for req in server.state.page_requests)
    assert server.state.evil_hits == 0


def test_long_paginated_result_50_pages(server):
    server.state.paged_rows = 1000
    with connect(server) as conn:
        cur = conn.cursor()
        cur.execute("SELECT paged", page_size=17)
        table = cur.fetch_arrow_table()
        assert table.num_rows == 1000
        assert table.column("id").to_pylist() == list(range(1000))
        assert len(server.state.page_requests) == (1000 + 16) // 17 - 1
        assert cur.fetchall()[999] == (999, "row-00999")


def test_long_string_result_and_multiple_batches(server):
    with connect(server) as conn:
        cur = conn.cursor()
        cur.execute("SELECT big_string")
        table = cur.fetch_arrow_table()
        assert table.num_rows == 1
        value = table.column("payload").to_pylist()[0]
        assert len(value) > 1_000_000
        assert value.startswith("あ" * 1000 + "abc;'\"\\")
        assert cur.fetchall()[0][0] == value

        cur.execute("SELECT multi_batch")
        table = cur.fetch_arrow_table()
        assert table.num_rows == 30
        assert table.column("id").to_pylist() == list(range(30))
        assert table.column("text").to_pylist() == [f"b{i // 10}-{i % 10}" for i in range(30)]


def test_arrow_stream_without_next_link_is_complete(server):
    with connect(server) as conn:
        cur = conn.cursor()
        cur.execute("SELECT paged")
        assert "page_size" not in server.state.sql_requests[-1]["body"]
        assert cur.fetch_arrow_table().num_rows == 25
        assert server.state.page_requests == []


def test_truncated_arrow_stream_raises_with_query_id(server):
    with connect(server) as conn:
        cur = conn.cursor()
        with pytest.raises(lh.OperationalError) as caught:
            cur.execute("SELECT truncated")
        assert caught.value.code == "INCOMPLETE_RESULT"
        assert caught.value.query_id == "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"
        assert cur.query_id == "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"
        with pytest.raises(lh.ProgrammingError):
            cur.fetch_arrow_table()


def test_bad_page_links_and_schema_are_rejected(server):
    # Absolute next link: must not send the bearer token to another origin.
    server.state.error_routes["SELECT bad_absolute"] = arrow_reply(
        200,
        pa.table({"a": pa.array([1], type=pa.int64())}),
        headers={
            "x-shirokuma-query-id": PAGED_QID,
            "x-shirokuma-next-page": "http://evil.invalid/steal",
        },
    )
    with connect(server) as conn:
        cur = conn.cursor()
        with pytest.raises(lh.OperationalError) as caught:
            cur.execute("SELECT bad_absolute")
        assert caught.value.code == "INVALID_RESPONSE"
        assert caught.value.query_id == PAGED_QID
        assert cur.query_id == PAGED_QID
        assert server.state.evil_hits == 0

    # Wrong query ID in the page link.
    server.state.error_routes["SELECT bad_qid"] = arrow_reply(
        200,
        pa.table({"a": pa.array([1], type=pa.int64())}),
        headers={
            "x-shirokuma-query-id": PAGED_QID,
            "x-shirokuma-next-page": f"/v1/query-results/{WAREHOUSE_ID}/deadbeef-0000-4000-8000-000000000000/pages/1",
        },
    )
    with connect(server) as conn:
        cur = conn.cursor()
        with pytest.raises(lh.OperationalError) as caught:
            cur.execute("SELECT bad_qid")
        assert caught.value.code == "INVALID_RESPONSE"

    # Wrong page index (expected 1).
    server.state.error_routes["SELECT bad_index"] = arrow_reply(
        200,
        pa.table({"a": pa.array([1], type=pa.int64())}),
        headers={
            "x-shirokuma-query-id": PAGED_QID,
            "x-shirokuma-next-page": f"/v1/query-results/{WAREHOUSE_ID}/{PAGED_QID}/pages/2",
        },
    )
    with connect(server) as conn:
        cur = conn.cursor()
        with pytest.raises(lh.OperationalError) as caught:
            cur.execute("SELECT bad_index")
        assert caught.value.code == "INVALID_RESPONSE"

    # Path traversal/percent-encoded/absolute-path variants.
    for bad in (
        f"//evil.test/v1/query-results/{WAREHOUSE_ID}/{PAGED_QID}/pages/1",
        f"/v1/query-results/{WAREHOUSE_ID}/{PAGED_QID}/pages/1?next=http://evil",
        f"/v1/query-results/{WAREHOUSE_ID}/{PAGED_QID}/pages/../1",
        f"/v1/query-results/{WAREHOUSE_ID}/{PAGED_QID}/pages/%31",
    ):
        server.state.error_routes["SELECT bad_link"] = arrow_reply(
            200,
            pa.table({"a": pa.array([1], type=pa.int64())}),
            headers={
                "x-shirokuma-query-id": PAGED_QID,
                "x-shirokuma-next-page": bad,
            },
        )
        with connect(server) as conn:
            cur = conn.cursor()
            with pytest.raises(lh.OperationalError) as caught:
                cur.execute("SELECT bad_link")
            assert caught.value.code == "INVALID_RESPONSE"

    # Inconsistent schema between pages.
    server.state.pages[PAGED_QID] = [
        pa.table({"id": pa.array([1], type=pa.int64()), "label": pa.array(["a"], type=pa.string())}),
        pa.table({"id": pa.array(["bad"], type=pa.string()), "label": pa.array(["b"], type=pa.string())}),
    ]
    server.state.error_routes["SELECT bad_schema"] = arrow_reply(
        200,
        server.state.pages[PAGED_QID][0],
        headers={
            "x-shirokuma-query-id": PAGED_QID,
            "x-shirokuma-next-page": f"/v1/query-results/{WAREHOUSE_ID}/{PAGED_QID}/pages/1",
        },
    )
    with connect(server) as conn:
        cur = conn.cursor()
        with pytest.raises(lh.OperationalError) as caught:
            cur.execute("SELECT bad_schema")
        assert caught.value.code == "INVALID_RESPONSE"

    # A non-Arrow result page.
    server.state.pages[PAGED_QID] = [
        pa.table({"id": pa.array([1], type=pa.int64())}),
        pa.table({"id": pa.array([2], type=pa.int64())}),
    ]
    server.state.page_content_type = "text/html"
    server.state.error_routes["SELECT bad_page_type"] = arrow_reply(
        200,
        server.state.pages[PAGED_QID][0],
        headers={
            "x-shirokuma-query-id": PAGED_QID,
            "x-shirokuma-next-page": f"/v1/query-results/{WAREHOUSE_ID}/{PAGED_QID}/pages/1",
        },
    )
    with connect(server) as conn:
        cur = conn.cursor()
        with pytest.raises(lh.OperationalError) as caught:
            cur.execute("SELECT bad_page_type")
        assert caught.value.code == "INVALID_RESPONSE"


def test_empty_next_page_header_is_rejected(server):
    server.state.error_routes["SELECT empty_next"] = arrow_reply(
        200,
        pa.table({"a": pa.array([1], type=pa.int64())}),
        headers={
            "x-shirokuma-query-id": PAGED_QID,
            "x-shirokuma-next-page": "",
        },
    )
    with connect(server) as conn:
        cur = conn.cursor()
        with pytest.raises(lh.OperationalError) as caught:
            cur.execute("SELECT empty_next")
        assert caught.value.code == "INVALID_RESPONSE"
        assert caught.value.query_id == PAGED_QID


def test_mixed_offsets_preserve_instants_and_nulls():
    from shirokumalh._types import type_code_for
    from shirokumalh.arrow import iter_table_rows

    dtype = pa.struct([
        ("__lh_utc_us", pa.timestamp("us", tz="UTC")),
        ("__lh_offset_minutes", pa.int16()),
    ])
    values = pa.array([(0, 330), (0, -210), None], type=dtype)
    table = pa.table({"zoned": values})
    assert type_code_for(dtype) == lh.DATETIME
    first, second, missing = list(iter_table_rows(table))
    assert first[0] == second[0]
    assert first[0].isoformat() == "1970-01-01T05:30:00+05:30"
    assert second[0].isoformat() == "1969-12-31T20:30:00-03:30"
    assert missing == (None,)
    inner = pa.struct([("key", pa.int32()), ("ts", pa.list_(dtype))])
    nested = pa.table({"events": pa.array([[{"key": 7, "ts": [(1, -210), None]}], None, []], type=pa.list_(inner))})
    decoded = list(iter_table_rows(nested))
    assert decoded[0][0][0]["key"] == 7
    assert decoded[0][0][0]["ts"][0].isoformat() == "1969-12-31T20:30:00.000001-03:30"
    assert decoded[0][0][0]["ts"][1] is None
    assert decoded[1:] == [(None,), ([],)]


def test_deferred_pages_and_early_close(server):
    server.state.paged_rows = 25
    with connect(server) as conn:
        cur = conn.cursor().execute_batches("SELECT paged", page_size=7)
        assert cur.rowcount == -1 and cur.arrow_table is None
        assert not server.state.page_requests
        batches = cur.fetch_arrow_batches()
        assert next(batches).column(0).to_pylist() == list(range(7))
        assert not server.state.page_requests
        with pytest.raises(lh.ProgrammingError):
            cur.fetchone()
        cur.close()
        with pytest.raises(lh.InterfaceError):
            next(batches)
        assert not server.state.page_requests
        cur = conn.cursor().execute_batches("SELECT paged", page_size=7)
        assert [r[0] for r in cur.fetchmany(10)] == list(range(10))
        assert len(server.state.page_requests) == 1
        assert [r[0] for r in cur] == list(range(10, 25))


def test_batch_iterator_is_bound_to_original_request(server):
    server.state.paged_rows = 25
    with connect(server) as conn:
        cur = conn.cursor().execute_batches("SELECT paged", page_size=7)
        batches = cur.fetch_arrow_batches()
        cur.execute_batches("SELECT paged", page_size=8)
        with pytest.raises(lh.ProgrammingError):
            next(batches)
        with pytest.raises(lh.ProgrammingError):
            cur.fetch_arrow_table()
        assert sum(b.num_rows for b in cur.fetch_arrow_batches()) == 25


def test_lazy_result_rejects_changed_schema(server):
    pages = [pa.table({"n": [1]}), pa.table({"n": ["oops"]})]
    server.state.pages[PAGED_QID] = pages
    server.state.error_routes["SELECT changed"] = arrow_reply(
        200, pages[0], headers={
            "x-shirokuma-query-id": PAGED_QID,
            "x-shirokuma-next-page": f"/v1/query-results/{WAREHOUSE_ID}/{PAGED_QID}/pages/1",
        },
    )
    with connect(server) as conn:
        cur = conn.cursor().execute_batches("SELECT changed")
        assert cur.fetchone() == (1,)
        with pytest.raises(lh.OperationalError, match="inconsistent schemas"):
            cur.fetchone()
        with pytest.raises(lh.ProgrammingError):
            cur.fetchone()


def test_polars_fixed_offset_transport():
    from shirokumalh.arrow import polars_batch

    stamp = pa.array([0, None], type=pa.timestamp("us", tz="-03:30"))
    batch = polars_batch(pa.record_batch([stamp], names=["stamp"]))
    assert batch.column(0).field(0).cast(pa.int64()).to_pylist() == [0, None]
    assert batch.column(0)[0].as_py()["__lh_offset_minutes"] == -210
    assert batch.column(0)[1].as_py() is None


@pytest.mark.parametrize("rows", [[], [[1, None, 2]]])
def test_json_nullability_is_metadata_not_sampled(server, rows):
    columns = [
        {"name": "id", "type": "bigint", "nullable": False},
        {"name": "value", "type": "int", "nullable": True},
        {"name": "legacy", "type": "int"},
    ]
    server.state.error_routes["SELECT flags"] = json_reply(200, {"columns": columns, "rows": rows})
    with connect(server) as conn:
        cur = conn.cursor()
        cur.execute("SELECT flags")
        assert [f.nullable for f in cur.arrow_table.schema] == [False, True, True]
        assert [col[6] for col in cur.description] == [False, True, True]


@pytest.mark.parametrize("flag,value", [(False, None), ("false", 1), (0, 1)])
def test_json_invalid_nullability(server, flag, value):
    server.state.error_routes["SELECT bad_flag"] = json_reply(
        200,
        {"columns": [{"name": "id", "type": "int", "nullable": flag}], "rows": [[value]]},
        headers={"x-shirokuma-query-id": "bad-flag-qid"},
    )
    with connect(server) as conn, pytest.raises(lh.OperationalError) as exc:
        conn.cursor().execute("SELECT bad_flag")
    assert exc.value.query_id == "bad-flag-qid"
