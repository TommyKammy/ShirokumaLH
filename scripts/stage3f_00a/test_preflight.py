"""Local controls for the 00a rehearsal. Synthetic decisions never leave temporary storage."""
from copy import deepcopy
from datetime import datetime
import json
from pathlib import Path
import tempfile
import unittest

import draft
import handoff
import rehearse as r
from rehearse import check


def simulate(record, expected):
    # Fixture contract only. No authorization file, clock adjustment or collection action.
    for key in ("B-0", "conditions", "standards", "versions", "limits", "scope", "consent"):
        r.require(record.get(key) == expected[key], key)
    r.require(record["owner"] != record["reviewer"], "independence")
    for name in ("reviewed", "confirmed"):
        at = datetime.fromisoformat(record[name])
        r.require(at.tzinfo and at < datetime.fromisoformat(expected["start"]), name)


class Preflight(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.scope, cls.baseline, cls.context = draft.draft()
        cls.expected = {
            "B-0": cls.context["dependencies"]["local_acceptance"],
            "conditions": check.LOCK, "standards": check.fingerprint(cls.baseline["rules"]),
            "versions": [r.PLAN, r.BASE, check.SOURCES, cls.baseline["context"]["toolchain"]],
            "limits": {env: "simulated" for env in check.ENVS},
            "scope": check.digest(cls.scope.encode()), "consent": "simulated-only",
            "owner": "fixture-A", "reviewer": "fixture-B",
            "confirmed": "2000-01-01T00:02:00Z".replace("Z", "+00:00"),
            "reviewed": "2000-01-01T00:01:00+00:00", "start": "2000-01-01T00:03:00+00:00",
        }

    def test_draft_integrity(self):
        files = draft.package()
        stamp = check.digest(files["SHA256SUMS"])
        self.assertEqual(self.baseline["context"],
                         {k: check.fingerprint(v) for k, v in self.context.items()})
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            for name, data in files.items():
                (root / name).write_bytes(data)
            draft.verify_package(root, files, stamp)
            with self.assertRaisesRegex(ValueError, "package version"):
                draft.verify_package(root, files, "0"*64)
            for name, data in files.items():
                (root / name).write_bytes(data + b" ")
                with self.subTest(name=name), self.assertRaisesRegex(ValueError, "drift"):
                    draft.verify_package(root, files, stamp)
                (root / name).write_bytes(data)
            (root / "approval").touch()
            with self.assertRaisesRegex(ValueError, "inventory"):
                draft.verify_package(root, files, stamp)

    def test_build_pins(self):
        spec = r.profile()
        r.verify_build(spec, spec)
        for key in ("tools", "files", "host"):
            with self.assertRaisesRegex(ValueError, "build drift"):
                r.verify_build({**spec, key: None}, spec)
        changed = deepcopy(spec)
        changed["files"]["target/debug/shirokuma-server"] = "0"*64
        with self.assertRaisesRegex(ValueError, "build drift"):
            r.verify_build(changed, spec)

    def test_envelopes(self):
        spec = r.profile()
        for env in check.ENVS:
            runtime = dict(spec["runtime"])
            bundles = runtime.pop("bundles")
            limits = dict(spec["limits"][env])
            self.assertEqual(limits.pop("runner_slots"), 1)
            entry = dict(env=env, phase="enter", limits=limits, runtime=runtime, utc_ms=10)
            leave = dict(entry, phase="leave", utc_ms=20)
            compiled = dict(phase="before", bundles=bundles, wasm=spec["files"]["apps/edge/wasm/core.wasm"])
            result = dict(kind="discard-only", seed=r.SEED, bundles=bundles)
            result[env] = dict(rows=r.reference(), continuous=True, replayMatches=True, changes=4)

            def verify(a=entry, b=leave, c=compiled, upper=22):
                lines = list(map(json.dumps, (a, c, result, b)))
                return r.validate(lines, 9, upper, env, spec)
            self.assertEqual(verify()["limits"], spec["limits"][env])
            for name in limits:
                bad = dict(limits)
                del bad[name]
                for sample in ("a", "b"):
                    for value in (bad, {**limits, name: "wrong"}):
                        with self.subTest(name=name, env=env), self.assertRaisesRegex(ValueError, "limits"):
                            verify(**{sample: dict(entry if sample == "a" else leave, limits=value)})
            for overrides in ({"a": dict(entry, env="unknown")}, {"b": dict(leave, utc_ms=8)},
                              {"upper": 5010}, {"c": dict(compiled, bundles=[])},
                              {"c": dict(compiled, wasm="other")}):
                with self.assertRaises(ValueError):
                    verify(**overrides)

    def test_separation(self):
        units = set(check.audit())
        roster = {unit: ["A"] for unit in units}
        handoff.distinct(roster, "B", "C", "U")
        for roles in (("a", "C", "U"), ("B", " A ", "U"), ("B", "C", "A"),
                      ("B", "B", "U"), ("B", "C", "b"), ("B", "C", "C"),
                      ("未定", "C", "U"), ("未確認", "C", "U"), ("-", "C", "U"), ("未記入", "C", "U")):
            with self.assertRaises(ValueError):
                handoff.distinct(roster, *roles)
        for value in ([], ["D", "C"]):
            with self.assertRaises(ValueError):
                handoff.distinct(dict(roster, **{"10a": value}), "B", "C", "U")
        roster.pop("00a")
        with self.assertRaisesRegex(ValueError, "incomplete"):
            handoff.distinct(roster, "B", "C", "U")

    def test_custody_ledger(self):
        stamp = "a"*64
        record = dict(sequence=2, state="active", digest=stamp,
                      effective="2000-01-01T00:00:00+00:00", expires="2000-01-02T00:00:00+00:00")
        now = datetime.fromisoformat(record["effective"])
        handoff.current(record, 2, stamp, now)
        for n, h in ((None, stamp), (True, stamp), (0, stamp), (1, None), (1, "abc")):
            with self.assertRaises(ValueError):
                handoff.current(dict(record, sequence=n, digest=h), n, h, now)
        for changes in (dict(sequence=1), dict(state="revoked"), dict(state="hold"),
                        dict(digest="other"), dict(effective=record["expires"]),
                        dict(expires=record["effective"]), dict(expires="2000-01-02")):
            with self.assertRaises(ValueError):
                handoff.current(dict(record, **changes), 2, stamp, now)


    def test_input(self):
        rows = r.reference()
        r.compare(r.SEED, rows)
        r.counterexamples(rows)
        self.assertEqual(sum(x[2] == "return" for x in rows), 3)

    def test_approval_fields(self):
        simulate(self.expected, self.expected)
        for key in ("B-0", "conditions", "standards", "versions", "limits", "scope", "consent"):
            changed = deepcopy(self.expected)
            del changed[key]
            with self.subTest(key=key), self.assertRaisesRegex(ValueError, key):
                simulate(changed, self.expected)
        for key, value in (("reviewed", "2000-01-01T00:04:00+00:00"),
                           ("confirmed", self.expected["start"]), ("limits", {"Native": "simulated"}),
                           ("versions", [r.PLAN, r.LEGACY]), ("scope", "changed")):
            with self.subTest(key=key), self.assertRaisesRegex(ValueError, key):
                simulate({**self.expected, key: value}, self.expected)
        with self.assertRaisesRegex(ValueError, "independence"):
            simulate({**self.expected, "owner": "fixture-B"}, self.expected)

    def test_no_signoff(self):
        self.assertIsNone(self.baseline["approved_at"])
        self.assertIsNone(self.context["config"]["approval"])
        self.assertEqual(self.context["config"]["effective_limits"], r.profile()["limits"])
        with self.assertRaisesRegex(ValueError, "row 2"):
            check.read_rows(self.scope.encode(), check.EXPECTED)

    def test_trial_matrix(self):
        rows = [line.split("\t") for line in self.scope.splitlines()[1:]]
        trials = {env: [(x[1], x[3]) for x in rows if x[2] == env] for env in check.ENVS}
        self.assertEqual(trials[check.ENVS[0]], trials[check.ENVS[1]])
        self.assertEqual(len(set(trials["Native"])), 144)
        self.assertEqual(len({x[1] for x in rows}), 33)
        for env in check.ENVS:
            def cases(n, mark):
                return [row[7] for row in rows if row[1:3] == [f"00a-{n:03}", env]
                        and row[3].startswith("local:" + mark)]
            self.assertEqual(len(cases(27, "ok")), 2)
            self.assertIn("変更後に全て再承認", cases(27, "ok")[1])
            self.assertEqual(len(cases(28, "ok")), 2)
            for owner in ("先行担当", "除外担当", "統合担当", "予定担当"):
                for approval in ("影響判断", "統合候補"):
                    self.assertEqual(sum(owner + "が" + approval in v for v in cases(29, "ng")), 1)
            self.assertTrue(any("環境だけを交換" in v for v in cases(33, "ng")))
        for x in rows:
            self.assertEqual(x[4], r.BASE)
            self.assertEqual([x[5], x[10], x[11]], [draft.UNSET]*3)

    def test_all_roster_conflicts(self):
        from test_stage3f import TestEvidence
        case = TestEvidence()
        self.addCleanup(case.doCleanups)
        case.setUp()
        case.make_bundle("06c")
        path = case.root / "impact.json"
        impact = json.loads(path.read_text())
        owners = ["source", "excluded", "A", "future"]
        for owner in owners:
            for role in ("impact", "release"):
                with self.subTest(owner=owner, role=role):
                    stamp = case.dump(path, {**impact, "approved_by": owner if role == "impact" else "C"})
                    case.change_release(owners=owners, impact=stamp,
                                        approved_by=owner if role == "release" else "C")
                    with self.assertRaisesRegex(ValueError, "owner|independent approval"):
                        check.evidence(case.conditions, case.manifest, case.approved, unit="06c")
        case.change_release(owners=owners, impact=case.dump(path, impact), approved_by="C")
        self.assertEqual(check.evidence(case.conditions, case.manifest, case.approved, unit="06c"),
                         len(case.scope))

    def test_mandatory_numeric_rules(self):
        policy = check.policy_table("limits")
        for code, terms in (("09c-103", {"elapsed": ["ms", "le", 100],
                                         "recovery": ["ms", "le", 50]}),
                            ("07b-003", {"throughput": ["rows/s", "ge", 8]})):
            self.assertEqual(set(policy[code].split(",")),
                             {f"{n} {v[0]} {v[1]}" for n, v in terms.items()})
            baseline = {n: [v[0], v[2]] for n, v in terms.items()}
            check.measurements({"observation": "boundary", "metrics": baseline}, terms)
            for n, (unit, op, bound) in terms.items():
                bad = {**baseline, n: [unit, bound + (1 if op == "le" else -1)]}
                with self.assertRaisesRegex(ValueError, "threshold " + n):
                    check.measurements({"observation": "outside", "metrics": bad}, terms)
        samples = [80]*199 + [150]
        self.assertLessEqual(sorted(samples)[189], 100)
        self.assertGreater(max(samples), 100)

    def test_manifest_shape_in_temporary_fixture(self):
        # Exercise the official checker on a synthetic version of the proposed layout.
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            (root / "baselines").mkdir()
            doc = dict(self.baseline, approved_by="fixture-B",
                       approved_at=self.expected["reviewed"])
            path = root / "baselines" / "00a.json"
            path.write_text(json.dumps(doc))
            stamp = r.sha(path)
            rows = [line.split("\t") for line in self.scope.splitlines()]
            for row in rows[1:]:
                row[5], row[10], row[11] = stamp, "fixture-A", "fixture-B"
            manifest = root / "scope.tsv"
            conditions = check.audit()

            def verify(data):
                manifest.write_text("".join("\t".join(row) + "\n" for row in data))
                return check.evidence(conditions, manifest, r.sha(manifest), unit="00a")

            self.assertEqual(verify(rows), 288)
            original = manifest.read_bytes()
            self.assertEqual(handoff.compare_scope(original, original),
                             (r.sha(manifest), check.scope_hash(rows[1:])))
            reordered = original.splitlines(keepends=True)
            reordered[1], reordered[2] = reordered[2], reordered[1]
            with self.assertRaisesRegex(ValueError, "independent scope"):
                handoff.compare_scope(b"".join(reordered), original)
            self.assertEqual(verify(rows[:-1]), 287)  # frozen checker only checks ID x environment
            with self.assertRaisesRegex(ValueError, "trial coverage"):
                handoff.compare_scope(manifest.read_bytes(), original)
            with self.assertRaisesRegex(ValueError, "independent scope"):
                handoff.compare_scope(original.replace(b"fixture-A", b"fixture-D", 1), original)
            with self.assertRaisesRegex(ValueError, "manifest coverage"):
                verify([row for row in rows if row[1:3] != ["00a-033", "Native"]])
            with self.assertRaisesRegex(ValueError, "invalid"):
                verify(rows + [rows[-1]])
            rows[-1][4] = r.PLAN
            with self.assertRaisesRegex(ValueError, "version"):
                verify(rows)


if __name__ == "__main__":
    unittest.main()
