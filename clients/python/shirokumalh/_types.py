"""DB-API type objects and Arrow type mapping helpers."""

from __future__ import annotations

from typing import Any, Iterable, Tuple

import pyarrow as pa


class DBAPITypeObject:
    """DB-API type_code object; compares equal to its own instances/name."""

    def __init__(self, name: str) -> None:
        self.name = name

    def __repr__(self) -> str:
        return f"DBAPITypeObject({self.name!r})"

    def __eq__(self, other: object) -> bool:
        if isinstance(other, DBAPITypeObject):
            return self.name == other.name
        return False

    def __hash__(self) -> int:
        return hash((DBAPITypeObject, self.name))


STRING = DBAPITypeObject("STRING")
BINARY = DBAPITypeObject("BINARY")
NUMBER = DBAPITypeObject("NUMBER")
DATETIME = DBAPITypeObject("DATETIME")
ROWID = DBAPITypeObject("ROWID")
BOOLEAN = DBAPITypeObject("BOOLEAN")


def is_offset_timestamp(dtype: pa.DataType) -> bool:
    """Recognize the mixed-offset timestamp transport by its full Arrow shape."""
    return (
        pa.types.is_struct(dtype)
        and dtype.num_fields == 2
        and dtype[0].name == "__lh_utc_us"
        and dtype[0].type in (pa.timestamp("us", tz="UTC"), pa.timestamp("us", tz="+00:00"))
        and dtype[1].name == "__lh_offset_minutes"
        and dtype[1].type in (pa.int16(), pa.int32())
    )


def type_code_for(data_type: pa.DataType) -> DBAPITypeObject | str:
    """Map an Arrow data type to a DB-API type object."""
    if pa.types.is_string(data_type) or pa.types.is_large_string(data_type) or pa.types.is_string_view(data_type):
        return STRING
    if getattr(pa.types, "is_binary_view", lambda _: False)(data_type) or pa.types.is_binary(data_type) or pa.types.is_large_binary(data_type) or pa.types.is_fixed_size_binary(data_type):
        return BINARY
    if (
        pa.types.is_integer(data_type)
        or pa.types.is_floating(data_type)
        or pa.types.is_decimal(data_type)
    ):
        return NUMBER
    if (
        is_offset_timestamp(data_type)
        or pa.types.is_timestamp(data_type)
        or pa.types.is_date(data_type)
        or pa.types.is_time(data_type)
        or pa.types.is_duration(data_type)
        or pa.types.is_interval(data_type)
    ):
        return DATETIME
    if pa.types.is_boolean(data_type):
        return BOOLEAN
    if pa.types.is_dictionary(data_type):
        return type_code_for(data_type.value_type)
    if pa.types.is_null(data_type):
        return STRING
    return STRING


def precision_scale(data_type: pa.DataType) -> Tuple[int | None, int | None]:
    """Return (precision, scale) for decimal types, otherwise (None, None)."""
    if pa.types.is_dictionary(data_type):
        return precision_scale(data_type.value_type)
    if pa.types.is_decimal(data_type):
        return int(data_type.precision), int(data_type.scale)
    return None, None


def internal_size(data_type: pa.DataType) -> int | None:
    """Return a stable internal size in bytes when Arrow fixes one."""
    if pa.types.is_boolean(data_type):
        return 1
    if pa.types.is_integer(data_type):
        return data_type.bit_width // 8
    if pa.types.is_floating(data_type):
        return data_type.bit_width // 8
    if pa.types.is_fixed_size_binary(data_type):
        return int(data_type.byte_width)
    if pa.types.is_decimal(data_type):
        return (int(data_type.precision) + 1) // 2 + 1
    return None


def description_for_schema(schema: pa.Schema) -> Tuple[Tuple[Any, ...], ...]:
    """Build PEP 249 cursor.description from an Arrow schema."""
    result = []
    for field in schema:
        dtype = field.type
        precision, scale = precision_scale(dtype)
        result.append(
            (
                field.name,
                type_code_for(dtype),
                None,
                internal_size(dtype),
                precision,
                scale,
                bool(field.nullable),
            )
        )
    return tuple(result)


def description_for_names(names: Iterable[str]) -> Tuple[Tuple[Any, ...], ...]:
    """Fallback description when only names are available."""
    return tuple((name, STRING, None, None, None, None, True) for name in names)
