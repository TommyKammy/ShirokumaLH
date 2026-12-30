import pytest
from shirokumalh.quality import origins, validate


def test_composite():
    rows = [{"k": "雪", "i": i, "net": i} for i in range(2)]

    def check(batch):
        return validate(
            iter(batch),
            key=("k", "i"),
            required=("net",),
            checks={"nonnegative": lambda r: r["net"] >= 0},
        )

    assert check(rows) == 2
    for bad in (
        [],
        rows * 2,
        [dict(rows[0], net=None)],
        [{"i": 1}],
        [dict(rows[0], net=-1)],
    ):
        with pytest.raises(ValueError):
            check(bad)


def test_graph():
    graph = {"out": ["a", "b"], "a": ["x"], "b": ["x", "y"]}
    assert origins("out", graph, {"x", "y"}) == {"x", "y"}
    for bad in (
        {**graph, "b": ["out"]},
        {**graph, "b": []},
        {**graph, "b": ["unknown"]},
        {**graph, "x": ["y"]},
    ):
        with pytest.raises(ValueError):
            origins("out", bad, {"x", "y"})
