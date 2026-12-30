"""Exercise the actual HTTP handler against a recording fake catalog."""

import http.client
import os
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest.mock import patch

import stage3f_fault as fault


class FaultTest(unittest.TestCase):
    def test_scope(self):
        for before in (True, False):
            for mode in ("atomic", "compact", "dbt"):
                atomic = mode == "atomic"
                with (
                    self.subTest(before=before, mode=mode),
                    tempfile.TemporaryDirectory() as work,
                ):
                    arm = Path(work) / "arm"
                    arm.write_text("before" if before else "after")
                    arm.with_suffix(".release").touch()
                    if mode == "compact":
                        arm.with_suffix(".table").write_text("t_orders")
                    calls = []

                    class Catalog(BaseHTTPRequestHandler):
                        def log_message(self, *args):
                            pass

                        def do_POST(self, calls=calls):
                            self.rfile.read(int(self.headers["Content-Length"]))
                            calls.append(self.path)
                            self.send_response(200)
                            self.end_headers()

                    env = {"LH_N3_DBT": "1"} if mode == "dbt" else {}
                    if before:
                        env["LH_BEFORE"] = "1"
                    if atomic:
                        env["LH_ATOMIC_ARM"] = "1"
                    with (
                        ThreadingHTTPServer(("127.0.0.1", 0), Catalog) as cat,
                        ThreadingHTTPServer(("127.0.0.1", 0), fault.Proxy) as proxy,
                        patch.dict(os.environ, env, clear=True),
                        patch.multiple(
                            fault, arm=arm, port=cat.server_port, create=True
                        ),
                    ):
                        servers = (cat, proxy)
                        for server in servers:
                            threading.Thread(
                                target=server.serve_forever, args=(0.01,), daemon=True
                            ).start()

                        def send(path):
                            c = http.client.HTTPConnection(
                                *proxy.server_address, timeout=3
                            )
                            try:
                                c.request("POST", path, b'{"action":"add-snapshot"}')
                                self.assertEqual(c.getresponse().status, 200)
                            finally:
                                c.close()

                        try:
                            send("/tables/audit")
                            if mode != "dbt":
                                send("/tables/t_other")
                            target = (
                                "/transactions/commit" if atomic else "/tables/t_orders"
                            )
                            self.assertTrue(arm.exists())
                            with self.assertRaises(http.client.RemoteDisconnected):
                                send(target)
                            self.assertTrue(arm.with_suffix(".lost").exists())
                            self.assertEqual(calls.count(target), int(not before))
                            send(target)
                            self.assertEqual(calls.count(target), 1 + int(not before))
                        finally:
                            for server in servers:
                                server.shutdown()
