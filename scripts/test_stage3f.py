"""Offline mutations of the v6 templates and a synthetic evidence bundle."""
from pathlib import Path
import shutil
import tempfile
import unittest

import check_stage3f as check


class TestPlan(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        for folder in ("plans", "measurements"):
            src = Path("docs") / folder
            shutil.copytree(check.ROOT / src / "stage-3f", self.root / src / "stage-3f")
            for f in (check.ROOT / src).glob("stage-3f*.*"):
                shutil.copy(f, self.root / src)
        self.plan = self.root / "docs/plans/stage-3f/00.md"
        self.ticket = self.root / "docs/measurements/stage-3f/00.md"
        self.lock = self.root / "docs/measurements/stage-3f-v6.tsv"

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
        for condition in selected:
            for env in check.ENVS:
                for case in (["1", "2"] if unit else ["1"]):
                    row = [check.LOCK, condition[0], env, case, "a"*40, "trial-v1",
                           condition[3], condition[4], "counter", condition[5], "A", "B"]
                    self.scope.append(row)
                    name = str(len(self.scope)) + ".txt"
                    proof = ("\t".join(row) + "\nraw " + name).encode()
                    (self.root / name).write_bytes(proof)
                    self.rows.append(row + ["PASS", name, check.digest(proof)])
        self.capture = self.root / "capture.tsv"
        self.save(self.capture, [check.CAPTURE] + [r[:-3] + [r[-1]] for r in self.rows])
        self.recorded = check.digest(self.capture.read_bytes())
        self.freeze()

    def save(self, path, rows):
        path.write_text("".join("\t".join(row) + "\n" for row in rows), encoding="utf-8")

    def freeze(self):
        self.save(self.manifest, [check.EXPECTED] + self.scope)
        self.approved = check.digest(self.manifest.read_bytes())

    def verify(self, rows, unit="00a"):
        self.save(self.results, [check.ACTUAL] + rows)
        return check.evidence(self.conditions, self.manifest, self.approved, self.results, unit,
                              self.capture, self.recorded)

    def test_all_slots(self):
        self.make_bundle(None)
        self.assertEqual(self.verify(self.rows, None), 2726)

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
