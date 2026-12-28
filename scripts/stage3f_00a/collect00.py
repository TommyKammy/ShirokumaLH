"""00a keeper entry point. No implicit authorization, test switch or review issuance."""
import argparse
import os
from pathlib import Path
import subprocess
import tempfile
import time

import sys
from source00 import private_clone

if __name__ == "__main__" and len(sys.argv) > 1 and sys.argv[1] in ("collect", "complete"):
    # Before any application module reads Git metadata.
    private_clone(Path(__file__).resolve().parents[2])

import draft
import independent
import instrument00
import trials00
import json
import worker00
import qualify00
import rehearse as r
from rehearse import check as c
import vault00 as v
from vault00 import need

PLAN = qualify00.PLAN
TOOLS = ("collect00.py", "vault00.py", "instrument00.py", "trials00.py", "qualify00.py",
         "independent.py", "restore_drill.py", "worker00.py", "source00.py")


def pins():
    for name in ("rehearse.py", "draft.py", "probe.mjs", "runtime.mjs", "handoff.py",
                 "test_preflight.py", "../check_stage3f.py", "../test_stage3f.py",
                 "../test_stage3f_personal.py"):
        f = (r.HERE / name).resolve()
        need(r.sha(f) == c.digest(subprocess.check_output(
            ["git", "show", PLAN + ":" + str(f.relative_to(r.ROOT))], cwd=r.ROOT)), "frozen " + name)
    spec = r.M / "stage-3f-00a/profile.json"
    need(r.sha(spec) == c.digest(subprocess.check_output(
        ["git", "show", PLAN + ":" + str(spec.relative_to(r.ROOT))], cwd=r.ROOT)), "profile pin")
    return {name: r.sha(r.HERE / name) for name in TOOLS}


def proposal(log):
    """Supplementary fields for a new unsigned proposal, not an approval tool."""
    qualify00.validate(c.parse(log))
    _, doc, context = draft.draft()
    context["dependencies"]["plan"] = PLAN
    context["toolchain"]["operations"] = pins()
    context["requirements"]["qualification"] = c.digest(log)
    doc["context"] = {key: c.fingerprint(value) for key, value in context.items()}
    return doc, context


def subject(directory, pre, key):
    envelope = c.parse(c.attachment(directory, pre[key]))
    return c.attachment(directory, envelope["content"])


def permission(consent, pre, at):
    need(set(consent) == {"pre", "approved_by", "approved_at", "action"} and
         consent["action"] == "authorize-local" and consent["approved_by"] == "maintainer" and
         consent["pre"] == c.fingerprint(pre), "separate local consent required")
    need(c.moment(pre["reviewed_at"]) <= c.moment(consent["approved_at"]) < at <
         c.moment(pre["expires"]), "authorization window")


def validate_assessment(reply, pre):
    # Only the new review session can provide the post-manifest binding.
    lines = [line for line in reply.splitlines() if line.startswith("BINDING ")]
    need(len(lines) == 1 and [line for line in reply.splitlines()
         if line.startswith("VERDICT:")] == ["VERDICT: APPROVE"], "missing formal review")
    binding = c.parse(lines[0][8:])
    expected = {key: pre[key] for key in ("unit", "generation", "baseline", "run", "session",
                                           "scope", "candidate", "review_model")}
    need(c.fingerprint(binding) == c.fingerprint(expected), "reviewer binding mismatch")
    return independent.expand(reply, pre["baseline"])


def check_custody(pre, recovery_kind, worker_uid):
    """The consent covers pre, including the choice of local or separate users."""
    personal = worker_uid is None
    keeper = os.geteuid()
    need(pre.get("custody", "separate-users") ==
         ("personal-local" if personal else "separate-users"), "custody mode")
    need(keeper > 0 and type(pre.get("keeper_uid")) is int and pre["keeper_uid"] == keeper
         and type(pre.get("worker_uid")) is int and pre["worker_uid"] > 0
         and pre["worker_uid"] == (keeper if personal else worker_uid)
         and (personal or worker_uid != keeper), "role identity")
    need(recovery_kind == "separate-physical-media" or
         (personal and recovery_kind == "local-restore"), "recovery method")


def admit(bundle, generation, previous, ledger_pin, consent_pin, worker_uid):
    ledger, scope = bundle / "index.json", bundle / "scope.tsv"
    index = c.parse(c.hashed(ledger, ledger_pin))
    need(c.evidence(c.audit(), scope, index["scope"], unit="00a", ledger=ledger,
                    ledger_hash=ledger_pin) == 288, "not an initial scope")
    pre = index["units"]["00a"]["pre"]
    need(pre["generation"] == generation and pre["previous"] == previous, "generation")
    consent = c.parse(c.hashed(bundle / "consent.json", consent_pin))
    permission(consent, pre, v.now())
    reply = subject(bundle, pre, "assessment").decode()
    need(validate_assessment(reply, pre) == scope.read_bytes(), "independent trial matrix")
    restored = c.parse(subject(bundle, pre, "restore_test"))
    check_custody(pre, restored["kind"], worker_uid)
    need(restored["verified"] is True
         and restored["generation"] == generation and restored["plan"] == PLAN
         and c.valid(restored["report"]) and c.valid(restored["clock_source"]), "verified recovery")
    c.attachment(bundle, restored["report"])
    qualification = (bundle / "qualification.json").read_bytes()
    doc, context = proposal(qualification)
    need(restored.get("unit") == "00a" and restored.get("baseline") == pre["baseline"]
         and restored.get("keeper_sha256") == context["toolchain"]["operations"]["vault00.py"],
         "restoration binding")
    baseline = c.parse(c.hashed(bundle / "baselines/00a.json", pre["baseline"]))
    approved = c.approval(baseline, "approved_by")
    need(c.moment(c.parse(qualification)["finished"]) <= approved, "late qualification")
    context["config"]["approval"] = "maintainer"
    doc.update(approved_by="maintainer", approved_at=baseline["approved_at"])
    doc["context"]["config"] = c.fingerprint(context["config"])
    need(c.fingerprint(baseline) == c.fingerprint(doc) and
         c.fingerprint(c.parse(c.attachment(bundle, pre["context"]))) == c.fingerprint(context),
         "approved plan or tool drift")
    return pre, consent, list(c.read_rows(scope.read_bytes(), c.EXPECTED).values()), context


def start_files(out, consent, raw, pre, at):
    permission(consent, pre, at)
    need(c.parse(raw) == consent, "consent bytes")
    objects = out / "objects"
    objects.mkdir(mode=0o700)

    def put(data):
        return v.write(objects / c.digest(data), data)

    auth = put(raw)
    log = dict(consent=auth, run=pre["run"], started_at=at.isoformat())
    stamp = put(v.blob(dict(consent, consent=auth, started_at=log["started_at"], log=put(v.blob(log)))))
    v.write(out / "start.json", v.blob(dict(start=stamp, unit="00a", parents={})))
    return stamp


def facts_for(pre, consent, start, context, rows):
    return dict(candidate=r.BASE, plan=PLAN, legacy=c.V7_CHECKER, pre=c.fingerprint(pre), run=pre["run"],
                b0=context["dependencies"]["local_acceptance"], scope=pre["scope"],
                consent=c.fingerprint(consent), rules=pre["baseline"], limits=context["config"]["effective_limits"],
                tools=context["toolchain"]["operations"], approved=consent["approved_at"], start=start,
                reviewer=pre["roles"][1], qualification=context["requirements"]["qualification"],
                replays=list(c.retests().values()), branches=len({(x[1], x[3].split(":")[1]) for x in rows}),
                repeats=sum(x[2] == "Native" for x in rows), records=len(rows))


def capture(out, rows, facts, reader, alive):
    """No PASS column. Every trial is written before any technical disposition."""
    raw = out / "raw"
    capture_rows = [c.CAPTURE]
    aborted = False
    for index, row in enumerate(rows):
        error = None
        if not aborted:
            try:
                alive()
                observation = reader(row)
                need(observation["detail"]["id"] == row[1:4] and
                     observation["detail"]["qualification"] == facts["qualification"], "trial identity")
            except BaseException as exc:
                aborted = True
                error = dict(type=type(exc).__name__, detail=str(exc)[:1024])
        if aborted:
            observation = dict(observation="interrupted" if error else "not-run", error=error,
                               metrics={"unexpected": ["count", 1]})
        item = "\t".join(row).encode() + b"\n" + v.blob(observation)
        if index == 0:
            raw.mkdir(mode=0o700)
        stamp = v.write(raw / f"{index:04}.txt", item)
        capture_rows.append(row + [stamp])
        if observation.get("detail", {}).get("skipped_injection"):
            aborted = True
    data = "".join("\t".join(row) + "\n" for row in capture_rows).encode()
    pin = v.write(out / "capture.tsv", data)
    need(not aborted, "interrupted; remaining cases marked not-run")
    return pin


def hold_failure(root, ticket, gen, inbox):
    """Never undo a concurrent revocation or silently discard partial files."""
    raw = inbox / "raw"
    if raw.is_dir() and not any(raw.iterdir()):
        v.write(raw / "interrupted.txt", b"Interrupted before first proof.\n")
    try:
        with v.lock(root):
            return v.append(root, v.history(root, ticket), "failed", gen, "interrupted", inbox)
    except (OSError, ValueError):
        other = Path(tempfile.mkdtemp(prefix="00a-failed-", dir=root.parent))
        print("detached failure archive", other, flush=True)
        with v.lock(other):
            return v.append(other, [], "failed", gen, "detached from " + ticket, inbox)


def unchanged_start(started, inventory):
    need(started["kind"] == "started" and "start.json" in started["files"] and
         all(inventory.get(k) == value for k, value in started["files"].items()),
         "started evidence replaced")


def submit(root, ticket, gen, inbox, rows, pin):
    with v.lock(root):
        chain = v.history(root, ticket)
        before = v.inventory(inbox)
        unchanged_start(chain[-1], before)
        need(before["capture.tsv"][1] == pin, "capture replaced")
        records = c.read_rows(c.hashed(inbox / "capture.tsv", pin), c.CAPTURE)
        need([line[:12] for line in records.values()] == rows, "not the approved trials")
        for i, line in enumerate(records.values()):
            name = f"raw/{i:04}.txt"
            need(before[name][1] == line[-1], "raw submission changed")
        return v.append(root, chain, "submitted", gen, "awaiting independent review",
                        inbox, expected=before)


def complete(root, head, source, ledger_pin):
    """Seal independently supplied completion. This code cannot issue a PASS or approval."""
    root = v.clean(root)
    with v.lock(root):
        chain = v.history(root, head)
        need([x["kind"] for x in chain[-3:]] == ["ready", "started", "submitted"], "no submission")
        ready, started, submitted = chain[-3:]
        unchanged_start(started, submitted["files"])
        before = v.inventory(source)
        for name, value in submitted["files"].items():
            need(before.get(name) == value, "submission changed")
        for name, value in ready["files"].items():
            if name != "index.json":
                need(before.get(name) == value, "approved files changed")
        ledger = source / "index.json"
        index = c.parse(c.hashed(ledger, ledger_pin))
        original = root / f"{ready['sequence']:08d}" / "payload/index.json"
        record = index["units"]["00a"]
        need(record["pre"] == c.parse(original.read_bytes())["units"]["00a"]["pre"]
             and c.parse((source / "start.json").read_bytes())["start"] == record["start"]
             and c.moment(record["end"]["stored_at"]) >= c.moment(submitted["recorded"]),
             "submission binding")
        need(c.evidence(c.audit(), source / "scope.tsv", index["scope"], source / "results.tsv",
                        unit="00a", capture=source / "capture.tsv", capture_hash=index["outcome"]["capture"],
                        review_hash=index["outcome"]["review"], ledger=ledger, ledger_hash=ledger_pin) == 288,
             "not an initial completion")
        need(v.inventory(source) == before, "completion changed")
        return v.append(root, chain, "completed", submitted["generation"],
                        "verified external completion", source, expected=before)


def request_trial(channel, row, facts, stores):
    sent_ms = time.time_ns() // 1_000_000
    channel.send(next=row[1:4])
    reply = channel.read()
    received_ms = time.time_ns() // 1_000_000
    need("failure" not in reply, "worker interruption: " + str(reply.get("failure")))
    received = reply["observation"]
    need(received.get("pre") == facts["pre"] and received.get("run") == facts["run"]
         and received.get("trial") == c.fingerprint(row), "trial response binding")
    control = None
    if int(row[1][-3:]) <= 6:
        normal = received["detail"]["normal"]
        frames, bounds = normal.get("runtime"), normal.get("bracket_ms")
        need(isinstance(frames, list) and len(frames) == 4 and isinstance(bounds, list)
             and len(bounds) == 2 and all(type(n) is int for n in bounds), "missing runtime")
        need(int(c.moment(facts["start"]).timestamp()*1000) <= sent_ms <= bounds[0] <=
             bounds[1] <= received_ms, "observation outside request interval")
        control = instrument00.decode([json.dumps(x) for x in frames], *bounds, row[2], stores)
    # Preserve the worker's actual reply; compare against deterministic decoding.
    expected = trials00.trial(row, facts, control)
    expected.update(pre=facts["pre"], run=facts["run"], trial=c.fingerprint(row))
    need(c.fingerprint(received) == c.fingerprint(expected), "response mismatch")
    received["keeper_interval_ms"] = [sent_ms, received_ms]
    return received


def collect(root, head, ledger_pin, consent_pin, path, uid):
    with v.lock(root, shared=True):
        chain = v.history(root, head)
        need(chain and chain[-1]["kind"] == "ready" and not any(
            item["kind"] == "synthetic" for item in chain), "no current ready generation")
    private_clone(r.ROOT)
    with worker00.accept(path, uid) as channel:
        dispatch(root, head, ledger_pin, consent_pin, channel, uid)


def dispatch(root, head, ledger_pin, consent_pin, channel, uid):
    """Check both sources before consuming the authorization."""
    private_clone(r.ROOT)
    peer = channel.read()
    need(peer == {"worker_tools": pins(), "profile": r.instruments()["profile.json"]}, "worker source")
    root = v.clean(root)
    v.apart(root, r.ROOT.resolve())
    with v.lock(root):
        chain = v.history(root, head)
        need(chain and chain[-1]["kind"] == "ready", "no current ready generation")
        ready = chain[-1]
        gen = ready["generation"]
        previous = ready["previous"] if gen > 1 else None
        bundle = root / f"{len(chain):08d}" / "payload"
        pre, consent, rows, context = admit(bundle, gen, previous, ledger_pin, consent_pin, uid)
        need(not any(x["kind"] == "started" and x["reason"] == pre["run"] for x in chain),
             "run already consumed")
        # A durable start consumes this head even on a hard crash.
        inbox = Path(tempfile.mkdtemp(prefix="00a-inbox-", dir=root.parent))
        start = v.now()
        start_files(inbox, consent, c.hashed(bundle / "consent.json", consent_pin), pre, start)
        ticket = v.append(root, chain, "started", gen, pre["run"], inbox)
        print("started receipt", ticket, "inbox", inbox, flush=True)

    def live():
        with v.lock(root, shared=True):
            need(v.history(root, ticket)[-1]["kind"] == "started", "revoked run")
        need(r.instruments()["profile.json"] == context["config"]["profile_sha256"], "profile drift")

    try:
        live()
        facts = facts_for(pre, consent, start.isoformat(), context, rows)
        channel.send(rows=rows, facts=facts, profile=context["config"]["profile_sha256"])
        need(channel.read() == {"prepared": facts["pre"]}, "worker build incomplete")
        stores = []
        capture_pin = capture(inbox, rows, facts,
                              lambda row: request_trial(channel, row, facts, stores), live)
        need(channel.read() == {"done": facts["pre"]}, "incomplete measurement")
        private_clone(r.ROOT)
        need(pins() == context["toolchain"]["operations"], "tool drift")
        live()
        print("unreviewed receipt", submit(root, ticket, gen, inbox, rows, capture_pin))
    except BaseException as exc:
        v.write(inbox / "interruption.json", v.blob(dict(error=type(exc).__name__, time=v.now().isoformat())))
        print("failed receipt", hold_failure(root, ticket, gen, inbox), flush=True)
        raise


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    cmd = parser.add_subparsers(dest="op", required=True)
    draft_cli = cmd.add_parser("proposal")
    draft_cli.add_argument("qualification", type=Path)
    draft_cli.add_argument("destination", type=Path)
    close = cmd.add_parser("complete")
    close.add_argument("private_archive", type=Path)
    close.add_argument("source", type=Path)
    close.add_argument("--head", required=True)
    close.add_argument("--ledger", required=True)
    formal = cmd.add_parser("collect")
    formal.add_argument("private_archive", type=Path)
    formal.add_argument("--socket", type=Path, required=True)
    peer = formal.add_mutually_exclusive_group(required=True)
    peer.add_argument("--worker-uid", type=int)
    peer.add_argument("--personal", action="store_true", help="same-user local development")
    for key in ("head", "ledger", "consent"):
        formal.add_argument("--" + key, required=True)
    args = parser.parse_args()
    if args.op == "complete":
        print(complete(args.private_archive, args.head, args.source, args.ledger))
    elif args.op == "proposal":
        doc, context = proposal(args.qualification.read_bytes())
        dest = args.destination
        dest.mkdir(mode=0o700)
        v.write(dest / "00a.draft.json", v.blob(doc))
        v.write(dest / "context.draft.json", v.blob(context))
        v.write(dest / "scope.draft.tsv", draft.draft()[0].encode())
        print("UNAPPROVED 00a proposal. No start.")
    else:
        collect(args.private_archive, args.head, args.ledger, args.consent, args.socket, args.worker_uid)


if __name__ == "__main__":
    main()
