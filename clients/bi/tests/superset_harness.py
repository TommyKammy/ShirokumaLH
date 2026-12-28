"""Start/stop the local Superset fixture server and keep secrets in env only."""

from __future__ import annotations

import os
import secrets
import select
import shutil
import socket
import subprocess
import tempfile
import threading
import time
from pathlib import Path


def _free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def _sanitize(text: str, secrets_list: list[str]) -> str:
    result = text
    for secret in secrets_list:
        if secret:
            result = result.replace(secret, "[REDACTED]")
    return result


class SupersetFixtureServer:
    def __init__(
        self,
        *,
        bi_python: str,
        pat: str,
        repo_root: Path | None = None,
        startup_timeout: float = 120.0,
        shirokumalh_pythonpaths: list[Path] | None = None,
    ) -> None:
        self.bi_python = bi_python
        self.pat = pat
        self.repo_root = (repo_root or Path(__file__).resolve().parents[3]).resolve()
        self.startup_timeout = startup_timeout
        if shirokumalh_pythonpaths is None:
            self.shirokumalh_pythonpaths = [
                self.repo_root / "clients" / "bi" / "tests" / "stubs",
            ]
        else:
            self.shirokumalh_pythonpaths = shirokumalh_pythonpaths
        self.temp_dir: Path | None = None
        self.metadata_db: Path | None = None
        self.admin_user = "admin"
        self.admin_password = "pw_" + secrets.token_urlsafe(24)
        self.second_password: str | None = None
        self.secret_key = secrets.token_hex(32)
        self.port = _free_port()
        self.process: subprocess.Popen[str] | None = None
        self._log_lines: list[str] = []
        self._log_lock = threading.Lock()
        self._pump_thread: threading.Thread | None = None

    @property
    def base_url(self) -> str:
        return f"http://127.0.0.1:{self.port}"

    def _append_log(self, line: str) -> None:
        with self._log_lock:
            self._log_lines.append(line)

    def start(self) -> "SupersetFixtureServer":
        self.temp_dir = Path(tempfile.mkdtemp(prefix="lh-bi-superset-"))
        self.metadata_db = self.temp_dir / "superset.db"
        server_script = Path(__file__).resolve().parent / "superset_server.py"
        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin:/usr/sbin:/sbin"),
            "HOME": str(self.temp_dir),
            "TMPDIR": str(self.temp_dir),
            "LANG": "C.UTF-8",
            "LC_ALL": "C.UTF-8",
            "PYTHONPATH": os.pathsep.join(str(p) for p in self.shirokumalh_pythonpaths),
            "PYTHONUNBUFFERED": "1",
            "PYTHONDONTWRITEBYTECODE": "1",
            "PYTHONWARNINGS": "ignore",
            "NO_PROXY": "127.0.0.1,localhost",
            "no_proxy": "127.0.0.1,localhost",
            "LH_PAT": self.pat,
            "SUPERSET_SECRET_KEY": self.secret_key,
            "LH_BI_METADATA_DB": str(self.metadata_db),
            "LH_BI_PORT": str(self.port),
            "LH_BI_ADMIN_USER": self.admin_user,
            "LH_BI_ADMIN_PASSWORD": self.admin_password,
        }
        if self.second_password:
            env["LH_BI_SECOND_PASSWORD"] = self.second_password
        self.process = subprocess.Popen(
            [self.bi_python, str(server_script)],
            cwd=str(self.repo_root),
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            bufsize=1,
        )
        assert self.process.stdout is not None
        deadline = time.monotonic() + self.startup_timeout
        ready = False
        while time.monotonic() < deadline:
            if self.process.poll() is not None:
                break
            readable, _, _ = select.select([self.process.stdout], [], [], 0.5)
            if not readable:
                continue
            line = self.process.stdout.readline()
            if not line:
                continue
            self._append_log(line.rstrip("\n"))
            if line.startswith("READY "):
                ready = True
                break
        if ready:
            def pump() -> None:
                assert self.process is not None and self.process.stdout is not None
                try:
                    for line in self.process.stdout:
                        self._append_log(line.rstrip("\n"))
                except Exception:
                    pass

            self._pump_thread = threading.Thread(target=pump, daemon=True)
            self._pump_thread.start()
            return self
        if self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.process.kill()
        self.stop()
        tail = "\n".join(self._log_lines[-80:])
        raise RuntimeError(
            "Superset fixture server failed to start:\n"
            + _sanitize(tail, [self.pat, self.admin_password, self.secret_key])
        )

    def read_output(self) -> str:
        with self._log_lock:
            return "\n".join(self._log_lines)

    def stop(self) -> None:
        process = self.process
        if process is not None and process.poll() is None:
            process.terminate()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=5)
        if process is not None and process.stdout is not None:
            try:
                process.stdout.close()
            except Exception:
                pass
        self.process = None
        if self._pump_thread is not None:
            self._pump_thread.join(timeout=2)
            self._pump_thread = None
        if self.temp_dir is not None:
            shutil.rmtree(self.temp_dir, ignore_errors=True)
            self.temp_dir = None
        self.metadata_db = None


__all__ = ["SupersetFixtureServer"]
