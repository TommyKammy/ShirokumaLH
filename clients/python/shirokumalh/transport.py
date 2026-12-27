"""HTTP transport for the ShirokumaLH SQL API (standard library only).

Uses http.client directly so redirects are never followed and environment
proxies are not consulted.  HTTPS certificates are verified with the system
trust store; plain HTTP is accepted only for loopback origins.
"""

from __future__ import annotations

import http.client
import json
import re
import socket
import ssl
from typing import Any, Callable, Mapping
from urllib.parse import urlencode, urlsplit

from .errors import InterfaceError, OperationalError, client_error

ARROW_STREAM = "application/vnd.apache.arrow.stream"
JSON_TYPE = "application/json"
FORM_TYPE = "application/x-www-form-urlencoded"
CLIENT_USER_AGENT = "shirokumalh-python/0.1"

_LOOPBACK_HOSTS = {"localhost", "127.0.0.1", "::1"}
_UNSET = object()

HeadersCallback = Callable[[int, dict[str, str]], None]


def normalize_origin(url: str) -> str:
    """Validate and normalize a server origin.

    HTTPS is required except for loopback development hosts.  Userinfo, paths
    other than \"/\", queries, fragments, and non-HTTP schemes are rejected.
    """
    if not isinstance(url, str):
        raise client_error(InterfaceError, "url must be a string.")
    raw = url.strip()
    if not raw or any(ord(ch) < 0x20 for ch in raw):
        raise client_error(InterfaceError, "url is invalid.")
    try:
        parts = urlsplit(raw)
    except ValueError as exc:
        raise client_error(InterfaceError, "url is invalid.") from exc
    scheme = (parts.scheme or "").lower()
    if scheme not in ("http", "https"):
        raise client_error(InterfaceError, "URL must use https, or http on a loopback address.")
    if parts.username is not None or parts.password is not None:
        raise client_error(InterfaceError, "URL must not contain credentials.")
    if parts.query or parts.fragment:
        raise client_error(InterfaceError, "URL must not contain a query or fragment.")
    if parts.path not in ("", "/"):
        raise client_error(InterfaceError, "URL must be an origin without a path.")
    try:
        hostname = parts.hostname
        port = parts.port
    except ValueError as exc:
        raise client_error(InterfaceError, "URL host or port is invalid.") from exc
    if not hostname:
        raise client_error(InterfaceError, "URL host is missing.")
    hostname = hostname.lower()
    if scheme == "http" and hostname not in _LOOPBACK_HOSTS:
        raise client_error(InterfaceError, "HTTPS is required except for loopback addresses.")
    host = f"[{hostname}]" if ":" in hostname else hostname
    netloc = host if port is None else f"{host}:{port}"
    return f"{scheme}://{netloc}"


def validate_bearer_token(token: Any) -> str:
    """Validate a bearer token before placing it in an Authorization header."""
    if not isinstance(token, str) or not token:
        raise client_error(InterfaceError, "token must be a non-empty string.")
    if any(ord(ch) < 0x21 or ord(ch) > 0x7E for ch in token):
        raise client_error(InterfaceError, "token contains invalid characters.")
    if len(token) > 8192:
        raise client_error(InterfaceError, "token is too long.")
    return token


def _effective_port(parts: Any) -> int | None:
    if parts.port is not None:
        return parts.port
    scheme = (parts.scheme or "").lower()
    if scheme == "http":
        return 80
    if scheme == "https":
        return 443
    return None


def _origin_matches(base_origin: str, candidate: str) -> bool:
    try:
        base = urlsplit(base_origin)
        other = urlsplit(candidate)
        base_port = _effective_port(base)
        other_port = _effective_port(other)
    except ValueError:
        return False
    if other.scheme.lower() != base.scheme.lower():
        return False
    if (other.hostname or "").lower() != (base.hostname or "").lower():
        return False
    if other.username is not None or other.password is not None:
        return False
    return base_port == other_port


def same_origin_url(base_origin: str, candidate: Any) -> bool:
    """Return True when candidate is an http(s) URL on the same origin."""
    if not isinstance(candidate, str) or not candidate:
        return False
    try:
        parts = urlsplit(candidate)
    except ValueError:
        return False
    if parts.scheme.lower() not in ("http", "https"):
        return False
    if not parts.hostname:
        return False
    return _origin_matches(base_origin, candidate)


class Response:
    """A completed HTTP response (headers available before body via callback)."""

    __slots__ = ("status", "headers", "body")

    def __init__(self, status: int, headers: dict[str, str], body: bytes) -> None:
        self.status = status
        self.headers = headers
        self.body = body

    def json(self) -> Any:
        try:
            return json.loads(self.body.decode("utf-8"))
        except (UnicodeDecodeError, ValueError) as exc:
            raise client_error(
                OperationalError,
                "The server returned an invalid JSON response.",
                code="INVALID_RESPONSE",
            ) from exc


class Transport:
    """Minimal stateless HTTP client bound to an origin and optional token."""

    def __init__(self, origin: str, token: str | None = None, *, timeout: float = 300.0, path_prefix: str = "") -> None:
        self.origin = normalize_origin(origin)
        if not isinstance(path_prefix, str) or not re.fullmatch(r"(?:/[A-Za-z0-9._~-]+)*/?", path_prefix) or any(
            part in (".", "..") for part in path_prefix.split("/")
        ):
            raise client_error(InterfaceError, "Invalid URL path prefix.")
        self.path_prefix = path_prefix.rstrip("/")
        parts = urlsplit(self.origin)
        self._scheme = parts.scheme.lower()
        self._host = parts.hostname or ""
        self._port = parts.port
        self._token = validate_bearer_token(token) if token is not None else None
        if isinstance(timeout, bool) or not isinstance(timeout, (int, float)) or not (timeout > 0):
            raise client_error(InterfaceError, "timeout must be a positive number.")
        self.timeout = float(timeout)
        self._ssl_context = ssl.create_default_context() if self._scheme == "https" else None

    def request(
        self,
        method: str,
        path: str,
        *,
        json_body: Any = _UNSET,
        form_body: Mapping[str, Any] | None = None,
        body: bytes | None = None,
        headers: Mapping[str, str] | None = None,
        timeout: float | None = None,
        on_headers: HeadersCallback | None = None,
    ) -> Response:
        if not isinstance(path, str) or not path.startswith("/") or path.startswith("//"):
            raise client_error(InterfaceError, "Request path is invalid.")
        if any(ord(ch) <= 0x20 or ord(ch) >= 0x7F for ch in path):
            raise client_error(InterfaceError, "Request path is invalid.")

        request_headers: dict[str, str] = {
            "Accept": JSON_TYPE,
            "Connection": "close",
            "User-Agent": CLIENT_USER_AGENT,
        }
        if self._token is not None:
            request_headers["Authorization"] = f"Bearer {self._token}"
        data: bytes | None = None
        if json_body is not _UNSET:
            try:
                data = json.dumps(json_body, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
            except (TypeError, ValueError) as exc:
                raise client_error(InterfaceError, "Request body is not JSON serializable.") from exc
            request_headers["Content-Type"] = JSON_TYPE
        elif form_body is not None:
            data = urlencode(dict(form_body)).encode("utf-8")
            request_headers["Content-Type"] = FORM_TYPE
        elif body is not None:
            data = body
        if headers:
            for key, value in headers.items():
                if not isinstance(key, str) or not isinstance(value, str):
                    raise client_error(InterfaceError, "Request headers must be strings.")
                if "\r" in key or "\n" in key or "\r" in value or "\n" in value:
                    raise client_error(InterfaceError, "Request header contains a newline.")
                request_headers[key] = value

        effective_timeout = self.timeout if timeout is None else timeout
        if isinstance(effective_timeout, bool) or not isinstance(effective_timeout, (int, float)) or not (effective_timeout > 0):
            raise client_error(InterfaceError, "timeout must be a positive number.")

        if self._scheme == "https":
            connection: http.client.HTTPConnection = http.client.HTTPSConnection(
                self._host,
                self._port,
                timeout=float(effective_timeout),
                context=self._ssl_context,
            )
        else:
            connection = http.client.HTTPConnection(
                self._host,
                self._port,
                timeout=float(effective_timeout),
            )

        try:
            connection.request(method, self.path_prefix + path, body=data, headers=request_headers)
            response = connection.getresponse()
            status = int(response.status)
            response_headers: dict[str, str] = {}
            for key, value in response.getheaders():
                lower = key.lower()
                if lower in response_headers:
                    response_headers[lower] = response_headers[lower] + ", " + value
                else:
                    response_headers[lower] = value
            if on_headers is not None:
                on_headers(status, response_headers)
            try:
                response_body = response.read()
            except (socket.timeout, TimeoutError) as exc:
                raise client_error(
                    OperationalError,
                    "The SQL API response timed out.",
                    code="TIMEOUT",
                ) from exc
            except http.client.IncompleteRead as exc:
                raise client_error(
                    OperationalError,
                    "The SQL API response ended before it was complete.",
                    code="INCOMPLETE_RESULT",
                ) from exc
            except (OSError, http.client.HTTPException) as exc:
                raise client_error(
                    OperationalError,
                    "The SQL API response could not be read.",
                    code="NETWORK_ERROR",
                ) from exc
            return Response(status, response_headers, bytes(response_body))
        except OperationalError:
            raise
        except (socket.timeout, TimeoutError) as exc:
            raise client_error(
                OperationalError,
                "The SQL API request timed out.",
                code="TIMEOUT",
            ) from exc
        except (OSError, http.client.HTTPException) as exc:
            raise client_error(
                OperationalError,
                "The SQL API could not be reached.",
                code="NETWORK_ERROR",
            ) from exc
        finally:
            try:
                connection.close()
            except Exception:
                pass
