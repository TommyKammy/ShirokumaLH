"""One-shot lost catalog response on a disposable Lakekeeper stack."""

import http.client
import json
import os
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


class Proxy(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def consume_fault(self):
        try:
            arm.rename(arm.with_suffix(".lost"))
        except FileNotFoundError:
            return False
        if os.getenv("LH_MERGE_HOLD") or (
            os.getenv("LH_ATOMIC_ARM")
            and arm.with_suffix(".lost").read_text() == "after"
            and os.name == "posix"
        ):
            for _ in range(600):
                if arm.with_suffix(".release").exists():
                    if os.getenv("LH_ATOMIC_ARM"):
                        arm.with_suffix(".release").unlink(missing_ok=True)
                    break
                time.sleep(0.1)
        self.close_connection = True
        return True

    def forward(self):
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=90)
        try:
            data = self.rfile.read(int(self.headers.get("Content-Length", 0)))
            headers = {
                k: v for k, v in self.headers.items() if k.lower() != "accept-encoding"
            }
            headers["Accept-Encoding"] = "identity"
            snapshot = (
                self.command == "POST"
                and "/tables/" in self.path
                and b"add-snapshot" in data
            )
            # Audit flushes also add snapshots during long preparations.
            # The only user-table write while dbt is armed is the model MERGE.
            if snapshot and os.getenv("LH_N3_DBT"):
                snapshot = "/tables/t_" in self.path
            target = arm.with_suffix(".table")
            if snapshot and target.exists():
                snapshot = self.path.split("?", 1)[0].endswith(
                    "/tables/" + target.read_text()
                )
            atomic = (
                self.path.endswith("/transactions/commit")
                and os.getenv("LH_ATOMIC_ARM")
                and arm.exists()
            )
            if atomic and arm.read_text() == "before" and self.consume_fault():
                return
            if (
                snapshot
                and not os.getenv("LH_ATOMIC_ARM")
                and os.getenv("LH_BEFORE")
                and self.consume_fault()
            ):
                return
            conn.request(
                self.command,
                self.path,
                data,
                {
                    k: v
                    for k, v in headers.items()
                    if k.lower() not in ("host", "connection")
                },
            )
            response = conn.getresponse()
            body = response.read()
            if (
                os.getenv("LH_GC_HOLD")
                and self.command == "GET"
                and "/tables/t_" in self.path
                and response.status == 200
            ):
                root = json.loads(body)["metadata"]["location"]
                with arm.with_suffix(".roots").open("a") as roots:
                    print(root, file=roots)
                try:
                    arm.rename(arm.with_suffix(".held"))
                    arm.with_suffix(".target").write_text(root)
                except FileNotFoundError:
                    pass
                else:
                    for _ in range(3600):
                        if arm.with_suffix(".release").exists():
                            break
                        time.sleep(0.05)
                    else:
                        arm.with_suffix(".expired").touch()
                        self.send_error(504)
                        return
            if atomic and response.status in (200, 204) and self.consume_fault():
                return
            if snapshot and response.status == 200 and os.getenv("LH_TRACE_FILES"):
                for update in json.loads(data)["updates"]:
                    if update["action"] == "add-snapshot":
                        summary = update["snapshot"]["summary"]
                        if not int(summary.get("deleted-data-files", 0)):
                            continue
                        with Path(os.environ["LH_TRACE_FILES"]).open("a") as trace:
                            print(
                                json.dumps(
                                    [
                                        int(summary.get(k, 0))
                                        for k in (
                                            "deleted-data-files",
                                            "added-data-files",
                                        )
                                    ]
                                ),
                                file=trace,
                            )
            # Lakekeeper supplies its own URI. Keep the client on the test proxy.
            if "/v1/config" in self.path and response.status == 200:
                config = json.loads(body)
                config.get("overrides", {}).pop("uri", None)
                config.get("defaults", {}).pop("uri", None)
                body = json.dumps(config).encode()
            if (
                snapshot
                and response.status == 200
                and not os.getenv("LH_ATOMIC_ARM")
                and not os.getenv("LH_GC_HOLD")
                and not os.getenv("LH_BEFORE")
                and self.consume_fault()
            ):
                return
            self.send_response(response.status)
            for k, v in response.getheaders():
                if k.lower() not in (
                    "connection",
                    "transfer-encoding",
                    "content-length",
                ):
                    self.send_header(k, v)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        finally:
            conn.close()

    do_GET = do_POST = do_DELETE = do_HEAD = do_PUT = forward


if __name__ == "__main__":
    port = int(sys.argv[1])
    arm = Path(sys.argv[2])
    server = ThreadingHTTPServer(("127.0.0.1", 0), Proxy)
    arm.with_suffix(".port").write_text(str(server.server_port))
    server.serve_forever()
