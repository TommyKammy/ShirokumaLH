from unittest.mock import Mock

import pytest
from shirokumalh.errors import Error
from shirokumalh.recovery import TableGroup, replay_commits


def test_partial_completion_resumes_without_reissuing_success():
    first, second = Mock(), Mock()
    group = TableGroup({"t": first, "u": second}).begin()
    second.execute.side_effect = [Error("transport", code="NETWORK_ERROR"), None]
    with pytest.raises(Error):
        group.commit()
    assert group.committed == ["t"] and group.active == ["u"]
    with pytest.raises(RuntimeError):
        group.rollback()
    group.commit()
    assert group.committed == ["t", "u"]
    assert first.execute.call_count == 2
    assert second.execute.call_args_list[-1] == second.execute.call_args_list[-2]


def test_recorded_operation_first():
    a, b, observer = Mock(), Mock(), Mock()
    first, second = TableGroup({"a": a, "b": b}).operations.values()
    seen = []
    for c in (a, b):
        c.execute.side_effect = lambda _, operation_id: seen.append(operation_id)
    observer.execute.return_value.fetchall.side_effect = [
        Error("missing", code="OBJECT_NOT_FOUND"),
        [(second, "UPDATE", "UNKNOWN")],
        [(second, "UPDATE", "COMMITTED")],
        [(first, "UPDATE", "COMMITTED")],
    ]
    assert replay_commits(observer, [(a, first), (b, second)]) == [second]
    assert seen == [second, first]


def test_no_new_operation_on_failure():
    c, observer = Mock(), Mock()
    op = TableGroup({"a": c}).operations["a"]
    observer.execute.return_value.fetchall.return_value = [(op, "UPDATE", "FAILED")]
    with pytest.raises(RuntimeError):
        replay_commits(observer, [(c, op)])
    c.execute.assert_not_called()


def test_group_start_failure_rolls_back_prior_session():
    a, b = Mock(), Mock()
    b.execute.side_effect = TimeoutError()
    group = TableGroup({"a": a, "b": b})
    with pytest.raises(TimeoutError):
        group.begin()
    a.execute.assert_called_with("ROLLBACK")
    assert group.state == "rolled_back"


def test_journal_resumes_only_unconfirmed_after_restart(tmp_path):
    from shirokumalh.recovery import CommitJournal

    path = tmp_path / "pending.sqlite"
    j = CommitJournal(path, "batch")
    ids = j.prepare(["first", "second"])
    with pytest.raises(FileExistsError):
        j.prepare(["first"])
    j.close()
    wrong = CommitJournal(path, "another")
    with pytest.raises(ValueError):
        wrong.pending()
    wrong.close()
    a, b, observer = Mock(), Mock(), Mock()
    observer.execute.return_value.fetchall.side_effect = [
        [(ids["first"], "MERGE", "UNKNOWN")],
        Error("missing", code="OBJECT_NOT_FOUND"),
        [(ids["first"], "MERGE", "COMMITTED")],
    ]
    b.execute.side_effect = TimeoutError()
    j = CommitJournal(path, "batch")
    with pytest.raises(ValueError):
        j.resume(observer, {"first": a, "second": a})
    with pytest.raises(ValueError):
        j.resume(observer, {"first": observer, "second": b})
    with pytest.raises(TimeoutError):
        j.resume(observer, {"first": a, "second": b})
    j.close()
    j = CommitJournal(path, "batch")
    assert j.pending() == {"second": ids["second"]}
    j.close()
