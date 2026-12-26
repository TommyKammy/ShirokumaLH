"""Small, conservative client-side parameter binder (qmark and %s)."""

from __future__ import annotations

import math
from collections.abc import Mapping
from datetime import date, datetime, time, timezone
from decimal import Decimal
from typing import Any

from .errors import DataError, ProgrammingError, client_error


def _literal(value: Any) -> str:
    if value is None:
        return "NULL"
    if isinstance(value, bool):
        return "TRUE" if value else "FALSE"
    if isinstance(value, int):
        return str(value)
    if isinstance(value, Decimal):
        if not value.is_finite():
            raise client_error(DataError, "Non-finite decimal parameters are not supported.")
        return format(value, "f")
    if isinstance(value, float):
        if not math.isfinite(value):
            raise client_error(DataError, "Non-finite floating point parameters are not supported.")
        return repr(value)
    if isinstance(value, str):
        if "\x00" in value:
            raise client_error(DataError, "String parameters must not contain NUL.")
        escaped = value.replace("\\", "\\\\").replace("'", "''")
        return "'" + escaped + "'"
    if isinstance(value, (bytes, bytearray, memoryview)):
        raw = bytes(value)
        return "TO_BINARY('" + raw.hex().upper() + "', 'HEX')"
    if isinstance(value, datetime):
        current = value
        if current.tzinfo is not None:
            current = current.astimezone(timezone.utc).replace(tzinfo=None)
        return "TIMESTAMP '" + current.strftime("%Y-%m-%d %H:%M:%S.%f") + "'"
    if isinstance(value, date):
        return "DATE '" + value.strftime("%Y-%m-%d") + "'"
    if isinstance(value, time):
        if value.tzinfo is not None:
            raise client_error(DataError, "Time parameters with a timezone are not supported.")
        return "TIME '" + value.strftime("%H:%M:%S.%f") + "'"
    raise client_error(DataError, f"Unsupported parameter type: {type(value).__name__}.")


def _binding_error(message: str) -> ProgrammingError:
    error = client_error(ProgrammingError, message)
    assert isinstance(error, ProgrammingError)
    return error


def bind_parameters(operation: str, parameters: Any) -> str:
    """Substitute parameters into SQL outside strings and comments.

    Supports DB-API ``qmark`` (``?``) placeholders and, for compatibility with
    Snowflake examples, positional ``%s`` and mapping ``%(name)s`` placeholders.
    Values are escaped as SQL literals; no parameter is sent as SQL syntax.
    """
    if parameters is None:
        return operation
    if not isinstance(operation, str):
        raise _binding_error("The SQL operation must be a string.")
    if isinstance(parameters, (str, bytes, bytearray, memoryview)):
        raise _binding_error("Parameters must be a sequence or mapping, not a scalar string.")

    mapping_mode = isinstance(parameters, Mapping)
    if mapping_mode:
        named = dict(parameters)
        positional: list[Any] = []
    else:
        try:
            positional = list(parameters)
        except TypeError as exc:
            raise _binding_error("Parameters must be a sequence or mapping.") from exc
        named = {}

    out: list[str] = []
    used_names: set[str] = set()
    used_positional = 0

    def next_positional() -> Any:
        nonlocal used_positional
        if mapping_mode:
            raise _binding_error("Positional placeholders cannot be used with a mapping of parameters.")
        if used_positional >= len(positional):
            raise _binding_error("Not enough parameters were supplied.")
        value = positional[used_positional]
        used_positional += 1
        return value

    i = 0
    length = len(operation)
    while i < length:
        ch = operation[i]
        if ch == "'":
            out.append(ch)
            i += 1
            while i < length:
                current = operation[i]
                out.append(current)
                i += 1
                if current == "\\" and i < length:
                    out.append(operation[i])
                    i += 1
                elif current == "'":
                    if i < length and operation[i] == "'":
                        out.append("'")
                        i += 1
                    else:
                        break
            continue
        if ch == '"':
            out.append(ch)
            i += 1
            while i < length:
                current = operation[i]
                out.append(current)
                i += 1
                if current == '"':
                    if i < length and operation[i] == '"':
                        out.append('"')
                        i += 1
                    else:
                        break
            continue
        if ch == "$":
            end_tag = i + 1
            while end_tag < length and (operation[end_tag].isalnum() or operation[end_tag] == "_"):
                end_tag += 1
            if end_tag < length and operation[end_tag] == "$":
                tag = operation[i : end_tag + 1]
                close = operation.find(tag, end_tag + 1)
                if close >= 0:
                    out.append(operation[i : close + len(tag)])
                    i = close + len(tag)
                    continue
        if (ch == "-" and i + 1 < length and operation[i + 1] == "-") or (
            ch == "/" and i + 1 < length and operation[i + 1] == "/"
        ):
            end = i
            while end < length and operation[end] not in "\r\n":
                end += 1
            out.append(operation[i:end])
            i = end
            continue
        if ch == "/" and i + 1 < length and operation[i + 1] == "*":
            depth = 1
            out.append("/*")
            i += 2
            while i < length and depth > 0:
                if i + 1 < length and operation[i] == "/" and operation[i + 1] == "*":
                    depth += 1
                    out.append("/*")
                    i += 2
                elif i + 1 < length and operation[i] == "*" and operation[i + 1] == "/":
                    depth -= 1
                    out.append("*/")
                    i += 2
                else:
                    out.append(operation[i])
                    i += 1
            continue
        if ch == "?":
            if mapping_mode:
                raise _binding_error("qmark placeholders cannot be used with mapping parameters.")
            out.append(_literal(next_positional()))
            i += 1
            continue
        if ch == "%":
            if i + 1 < length and operation[i + 1] == "%":
                out.append("%")
                i += 2
                continue
            if mapping_mode and i + 1 < length and operation[i + 1] == "(":
                close = operation.find(")s", i + 2)
                if close >= 0:
                    name = operation[i + 2 : close]
                    if not name:
                        raise _binding_error("Named parameter placeholder has an empty name.")
                    if name not in named:
                        raise _binding_error(f"Missing value for parameter {name!r}.")
                    used_names.add(name)
                    out.append(_literal(named[name]))
                    i = close + 2
                    continue
            if not mapping_mode and i + 1 < length and operation[i + 1] == "s":
                out.append(_literal(next_positional()))
                i += 2
                continue
        out.append(ch)
        i += 1

    if mapping_mode:
        if used_positional:
            raise _binding_error("Not enough parameters were supplied.")
        # Named placeholders are all checked as they are encountered.
    else:
        if used_positional != len(positional):
            raise _binding_error("Too many parameters were supplied.")
    return "".join(out)
