"""00a runtime adapter. Only the outer harness changes; both product bundles stay pinned."""
from contextlib import contextmanager
import json
from pathlib import Path
import shutil
import subprocess
from tempfile import TemporaryDirectory

import rehearse as r
from vault00 import need


def harness():
    source = (r.HERE / "probe.mjs").read_text()
    old = 'info[name] = {rows, changes: ticks.length-2, continuous:true, replayMatches:true};'
    new = 'info[name] = {rows, ticks, replay, storageEmpty, store:scratch};'
    need(source.count(old) == source.count('kind:"discard-only"') == 1, "harness drift")
    return source.replace(old, new).replace('kind:"discard-only"', 'kind:"local-00a"').encode()


@contextmanager
def prepare():
    spec = r.profile()
    with TemporaryDirectory(prefix="lh00a-dry-") as mac, \
            TemporaryDirectory(prefix=".lh00a-linux-", dir=Path.home()) as linux:
        work, guest = Path(mac) / "src", Path(linux) / "src"
        work.mkdir()
        guest.mkdir()
        r.isolated_build(work, spec)
        r.verify_build(r.versions(work), spec)
        r.export(guest)
        subprocess.run(("pnpm install --offline --ignore-scripts --frozen-lockfile "
                        "--cpu=arm64 --os=linux --libc=glibc").split(), cwd=guest,
                       env=r.build_env(), check=True)
        (guest / "apps/edge/wasm").mkdir(exist_ok=True)
        shutil.copyfile(work / "apps/edge/wasm/core.wasm", guest / "apps/edge/wasm/core.wasm")
        (guest / "probe.mjs").write_bytes(harness())
        shutil.copyfile(r.HERE / "runtime.mjs", guest / "runtime.mjs")
        shutil.copyfile(r.M / "stage-3f-00a/profile.json", guest / "profile.json")
        yield guest
        r.verify_build(r.versions(work), spec)


def decode(lines, lower, upper, env, previous):
    need(len(lines) == 4, "protocol")
    enter, built, result, leave = map(json.loads, lines)
    spec = r.profile()
    need(result["kind"] == "local-00a" and set(result).intersection(r.check.ENVS) == {env},
         "wrong mode")
    need(built["phase"] == "before" and built["bundles"] == result["bundles"] and
         built["wasm"] == spec["files"]["apps/edge/wasm/core.wasm"], "WASM or bundle")
    for phase, record in (("enter", enter), ("leave", leave)):
        need(record["phase"] == phase and record["env"] == env, "wrong environment")
        need({**record["runtime"], "bundles": built["bundles"]} == spec["runtime"], "runtime")
        need(dict(record["limits"], runner_slots=1) == spec["limits"][env], "effective limits")
    need(lower <= enter["utc_ms"] <= leave["utc_ms"] <= upper and upper-lower <= 5000, "clock")
    sample = result[env]
    store = sample["store"]
    need(sample["storageEmpty"] is True and store.startswith("/data/lh00a-probe-")
         and store not in previous, "new store")
    other = previous[-1] if previous else None
    previous.append(store)
    return dict(ticks=sample["ticks"], replay=sample["replay"], seed=result["seed"],
                storage=[store, other], rows=sample["rows"], hash=r.check.fingerprint(sample["rows"]),
                limits=dict(enter["limits"], runner_slots=1), unit="bytes", policy=spec["limits"][env],
                runtime=[enter, built, result, leave], bracket_ms=[lower, upper])


def measure(guest, env, previous):
    need((guest / "probe.mjs").read_bytes() == harness(), "guest adapter")
    for key, expected in r.instruments().items():
        if key in ("runtime.mjs", "profile.json"):
            need(r.sha(guest / key) == expected, "guest drift")
    # container() also enforces network=none and probes contention for the sole runner slot.
    return decode(*r.container(guest, env, r.profile()), env, previous)
