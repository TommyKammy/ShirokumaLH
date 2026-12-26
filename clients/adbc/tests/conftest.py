from __future__ import annotations

import json
import os
import sys
import urllib.error
import urllib.request
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent))

from fixture import FixtureServer  # noqa: E402


def library_suffix() -> str:
    if sys.platform == "darwin":
        return ".dylib"
    if os.name == "nt":
        return ".dll"
    return ".so"


@pytest.fixture(scope="session")
def adbc_library() -> Path:
    override = os.environ.get("LH_ADBC_LIB")
    if override:
        path = Path(override)
        assert path.is_file(), f"LH_ADBC_LIB does not exist: {path}"
        return path
    root = Path(__file__).resolve().parents[1]
    filename = f"libadbc_driver_shirokumalh{library_suffix()}"
    for profile in ("release", "debug"):
        candidate = root / "target" / profile / filename
        if candidate.is_file():
            return candidate
    raise FileNotFoundError(
        f"ADBC driver library was not built under {root / 'target'}; run cargo build --release"
    )


@pytest.fixture()
def server():
    srv = FixtureServer().start()
    try:
        yield srv
    finally:
        srv.stop()


def http_json(
    url: str,
    method: str,
    token: str | None,
    body: object | None = None,
) -> tuple[int, object]:
    data = None if body is None else json.dumps(body).encode("utf-8")
    request = urllib.request.Request(url, data=data, method=method)
    if token is not None:
        request.add_header("Authorization", "Bearer " + token)
    if body is not None:
        request.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(request, timeout=5) as response:
            raw = response.read()
            return response.status, json.loads(raw) if raw else None
    except urllib.error.HTTPError as error:
        raw = error.read()
        return error.code, json.loads(raw) if raw else None


@pytest.fixture()
def issue_pat(server: FixtureServer):
    def issue(
        role: str = "ANALYST", expires_in_ms: int = 60_000
    ) -> tuple[str, str, str]:
        session_token = server.state.create_session_token(role)
        expires_at = int(__import__("time").time() * 1000) + expires_in_ms
        status, payload = http_json(
            server.url + "/v1/pats",
            "POST",
            session_token,
            {"role": role, "expires_at": expires_at, "purpose": "read"},
        )
        assert status == 201, payload
        assert isinstance(payload, dict)
        return session_token, payload["token"], payload["id"]

    return issue
