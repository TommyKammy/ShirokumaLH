"""Offline stage 3F plan checks. No generated baseline or automatic sign-off."""
import argparse
import graphlib
import hashlib
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parents[1]
LOCK = "e977c8c8ec499c1256880ac74a4d07ab0b4879099a4517f3e7750f6f0753f06d"
ENVS = ["Native", "Workersローカル"]
FIELDS = ["条件ID", "由来", "指摘", "入力・着眼点", "期待結果", "必須原票"]
EXPECTED = ["registry", "id", "environment", "case", "candidate", "baseline",
            "input", "oracle", "counterexample", "evidence", "owner", "reviewer"]
CAPTURE = EXPECTED + ["sha256"]
SUMMARY = "4c5de5bf64c5788c6aca84114adc4f9e331fce6a8e6eb8f4d9aefc57d650d806"
ACTUAL = EXPECTED + ["result", "file", "sha256"]


def require(condition, detail):
    if not condition:
        raise ValueError(detail)


def digest(data):
    return hashlib.sha256(data).hexdigest()


def md(fields):
    return "| " + " | ".join(fields) + " |"


def document(path, units, conditions, ticket):
    text = path.read_text(encoding="utf-8")
    require("第6版 ｜" in text, path)
    if ticket:
        require(text.splitlines()[2].startswith("第6版 ｜ **未実施・保留** ｜") and
                "**結論**　両環境の全行合格と独立確認まで保留。" in text, f"{path} status")
    headings = re.findall(r"^### (.+)$", text, re.M)
    require(headings == [k + "　" + units[k][0] for k in units], f"{path} titles")
    expected_rows = []
    summary = []
    checks = []
    for key, section in zip(units, text.split("\n### ")[1:]):
        title, deps, proof = units[key]
        rows = conditions[key]
        label = f"{rows[0][0]}〜{rows[-1][0]}（{len(rows)}件）"
        columns = FIELDS + (ENVS if ticket else [])
        table = [md(columns), "|" + "---|" * len(columns)]
        table += [md(r + (["未実施"] * 2 if ticket else [])) for r in rows]
        expected_rows.extend(table[2:])
        require(("\n" + "\n".join(table) + "\n") in section, f"{path} {key} table")
        if ticket:
            summary.append(md([key, label, proof, "未実施", "未実施"]))
            checks.append(md([key, deps + " 未確認", "未記入", "未判定", "未確認"]))
        else:
            prior = "・".join(f"[{k}]({k[:2]}.md)" for k in deps.split())
            if deps == "B-0":
                prior = "B-0のローカル受入記録と基準版の確認"
            for field, value in [("先行", prior), ("提出物", proof), ("受入試験", label)]:
                matches = re.findall(r"^\*\*" + field + r"\*\*　(.*)$", section, re.M)
                require(matches == [value], f"{path} {key} {field}")
    require(re.findall(r"^\s*\|\s*\d\d[a-z]-[^\n]*", text, re.M)
            == expected_rows, f"{path} IDs")
    if ticket:
        require(re.findall(r"^\| \d\d[a-z] \| .*", text, re.M)
                == summary + checks, f"{path} units")
    count = sum(len(conditions[k]) for k in units)
    require(f" は{count}件。" in text, f"{path} total")


def audit(root=ROOT, vault=None):
    docs = root / "docs"
    data = (docs / "measurements/stage-3f-v6.tsv").read_bytes()
    require(digest(data) == LOCK, "registry digest")
    units, conditions, tags = {}, {}, set()
    for line in data.decode().splitlines():
        kind, key, *fields = line.split("\t")
        if kind == "U":
            require(key not in units and len(fields) == 3, key)
            units[key] = fields
            conditions[key] = []
            current = key
        else:
            seq = len(conditions[current]) + 1
            require(kind == "C" and key == f"{current}-{seq:03}" and
                    len(fields) == 5 and all(s.strip() for s in fields), key)
            tags.update(fields[1].split("・"))
            conditions[current].append([key] + fields)
    require(len(units) == 42 and sum(map(len, conditions.values())) == 1363, "count")
    require(sum(len({r[1] for r in rows if r[1] != "6"})
                for rows in conditions.values()) == 393, "v5 coverage")
    master = (docs / "measurements/stage-3f-exit.md").read_text(encoding="utf-8")
    plan = (docs / "plans/stage-3f.md").read_text(encoding="utf-8")
    require(digest(master.encode()) == SUMMARY, "exit template or decision table")
    require("合格0/11。" in plan and "23単位。03d" in plan and
            "10b・09b・01c・05a → 10c" in plan, "plan status or dependencies")
    for text in [master, plan]:
        require("改訂第6版" in text and "2,726" in text, "summary")
    for prefix, n in [("V3", 14), ("R4", 16), ("V4", 11), ("R5", 12), ("V5", 8)]:
        ids = [f"{prefix}-{i:02}" for i in range(1, n + 1)]
        require(set(ids) <= tags, prefix + " coverage")
        require(re.findall(r"^\| (" + prefix + r"-\d+) \|", master, re.M) == ids, prefix)
    require({f"N{i}" for i in range(1, 10)} <= tags, "N coverage")
    routes = [
        "00b 00c 01a 01b 01c 03d 03e 05c 09c",
        "00b 00c 00e 02c 03c 03d 05c 06a 06b 09c",
        "00c 00e 05a 05b 05c 06b 09a 09b 09c",
        "04a 05a 05c 06b 07b 10a 10b 10c",
        "02b 03a 03b 04b 04c 04d 07c",
        "06c 07d 10a 10b 10c",
        " ".join(units),
        "00b 00c 02a 02d 05c 08a",
    ]
    for i, route in enumerate(routes, 1):
        tag = f"V5-{i:02}"
        found = {k for k, rows in conditions.items() if any(
            tag in row[2].split("・") for row in rows)}
        require(found == set(route.split()), tag + " units")
    for n in range(11):
        prefix = f"{n:02}"
        group = {k: v for k, v in units.items() if k[:2] == prefix}
        for folder in ["plans", "measurements"]:
            document(docs / folder / "stage-3f" / (prefix + ".md"), group,
                     conditions, folder == "measurements")
        require(master.count("| " + "・".join(group) + " | 未実施 | 未実施 | 保留 |") == 1,
                prefix + " exit")
    dag = {k: v[1].split() if v[1] != "B-0" else [] for k, v in units.items()}
    depth, ancestors = {}, {}
    for key in graphlib.TopologicalSorter(dag).static_order():
        require(key in dag, key)
        parents = dag[key]
        depth[key] = 1 + max((depth[p] for p in parents), default=0)
        ancestors[key] = set(parents).union(*(ancestors[p] for p in parents))
    require(max(depth.values()) == 22 and len(ancestors["08b"]) == 40
            and len(ancestors["08c"]) == 41, "DAG")
    require([sum(k in s for s in ancestors.values()) for k in
             ["00c", "00d", "00e", "10a"]] == [36, 23, 15, 10], "blocked")
    if vault:
        files = list(vault.glob("ShirokumaLH 10 *.md"))
        require(len(files) == 1, "Vault 10")
        note = files[0].read_text(encoding="utf-8")
        rows = re.findall(r"^> \| (\d\d[a-e]) \| (.*?) \| (.*?) \|$", note, re.M)
        require(len(rows) == len(units) and {k for k, _, _ in rows} == set(units), "Vault IDs")
        for k, title, prior in rows:
            require(title == units[k][0] and re.findall(r"\d\d[a-e]", prior) == dag[k],
                    f"Vault {k}")
    return conditions


def read_rows(data, header):
    lines = data.decode().splitlines()
    require(lines and lines[0].split("\t") == header, "TSV header")
    rows = {}
    for i, line in enumerate(lines[1:], 2):
        row = line.split("\t")
        key = tuple(row[1:4])
        require(len(row) == len(header) and all(x.strip() == x and x not in
                ("", "-", "未記入", "未確認", "未実施", "N/A") for x in row), f"row {i}")
        require(row[0] == LOCK and key not in rows and row[10] != row[11], f"invalid {key}")
        require(re.fullmatch("[0-9a-f]{40}", row[4]), f"candidate {key}")
        rows[key] = row
    return rows


def evidence(conditions, manifest, approved_hash, results=None, unit=None,
             capture=None, capture_hash=None):
    data = manifest.read_bytes()
    require(digest(data) == approved_hash, "manifest digest")
    targets = {(r[0], env) for k, rows in conditions.items() if unit is None or k == unit
               for r in rows for env in ENVS}
    expected = read_rows(data, EXPECTED)
    require(targets and targets == {k[:2] for k in expected}, "manifest coverage")
    if results is None:
        require(not capture and not capture_hash, "capture requires results")
        return len(expected)
    require(capture and capture_hash, "independent capture required")
    recorded = capture.read_bytes()
    require(digest(recorded) == capture_hash, "capture digest")
    actual = read_rows(recorded, CAPTURE)
    require(actual.keys() == expected.keys(), "capture coverage")
    observed = read_rows(results.read_bytes(), ACTUAL)
    require(observed.keys() == expected.keys(), "missing or extra results")
    hashes = set()
    for k, row in observed.items():
        require(row[:-3] == expected[k] and row[-3] == "PASS", f"result {k}")
        require(actual[k] == expected[k] + [row[-1]], f"capture mismatch {k}")
        file = Path(row[-2])
        path = (results.parent / file).resolve()
        require(not file.is_absolute() and results.parent.resolve() in path.parents
                and path.is_file(), f"path {k}")
        proof = path.read_bytes()
        header, _, body = proof.partition(b"\n")
        require(header == "\t".join(expected[k]).encode() and body.strip(), f"record {k}")
        require(digest(proof) == row[-1] and row[-1] not in hashes,
                f"proof {k}")
        hashes.add(row[-1])
    return len(observed)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--vault", type=Path)
    parser.add_argument("--manifest", type=Path)
    parser.add_argument("--approved-hash")
    parser.add_argument("--results", type=Path)
    parser.add_argument("--capture", type=Path)
    parser.add_argument("--capture-hash")
    parser.add_argument("--unit")
    args = parser.parse_args()
    conditions = audit(vault=args.vault)
    if args.manifest:
        count = evidence(conditions, args.manifest, args.approved_hash, args.results,
                         args.unit, args.capture, args.capture_hash)
        print("File correspondence only" if args.results else "Manifest coverage only", args.unit or "all", count)
    elif args.results or args.capture or args.capture_hash or args.approved_hash or args.unit:
        parser.error("--manifest and --approved-hash required")
    print("Plan v6 OK: 11 stages, 42 units, 1363 IDs, 2726 slots, depth 22. No sign-off.")


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError) as err:
        sys.exit(f"FAIL: {err}")
