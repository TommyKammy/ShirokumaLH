from types import SimpleNamespace

import pytest
from shirokumalh.batch import InsertQueue
from shirokumalh.errors import Error


class Cursor:
    connection = SimpleNamespace(origin="local", in_transaction=False, autocommit=True)

    def __init__(self, *errors):
        self.errors = list(errors)
        self.calls = []

    def execute(self, sql, *, operation_id):
        self.calls.append((sql, operation_id))
        if self.errors:
            raise Error(code=self.errors.pop(0))


def queue(path, c, size=2):
    return InsertQueue(path, c, "d.s.t", scope="source", size=size, wait_ms=1000)


@pytest.mark.parametrize(
    "code", ["OPERATION_OUTCOME_UNKNOWN", "OPERATION_ID_EXPIRED", "INTERNAL_ERROR"]
)
def test_restart(tmp_path, code):
    path = tmp_path / "queue"
    c = Cursor(code)
    q = queue(path, c)
    q.add("a", (1, "O'Brien"))
    with pytest.raises(Error):
        q.add("b", (2, None))
    q.close()
    q = queue(path, c, 1)
    assert q.add("c", (3, "雪")) == 3
    assert c.calls[0] == c.calls[1]
    assert c.calls[0][0] == "INSERT INTO d.s.t VALUES (1,'O''Brien'),(2,NULL)"
    assert c.calls[2][1] != c.calls[1][1]
    assert q.add("b", (2, None)) == 0
    with pytest.raises(ValueError):
        q.add("b", (4, None))
    q.close()
    with pytest.raises(ValueError):
        InsertQueue(path, c, "d.s.other", scope="source")


def test_deadline(tmp_path, monkeypatch):
    now = 0
    monkeypatch.setattr("shirokumalh.batch.time.time_ns", lambda: now)
    q = queue(tmp_path / "file", Cursor())
    assert q.add("a", (1,)) == 0
    now = 999999999
    assert q.poll() == 0
    now += 1
    assert q.poll() == 1
    q.close()


def test_conflict_bounded(tmp_path):
    c = Cursor("COMMIT_CONFLICT", "COMMIT_CONFLICT")
    q = queue(tmp_path / "file", c, 1)
    with pytest.raises(Error):
        q.add("a", (1,))
    assert len(c.calls) == 2 and c.calls[0][1] != c.calls[1][1]
    assert q.flush() == 1 and c.calls[1] == c.calls[2]
    q.close()


def test_transaction_rejected_before_enqueue(tmp_path):
    c = Cursor()
    c.connection = SimpleNamespace(origin="local", in_transaction=True, autocommit=True)
    q = queue(tmp_path / "queue", c, 1)
    with pytest.raises(ValueError):
        q.add("a", (1,))
    c.connection.in_transaction = False
    assert q.flush() == 0
    assert not c.calls
    q.close()


def test_idle_consumer(tmp_path, monkeypatch):
    import queue

    now = 0
    monkeypatch.setattr("shirokumalh.batch.time.time_ns", lambda: now)
    c = Cursor()
    q = InsertQueue(tmp_path / "idle", c, "d.s.t", scope="idle", size=3, wait_ms=100)
    q.add("a", (1,))
    now = 40_000_000
    calls = []

    class Source:
        def get(self, *, timeout):
            nonlocal now
            calls.append(timeout)
            if len(calls) == 1:
                now += 60_000_000
                raise queue.Empty
            assert len(c.calls) == 1
            if len(calls) == 2:
                return "b", (2,)
            return None

    assert q.consume(Source()) == 2
    assert calls == [0.06, None, 0.1]
    assert len(c.calls) == 2
    q.close()


def test_compact_keeps_pending_and_identity(tmp_path):
    path = tmp_path / "queue"
    c = Cursor()
    q = queue(path, c)
    big = ("雪" * 512,)
    q.add("a", big)
    q.add("b", (1,))
    c.errors.append("OPERATION_OUTCOME_UNKNOWN")
    q.add("c", big)
    with pytest.raises(Error):
        q.add("d", (2,))
    assert q.compact() == 2
    assert q.compact() == 0
    q.close()
    q = queue(path, c)
    assert q.poll() == 2
    assert c.calls[-1] == c.calls[-2]
    assert q.add("a", big) == q.add("b", (1,)) == 0
    for key in ("a", "b"):
        with pytest.raises(ValueError):
            q.add(key, (9,))
    q.close()


def test_repair_after_restart_preserves_fifo(tmp_path):
    c = Cursor("INVALID_PARAMETER_VALUE")
    path = tmp_path / "events"
    q = queue(path, c)
    q.add("a", (1,))
    with pytest.raises(Error):
        q.add("b", ("bad",))
    q.close()
    q = queue(path, c)
    with pytest.raises(ValueError):
        q.flush()
    with pytest.raises(ValueError):
        q.add("c", (3,))
    q.correct_rejected("b", (2,))
    assert q.flush() == 2
    assert c.calls[1][0].endswith("(1),(2)")
    assert c.calls[0][1] != c.calls[1][1]
    with pytest.raises(ValueError):
        q.correct_rejected("b", (3,))
    q.close()


@pytest.mark.parametrize("code", ["OPERATION_OUTCOME_UNKNOWN", "OPERATION_ID_EXPIRED"])
def test_replay_cannot_be_rewritten(tmp_path, code):
    c = Cursor(code, "INVALID_PARAMETER_VALUE")
    q = queue(tmp_path / "events", c, 1)
    with pytest.raises(Error):
        q.add("a", (1,))
    with pytest.raises(Error):
        q.flush()
    with pytest.raises(ValueError):
        q.correct_rejected("a", (2,))
    assert q.flush() == 1
    assert len(set(c.calls)) == 1
    q.close()


def test_discard_only_selected_rejected_event(tmp_path):
    c = Cursor("INVALID_PARAMETER_VALUE")
    q = queue(tmp_path / "file", c)
    q.add("a", (1,))
    with pytest.raises(Error):
        q.add("b", ("bad",))
    q.discard_rejected("b")
    with pytest.raises(ValueError):
        q.discard_rejected("a")
    assert q.flush() == 1
    assert c.calls[-1][0].endswith("VALUES (1)")
    q.close()


def test_repair_after_confirmed_conflict(tmp_path):
    c = Cursor("COMMIT_CONFLICT", "INVALID_PARAMETER_VALUE")
    q = queue(tmp_path / "queue", c, 1)
    with pytest.raises(Error):
        q.add("a", ("bad",))
    q.correct_rejected("a", (1,))
    assert q.flush() == 1
    assert len({op for _, op in c.calls}) == 3
    q.close()
