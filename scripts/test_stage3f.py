"""Offline mutations of the v7 templates and a synthetic evidence bundle."""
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
        index = Path("docs/measurements/stage-3f-v7-sources.tsv")
        for name in [index] + [Path(r.split("\t")[0]) for r in
                               (check.ROOT / index).read_text().splitlines()]:
            (self.root / name.parent).mkdir(exist_ok=True, parents=True)
            shutil.copy(check.ROOT / name, self.root / name)
        self.plan = self.root / "docs/plans/stage-3f/00.md"
        self.ticket = self.root / "docs/measurements/stage-3f/00.md"
        self.lock = self.root / "docs/measurements/stage-3f-v7.tsv"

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

    def make_bundle(self, unit):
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
        for name in {r[0][:3] for r in selected}:
            self.version[name] = self.dump(folder / (name + ".json"), {
                "unit": name, "candidate": "a"*40, "registry": check.LOCK,
                "sources": check.SOURCES, "approved_by": "C", "approved_at": self.date,
                "context": {k: "a"*64 for k in ("requirements", "dependencies", "inputs",
                                                 "config", "toolchain", "sampling")},
                "rules": {r[0]: {"count": ["rows", "le", 1], **fixed.get(r[0], {})}
                          for r in self.conditions[name]}})
        for condition in selected:
            for env in check.ENVS:
                for case in (["1", "2"] if unit else ["1"]):
                    row = [check.LOCK, condition[0], env, case, "a"*40, self.version[condition[0][:3]],
                           condition[3], condition[4], "counter", condition[5], "A", "B"]
                    self.scope.append(row)
                    name = str(len(self.scope)) + ".txt"
                    proof = ("\t".join(row) + "\n" + json.dumps({
                        "observation": name,
                        "metrics": {"count": ["rows", 1], **{
                            k: [spec[0], spec[2]] for k, spec in fixed.get(condition[0], {}).items()
                        }}})).encode()
                    (self.root / name).write_bytes(proof)
                    self.rows.append(row + ["PASS", name, check.digest(proof)])
        self.capture = self.root / "capture.tsv"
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

    def verify(self, rows, unit="00a"):
        self.save(self.results, [check.ACTUAL] + rows)
        rh = self.dump(self.root / "review.json", {
            "scope": self.approved, "results": check.digest(self.results.read_bytes()),
            "capture": self.recorded, "inherit": self.ih,
            "decisions": [{"key": row[1:4], "reviewer": "B", "approved_at": self.date,
                           "reason": "observed", "decision": "PASS"} for row in self.scope]})
        return check.evidence(self.conditions, self.manifest, self.approved, self.results, unit,
                              self.capture, self.recorded, self.inherit, self.ih, rh)

    def carry(self, unit="00a"):
        directory = self.root / "v6" / unit
        directory.mkdir(parents=True)
        rows = []
        for key, r in check.previous().items():
            if key[:3] != unit:
                continue
            for env in check.ENVS:
                for case in ("1", "2"):
                    row = [check.V6, key, env, case, "a"*40, "trial-v1", r[3], r[4],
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
            f"File correspondence only {unit} {len(rows)}\n"
            "Plan v6 OK: 11 stages, 42 units, 1363 IDs, 2726 slots, depth 22. No sign-off.\n")
        self.prior = directory / "baseline.json"
        old = json.loads((self.root / "baselines" / (unit + ".json")).read_text())
        self.dump(self.prior, {"unit": unit, "candidate": "a"*40, "registry": check.V6,
                               "version": "trial-v1", "approved_by": "C",
                               "approved_at": self.date, "context": old["context"],
                               "rules": {r[1]: old["rules"][r[1]] for r in rows}})
        self.item = {f.stem: check.digest(f.read_bytes()) for f in directory.iterdir()
                     if not f.stem.isdigit()}
        self.item["receipt"] = self.dump(directory / "receipt.json", {
            **self.item, "checker": check.V6_CHECKER, "unit": unit, "registry": check.V6,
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

    def test_partial_carry(self):
        self.carry()
        self.assertEqual(self.verify(self.rows[4:]), len(self.rows))
        with self.assertRaisesRegex(ValueError, "capture coverage"):
            self.recapture(self.rows)
            self.verify(self.rows)

    def test_mandatory_retest(self):
        self.make_bundle("02a")
        self.carry("02a")
        self.item["ids"] = ["02a-006"]
        self.ih = self.dump(self.inherit, self.mapping)
        with self.assertRaisesRegex(ValueError, "retest required"):
            self.verify(self.rows[4:], "02a")

    def test_old_proof_unchanged(self):
        self.carry()
        f = self.prior.parent / "0.txt"
        f.write_bytes(f.read_bytes().replace(check.V6.encode(), check.LOCK.encode()))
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
        for key in ("dependencies", "sampling", "requirements", "rules"):
            value = json.loads((self.root / "baselines/00a.json").read_text())
            value.update(version="trial-v1", registry=check.V6)
            if key == "rules":
                value["rules"]["00a-001"]["count"][2] = 10
            else:
                value["context"][key] = "b"*64
            self.item["baseline"] = self.dump(self.prior, value)
            self.ih = self.dump(self.inherit, self.mapping)
            with self.assertRaisesRegex(ValueError, "legacy (context|threshold)"):
                self.verify(self.rows[4:])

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
                check.evidence(self.conditions, self.manifest, self.approved, unit="00a")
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
            check.evidence(self.conditions, self.manifest, self.approved)

    def test_independent_review(self):
        self.verify(self.rows)
        path = self.root / "review.json"
        record = json.loads(path.read_text())
        record["decisions"][0]["reviewer"] = "A"
        with self.assertRaisesRegex(ValueError, "independent review"):
            check.evidence(self.conditions, self.manifest, self.approved, self.results, "00a",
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
            check.evidence(self.conditions, self.manifest, self.approved, unit="06c")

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
        receipt = self.prior.parent / "receipt.json"
        for field in ("checker", "scope", "capture", "results", "baseline", "verification"):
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
                check.evidence(self.conditions, self.manifest, self.approved, self.results, "00a",
                               self.capture, self.recorded, review_hash=self.dump(path, record))

    def test_all_slots(self):
        self.make_bundle(None)
        self.assertEqual(self.verify(self.rows, None), 3612)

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
