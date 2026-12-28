"""Synthetic only. Exercise the public v8.2 evidence path, including 35 -> 42."""
from copy import deepcopy
from datetime import datetime, timedelta
import json
from pathlib import Path
import sys
import tempfile
import unittest

import check_stage3f as c
import test_stage3f as old

sys.path.insert(0, str(Path(__file__).parent / "stage3f_00a"))
import draft


def t(u, offset):
    return (datetime.fromisoformat("2001-01-01T00:00:00+00:00") +
            timedelta(minutes=ORDER.index(u), seconds=offset)).isoformat()


ORDER = list(c.graphlib.TopologicalSorter(c.dependencies()).static_order())


def encode(obj):
    return json.dumps(obj, ensure_ascii=False).encode()


def tsv(rows):
    return "".join("\t".join(r) + "\n" for r in [c.EXPECTED] + rows).encode()


class Synthetic:
    def __init__(self, root):
        self.root = root
        (root / "objects").mkdir()
        self.context = draft.expand(c.audit()["00a"])[2]
        self.data = old.TestEvidence()
        self.data.root = root
        self.data.dump = self.dump
        self.data.tickets = self.tickets
        self.data.seal = self.seal
        self.data.save_checkpoint = True

    def put(self, value):
        raw = value if isinstance(value, bytes) else encode(value)
        stamp = c.digest(raw)
        (self.root / "objects" / stamp).write_bytes(raw)
        return stamp

    def note(self, kind, actor, subject):
        return self.put(dict(kind=kind, actor=actor, subject=subject,
                             content=self.put(("fixture " + kind).encode())))

    def dump(self, path, obj):
        if "approved_by" in obj:
            obj.update(approved_by="maintainer")
        if path.parent.name == "baselines":
            u = obj["unit"]
            obj.update(approved_at=t(u, 0), context={k: c.fingerprint(v) for k, v in self.context.items()})
            if u == "00a":
                obj.update(candidate=draft.BASE)
                for code, rules in obj["rules"].items():
                    rules.clear()
                    rules.update(unexpected=["count", "eq", 0])
                    if code in ("00a-001", "00a-002"):
                        rules.update(rows=["rows", "eq", 12], differing_fields=["count", "eq", 0])
        elif path.name == "release.json":
            obj.update(owners=["codex"], approved_at=t("06c", -3))
        elif path.name == "impact.json":
            obj.update(approved_at=t("06c", -4))
        elif obj.get("status") == "selected":
            obj.update(approved_at=t("10a", 32))
        elif path.name == "gate.json":
            obj.update(approved_at=t("06c", 40), ledger=self.ledger("through-06c")[1])
        elif path.name == "review.json":
            for item in obj["decisions"]:
                item.update(reviewer="gemini", approved_at=t(
                    "06c" if obj.get("stage") == "through-06c" else "08c", 30))
        elif "approved_at" in obj:
            obj.update(approved_at=t("00a", -1))
        return old.TestEvidence.dump(self.data, path, obj)

    def tickets(self, selected):
        receipts = old.TestEvidence.tickets(self.data, selected)
        for u, r in receipts.items():
            r.update(approved_by="maintainer", started_at=t(u, 5), approved_at=t(u, 20),
                     parents={k: c.fingerprint(receipts[k]) for k in r["parents"]})
        return receipts

    def prepare(self):
        f = self.data
        rest = [r for r in f.rows if not r[1].startswith("00a")]
        f.scope, f.rows = [], []
        for i, row in enumerate(draft.trials(f.conditions["00a"])):
            row[5] = f.version["00a"]
            row[10:] = ["codex", "gemini"]
            metrics = {"unexpected": ["count", 0]}
            if row[1] in ("00a-001", "00a-002"):
                metrics.update(rows=["rows", 12], differing_fields=["count", 0])
            name = f"trial-{i}.txt"
            raw = ("\t".join(row) + "\n").encode() + encode(dict(observation=name, metrics=metrics))
            (f.root / name).write_bytes(raw)
            f.scope.append(row)
            f.rows.append(row + ["PASS", name, c.digest(raw)])
        for row in rest:
            row[10:12] = ["codex", "gemini"]
            path = f.root / row[-2]
            raw = ("\t".join(row[:12]) + "\n").encode() + path.read_bytes().split(b"\n", 1)[1]
            path.write_bytes(raw)
            row[-1] = c.digest(raw)
            f.scope.append(row[:12])
            f.rows.append(row)
        f.freeze()
        f.recapture(f.rows)

    def seal(self):
        self.prepare()
        old.TestEvidence.seal(self.data)

    def record(self, u, rows, proof):
        pre = dict(unit=u, generation=1, previous=None, candidate=rows[0][4], baseline=rows[0][5],
                   scope=c.scope_hash(rows), sources=c.SOURCES, roles=list(c.ROLES), executor_model="gpt-test",
                   review_model="gemini-4-neon-xhigh", run="run-"+u, session="pre-"+u, read_only=True,
                   reconstructed=self.put(tsv(rows)), context=self.put(self.context), restored=True,
                   verdict="APPROVE", private=True, reviewed_at=t(u, 1), expires="2099-01-01T00:00:00+00:00")
        subject = c.fingerprint([u, 1, pre["baseline"], pre["scope"], pre["run"], pre["session"]])
        pre.update(assessment=self.note("assessment", "gemini", subject),
                   restore_test=self.note("restore_test", "archive", subject))
        start = self.put(dict(pre=c.fingerprint(pre), action="authorize-local", approved_by="maintainer",
                              approved_at=t(u, 2), started_at=t(u, 5)))
        original = self.put(dict(scope=pre["scope"], proofs=proof, decisions=[
            dict(key=r[1:4], reviewer="gemini", decision="PASS", reason="fixture", approved_at=t(u, 10))
            for r in rows]))
        subject = c.fingerprint([start, proof, "post-"+u, original])
        end = dict(start=start, proofs=proof, decision="accept-local", approved_by="maintainer",
                   verdict="APPROVE", session="post-"+u, model=pre["review_model"], read_only=True,
                   report=self.note("report", "gemini", subject), backup=self.note("backup", "archive", subject),
                   original_review=original, stored_at=t(u, 6), reviewed_at=t(u, 12), approved_at=t(u, 20))
        return dict(pre=pre, start=start, end=end)

    def ledger(self, stage):
        f = self.data
        proofs = {tuple(r[1:4]): r[-1] for r in f.rows}
        groups = c.unit_rows({tuple(r[1:4]): r for r in f.scope})
        items = {u: self.record(u, rows, c.proof_hash(rows, proofs)) for u, rows in groups.items()}
        if stage == "00a":
            f.save(f.results, [c.ACTUAL] + f.rows)
            review = c.parse(c.attachment(self.root, items["00a"]["end"]["original_review"]))
            review.update(scope=f.approved, capture=f.recorded, inherit=None, results=draft.sha(f.results))
            (f.root / "review.json").write_bytes(encode(review))
        outcome = dict(capture=f.recorded, results=draft.sha(f.results), review=draft.sha(f.root / "review.json"))
        index = dict(status="active", scope=f.approved, version="8.2", stage=stage, units=items, outcome=outcome)
        path = f.root / ("checkpoint.json" if stage == "through-06c" else "index.json")
        path.write_bytes(encode(index))
        return index, draft.sha(path)

    def verify(self, doc, unit="00a"):
        f = self.data
        ledger = f.root / "index.json"
        ledger.write_bytes(encode(doc))
        actual = dict(results=f.results, capture=f.capture, capture_hash=f.recorded,
                      review_hash=draft.sha(f.root / "review.json")) if doc["outcome"] else {}
        return c.evidence(f.conditions, f.manifest, f.approved, unit=unit, ledger=ledger,
                          ledger_hash=draft.sha(ledger), **actual)


class Personal(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.fx = Synthetic(Path(temp.name))
        self.f = self.fx.data

    def test_aggregate(self):
        self.f.make_bundle(None)
        self.f.verify(self.f.rows, None)
        index, _ = self.fx.ledger("all")
        self.assertEqual(self.fx.verify(index, None), 4520-66+288)
        index["units"]["00a"]["end"]["extra"] = "replaced"
        with self.assertRaisesRegex(ValueError, "checkpoint generation changed"):
            self.fx.verify(index, None)

    def test_context_contents(self):
        for group in self.fx.context:
            with self.subTest(group=group), self.assertRaises(ValueError):
                c.comparison_context({**self.fx.context, group: {}})
        for group, field, value in (("inputs", "reference", []), ("toolchain", "artifacts", {}),
                                    ("toolchain", "instruments", {}), ("dependencies", "plan", "bad")):
            changed = deepcopy(self.fx.context)
            changed[group][field] = value
            with self.subTest(field=field), self.assertRaises(ValueError):
                c.comparison_context(changed)

    def test_00a_metrics(self):
        self.f.make_bundle("00a")
        self.fx.prepare()
        entry = self.fx.ledger("00a")[0]["units"]["00a"]
        meta = c.parse((self.f.root / "baselines/00a.json").read_bytes())
        for code in ("00a-001", "00a-002", "00a-033"):
            changed = deepcopy(meta)
            changed["rules"][code] = {}
            with self.subTest(code=code), self.assertRaisesRegex(ValueError, "00a rules"):
                c.personal_unit(self.f.root, "00a", entry, self.f.scope, changed,
                                None, [], None, datetime.now().astimezone())

    def test_personal(self):
        self.f.make_bundle("00a")
        self.fx.prepare()
        index, _ = self.fx.ledger("00a")
        self.assertEqual(self.fx.verify(index), 288)
        with self.assertRaisesRegex(ValueError, "ledger required"):
            c.evidence(self.f.conditions, self.f.manifest, self.f.approved, unit="00a")
        for key, value in (("status", "revoked"), ("scope", "stale"), ("version", "8.1")):
            with self.assertRaises(ValueError):
                self.fx.verify({**index, key: value})
        for field, value in (("session", "pre-00a"), ("verdict", "BLOCK"), ("read_only", False),
                             ("approved_by", "gemini"), ("approved_at", t("00a", 5)),
                             ("original_review", "absent"), ("proofs", "other")):
            invalid = deepcopy(index)
            invalid["units"]["00a"]["end"][field] = value
            with self.subTest(field=field), self.assertRaises(ValueError):
                self.fx.verify(invalid)
        pre = index["units"]["00a"]["pre"]
        index.update(outcome=None, units={"00a": {"pre": pre}})
        self.assertEqual(self.fx.verify(index), 288)
        for field, value in (("roles", ["codex"]*4), ("review_model", "gpt-test"), ("session", "run-00a"),
                             ("restored", False), ("private", False), ("generation", True),
                             ("expires", t("00a", 1)), ("assessment", pre["restore_test"]),
                             ("reconstructed", self.fx.put(tsv(self.f.scope[:-1]))),
                             ("context", self.fx.put({})), ("verdict", "REQUEST_CHANGES")):
            invalid = deepcopy(index)
            invalid["units"]["00a"]["pre"][field] = value
            with self.subTest(field=field), self.assertRaises(ValueError):
                self.fx.verify(invalid)


if __name__ == "__main__":
    unittest.main()
