"""Validate the resolved Python runtime before launching the isolated demo."""

import os
import re
import sys
from importlib.metadata import distributions
from pathlib import Path

LOCAL = {
    "sql": (),
    "notebook": ("shirokumalh", "shirokumalh-bi"),
    "dbt": ("shirokumalh", "dbt-shirokumalh"),
    "large": ("shirokumalh", "dbt-shirokumalh"),
    "superset": ("shirokumalh-bi",),
}


def check(profile):
    lock = Path("samples/quickstart/locks") / f"{profile}.txt"
    expected = set(lock.read_text().splitlines())
    if profile == "notebook" and sys.platform == "linux":
        expected.update(lock.with_name("notebook-linux.txt").read_text().splitlines())
    expected.update(f"{name}==0.1.0" for name in LOCAL[profile])
    actual = set()
    for dist in distributions():
        name = re.sub(r"[-_.]+", "-", dist.metadata["Name"]).lower()
        actual.add(f"{name}=={dist.version}")
    if actual != expected:
        raise RuntimeError(
            f"{profile} dependency mismatch: missing={sorted(expected - actual)}, "
            f"unexpected={sorted(actual - expected)}"
        )


if __name__ == "__main__":
    check(sys.argv[1])
    if len(sys.argv) > 2:
        os.execvp(sys.argv[2], sys.argv[2:])
