"""00a disposable local rehearsal. Never creates an approved scope, evidence or sign-off."""
import argparse
from decimal import Decimal
import hashlib
import json
import os
from pathlib import Path
import platform
import resource
import shutil
import subprocess
import sys
import tempfile
import time

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(HERE.parent))
import check_stage3f as check

PLAN = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
BASE = "f9d63d40fba86b7b6c8046cd501d9d4a62ff7ddb"
LEGACY = "853c01709b876d9ac615a6ac0a9870339cf98a10"
M = ROOT / "docs/measurements"
SEED = 810033
ORACLE = "7c63ae6d324da2bd36915d231510644f3ff5541e6d216e33947fb197ebebf8c8"


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def sha(path):
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def run(*args, cwd=ROOT, **kwargs):
    return subprocess.check_output(args, cwd=cwd, text=True, **kwargs).strip()


def verify_plan():
    for path in ("scripts/check_stage3f.py", "scripts/test_stage3f.py", "scripts/test_stage3f_personal.py"):
        require(sha(ROOT / path) == check.digest(subprocess.check_output(
            ["git", "show", PLAN + ":" + path], cwd=ROOT)), path)
    conditions = check.audit()
    require(len(conditions["00a"]) == 33, "00a coverage")
    require(BASE in (ROOT / "docs/plans/stage-3f.md").read_text(), "base")
    require("2026-12-27 JST に利用者がローカル成果を正式に受け入れた" in
            (M / "stage-3e-01b-0.md").read_text(), "B-0")
    require(not run("git", "diff", "--name-only", BASE, PLAN, "--", "apps", "crates",
                    "deploy", "tools", "native", "Cargo.lock", "pnpm-lock.yaml"), "product drift")
    return conditions["00a"]


def reference():
    # Independent, fixed decimal series. Do not read the generator's output to derive expected rows.
    values = "1.70 3.07 4.44 -5.81 7.18 8.55 9.92 -11.29 12.66 14.03 15.40 -16.77"
    return [[i, int(Decimal(v)*100), "return" if v.startswith("-") else "sale",
             "integer", "integer", "text"] for i, v in enumerate(values.split(), 1)]


def compare(seed, rows):
    require(type(seed) is int and seed == SEED, "seed")
    require(len(rows) == 12, "count")
    require(rows == reference(), "row or type")
    require(sum(r[1] for r in rows) == 4308, "amount")
    require(check.fingerprint(rows) == ORACLE, "canonical hash")


def synthetic_limits(values):
    # This only exercises rejection of unknown quantities. These are not host limits.
    for key in ("cpu", "memory", "storage", "spill", "concurrency"):
        require(type(values.get(key)) is int and values[key] > 0, "missing " + key)


def rejects(reason, fn, *args):
    try:
        fn(*args)
    except ValueError as e:
        require(str(e) == reason, "wrong rejection " + str(e))
    else:
        raise ValueError("accepted " + reason)


def counterexamples(rows):
    rejects("seed", compare, SEED + 1, rows)
    for i in (0, 5, 11):
        rejects("count", compare, SEED, rows[:i] + rows[i+1:])
    for index, value in ((1, 171), (3, "text")):
        changed = [row.copy() for row in rows]
        changed[0][index] = value
        rejects("row or type", compare, SEED, changed)
    rejects("row or type", compare, SEED, list(reversed(rows)))
    synthetic = dict(cpu=1, memory=2, storage=3, spill=4, concurrency=1)
    synthetic_limits(synthetic)
    for missing in synthetic:
        rejects("missing " + missing, synthetic_limits,
                {k: v for k, v in synthetic.items() if k != missing})


def build_env():
    env = {k: os.environ[k] for k in ("PATH", "HOME", "TMPDIR", "USER", "CARGO_HOME",
                                       "RUSTUP_HOME", "PNPM_HOME") if k in os.environ}
    env.update(CARGO_NET_OFFLINE="true", COREPACK_ENABLE_NETWORK="0", CI="1")
    return env


def profile():
    data = (M / "stage-3f-00a/profile.json").read_bytes()
    require(check.digest(data) == "771d6bc24c9d3bc6a490f3b186c7f27bd07db01078433d03622338fbb28bee69",
            "unreviewed profile")
    return json.loads(data)


def export(work):
    # Only tracked files from the comparison commit. No working-copy .env or target.
    archive = work.parent / "baseline.tar"
    subprocess.run(["git", "archive", BASE, "-o", archive], cwd=ROOT, check=True)
    subprocess.run(["tar", "-xf", archive, "-C", work], check=True)
    archive.unlink()


def isolated_build(work, spec):
    export(work)
    env = build_env()
    for cmd in (
        "pnpm install --offline --frozen-lockfile --ignore-scripts",
        "pnpm --filter @shirokumalh/edge build:node",
        "cargo build --frozen --profile wasm --target wasm32-unknown-unknown -p shirokuma-adapters-cloudflare",

    ):
        subprocess.run(cmd.split(), cwd=work, env=env, check=True, stdout=sys.stderr)
    # Rebuild the comparison binary with no incremental object names or debug paths.
    require(set(spec["build"]) == {"CARGO_INCREMENTAL", "CARGO_PROFILE_DEV_DEBUG",
                                  "RUSTFLAGS", "SOURCE_DATE_EPOCH"}, "build keys")
    opts = {k: v.format(root=work.resolve()) for k, v in spec["build"].items()}
    subprocess.run("cargo build --frozen -j 7 -p shirokuma-server".split(), cwd=work,
                   env={**env, **opts}, check=True, stdout=sys.stderr)
    wasm = work / "apps/edge/wasm/core.wasm"
    wasm.parent.mkdir(exist_ok=True)
    shutil.copyfile(work / "target/wasm32-unknown-unknown/wasm/shirokuma_adapters_cloudflare.wasm", wasm)


def versions(work):
    paths = ["Cargo.lock", "pnpm-lock.yaml", "apps/edge/dist/node-server.mjs",
             "apps/edge/wasm/core.wasm", "target/debug/shirokuma-server"]
    tools = {}
    for name in ("node", "pnpm", "cargo", "rustc", sys.executable):
        path = Path(shutil.which(name)).resolve()
        tools["python" if name == sys.executable else name] = {
            "version": run(name, "--version", cwd=work, env=build_env()), "sha256": sha(path)}
    for name in ("rustc", "cargo"):
        binary = run("rustup", "which", name, cwd=work, env=build_env())
        tools[name]["toolchain_sha256"] = sha(Path(binary))
    return {
        "B-0": {"local_only": True, "source": sha(M / "stage-3e-01b-0.md")},
        "seed": SEED, "oracle": ORACLE, "business_reference": LEGACY,
        "base": BASE, "plan": PLAN, "registry": check.LOCK, "sources": check.SOURCES,
        "files": {name: sha(work / name) for name in paths},
        "instruments": {f.name: sha(f) for f in (HERE / "probe.mjs", HERE / "runtime.mjs", HERE / "rehearse.py")},
        "tools": tools,
        "host": platform.platform(), "visible_cpus": os.cpu_count(),
        "free_bytes": shutil.disk_usage(work).free, "clock": time.get_clock_info("monotonic").implementation,
        "process_cpu_seconds": list(resource.getrlimit(resource.RLIMIT_CPU)),
        "process_rss_limit": list(resource.getrlimit(resource.RLIMIT_RSS)),
        "formal_limits_verified": False,
    }


def verify_build(snapshot, spec):
    for key in ("host", "tools", "files"):
        require(snapshot[key] == spec[key], "build drift: " + key)


def container(work, env, spec):
    # Never inherit a remote Docker context. No socket, host home or credentials in the guest.
    docker = ["docker", "--host", "unix://" + str(Path.home() / ".colima/shirokumalh/docker.sock")]
    safe = {"PATH": os.environ["PATH"], "HOME": str(Path.home())}
    machine = run(*docker, "info", "--format", "{{.NCPU}} {{.MemTotal}} {{.ServerVersion}}", env=safe)
    require(machine == "4 8309272576 28.4.0", "VM drift")
    args = [*docker, "create", "--pull=never", "--name=lh-00a-local-slot",
            "--network=none", "--read-only", "--cap-drop=ALL", "--security-opt=no-new-privileges",
            "--user=1000:1000", "--cpus=2", "--memory=2g", "--memory-swap=2g", "--pids-limit=128",
            "--tmpfs=/data:rw,size=256m", "--tmpfs=/spill:rw,size=128m",
            "--mount", f"type=bind,src={work},dst=/src,readonly", "-w", "/src",
            "-e", "HOME=/data", "-e", "TMPDIR=/spill", "-e", "LH_PLATFORM=" + env,
            spec["image"], "node", "runtime.mjs"]
    cid = run(*args, env=safe)
    try:
        # The daemon reserves the same name across processes for both environments.
        second = subprocess.run(args, capture_output=True, text=True, env=safe)
        if not second.returncode:
            run(*docker, "rm", second.stdout.strip(), env=safe)
            raise ValueError("slot conflict accepted")
        require("already in use" in second.stderr and cid in second.stderr, "slot conflict")
        lower = time.time_ns() // 1000000
        start = time.monotonic_ns()
        output = run(*docker, "start", "-a", cid, env=safe, timeout=90)
        upper = time.time_ns() // 1000000
        require(abs((upper - lower) - (time.monotonic_ns() - start) / 1e6) < 100, "host clock")
        require(run(*docker, "inspect", "--format", "{{.State.ExitCode}} {{.State.OOMKilled}} {{.Image}}",
                    cid, env=safe) == "0 false " + spec["image"], "container failure")
        return output.splitlines(), lower, upper
    finally:
        run(*docker, "rm", "-f", cid, env=safe)


def validate(lines, lower, upper, env, spec):
    require(len(lines) == 4, "probe protocol")
    entry, compiled, observed, leave = map(json.loads, lines)
    for phase, sample in (("enter", entry), ("leave", leave)):
        require(sample["phase"] == phase and sample["env"] == env, "environment")
        measured = dict(sample["limits"], runner_slots=1)
        require(check.fingerprint(measured) == check.fingerprint(spec["limits"][env]), "limits")
        require({**sample["runtime"], "bundles": compiled["bundles"]} == spec["runtime"], "runtime")
    require(lower <= entry["utc_ms"] <= leave["utc_ms"] <= upper and upper-lower <= 5000, "clock")
    require(compiled["phase"] == "before" and compiled["bundles"] == observed["bundles"]
            and compiled["wasm"] == spec["files"]["apps/edge/wasm/core.wasm"], "probe identity")
    require(observed["kind"] == "discard-only" and set(observed).intersection(check.ENVS) == {env},
            "rehearsal only")
    record = observed[env]
    compare(observed["seed"], record["rows"])
    counterexamples(record["rows"])
    require(record["continuous"] and record["replayMatches"] and record["changes"] == 4,
            "log continuity")
    return {"environment": env, "limits": measured, "host_bracket_ms": upper-lower,
            "checks": ["runtime", "slot", "reference", "log", "replay", "roles", "grants", "negative controls"]}


def instruments():
    return {path.name: sha(path) for path in (HERE / "probe.mjs", HERE / "runtime.mjs",
            HERE / "rehearse.py", M / "stage-3f-00a/profile.json")}


def exercise(work, spec, pinned):
    before = versions(work)
    require(instruments() == pinned, "instrument drift")
    print(json.dumps({"preflight_only": before, "pinned": pinned}, sort_keys=True), flush=True)
    verify_build(before, spec)
    # A separate, shareable export for Linux dependencies. Never mount the macOS build.
    with tempfile.TemporaryDirectory(prefix=".lh00a-linux-", dir=Path.home()) as temp:
        guest = Path(temp) / "src"
        guest.mkdir()
        export(guest)
        subprocess.run(("pnpm install --offline --ignore-scripts --frozen-lockfile "
                        "--cpu=arm64 --os=linux --libc=glibc").split(), cwd=guest, env=build_env(),
                       check=True, stdout=sys.stderr)
        (guest / "apps/edge/wasm").mkdir(exist_ok=True)
        shutil.copyfile(work / "apps/edge/wasm/core.wasm", guest / "apps/edge/wasm/core.wasm")
        for path in (HERE / "probe.mjs", HERE / "runtime.mjs", M / "stage-3f-00a/profile.json"):
            shutil.copyfile(path, guest / path.name)
        for repeat in (1, 2):
            for env in check.ENVS:
                for name in ("probe.mjs", "runtime.mjs", "profile.json"):
                    require(sha(guest / name) == pinned[name], "guest drift: " + name)
                summary = validate(*container(guest, env, spec), env, spec)
                print(json.dumps({"discarded_iteration": repeat, **summary}, ensure_ascii=False))
    after = versions(work)
    verify_build(after, spec)
    require(before["instruments"] == after["instruments"] and instruments() == pinned, "changed instruments")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.parse_args()
    verify_plan()
    with tempfile.TemporaryDirectory(prefix="lh00a-dry-") as tmp:
        work = Path(tmp) / "src"
        work.mkdir()
        pinned = instruments()
        spec = profile()
        require(instruments() == pinned, "profile drift")
        isolated_build(work, spec)
        exercise(work, spec, pinned)
    require(not Path(tmp).exists(), "cleanup")
    print("DISCARDED. No formal collection, sign-off, deployment or billing.")


if __name__ == "__main__":
    main()
