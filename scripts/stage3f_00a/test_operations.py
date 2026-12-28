"""Non-authorizing temporary fixtures. No Docker, real ledger, credentials or real collection."""
from copy import deepcopy
from datetime import timedelta
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
import socket
import time
import worker00

import collect00 as job
import independent
import instrument00
import qualify00
import rehearse as r
from rehearse import check as c
from test_independent import reply
import trials00
import vault00 as v


def healthy(env):
    spec = r.profile()
    return dict(storage=["new", "other"], ticks=[[0]*4]+[[1, i, i, i*20] for i in range(1, 6)],
                seed=r.SEED, rows=r.reference(), hash=r.ORACLE, replay=5,
                unit="bytes", limits=spec["limits"][env], policy=spec["limits"][env])


def sample_envelope(guest, env, stores):
    runtime = r.profile()["runtime"].copy()
    bundles = runtime.pop("bundles")
    limits = r.profile()["limits"][env].copy()
    limits.pop("runner_slots")
    ms = time.time_ns() // 1_000_000
    frames = dict(limits=limits, env=env, utc_ms=ms, runtime=runtime)
    toy = dict(healthy(env), storageEmpty=True, store=f"/data/lh00a-probe-{len(stores)}")
    data = [dict(frames, phase="enter"),
            dict(phase="before", wasm=r.profile()["files"]["apps/edge/wasm/core.wasm"], bundles=bundles),
            dict(kind="local-00a", seed=r.SEED, bundles=bundles, **{env: toy}), dict(frames, phase="leave")]
    return instrument00.decode(list(map(json.dumps, data)), ms, ms, env, stores)


def matrix():
    return list(c.read_rows(independent.expand(reply(), "d"*64), c.EXPECTED).values())


def inputs(rows):
    return job.facts_for(dict(scope=c.scope_hash(rows), run="mock-run", baseline="d"*64, roles=list(c.ROLES)),
                         dict(approved_at="2001-01-01T00:00:00Z".replace("Z", "+00:00")),
                         "2001-01-01T00:00:01+00:00",
                         dict(dependencies=dict(local_acceptance="a"*64), config=dict(
                             effective_limits=r.profile()["limits"]), toolchain=dict(operations={"sample": 1}),
                             requirements=dict(qualification="dummy")), rows)


class Temporary(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.parent = Path(tmp.name).resolve()
        self.root = self.parent / "keeper"
        self.root.mkdir(mode=0o700)
        self.input = self.parent / "input"
        self.input.mkdir()
        (self.input / "proof").write_bytes(b"synthetic failure")

    def create(self):
        return v.record(self.root, v.EMPTY, "synthetic", "drill", self.input)

    def test_history_and_restore(self):
        old = self.create()
        (self.input / "proof").write_text("new")
        with self.assertRaises(ValueError):
            self.create()
        with self.assertRaises(ValueError):
            v.record(self.root, old, "synthetic", "duplicate", self.input)
        revoked = v.record(self.root, old, "revoked", "fixture revoked")
        live = v.record(self.root, revoked, "synthetic", "next", self.input)
        self.assertRaises(ValueError, v.history, self.root, old)
        dest = self.parent / "copy"
        self.assertEqual(v.replicate(self.root, live, dest), 5)
        self.assertEqual((dest / "00000001/payload/proof").read_bytes(), b"synthetic failure")
        self.assertRaises(ValueError, v.replicate, self.root, live, dest)
        history = v.history(dest, live)
        self.assertEqual(history[2]["previous"], revoked)
        self.assertEqual(history[1]["status"], "revoked")
        self.assertEqual(history[1]["unit"], "00a")
        self.assertEqual(history[2]["generation"], 2)

    def test_missing_extra_and_drift(self):
        pin = self.create()
        payload = self.root / "00000001/payload"
        target = payload / "proof"
        original = target.read_bytes()
        target.unlink()
        self.assertRaises(ValueError, v.history, self.root, pin)
        target.write_bytes(original + b"+")
        self.assertRaises(ValueError, v.history, self.root, pin)
        target.write_bytes(original)
        (payload / "extra").touch()
        self.assertRaises(ValueError, v.history, self.root, pin)

    def test_bad_head_and_collision(self):
        pin = self.create()
        with v.lock(self.root):
            with self.assertRaises(BlockingIOError):
                v.replicate(self.root, pin, self.parent / "copy")
        self.assertRaises(ValueError, v.replicate, self.root, pin, self.root / "nested")
        self.assertRaises(FileExistsError, v.write, self.input / "proof", b"overwrite")
        self.assertRaises(ValueError, v.record, self.root, "old", "revoked", "old")

    def test_link_rejection(self):
        link = self.input / "indirect"
        link.symlink_to(self.input / "proof")
        self.assertRaises(ValueError, self.create)
        link.unlink()
        os.link(self.input / "proof", link)
        self.assertRaises(ValueError, self.create)

    def test_pending(self):
        pin = self.create()
        folder = self.root / ".pending-123"
        folder.mkdir()
        (folder / "part").write_bytes(b"invalid")
        self.assertRaises(ValueError, v.history, self.root, pin)
        self.assertRaises(ValueError, v.quarantine, self.root, v.EMPTY, "old")
        new = v.quarantine(self.root, pin, "power loss")
        self.assertEqual(v.history(self.root, new)[-1]["status"], "revoked")
        self.assertEqual(next(self.parent.glob("invalid-*/interrupted/part")).read_bytes(), b"invalid")

    def test_hold(self):
        with patch.object(instrument00, "prepare") as build:
            self.assertRaises(ValueError, job.collect, self.root, self.create(), "x", "y", self.parent / "sock", 0)
            build.assert_not_called()
        self.assertFalse(list(self.parent.glob("00a-inbox-*")))

    def test_only_raw_rows(self):
        rows = matrix()
        facts = inputs(rows)
        job.capture(self.root, rows, facts, lambda row: trials00.trial(
            row, facts, healthy(row[2])), lambda: None)
        captured = c.read_rows((self.root / "capture.tsv").read_bytes(), c.CAPTURE)
        self.assertEqual(len(captured), 288)
        self.assertFalse((self.root / "results.tsv").exists())
        self.assertFalse((self.root / "review.json").exists())
        for i, row in enumerate(captured.values()):
            proof = c.hashed(self.root / "raw" / f"{i:04}.txt", row[-1])
            head, raw = proof.split(b"\n", 1)
            self.assertEqual(head.decode().split("\t"), rows[i])
            data = c.parse(raw)
            rules = {"unexpected": ["count", "eq", 0]}
            if row[1] in ("00a-001", "00a-002"):
                rules.update(rows=["rows", "eq", 12], differing_fields=["count", "eq", 0])
            c.measurements(data, rules)
            detail = data["detail"]
            self.assertEqual(detail["observed"] == "ok", ":ok" in row[3])
            self.assertEqual(detail["expected"], detail["observed"])

    def test_timeout_not_success(self):
        rows = matrix()
        def timeout(env):
            raise TimeoutError(env)
        with self.assertRaisesRegex(ValueError, "interrupted"):
            job.capture(self.root, rows, inputs(rows), timeout, lambda: None)
        records = sorted((self.root / "raw").glob("*"))
        self.assertEqual(len(records), 288)
        self.assertIn(b"TimeoutError", records[0].read_bytes())
        self.assertIn(b"not-run", records[-1].read_bytes())

    def test_explicit_consent(self):
        at = v.now()
        pre = dict(reviewed_at=(at-timedelta(minutes=2)).isoformat(),
                   expires=(at+timedelta(seconds=1)).isoformat(), run="synthetic")
        consent = dict(pre=c.fingerprint(pre), approved_by="maintainer",
                       approved_at=(at-timedelta(minutes=1)).isoformat(), action="authorize-local")
        for change in ({"approved_by": "gemini"}, {"action": "approve-plan"}, {"pre": "other"},
                       {"approved_at": at.isoformat()}, {"extra": "yes"}):
            with self.assertRaises(ValueError):
                job.permission({**consent, **change}, pre, at)
        self.assertRaises(ValueError, job.permission, consent, pre, at+timedelta(seconds=1))
        start = job.start_files(self.root, consent, v.blob(consent), pre, at)
        data = c.parse(c.attachment(self.root, start))
        self.assertEqual(c.parse(c.attachment(self.root, data["consent"])), consent)
        self.assertEqual(c.parse(c.attachment(self.root, data["log"]))["run"], "synthetic")

    def test_runtime_envelope(self):
        spec = r.profile()
        env = "Native"
        limits = spec["limits"][env].copy()
        limits.pop("runner_slots")
        runtime = spec["runtime"].copy()
        bundles = runtime.pop("bundles")
        header = dict(limits=limits, env=env, utc_ms=1234, runtime=runtime)
        sample = dict(healthy(env), storageEmpty=True, store="/data/lh00a-probe-x")
        data = [dict(header, phase="enter"),
                dict(phase="before", wasm=spec["files"]["apps/edge/wasm/core.wasm"], bundles=bundles),
                dict(kind="local-00a", seed=r.SEED, Native=sample, bundles=bundles), dict(header, phase="leave")]
        def inspect():
            return instrument00.decode(list(map(json.dumps, data)), 1233, 1236, env, [])
        self.assertEqual(trials00.inspect(inspect(), env), "ok")
        self.assertIn(b'kind:"local-00a"', instrument00.harness())
        data[2]["kind"] = "discard-only"
        self.assertRaises(ValueError, inspect)
        data[2]["kind"] = "local-00a"
        limits.pop("cpu_max")
        self.assertRaises(ValueError, inspect)

    def test_invalid_positive(self):
        rows = matrix()
        first = healthy("Native")
        first["rows"].reverse()
        for row in (rows[0], rows[2]):
            evidence = trials00.trial(row, inputs(rows), first)
            self.assertEqual(evidence["metrics"]["unexpected"][1], 1)
            self.assertEqual(evidence["detail"]["normal"], first)
            self.assertEqual(evidence["detail"]["observed"], "order")

    def test_unqualified(self):
        self.assertRaises(ValueError, qualify00.validate, {"kind": "synthetic", "suites": {}, "finished": v.now().isoformat()})


    def test_detach_on_revocation(self):
        pin = self.create()
        live = v.record(self.root, pin, "revoked", "maintenance")
        detached = job.hold_failure(self.root, pin, 1, self.input)
        side = next(self.parent.glob("00a-failed-*"))
        self.assertEqual(v.history(side, detached)[-1]["kind"], "failed")
        self.assertEqual(v.history(self.root, live)[-1]["kind"], "revoked")
        self.assertRaises(ValueError, job.complete, self.root, live, self.input, "dummy")

    def test_review_binding(self):
        binding = dict(unit="00a", generation=1, baseline="e"*64, run="fixture",
                       session="independent", scope="s", candidate=r.BASE, review_model="gemini-4-neon-xhigh")
        report = reply() + "\nBINDING " + json.dumps(binding) + "\nVERDICT: APPROVE"
        self.assertEqual(job.validate_assessment(report, binding),
                         independent.expand(reply(), binding["baseline"]))
        for text in (reply(), report.replace("APPROVE", "REQUEST_CHANGES"), report + "\nVERDICT: BLOCK"):
            self.assertRaises(ValueError, job.validate_assessment, text, binding)
        for key in binding:
            self.assertRaises(ValueError, job.validate_assessment, report, {**binding, key: "wrong"})

    def test_version_pins(self):
        for name in qualify00.SUITES:
            suites = {}
            for suite, (commit, path, count) in qualify00.SUITES.items():
                tests = sorted(set(t for group in trials00.REGRESSIONS.values()
                                   for t in group.split())) if suite == "technical" else []
                tests += ["fake%d" % n for n in range(count-len(tests))]
                log = "".join(f"test_{t} (fixture) ... ok\n" for t in tests) + f"Ran {count} tests\nOK\n"
                suites[suite] = dict(commit=commit, path=path, returncode=0, log=log,
                                     checker=c.V7_CHECKER if suite == "v7" else qualify00.CHECKER)
            sample = dict(kind="synthetic", suites=suites, finished=v.now().isoformat())
            qualify00.validate(sample)
            del suites[name]["checker"]
            self.assertRaisesRegex(ValueError, "checker pin", qualify00.validate, sample)
            suites[name]["checker"] = "a"*64
            self.assertRaisesRegex(ValueError, "checker pin", qualify00.validate, sample)

    def test_personal_custody(self):
        with patch("os.geteuid", return_value=501):
            local = dict(custody="personal-local", worker_uid=501, keeper_uid=501)
            separate = dict(worker_uid=502, keeper_uid=501)
            job.check_custody(local, "local-restore", None)
            job.check_custody(separate, "separate-physical-media", 502)
            for pre, method, uid in [
                (separate, "local-restore", 502), (separate, "local-restore", None),
                (local, "local-restore", 501), (local, "skipped", None),
                (dict(local, worker_uid=502), "local-restore", None),
                (dict(local, keeper_uid=501.0), "local-restore", None),
                (dict(local, worker_uid=None), "local-restore", None),
            ]:
                self.assertRaises(ValueError, job.check_custody, pre, method, uid)

    def test_personal_integration_synthetic_only(self):
        self.integration(personal=True)

    def test_integration_synthetic_only(self):
        self.integration(personal=False)

    def integration(self, personal):
        """Use the real offline plan checker with isolated toy actors and a fake runtime."""
        import shutil
        payload = self.input
        objects = payload / "objects"
        objects.mkdir()
        (payload / "baselines").mkdir()

        def put(data):
            return v.write(objects / v.digest(data), data)

        def note(kind, actor, subject, content):
            return put(v.blob(dict(kind=kind, actor=actor, subject=subject, content=put(content))))

        def clock():
            return v.now().isoformat()

        _, doc, context = job.draft.expand(c.audit()["00a"])
        context["dependencies"]["plan"] = job.PLAN
        context["toolchain"]["operations"] = {"vault00.py": "fixture"}
        qualification = v.blob(dict(finished=clock(), synthetic=True))
        context["requirements"]["qualification"] = v.write(payload / "qualification.json", qualification)
        doc["context"] = {k: c.fingerprint(x) for k, x in context.items()}
        unsigned = deepcopy((doc, context))
        context["config"]["approval"] = "maintainer"
        doc.update(approved_by="maintainer", approved_at=clock(),
                   context={k: c.fingerprint(x) for k, x in context.items()})
        base = v.write(payload / "baselines/00a.json", v.blob(doc))
        data = independent.expand(reply(), base)
        scope = v.write(payload / "scope.tsv", data)
        rows = list(c.read_rows(data, c.EXPECTED).values())
        binding = dict(unit="00a", generation=1, baseline=base, run="fixture-only", session="mock-review",
                       scope=c.scope_hash(rows), candidate=r.BASE, review_model="gemini-4-neon-xhigh")
        report = (reply() + "\nBINDING " + json.dumps(binding) + "\nVERDICT: APPROVE").encode()
        subject = c.fingerprint(["00a", 1, base, binding["scope"], binding["run"], binding["session"]])
        kind = "local-restore" if personal else "separate-physical-media"
        restore = v.blob(dict(unit="00a", baseline=base, keeper_sha256="fixture", kind=kind, verified=True, generation=1, plan=job.PLAN,
                              report=put(b"temporary test fixture only"), clock_source="fixture"))
        pre = dict(binding, previous=None, sources=c.SOURCES, roles=list(c.ROLES), executor_model="gpt-test",
                   read_only=True, reconstructed=put(data), context=put(v.blob(context)), private=True,
                   assessment=note("assessment", "gemini", subject, report), restored=True,
                   restore_test=note("restore_test", "archive", subject, restore),
                   verdict="APPROVE", reviewed_at=clock(), expires=(v.now()+timedelta(minutes=2)).isoformat())
        pre.update(keeper_uid=501, worker_uid=501 if personal else 502)
        if personal:
            pre["custody"] = "personal-local"
        index = dict(status="active", scope=scope, version="8.2", stage="00a",
                     units={"00a": {"pre": pre}}, outcome=None)
        ledger = v.write(payload / "index.json", v.blob(index))
        consent = dict(pre=c.fingerprint(pre), action="authorize-local", approved_by="maintainer",
                       approved_at=clock())
        auth = v.write(payload / "consent.json", v.blob(consent))
        ready = v.record(self.root, v.EMPTY, "ready", "fixture", payload)
        uid = None if personal else 502
        with patch.object(job, "proposal", return_value=unsigned), patch("os.geteuid", return_value=501):
            actual = job.admit(payload, 1, None, ledger, auth, uid)
            self.assertEqual(actual[2], rows)
            self.assertRaises(ValueError, job.admit, payload, 2, ready, ledger, auth, uid)
            self.assertRaisesRegex(ValueError, "custody mode", job.admit, payload, 1,
                                   None, ledger, auth, 502 if personal else None)
        inbox = self.parent / "toy"
        inbox.mkdir()
        at = v.now()
        start = job.start_files(inbox, consent, v.blob(consent), pre, at)
        opened = v.append(self.root, v.history(self.root, ready), "started", 1, "fixture", inbox)
        facts = job.facts_for(pre, consent, at.isoformat(), context, rows)
        original_pin = job.capture(inbox, rows, facts, lambda row: trials00.trial(
            row, facts, healthy(row[2])), lambda: None)
        file = inbox / "start.json"
        saved = file.read_bytes()
        file.unlink()
        for altered in (None, b"changed"):
            if altered:
                v.write(file, altered)
            with self.assertRaisesRegex(ValueError, "started evidence"):
                job.submit(self.root, opened, 1, inbox, rows, original_pin)
        file.unlink()
        v.write(file, saved)
        with self.assertRaisesRegex(ValueError, "capture replaced"):
            job.submit(self.root, opened, 1, inbox, rows, "wrong")
        sealed = job.submit(self.root, opened, 1, inbox, rows, original_pin)
        stored = clock()
        shutil.copytree(inbox, payload, dirs_exist_ok=True)
        captured = c.read_rows((payload / "capture.tsv").read_bytes(), c.CAPTURE)
        proofs = c.proof_hash(rows, {k: line[-1] for k, line in captured.items()})
        results = [c.ACTUAL] + [line[:12]+["PASS", f"raw/{i:04}.txt", line[-1]]
                                for i, line in enumerate(captured.values())]
        rs = v.write(payload / "results.tsv", "".join("\t".join(x)+"\n" for x in results).encode())
        cap = r.sha(payload/"capture.tsv")
        choices = [dict(key=row[1:4], reviewer="gemini", decision="PASS", reason="synthetic only",
                        approved_at=clock()) for row in rows]
        original = put(v.blob(dict(scope=pre["scope"], proofs=proofs, decisions=choices)))
        rh = v.write(payload / "review.json", v.blob(dict(scope=scope, capture=cap, inherit=None,
                                                          results=rs, decisions=choices)))
        subject = c.fingerprint([start, proofs, "post-fixture", original])
        end = dict(start=start, proofs=proofs, decision="accept-local", approved_by="maintainer",
                   verdict="APPROVE", session="post-fixture", model=pre["review_model"], read_only=True,
                   report=note("report", "gemini", subject, b"fixture post"),
                   backup=note("backup", "archive", subject, b"fixture backup"),
                   original_review=original, stored_at=stored, reviewed_at=clock(), approved_at=clock())
        index["units"]["00a"].update(start=start, end=end)
        index["outcome"] = dict(capture=cap, results=rs, review=rh)
        (payload / "index.json").unlink()
        final = v.write(payload / "index.json", v.blob(index))
        self.assertRaises(ValueError, job.complete, self.root, sealed, payload, "wrong")
        pin = job.complete(self.root, sealed, payload, final)
        self.assertEqual(v.history(self.root, pin)[-1]["kind"], "completed")


    def test_first_interrupt_and_seal(self):
        rows = matrix()
        pin = self.create()
        def interrupt(row):
            raise KeyboardInterrupt()
        with self.assertRaisesRegex(ValueError, "interrupted"):
            job.capture(self.input, rows, inputs(rows), interrupt, lambda: None)
        failed = job.hold_failure(self.root, pin, 1, self.input)
        self.assertEqual(v.history(self.root, failed)[-1]["kind"], "failed")
        dest = self.root / "00000002/payload"
        self.assertIn(b"KeyboardInterrupt", (dest / "raw/0000.txt").read_bytes())
        self.assertIn(b"not-run", (dest / "raw/0287.txt").read_bytes())
        self.assertEqual(len(c.read_rows((dest / "capture.tsv").read_bytes(), c.CAPTURE)), 288)

    def test_quarantine_after_revocation(self):
        pin = v.record(self.root, self.create(), "revoked", "old")
        (self.root / ".pending-first").mkdir()
        next_pin = v.quarantine(self.root, pin, "interrupted")
        self.assertEqual(v.history(self.root, next_pin)[-1]["generation"], 2)
        self.assertRaisesRegex(ValueError, "mixed archive", v.record, self.root, next_pin,
                               "ready", "new", self.input)
        new = v.record(self.root, next_pin, "synthetic", "new", self.input)
        self.assertEqual(v.history(self.root, new)[-1]["generation"], 3)

    def test_ordinal_and_impact(self):
        rows = matrix()
        facts = inputs(rows)
        for code, key, value in ((27, "candidate", "original"), (28, "aggregate", 5)):
            row = next(x for x in rows if x[1] == f"00a-{code:03}" and "ng02" in x[3])
            self.assertEqual(trials00.trial(row, facts)["detail"]["normal"][key], value)
        self.assertEqual(trials00.controls(22, 2, 0, facts, "Native")["observed"], "added")
        self.assertEqual(trials00.controls(33, 1, 0, facts, "Native")["approved_ms"], 100)
        self.assertEqual(trials00.controls(33, 2, 0, facts, "Native")["approved_ms"], 200)

    def test_private_sources(self):
        root = self.parent / "clone"
        root.mkdir(mode=0o700)
        git = root / ".git"
        git.mkdir(mode=0o700)
        tools = root / "scripts/stage3f_00a"
        profile = root / "docs/measurements/stage-3f-00a/profile.json"
        for folder in (tools.parent, tools, root / "docs", profile.parent.parent, profile.parent):
            folder.mkdir(mode=0o700)
        profile.touch(mode=0o600)
        with patch.dict(os.environ, {}, clear=True):
            job.private_clone(root)
            for path in (root, git, tools, profile):
                mode = path.stat().st_mode
                path.chmod(mode | 0o020)
                with self.assertRaises(ValueError):
                    job.private_clone(root)
                path.chmod(mode)
            with patch("os.geteuid", return_value=os.geteuid()+1):
                self.assertRaisesRegex(ValueError, "private clone", job.private_clone, root)
            with patch.dict(os.environ, {"GIT_DIR": "other"}):
                self.assertRaisesRegex(ValueError, "external Git", job.private_clone, root)
            (git / "commondir").touch(mode=0o600)
            self.assertRaisesRegex(ValueError, "shared Git", job.private_clone, root)

    def test_before_start_peer_mismatch(self):
        from unittest.mock import Mock
        peer = Mock()
        peer.read.return_value = {"worker_tools": "old", "profile": "old"}
        with patch.object(job, "private_clone"), patch.object(job, "pins", return_value={}), \
                patch.object(job, "start_files") as issue:
            self.assertRaisesRegex(ValueError, "worker source", job.dispatch,
                                   self.root, "x", "y", "z", peer, 1002)
            issue.assert_not_called()
        self.assertEqual(list(self.root.iterdir()), [])

    def test_worker_option_order(self):
        import runpy
        script = str(Path(worker00.__file__))
        for options in (["local", "--keeper-uid", "1001"], ["--keeper-uid", "1001", "local"],
                        ["--personal", "local"]):
            with patch("sys.argv", [script, *options]), patch(
                    "source00.private_clone", side_effect=ValueError("checked clone")):
                self.assertRaisesRegex(ValueError, "checked clone", runpy.run_path, script, run_name="__main__")

    def test_peer_identity(self):
        conn, other = socket.socketpair()
        with conn, other:
            self.assertEqual(worker00.peer_uid(conn), os.geteuid())
            with self.assertRaisesRegex(ValueError, "separate"):
                worker00.separated(conn, os.geteuid())
            if os.geteuid() > 0:
                worker00.check_peer(conn, None)
            with patch.object(worker00, "peer_uid", return_value=os.geteuid()+1):
                self.assertRaises(ValueError, worker00.check_peer, conn, None)

    def test_stale_worker(self):
        from unittest.mock import Mock
        rows = matrix()
        facts = inputs(rows)
        row = rows[0]
        channel = Mock()
        obs = trials00.trial(row, facts, healthy("Native"))
        obs.update(pre=facts["pre"], run=facts["run"], trial=c.fingerprint(row))
        for field in ("pre", "run", "trial"):
            channel.read.return_value = {"observation": {**obs, field: "old"}}
            self.assertRaisesRegex(ValueError, "response binding", job.request_trial, channel, row, facts, [])
        channel.read.return_value = {"observation": obs}
        self.assertRaisesRegex(ValueError, "missing runtime", job.request_trial, channel, row, facts, [])

        obs["detail"]["normal"] = sample_envelope(None, row[2], [])
        obs["detail"]["normal"]["bracket_ms"] = [1233, 1236]
        self.assertRaisesRegex(ValueError, "outside request", job.request_trial, channel, row, facts, [])

    def test_local_channel(self):
        # No actual peer account or archive. Test messages over a transient socket only.
        from concurrent.futures import ThreadPoolExecutor
        from contextlib import nullcontext
        rows = matrix()
        facts = inputs(rows)
        profile = r.instruments()["profile.json"]
        a, b = socket.socketpair()
        with a, b, patch.object(instrument00, "prepare", return_value=nullcontext(None)), \
                patch.object(instrument00, "measure", side_effect=sample_envelope), \
                ThreadPoolExecutor(max_workers=1) as pool:
            keeper = worker00.Channel(a)
            worker = worker00.Channel(b)
            a.settimeout(10)
            b.settimeout(10)
            with keeper.reader, worker.reader:
                future = pool.submit(worker00.serve, worker, lambda: facts["tools"])
                self.assertEqual(keeper.read(), {"worker_tools": facts["tools"], "profile": profile})
                keeper.send(rows=rows, facts=facts, profile=profile)
                self.assertEqual(keeper.read(), {"prepared": facts["pre"]})
                stores = []
                for row in rows:
                    actual = job.request_trial(keeper, row, facts, stores)
                    self.assertEqual(actual["detail"]["id"], row[1:4])
                future.result(timeout=10)
                self.assertEqual(keeper.read(), {"done": facts["pre"]})


if __name__ == "__main__":
    unittest.main()
