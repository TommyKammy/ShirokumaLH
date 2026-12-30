from unittest.mock import MagicMock

import pytest
from shirokumalh.dynamic import DynamicTable
from shirokumalh.errors import Error

DDL = """CREATE DYNAMIC TABLE D.S.T TARGET_LAG='60 SECONDS' WAREHOUSE=W AS
SELECT id, COUNT(*) AS lines, SUM(amount) AS net FROM D.S.SRC GROUP BY id"""
REFRESH = "ALTER DYNAMIC TABLE D.S.T REFRESH"
SHOW = "SHOW DYNAMIC TABLES"


def setup_table(path):
    conn = MagicMock(origin="http://localhost", in_transaction=False)
    dt = DynamicTable(conn, path)
    dt.execute(DDL)
    return dt, conn, conn.cursor.return_value.__enter__.return_value


@pytest.mark.parametrize("code", ["COMMIT_CONFLICT", "OPERATION_ID_EXPIRED"])
def test_pending_replay(tmp_path, code):
    path = tmp_path / "dt"
    dt, conn, c = setup_table(path)
    assert not dt.refresh_due()
    c.execute.side_effect = [None, Error("lost", code="OPERATION_OUTCOME_UNKNOWN")]
    with pytest.raises(Error):
        dt.execute(REFRESH)
    op = dt.execute(SHOW)["pending"]
    assert op == c.execute.call_args.kwargs["operation_id"]
    dt = DynamicTable(conn, path)
    c.execute.side_effect = [None, Error("rejected", code=code), None]
    assert dt.refresh_due()
    assert c.execute.call_args_list[-2].kwargs["operation_id"] == op
    assert c.execute.call_args.kwargs["operation_id"] != op
    assert dt.execute(SHOW)["pending"] is None


def test_reject_unsupported_before_ddl(tmp_path):
    conn = MagicMock(origin="http://localhost", in_transaction=False)
    dt = DynamicTable(conn, tmp_path / "state")
    for sql in (
        DDL + " LIMIT 1",
        DDL.replace("60", "0"),
        DDL.replace("SUM", "AVG"),
        DDL.replace("D.S.SRC", "D.S.T"),
    ):
        with pytest.raises(ValueError):
            dt.execute(sql)
    conn.cursor.assert_not_called()


def test_other_origin_or_transaction(tmp_path):
    dt, conn, c = setup_table(tmp_path / "state")
    c.reset_mock()
    conn.origin = "http://localhost:2222"
    with pytest.raises(ValueError):
        dt.execute(REFRESH)
    conn.in_transaction = True
    with pytest.raises(ValueError):
        dt.execute(REFRESH)
    c.execute.assert_not_called()
