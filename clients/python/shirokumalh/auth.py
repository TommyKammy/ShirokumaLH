"""Interactive device login and personal access token (PAT) helpers."""

from __future__ import annotations

import math
import re
import sys
import time
from datetime import datetime, timezone
from typing import Any, Callable, Iterable, Mapping
from urllib.parse import quote, unquote

from .errors import OperationalError, ProgrammingError, client_error, make_error
from .transport import (
    JSON_TYPE,
    Transport,
    normalize_origin,
    same_origin_url,
    validate_bearer_token,
)

CLIENT_ID = "shirokumalh-cli"
DEVICE_GRANT_TYPE = "urn:ietf:params:oauth:grant-type:device_code"
ALLOWED_SCOPES = ("sql:read", "sql:write", "sql:admin", "sql:egress")
_USER_CODE_RE = re.compile(r"^[A-Z0-9]{4}-[A-Z0-9]{4}$")
_VISIBLE_TOKEN_RE = re.compile(r"^[\x21-\x7e]+$")


def _default_show(line: str) -> None:
    print(line, file=sys.stderr)


def _normalize_scopes(scope: str | Iterable[str] | None) -> list[str]:
    if scope is None:
        values = ["sql:read"]
    elif isinstance(scope, str):
        values = [part for part in re.split(r"[ ,]+", scope.strip()) if part]
    else:
        values = []
        for item in scope:
            if not isinstance(item, str):
                raise client_error(ProgrammingError, "scope must contain strings.", code="INVALID_PARAMETER_VALUE")
            values.extend(part for part in re.split(r"[ ,]+", item.strip()) if part)
    if not values:
        raise client_error(ProgrammingError, "At least one scope is required.", code="INVALID_PARAMETER_VALUE")
    unique: list[str] = []
    seen: set[str] = set()
    for value in values:
        if value not in ALLOWED_SCOPES:
            raise client_error(
                ProgrammingError,
                "Unsupported scope.",
                code="INVALID_PARAMETER_VALUE",
            )
        if value not in seen:
            seen.add(value)
            unique.append(value)
    return unique


def _positive_number(value: Any, field: str, *, allow_zero: bool = False) -> float:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise client_error(OperationalError, f"Invalid {field} in server response.", code="INVALID_RESPONSE")
    number = float(value)
    if not math.isfinite(number) or (number < 0 if allow_zero else number <= 0):
        raise client_error(OperationalError, f"Invalid {field} in server response.", code="INVALID_RESPONSE")
    if number > 2_147_483.0:
        raise client_error(OperationalError, f"Invalid {field} in server response.", code="INVALID_RESPONSE")
    return number


def _device_error(status: int, response: Any, *, default_code: str = "DEVICE_AUTH_FAILED") -> OperationalError:
    payload: Mapping[str, Any] | None = None
    try:
        data = response.json()
        if isinstance(data, dict):
            payload = data
    except OperationalError:
        payload = None
    raw = payload.get("error") if payload else None
    code = default_code
    if isinstance(raw, str) and raw:
        code = re.sub(r"[^A-Za-z0-9]+", "_", raw).strip("_").upper()[:128] or default_code
    message = "The device authorization request failed."
    if raw == "access_denied":
        message = "Device login was denied."
    elif raw == "expired_token":
        message = "The device code expired. Start login again."
    elif raw == "authorization_pending":
        message = "Device authorization is still pending."
    elif raw == "slow_down":
        message = "The device authorization server asked to slow down."
    elif raw == "invalid_grant":
        message = "The device code is invalid or was already used."
    elif raw == "invalid_scope":
        message = "The requested scope is invalid."
    elif raw == "invalid_client":
        message = "The device client is invalid."
    elif raw == "temporarily_unavailable":
        message = "Device authorization is temporarily unavailable."
    elif isinstance(raw, str) and raw:
        message = raw[:2048]
    return client_error(
        OperationalError,
        message,
        code=code,
        status=status,
    )


def _validate_login_issue(payload: Any, origin: str, query_id: str | None = None) -> tuple[str, str, str, float, float]:
    if not isinstance(payload, dict):
        raise client_error(OperationalError, "Device authorization response is invalid.", code="INVALID_RESPONSE")
    device_code = payload.get("device_code")
    user_code = payload.get("user_code")
    verification_uri = payload.get("verification_uri")
    if not isinstance(device_code, str) or not device_code or len(device_code) > 1024:
        raise client_error(OperationalError, "Device authorization response has no device code.", code="INVALID_RESPONSE")
    if any(ord(ch) < 0x21 or ord(ch) > 0x7E for ch in device_code):
        raise client_error(OperationalError, "Device authorization response has an invalid device code.", code="INVALID_RESPONSE")
    if not isinstance(user_code, str) or not _USER_CODE_RE.fullmatch(user_code):
        raise client_error(OperationalError, "Device authorization response has an invalid user code.", code="INVALID_RESPONSE")
    if not isinstance(verification_uri, str) or not same_origin_url(origin, verification_uri):
        raise client_error(OperationalError, "Device verification URL is invalid.", code="INVALID_RESPONSE")
    if device_code in verification_uri or device_code in unquote(verification_uri):
        raise client_error(OperationalError, "Device verification URL contains a secret.", code="INVALID_RESPONSE")
    expires_in = _positive_number(payload.get("expires_in"), "expires_in")
    interval_value = payload.get("interval", 5)
    interval = _positive_number(interval_value, "interval")
    return device_code, user_code, verification_uri, expires_in, interval


def _validate_login_token(
    payload: Any,
    requested_scopes: list[str],
    *,
    query_id: str | None = None,
) -> tuple[str, float]:
    if not isinstance(payload, dict):
        raise client_error(OperationalError, "Device token response is invalid.", code="INVALID_RESPONSE")
    access_token = payload.get("access_token")
    token_type = payload.get("token_type")
    granted_scope = payload.get("scope")
    if token_type != "Bearer":
        raise client_error(OperationalError, "Device token type is invalid.", code="INVALID_RESPONSE")
    if not isinstance(access_token, str) or not _VISIBLE_TOKEN_RE.fullmatch(access_token):
        raise client_error(OperationalError, "Device access token is invalid.", code="INVALID_RESPONSE")
    if not isinstance(granted_scope, str):
        raise client_error(OperationalError, "Device token scope is invalid.", code="INVALID_RESPONSE")
    granted = [part for part in granted_scope.split(" ") if part]
    if sorted(set(granted)) != sorted(set(requested_scopes)):
        raise client_error(OperationalError, "Device token scope does not match the request.", code="INVALID_RESPONSE")
    expires_in = _positive_number(payload.get("expires_in"), "expires_in")
    return access_token, expires_in


def login(
    url: str,
    scope: str | Iterable[str] | None = "sql:read",
    *,
    show: Callable[[str], Any] | None = None,
    sleep: Callable[[float], Any] | None = None,
    timeout: float = 30.0,
    path_prefix: str = "",
) -> str:
    """Run the RFC 8628 device authorization flow and return a bearer token.

    Only the verification URI and user code are shown; the device code and the
    issued token are never logged.
    """
    origin = normalize_origin(url)
    scopes = _normalize_scopes(scope)
    scope_text = " ".join(scopes)
    display = _default_show if show is None else show
    if not callable(display):
        raise client_error(ProgrammingError, "show must be callable.", code="INVALID_PARAMETER_VALUE")
    waiter = time.sleep if sleep is None else sleep
    if not callable(waiter):
        raise client_error(ProgrammingError, "sleep must be callable.", code="INVALID_PARAMETER_VALUE")
    if isinstance(timeout, bool) or not isinstance(timeout, (int, float)) or not (timeout > 0):
        raise client_error(ProgrammingError, "timeout must be a positive number.", code="INVALID_PARAMETER_VALUE")

    transport = Transport(origin, timeout=min(float(timeout), 30.0), path_prefix=path_prefix)
    issued = transport.request(
        "POST",
        "/v1/cli/device",
        form_body={"client_id": CLIENT_ID, "scope": scope_text},
        timeout=min(float(timeout), 30.0),
    )
    if issued.status != 200:
        raise _device_error(issued.status, issued)
    try:
        payload = issued.json()
    except OperationalError:
        raise client_error(OperationalError, "Device authorization response is invalid.", code="INVALID_RESPONSE")
    device_code, user_code, verification_uri, expires_in, interval = _validate_login_issue(payload, origin)

    display("verification_uri: " + verification_uri)
    display("user_code: " + user_code)
    display("scope: " + scope_text)
    display("上記 URL を開き、この端末のコードを入力してください。利用者名と権限を確認して承認します。")

    deadline = time.monotonic() + expires_in
    while True:
        now = time.monotonic()
        if now + interval >= deadline:
            raise client_error(
                OperationalError,
                "The device code expired. Start login again.",
                code="EXPIRED_TOKEN",
            )
        waiter(interval)
        now = time.monotonic()
        if now >= deadline:
            raise client_error(
                OperationalError,
                "The device code expired. Start login again.",
                code="EXPIRED_TOKEN",
            )
        try:
            polled = transport.request(
                "POST",
                "/v1/cli/token",
                form_body={
                    "client_id": CLIENT_ID,
                    "device_code": device_code,
                    "grant_type": DEVICE_GRANT_TYPE,
                },
                timeout=min(float(timeout), 30.0),
            )
        except OperationalError as exc:
            if exc.code == "TIMEOUT":
                interval *= 2
                continue
            raise
        if polled.status == 200:
            try:
                token_payload = polled.json()
            except OperationalError:
                raise client_error(OperationalError, "Device token response is invalid.", code="INVALID_RESPONSE")
            token, _expires = _validate_login_token(token_payload, scopes)
            return token
        error = _device_error(polled.status, polled)
        raw_error = error.code
        if raw_error == "AUTHORIZATION_PENDING":
            continue
        if raw_error == "SLOW_DOWN":
            interval += 5.0
            continue
        if raw_error == "EXPIRED_TOKEN":
            raise error
        if raw_error == "ACCESS_DENIED":
            raise error
        raise error


def logout(url: str, token: str, *, timeout: float = 30.0, path_prefix: str = "") -> None:
    """Revoke a device-login token. Already-revoked tokens are treated as success."""
    origin = normalize_origin(url)
    clean_token = validate_bearer_token(token)
    transport = Transport(origin, token=clean_token, timeout=timeout, path_prefix=path_prefix)
    response = transport.request(
        "POST",
        "/v1/cli/logout",
        headers={"Accept": JSON_TYPE, "x-shirokuma-client": "CLI"},
        timeout=timeout,
    )
    if response.status in (204, 401):
        return
    raise make_error(response.status, response.headers, response.body)


def _expires_at_ms(value: Any) -> int:
    if isinstance(value, datetime):
        if value.tzinfo is None:
            value = value.replace(tzinfo=timezone.utc)
        return int(value.timestamp() * 1000)
    if isinstance(value, bool) or not isinstance(value, int):
        raise client_error(
            ProgrammingError,
            "expires_at must be Unix time in milliseconds (an integer) or a datetime.",
            code="INVALID_PARAMETER_VALUE",
        )
    if value <= 0:
        raise client_error(
            ProgrammingError,
            "expires_at must be a positive Unix timestamp in milliseconds.",
            code="INVALID_PARAMETER_VALUE",
        )
    return value


def _validate_role(role: Any) -> str:
    if not isinstance(role, str) or not role.strip():
        raise client_error(ProgrammingError, "role must be a non-empty string.", code="INVALID_PARAMETER_VALUE")
    if len(role) > 512 or any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in role):
        raise client_error(ProgrammingError, "role is invalid.", code="INVALID_PARAMETER_VALUE")
    return role


def _validate_purpose(purpose: Any) -> str:
    if purpose != "read":
        raise client_error(
            ProgrammingError,
            "purpose must be 'read'.",
            code="INVALID_PARAMETER_VALUE",
        )
    return "read"


def _validate_pat_id(value: Any) -> str:
    if not isinstance(value, str) or not value or len(value) > 512:
        raise client_error(ProgrammingError, "PAT id must be a non-empty string.", code="INVALID_PARAMETER_VALUE")
    if any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in value):
        raise client_error(ProgrammingError, "PAT id is invalid.", code="INVALID_PARAMETER_VALUE")
    return value


def create_pat(
    url: str,
    token: str,
    role: str | None = None,
    expires_at: Any = None,
    purpose: str = "read",
    *,
    timeout: float = 60.0,
    path_prefix: str = "",
) -> dict[str, Any]:
    """Issue a read-only personal access token.

    Only an interactive SQL session Bearer token is accepted by
    ``POST /v1/pats``.  Device-login ``lhc.`` tokens and existing PATs cannot
    issue PATs (the server rejects them with 401).

    Sends JSON ``{role, expires_at, purpose: "read"}`` and returns the 201
    JSON object containing ``token`` and ``id``.
    """
    origin = normalize_origin(url)
    session_token = validate_bearer_token(token)
    validated_role = _validate_role(role)
    expires_ms = _expires_at_ms(expires_at)
    validated_purpose = _validate_purpose(purpose)
    transport = Transport(origin, token=session_token, timeout=timeout, path_prefix=path_prefix)
    response = transport.request(
        "POST",
        "/v1/pats",
        json_body={
            "role": validated_role,
            "expires_at": expires_ms,
            "purpose": validated_purpose,
        },
        headers={"Accept": JSON_TYPE, "Content-Type": JSON_TYPE},
        timeout=timeout,
    )
    if response.status not in (200, 201):
        raise make_error(response.status, response.headers, response.body)
    try:
        payload = response.json()
    except OperationalError:
        raise client_error(
            OperationalError,
            "PAT creation response is invalid.",
            code="INVALID_RESPONSE",
            query_id=response.headers.get("x-shirokuma-query-id"),
        )
    if not isinstance(payload, dict):
        raise client_error(
            OperationalError,
            "PAT creation response is invalid.",
            code="INVALID_RESPONSE",
            query_id=response.headers.get("x-shirokuma-query-id"),
        )
    pat_token = payload.get("token")
    pat_id = payload.get("id")
    if not isinstance(pat_token, str) or not _VISIBLE_TOKEN_RE.fullmatch(pat_token):
        raise client_error(
            OperationalError,
            "PAT creation response did not include a valid token.",
            code="INVALID_RESPONSE",
        )
    if not isinstance(pat_id, str) or not pat_id or len(pat_id) > 512:
        raise client_error(
            OperationalError,
            "PAT creation response did not include a valid id.",
            code="INVALID_RESPONSE",
        )
    return dict(payload)


def revoke_pat(
    url: str,
    token: str,
    pat_id: str | None = None,
    *,
    id: str | None = None,
    timeout: float = 60.0,
    path_prefix: str = "",
) -> None:
    """Revoke a PAT with ``DELETE /v1/pats/:id``."""
    if pat_id is not None and id is not None and pat_id != id:
        raise client_error(ProgrammingError, "pat_id and id differ.", code="INVALID_PARAMETER_VALUE")
    chosen = pat_id if pat_id is not None else id
    validated_id = _validate_pat_id(chosen)
    origin = normalize_origin(url)
    bearer = validate_bearer_token(token)
    transport = Transport(origin, token=bearer, timeout=timeout, path_prefix=path_prefix)
    path = "/v1/pats/" + quote(validated_id, safe="")
    response = transport.request(
        "DELETE",
        path,
        headers={"Accept": JSON_TYPE},
        timeout=timeout,
    )
    if response.status in (200, 204):
        return
    raise make_error(response.status, response.headers, response.body)


# Friendly aliases used by callers.
device_login = login
issue_pat = create_pat
delete_pat = revoke_pat
