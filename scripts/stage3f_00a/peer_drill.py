"""Synthetic IPC test with two non-root UIDs in an offline disposable Linux guest."""
from contextlib import nullcontext
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
from unittest.mock import patch

IMAGE = "sha256:57cd7c3a7a273101a6485ba99423ee568157882804b1124b4dd04266317710de"
BASE = Path("/test/socket")
SOCKET = BASE / "channel"
PRIVATE = Path("/test/private")


def guest(role):
    # The fixture image has neither a repository nor Git. Only the import-time
    # Git version is mocked here. No actual build, identity or ledger is used.
    with patch("subprocess.check_output", return_value="synthetic"):
        import test_operations as test
    import worker00 as worker
    import collect00 as keeper
    import vault00 as vault
    import instrument00 as instrument
    need = vault.need
    if role == "reader":
        for op in (lambda: (PRIVATE / "receipt").read_bytes(),
                   lambda: (PRIVATE / "receipt").unlink(),
                   lambda: (PRIVATE / "extra").write_text("x")):
            try:
                op()
            except PermissionError:
                continue
            raise ValueError("keeper data accessible")
        print("Worker denied read, delete, add in the isolated keeper directory.")
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as conn:
            conn.connect(str(SOCKET))
            worker.separated(conn, 1001)
            channel = worker.Channel(conn)
            with channel.reader, patch.object(instrument, "prepare", return_value=nullcontext(None)), \
                    patch.object(instrument, "measure", side_effect=test.sample_envelope):
                worker.serve(channel, lambda: {"sample": 1})
        return
    need(role == "keeper", "unknown fixture role")
    PRIVATE.mkdir(mode=0o700)
    vault.write(PRIVATE / "receipt", b"fixture")
    BASE.mkdir()
    BASE.chmod(0o2710)
    rows = test.matrix()
    facts = test.inputs(rows)
    with worker.accept(SOCKET, 1002) as channel:
        profile = test.r.instruments()["profile.json"]
        need(channel.read() == {"worker_tools": facts["tools"], "profile": profile}, "worker tools")
        channel.send(rows=rows, facts=facts, profile=profile)
        need(channel.read() == {"prepared": facts["pre"]}, "preparation")
        stores = []
        for row in rows:
            proof = keeper.request_trial(channel, row, facts, stores)
            need(proof["metrics"]["unexpected"] == ["count", 0], "observation")
        need(channel.read() == {"done": facts["pre"]}, "end")
        need((PRIVATE / "receipt").read_bytes() == b"fixture", "keeper drift")
        print("Keeper 1001, worker 1002. All 288 synthetic IPC requests and observations match.")


def run(*cmd):
    docker = ["docker", "--host", "unix://" + str(Path.home() / ".colima/shirokumalh/docker.sock")]
    safe = {k: os.environ[k] for k in ("HOME", "PATH")}
    return subprocess.check_output([*docker, *cmd], env=safe, timeout=60, text=True).strip()


def drill():
    root = Path(__file__).resolve().parents[2]
    with tempfile.TemporaryDirectory(dir=Path.home(), prefix=".lh-mock-") as tmp:
        work = Path(tmp) / "repo"
        src = "scripts/stage3f_00a"
        doc = "docs/measurements/stage-3f-00a"
        paths = subprocess.check_output(["git", "ls-files", "--", src, doc], cwd=root, text=True).splitlines()
        paths += ["scripts/check_stage3f.py", "docs/measurements/stage-3f-v81.tsv",
                  "docs/measurements/stage-3f-v8-retests.tsv"]
        for path in paths:
            (work / path).parent.mkdir(exist_ok=True, parents=True)
            shutil.copyfile(root / path, work / path)
        cid = run("create", "--network=none", "--pull=never", "--read-only", "--cap-drop=ALL",
                  "--security-opt=no-new-privileges", "--user=1001:1001",
                  "--tmpfs=/test:rw,uid=1001,gid=1001,mode=0750,size=16m",
                  "--memory=256m", "--cpus=1", "--pids-limit=24", "--mount",
                  f"type=bind,src={work},dst=/src,readonly", "-w", "/src/" + src, IMAGE,
                  "python", "-B", "peer_drill.py", "keeper")
        try:
            run("start", cid)
            run("exec", cid, "python", "-B", "-c",
                "import time,os\nfor _ in range(200):\n if os.path.exists('/test/socket/channel'): break\n"
                " time.sleep(.025)\nelse: raise TimeoutError('no local socket')")
            print(run("exec", "-u", "1002:1001", cid, "python", "-B", "peer_drill.py", "reader"))
            if run("wait", cid) != "0":
                raise ValueError("guest failure")
        finally:
            try:
                print(run("logs", cid))
            finally:
                run("rm", "-f", cid)


if __name__ == "__main__":
    if len(sys.argv) == 1:
        drill()
    elif Path("/.dockerenv").exists():
        guest(sys.argv[1])
    else:
        raise SystemExit("guest entry requires disposable container")
