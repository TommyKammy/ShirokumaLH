"""Offline stage 3F plan checks. No generated baseline or automatic sign-off."""
import argparse
from datetime import datetime
import json
import graphlib
import hashlib
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parents[1]
LOCK = "1cc1f030abdeb565127a092de50ed69a2c64bb65191b008a7eff953f3a619b25"
V6_CHECKER = "0077dcba998aea2d47a7dc4558bff94738790aa8f30764ac8feec16555fcf043"
V6 = "e977c8c8ec499c1256880ac74a4d07ab0b4879099a4517f3e7750f6f0753f06d"
ENVS = ["Native", "Workersローカル"]
FIELDS = ["条件ID", "由来", "指摘", "入力・着眼点", "期待結果", "必須原票"]
EXPECTED = ["registry", "id", "environment", "case", "candidate", "baseline",
            "input", "oracle", "counterexample", "evidence", "owner", "reviewer"]
CAPTURE = EXPECTED + ["sha256"]
SUMMARY = "67fba8f74bce22ba874f42f713a82da2441c8efe481a21005303166e5af912b2"
SOURCES = "e566426f509fffa9c91ba361667171a8b977634fc0508e8468dd34aeca839d7e"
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
    require("第7版 ｜" in text, path)
    if ticket:
        require(text.splitlines()[2].startswith("第7版 ｜ **未実施・保留** ｜") and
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
    data = (docs / "measurements/stage-3f-v7.tsv").read_bytes()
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
    require(len(units) == 42 and sum(map(len, conditions.values())) == 1806, "count")
    require(sum(len({r[1] for r in rows if r[1].startswith("5.")})
                for rows in conditions.values()) == 393, "v5 coverage")
    master = (docs / "measurements/stage-3f-exit.md").read_text(encoding="utf-8")
    plan = (docs / "plans/stage-3f.md").read_text(encoding="utf-8")
    require(digest(master.encode()) == SUMMARY, "exit template or decision table")
    require("合格0/11。" in plan and "23単位。03d" in plan and
            "10b・09b・01c・05a → 10c" in plan, "plan status or dependencies")
    for text in [master, plan]:
        require("改訂第7版" in text and "3,612" in text, "summary")
    for prefix, n in [("V3", 14), ("R4", 16), ("V4", 11), ("R5", 12), ("V5", 8), ("R7", 6)]:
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
    for i, route in enumerate([
        "00b 00c 00e 01a 01b 03d 05c 06b 07b 07c 09c",
        "00c 04c 04d 05a 05b 05c 06b 07c 09a 09c",
        "00b 00c 02a 02c 04d 05c 09c",
        " ".join(units),
        "00c 00e 05c 06b 09a 09b 09c",
        "05c 06c 07d 09c 10a 10b 10c",
    ], 1):
        tag = f"R7-{i:02}"
        require({k for k, rows in conditions.items() if any(
            r[2] == tag for r in rows)} == set(route.split()), tag + " units")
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
        require("第7版" in note and "3,612" in note and
                list(map(int, re.findall(r"\*\*条件(\d+)件\*\*", note))) ==
                [sum(len(rs) for k, rs in conditions.items() if k.startswith(f"{n:02}"))
                 for n in (0, 1, 2, 3, 4, 5, 9, 10, 6, 7, 8)], "Vault totals")
    index = (docs / "measurements/stage-3f-v7-sources.tsv").read_bytes()
    require(digest(index) == SOURCES, "sources digest")
    for line in index.decode().splitlines():
        name, value = line.split("\t")
        require(digest((root / name).read_bytes()) == value, name)
    legacy = previous(root)
    delta = (docs / "measurements/stage-3f-v7-changes.tsv").read_text(encoding="utf-8")
    changes = [line.split("\t") for line in delta.splitlines()[1:]]
    flat = {r[0]: r for rs in conditions.values() for r in rs}
    require(list(flat) == [row[1] for row in changes] and legacy.keys() <= flat.keys(),
            "migration coverage")
    for prior, current, action, reason in changes:
        require(prior == (current if current in legacy else "-") and reason and
                action == ("review" if legacy.get(current) == flat[current] else "retest"),
                f"migration {current}")
    require(mandatory(root).keys() <= flat.keys(), "metric IDs")
    return conditions


def previous(root=ROOT):
    data = (root / "docs/measurements/stage-3f-v6.tsv").read_bytes()
    require(digest(data) == V6, "prior registry")
    return {r[1]: r[1:] for r in (line.split("\t") for line in data.decode().splitlines())
            if r[0] == "C"}


def read_rows(data, header, lock=LOCK):
    lines = data.decode().splitlines()
    require(lines and lines[0].split("\t") == header, "TSV header")
    rows = {}
    for i, line in enumerate(lines[1:], 2):
        row = line.split("\t")
        key = tuple(row[1:4])
        require(len(row) == len(header) and all(x.strip() == x and x not in
                ("", "-", "未記入", "未確認", "未実施", "N/A") for x in row), f"row {i}")
        require(row[0] == lock and key not in rows and row[10] != row[11], f"invalid {key}")
        require(re.fullmatch("[0-9a-f]{40}", row[4]), f"candidate {key}")
        rows[key] = row
    return rows


def hashed(path, value):
    data = path.read_bytes()
    require(digest(data) == value, f"digest {path.name}")
    return data


def unique(pairs):
    obj = dict(pairs)
    require(len(obj) == len(pairs), "duplicate JSON key")
    return obj


def valid(value):
    return isinstance(value, str) and value.strip() == value and value not in (
        "", "-", "未記入", "未確認", "未実施", "N/A")


def approval(obj, who):
    when = datetime.fromisoformat(obj["approved_at"])
    require(valid(obj[who]) and when.tzinfo, "approval")
    return when


def parse(data):
    obj = json.loads(data, object_pairs_hook=unique)
    require(isinstance(obj, dict), "JSON object")
    return obj


def context(meta):
    names = ["requirements", "dependencies", "inputs", "config", "toolchain", "sampling"]
    require(set(meta) == set(names) and all(re.fullmatch("[0-9a-f]{64}", meta[k])
            for k in names), "context")


def mandatory(root=ROOT):
    table = root / "docs/measurements/stage-3f-v7-metrics.tsv"
    fixed = {}
    for line in table.read_text(encoding="utf-8").splitlines()[1:]:
        code, name, unit, op, value = line.split("\t")
        rules = fixed.setdefault(code, {})
        require(name not in rules, "duplicate metric")
        rules[name] = [unit, op, int(value)]
    return fixed


def validate_rules(code, rules, fixed):
    require(isinstance(rules, dict), "metric rules")
    for name, spec in rules.items():
        require(valid(name) and isinstance(spec, list) and len(spec) == 3 and valid(spec[0])
                and spec[1] in ("le", "ge", "eq") and type(spec[2]) is int
                and (spec[2] >= 0 or spec[0].startswith("signed:")), "metric")
    for name, spec in fixed.get(code, {}).items():
        require(rules.get(name) == spec, f"required metric {code} {name}")


def baselines(expected, folder):
    fixed = mandatory()
    units, final = {}, set()
    for key, row in expected.items():
        unit = key[0][:3]
        if unit not in units:
            meta = parse(hashed(folder / "baselines" / (unit + ".json"), row[5]))
            require(meta["unit"] == unit and meta["registry"] == LOCK and
                    meta["sources"] == SOURCES and meta["candidate"] == row[4],
                    f"baseline {unit}")
            approval(meta, "approved_by")
            context(meta["context"])
            require(isinstance(meta["rules"], dict) and set(meta["rules"]) ==
                    {k[0] for k in expected if k[0].startswith(unit)}, f"rules {unit}")
            units[unit] = (row[4:6], meta)
            if unit == "06c" or unit[:2] in ("07", "08"):
                final.add(row[4])
        pair, meta = units[unit]
        require(row[4:6] == pair and meta["approved_by"] != row[10], f"version {key}")
        validate_rules(key[0], meta["rules"][key[0]], fixed)
    require(len(final) <= 1, "integrated candidate")
    return {k: v[1] for k, v in units.items()}


def measurements(record, rules):
    require(valid(record["observation"]) and isinstance(record["metrics"], dict)
            and record["metrics"].keys() == rules.keys(), "observation")
    for name, (unit, op, limit) in rules.items():
        pair = record["metrics"][name]
        require(isinstance(pair, list) and len(pair) == 2, "metric pair")
        actual_unit, number = pair
        require(actual_unit == unit and type(number) is int and
                (unit.startswith("signed:") or number >= 0) and
                {"le": number <= limit, "ge": number >= limit, "eq": number == limit}[op],
                f"threshold {name}")


def records(expected, recorded, results, hashes, version, meta=None):
    actual = read_rows(recorded, CAPTURE, version)
    require(actual.keys() == expected.keys(), "capture coverage")
    observed = read_rows(results.read_bytes(), ACTUAL, version)
    require(observed.keys() == expected.keys(), "missing or extra results")
    bodies = {}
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
        require(digest(proof) == row[-1] and row[-1] not in hashes, f"proof {k}")
        hashes.add(row[-1])
        if version == LOCK:
            measurements(parse(body), meta[k[0][:3]]["rules"][k[0]])
        bodies[k] = body
    return bodies


def inherited(path, value, expected, meta, conditions, hashes, scope_hash):
    if path is None:
        require(value is None, "missing inheritance")
        return {}
    mapping = parse(hashed(path, value))
    require(mapping["scope"] == scope_hash and mapping["units"], "inheritance scope")
    old = previous()
    used = {}
    fixed = mandatory()
    for unit, item in mapping["units"].items():
        require(unit in meta and item["decision"] == "unchanged" and valid(item["reason"]),
                "impact")
        approved = approval(item, "reviewer")
        directory = path.parent / "v6" / unit
        before = read_rows(hashed(directory / "scope.tsv", item["scope"]), EXPECTED, V6)
        require({(i, env) for i in old if i.startswith(unit) for env in ENVS} ==
                {k[:2] for k in before}, "legacy coverage")
        report = hashed(directory / "verification.txt", item["verification"]).decode()
        require(report.splitlines() == [
            f"File correspondence only {unit} {len(before)}",
            "Plan v6 OK: 11 stages, 42 units, 1363 IDs, 2726 slots, depth 22. No sign-off."],
            "v6 verification")
        hashed(directory / "results.tsv", item["results"])
        bodies = records(before, hashed(directory / "capture.tsv", item["capture"]),
                         directory / "results.tsv", hashes, V6)
        current = {r[0]: r for r in conditions[unit]}
        ids = item["ids"]
        require(isinstance(ids, list) and ids and len(set(ids)) == len(ids) and
                all(i in old and current.get(i) == old[i] for i in ids), "retest required")
        keys = {k for k in expected if k[0] in ids}
        if "cases" in item:
            selection = item["cases"]
            require(isinstance(selection, dict) and set(selection) == set(ids),
                    "legacy selection")
            for trials in selection.values():
                require(isinstance(trials, list) and trials and all(map(valid, trials))
                        and len(set(trials)) == len(trials), "legacy trials")
            keys = {(i, env, trial) for i, trials in selection.items()
                    for trial in trials for env in ENVS}
            require(keys <= before.keys() and keys <= expected.keys(), "legacy cases")
        else:
            require(keys == {k for k in before if k[0] in ids}, "legacy cases")
        prior = parse(hashed(directory / "baseline.json", item["baseline"]))
        require(approval(prior, "approved_by") <= approved and
                approval(meta[unit], "approved_by") <= approved, "inheritance order")
        require(prior["unit"] == unit and prior["registry"] == V6 and
                prior["candidate"] == meta[unit]["candidate"] and
                all(row[4:6] == [prior["candidate"], prior["version"]]
                    for row in before.values()), "prior baseline")
        context(prior["context"])
        require(prior["context"] == meta[unit]["context"], "legacy context")
        for k in keys:
            a, b = before[k], expected[k]
            require(a[1:5] == b[1:5] and a[6:] == b[6:] and a[5] == prior["version"]
                    and item["reviewer"] == b[11] and prior["approved_by"] != a[10],
                    f"legacy metadata {k}")
            rule = meta[unit]["rules"][k[0]]
            validate_rules(k[0], prior["rules"][k[0]], fixed)
            require(prior["rules"][k[0]] == rule, "legacy threshold")
            if rule:
                measurements(parse(bodies[k]), rule)
        receipt = parse(hashed(directory / "receipt.json", item["receipt"]))
        require(approval(prior, "approved_by") <= approval(receipt, "reviewer") <= approved
                and receipt["reviewer"] not in {r[10] for r in before.values()}
                and receipt["checker"] == V6_CHECKER and receipt["unit"] == unit
                and receipt["registry"] == V6 and receipt["status"] == "verified"
                and all(receipt[k] == item[k] for k in
                        ("scope", "capture", "results", "verification", "baseline")),
                "legacy receipt")
        used.update(dict.fromkeys(keys, approved))
    return used


def evidence(conditions, manifest, approved_hash, results=None, unit=None,
             capture=None, capture_hash=None, inherit=None, inherit_hash=None, review_hash=None):
    data = manifest.read_bytes()
    require(digest(data) == approved_hash, "manifest digest")
    targets = {(r[0], env) for k, rows in conditions.items() if unit is None or k == unit
               for r in rows for env in ENVS}
    expected = read_rows(data, EXPECTED)
    require(targets and targets == {k[:2] for k in expected}, "manifest coverage")
    meta = baselines(expected, manifest.parent)
    hashes = set()
    carried = inherited(inherit, inherit_hash, expected, meta, conditions, hashes, approved_hash)
    if results is None:
        require(not capture and not capture_hash and not review_hash, "capture requires results")
        return len(expected)
    require(capture and capture_hash, "independent capture required")
    recorded = capture.read_bytes()
    require(digest(recorded) == capture_hash, "capture digest")
    fresh = {k: row for k, row in expected.items() if k not in carried}
    records(fresh, recorded, results, hashes, LOCK, meta)
    review = parse(hashed(results.parent / "review.json", review_hash))
    require(review["scope"] == approved_hash and review["capture"] == capture_hash and
            review["inherit"] == inherit_hash and review["results"] == digest(results.read_bytes()),
            "review version")
    require(len(review["decisions"]) == len(expected), "review count")
    seen = set()
    for item in review["decisions"]:
        require(isinstance(item["key"], list) and len(item["key"]) == 3
                and all(map(valid, item["key"])), "review key")
        key = tuple(item["key"])
        reviewed = approval(item, "reviewer")
        require(key in expected and key not in seen and item["reviewer"] == expected[key][11]
                and item["decision"] == "PASS" and valid(item["reason"]), "independent review")
        require(reviewed >= carried.get(key, approval(meta[key[0][:3]], "approved_by")),
                "review order")
        seen.add(key)
    return len(expected)



def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--vault", type=Path)
    parser.add_argument("--manifest", type=Path)
    parser.add_argument("--approved-hash")
    parser.add_argument("--results", type=Path)
    parser.add_argument("--capture", type=Path)
    parser.add_argument("--capture-hash")
    parser.add_argument("--review-hash")
    parser.add_argument("--inherit", type=Path)
    parser.add_argument("--inherit-hash")
    parser.add_argument("--unit")
    args = parser.parse_args()
    conditions = audit(vault=args.vault)
    if args.manifest:
        count = evidence(conditions, args.manifest, args.approved_hash, args.results,
                         args.unit, args.capture, args.capture_hash,
                         args.inherit, args.inherit_hash, args.review_hash)
        print("Evidence checks OK" if args.results else "Manifest coverage only", args.unit or "all", count)
    elif any(v for k, v in vars(args).items() if k != "vault"):
        parser.error("--manifest and --approved-hash required")
    print("Plan v7 OK: 11 stages, 42 units, 1806 IDs, 3612 slots, depth 22. No sign-off.")


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, KeyError, TypeError, AttributeError) as err:
        sys.exit(f"FAIL: {err}")
