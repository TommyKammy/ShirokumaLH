"""Arrow IPC and control-plane JSON result decoding."""

from __future__ import annotations

from datetime import timedelta, timezone
from typing import Any, Iterable, Iterator, Tuple

import pyarrow as pa

from ._types import is_offset_timestamp
from .errors import OperationalError, client_error

_STREAM_END = b"\xff\xff\xff\xff\x00\x00\x00\x00"


def _error(message: str, query_id: str | None, *, code: str = "INVALID_RESPONSE") -> OperationalError:
    return client_error(OperationalError, message, code=code, query_id=query_id)


def decode_arrow(data: bytes, *, query_id: str | None = None) -> pa.Table:
    """Decode an Arrow IPC stream, rejecting truncated streams."""
    raw = bytes(data)
    if len(raw) < 8 or raw[-8:] != _STREAM_END:
        raise _error("Arrow result stream is incomplete.", query_id, code="INCOMPLETE_RESULT")
    try:
        reader = pa.ipc.open_stream(pa.BufferReader(raw))
        table = reader.read_all()
    except Exception as exc:
        raise _error("Arrow result stream could not be decoded.", query_id) from exc
    if not isinstance(table, pa.Table):
        raise _error("Arrow result was not a table.", query_id)
    return table


def _control_type(name: Any, query_id: str | None) -> pa.DataType | None:
    if not isinstance(name, str) or not name:
        return None
    lowered = name.strip().lower()
    if lowered in ("text", "varchar", "string", "utf8", "char"):
        return pa.string()
    if lowered in ("int", "integer", "bigint", "int64", "long", "smallint"):
        return pa.int64()
    if lowered in ("bool", "boolean"):
        return pa.bool_()
    if lowered in ("timestamp", "timestamp_ltz", "timestamp_ntz", "timestamp_tz", "timestamptz"):
        return pa.timestamp("us", tz="UTC")
    if lowered in ("float", "float4", "float8", "double", "real"):
        return pa.float64()
    if lowered in ("binary", "varbinary"):
        return pa.binary()
    raise _error(f"Unknown control result column type: {lowered}.", query_id)


def _convert_int(value: Any, column: str, query_id: str | None) -> int | None:
    if value is None:
        return None
    if isinstance(value, bool):
        raise _error(f"Column {column!r} contains a non-integer value.", query_id)
    if isinstance(value, int):
        return value
    if isinstance(value, str):
        try:
            if value.strip() != value or not value:
                raise ValueError
            return int(value, 10)
        except ValueError as exc:
            raise _error(f"Column {column!r} contains a non-integer value.", query_id) from exc
    raise _error(f"Column {column!r} contains a non-integer value.", query_id)


def _convert_timestamp(value: Any, column: str, query_id: str | None) -> int | None:
    if value is None:
        return None
    if isinstance(value, bool):
        raise _error(f"Column {column!r} contains a non-timestamp value.", query_id)
    if isinstance(value, int):
        return value
    if isinstance(value, str):
        try:
            if value.strip() != value or not value:
                raise ValueError
            return int(value, 10)
        except ValueError as exc:
            raise _error(f"Column {column!r} contains a non-timestamp value.", query_id) from exc
    raise _error(f"Column {column!r} contains a non-timestamp value.", query_id)


def _convert_bool(value: Any, column: str, query_id: str | None) -> bool | None:
    if value is None:
        return None
    if isinstance(value, bool):
        return value
    raise _error(f"Column {column!r} contains a non-boolean value.", query_id)


def _convert_float(value: Any, column: str, query_id: str | None) -> float | None:
    if value is None:
        return None
    if isinstance(value, bool):
        raise _error(f"Column {column!r} contains a non-numeric value.", query_id)
    if isinstance(value, (int, float)):
        return float(value)
    if isinstance(value, str):
        try:
            return float(value)
        except ValueError as exc:
            raise _error(f"Column {column!r} contains a non-numeric value.", query_id) from exc
    raise _error(f"Column {column!r} contains a non-numeric value.", query_id)


def decode_json_result(payload: Any, *, query_id: str | None = None) -> pa.Table:
    """Convert a control-plane JSON result set into a pyarrow.Table."""
    if not isinstance(payload, dict):
        raise _error("JSON result must be an object.", query_id)
    columns = payload.get("columns")
    rows = payload.get("rows")
    if not isinstance(columns, list) or not isinstance(rows, list):
        raise _error("JSON result is missing columns or rows.", query_id)
    names: list[str] = []
    types: list[pa.DataType | None] = []
    for index, column in enumerate(columns):
        if not isinstance(column, dict):
            raise _error(f"JSON result column {index} is invalid.", query_id)
        name = column.get("name")
        if not isinstance(name, str):
            raise _error(f"JSON result column {index} has no name.", query_id)
        names.append(name)
        types.append(_control_type(column.get("type"), query_id))

    validated_rows: list[list[Any]] = []
    for row in rows:
        if not isinstance(row, list) or len(row) != len(names):
            raise _error("JSON result row has the wrong number of values.", query_id)
        validated_rows.append(row)

    arrays: list[pa.Array] = []
    fields: list[pa.Field] = []
    for index, name in enumerate(names):
        values = [row[index] for row in validated_rows]
        target = types[index]
        if target is None:
            try:
                array = pa.array(values)
            except Exception as exc:
                raise _error(f"Column {name!r} could not be converted to Arrow.", query_id) from exc
            dtype = array.type
        else:
            dtype = target
            if pa.types.is_string(target):
                for value in values:
                    if value is not None and not isinstance(value, str):
                        raise _error(f"Column {name!r} contains a non-string value.", query_id)
                converted = values
            elif pa.types.is_integer(target):
                converted = [_convert_int(value, name, query_id) for value in values]
            elif pa.types.is_boolean(target):
                converted = [_convert_bool(value, name, query_id) for value in values]
            elif pa.types.is_timestamp(target):
                converted = [_convert_timestamp(value, name, query_id) for value in values]
            elif pa.types.is_floating(target):
                converted = [_convert_float(value, name, query_id) for value in values]
            elif pa.types.is_binary(target):
                for value in values:
                    if value is not None and not isinstance(value, (bytes, bytearray)):
                        raise _error(f"Column {name!r} contains a non-binary value.", query_id)
                converted = [bytes(value) if value is not None else None for value in values]
            else:
                converted = values
            try:
                array = pa.array(converted, type=target)
            except Exception as exc:
                raise _error(f"Column {name!r} could not be converted to Arrow.", query_id) from exc
        arrays.append(array)
        # Legacy responses omit the flag. Never infer constraints from a page of data.
        nullable = columns[index].get("nullable", True)
        if not isinstance(nullable, bool):
            raise _error(f"Column {name!r} has an invalid nullable flag.", query_id)
        if not nullable and (array.null_count or pa.types.is_null(dtype)):
            raise _error(f"Non-nullable column {name!r} has NULL data or type.", query_id)
        fields.append(pa.field(name, dtype, nullable=nullable))

    schema = pa.schema(fields)
    try:
        return pa.Table.from_arrays(arrays, schema=schema)
    except Exception as exc:
        raise _error("JSON result table could not be built.", query_id) from exc


def combine_tables(tables: Iterable[pa.Table], *, query_id: str | None = None) -> pa.Table:
    """Concatenate pages after checking their schemas match."""
    items = list(tables)
    if not items:
        raise _error("Result contains no tables.", query_id)
    first = items[0]
    for page in items[1:]:
        try:
            same = first.schema.equals(page.schema, check_metadata=False)
        except TypeError:
            same = first.schema.equals(page.schema)
        if not same:
            raise _error("Result pages have inconsistent schemas.", query_id)
    if len(items) == 1:
        return first
    try:
        return pa.concat_tables(items)
    except Exception as exc:
        raise _error("Result pages could not be combined.", query_id) from exc


def _offset_decoder(dtype: pa.DataType):
    """Build a converter only for branches containing offset timestamp pairs."""
    if is_offset_timestamp(dtype):
        return lambda v: None if v is None else v["__lh_utc_us"].astimezone(
            timezone(timedelta(minutes=v["__lh_offset_minutes"]))
        )
    if pa.types.is_dictionary(dtype):
        return _offset_decoder(dtype.value_type)
    if pa.types.is_list(dtype) or pa.types.is_large_list(dtype) or pa.types.is_fixed_size_list(dtype):
        child = _offset_decoder(dtype.value_type)
        if child:
            return lambda v: None if v is None else [child(item) for item in v]
    if pa.types.is_struct(dtype):
        fields = {f.name: decode for f in dtype if (decode := _offset_decoder(f.type))}
        if fields:
            return lambda v: None if v is None else {**v, **{k: fn(v[k]) for k, fn in fields.items()}}
    if pa.types.is_map(dtype):
        key = _offset_decoder(dtype.key_type)
        item = _offset_decoder(dtype.item_type)
        if key or item:
            return lambda v: None if v is None else [
                (key(k) if key else k, item(x) if item else x) for k, x in v
            ]
    return None


def iter_table_rows(table: pa.Table) -> Iterator[Tuple[Any, ...]]:
    """Yield result rows as tuples, preserving duplicate column names by index."""
    for batch in table.to_batches():
        if batch.num_columns == 0:
            for _ in range(batch.num_rows):
                yield ()
            continue
        columns = []
        for column in batch.columns:
            values = column.to_pylist()
            decode = _offset_decoder(column.type)
            if decode:
                values = [decode(v) for v in values]
            columns.append(values)
        for row in zip(*columns):
            yield tuple(row)


_DML_ROWCOUNT_COLUMNS = {
    "number of rows inserted",
    "number of rows updated",
    "number of rows deleted",
}


def compute_rowcount(table: pa.Table) -> int:
    """Return affected rows for DML result sets, otherwise the result row count."""
    if table.num_columns == 1 and table.num_rows == 1:
        name = table.schema.field(0).name.lower()
        if name in _DML_ROWCOUNT_COLUMNS:
            value = table.column(0).to_pylist()[0]
            if isinstance(value, int) and not isinstance(value, bool):
                return value
    return int(table.num_rows)


def polars_batch(batch: pa.RecordBatch) -> pa.RecordBatch:
    """Represent top-level fixed offsets using the mixed-offset transport.

    Polars cannot import all Arrow fixed-offset timezone names. Reinterpret
    the timestamp as UTC without shifting the epoch or truncating precision.
    """
    import re

    columns = []
    for column in batch.columns:
        dtype = column.type
        if pa.types.is_timestamp(dtype) and dtype.tz:
            match = re.fullmatch(r"([+-])(\d{2}):(\d{2})", dtype.tz)
            if match:
                minutes = int(match[2]) * 60 + int(match[3])
                if match[1] == "-":
                    minutes = -minutes
                column = pa.StructArray.from_arrays(
                    [
                        column.cast(pa.timestamp(dtype.unit, tz="UTC")),
                        pa.repeat(pa.scalar(minutes, type=pa.int16()), len(column)),
                    ],
                    names=["__lh_utc_us", "__lh_offset_minutes"],
                    mask=column.is_null(),
                )
        columns.append(column)
    return pa.RecordBatch.from_arrays(columns, names=batch.schema.names)
