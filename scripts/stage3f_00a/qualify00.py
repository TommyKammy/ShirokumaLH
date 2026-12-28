"""Exercise v7 and the pinned v8.2 controls on synthetic fixtures, before approval."""
import argparse
from pathlib import Path
import re
import subprocess
import sys
from tempfile import TemporaryDirectory

from rehearse import ROOT, check, sha
from trials00 import REGRESSIONS
from vault00 import blob, need, now, write

PLAN = "9c0fca85f3a576369ac7e3376738837d3025e866"
OLD = "a6648473745e9ac390c148b343575bff6c37130d"
CHECKER = "217bfe555cdbe0da8fabf0b9d0af0fc4ea33eba3cef7debc8d438e3f5cb72471"
SUITES = {
    "v7": (OLD, "scripts/test_stage3f.py", 31),
    "technical": (PLAN, "scripts/test_stage3f.py", 59),
    "personal": (PLAN, "scripts/test_stage3f_personal.py", 11),
    "preflight": (PLAN, "scripts/stage3f_00a/test_preflight.py", 12),
}


def validate(data):
    need(check.moment(data["finished"]) <= now(), "qualification time")
    need(data["kind"] == "synthetic" and set(data["suites"]) == set(SUITES), "suite coverage")
    for name, (commit, path, count) in SUITES.items():
        info = data["suites"][name]
        need(info["commit"] == commit and info["path"] == path and info["returncode"] == 0,
             "test version")
        need(info.get("checker") == (check.V7_CHECKER if commit == OLD else CHECKER), "checker pin")
        log = info["log"]
        passed = re.findall(r"^(test_\w+) .* \.\.\. ok$", log, flags=re.M)
        need(len(set(passed)) == len(passed) == count and log.rstrip().endswith("\nOK")
             and f"Ran {count} tests" in log, "missing or skipped tests: " + name)
        if name == "technical":
            for tests in REGRESSIONS.values():
                need(all("test_" + t in passed for t in tests.split()), "required checker controls")


def run():
    data = dict(kind="synthetic", suites={})
    with TemporaryDirectory() as temp:
        for commit in (OLD, PLAN):
            dest = Path(temp) / commit
            dest.mkdir()
            # No working-tree inputs. Both suites require a real Git commit.
            subprocess.run(["git", "clone", "--quiet", "--local", "--no-checkout", ROOT, dest], check=True)
            subprocess.run(["git", "checkout", "--quiet", "--detach", commit], cwd=dest, check=True)
            checker = sha(dest / "scripts/check_stage3f.py")
            if commit == OLD:
                need(checker == check.V7_CHECKER, "legacy drift")
            for name, (version, path, count) in SUITES.items():
                if version != commit:
                    continue
                print(name, count, flush=True)
                result = subprocess.run([sys.executable, "-B", path, "-v"], cwd=dest, text=True,
                                        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=900)
                data["suites"][name] = dict(path=path, commit=commit, checker=checker,
                                            returncode=result.returncode, log=result.stdout)
                if result.returncode:
                    raise ValueError(result.stdout[-1500:])
    data["finished"] = now().isoformat()
    validate(data)
    return data


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    print(write(parser.parse_args().output, blob(run())))
