"""Expand the hand-written trial plan into a deliberately unapproved review copy."""
import argparse
import csv
import io
import json
from pathlib import Path

from rehearse import (BASE, HERE, LEGACY, M, ORACLE, PLAN, SEED, check, reference, require,
                       sha, verify_plan)

DOCS = M / "stage-3f-00a"
UNSET = "未記入"


def trials(conditions):
    with (DOCS / "trials.tsv").open(encoding="utf-8", newline="") as source:
        header, *rows = csv.reader(source, delimiter="\t")
    require(len(header) == 5 and [r[0] for r in rows] == [r[0] for r in conditions], "trial IDs")
    for trial, condition in zip(rows, conditions):
        code, test, normal, negative, count = trial
        require(int(count) == (2 if code in ("00a-001", "00a-002") else 1), code)
        failures = negative.split("、")
        require(len(failures) == len(set(failures)) and all(failures), "failure cases")
        for env in check.ENVS:
            cases = [(f"ok{i:02}", value) for i, value in enumerate(normal.split("／"), 1)]
            cases += [(f"ng{i:02}", value) for i, value in enumerate(failures, 1)]
            for branch, injection in cases:
                positive = branch.startswith("ok")
                for ordinal in range(1, int(count)+1):
                    case = f"local:{branch}:r{ordinal}"
                    expected = ("正常対照 " + injection if positive else "拒否・保留 " + injection)
                    yield [check.LOCK, code, env, case, BASE, UNSET, test, expected + " ｜ " +
                           condition[4], negative if positive else injection, condition[5], UNSET, UNSET]


def draft():
    conditions = verify_plan()
    rows = list(trials(conditions))
    require(len(rows) == len({tuple(r[1:4]) for r in rows}) == 288, "draft expansion")
    stream = io.StringIO()
    writer = csv.writer(stream, delimiter="\t", lineterminator="\n")
    writer.writerow(check.EXPECTED)
    writer.writerows(rows)
    scope = stream.getvalue()
    require(all(len(r.split("\t")) == len(check.EXPECTED) for r in scope.splitlines()), "TSV")
    rule = {r[0]: {"unexpected": ["count", "eq", 0]} for r in conditions}
    for key in ("00a-001", "00a-002"):
        rule[key].update(rows=["rows", "eq", 12], differing_fields=["count", "eq", 0])
    # Rows/count refer to the unmodified control. Negative cases assert the expected diagnosis.
    context = {
        "requirements": {"controls": check.SOURCES, "proposal": sha(DOCS / "README.md")},
        "dependencies": {"local_acceptance": sha(M / "stage-3e-01b-0.md"),
                         "base": BASE, "plan": PLAN, "business_reference": LEGACY},
        "inputs": {"seed": SEED, "reference": reference(), "sha256": ORACLE},
        "config": {"environments": check.ENVS, "effective_limits": None, "approval": None},
        "toolchain": {p: sha(HERE / p) for p in ("rehearse.py", "probe.mjs", "draft.py")},
        "sampling": {"trials": sha(DOCS / "trials.tsv"), "expanded_rows": len(rows),
                     "prior_evidence": 0},
    }
    baseline = {"unit": "00a", "candidate": BASE, "registry": check.LOCK, "sources": check.SOURCES,
                "approved_at": None, "approved_by": UNSET, "decisions": {}, "rules": rule,
                "context": {k: check.fingerprint(v) for k, v in context.items()}}
    return scope, baseline, context


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, help="new review-only directory")
    dest = parser.parse_args().directory
    scope, baseline, context = draft()
    dest.mkdir(mode=0o700, exist_ok=False)
    (dest / "scope.draft.tsv").write_text(scope, encoding="utf-8")
    for name, data in (("00a.draft", baseline), ("context.draft", context)):
        (dest / (name + ".json")).write_text(json.dumps(data, ensure_ascii=False, indent=2)
                                            + "\n", encoding="utf-8")
    print("DRAFT ONLY: 33 conditions, 2 environments, 288 proposed cases. Formal start held.")


if __name__ == "__main__":
    main()
