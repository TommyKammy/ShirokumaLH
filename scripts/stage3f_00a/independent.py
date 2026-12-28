"""Expand the initial 00a scope from the frozen text alone. Never issue an approval."""
import argparse
from hashlib import sha256
from itertools import product
import json
import os
from pathlib import Path
import re

DOCS = Path(__file__).resolve().parents[2] / "docs/measurements"
# 9c0fca8. No dependency on the executor's manifest, generator or validator.
INSTRUCTIONS = "c743f54aeb149c6966ffe81fe25f0e66f3f0c7935d85ebda16b3c6276251dbe4"
DEFINITIONS = "ab37979fd5d4cccebdcfcf23291fb775e97f4607f57e76ab0bcbfe42fe506a1e"
REGISTRY = "14eec48f78c10f35d59f31e23db2b32c7b1faf73e561605e415dcc13cbfa86cd"
CANDIDATE = "f9d63d40fba86b7b6c8046cd501d9d4a62ff7ddb"
REFERENCE = "7c63ae6d324da2bd36915d231510644f3ff5541e6d216e33947fb197ebebf8c8"
HEADER = "registry id environment case candidate baseline input oracle counterexample evidence owner reviewer"
ENVIRONMENTS = ("Native", "Workersローカル")


def read_source(path, pin):
    data = path.read_bytes()
    if sha256(data).hexdigest() != pin:
        raise ValueError("frozen source changed: " + path.name)
    return data.decode("utf-8").splitlines()


def amounts():
    reference = []
    for key in range(1, 13):
        value = (810033 + 137 * key) % 10000
        if key % 4 == 0:
            value = -value
        reference.append([key, value, "sale" if value > 0 else "return", "integer", "integer", "text"])
    packed = json.dumps(reference, separators=(",", ":")).encode()
    values = [r[1] for r in reference]
    if sum(values) != 4308 or sha256(packed).hexdigest() != REFERENCE:
        raise ValueError("independent reference mismatch")
    return values


def instructions(reply, values):
    """Read data only. Surrounding commentary is kept in the original reply."""
    lines = reply.splitlines()
    totals = [line for line in lines if line.startswith("AMOUNTS ")]
    if lines.count("SCOPE") != 1 or lines.count("END") != 1 or len(totals) != 1:
        raise ValueError("expected one SCOPE block and one AMOUNTS line")
    if totals[0] != "AMOUNTS " + " ".join(map(str, values)):
        raise ValueError("reviewer reference mismatch")
    body = lines[lines.index("SCOPE") + 1:lines.index("END")]
    if len(body) != 33 or any(not re.fullmatch(r"00a-[0-9]{3}( [1-9]){3}", s) for s in body):
        raise ValueError("invalid or incomplete reviewer expansion")
    return [line.split(" ") for line in body]


def expand(reply=None, baseline=None):
    """Use the reviewer's ordered instructions if supplied, with a per-ID cross-check."""
    read_source(DOCS / "stage-3f-00a/README.md", INSTRUCTIONS)
    definitions = read_source(DOCS / "stage-3f-00a/trials.tsv", DEFINITIONS)[1:]
    register = read_source(DOCS / "stage-3f-v81.tsv", REGISTRY)
    criteria = {line.split("\t")[1]: line.split("\t")[5:] for line in register
                if line.startswith("C\t00a-")}
    values = amounts()
    spec = instructions(reply, values) if reply is not None else None
    if len(definitions) != 33 or len(criteria) != 33:
        raise ValueError("00a coverage")
    if baseline is None:
        baseline, owner, reviewer = ("未記入",) * 3
    elif spec is not None and re.fullmatch("[0-9a-f]{64}", baseline):
        owner, reviewer = "codex", "gemini"
    else:
        raise ValueError("binding requires reviewer instructions and a manifest SHA256")

    rows = [HEADER.split()]
    for pos, definition in enumerate(definitions):
        code, action, controls, mutations, repeat = definition.split("\t")
        if code != f"00a-{pos+1:03}" or repeat != ("2" if pos < 2 else "1"):
            raise ValueError("condition order or repeat count")
        expected, proof = criteria[code]
        branches = (controls.split("／"), mutations.split("、"))
        counts = [code, str(len(branches[0])), str(len(branches[1])), repeat]
        instruction = spec[pos] if spec is not None else counts
        if instruction != counts:
            raise ValueError("reviewer branch mismatch at " + code)
        success, negative, runs = map(int, instruction[1:])
        for env, kind in product(ENVIRONMENTS, (0, 1)):
            length = (success, negative)[kind]
            tag = ("ok", "ng")[kind]
            for index, cycle in product(range(length), range(1, runs + 1)):
                label = branches[kind][index]
                trial = f"local:{tag}{index+1:02}:r{cycle}"
                oracle = ("正常対照 ", "拒否・保留 ")[kind] + label + " ｜ " + expected
                rows.append([REGISTRY, code, env, trial, CANDIDATE, baseline, action, oracle,
                             label if kind else mutations, proof, owner, reviewer])
    if len({tuple(r[1:4]) for r in rows[1:]}) != 288 or len(rows) != 289:
        raise ValueError("trial coverage")
    return "".join("\t".join(row) + "\n" for row in rows).encode("utf-8")


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("output", type=Path)
    cli.add_argument("--reply", type=Path, help="unchanged reviewer reply with SCOPE and AMOUNTS")
    cli.add_argument("--baseline", help="SHA256 of a separately approved 00a manifest, requires --reply")
    args = cli.parse_args()
    data = expand(args.reply.read_bytes().decode("utf-8") if args.reply else None, args.baseline)
    with os.fdopen(os.open(args.output, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "wb") as f:
        f.write(data)
    print("Independent expansion only. No collection or approval.")
    print("Scope SHA256", sha256(data).hexdigest())
    print("Reference SHA256", REFERENCE)


if __name__ == "__main__":
    main()
