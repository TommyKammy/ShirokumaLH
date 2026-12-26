from __future__ import annotations

import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from mock_server import MockServer  # noqa: E402


@pytest.fixture
def server():
    srv = MockServer().start()
    try:
        yield srv
    finally:
        srv.stop()
