from types import SimpleNamespace

import pytest
from merge_journal import apply_merge
from shirokumalh.errors import Error


class Cursor:
    def __init__(self, *errors):
        self.connection = SimpleNamespace(origin="local")
        self.errors = list(errors)
        self.ops = []

    def execute(self, sql, *, operation_id):
        self.ops.append(operation_id)
        if self.errors:
            raise Error(code=self.errors.pop(0))


def test_retry(tmp_path):
    c = Cursor("OPERATION_OUTCOME_UNKNOWN")
    path = tmp_path / "journal"

    def run(job="j", scope="m", sql="merge into t"):
        return apply_merge(c, sql, path, job, scope)

    with pytest.raises(Error):
        run()
    for args in [{"job": "next"}, {"scope": "other"}, {"sql": "merge into t2"}]:
        with pytest.raises(ValueError):
            run(**args)
    assert run()
    assert c.ops[0] == c.ops[1]
    assert not run()
    assert len(c.ops) == 2
    assert run("next")
    assert c.ops[2] != c.ops[1]


def test_conflict(tmp_path):
    c = Cursor("COMMIT_CONFLICT", "COMMIT_CONFLICT")
    args = (c, "merge into t", tmp_path / "journal", "j", "m")
    with pytest.raises(Error):
        apply_merge(*args)
    assert len(c.ops) == 2 and c.ops[0] != c.ops[1]
    assert apply_merge(*args)
    assert c.ops[2] == c.ops[1]
