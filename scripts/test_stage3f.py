"""Offline mutations of the v8.2 templates and a synthetic evidence bundle."""
from pathlib import Path
import json
import shutil
import tempfile
import unittest

import check_stage3f as check


class TestPlan(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        index = Path("docs/measurements/stage-3f-v82-sources.tsv")
        for name in [index] + [Path(r.split("\t")[0]) for r in
                               (check.ROOT / index).read_text().splitlines()]:
            (self.root / name.parent).mkdir(exist_ok=True, parents=True)
            shutil.copy(check.ROOT / name, self.root / name)
        self.plan = self.root / "docs/plans/stage-3f/00.md"
        self.ticket = self.root / "docs/measurements/stage-3f/00.md"
        self.lock = self.root / "docs/measurements/stage-3f-v81.tsv"

    def change(self, path, old, new):
        text = path.read_text(encoding="utf-8")
        self.assertIn(old, text)
        path.write_text(text.replace(old, new, 1), encoding="utf-8")

    def test_missing_in_both(self):
        for file in (self.plan, self.ticket):
            row = next(r for r in file.read_text(encoding="utf-8").splitlines()
                       if r.startswith("| 00a-001 |"))
            self.change(file, row + "\n", "")
        with self.assertRaises(ValueError):
            check.audit(self.root)

    def test_all_three_changed(self):
        for file in (self.plan, self.ticket, self.lock):
            self.change(file, "独立した空の2保存先", "単一の保存先")
        with self.assertRaisesRegex(ValueError, "registry digest"):
            check.audit(self.root)

    def test_exit(self):
        path = self.root / "docs/measurements/stage-3f-exit.md"
        for old, new in [("0/42", "42/42"), ("| [00 ", "| [01 "),
                         ("採用 P2 独立確認", "不明")]:
            original = path.read_bytes()
            self.change(path, old, new)
            with self.assertRaisesRegex(ValueError, "exit template"):
                check.audit(self.root)
            path.write_bytes(original)

    def test_changed_units(self):
        for path, old, new in (
            (self.plan, "[00a](00.md)", "[00b](00.md)"),
            (self.ticket, "| 00a-002 |", "| 00a-001 |"),
            (self.ticket, "| 00a-002 |", "| 01b-002 |"),
            (self.ticket, "未実施・保留", "実施済・合格"),
            (self.ticket, "00a 未確認", "00d 未確認"),
            (self.plan, "**提出物**　", "**提出物**　欠落"),
            (self.ticket, "未実施 | 未実施", "合格 | 未実施"),
        ):
            with self.subTest(old=old):
                original = path.read_bytes()
                self.change(path, old, new)
                with self.assertRaises(ValueError):
                    check.audit(self.root)
                path.write_bytes(original)


class TestEvidence(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.make_bundle("00a")

    def make_bundle(self, unit, profiles=("small",), additional=()):
        if unit and (check.integrated(unit) or unit in ("10b", "10c")):
            self.save_checkpoint = unit == "07a"
            self.make_bundle(None, profiles, additional)
            self.scope = [r for r in self.scope if r[1].startswith(unit)]
            self.rows = [r for r in self.rows if r[1].startswith(unit)]
            self.freeze()
            self.recapture(self.rows)
            return
        self.manifest = self.root / "scope.tsv"
        self.results = self.root / "results.tsv"
        self.scope = []
        self.rows = []
        self.conditions = check.audit()
        selected = [r for k, rows in self.conditions.items()
                    if unit is None or k == unit for r in rows]
        self.inherit = self.ih = None
        self.version = {}
        self.date = "2026-12-28T08:00:00+09:00"
        folder = self.root / "baselines"
        folder.mkdir(exist_ok=True)
        fixed = check.mandatory()
        mapping = check.retests()
        index = {r[0]: r for r in selected}
        release_hash = None
        directory = self.root / "decisions"
        directory.mkdir(exist_ok=True)
        policy = check.policy_table("adr")
        stamps = {}
        for path in (check.ROOT / "docs/adr").glob("000[4-8]-*"):
            key = path.name[:4]
            draft = directory / "draft"
            stamps[key] = self.dump(draft, {
                "adr": key, "source": check.digest(path.read_bytes()), "status": "adopted",
                "approved_by": "C", "approved_at": self.date, "choice": "model",
                "reason": "test", "revision": "1",
                "units": [u for u, v in policy.items() if key in v.split()]})
            draft.replace(directory / (stamps[key] + ".json"))
        resources = check.policy_table("resource")
        metrics = check.policy_table("limits")
        metrics.update({t: metrics[src] for t, src in mapping.items() if src in metrics})
        trials = ["1", "2"] if unit else [k + ":1" for k in profiles]
        configs = getattr(self, "profile_hashes", None) or {
            k: ("c" if k == "small" else "f")*64 for k in profiles}

        def thresholds(code):
            specs = [s.split() for s in metrics[code].split(",")]
            return {env: {t: {n: [label, op, 100*(j+1)] for n, label, op in specs}
                          for t in trials}
                    for j, env in enumerate(check.ENVS)}

        def measured(code):
            if code not in metrics:
                return {}
            return {name: [label, 250 if op == "ge" else 50] for name, label, op in
                    (s.split() for s in metrics[code].split(","))}

        candidates = {}
        for name in sorted({r[0][:3] for r in selected}, key=check.integrated):
            candidates[name] = ("b" if name in {"05c", "09c", "06b", "10c"} else "a")*40
            if check.integrated(name) and not release_hash:
                origins = self.root / "origins.tsv"
                self.save(origins, [check.EXPECTED] + [
                    [check.LOCK, code, env, profile + ":1", candidates[code[:3]], self.version[code[:3]],
                     index[code][3], index[code][4], "counter", index[code][5], "A", "B"]
                    for code in [*mapping.values(), *additional]
                    for env in check.ENVS for profile in profiles])
                self.artifacts = {env: {"package": str(i)*64, "guard": "d"*64, "config": configs["small"],
                                        "profile": "small"}
                                  for i, env in enumerate(check.ENVS)}
                specs = {env: {"package": spec["package"], "guard": spec["guard"],
                               "configs": configs}
                         for env, spec in self.artifacts.items()}
                units = {}
                for k in self.conditions:
                    ids = [i for i in additional if i.startswith(k)]
                    mode = "integrated" if check.integrated(k) else "selected" if ids else "none"
                    units[k] = {"reason": "checked", "ids": ids, "mode": mode}
                impact = self.dump(self.root / "impact.json", {
                    "units": units, "approved_by": "C", "approved_at": self.date})
                ledgers = {env: {"observation": env + "-obs", "local": env + "-local"}
                           for env in check.ENVS}
                release_hash = self.dump(self.root / "release.json", {
                    "candidate": "a"*40, "approved_by": "C", "approved_at": self.date,
                    "owners": ["A"], "environments": specs, "impact": impact, "ledgers": ledgers,
                    "origins": check.digest(origins.read_bytes())})
            self.version[name] = self.dump(folder / (name + ".json"), {
                **({"release": release_hash} if check.integrated(name) else {}),
                "decisions": {k: stamps[k] for k in policy[name].split() if k != "-"},
                "profiles": {env: configs for env in check.ENVS},
                "limits": {k: thresholds(k) for k in metrics if k.startswith(name)},
                "unit": name, "candidate": candidates[name], "registry": check.LOCK,
                "sources": check.SOURCES, "approved_by": "C", "approved_at": self.date,
                "context": {k: "a"*64 for k in ("requirements", "dependencies", "inputs",
                                                 "config", "toolchain", "sampling")},
                "rules": {r[0]: {"count": ["rows", "le", 1], **fixed.get(r[0], {})}
                          for r in self.conditions[name]}})
        for condition in selected:
            for env in check.ENVS:
                trials = ["1", "2"] if unit else [k + ":1" for k in profiles]
                if condition[0] == "06c-257":
                    trials = [f"{k}:{i}:1" for k in profiles for i in additional]
                    if not additional:
                        trials = [k + ":none" for k in profiles]
                for case in trials:
                    code = condition[0]
                    candidate = candidates[code[:3]]
                    source = index[mapping.get(code, code)]
                    extras = {}
                    if code in resources:
                        extras["profile_config"] = configs[case.split(":")[0]]
                    if check.integrated(code[:3]):
                        original_case = case
                        if code == "06c-257" and additional:
                            profile, source_id, sample = case.split(":", 2)
                            original_case = profile + ":" + sample
                            source = index[source_id]
                            extras["replay"] = {"observation": "fresh", "metrics": {
                                "count": ["rows", 1], **measured(source_id), **{k: [v[0], v[2]] for k, v in
                                                       fixed.get(source_id, {}).items()}}}
                        budget = "observation" if code.startswith("06c-") else "local"
                        extras["execution"] = {
                            "budget": budget, "ledger": ledgers[env][budget],
                            "candidate": candidate, "environment": env, "key": [code, env, case],
                            "source": [source[0], env, original_case], "guard_active": True,
                            "artifacts": dict(self.artifacts[env])}
                        if case.startswith("large:"):
                            extras["execution"]["artifacts"].update(profile="large", config=configs["large"])
                    row = [check.LOCK, code, env, case, candidate, self.version[code[:3]],
                           source[3], source[4], "counter", condition[5], "A", "B"]
                    self.scope.append(row)
                    name = str(len(self.scope)) + ".txt"
                    proof = ("\t".join(row) + "\n" + json.dumps({
                        **extras, "observation": name,
                        "metrics": {"count": ["rows", 1], **measured(code), **{
                            k: [spec[0], spec[2]] for k, spec in fixed.get(condition[0], {}).items()
                        }}})).encode()
                    (self.root / name).write_bytes(proof)
                    self.rows.append(row + ["PASS", name, check.digest(proof)])
        self.capture = self.root / "capture.tsv"
        if not unit:
            self.seal()
        self.save(self.capture, [check.CAPTURE] + [r[:-3] + [r[-1]] for r in self.rows])
        self.recorded = check.digest(self.capture.read_bytes())
        self.freeze()

    def dump(self, path, data):
        path.write_text(json.dumps(data))
        return check.digest(path.read_bytes())

    def save(self, path, rows):
        path.write_text("".join("\t".join(row) + "\n" for row in rows), encoding="utf-8")

    def freeze(self):
        self.save(self.manifest, [check.EXPECTED] + self.scope)
        self.approved = check.digest(self.manifest.read_bytes())

    def refresh(self, unit, **updates):
        path = self.root / "baselines" / (unit + ".json")
        stamp = self.dump(path, {**json.loads(path.read_text()), **updates})
        self.version[unit] = stamp
        for row, actual in zip(self.scope, self.rows):
            if row[1][:3] == unit:
                row[5] = stamp
                file = self.root / actual[-2]
                body = file.read_bytes().split(b"\n", 1)[1]
                file.write_bytes("\t".join(row).encode() + b"\n" + body)
                actual[:12] = row
                actual[-1] = check.digest(file.read_bytes())

    def tickets(self, selected):
        dag = check.dependencies()
        receipts = {}
        hashes = {tuple(r[1:4]): r[-1] for r in self.rows}
        groups = check.unit_rows({tuple(r[1:4]): r for r in self.scope})
        for u in check.graphlib.TopologicalSorter(dag).static_order():
            if u in selected:
                rows = groups[u]
                receipts[u] = {
                    "unit": u, "status": "complete", "started_at": self.date,
                    "approved_by": "C", "approved_at": self.date,
                    "candidate": rows[0][4], "baseline": rows[0][5],
                    "scope": check.scope_hash(rows), "proofs": check.proof_hash(rows, hashes),
                    "parents": {k: check.fingerprint(receipts[k]) for k in dag[u]}}
        return receipts

    def seal(self):
        common = json.loads((self.root / "baselines/10b.json").read_text())["decisions"]["0008"]
        directory = self.root / "decisions"
        source = json.loads((directory / (common + ".json")).read_text())["source"]
        stamp = self.dump(directory / "draft", {
            "revision": "1", "status": "selected", "choice": "local", "reason": "example",
            "source": source, "common": common, "basis": self.tickets({"00a", "10a"}),
            "approved_at": self.date, "approved_by": "C"})
        (directory / "draft").replace(directory / (stamp + ".json"))
        for unit in ("10b", "10c"):
            self.refresh(unit, route=stamp)
        origins = self.root / "origins.tsv"
        keys = check.read_rows(origins.read_bytes(), check.EXPECTED)
        self.save(origins, [check.EXPECTED] + [r for r in self.scope if tuple(r[1:4]) in keys])
        prior = self.tickets(check.ancestors("06c"))
        impact = self.root / "impact.json"
        release = self.root / "release.json"
        ih = self.dump(impact, {**json.loads(impact.read_text()), "prior": prior})
        rh = self.dump(release, {**json.loads(release.read_text()), "impact": ih,
                                 "origins": check.digest(origins.read_bytes())})
        for u in self.conditions.keys() - prior.keys():
            self.refresh(u, release=rh, route=stamp)
        subset = check.ancestors("07a")
        self.completions = self.tickets(subset)
        self.through()
        self.verify(self.rows, None, True)
        if getattr(self, "save_checkpoint", False):
            shutil.copytree(self.root, self.root / "checkpoint", ignore=shutil.ignore_patterns(
                "checkpoint"), copy_function=shutil.copyfile)
        archive = self.root / "review35.json"
        shutil.copy(self.root / "review.json", archive)
        gate = self.dump(self.root / "gate.json", {
            "release": rh, "status": "passed", "approved_by": "C",
            "approved_at": self.date, "review": check.digest(archive.read_bytes())})
        self.scope, self.rows = self.full
        self.refresh("07a", gate=gate)
        self.completions = self.tickets(self.conditions)

    def through(self):
        subset = check.ancestors("07a")
        self.full = self.scope, self.rows
        self.scope = [r for r in self.scope if r[1][:3] in subset]
        self.rows = [r for r in self.rows if r[1][:3] in subset]
        self.freeze()
        self.recapture(self.rows)

    def verify(self, rows, unit="00a", through=False):
        self.save(self.results, [check.ACTUAL] + rows)
        details = {}
        if unit is None and hasattr(self, "completions"):
            units = {r[1][:3] for r in self.scope}
            selected = {u: r for u, r in self.completions.items() if u in units}
            details = {"snapshot": check.fingerprint(selected),
                       "stage": "through-06c" if through else "all",
                       "receipts": {k: r for k, r in selected.items() if check.integrated(k)}}

        rh = self.dump(self.root / "review.json", {**details,
            "scope": self.approved, "results": check.digest(self.results.read_bytes()),
            "capture": self.recorded, "inherit": self.ih,
            "decisions": [{"key": row[1:4], "reviewer": "B", "approved_at": self.date,
                           "reason": "observed", "decision": "PASS"} for row in self.scope]})
        return check._technical(self.conditions, self.manifest, self.approved, self.results, unit,
                              self.capture, self.recorded, self.inherit, self.ih, rh, through)

    def carry(self, unit="00a"):
        directory = self.root / "v7" / unit
        directory.mkdir(parents=True)
        self.prior = directory / "baselines" / (unit + ".json")
        self.prior.parent.mkdir()
        old = json.loads((self.root / "baselines" / (unit + ".json")).read_text())
        allowed = check.previous()
        old.update(sources=check.V7_SOURCES, registry=check.V7,
                   rules={k: v for k, v in old["rules"].items() if k in allowed})
        priorhash = self.dump(self.prior, old)
        rows = []
        for key, r in check.previous().items():
            if key[:3] != unit:
                continue
            for env in check.ENVS:
                for case in ("1", "2"):
                    row = [check.V7, key, env, case, "a"*40, priorhash, r[3], r[4],
                           "counter", r[5], "A", "B"]
                    name = str(len(rows)) + ".txt"
                    proof = ("\t".join(row) + "\n" + json.dumps({
                        "observation": name, "metrics": {"count": ["rows", 1]}})).encode()
                    (directory / name).write_bytes(proof)
                    rows.append(row + ["PASS", name, check.digest(proof)])
        self.save(directory / "scope.tsv", [check.EXPECTED] + [r[:-3] for r in rows])
        self.save(directory / "capture.tsv",
                  [check.CAPTURE] + [r[:-3] + [r[-1]] for r in rows])
        self.save(directory / "results.tsv", [check.ACTUAL] + rows)
        (directory / "verification.txt").write_text(
            f"Evidence checks OK {unit} {len(rows)}\n"
            "Plan v7 OK: 11 stages, 42 units, 1806 IDs, 3612 slots, depth 22. No sign-off.\n")
        self.item = {f.stem: check.digest(f.read_bytes()) for f in directory.iterdir()
                     if f.is_file() and not f.stem.isdigit()}
        self.item["baseline"] = priorhash
        self.item["review"] = self.dump(directory / "review.json", {
            **{k: self.item[k] for k in ("scope", "results", "capture")}, "inherit": None,
            "decisions": [{"key": r[1:4], "reviewer": "B", "approved_at": self.date,
                           "reason": "observed", "decision": "PASS"} for r in rows]})
        self.item["receipt"] = self.dump(directory / "receipt.json", {
            **self.item, "checker": check.V7_CHECKER, "unit": unit, "registry": check.V7,
            "reviewer": "D", "approved_at": self.date, "status": "verified"})
        self.item.update(ids=[unit + "-001"], reviewer="B", approved_at=self.date,
                         decision="unchanged", reason="same inputs")
        self.inherit = self.root / "inherit.json"
        self.mapping = {"scope": self.approved, "units": {unit: self.item}}
        self.ih = self.dump(self.inherit, self.mapping)
        self.recapture(self.rows[4:])

    def recapture(self, rows):
        self.save(self.capture, [check.CAPTURE] + [r[:-3] + [r[-1]] for r in rows])
        self.recorded = check.digest(self.capture.read_bytes())

    def test_prior_binding_and_renewal(self):
        self.make_bundle(None)
        unit = "04d"
        original = json.loads((self.root / "baselines/04d.json").read_text())
        original["rules"]["04d-001"]["count"][2] += 1
        self.refresh(unit, rules=original["rules"])
        self.freeze()
        with self.assertRaisesRegex(ValueError, "completion binding"):
            check._technical(self.conditions, self.manifest, self.approved)
        self.seal()
        self.freeze()
        self.recapture(self.rows)
        self.assertEqual(self.verify(self.rows, None), 4520)
        row = next(r for r in self.rows if r[1] == "04d-001")
        file = self.root / row[-2]
        file.write_bytes(file.read_bytes() + b"\n")
        row[-1] = check.digest(file.read_bytes())
        self.recapture(self.rows)
        with self.assertRaisesRegex(ValueError, "completion proofs"):
            self.verify(self.rows, None)

    def test_original_order_and_later_aggregation(self):
        self.make_bundle(None)
        self.date = self.date.replace("08:", "10:")
        self.assertEqual(self.verify(self.rows, None), 4520)
        receipt = self.completions["08b"]
        receipt["approved_at"] = self.date
        self.completions["08c"]["parents"]["08b"] = check.fingerprint(receipt)
        with self.assertRaisesRegex(ValueError, "dependency order 08c"):
            self.verify(self.rows, None)
        receipt["approved_at"] = self.date.replace("10:", "08:")
        with self.assertRaisesRegex(ValueError, "dependency order 08c"):
            self.verify(self.rows, None)

    def change_release(self, **changes):
        path = self.root / "release.json"
        stamp = self.dump(path, {**json.loads(path.read_text()), **changes})
        for u in {r[1][:3] for r in self.scope if check.integrated(r[1][:3])}:
            self.refresh(u, release=stamp)
        self.freeze()

    def test_original_approver_and_impact_time(self):
        self.make_bundle("06c")
        path = self.root / "impact.json"
        initial = path.read_bytes()
        for change, problem in (({"approved_by": "A"}, "origin approver"),
                                ({"approved_at": self.date.replace("08:", "09:")}, "after impact")):
            data = json.loads(initial)
            data["prior"]["05c"].update(change)
            self.change_release(impact=self.dump(path, data))
            with self.assertRaisesRegex(ValueError, problem):
                check._technical(self.conditions, self.manifest, self.approved, unit="06c")

    def test_roster_includes_future_and_original_owners(self):
        self.make_bundle("06c")
        for approver, problem in (("D", "independent approval"), ("A", "release owner")):
            self.change_release(owners=["A", "D"], approved_by=approver)
            with self.assertRaisesRegex(ValueError, problem):
                check._technical(self.conditions, self.manifest, self.approved, unit="06c")
        self.change_release(owners=["A", "D"], approved_by="E")
        self.assertEqual(check._technical(self.conditions, self.manifest, self.approved,
                                        unit="06c"), len(self.scope))

    def test_gate_and_checkpoint_time(self):
        self.make_bundle("07a")
        path = self.root / "gate.json"
        gate = json.loads(path.read_text())
        gate["approved_at"] = self.date.replace("08:", "09:")
        self.refresh("07a", gate=self.dump(path, gate))
        self.freeze()
        with self.assertRaisesRegex(ValueError, "07a gate"):
            check._technical(self.conditions, self.manifest, self.approved, unit="07a")
        path.unlink()
        with self.assertRaises(OSError):
            check._technical(self.conditions, self.manifest, self.approved, unit="07a")

    def test_single_gate_requires_complete_review(self):
        self.make_bundle("07a")
        self.assertEqual(self.verify(self.rows, "07a"), len(self.scope))
        archive = self.root / "review35.json"
        original = archive.read_bytes()
        gate = self.root / "gate.json"
        for problem in ("35 review order", "06c incomplete", "digest"):
            review = json.loads(original)
            if problem == "35 review order":
                review["decisions"][0]["approved_at"] = self.date.replace("08:", "09:")
            elif problem == "06c incomplete":
                review["receipts"]["06c"]["status"] = "pending"
                prior = json.loads((self.root / "impact.json").read_text())["prior"]
                review["snapshot"] = check.fingerprint({**prior, **review["receipts"]})
            else:
                review["decisions"].pop()
            stamp = self.dump(archive, review)
            self.refresh("07a", gate=self.dump(gate, {**json.loads(gate.read_text()),
                                                     "review": stamp}))
            self.freeze()
            with self.assertRaisesRegex(ValueError, problem):
                check._technical(self.conditions, self.manifest, self.approved, unit="07a")

    def test_combined_format(self):
        for data in (b"row", b"row\n\n", b"row\r\n", b"a\vb\n", "a\u2028b\n".encode()):
            with self.assertRaisesRegex(ValueError, "combined TSV"):
                check.canonical_tsv(data)
        check.canonical_tsv(b"row\n")

    def test_checkpoint_wrong_results(self):
        self.make_bundle(None)
        path = self.root / "review35.json"
        stamp = self.dump(path, {**json.loads(path.read_text()), "results": "0"*64})
        path = self.root / "gate.json"
        gate = self.dump(path, {**json.loads(path.read_text()), "review": stamp})
        self.refresh("07a", gate=gate)
        self.completions = self.tickets(self.conditions)
        self.freeze()
        self.recapture(self.rows)
        with self.assertRaisesRegex(ValueError, "35 results"):
            self.verify(self.rows, None)

    def test_resource_both_checkpoints(self):
        self.make_bundle(None, ("small", "large"))
        self.assertEqual(self.verify(self.rows, None), 9040)
        for through in (False, True):
            if through:
                self.through()
                self.assertEqual(len({r[1][:3] for r in self.scope}), 35)
                self.assertEqual(self.verify(self.rows, None, True), len(self.scope))
            for code in ("01c-005", "09c-103"):
                index = next(i for i, r in enumerate(self.scope)
                             if r[1:4] == [code, "Native", "large:1"])
                row = self.scope.pop(index)
                self.freeze()
                with self.assertRaisesRegex(ValueError, "resource coverage"):
                    check._technical(self.conditions, self.manifest, self.approved, through=through)
                self.scope.insert(index, row)

    def test_decision_separate_and_mixed_revisions(self):
        self.make_bundle(None)
        path = self.root / "baselines/05c.json"
        doc = json.loads(path.read_text())
        key = "0004"
        archive = self.root / "decisions"
        item = json.loads((archive / (doc["decisions"][key] + ".json")).read_text())
        stamp = self.dump(archive / "draft", {**item, "revision": "2"})
        (archive / "draft").rename(archive / (stamp + ".json"))
        self.assertEqual(self.verify(self.rows, None), 4520)
        doc["decisions"][key] = stamp
        other = json.loads((self.root / "baselines/06c.json").read_text())
        with self.assertRaisesRegex(ValueError, "ADR version"):
            check.check_decision_docs(self.root, {}, {"05c": doc, "06c": other})
        for field, value in (("status", "expired"), ("source", "f"*64),
                             ("units", item["units"]*2)):
            stamp = self.dump(archive / "draft", {**item, field: value})
            (archive / "draft").rename(archive / (stamp + ".json"))
            doc["decisions"][key] = stamp
            with self.assertRaisesRegex(ValueError, "ADR approval"):
                check.check_decision_docs(self.root, {}, {"05c": doc})

    def test_named_wait_bounds(self):
        for code in ("09c-028", "09c-029"):
            self.assertEqual(check.policy_table("limits")[code],
                             "scheduled ms le,accept_to_commit ms le")

    def test_route_selection_and_time(self):
        self.make_bundle("10b")
        self.assertEqual(self.verify(self.rows, "10b"), len(self.scope))
        path = self.root / "baselines/10b.json"
        doc = json.loads(path.read_text())
        directory = self.root / "decisions"
        item = json.loads((directory / (doc["route"] + ".json")).read_text())
        without = {k: v for k, v in doc.items() if k != "route"}
        with self.assertRaisesRegex(ValueError, "route scope"):
            check.check_decision_docs(self.root, {}, {"10b": without})
        for change, error in (({"status": "pending"}, "route approval"),
                              ({"common": "a"*64}, "route approval"),
                              ({"approved_at": self.date.replace("08:", "09:")}, "route order"),
                              ({"approved_at": self.date.replace("08:", "07:")}, "after impact")):
            stamp = self.dump(directory / "draft", {**item, **change})
            (directory / "draft").rename(directory / (stamp + ".json"))
            self.refresh("10b", route=stamp)
            self.freeze()
            with self.assertRaisesRegex(ValueError, error):
                check._technical(self.conditions, self.manifest, self.approved, unit="10b")

    def test_route_basis_and_approval_separation(self):
        self.make_bundle(None)
        expected = check.read_rows(self.manifest.read_bytes(), check.EXPECTED)
        meta = check.baselines(expected, self.root)
        check.release_checks(self.root, expected, meta, self.conditions)
        # C approved the ADRs. Even a future assignment or an uninvolved survey conflicts.
        owners = meta["06c"]["_verified_release"]["owners"]
        owners.append("C")
        with self.assertRaisesRegex(ValueError, "ADR approval"):
            check.check_decision_docs(self.root, expected, meta)
        owners.pop()
        row = next(r for r in self.scope if r[1].startswith("00d"))
        with self.assertRaisesRegex(ValueError, "ADR approval"):
            check.check_decision_docs(self.root, {"survey": row[:10] + ["C", "B"]}, meta)
        self.assertEqual(set(meta["02d"]["decisions"]), {"0004", "0005", "0006"})
        meta["02d"]["decisions"].pop("0006")
        with self.assertRaisesRegex(ValueError, "ADR scope 02d"):
            check.check_decision_docs(self.root, expected, meta)
        meta["02d"]["decisions"]["0006"] = meta["05a"]["decisions"]["0006"]
        meta["06c"]["_impact"]["prior"]["10a"]["proofs"] = "f"*64
        with self.assertRaisesRegex(ValueError, "route completion"):
            check.check_decision_docs(self.root, expected, meta)

    def test_trial_specific_bounds_and_actual_config(self):
        self.make_bundle(None, additional=("01c-005",))
        doc = json.loads((self.root / "baselines/01c.json").read_text())
        code = "01c-005"
        keys = [tuple(r[1:4]) for r in self.scope if r[1].startswith("01c")]
        record = {"observation": "sample", "metrics": {"count": ["rows", 1],
                                                       "duration": ["ms", 150]}}
        rules = [check.effective(doc, (code, env, "small:1")) for env in check.ENVS]
        with self.assertRaisesRegex(ValueError, "threshold"):
            check.measurements(record, rules[0])
        check.measurements(record, rules[1])
        record["metrics"]["duration"][1] = sorted([80, 90, 95, 110, 120])[2]
        check.measurements(record, rules[0])
        cases = doc["limits"][code]["Native"]
        cases["small:2"] = cases["small:1"]
        with self.assertRaisesRegex(ValueError, "trial limits"):
            check.check_limits(doc, keys, False)
        del cases["small:1"]
        with self.assertRaisesRegex(ValueError, "trial limits"):
            check.check_limits(doc, keys)
        row = next(r for r in self.rows if r[1] == code)
        path = self.root / row[-2]
        path.write_bytes(path.read_bytes().replace(b"c"*64, b"f"*64))
        row[-1] = check.digest(path.read_bytes())
        self.recapture(self.rows)
        with self.assertRaisesRegex(ValueError, "resource config"):
            self.verify(self.rows, None)

    def test_replay_keeps_original_trial_limit(self):
        self.make_bundle("06c", additional=("01c-005",))
        row = next(r for r in self.rows if r[1] == "06c-257")
        path = self.root / row[-2]
        header, body = path.read_bytes().split(b"\n", 1)
        data = json.loads(body)
        data["replay"]["metrics"]["duration"][1] = 150
        path.write_bytes(header + b"\n" + json.dumps(data).encode())
        row[-1] = check.digest(path.read_bytes())
        self.recapture(self.rows)
        with self.assertRaisesRegex(ValueError, "threshold duration"):
            self.verify(self.rows, "06c")


    def test_partial_carry(self):
        self.carry()
        self.assertEqual(self.verify(self.rows[4:]), len(self.rows))
        with self.assertRaisesRegex(ValueError, "capture coverage"):
            self.recapture(self.rows)
            self.verify(self.rows)

    def test_mandatory_retest(self):
        self.make_bundle("02a")
        self.carry("02a")
        self.item["ids"] = ["02a-007"]
        self.ih = self.dump(self.inherit, self.mapping)
        with self.assertRaisesRegex(ValueError, "retest required"):
            self.verify(self.rows[4:], "02a")

    def test_old_proof_unchanged(self):
        self.carry()
        f = self.prior.parent.parent / "0.txt"
        f.write_bytes(f.read_bytes().replace(check.V7.encode(), check.LOCK.encode()))
        with self.assertRaisesRegex(ValueError, "record"):
            self.verify(self.rows[4:])

    def test_legacy_approval(self):
        self.carry()
        self.ih = None
        with self.assertRaisesRegex(ValueError, "digest"):
            self.verify(self.rows[4:])
        self.item["reviewer"] = "A"
        self.ih = self.dump(self.inherit, self.mapping)
        with self.assertRaisesRegex(ValueError, "metadata"):
            self.verify(self.rows[4:])

    def test_legacy_missing_env_or_case(self):
        self.carry()
        self.scope[2][3] = "3"
        self.freeze()
        self.mapping["scope"] = self.approved
        self.ih = self.dump(self.inherit, self.mapping)
        with self.assertRaisesRegex(ValueError, "legacy cases"):
            self.verify(self.rows[4:])

    def test_context_and_limit(self):
        self.carry()
        path = self.root / "baselines/00a.json"
        original = path.read_bytes()
        for key in ("dependencies", "sampling", "requirements", "rules"):
            value = json.loads((self.root / "baselines/00a.json").read_text())
            if key == "rules":
                value["rules"]["00a-001"]["count"][2] = 10
            else:
                value["context"][key] = "b"*64
            stamp = self.dump(path, value)
            for row in self.scope:
                row[5] = stamp
            self.freeze()
            self.mapping["scope"] = self.approved
            self.ih = self.dump(self.inherit, self.mapping)
            with self.assertRaisesRegex(ValueError, "legacy (context|threshold)"):
                self.verify(self.rows[4:])

            path.write_bytes(original)

    def test_measurement(self):
        record = self.root / "1.txt"
        original = record.read_bytes()
        for bad in [b'["rows", 2]', b'["ms", 1]', b'["rows", true]']:
            record.write_bytes(original.replace(b'["rows", 1]', bad))
            self.rows[0][-1] = check.digest(record.read_bytes())
            self.recapture(self.rows)
            with self.assertRaisesRegex(ValueError, "threshold"):
                self.verify(self.rows)

    def test_candidate_and_baseline(self):
        for col, bad in [(4, "b"*40), (5, "trial-v1")]:
            old = self.scope[2][col]
            self.scope[2][col] = bad
            self.freeze()
            with self.assertRaisesRegex(ValueError, "version"):
                check._technical(self.conditions, self.manifest, self.approved, unit="00a")
            self.scope[2][col] = old

    def test_mixed_integration(self):
        self.make_bundle(None)
        path = self.root / "baselines/07c.json"
        value = json.loads(path.read_text())
        value["candidate"] = "b"*40
        stamp = self.dump(path, value)
        for row in self.scope:
            if row[1].startswith("07c"):
                row[4:6] = [value["candidate"], stamp]
        self.freeze()
        with self.assertRaisesRegex(ValueError, "integrated candidate"):
            check._technical(self.conditions, self.manifest, self.approved)

    def test_independent_review(self):
        self.verify(self.rows)
        path = self.root / "review.json"
        record = json.loads(path.read_text())
        record["decisions"][0]["reviewer"] = "A"
        with self.assertRaisesRegex(ValueError, "independent review"):
            check._technical(self.conditions, self.manifest, self.approved, self.results, "00a",
                           self.capture, self.recorded, review_hash=self.dump(path, record))


    def test_legacy_wrong_unit_version_type(self):
        self.carry()
        for key, bad in [("unit", "01c"), ("candidate", "b"*40), ("registry", check.LOCK),
                         ("rules", {"00a-001": {"count": ["rows", "le", True]}})]:
            old = json.loads(self.prior.read_text())
            self.item["baseline"] = self.dump(self.prior, {**old, key: bad})
            self.ih = self.dump(self.inherit, self.mapping)
            with self.assertRaisesRegex(ValueError, "prior baseline|metric"):
                self.verify(self.rows[4:])
            self.dump(self.prior, old)

    def test_required_metrics(self):
        self.make_bundle("06c")
        path = self.root / "baselines/06c.json"
        meta = json.loads(path.read_text())
        meta["rules"]["06c-007"] = {}
        stamp = self.dump(path, meta)
        for row in self.scope:
            row[5] = stamp
        self.freeze()
        with self.assertRaisesRegex(ValueError, "required metric"):
            check._technical(self.conditions, self.manifest, self.approved, unit="06c")

    def test_teardown_and_negative_controls(self):
        fixed = check.mandatory()
        for code, duration, status in [("06c-072", 300000, 1), ("10c-092", 301000, 0),
                                        ("06c-074", 400000, 0)]:
            metrics = {"teardown": ["ms", duration], "accepted": ["flag", status]}
            record = {"observation": "sample", "metrics": metrics}
            check.measurements(record, fixed[code])
            metrics["accepted"][1] = 1 - status
            with self.assertRaisesRegex(ValueError, "threshold"):
                check.measurements(record, fixed[code])
        for duration in [-1, 400000]:
            with self.assertRaisesRegex(ValueError, "threshold"):
                check.measurements({"observation": "bad", "metrics": {
                    "remaining": ["count", 0], "stop": ["ms", 50],
                    "teardown": ["ms", duration]}}, fixed["06c-007"])

    def test_approval_order(self):
        self.carry()
        self.item["approved_at"] = "2026-12-28T10:00:00+09:00"
        self.ih = self.dump(self.inherit, self.mapping)
        with self.assertRaisesRegex(ValueError, "review order"):
            self.verify(self.rows[4:])
        self.item["approved_at"] = "2026-12-28T07:00:00+09:00"
        self.ih = self.dump(self.inherit, self.mapping)
        with self.assertRaisesRegex(ValueError, "inheritance order"):
            self.verify(self.rows[4:])

    def test_partial_same_id(self):
        self.carry()
        for i in (1, 3):
            row = self.scope[i]
            row[6] = "revised case 2"
            path = self.root / self.rows[i][-2]
            path.write_bytes("\t".join(row).encode() + b"\n" + path.read_bytes().split(b"\n", 1)[1])
            self.rows[i] = row + ["PASS", path.name, check.digest(path.read_bytes())]
        self.freeze()
        self.mapping["scope"] = self.approved
        self.item["cases"] = {"00a-001": ["1"]}
        self.ih = self.dump(self.inherit, self.mapping)
        fresh = [r for i, r in enumerate(self.rows) if i not in (0, 2)]
        self.recapture(fresh)
        self.assertEqual(self.verify(fresh), len(self.scope))
        with self.assertRaisesRegex(ValueError, "missing or extra results"):
            self.verify(fresh[1:])
        self.item["cases"] = {"00a-001": ["2"]}
        self.ih = self.dump(self.inherit, self.mapping)
        with self.assertRaisesRegex(ValueError, "legacy metadata"):
            self.verify(fresh)

    def test_legacy_receipt(self):
        self.carry()
        receipt = self.prior.parent.parent / "receipt.json"
        for field in ("checker", "scope", "capture", "results", "baseline", "verification", "review"):
            old = json.loads(receipt.read_text())
            self.item["receipt"] = self.dump(receipt, {**old, field: "f"*64})
            self.ih = self.dump(self.inherit, self.mapping)
            with self.assertRaisesRegex(ValueError, "legacy receipt"):
                self.verify(self.rows[4:])
            self.dump(receipt, old)

    def test_extra_units(self):
        for unit in ("rows", "us", "min"):
            with self.assertRaisesRegex(ValueError, "threshold"):
                check.measurements({"observation": "x", "metrics": {"n": [unit, -1]}},
                                   {"n": [unit, "le", 1]})
        check.measurements({"observation": "x", "metrics": {"n": ["signed:delta", -1]}},
                           {"n": ["signed:delta", "le", 0]})

    def test_key_shape(self):
        self.verify(self.rows)
        path = self.root / "review.json"
        record = json.loads(path.read_text())
        for invalid in ({"00a-001": None, "Native": None, "1": None},
                        ["00a-001", "Native", 1], ["00a-001", "Native"]):
            record["decisions"][0]["key"] = invalid
            with self.assertRaisesRegex(ValueError, "review key"):
                check._technical(self.conditions, self.manifest, self.approved, self.results, "00a",
                               self.capture, self.recorded, review_hash=self.dump(path, record))

    def test_final_execution(self):
        self.make_bundle("06c")
        self.assertEqual(self.verify(self.rows, "06c"), len(self.rows))
        row = next(r for r in self.rows if r[1] in check.retests())
        path = self.root / row[-2]
        header, data = path.read_bytes().split(b"\n", 1)
        for key, bad in [("budget", "local"), ("ledger", row[2] + "-local"),
                         ("guard_active", False), ("candidate", "b"*40),
                         ("source", row[1:4]), ("environment", check.ENVS[1]),
                         ("artifacts", self.artifacts[check.ENVS[1]]),
                         ("artifacts", {**self.artifacts[row[2]], "config": "f"*64}),
                         ("artifacts", {**self.artifacts[row[2]], "guard": "a"*64}),
                         ("key", ["05c-001", row[2], row[3]])]:
            with self.subTest(key=key):
                body = json.loads(data)
                body["execution"][key] = bad
                path.write_bytes(header + b"\n" + json.dumps(body).encode())
                row[-1] = check.digest(path.read_bytes())
                self.recapture(self.rows)
                with self.assertRaisesRegex(ValueError, "execution|retest source"):
                    self.verify(self.rows, "06c")

    def test_mandatory_final_cases(self):
        self.make_bundle("06c")
        row = next(r for r in self.scope if r[1] in check.retests())
        for field in (3, 6, 7, 8):
            old = row[field]
            row[field] = "small:changed"
            self.freeze()
            with self.assertRaisesRegex(ValueError, "retest cases|retest input"):
                check._technical(self.conditions, self.manifest, self.approved, unit="06c")
            row[field] = old
        self.scope.remove(row)
        self.freeze()
        with self.assertRaisesRegex(ValueError, "manifest coverage"):
            check._technical(self.conditions, self.manifest, self.approved, unit="06c")

    def test_final_baseline(self):
        self.make_bundle("06c")
        path = self.root / "baselines/06c.json"
        meta = json.loads(path.read_text())
        meta["rules"]["06c-100"]["count"][2] += 1
        stamp = self.dump(path, meta)
        for row in self.scope:
            row[5] = stamp
        self.freeze()
        with self.assertRaisesRegex(ValueError, "retest thresholds"):
            check._technical(self.conditions, self.manifest, self.approved, unit="06c")

    def test_origin_and_release(self):
        self.make_bundle(None)
        for filename in ("release.json", "origins.tsv", "impact.json"):
            path = self.root / filename
            original = path.read_bytes()
            path.write_bytes(original + b"\n")
            with self.assertRaisesRegex(ValueError, "digest"):
                check._technical(self.conditions, self.manifest, self.approved)
            path.write_bytes(original)
        row = next(r for r in self.scope if r[1] in check.retests().values())
        row[6] = "changed"
        self.freeze()
        with self.assertRaisesRegex(ValueError, "origin version"):
            check._technical(self.conditions, self.manifest, self.approved)

    def test_standalone_later(self):
        self.make_bundle("07c", ("small", "large"))
        self.assertEqual(self.verify(self.rows, "07c"), len(self.rows))


    def test_all_profiles_required(self):
        self.make_bundle("06c", ("small", "large"))
        self.assertEqual(self.verify(self.rows, "06c"), len(self.rows))
        self.scope.remove(next(r for r in self.scope if r[1] == "06c-100" and r[3] == "large:1"))
        self.freeze()
        with self.assertRaisesRegex(ValueError, "profile coverage"):
            check._technical(self.conditions, self.manifest, self.approved, unit="06c")

    def test_unselected_old_measurement(self):
        self.carry()
        directory = self.prior.parent.parent
        path = directory / "4.txt"
        old = check.digest(path.read_bytes())
        path.write_bytes(path.read_bytes().replace(b'["rows", 1]', b'["rows", 99]'))
        for key in ("capture", "results"):
            table = directory / (key + ".tsv")
            table.write_text(table.read_text().replace(old, check.digest(path.read_bytes())))
            self.item[key] = check.digest(table.read_bytes())
        for key in ("review", "receipt"):
            path = directory / (key + ".json")
            record = json.loads(path.read_text())
            record.update({k: self.item[k] for k in record if k in self.item})
            self.item[key] = self.dump(path, record)
        self.ih = self.dump(self.inherit, self.mapping)
        with self.assertRaisesRegex(ValueError, "threshold"):
            self.verify(self.rows[4:])

    def test_standalone_prerequisites(self):
        self.make_bundle("07c", ("small", "large"))
        release_path = self.root / "release.json"
        release = json.loads(release_path.read_text())
        original = self.root / "baselines/05c.json"
        parent = json.loads(original.read_text())
        origins = self.root / "origins.tsv"
        before = origins.read_bytes()
        path = self.root / "baselines/07c.json"
        meta = json.loads(path.read_text())
        for field in ("rules", "context", "origins", "configs", "missing profile", "impact"):
            bad = json.loads(json.dumps(release))
            if field in ("rules", "context"):
                stamp = self.dump(original, {**parent, field: {}})
                origins.write_bytes(before.replace(self.version["05c"].encode(), stamp.encode()))
                bad["origins"] = check.digest(origins.read_bytes())
            elif field == "origins":
                bad["origins"] = "a"*64
            elif field == "missing profile":
                origins.write_bytes(b"".join(line for line in before.splitlines(keepends=True)
                                             if b"05c-090\tNative\tlarge:1" not in line))
                bad["origins"] = check.digest(origins.read_bytes())
            elif field == "impact":
                bad["impact"] = self.dump(self.root / "impact.json", {"07c": "missing"})
            else:
                del bad["environments"][check.ENVS[0]]["configs"]["large"]
            meta["release"] = self.dump(release_path, bad)
            version = self.dump(path, meta)
            for row in self.scope:
                row[5] = version
            self.freeze()
            with self.subTest(field=field), self.assertRaisesRegex(
                    ValueError, "origin rules|context|digest|trial profile|impact report|origin coverage"):
                check._technical(self.conditions, self.manifest, self.approved, unit="07c")
            origins.write_bytes(before)
            self.dump(original, parent)

    def test_impact_replays(self):
        self.make_bundle(None, additional=("01c-001", "02a-007", "04d-001"))
        self.assertEqual(self.verify(self.rows, None), 4524)
        row = next(r for r in self.rows if r[1] == "06c-257")
        path = self.root / row[-2]
        header, data = path.read_bytes().split(b"\n", 1)
        for key, problem in (("candidate", "execution"), ("count", "threshold"),
                             ("source", "impact source")):
            body = json.loads(data)
            if key == "count":
                body["replay"]["metrics"][key][1] = 2
            else:
                body["execution"][key] = "b"*40
            path.write_bytes(header + b"\n" + json.dumps(body).encode())
            row[-1] = check.digest(path.read_bytes())
            self.recapture(self.rows)
            with self.assertRaisesRegex(ValueError, problem):
                self.verify(self.rows, None)
        self.scope.remove(row[:-3])
        self.freeze()
        with self.assertRaisesRegex(ValueError, "impact cases"):
            check._technical(self.conditions, self.manifest, self.approved)

    def test_impact_decision(self):
        units = {k: {"mode": "integrated" if check.integrated(k) else "none",
                     "reason": "evidence", "ids": []} for k in self.conditions}
        mandatory = set(check.retests().values())
        for mode, ids in (("all", ["01c-001"]), ("selected", ["02a-001"]),
                          ("none", ["01c-001"]), ("selected", ["01c-001"]*2)):
            units["01c"].update(mode=mode, ids=ids)
            with self.assertRaisesRegex(ValueError, "impact"):
                check.impact_ids({"units": units}, self.conditions, mandatory)
        codes = {row[0] for row in self.conditions["01c"]}
        units["01c"].update(mode="all", ids=list(codes))
        self.assertEqual(check.impact_ids({"units": units}, self.conditions, mandatory), codes)

    def test_local_ledger(self):
        self.make_bundle("07c")
        row = self.rows[0]
        path = self.root / row[-2]
        header, data = path.read_bytes().split(b"\n", 1)
        body = json.loads(data)
        body["execution"].update(budget="observation", ledger=row[2] + "-obs")
        path.write_bytes(header + b"\n" + json.dumps(body).encode())
        row[-1] = check.digest(path.read_bytes())
        self.recapture(self.rows)
        with self.assertRaisesRegex(ValueError, "execution ledger"):
            self.verify(self.rows, "07c")

    def test_excluded_owner_and_source_profiles(self):
        self.make_bundle(None, ("small", "large"))
        check._technical(self.conditions, self.manifest, self.approved)
        path = self.root / "baselines/00a.json"
        meta = json.loads(path.read_text())
        version = self.dump(path, {**meta, "approved_by": "D"})
        for row in self.scope:
            if row[1].startswith("00a"):
                row[5] = version
        self.scope[0][10] = "C"
        self.freeze()
        with self.assertRaisesRegex(ValueError, "impact owner"):
            check._technical(self.conditions, self.manifest, self.approved)
        self.scope[0][10] = "A"
        self.scope.remove(next(r for r in self.scope if r[1] == "05c-001" and r[3] == "large:1"))
        self.freeze()
        with self.assertRaisesRegex(ValueError, "profile coverage"):
            check._technical(self.conditions, self.manifest, self.approved)

    def test_late_impact_requires_qualified_unit(self):
        self.make_bundle(None, additional=("01c-001",))
        check._technical(self.conditions, self.manifest, self.approved)
        for code in ("01c-001", "01c-002"):
            row = next(r for r in self.scope if r[1] == code)
            original = row[3]
            row[3] = "1"
            self.freeze()
            with self.assertRaisesRegex(ValueError, "trial profile"):
                check._technical(self.conditions, self.manifest, self.approved)
            row[3] = original
        self.freeze()
        self.assertEqual(self.verify(self.rows, None), 4520)

    def test_all_slots(self):
        self.make_bundle(None)
        self.assertEqual(self.verify(self.rows, None), 4520)

    def test_complete_unit_not_full_exit(self):
        self.assertEqual(self.verify(self.rows), len(self.scope))
        with self.assertRaises(ValueError):
            self.verify(self.rows, None)

    def test_absent_duplicate_extra(self):
        for rows in (self.rows[:-1], self.rows + self.rows[:1],
                     self.rows + [self.rows[0][:3] + ["3"] + self.rows[0][4:]]):
            with self.assertRaises(ValueError):
                self.verify(rows)

    def test_wrong_metadata(self):
        for field, value in [(0, "v5"), (2, "remote"), (4, "b"*40), (5, "expired"),
                             (11, "A"), (-3, "N/A"), (-3, "FAIL"), (-2, "../outside"),
                             (-1, "0"*64)]:
            with self.subTest(field=field):
                first = self.rows[0].copy()
                first[field] = value
                with self.assertRaises(ValueError):
                    self.verify([first] + self.rows[1:])

    def test_missing_file(self):
        (self.root / "1.txt").unlink()
        with self.assertRaises(ValueError):
            self.verify(self.rows)

    def test_reused_file(self):
        self.rows[2][-2:] = self.rows[0][-2:]
        with self.assertRaises(ValueError):
            self.verify(self.rows)

    def test_swap_proofs_and_update_results(self):
        a, b = self.rows[0], self.rows[2]
        a[-2:], b[-2:] = b[-2:], a[-2:]
        with self.assertRaisesRegex(ValueError, "capture mismatch"):
            self.verify(self.rows)
        self.save(self.capture, [check.CAPTURE] + [r[:-3] + [r[-1]] for r in self.rows])
        with self.assertRaisesRegex(ValueError, "capture digest"):
            self.verify(self.rows)

    def test_wrong_environment_in_captured_record(self):
        file = self.root / "1.txt"
        file.write_bytes(file.read_bytes().replace(b"Native", b"wrong"))
        self.rows[0][-1] = check.digest(file.read_bytes())
        self.save(self.capture, [check.CAPTURE] + [r[:-3] + [r[-1]] for r in self.rows])
        self.recorded = check.digest(self.capture.read_bytes())
        with self.assertRaisesRegex(ValueError, "record"):
            self.verify(self.rows)

    def test_scope_edit_and_missing_environment(self):
        self.scope = self.scope[:-2]
        self.save(self.manifest, [check.EXPECTED] + self.scope)
        with self.assertRaisesRegex(ValueError, "manifest digest"):
            self.verify(self.rows[:-2])
        self.freeze()
        with self.assertRaisesRegex(ValueError, "manifest coverage"):
            self.verify(self.rows[:-2])


if __name__ == "__main__":
    unittest.main()
