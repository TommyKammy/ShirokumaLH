"""ShirokumaLH BI integration package.

Provides a PEP 249 DB-API 2.0 adapter and a SQLAlchemy 1.4 dialect for the
ShirokumaLH SQL API, plus a Superset 6.x DB engine spec.  The SQL API client is
the separately owned ``shirokumalh`` Python package contract:

    connection = shirokumalh.connect(base_url, token=pat)
    cursor = connection.cursor().execute(sql)
    table = cursor.fetch_arrow_table()  # pyarrow.Table
    cursor.cancel()
    cursor.query_id
    connection.close()

Tokens are read from the process environment (``LH_PAT`` by default) or an
explicit ``token=`` argument to ``connect``.  They are never accepted in a
SQLAlchemy URI and never stored in Superset's metadata database.
"""

__version__ = "0.1.0"


def register() -> None:
    """Register the SQLAlchemy dialect without relying on installed entry points.

    Normal installations through ``pyproject.toml`` register the SQLAlchemy
    dialect and Superset engine spec entry points automatically.  Calling
    ``register()`` early is an optional fallback for source-tree usage.
    """
    from sqlalchemy.dialects import registry

    registry.register("shirokumalh", "shirokumalh_bi.dialect", "ShirokumaDialect")
    registry.register("shirokumalh.pat", "shirokumalh_bi.dialect", "ShirokumaDialect")


__all__ = ["__version__", "register"]
