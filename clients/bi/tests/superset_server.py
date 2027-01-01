"""Child-process Superset 6.1.0 server used by local BI fixture tests.

The process receives the fixture PAT only through its environment (``LH_PAT``),
never through argv, files, or the metadata SQLite database.  Secrets are not
printed.  The Superset metadata database stores only the token-free
``shirokumalh://host:port/CATALOG/SCHEMA`` connection URI.
"""

from __future__ import annotations

import logging
import os
import secrets  # noqa: F401  (kept out deliberately; secrets come from env)
import sys
import types
from pathlib import Path

# Reduce Superset/Alchemy startup noise; errors still surface on stderr.
logging.getLogger("superset").setLevel(logging.WARNING)
logging.getLogger("alembic").setLevel(logging.ERROR)
logging.getLogger("flask_appbuilder").setLevel(logging.ERROR)


def _compat_missing_optional_deps() -> None:
    """Provide tiny stubs for unrelated optional imports missing in bi-env.

    Superset 6.1.0's ``aws_iam`` engine spec imports ``cachetools`` at module
    import time, and ``load_engine_specs()`` imports every engine spec.  The
    provided local environment has no ``cachetools`` package; this minimal
    test-only shim lets Superset load its engine spec list without adding an
    external dependency.  It is never used by the ShirokumaLH engine spec.
    """
    try:
        import cachetools  # noqa: F401
    except ModuleNotFoundError:
        import time

        class _TTLCache(dict):
            def __init__(self, maxsize=128, ttl=600, *args, **kwargs):
                super().__init__()
                self.maxsize = maxsize
                self.ttl = ttl
                self._expires: dict[object, float] = {}

            def __getitem__(self, key):
                expires = self._expires.get(key)
                if expires is not None and expires < time.monotonic():
                    self.pop(key, None)
                    self._expires.pop(key, None)
                    raise KeyError(key)
                return super().__getitem__(key)

            def __setitem__(self, key, value):
                if len(self) >= self.maxsize and key not in self:
                    oldest = next(iter(self), None)
                    if oldest is not None:
                        self.pop(oldest, None)
                        self._expires.pop(oldest, None)
                super().__setitem__(key, value)
                self._expires[key] = time.monotonic() + float(self.ttl)

            def pop(self, key, *default):
                self._expires.pop(key, None)
                return super().pop(key, *default)

            def clear(self):
                self._expires.clear()
                super().clear()

        module = types.ModuleType("cachetools")
        module.TTLCache = _TTLCache
        import sys as _sys

        _sys.modules["cachetools"] = module


def _compat_flask_caching() -> None:
    """Bridge Flask-Caching 2.5.1 with Superset 6.1.0's older override."""
    import inspect

    import flask_caching

    original = flask_caching.Cache._memoize_make_cache_key
    try:
        params = inspect.signature(original).parameters
    except (TypeError, ValueError):
        return
    if "timeout" in params or "forced_update" in params:
        return

    def _memoize_make_cache_key_compat(
        self,
        make_name=None,
        hash_method=None,
        source_check=None,
        args_to_ignore=None,
        timeout=None,  # noqa: ARG001
        forced_update=False,  # noqa: ARG001
    ):
        return original(
            self,
            make_name=make_name,
            hash_method=hash_method,
            source_check=source_check,
            args_to_ignore=args_to_ignore,
        )

    flask_caching.Cache._memoize_make_cache_key = _memoize_make_cache_key_compat


def _build_config() -> types.ModuleType:
    import superset.config as base

    config = types.ModuleType("lh_bi_superset_config")
    for name in dir(base):
        if name.isupper():
            setattr(config, name, getattr(base, name))
    secret_key = os.environ.get("SUPERSET_SECRET_KEY")
    if not secret_key:
        raise SystemExit("SUPERSET_SECRET_KEY is required in the child environment")
    metadata_db = os.environ.get("LH_BI_METADATA_DB")
    if not metadata_db:
        raise SystemExit("LH_BI_METADATA_DB is required")
    config.SECRET_KEY = secret_key
    config.SQLALCHEMY_DATABASE_URI = "sqlite:///" + metadata_db
    config.SQLALCHEMY_TRACK_MODIFICATIONS = False
    config.WTF_CSRF_ENABLED = False
    config.TALISMAN_ENABLED = False
    config.APP_NAME = "ShirokumaLH BI local fixture"
    config.SHOW_MAINTENANCE_WINDOW = False
    config.AUTH_USER_REGISTRATION = False
    # SupersetMetastoreCache is incompatible with the installed Flask-Caching
    # 2.5.1 kwargs; use in-memory local caches for this fixture server only.
    config.FILTER_STATE_CACHE_CONFIG = {
        "CACHE_TYPE": "SimpleCache",
        "CACHE_DEFAULT_TIMEOUT": 300,
    }
    config.EXPLORE_FORM_DATA_CACHE_CONFIG = {
        "CACHE_TYPE": "SimpleCache",
        "CACHE_DEFAULT_TIMEOUT": 300,
    }
    config.CACHE_CONFIG = {"CACHE_TYPE": "NullCache"}
    config.DATA_CACHE_CONFIG = {"CACHE_TYPE": "NullCache"}
    config.THUMBNAIL_CACHE_CONFIG = {"CACHE_TYPE": "NullCache"}
    config.FEATURE_FLAGS = dict(getattr(base, "FEATURE_FLAGS", {}))
    # Disable optional network/long-running features for a small local test.
    for flag in (
        "GLOBAL_ASYNC_QUERIES",
        "ALERT_REPORTS",
        "DASHBOARD_RBAC",
        "EMBEDDED_SUPERSET",
        "ENABLE_TEMPLATE_PROCESSING",
        "EXTENSIONS",
    ):
        config.FEATURE_FLAGS.setdefault(flag, False)
    return config


def _prepare_database(app) -> None:
    from flask_migrate import upgrade

    with app.app_context():
        migrations_dir = Path(__file__).resolve()
        import superset
        import superset.config as base

        # Superset package directory; migrations live next to it.
        superset_dir = Path(superset.__file__).resolve().parent
        upgrade(directory=str(superset_dir / "migrations"))
        from superset import security_manager

        app.appbuilder.add_permissions(update_perms=True)
        security_manager.sync_role_definitions()
        admin_user = os.environ.get("LH_BI_ADMIN_USER", "admin")
        admin_password = os.environ.get("LH_BI_ADMIN_PASSWORD")
        if not admin_password:
            raise SystemExit("LH_BI_ADMIN_PASSWORD is required")
        existing = security_manager.find_user(username=admin_user)
        if existing is None:
            role = security_manager.find_role("Admin")
            if role is None:
                raise SystemExit("Admin role is missing after Superset init")
            security_manager.add_user(
                admin_user,
                "Admin",
                "User",
                "admin@localhost.invalid",
                role,
                admin_password,
            )

        if password := os.environ.get("LH_BI_SECOND_PASSWORD"):
            security_manager.add_user("analyst2", "Second", "Analyst", "second@localhost.invalid",
                                      security_manager.find_role("Admin"), password)


class QuietRequestHandler:
    @classmethod
    def make(cls):
        from werkzeug.serving import WSGIRequestHandler

        class Handler(WSGIRequestHandler):
            def log_request(self, code="-", size="-"):
                return None

            def log_message(self, format, *args):  # noqa: A002
                return None

        return Handler


def main() -> None:
    _compat_missing_optional_deps()
    _compat_flask_caching()
    config = _build_config()
    from superset.app import create_app

    app = create_app(superset_config_module=config)
    _prepare_database(app)

    # Fixture only. Keep IDs on this synchronous chart request, never global.
    import re
    from functools import wraps

    from flask import g, has_request_context, request
    from shirokumalh_bi.dbapi import Cursor

    original = Cursor.execute

    @wraps(original)
    def track(cursor, operation, *args, **kw):
        result = original(cursor, operation, *args, **kw)
        if (
            has_request_context()
            and request.method == "POST"
            and request.path == "/api/v1/chart/data"
            and cursor.query_id
        ):
            # The three fixture charts are grouped queries, never pool probes.
            sql = re.sub(r"\A(?:\s+|--[^\n]*|/\*.*?\*/)*", "", operation, flags=re.DOTALL).upper().split()
            if sql[:1] in (["SELECT"], ["WITH"]) and "GROUP BY" in " ".join(sql):
                g.lh_ids = [*getattr(g, "lh_ids", []), cursor.query_id]
        return result

    Cursor.execute = track

    @app.after_request
    def report(response):
        ids = getattr(g, "lh_ids", None)
        if ids and response.status_code == 200:
            response.headers["X-Fixture-Query-Ids"] = ",".join(ids)
        return response

    port = int(os.environ.get("LH_BI_PORT", "0"))
    if port <= 0:
        raise SystemExit("LH_BI_PORT is required")
    from werkzeug.serving import make_server

    server = make_server(
        "127.0.0.1",
        port,
        app,
        threaded=True,
        request_handler=QuietRequestHandler.make(),
    )
    print(f"READY {port}", flush=True)
    try:
        server.serve_forever()
    finally:
        server.server_close()


if __name__ == "__main__":
    main()
