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
LOCK = "14eec48f78c10f35d59f31e23db2b32c7b1faf73e561605e415dcc13cbfa86cd"
V7_CHECKER = "566dcbb248e5bfe465aadf06a6e9202e484ee5c70efe475cc91094420ee0ca7f"
V7_SOURCES = "e566426f509fffa9c91ba361667171a8b977634fc0508e8468dd34aeca839d7e"
V7 = "1cc1f030abdeb565127a092de50ed69a2c64bb65191b008a7eff953f3a619b25"
ENVS = ["Native", "Workersローカル"]
FIELDS = ["条件ID", "由来", "指摘", "入力・着眼点", "期待結果", "必須原票"]
EXPECTED = ["registry", "id", "environment", "case", "candidate", "baseline",
            "input", "oracle", "counterexample", "evidence", "owner", "reviewer"]
CAPTURE = EXPECTED + ["sha256"]
SUMMARY = "f7a2a87ccb0a00d6aca9224cd00455f363bce737cda3863a1cb404233c05be8b"
SOURCES = "ad0e8d294c1347321fbbb43bd5e6b7a44361e62197180f6e5585aba163721f88"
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
    require("第8.2版 ｜" in text, path)
    if ticket:
        require(text.splitlines()[2].startswith("第8.2版 ｜ **未実施・保留** ｜") and
                "**結論**　両環境の全行合格と独立確認まで保留。" in text, f"{path} status")
    headings = re.findall(r"^### (.+)$", text, re.M)
    require(headings == [k + "　" + units[k][0] for k in units], f"{path} titles")
    expected_rows = []
    summary = []
    checks = []
    for key, section in zip(units, text.split("\n### ")[1:]):
        title, deps, proof = units[key]
        require(section.count(f"**{key} 個人開発**") == 1 and "G82-01〜08" in section and
                ("本人受入未取得" if ticket else "本人開始承認") in section, f"{key} governance")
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
    data = (docs / "measurements/stage-3f-v81.tsv").read_bytes()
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
    require(len(units) == 42 and sum(map(len, conditions.values())) == 2260, "count")
    require(sum(len({r[1] for r in rows if r[1].startswith("5.")})
                for rows in conditions.values()) == 393, "v5 coverage")
    master = (docs / "measurements/stage-3f-exit.md").read_text(encoding="utf-8")
    plan = (docs / "plans/stage-3f.md").read_text(encoding="utf-8")
    require(digest(master.encode()) == SUMMARY, "exit template or decision table")
    require("合格0/11。" in plan and "23単位。03d" in plan and
            "10b・09b・01c・05a → 10c" in plan, "plan status or dependencies")
    for text in [master, plan]:
        require("改訂第8.2版" in text and "4,520" in text, "summary")
    for prefix, n in [("V3", 14), ("R4", 16), ("V4", 11), ("R5", 12), ("V5", 8), ("R7", 6), ("R8", 7), ("R81", 7)]:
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
        require("第8.2版" in note and "4,520" in note and
                list(map(int, re.findall(r"\*\*条件(\d+)件\*\*", note))) ==
                [sum(len(rs) for k, rs in conditions.items() if k.startswith(f"{n:02}"))
                 for n in (0, 1, 2, 3, 4, 5, 9, 10, 6, 7, 8)], "Vault totals")
    index = (docs / "measurements/stage-3f-v82-sources.tsv").read_bytes()
    require(digest(index) == SOURCES, "sources digest")
    for line in index.decode().splitlines():
        name, value = line.split("\t")
        require(digest((root / name).read_bytes()) == value, name)
    gates = (docs / "measurements/stage-3f-v82.tsv").read_text().splitlines()
    require(gates == ["unit\tdependencies\tcontrols\tstatus"] + [
        "\t".join((u, fields[1], " ".join(GATES), "hold")) for u, fields in units.items()],
        "governance mapping")
    require([r for r in re.findall(r"^\| (G82-\d+) \|", master, re.M)] == GATES, "governance IDs")
    legacy = previous(root)
    changes = migration(root)
    flat = {r[0]: r for rs in conditions.values() for r in rs}
    v8 = (docs / "measurements/stage-3f-v8.tsv").read_text().splitlines()
    prior_rows = {r[1]: r[1:] for r in (l.split("\t") for l in v8) if r[0] == "C"}
    delta = (docs / "measurements/stage-3f-v81-changes.tsv").read_text().splitlines()[1:]
    require([l.split("\t")[1] for l in delta] == list(flat) and
            all(flat[k] == v for k, v in prior_rows.items()) and
            set(flat) - set(prior_rows) == {f"00a-{i:03}" for i in range(27, 34)}, "8.1 migration")
    require(set(policy_table("adr", root)) == set(units) and
            all(k in flat and k.startswith(u) for k, u in policy_table("resource", root).items()) and
            set(policy_table("limits", root)) <= flat.keys(), "8.1 tables")
    require({r[1] for r in (line.split("\t") for line in delta) if r[2] == "retest"} ==
            {k for k in flat if k not in prior_rows or integrated(k[:3])} |
            set(policy_table("resource", root)), "8.1 retest")
    decisions = policy_table("adr", root)
    for unit, parents in dag.items():
        refs = set(decisions[unit].split()) - {"-"}
        require(all(set(decisions[k].split()) - {"-"} <= refs for k in parents),
                f"ADR dependency {unit}")
    require({k for k in units if "10a" in ancestors[k]} ==
            {k for k in units if k in ("10b", "10c") or integrated(k)}, "route dependency")
    require(list(prior_rows) == [row[1] for row in changes] and legacy.keys() <= flat.keys(),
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


def fingerprint(obj):
    return digest(json.dumps(obj, sort_keys=True, ensure_ascii=False,
                             separators=(",", ":"), allow_nan=False).encode())


def dependencies():
    table = ROOT / "docs/measurements/stage-3f-v81.tsv"
    return {r[1]: ([] if r[3] == "B-0" else r[3].split())
            for r in (line.split("\t") for line in table.read_text().splitlines())
            if r[0] == "U"}


def ancestors(unit):
    dag = dependencies()
    result, pending = set(), list(dag[unit])
    while pending:
        node = pending.pop()
        if node not in result:
            result.add(node)
            pending.extend(dag[node])
    return result


def policy_table(name, root=ROOT):
    path = root / f"docs/measurements/stage-3f-v81-{name}.tsv"
    rows = path.read_text(encoding="utf-8").splitlines()[1:]
    table = dict(row.split("\t") for row in rows)
    require(len(table) == len(rows), name)
    return table


def check_decision_docs(folder, expected, meta):
    policy = policy_table("adr")
    adrs = {p.name[:4]: digest(p.read_bytes()) for p in (ROOT / "docs/adr").glob("000[4-8]-*")}
    versions = {}
    owners = {r[10] for r in expected.values()}
    for doc in meta.values():
        if "_verified_release" in doc:
            owners.update(doc["_verified_release"]["owners"])
    for unit, doc in meta.items():
        refs = doc.get("decisions", {})
        required = set(policy[unit].split()) - {"-"}
        require(isinstance(refs, dict) and set(refs) == required, f"ADR scope {unit}")
        for key, stamp in refs.items():
            require(re.fullmatch("[0-9a-f]{64}", stamp) and
                    versions.setdefault(key, stamp) == stamp, "ADR version")
            item = parse(hashed(folder / "decisions" / (stamp + ".json"), stamp))
            require(item["adr"] == key and item["source"] == adrs[key] and
                    item["status"] == "adopted" and valid(item["choice"]) and
                    valid(item["reason"]) and valid(item["revision"]) and
                    isinstance(item["units"], list) and len(set(item["units"])) == len(item["units"]) and
                    set(item["units"]) == {k for k, v in policy.items() if key in v.split()} and
                    item["approved_by"] not in owners and
                    approval(item, "approved_by") <= approval(doc, "approved_by"), "ADR approval")

    # ADR-0008 is a common contract. Only descendants of 10a need a selected route.
    required = {u for u in policy if u in ("10b", "10c") or integrated(u)}
    selected = required & meta.keys()
    require(all(("route" in d) == (u in selected) for u, d in meta.items()), "route scope")
    if selected:
        stamps = {meta[u]["route"] for u in selected}
        require(len(stamps) == 1, "route version")
        stamp = stamps.pop()
        require(re.fullmatch("[0-9a-f]{64}", stamp), "route digest")
        item = parse(hashed(folder / "decisions" / (stamp + ".json"), stamp))
        approved = approval(item, "approved_by")
        basis = item["basis"]
        require(set(basis) == {"00a", "10a"}, "route basis")
        receipt_checks(basis, {}, {}, before=approved)
        contract = parse(hashed(folder / "decisions" / (versions["0008"] + ".json"),
                                versions["0008"]))
        require(item["source"] == adrs["0008"] and item["common"] == versions["0008"] and
                item["status"] == "selected" and valid(item["choice"]) and
                valid(item["revision"]) and valid(item["reason"]) and
                item["approved_by"] not in owners and
                approval(contract, "approved_by") <= approved, "route approval")
        for unit in selected:
            require(approved <= approval(meta[unit], "approved_by"), "route order")
            if integrated(unit):
                prior = meta[unit]["_impact"]["prior"]
                require(all(prior[k] == v for k, v in basis.items()), "route completion")


# Trial-specific limits augment, never replace, the fixed and per-ID rules.
def effective(doc, key):
    code, env, trial = key
    limits = doc.get("limits", {}).get(code, {}).get(env, {}).get(trial, {})
    return {**doc["rules"][code], **limits}


def check_limits(doc, keys, complete=True):
    limits = doc.get("limits", {})
    require(isinstance(limits, dict) and set(limits) <= set(doc["rules"]), "limit IDs")
    metrics = policy_table("limits")
    mandatory_ids = set(metrics)
    declared = set()
    for code, by_env in limits.items():
        require(set(by_env) == set(ENVS), "limit environments")
        for env, cases in by_env.items():
            require(isinstance(cases, dict) and cases, "limit cases")
            for trial, rules in cases.items():
                require(valid(trial) and rules and not set(rules) & set(doc["rules"][code]),
                        "limit collision")
                validate_rules(code, rules, {})
                if code in mandatory_ids:
                    for spec in metrics[code].split(","):
                        name, unit, op = spec.split()
                        require(rules.get(name, [])[:2] == [unit, op], "limit metric")
                declared.add((code, env, trial))
    required = {key for key in keys if key[0] in mandatory_ids or key[0] in limits}
    if not complete:
        ids = {k[0] for k in keys}
        declared = {k for k in declared if k[0] in ids}
    require(required == declared, "trial limits")


def scope_hash(rows):
    return fingerprint(sorted(rows))


def unit_rows(expected):
    groups = {}
    for key, row in expected.items():
        groups.setdefault(key[0][:3], []).append(row)
    return groups


def proof_hash(rows, proofs):
    return fingerprint(sorted(row[1:4] + [proofs[tuple(row[1:4])]] for row in rows))


def receipt_checks(receipts, expected, meta, before=None, proofs=None, carried=None):
    """Bind original completions and starts. A later aggregate review is separate."""
    dag = dependencies()
    groups = unit_rows(expected)
    for unit, item in receipts.items():
        start = datetime.fromisoformat(item["started_at"])
        end = approval(item, "approved_by")
        require(start.tzinfo and start <= end and item["status"] == "complete" and
                item["unit"] == unit and re.fullmatch("[0-9a-f]{40}", item["candidate"])
                and all(re.fullmatch("[0-9a-f]{64}", item[k])
                        for k in ("scope", "baseline", "proofs")), f"completion {unit}")
        parents = {p: fingerprint(receipts[p]) for p in dag[unit]}
        require(item["parents"] == parents and
                all(approval(receipts[p], "approved_by") <= start for p in parents),
                f"dependency order {unit}")
        if before is not None:
            require(end <= before, f"completion after impact {unit}")
        if unit not in groups:
            continue
        rows = groups[unit]
        require(item["approved_by"] not in {r[10] for r in rows} and
                approval(meta[unit], "approved_by") <= start and
                item["candidate"] == rows[0][4] and item["baseline"] == rows[0][5] and
                item["scope"] == scope_hash(rows), f"completion binding {unit}")
        if proofs is not None:
            require(item["proofs"] == proof_hash(rows, proofs) and
                    all(carried.get(tuple(r[1:4]), start) <= end for r in rows),
                    f"completion proofs {unit}")


def checkpoint_review(folder, meta):
    doc = meta["07a"]
    gate = parse(hashed(folder / "gate.json", doc["gate"]))
    when = approval(gate, "approved_by")
    require(gate["approved_by"] not in doc["_verified_release"]["owners"] and
            gate["release"] == doc["release"] and gate["status"] == "passed" and
            when <= approval(doc, "approved_by"), "07a gate")
    review = parse(hashed(folder / "review35.json", gate["review"]))
    prior = doc["_impact"]["prior"]
    require(set(review["receipts"]) == {"06c"} and review["stage"] == "through-06c" and
            review["snapshot"] == fingerprint({**prior, **review["receipts"]}) and
            approval(review["receipts"]["06c"], "approved_by") <= when, "35 snapshot")
    return review, when


def verify_checkpoint(folder, meta, conditions):
    # A 07a-only invocation cannot use the later, combined 42-unit bundle.
    review, when = checkpoint_review(folder, meta)
    archive = folder / "checkpoint"
    saved = folder / "review35.json"
    require(max(approval(d, "reviewer") for d in review["decisions"]) <= when,
            "35 review order")
    require(review["receipts"]["06c"]["status"] == "complete", "06c incomplete")
    hashed(archive / "release.json", meta["07a"]["release"])
    _technical(conditions, archive / "scope.tsv", review["scope"], archive / "results.tsv",
             capture=archive / "capture.tsv", capture_hash=review["capture"],
             inherit=archive / "inherit.json" if review["inherit"] else None,
             inherit_hash=review["inherit"], review_hash=digest(saved.read_bytes()), through=True)


def canonical_tsv(data):
    require(b"\r" not in data and data.endswith(b"\n") and not data.endswith(b"\n\n") and
            all(line.endswith("\n") for line in data.decode().splitlines(keepends=True)),
            "combined TSV requires LF and one final newline")


def projection(data, header, units):
    rows = read_rows(data, header)
    selected = [r for k, r in rows.items() if k[0][:3] in units]
    return digest("".join("\t".join(r) + "\n" for r in [header] + selected).encode())


def gate_checks(folder, meta, expected, receipts, prior, current, inputs):
    checkpoint, when = checkpoint_review(folder, meta)
    require(checkpoint["receipts"]["06c"] == receipts["06c"], "35 receipt")
    units = set(prior) | {"06c"}
    manifest, recorded, results, inherit = inputs
    for field, data, header in (("scope", manifest, EXPECTED), ("capture", recorded, CAPTURE),
                                ("results", results, ACTUAL)):
        require(checkpoint[field] == projection(data, header, units), f"35 {field}")
    if inherit:
        archive = parse(hashed(folder / "inherit35.json", checkpoint["inherit"]))
        require(archive["scope"] == checkpoint["scope"] and
                archive["units"] == parse(inherit.read_bytes())["units"], "35 inheritance")
    else:
        require(checkpoint["inherit"] is None, "35 inheritance")
    subset = {k: v for k, v in expected.items() if k[0][:3] in prior or k[0].startswith("06c")}
    require(check_decisions(checkpoint, subset, meta, current) <= when, "35 review order")


def finish_checks(folder, review, expected, meta, proofs, carried, through, inputs):
    prior = meta["06c"]["_impact"]["prior"]
    finals = set(meta) - set(prior)
    require(set(review["receipts"]) == finals and
            review["stage"] == ("through-06c" if through else "all"), "receipt coverage")
    receipts = {**prior, **review["receipts"]}
    require(review["snapshot"] == fingerprint(receipts), "completion snapshot")
    receipt_checks(receipts, expected, meta, proofs=proofs, carried=carried)
    current = {k: approval(receipts[k[0][:3]], "approved_by") for k in expected}
    if not through:
        gate_checks(folder, meta, expected, receipts, prior, current, inputs)
    return current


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
    owners = release["owners"]
    require(isinstance(owners, list) and owners and all(map(valid, owners))
            and len(set(owners)) == len(owners), "owner roster")
    require(set(impact["prior"]) == ancestors("06c"), "prior coverage")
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
    resources = set(policy_table("resource"))
    for k, row in expected.items():
        require(row[10] != impact["approved_by"], "impact owner")
        require(row[10] != release["approved_by"] and row[10] in owners, "release owner")
        if integrated(k[0][:3]) or k[0][:3] in original_units or k[0] in resources:
            spec = artifacts(release, k[1], k[2])
            covered.add((k[0], k[1], spec["profile"]))
    require(not {impact["approved_by"], release["approved_by"]} & set(owners),
            "independent approval")
    for unit in set(meta) & {code[:3] for code in resources}:
        for env in ENVS:
            profiles = release["environments"][env]["configs"]
            require(meta[unit]["profiles"][env] == profiles, f"resource profiles {unit}")
            for code in resources:
                if code.startswith(unit):
                    require(all((code, env, profile) in covered for profile in profiles),
                            f"resource coverage {code} {env}")
    for unit in set(meta) & (original_units | {"06c", "07a", "07b", "07c"}):
        for row in conditions[unit]:
            for env in ENVS:
                require(all((row[0], env, profile) in covered
                            for profile in release["environments"][env]["configs"]),
                        f"profile coverage {row[0]} {env}")
    for unit in finals:
        meta[unit]["_verified_release"] = release
        meta[unit]["_impact"] = impact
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
            check_limits(before, [k for k in origins if k[0].startswith(unit)], False)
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
        rules = effective(before, (code, env, trial))
        repeated = effective(meta["06c"], (target, env, trial))
        for name, spec in rules.items():
            require(repeated.get(name) == spec, "retest thresholds")

    if "06c" in meta and extra:
        for key, source in additional.items():
            require(expected[key][6:9] == origins[source][6:9], "impact input/oracle")
            code = source[0]
            rules = effective(prior[code[:3]][1], source)
            meta["06c"]["_additional"][key] = (source, rules)

    require(all(row[10] in owners and row[10] != release["approved_by"]
                for row in origins.values()), "origin owner")
    require(all(impact["prior"][k[0][:3]]["approved_by"] != r[10]
                for k, r in origins.items()), "origin approver")
    if len(meta) == 1:
        check_decision_docs(folder, {**expected, **origins},
                            {**meta, **{u: entry[1] for u, entry in prior.items()}})
    for unit, (pair, doc) in prior.items():
        item = impact["prior"][unit]
        require(pair == [item["candidate"], item["baseline"]] and
                approval(doc, "approved_by") <= datetime.fromisoformat(item["started_at"]),
                "origin receipt")
    receipt_checks(impact["prior"], expected, meta, before=assessed)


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


def comparison_proof(profiles, key, record):
    group = profiles.get(key[1]) if isinstance(profiles, dict) else None
    name, sep, _ = key[2].partition(":")
    stamp = group.get(name) if isinstance(group, dict) else None
    require(sep and isinstance(stamp, str) and re.fullmatch("[0-9a-f]{64}", stamp) and
            record.get("profile_config") == stamp, "00a profile proof")


def records(expected, recorded, results, hashes, version, meta=None):
    actual = read_rows(recorded, CAPTURE, version)
    require(actual.keys() == expected.keys(), "capture coverage")
    observed = read_rows(results.read_bytes(), ACTUAL, version)
    require(observed.keys() == expected.keys(), "missing or extra results")
    bodies = {}
    mapping = retests()
    resources = policy_table("resource")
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
            measurements(record, effective(doc, k))
            if k[0].startswith("00a-") and "comparison_profiles" in doc:
                comparison_proof(doc["comparison_profiles"], k, record)
            if k[0] in resources:
                profile = k[2].split(":", 1)[0]
                require(record.get("profile_config") == doc["profiles"][k[1]][profile],
                        f"resource config {k}")
            if integrated(k[0][:3]):
                check_execution(k, record, doc, mapping)
        bodies[k] = body
    return bodies


def inherited(path, value, expected, meta, conditions, hashes, scope_hash, proofs):
    if path is None:
        require(value is None, "missing inheritance")
        return {}
    mapping = parse(hashed(path, value))
    require(mapping["scope"] == scope_hash and mapping["units"], "inheritance scope")
    old = previous()
    old_fixed = mandatory(version="v7")
    eligible = {i for _, i, action, _ in migration() if action == "review"}
    eligible -= set(policy_table("resource"))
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
        require(not meta[unit].get("decisions") and not meta[unit].get("limits"),
                "retest required for adopted decisions or new limits")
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
            if key in keys:
                proofs[key] = digest(("\t".join(before[key]) + "\n").encode() + body)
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


def _technical(conditions, manifest, approved_hash, results=None, unit=None,
             capture=None, capture_hash=None, inherit=None, inherit_hash=None, review_hash=None, through=False):
    data = manifest.read_bytes()
    require(digest(data) == approved_hash, "manifest digest")
    require(not (through and unit), "unit or through-06c")
    requested = ancestors("07a") if through else ({unit} if unit else set(conditions))
    targets = {(r[0], env) for k, rows in conditions.items() if k in requested
               for r in rows for env in ENVS}
    if unit is None:
        canonical_tsv(data)
    expected = read_rows(data, EXPECTED)
    require(targets and targets == {k[:2] for k in expected}, "manifest coverage")
    meta = baselines(expected, manifest.parent)
    release_checks(manifest.parent, expected, meta, conditions)
    if unit == "07a":
        verify_checkpoint(manifest.parent, meta, conditions)
    elif "07a" in meta:
        checkpoint_review(manifest.parent, meta)
    check_decision_docs(manifest.parent, expected, meta)
    resources = policy_table("resource")
    for code, unit_id in resources.items():
        if unit_id not in meta:
            continue
        profiles = meta[unit_id]["profiles"]
        require(set(profiles) == set(ENVS), "profile environment")
        for env in ENVS:
            configs = profiles[env]
            require(configs and all(valid(key) and ":" not in key and
                    re.fullmatch("[0-9a-f]{64}", value) for key, value in configs.items()),
                    "profile registry")
            trials = [trial.partition(":") for c, e, trial in expected if (c, e) == (code, env)]
            require({p for p, _, _ in trials} == set(configs) and
                    all(valid(sample) for _, _, sample in trials), f"resource trials {code}")
    for name, doc in meta.items():
        check_limits(doc, [k for k in expected if k[0].startswith(name)])
    hashes, proofs = set(), {}
    carried = inherited(inherit, inherit_hash, expected, meta, conditions, hashes, approved_hash,
                        proofs)
    if "06c" in meta:
        require(not any(k[0][:3] in meta["06c"]["_fresh_units"] for k in carried),
                "source units require fresh records")
    if results is None:
        require(not capture and not capture_hash and not review_hash, "capture requires results")
        return len(expected)
    require(capture and capture_hash, "independent capture required")
    recorded = capture.read_bytes()
    require(digest(recorded) == capture_hash, "capture digest")
    if unit is None:
        canonical_tsv(recorded)
        canonical_tsv(results.read_bytes())
    fresh = {k: row for k, row in expected.items() if k not in carried}
    records(fresh, recorded, results, hashes, LOCK, meta)
    review = parse(hashed(results.parent / "review.json", review_hash))
    require(review["scope"] == approved_hash and review["capture"] == capture_hash and
            review["inherit"] == inherit_hash and review["results"] == digest(results.read_bytes()),
            "review version")
    earliest = carried
    if unit is None:
        proofs.update({k: v[-1] for k, v in read_rows(recorded, CAPTURE).items()})
        earliest = finish_checks(manifest.parent, review, expected, meta, proofs, carried, through,
                                 (data, recorded, results.read_bytes(), inherit))
    check_decisions(review, expected, meta, earliest)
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


# v8.2. These records describe a personal development workflow, not third-party attestation.
TRIALS = "84f80e565d4e3fe3a1635c704b2c38f14930b437fe804b3de79db4600a982e04"
TRIALS_BY_ENV = {
    "Native": "812eca8cb7a559e8455a71bf12a7aa6bf5764618d8750d254725de9cd5e5c458",
    "Workersローカル": "01055d453d90b233f91f3cf5e5268a248ae7d1061d54c32c16bdc2cf38a89f21"
}
ROLES = ("codex", "gemini", "archive", "maintainer")
GATES = [f"G82-{i:02}" for i in range(1, 9)]


def moment(value):
    require(isinstance(value, str), "event time")
    when = datetime.fromisoformat(value)
    require(when.tzinfo is not None, "event timezone")
    return when


def attachment(folder, stamp):
    require(isinstance(stamp, str) and re.fullmatch("[0-9a-f]{64}", stamp), "attachment digest")
    raw = hashed(folder / "objects" / stamp, stamp)
    require(raw.strip(), "empty attachment")
    return raw


def personal_roles(folder, meta):
    def human(doc):
        require(doc["approved_by"] == "maintainer", "human decision required")

    for doc in meta.values():
        human(doc)
        for stamp in list(doc["decisions"].values()) + ([doc["route"]] if "route" in doc else []):
            decision = parse(hashed(folder / "decisions" / (stamp + ".json"), stamp))
            human(decision)
            for receipt in decision.get("basis", {}).values():
                human(receipt)
    if any(integrated(k) for k in meta):
        release = parse(hashed(folder / "release.json", next(v["release"] for k, v in meta.items()
                                                          if integrated(k))))
        human(release)
        require(release["owners"] == ["codex"], "execution roster")
        impact = parse(hashed(folder / "impact.json", release["impact"]))
        human(impact)
        origins = read_rows(hashed(folder / "origins.tsv", release["origins"]), EXPECTED)
        profiles = {e: cfg["configs"] for e, cfg in release["environments"].items()}
        if "comparison_profiles" in meta.get("00a", {}):
            require(meta["00a"]["comparison_profiles"] == profiles, "00a release profiles")
        for name, source in unit_rows(origins).items():
            origin = parse(hashed(folder / "baselines" / (name + ".json"), source[0][5]))
            human(origin)
            if name == "00a":
                require(origin.get("comparison_profiles") == profiles, "00a release profiles")
            require(all(row[10:] == ["codex", "gemini"] for row in source), "origin roles")
        for receipt in impact["prior"].values():
            human(receipt)
    if "07a" in meta:
        human(parse(hashed(folder / "gate.json", meta["07a"]["gate"])))


def note(folder, stamp, kind, actor, subject):
    item = parse(attachment(folder, stamp))
    require((item["kind"], item["actor"], item["subject"]) == (kind, actor, subject),
            "attachment binding")
    attachment(folder, item["content"])


def comparison_context(data, count=288):
    root = ROOT / "docs/measurements/stage-3f-00a"
    spec = (root / "profile.json").read_bytes()
    profile = parse(spec)
    expected = {
        "requirements": {"controls": SOURCES, "proposal": digest((root / "README.md").read_bytes()),
                         "custody": digest((root / "custody.md").read_bytes()),
                         "role_ids": list(ROLES), "adr": "00a 適用なし"},
        "dependencies": {"local_acceptance": digest((root.parent / "stage-3e-01b-0.md").read_bytes()),
                         "base": "f9d63d40fba86b7b6c8046cd501d9d4a62ff7ddb",
                         "business_reference": "853c01709b876d9ac615a6ac0a9870339cf98a10"},
        "config": {"environments": ENVS, "effective_limits": profile["limits"],
                   "profile_sha256": digest(spec), "image": profile["image"], "host": profile["host"]},
        "toolchain": {"artifacts": profile["files"], "build": profile["build"],
                      "tools": profile["tools"], "runtime": profile["runtime"]},
        "sampling": {"trials": digest((root / "trials.tsv").read_bytes()),
                     "expanded_rows": count, "prior_evidence": 0},
        "inputs": {"seed": 810033, "sha256":
                   "7c63ae6d324da2bd36915d231510644f3ff5541e6d216e33947fb197ebebf8c8"},
    }
    require(isinstance(data, dict), "00a context")
    for section, fields in expected.items():
        require(isinstance(data.get(section), dict) and
                all(fingerprint(data[section].get(k)) == fingerprint(v) for k, v in fields.items()),
                "00a " + section)
    plan = data["dependencies"].get("plan")
    require(isinstance(plan, str) and re.fullmatch("[0-9a-f]{40}", plan), "plan commit")
    require(fingerprint(data["inputs"].get("reference")) == data["inputs"]["sha256"], "reference")
    tools = data["toolchain"].get("instruments")
    require(isinstance(tools, dict), "00a instruments")
    for name in ("rehearse.py", "probe.mjs", "runtime.mjs", "draft.py", "handoff.py",
                 "test_preflight.py", "../check_stage3f.py", "../test_stage3f.py",
                 "../test_stage3f_personal.py"):
        require(tools.get(name) == digest((ROOT / "scripts/stage3f_00a" / name).read_bytes()),
                "00a instruments")


def comparison_trials(doc, data, rows):
    require(doc["candidate"] == "f9d63d40fba86b7b6c8046cd501d9d4a62ff7ddb", "00a base")
    profiles = doc.get("comparison_profiles")
    configs = data["config"].get("expanded")
    if "comparison_profiles" not in doc:
        require("expanded" not in data["config"] and fingerprint([r[1:4] + r[6:10] for r in rows]) == TRIALS,
                "00a trials")
        return
    require(isinstance(profiles, dict) and isinstance(configs, dict) and
            set(profiles) == set(configs) == set(ENVS),
            "00a profile environments")
    for env in ENVS:
        require(isinstance(profiles[env], dict) and isinstance(configs[env], dict) and
                profiles[env] and set(profiles[env]) == set(configs[env]), "00a profile coverage")
        actual = {}
        for r in rows:
            if r[2] == env:
                prefix, separator, rest = r[3].partition(":")
                require(separator and prefix in profiles[env], "00a trial prefix")
                actual.setdefault(prefix, []).append([r[1], env, "local:" + rest] + r[6:10])
        require(actual.keys() == profiles[env].keys(), "00a missing profile")
        for prefix, group in actual.items():
            config = configs[env][prefix]
            require(valid(prefix) and isinstance(config, dict) and config and
                    fingerprint(config) == profiles[env][prefix], "00a expanded config")
            require(fingerprint(group) == TRIALS_BY_ENV[env], "00a profile trials")


def personal_unit(folder, unit, record, rows, doc, proof, decisions, receipt, now):
    pre = record["pre"]
    gen = pre["generation"]
    require(type(gen) is int and gen >= 1 and pre["unit"] == unit and
            pre["candidate"] == doc["candidate"] and pre["baseline"] == rows[0][5] and
            pre["scope"] == scope_hash(rows) and pre["sources"] == SOURCES, "plan binding")
    if gen == 1:
        require(pre["previous"] is None, "initial generation")
    else:
        prior = parse(attachment(folder, pre["previous"]))
        require(prior["unit"] == unit and type(prior["generation"]) is int
                and prior["generation"] == gen - 1 and prior["status"] in ("revoked", "superseded")
                and valid(prior["reason"]), "previous generation")
    require(pre["roles"] == list(ROLES) and all(r[10:] == ["codex", "gemini"] for r in rows),
            "role separation")
    require(re.fullmatch(r"gpt-[a-zA-Z0-9.-]+", pre["executor_model"]) and
            pre["review_model"] == "gemini-4-neon-xhigh" and pre["read_only"] is True,
            "independent model")
    require(all(valid(pre[k]) for k in ("run", "session")) and pre["run"] != pre["session"],
            "separate session")
    independent = attachment(folder, pre["reconstructed"])
    canonical_tsv(independent)
    require(list(read_rows(independent, EXPECTED).values()) == rows, "independent scope")
    context_data = parse(attachment(folder, pre["context"]))
    require(isinstance(context_data, dict) and
            {k: fingerprint(v) for k, v in context_data.items()} == doc["context"], "context drift")
    if unit == "00a":
        comparison_context(context_data, len(rows))
        for code, rules in doc["rules"].items():
            required = {"unexpected": ["count", "eq", 0]}
            if code in ("00a-001", "00a-002"):
                required.update(rows=["rows", "eq", 12], differing_fields=["count", "eq", 0])
            require(all(rules.get(k) == v for k, v in required.items()), "00a rules")
        comparison_trials(doc, context_data, rows)
    subject = fingerprint([unit, gen, pre["baseline"], pre["scope"], pre["run"], pre["session"]])
    note(folder, pre["assessment"], "assessment", "gemini", subject)
    note(folder, pre["restore_test"], "restore_test", "archive", subject)
    require(pre["assessment"] != pre["restore_test"] and pre["verdict"] == "APPROVE"
            and pre["restored"] is True and pre["private"] is True, "preflight")
    checked = moment(pre["reviewed_at"])
    deadline = moment(pre["expires"])
    require(approval(doc, "approved_by") <= checked <= now and checked < deadline, "validity")
    if proof is None:
        require(now < deadline, "expired authorization window")
        require(set(record) == {"pre"}, "preflight only")
        return
    require(set(record) == {"pre", "start", "end"}, "unit record")
    start = parse(attachment(folder, record["start"]))
    require(start["pre"] == fingerprint(pre) and start["action"] == "authorize-local"
            and start["approved_by"] == "maintainer", "local authorization")
    started = moment(start["started_at"])
    require(started < deadline, "expired at start")
    consent = parse(attachment(folder, start["consent"]))
    require(consent == {k: start[k] for k in ("pre", "action", "approved_by", "approved_at")},
            "consent binding")
    log = parse(attachment(folder, start["log"]))
    require(log == {"consent": start["consent"], "run": pre["run"], "started_at": start["started_at"]},
            "start log binding")
    end = record["end"]
    require(end["start"] == record["start"] and end["proofs"] == proof and
            end["decision"] == "accept-local" and end["approved_by"] == "maintainer",
            "completion binding")
    require(end["verdict"] == "APPROVE" and valid(end["session"]) and
            end["session"] not in (pre["run"], pre["session"]) and
            end["model"] == pre["review_model"] and end["read_only"] is True, "post review")
    subject = fingerprint([record["start"], proof, end["session"], end["original_review"]])
    note(folder, end["report"], "report", "gemini", subject)
    note(folder, end["backup"], "backup", "archive", subject)
    original = parse(attachment(folder, end["original_review"]))
    require(original["scope"] == pre["scope"] and original["proofs"] == proof, "original binding")
    expected = {tuple(r[1:4]): r for r in rows}
    check_decisions(original, expected, {unit: doc}, {})
    require(all(moment(end["stored_at"]) <= approval(item, "reviewer") <= moment(end["reviewed_at"])
                for item in original["decisions"]), "original review order")
    require(len({end["report"], end["backup"], pre["assessment"], pre["restore_test"]}) == 4,
            "distinct records")
    accepted = approval(end, "approved_by")
    require(checked <= approval(start, "approved_by") < started <= moment(end["stored_at"])
            <= moment(end["reviewed_at"]) < accepted <= now, "authorization order")
    if receipt is None:
        require(decisions == original["decisions"], "trial review drift")
    else:
        require(receipt["approved_by"] == "maintainer" and
                moment(receipt["started_at"]) == started and approval(receipt, "approved_by") == accepted
                and all(accepted <= approval(d, "reviewer") <= now for d in decisions), "aggregate receipt")


def evidence(conditions, manifest, approved_hash, results=None, unit=None, capture=None,
             capture_hash=None, inherit=None, inherit_hash=None, review_hash=None, through=False,
             ledger=None, ledger_hash=None):
    """The ledger digest must be obtained separately from the latest private store."""
    require(ledger and ledger_hash, "external ledger required")
    require(unit or results, "aggregate requires results")
    index = parse(hashed(ledger, ledger_hash))
    require(index["status"] == "active" and index["scope"] == approved_hash
            and index["stage"] == (unit or ("through-06c" if through else "all"))
            and index["version"] == "8.2", "ledger binding")
    require(not inherit and not inherit_hash, "no prior private receipts")
    require(results or not any((capture, capture_hash, review_hash, through)), "incomplete bundle")
    count = _technical(conditions, manifest, approved_hash, results, unit, capture, capture_hash,
                       inherit, inherit_hash, review_hash, through)
    data = hashed(manifest, approved_hash)
    canonical_tsv(data)
    expected = read_rows(data, EXPECTED)
    groups = unit_rows(expected)
    require(groups.keys() == index["units"].keys(), "ledger coverage")
    meta = baselines(expected, manifest.parent)
    personal_roles(manifest.parent, meta)
    receipts, proofs, times = {}, {}, {k: [] for k in groups}
    if results:
        review = parse(hashed(results.parent / "review.json", review_hash))
        require(index["outcome"] == {"capture": capture_hash, "review": review_hash,
                "results": digest(results.read_bytes())}, "result binding")
        proofs = {k: r[-1] for k, r in read_rows(hashed(capture, capture_hash), CAPTURE).items()}
        for item in review["decisions"]:
            times[item["key"][0][:3]].append(item)
        if not unit:
            prior = parse((manifest.parent / "impact.json").read_bytes())["prior"]
            receipts = {**prior, **review["receipts"]}
            closed = max(approval(r, "approved_by") for r in receipts.values())
            require(all(approval(d, "reviewer") >= closed for d in review["decisions"]),
                    "premature aggregation")
    else:
        require(index["outcome"] is None, "unexpected result")
    now = datetime.now().astimezone()
    for name, rows in groups.items():
        personal_unit(ledger.parent, name, index["units"][name], rows, meta[name],
                      proof_hash(rows, proofs) if results else None, times[name],
                      receipts.get(name), now)
    if "07a" in groups:
        gate = parse(hashed(manifest.parent / "gate.json", meta["07a"]["gate"]))
        checkpoint = manifest.parent / "checkpoint"
        saved = parse(hashed(manifest.parent / "review35.json", gate["review"]))
        require(not saved["inherit"], "checkpoint inheritance")
        pinned = parse(hashed(ledger.parent / "checkpoint.json", gate["ledger"]))
        if not unit:
            require(all(index["units"][k] == entry for k, entry in pinned["units"].items()),
                    "checkpoint generation changed")
        evidence(conditions, checkpoint / "scope.tsv", saved["scope"], checkpoint / "results.tsv",
                 capture=checkpoint / "capture.tsv", capture_hash=saved["capture"],
                 review_hash=gate["review"], through=True, ledger=ledger.parent / "checkpoint.json",
                 ledger_hash=gate["ledger"])
    return count



def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--vault", type=Path)
    parser.add_argument("--ledger", type=Path)
    parser.add_argument("--ledger-hash")
    parser.add_argument("--manifest", type=Path)
    parser.add_argument("--approved-hash")
    parser.add_argument("--results", type=Path)
    parser.add_argument("--capture", type=Path)
    parser.add_argument("--capture-hash")
    parser.add_argument("--review-hash")
    parser.add_argument("--inherit", type=Path)
    parser.add_argument("--inherit-hash")
    parser.add_argument("--unit")
    parser.add_argument("--through-06c", action="store_true")
    args = parser.parse_args()
    conditions = audit(vault=args.vault)
    if args.manifest:
        count = evidence(conditions, args.manifest, args.approved_hash, args.results,
                         args.unit, args.capture, args.capture_hash,
                         args.inherit, args.inherit_hash, args.review_hash, args.through_06c,
                         args.ledger, args.ledger_hash)
        print("Evidence checks OK" if args.results else "Manifest coverage only", args.unit or ("through-06c" if args.through_06c else "all"), count)
    elif any(v for k, v in vars(args).items() if k != "vault"):
        parser.error("--manifest and --approved-hash required")
    print("Plan v8.2 OK: 11 stages, 42 units, 2260 IDs, 4520 slots, depth 22. No sign-off.")


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, KeyError, TypeError, AttributeError) as err:
        sys.exit(f"FAIL: {err}")
