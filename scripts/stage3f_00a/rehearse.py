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

PLAN = "5136031409b40368f1c2f40a27c04060f8e7f2e2"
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
    for path in ("scripts/check_stage3f.py", "scripts/test_stage3f.py"):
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


def isolated_build(work):
    # Only tracked files from the comparison commit. No working-copy .env or target.
    archive = work.parent / "baseline.tar"
    subprocess.run(["git", "archive", BASE, "-o", archive], cwd=ROOT, check=True)
    subprocess.run(["tar", "-xf", archive, "-C", work], check=True)
    archive.unlink()
    env = build_env()
    for cmd in (
        "pnpm install --offline --frozen-lockfile --ignore-scripts",
        "pnpm --filter @shirokumalh/edge build:node",
        "cargo build --frozen --profile wasm --target wasm32-unknown-unknown -p shirokuma-adapters-cloudflare",
        "cargo build --frozen -p shirokuma-server -j 8",
    ):
        subprocess.run(cmd.split(), cwd=work, env=env, check=True, stdout=sys.stderr)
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
        "instruments": {f.name: sha(f) for f in (HERE / "probe.mjs", HERE / "rehearse.py")},
        "tools": tools,
        "host": platform.platform(), "visible_cpus": os.cpu_count(),
        "free_bytes": shutil.disk_usage(work).free, "clock": time.get_clock_info("monotonic").implementation,
        "process_cpu_seconds": list(resource.getrlimit(resource.RLIMIT_CPU)),
        "process_rss_limit": list(resource.getrlimit(resource.RLIMIT_RSS)),
        "formal_limits_verified": False,
    }


def exercise(work):
    before = versions(work)
    print(json.dumps({"preflight_only": before}, sort_keys=True), flush=True)
    safe = dict(PATH=os.environ["PATH"], HOME=str(work), TMPDIR=str(work))
    first = None
    for repeat in (1, 2):
        lines = run("node", HERE / "probe.mjs", cwd=work, env=safe, timeout=90).splitlines()
        require(len(lines) == 2, "probe protocol")
        compiled, observed = map(json.loads, lines)
        require(compiled["phase"] == "before" and compiled["bundles"] == observed["bundles"]
                and compiled["wasm"] == before["files"]["apps/edge/wasm/core.wasm"], "probe identity")
        if first is None:
            first = compiled
        require(first == compiled, "bundle drift")
        require(observed["kind"] == "discard-only", "rehearsal only")
        for env in check.ENVS:
            record = observed[env]
            compare(observed["seed"], record["rows"])
            counterexamples(record["rows"])
            require(record["continuous"] and record["replayMatches"] and
                    record["changes"] == 4, "log continuity")
        print(json.dumps({"discarded_iteration": repeat, "compilation": compiled,
                          "checks": ["Native", "Workers local", "reference", "log", "replay", "roles", "grants", "negative controls"]}))
    after = versions(work)
    for key in ("files", "instruments", "tools"):
        require(before[key] == after[key], "changed " + key)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.parse_args()
    verify_plan()
    with tempfile.TemporaryDirectory(prefix="lh00a-dry-") as tmp:
        work = Path(tmp) / "src"
        work.mkdir()
        isolated_build(work)
        exercise(work)
    require(not Path(tmp).exists(), "cleanup")
    print("DISCARDED. No formal collection, sign-off, deployment or billing.")


if __name__ == "__main__":
    main()
