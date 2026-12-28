from threading import RLock
from unittest.mock import Mock

import pytest
from shirokumalh.errors import OperationalError, ProgrammingError, client_error
from shirokumalh.transaction import transaction


def connection(error):
    conn = Mock(in_transaction=False, _lock=RLock())

    def execute(sql, *args, **kwargs):
        if sql.startswith("SELECT committed_at"):
            return Mock(fetchall=lambda: [(1, "v1")])
        if sql.startswith("INSERT OVERWRITE"):
            raise client_error(OperationalError, "original", code=error)
        if sql.startswith("DROP"):
            raise client_error(OperationalError, "cleanup")
        return None

    conn.execute.side_effect = execute
    return conn


@pytest.mark.parametrize(
    "code,drop",
    [
        ("COMMIT_CONFLICT", True),
        ("OPERATION_OUTCOME_UNKNOWN", False),
        ("NETWORK_ERROR", False),
    ],
)
def test_commit_error_preserved(code, drop):
    conn = connection(code)
    with (
        pytest.raises(OperationalError, match="original"),
        transaction(conn, "sales") as tx,
    ):
        tx.execute("UPDATE sales SET id=2")
        tx.commit()
    assert not conn.in_transaction
    assert (
        any(c.args[0].startswith("DROP") for c in conn.execute.call_args_list) == drop
    )


def test_failed_statement_aborts():
    conn = connection(None)
    with (
        pytest.raises(ProgrammingError, match="no longer active"),
        transaction(conn, "sales") as tx,
    ):
        with pytest.raises(ProgrammingError):
            tx.execute("DELETE FROM other")
        tx.commit()
    assert not conn.in_transaction
    assert not any(
        c.args[0].startswith("INSERT OVERWRITE") for c in conn.execute.call_args_list
    )
