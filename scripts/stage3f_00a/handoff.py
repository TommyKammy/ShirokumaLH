"""Disposable custody drill with synthetic bytes only. No real identities or approval."""
from datetime import datetime
import os
import re
from pathlib import Path
import subprocess
import tempfile

from rehearse import check, profile, require, sha


def distinct(roster, reviewer, keeper, user):
    units = set(check.audit())
    require(set(roster) == set(units) and len(units) == 42, "incomplete roster")
    require(all(type(ids) is list and ids for ids in roster.values()), "empty assignment")
    owners = [person for ids in roster.values() for person in ids]
    others = [reviewer, keeper, user]
    for person in owners + others:
        require(check.valid(person) and person.casefold() not in {"未定", "未決", "n/a", "tbd"}, "unknown identity")
    normalize = lambda person: person.strip().casefold()
    separate = set(map(normalize, others))
    require(len(separate) == 3 and separate.isdisjoint(map(normalize, owners)), "role conflict")


def current(record, latest, stamp, now):
    require(type(latest) is int and latest > 0 and type(record["sequence"]) is int, "bad sequence")
    require(isinstance(stamp, str) and re.fullmatch("[0-9a-f]{64}", stamp), "bad digest")
    require(record["sequence"] == latest and record["state"] == "active", "not current")
    require(record["digest"] == stamp, "digest")
    start, end = (datetime.fromisoformat(record[k]) for k in ("effective", "expires"))
    require(all(t.tzinfo for t in (start, end, now)) and start <= now < end, "out of term")


def compare_scope(data, independent):
    """Compare all twelve fields with the reviewer's separate copy, including ordinal and actors."""
    def rows(raw):
        check.canonical_tsv(raw)
        parsed = check.read_rows(raw, check.EXPECTED)
        require(len(parsed) == 288 and all(sum(k[1] == env for k in parsed) == 144
                                         for env in check.ENVS), "trial coverage")
        return parsed
    observed = rows(data)
    require(list(observed.values()) == list(rows(independent).values()), "independent scope")
    return check.digest(data), check.scope_hash(list(observed.values()))


def drill():
    # The host plays the custodian. Both guest roles have only a read-only mount.
    # These guests are not independent of the host administrator.
    docker = ["docker", "--host", "unix://" + str(Path.home() / ".colima/shirokumalh/docker.sock")]
    with tempfile.TemporaryDirectory(prefix=".lh00a-handoff-", dir=Path.home()) as temp:
        store = Path(temp) / "keeper"
        store.mkdir(mode=0o755)
        source = Path(temp) / "synthetic"
        source.write_bytes(b"00a SYNTHETIC ONLY\n")
        stamp = sha(source)
        item = store / "fixture"
        with item.open("xb") as f:
            f.write(source.read_bytes())
        item.chmod(0o444)
        source.write_bytes(b"changed")
        require(sha(item) == stamp != sha(source), "copy separation")
        script = """
          const fs = require('node:fs'), assert = require('node:assert/strict');
          const bytes = fs.readFileSync('/keeper/fixture');
          assert.equal(require('node:crypto').createHash('sha256').update(bytes).digest('hex'),process.argv[1]);
          for(const op of [()=>fs.writeFileSync('/keeper/fixture','x'),
                           ()=>fs.unlinkSync('/keeper/fixture'),
                           ()=>fs.writeFileSync('/keeper/extra','x')])
            assert.throws(op, {code:'EROFS'});
        """
        for uid in ("1001", "1002"):
            subprocess.run([*docker, "run", "--rm", "--pull=never", "--read-only", "--network=none",
                            "--user", uid + ":" + uid, "--cap-drop=ALL", "--security-opt=no-new-privileges",
                            "--memory=256m", "--cpus=1", "--pids-limit=32", "--mount",
                            f"type=bind,src={store},dst=/keeper,readonly", profile()["image"],
                            "node", "-e", script, stamp], check=True,
                           env={"PATH": os.environ["PATH"], "HOME": str(Path.home())})
        require(sha(item) == stamp, "archive drift")
    print("SYNTHETIC ONLY: separate copy, two readers, six writes/deletions denied. No custody established.")


if __name__ == "__main__":
    drill()
