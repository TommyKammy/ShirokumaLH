"""00a fault injection. Never turn infrastructure exceptions into successful refusals."""
from copy import deepcopy

from rehearse import LEGACY, ORACLE, SEED, check, profile, reference
from vault00 import need

LIMITS = ("cpu_max", "memory_bytes", "data_bytes", "spill_bytes", "runner_slots")


def inspect(sample, env):
    ticks = sample["ticks"]
    if ticks[0] != [0]*4:
        return "occupied"
    if sample["storage"][0] == sample["storage"][1]:
        return "shared"
    if len(ticks) != 6:
        return "sequence"
    for i, (first, last, count, size) in enumerate(ticks[1:], 1):
        if first != 1 or last != count or (i > 1 and last != ticks[i-1][1]+1):
            return "sequence"
        if size <= ticks[i-1][3]:
            return "growth"
    if sample["replay"] != ticks[-1][1]:
        return "replay"
    if sample["seed"] != SEED:
        return "seed"
    rows = sample["rows"]
    if len(rows) != 12:
        return "missing"
    if [r[0] for r in rows] != list(range(1, 13)):
        return "order"
    if [r[2:] for r in rows] != [r[2:] for r in reference()]:
        return "type"
    if [r[1] for r in rows] != [r[1] for r in reference()]:
        return "amount"
    if check.fingerprint(rows) != sample["hash"] or sample["hash"] != ORACLE:
        return "hash"
    for key in LIMITS:
        if key not in sample["limits"]:
            return key
    if not sample["policy"]:
        return "unset"
    if sample["unit"] != "bytes":
        return "unit"
    if sample["limits"] != sample["policy"] or sample["policy"] != profile()["limits"][env]:
        return "limit"
    return "ok"


def measured(code, env, branch, control):
    normal = inspect(control, env)
    if normal != "ok":
        # No rejection credit if the matching positive control is broken.
        return dict(normal=control, injected=None, expected="ok", observed=normal,
                    invalid_control=True, skipped_injection=bool(branch))
    x = deepcopy(control)
    reason = "ok"
    if branch:
        reasons = {1: ("occupied", "shared", "sequence", "growth", "replay"),
                   2: ("order", "type", "amount", "hash"), 3: LIMITS,
                   4: ("seed",), 5: ("missing",)*3, 6: ("unset", "unit", "limit")}
        reason = reasons[code][branch-1]
        if code == 1:
            if branch == 1:
                x["ticks"][0] = [1, 1, 1, 8]
            elif branch == 2:
                x["storage"][1] = x["storage"][0]
            elif branch == 3:
                x["ticks"].pop(2)
            elif branch == 4:
                x["ticks"][2][3] = x["ticks"][1][3]
            else:
                x["replay"] -= 1
        elif code == 2:
            if branch == 1:
                x["rows"].reverse()
            elif branch == 2:
                x["rows"][0][4] = "text"
            elif branch == 3:
                x["rows"][0][1] += 1
            else:
                x["hash"] = "0"*64
        elif code == 3:
            del x["limits"][reason]
        elif code == 4:
            x["seed"] += 1
        elif code == 5:
            x["rows"].pop((0, 5, -1)[branch-1])
        elif branch == 1:
            x["policy"] = {}
        elif branch == 2:
            x["unit"] = "MiB"
        else:
            x["limits"]["memory_bytes"] -= 1
    return dict(normal=control, injected=x, expected=reason, observed=inspect(x, env))


# Each synthetic branch is paired with a passing regression of the pinned checker.
REGRESSIONS = {
    15: "legacy_approval partial_carry", 16: "partial_same_id partial_carry",
    17: "context_and_limit", 18: "legacy_missing_env_or_case", 19: "context_and_limit",
    20: "old_proof_unchanged legacy_receipt", 21: "mandatory_retest legacy_approval",
    22: "mandatory_final_cases impact_replays", 23: "final_execution",
    24: "origin_and_release", 25: "mandatory_retest mandatory_final_cases",
    26: "mixed_integration origin_and_release replay_keeps_original_trial_limit",
    27: "prior_binding_and_renewal", 28: "original_order_and_later_aggregation original_approver_and_impact_time",
    29: "roster_includes_future_and_original_owners", 30: "gate_and_checkpoint_time checkpoint_wrong_results",
    31: "decision_separate_and_mixed_revisions route_selection_and_time",
    32: "resource_both_checkpoints", 33: "trial_specific_bounds_and_actual_config replay_keeps_original_trial_limit",
}


def diagnose(code, d, f, contract):
    """Test semantic invariants separately from the injection schedule."""
    old, current = f["legacy"], f["candidate"]
    envs = set(check.ENVS)
    tests = {
        7: lambda: dict(b0=d["b0"] == f["b0"], candidate=d["candidate"] == current),
        8: lambda: dict(conditions=d["conditions"] == f["scope"], consent=d["consent"] == f["consent"]),
        9: lambda: dict(rules=d["rules"] == f["rules"]),
        10: lambda: dict(limits=set(d["limits"]) == envs and d["limits"] == f["limits"]),
        11: lambda: dict(plan=d["plan"] == f["plan"], candidate=d["candidate"] == current,
                         tools=d["tools"] == f["tools"]),
        12: lambda: dict(approved=not d["start"] or check.moment(d["approved"]) < check.moment(d["start"]),
                         reviewer=d["reviewer"] == "gemini", start=bool(d["start"])),
        13: lambda: dict(branches=d["branches"] == 133, repeats=d["repeats"] == 144,
                         records=d["records"] == 288, reviewer=d["reviewer"] == "gemini"),
        14: lambda: dict(versions=d["versions"] == [current, current], inherit=not d["inherit"], active=d["active"]),
        15: lambda: dict(approved=set(d["approved"]) == {old}),
        16: lambda: dict(new=old not in d["new"]),
        17: lambda: dict(upper=d["upper"] == 100),
        18: lambda: dict(approved=set(d["approved"]) == envs),
        19: lambda: dict(version=d["version"] == old, repetitions=d["repetitions"] == 2),
        20: lambda: dict(header=d["header"] == old, body=d["body"] == "unchanged"),
        21: lambda: dict(retest=not d["retest"], impact=d["impact"] == "reviewed", valid=d["valid"]),
        22: lambda: dict(replays=len(d["replays"]) == 156 and set(d["replays"]) == set(f["replays"]),
                         added=d["added"] == ["00a-004"]),
        23: lambda: dict(enabled=d["enabled"], guard=d["guard"] == "v1", config=d["config"] == "small"),
        24: lambda: dict(replay_envs=set(d["replay_envs"]) == envs),
        25: lambda: dict(source=d["source"] == "fresh"),
        26: lambda: dict(candidate=d["candidate"] == "integrated", trial=d["trial"] == "small:1",
                         bound=d["bound"] == 100),
        27: lambda: {k: check.fingerprint(d[k]) == check.fingerprint(contract[k]) for k in contract},
        28: lambda: dict(parent_end=d["parent_end"] <= 2, parent=d["parent"] == "p",
                         impact=2 < d["impact"] < d["aggregate"]),
        30: lambda: dict(configs=set(d["configs"]) == {"a", "b"}, inherit=not d["inherit"],
                         completed=d["completed"] == 35, snapshot=d["snapshot"] == "original", gate=d["gate"] < 3),
        31: lambda: dict(adr=d["adr"] == "v1", active=d["active"], source=d["source"] == f["plan"],
                         route=d["route"] == "selected", adr02d=set(d["adr02d"]) == {4, 5, 6}),
        32: lambda: dict(at35=set(d["at35"]) == {"a", "b"}, at42=set(d["at42"]) == {"a", "b"},
                         profile=d["profile"] in {"a", "b"}),
        33: lambda: dict(env=d["env"] == "Workersローカル", profile=d["profile"] == "a",
                         group=d["group"] == 1, raw=type(d["raw"]) is int, replay_limit=d["replay_limit"] == 200),
    }
    return ",".join(k for k, ok in tests[code]().items() if not ok) or "ok"


def controls(code, branch, ordinal, facts, env):
    # Actual admission and version checks run before the first trial. These are
    # counterfactual copies; legacy, release and checkpoint inputs are synthetic.
    envs = sorted(check.ENVS, key=lambda e: e == env)
    old = facts["legacy"]
    current = facts["candidate"]
    updated = "reapproved" if ordinal == 2 else "original"
    tests = {
        7: (dict(b0=facts["b0"], candidate=current),
            [("b0", None), ("candidate", LEGACY), ("candidate", facts["plan"])]),
        8: (dict(conditions=facts["scope"], consent=facts["consent"]),
            [("conditions", None), ("consent", None)]),
        9: (dict(rules=facts["rules"]), [("rules", None)]),
        10: (dict(limits=facts["limits"]), [("limits", {}), ("limits", {envs[0]: facts["limits"][envs[0]]})]),
        11: (dict(plan=facts["plan"], candidate=current, tools=facts["tools"]),
             [("plan", None), ("candidate", LEGACY), ("tools", "different")]),
        12: (dict(approved=facts["approved"], reviewer=facts["reviewer"], start=facts["start"]),
             [("approved", facts["start"]), ("reviewer", "codex"), ("start", None)]),
        13: (dict(branches=facts["branches"], repeats=facts["repeats"], records=facts["records"], reviewer=facts["reviewer"]),
             [("branches", 132), ("repeats", 143), ("records", 287), ("reviewer", None)]),
        14: (dict(versions=[current]*2, inherit=[], active=True),
             [("versions", [current, LEGACY]), ("inherit", [old]), ("active", False)]),
        15: (dict(approved=[old]), [("approved", [old, "unreviewed"])]),
        16: (dict(new=["new"]), [("new", ["new", old])]),
        17: (dict(upper=100), [("upper", 101)]),
        18: (dict(approved=envs), [("approved", envs[:1])]),
        19: (dict(version=old, repetitions=2), [("version", current), ("repetitions", 1)]),
        20: (dict(header=old, body="unchanged"), [("header", current), ("body", "changed")]),
        21: (dict(retest=[], impact="reviewed", valid=True),
             [("retest", [old]), ("impact", None), ("valid", False)]),
        22: (dict(replays=facts["replays"], added=["00a-004"]), [("replays", []), ("added", [])]),
        23: (dict(enabled=True, guard="v1", config="small"),
             [("enabled", False), ("guard", "v2"), ("config", "large")]),
        24: (dict(replay_envs=envs), [("replay_envs", envs[:1])]),
        25: (dict(source="fresh"), [("source", "inherited")]),
        26: (dict(candidate="integrated", trial="small:1", bound=100),
             [("candidate", old), ("trial", "small:2"), ("bound", 120)]),
        27: (dict.fromkeys(("candidate", "rules", "scope", "receipt", "proof"), updated),
             [(k, "unapproved") for k in ("candidate", "rules", "scope", "receipt", "proof")]),
        28: (dict(parent_end=1, parent="p", impact=4, aggregate=8 if ordinal == 2 else 5),
             [("parent_end", 3), ("parent", "q"), ("impact", 0)]),
        30: (dict(configs=["a", "b"], inherit=[], completed=35, snapshot="original", gate=2),
             [("configs", ["a"]), ("inherit", [old]), ("completed", 34),
              ("snapshot", "replaced"), ("gate", 4)]),
        31: (dict(adr="v1", active=True, source=facts["plan"], route="selected", adr02d=[4, 5, 6]),
             [("adr", "v2"), ("active", False), ("source", "new"), ("route", None), ("adr02d", [4, 5])]),
        32: (dict(at35=["a", "b"], at42=["a", "b"], profile="a"),
             [("at35", ["a"]), ("at42", ["b"]), ("profile", "unlisted")]),
        33: (dict(env="Workersローカル", profile="a", group=1, raw=150, replay_limit=200),
             [("env", "Native"), ("env", "Native"), ("profile", "b"), ("group", 2),
              ("raw", None), ("replay_limit", 201)]),
    }
    if code == 29:
        roster = ["prior", "excluded", "integrated", "planned"]
        roles = ["impact", "release"]
        approval = dict.fromkeys(roles, "independent")
        if branch:
            approval[roles[(branch-1) % 2]] = roster[(branch-1)//2]
        observed = [key for key, actor in approval.items() if actor in roster]
        return dict(roster=roster, injected=approval, expected=roles[(branch-1) % 2] if branch else "ok",
                    observed=observed[0] if observed else "ok")
    normal, changes = tests[code]
    need(diagnose(code, normal, facts, normal) == "ok", "invalid contract fixture")
    changed = deepcopy(normal)
    field = "ok"
    if branch:
        field, value = changes[branch-1]
        changed[field] = value
    result = dict(normal=normal, injected=changed, expected=field,
                  observed=diagnose(code, changed, facts, normal))
    if code == 33:
        result["approved_environment"] = "Native" if branch == 1 else "Workersローカル"
        result["approved_ms"] = 100 if branch == 1 else 200
        if branch == 1:
            result["normal"] = dict(normal, env="Native", raw=100, replay_limit=100)
            result["injected"]["replay_limit"] = 100
    if code == 33 and branch in (0, 1):
        rule = {"duration": ["ms", "le", 100 if branch else 200]}
        result["rule"] = rule
        result["expected"] = "threshold duration" if branch else "ok"
        try:
            check.measurements({"observation": "fixture", "metrics": {"duration": ["ms", 150]}}, rule)
            result["observed"] = "ok"
        except ValueError as error:
            result["observed"] = str(error)
    return result


def trial(row, facts, sample=None):
    code = int(row[1][-3:])
    _, label, repeat = row[3].split(":")
    branch = int(label[2:]) if label.startswith("ng") else 0
    observation = (measured(code, row[2], branch, sample) if code <= 6
                   else controls(code, branch, 0 if branch else int(label[2:]), facts, row[2]))
    if code in REGRESSIONS:
        observation["checker_tests"] = REGRESSIONS[code].split()
    observation["id"] = row[1:4]
    observation["description"] = row[8] if branch else row[7]
    observation["qualification"] = facts["qualification"]
    metrics = dict(unexpected=["count", int(observation["observed"] != observation["expected"])])
    if code <= 2:
        rows = sample["rows"]
        metrics.update(rows=["rows", len(rows)], differing_fields=["count", sum(
            a != b for actual, expected in zip(rows, reference()) for a, b in zip(actual, expected))])
    return dict(observation="/".join(row[1:4]), metrics=metrics, detail=observation)
