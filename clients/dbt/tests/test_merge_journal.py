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


def test_correct_only_rejected(tmp_path):
    c = Cursor("OBJECT_NOT_FOUND")
    path = tmp_path / "state"
    with pytest.raises(Error):
        apply_merge(c, "bad", path, "one", "scope")
    with pytest.raises(ValueError):
        apply_merge(c, "ok", path, "two", "scope")
    with pytest.raises(ValueError):
        apply_merge(c, "ok", path, "one", "scope", replace_rejected="wrong")
    assert apply_merge(c, "ok", path, "one", "scope", replace_rejected="bad")
    assert c.ops[0] != c.ops[1]
    assert not apply_merge(c, "ok", path, "one", "scope")
    assert apply_merge(c, "next", path, "two", "scope")


@pytest.mark.parametrize("code", ["OPERATION_OUTCOME_UNKNOWN", "OPERATION_ID_EXPIRED"])
def test_rejection_on_replay_is_not_proof(tmp_path, code):
    c = Cursor(code, "OBJECT_NOT_FOUND")
    args = (tmp_path / "state", "one", "scope")
    for _ in range(2):
        with pytest.raises(Error):
            apply_merge(c, "old", *args)
    with pytest.raises(ValueError):
        apply_merge(c, "new", *args, replace_rejected="old")
    assert apply_merge(c, "old", *args)
    assert len(set(c.ops)) == 1


def test_discard_requires_rejected_identity(tmp_path):
    from merge_journal import discard_rejected

    c = Cursor("SYNTAX_ERROR")
    path = tmp_path / "journal"
    with pytest.raises(Error):
        apply_merge(c, "bad", path, "j", "s")
    with pytest.raises(ValueError):
        discard_rejected(c, path, "j", "other", "bad")
    discard_rejected(c, path, "j", "s", "bad")
    assert apply_merge(c, "ok", path, "next", "s")
    with pytest.raises(ValueError):
        discard_rejected(c, path, "next", "s", "ok")


def test_discard_does_not_initialize_journal(tmp_path):
    import sqlite3

    from merge_journal import discard_rejected

    path = tmp_path / "empty"
    for invalid in (path, ":memory:", ""):
        with pytest.raises(ValueError):
            discard_rejected(Cursor(), invalid, "job", "scope", "bad")
    assert not path.exists()
    db = sqlite3.connect(path)
    db.execute("CREATE TABLE runs(job TEXT PRIMARY KEY)")
    db.close()
    with pytest.raises(ValueError):
        discard_rejected(Cursor(), path, "job", "scope", "bad")


def test_first_rejection_after_confirmed_conflict(tmp_path):
    c = Cursor("COMMIT_CONFLICT", "SYNTAX_ERROR")
    args = (tmp_path / "state", "job", "scope")
    with pytest.raises(Error):
        apply_merge(c, "bad", *args)
    assert apply_merge(c, "fixed", *args, replace_rejected="bad")
    assert len(set(c.ops)) == 3
