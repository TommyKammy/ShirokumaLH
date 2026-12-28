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
LOCK = "ed385f35ec1f234021d085b7530fc7a571d2e320df5f58306aeabbcb32f053f3"
V7_CHECKER = "566dcbb248e5bfe465aadf06a6e9202e484ee5c70efe475cc91094420ee0ca7f"
V7_SOURCES = "e566426f509fffa9c91ba361667171a8b977634fc0508e8468dd34aeca839d7e"
V7 = "1cc1f030abdeb565127a092de50ed69a2c64bb65191b008a7eff953f3a619b25"
ENVS = ["Native", "Workersローカル"]
FIELDS = ["条件ID", "由来", "指摘", "入力・着眼点", "期待結果", "必須原票"]
EXPECTED = ["registry", "id", "environment", "case", "candidate", "baseline",
            "input", "oracle", "counterexample", "evidence", "owner", "reviewer"]
CAPTURE = EXPECTED + ["sha256"]
SUMMARY = "619acaaaea0a2f328f1f5371feaac067b929c5e11a79796f7abd6b1add13e884"
SOURCES = "2e0fe3fb4b9e1c2f4e7025f22ccb43002b249942ca46cdee8ac585de3543b776"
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
    require("第8版 ｜" in text, path)
    if ticket:
        require(text.splitlines()[2].startswith("第8版 ｜ **未実施・保留** ｜") and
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
    data = (docs / "measurements/stage-3f-v8.tsv").read_bytes()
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
    require(len(units) == 42 and sum(map(len, conditions.values())) == 2253, "count")
    require(sum(len({r[1] for r in rows if r[1].startswith("5.")})
                for rows in conditions.values()) == 393, "v5 coverage")
    master = (docs / "measurements/stage-3f-exit.md").read_text(encoding="utf-8")
    plan = (docs / "plans/stage-3f.md").read_text(encoding="utf-8")
    require(digest(master.encode()) == SUMMARY, "exit template or decision table")
    require("合格0/11。" in plan and "23単位。03d" in plan and
            "10b・09b・01c・05a → 10c" in plan, "plan status or dependencies")
    for text in [master, plan]:
        require("改訂第8版" in text and "4,506" in text, "summary")
    for prefix, n in [("V3", 14), ("R4", 16), ("V4", 11), ("R5", 12), ("V5", 8), ("R7", 6), ("R8", 7)]:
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
        require("第8版" in note and "4,506" in note and
                list(map(int, re.findall(r"\*\*条件(\d+)件\*\*", note))) ==
                [sum(len(rs) for k, rs in conditions.items() if k.startswith(f"{n:02}"))
                 for n in (0, 1, 2, 3, 4, 5, 9, 10, 6, 7, 8)], "Vault totals")
    index = (docs / "measurements/stage-3f-v8-sources.tsv").read_bytes()
    require(digest(index) == SOURCES, "sources digest")
    for line in index.decode().splitlines():
        name, value = line.split("\t")
        require(digest((root / name).read_bytes()) == value, name)
    legacy = previous(root)
    changes = migration(root)
    flat = {r[0]: r for rs in conditions.values() for r in rs}
    require(list(flat) == [row[1] for row in changes] and legacy.keys() <= flat.keys(),
            "migration coverage")
    for prior, current, action, reason in changes:
        require(prior == (current if current in legacy else "-") and reason and
                action in ("review", "retest") and
                (action == "retest" or (legacy.get(current) == flat[current]
                 and not integrated(current[:3]) and reason == "impact-required")),
                f"migration {current}")
    mandatory_rules = mandatory(root)
    mapping = retests(root)
    forced = {c for _, c, action, _ in changes if action == "retest"}
    require(set(mapping) == {i for i, row in flat.items() if row[3].startswith("最終再試験 ")}
            and set(mapping.values()) <= forced, "retest coverage")
    for target, src in mapping.items():
        require(target.startswith("06c-") and src[:3] in ("05c", "09c", "06b", "10c")
                and flat[target][3] == "最終再試験 " + src + " " + flat[src][3]
                and flat[target][4] == flat[src][4]
                and all(mandatory_rules[target].get(k) == v for k, v in
                        mandatory_rules.get(src, {}).items())
                and mandatory_rules[target]["guard_active"] == ["flag", "eq", 1], target)
    for n, route in enumerate([
        "00c 01b 03d 04c 04d 06b 09c",
        "00c 00e 05c 06b 09a 09b 09c",
        "00b 00c 05c 06b 09c 10a 10b 10c",
        " ".join(units),
        "00b 00c 02a 05c 06b 07c 09c",
        "00c 04c 04d 06b 09c 10a",
        "02a 06b",
    ], 1):
        tag = f"R8-{n:02}"
        require({code[:3] for _, code, _, reason in changes if reason == tag}
                == set(route.split()), tag + " units")
    require(mandatory(root).keys() <= flat.keys(), "metric IDs")
    return conditions


def previous(root=ROOT):
    data = (root / "docs/measurements/stage-3f-v7.tsv").read_bytes()
    require(digest(data) == V7, "prior registry")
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


def mandatory(root=ROOT, version="v8"):
    table = root / f"docs/measurements/stage-3f-{version}-metrics.tsv"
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


def retests(root=ROOT):
    path = root / "docs/measurements/stage-3f-v8-retests.tsv"
    lines = path.read_text(encoding="utf-8").splitlines()
    mapping = dict(line.split("\t") for line in lines[1:])
    require(len(mapping) == len(lines) - 1 == len(set(mapping.values())) == 156,
            "retest mapping")
    return mapping


def migration(root=ROOT):
    path = root / "docs/measurements/stage-3f-v8-changes.tsv"
    return [line.split("\t") for line in path.read_text(encoding="utf-8").splitlines()[1:]]


def integrated(unit):
    return unit == "06c" or unit[:2] in ("07", "08")


def artifacts(release, env, trial):
    profile, _, sample = trial.partition(":")
    spec = release["environments"][env]
    require(profile in spec["configs"] and valid(sample), "trial profile")
    return {"package": spec["package"], "guard": spec["guard"],
            "profile": profile, "config": spec["configs"][profile]}


def impact_ids(impact, conditions, mandatory_ids):
    units = impact.get("units", {})
    require(set(units) == set(conditions), "impact report")
    extra = set()
    for unit, item in units.items():
        ids = item["ids"]
        require(set(item) == {"reason", "ids", "mode"} and valid(item["reason"])
                and isinstance(ids, list) and all(map(valid, ids))
                and len(ids) == len(set(ids)), "impact decision")
        available = {r[0] for r in conditions[unit]} - mandatory_ids
        if integrated(unit):
            require(item["mode"] == "integrated" and not ids, "integrated decision")
        elif item["mode"] == "all":
            require(set(ids) == available, "impact all")
        elif item["mode"] == "selected":
            require(ids and set(ids) <= available, "impact selection")
        else:
            require(item["mode"] == "none" and not ids, "impact exclusion")
        extra.update(ids)
    return extra


def release_checks(folder, expected, meta, conditions):
    finals = [k for k in meta if integrated(k)]
    if not finals:
        return
    release_id = meta[finals[0]]["release"]
    release = parse(hashed(folder / "release.json", release_id))
    ready = approval(release, "approved_by")
    require(set(release["environments"]) == set(ENVS), "release environments")
    for env, spec in release["environments"].items():
        require(set(spec) == {"package", "guard", "configs"} and
                isinstance(spec["configs"], dict) and spec["configs"] and
                all(valid(k) and ":" not in k for k in spec["configs"]) and
                all(re.fullmatch("[0-9a-f]{64}", s) for s in
                    (spec["package"], spec["guard"], *spec["configs"].values())), env)
    impact = parse(hashed(folder / "impact.json", release["impact"]))
    mapping = retests()
    sources = set(mapping.values())
    extra = impact_ids(impact, conditions, sources)
    assessed = approval(impact, "approved_by")
    require(assessed <= ready, "impact order")
    sources.update(extra)
    ledgers = release["ledgers"]
    require(set(ledgers) == set(ENVS) and
            all(set(v) == {"observation", "local"} and all(map(valid, v.values()))
                for v in ledgers.values()) and
            len({i for v in ledgers.values() for i in v.values()}) == 2*len(ENVS),
            "ledger separation")
    for unit in finals:
        doc = meta[unit]
        require(doc["release"] == release_id and release["candidate"] == doc["candidate"]
                and ready <= approval(doc, "approved_by"), "release binding")
    covered = set()
    # For multiple profiles, require full evidence for every contributing unit.
    expanded = any(len(spec["configs"]) > 1 for spec in release["environments"].values())
    # A newly assessed unit needs qualified, fresh records even with one profile.
    original_units = {code[:3] for code in (sources if expanded else extra)}
    for k, row in expected.items():
        require(row[10] != impact["approved_by"], "impact owner")
        if integrated(k[0][:3]) or k[0][:3] in original_units:
            spec = artifacts(release, k[1], k[2])
            covered.add((k[0], k[1], spec["profile"]))
            if integrated(k[0][:3]):
                require(row[10] != release["approved_by"], "release owner")
    for unit in set(meta) & (original_units | {"06c", "07a", "07b", "07c"}):
        for row in conditions[unit]:
            for env in ENVS:
                require(all((row[0], env, profile) in covered
                            for profile in release["environments"][env]["configs"]),
                        f"profile coverage {row[0]} {env}")
    for unit in finals:
        meta[unit]["_verified_release"] = release
        meta[unit]["_fresh_units"] = original_units
    origins = read_rows(hashed(folder / "origins.tsv", release["origins"]), EXPECTED)
    require({(s, env, artifacts(release, env, trial)["profile"])
             for s, env, trial in origins} ==
            {(s, env, profile) for s in sources for env in ENVS
             for profile in release["environments"][env]["configs"]}, "origin coverage")
    if len(meta) > 1:
        require(origins == {k: row for k, row in expected.items() if k[0] in sources},
                "origin version")
    inverse = {s: t for t, s in mapping.items()}
    required = {(inverse[s], env, trial) for s, env, trial in origins if s in inverse}
    additional = {}
    if not extra:
        additional = {("06c-257", env, profile + ":none"): None for env in ENVS
                      for profile in release["environments"][env]["configs"]}
    for code, env, trial in origins:
        if code in extra:
            profile, sample = trial.split(":", 1)
            key = ("06c-257", env, f"{profile}:{code}:{sample}")
            additional[key] = (code, env, trial)
    if "06c" in meta:
        require({k for k in expected if k[0] in mapping} == required, "retest cases")
        require({k for k in expected if k[0] == "06c-257"} == set(additional),
                "impact cases")
        meta["06c"]["_additional"] = {}
    # Check original approvals and threshold sets even during standalone 06c.
    prior = {}
    fixed = mandatory()
    for (code, env, trial), row in origins.items():
        unit = code[:3]
        if unit not in prior:
            before = parse(hashed(folder / "baselines" / (unit + ".json"), row[5]))
            require(before["unit"] == unit and before["registry"] == LOCK and
                    before["sources"] == SOURCES and approval(before, "approved_by") <= assessed,
                    "origin approval")
            context(before["context"])
            require(isinstance(before["rules"], dict) and
                    set(before["rules"]) == {r[0] for r in conditions[unit]}, "origin rules")
            for original, rules in before["rules"].items():
                validate_rules(original, rules, fixed)
            prior[unit] = (row[4:6], before)
        pair, before = prior[unit]
        require(row[4:6] == pair and row[4] == before["candidate"] and
                row[10] not in (before["approved_by"], impact["approved_by"]), "origin identity")
        if "06c" not in meta or code in extra:
            continue
        target = inverse[code]
        again = expected[(target, env, trial)]
        require(again[6:9] == row[6:9], "retest input/oracle")
        rules = before["rules"][code]
        for name, spec in rules.items():
            require(meta["06c"]["rules"][target].get(name) == spec, "retest thresholds")

    if "06c" in meta and extra:
        for key, source in additional.items():
            require(expected[key][6:9] == origins[source][6:9], "impact input/oracle")
            code = source[0]
            rules = prior[code[:3]][1]["rules"][code]
            meta["06c"]["_additional"][key] = (source, rules)


def check_execution(key, data, doc, mapping):
    code, env, trial = key
    actual = data["execution"]
    budget = "observation" if code.startswith("06c-") else "local"
    require(actual["budget"] == budget and
            actual["ledger"] == doc["_verified_release"]["ledgers"][env][budget],
            f"execution ledger {key}")
    require(actual["candidate"] == doc["candidate"] and actual["environment"] == env
            and actual["artifacts"] == artifacts(doc["_verified_release"], env, trial)
            and actual["key"] == [code, env, trial] and actual["guard_active"] is True,
            f"execution {key}")
    if code == "06c-257" and key in doc["_additional"]:
        source, rules = doc["_additional"][key]
        require(actual["source"] == list(source), "impact source")
        measurements(data["replay"], rules)
    if code in mapping:
        require(actual["source"] == [mapping[code], env, trial], f"retest source {key}")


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
            if integrated(unit):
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
    mapping = retests()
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
            doc = meta[k[0][:3]]
            record = parse(body)
            measurements(record, doc["rules"][k[0]])
            if integrated(k[0][:3]):
                check_execution(k, record, doc, mapping)
        bodies[k] = body
    return bodies


def inherited(path, value, expected, meta, conditions, hashes, scope_hash):
    if path is None:
        require(value is None, "missing inheritance")
        return {}
    mapping = parse(hashed(path, value))
    require(mapping["scope"] == scope_hash and mapping["units"], "inheritance scope")
    old = previous()
    old_fixed = mandatory(version="v7")
    eligible = {i for _, i, action, _ in migration() if action == "review"}
    used = {}
    fixed = mandatory()
    for unit, item in mapping["units"].items():
        require(unit in meta and item["decision"] == "unchanged" and valid(item["reason"]),
                "impact")
        approved = approval(item, "reviewer")
        directory = path.parent / "v7" / unit
        before = read_rows(hashed(directory / "scope.tsv", item["scope"]), EXPECTED, V7)
        require({(i, env) for i in old if i.startswith(unit) for env in ENVS} ==
                {k[:2] for k in before}, "legacy coverage")
        report = hashed(directory / "verification.txt", item["verification"]).decode()
        require(report.splitlines() == [
            f"Evidence checks OK {unit} {len(before)}",
            "Plan v7 OK: 11 stages, 42 units, 1806 IDs, 3612 slots, depth 22. No sign-off."],
            "v7 verification")
        hashed(directory / "results.tsv", item["results"])
        bodies = records(before, hashed(directory / "capture.tsv", item["capture"]),
                         directory / "results.tsv", hashes, V7)
        current = {r[0]: r for r in conditions[unit]}
        ids = item["ids"]
        require(isinstance(ids, list) and ids and len(set(ids)) == len(ids) and
                all(i in eligible and current.get(i) == old[i] for i in ids), "retest required")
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
        prior = parse(hashed(directory / "baselines" / (unit + ".json"), item["baseline"]))
        require(approval(prior, "approved_by") <= approved and
                approval(meta[unit], "approved_by") <= approved, "inheritance order")
        require(prior["unit"] == unit and prior["registry"] == V7 and prior["sources"] == V7_SOURCES and
                prior["candidate"] == meta[unit]["candidate"] and
                all(row[4:6] == [prior["candidate"], item["baseline"]]
                    for row in before.values()), "prior baseline")
        context(prior["context"])
        require(prior["context"] == meta[unit]["context"], "legacy context")
        require(set(prior["rules"]) == {k[0] for k in before}, "legacy rules")
        for key, body in bodies.items():
            require(prior["approved_by"] != before[key][10], "legacy approver")
            rule = prior["rules"][key[0]]
            validate_rules(key[0], rule, old_fixed)
            measurements(parse(body), rule)
        prior_review = parse(hashed(directory / "review.json", item["review"]))
        require(prior_review["inherit"] is None and
                all(prior_review[n] == item[n] for n in ("scope", "capture", "results")),
                "legacy review binding")
        reviewed = check_decisions(prior_review, before, {unit: prior}, {})
        for k in keys:
            a, b = before[k], expected[k]
            require(a[1:5] == b[1:5] and a[6:] == b[6:] and a[5] == item["baseline"]
                    and item["reviewer"] == b[11] and prior["approved_by"] != a[10],
                    f"legacy metadata {k}")
            rule = meta[unit]["rules"][k[0]]
            validate_rules(k[0], prior["rules"][k[0]], fixed)
            require(prior["rules"][k[0]] == rule, "legacy threshold")
        receipt = parse(hashed(directory / "receipt.json", item["receipt"]))
        require(reviewed <= approval(receipt, "reviewer") <= approved
                and receipt["reviewer"] not in {r[10] for r in before.values()}
                and receipt["checker"] == V7_CHECKER and receipt["unit"] == unit
                and receipt["registry"] == V7 and receipt["status"] == "verified"
                and all(receipt[k] == item[k] for k in
                        ("scope", "capture", "results", "verification", "baseline", "review")),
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
    release_checks(manifest.parent, expected, meta, conditions)
    hashes = set()
    carried = inherited(inherit, inherit_hash, expected, meta, conditions, hashes, approved_hash)
    if "06c" in meta:
        require(not any(k[0][:3] in meta["06c"]["_fresh_units"] for k in carried),
                "source units require fresh records")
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
    check_decisions(review, expected, meta, carried)
    return len(expected)


def check_decisions(review, expected, meta, carried):
    latest = None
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
        latest = max(latest, reviewed) if latest else reviewed
    return latest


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
    print("Plan v8 OK: 11 stages, 42 units, 2253 IDs, 4506 slots, depth 22. No sign-off.")


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, KeyError, TypeError, AttributeError) as err:
        sys.exit(f"FAIL: {err}")
