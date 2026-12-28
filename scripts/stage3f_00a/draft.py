"""Expand the hand-written trial plan into a deliberately unapproved review copy."""
import argparse
import csv
import io
import json
from pathlib import Path

from rehearse import (BASE, HERE, LEGACY, M, ORACLE, PLAN, SEED, check, reference, require,
                       sha, verify_plan, profile)

DOCS = M / "stage-3f-00a"
UNSET = "未記入"


def trials(conditions):
    require(sha(DOCS / "trials.tsv") ==
            "ab37979fd5d4cccebdcfcf23291fb775e97f4607f57e76ab0bcbfe42fe506a1e", "trial plan drift")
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
    return expand(verify_plan())


def expand(conditions):
    rows = list(trials(conditions))
    require(len(rows) == len({tuple(r[1:4]) for r in rows}) == 288, "draft expansion")
    for env in check.ENVS:
        cases = [r[3] for r in rows if r[2] == env]
        require(len(cases) == 144 and sum(":ok" in x for x in cases) == 37, "branch coverage")
    spec = profile()
    require(check.fingerprint([r[1:4] + r[6:10] for r in rows]) == check.TRIALS, "00a trial drift")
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
        "requirements": {"controls": check.SOURCES, "proposal": sha(DOCS / "README.md"),
                         "custody": sha(DOCS / "custody.md"), "role_ids": check.ROLES, "adr": "00a 適用なし"},
        "dependencies": {"local_acceptance": sha(M / "stage-3e-01b-0.md"),
                         "base": BASE, "plan": PLAN, "business_reference": LEGACY},
        "inputs": {"seed": SEED, "reference": reference(), "sha256": ORACLE},
        "config": {"environments": check.ENVS, "effective_limits": spec["limits"],
                   "profile_sha256": sha(DOCS / "profile.json"), "image": spec["image"],
                   "host": spec["host"], "approval": None},
        "toolchain": {"artifacts": spec["files"], "build": spec["build"], "tools": spec["tools"],
                      "runtime": spec["runtime"], "instruments": {p: sha(HERE / p) for p in
                      ("rehearse.py", "probe.mjs", "runtime.mjs", "draft.py", "handoff.py",
                       "test_preflight.py", "../check_stage3f.py", "../test_stage3f.py", "../test_stage3f_personal.py")}},
        "sampling": {"trials": sha(DOCS / "trials.tsv"), "expanded_rows": len(rows),
                     "prior_evidence": 0},
    }
    baseline = {"unit": "00a", "candidate": BASE, "registry": check.LOCK, "sources": check.SOURCES,
                "approved_at": None, "approved_by": UNSET, "decisions": {}, "rules": rule,
                "context": {k: check.fingerprint(v) for k, v in context.items()}}
    return scope, baseline, context


def package(documents):
    scope, baseline, context = documents
    files = {"scope.draft.tsv": scope.encode()}
    for name, data in (("00a.draft", baseline), ("context.draft", context)):
        files[name + ".json"] = (json.dumps(data, ensure_ascii=False, indent=2) + "\n").encode()
    files["profile.json"] = (DOCS / "profile.json").read_bytes()
    files["custody.md"] = (DOCS / "custody.md").read_bytes()
    files["trials.tsv"] = (DOCS / "trials.tsv").read_bytes()
    files["README.md"] = (DOCS / "README.md").read_bytes()
    files["SHA256SUMS"] = "".join(f"{check.digest(files[k])}  {k}\n" for k in sorted(files)).encode()
    return files


def verify_package(dest, files, stamp):
    require(not dest.is_symlink() and {x.name for x in dest.iterdir()} == set(files), "package inventory")
    require(check.digest(files["SHA256SUMS"]) == stamp, "package version")
    for name, content in files.items():
        path = dest / name
        require(not path.is_symlink() and path.is_file() and path.read_bytes() == content, "drift: " + name)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, help="review-only directory")
    parser.add_argument("--verify", metavar="SHA256", help="verify an existing draft against its index and source")
    args = parser.parse_args()
    files = package(draft())
    if args.verify is None:
        args.directory.mkdir(mode=0o700, exist_ok=False)
        for name, content in files.items():
            with (args.directory / name).open("xb") as target:
                target.write(content)
    stamp = check.digest(files["SHA256SUMS"]) if args.verify is None else args.verify
    verify_package(args.directory, files, stamp)
    print("DRAFT ONLY: 33 conditions, 2 environments, 288 proposed cases. Formal start held.")
    print("SHA256SUMS sha256", stamp)


if __name__ == "__main__":
    main()
