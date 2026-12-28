"""One local 00a measurement peer. No archive paths, approval files or network endpoints."""
import argparse
from contextlib import contextmanager
import ctypes
import os
from pathlib import Path
import socket
import struct

import sys
from source00 import private_clone

if __name__ == "__main__" and len(sys.argv) > 1 and not sys.argv[1].startswith("-"):
    # Before any application module reads Git metadata.
    private_clone(Path(__file__).resolve().parents[2])

import instrument00
import rehearse as r
import trials00
from vault00 import blob, need


def peer_uid(sock):
    if hasattr(socket, "SO_PEERCRED"):
        _, uid, _ = struct.unpack("3i", sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
        return uid
    uid, gid = ctypes.c_uint(), ctypes.c_uint()
    need(ctypes.CDLL(None).getpeereid(sock.fileno(), ctypes.byref(uid), ctypes.byref(gid)) == 0,
         "unavailable local peer identity")
    return uid.value


def separated(sock, expected):
    need(expected > 0 and os.geteuid() > 0 and os.geteuid() != expected
         and peer_uid(sock) == expected, "separate non-root operating system users required")


class Channel:
    def __init__(self, conn):
        conn.settimeout(1800)
        self.conn = conn
        self.reader = conn.makefile("rb")

    def send(self, **fields):
        self.conn.sendall(blob(fields))

    def read(self):
        data = self.reader.readline(1024*1024)
        need(data.endswith(b"\n"), "interrupted or oversized local message")
        return r.check.parse(data)


@contextmanager
def accept(path, uid):
    need(not path.exists() and path.parent.stat().st_uid == os.geteuid()
         and not path.parent.stat().st_mode & 0o022, "keeper-controlled socket directory")
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as server:
        server.bind(str(path))
        try:
            path.chmod(0o660)
            need(path.stat().st_gid == path.parent.stat().st_gid and
                 (path.stat().st_mode & 0o777) == 0o660, "socket group or mode")
            server.listen(1)
            server.settimeout(300)
            with server.accept()[0] as conn:
                separated(conn, uid)
                channel = Channel(conn)
                try:
                    yield channel
                finally:
                    channel.reader.close()
        finally:
            path.unlink(missing_ok=True)


def serve(channel, pins):
    # Complete local Git and instrument checks before the keeper creates the start.
    tools = pins()
    channel.send(worker_tools=tools, profile=r.instruments()["profile.json"])
    request = channel.read()
    rows, facts = request["rows"], request["facts"]
    need(facts["tools"] == tools and request["profile"] == r.instruments()["profile.json"],
         "measurement implementation changed")
    need(len(rows) == 288 and r.check.scope_hash(rows) == facts["scope"] and
         r.check.fingerprint([row[1:4]+row[6:10] for row in rows]) == r.check.TRIALS,
         "invalid measurement request")
    with instrument00.prepare() as guest:
        stores = []
        channel.send(prepared=facts["pre"])
        for row in rows:
            need(channel.read() == {"next": row[1:4]}, "trial order")
            need(r.instruments()["profile.json"] == request["profile"], "profile drift")
            sample = instrument00.measure(guest, row[2], stores) if int(row[1][-3:]) <= 6 else None
            observation = trials00.trial(row, facts, sample)
            observation.update(pre=facts["pre"], run=facts["run"], trial=r.check.fingerprint(row))
            channel.send(observation=observation)
    need(pins() == tools, "worker drift")
    channel.send(done=facts["pre"])


def main():
    from collect00 import pins
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("socket", type=Path)
    parser.add_argument("--keeper-uid", type=int, required=True)
    args = parser.parse_args()
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as conn:
        conn.connect(str(args.socket))
        separated(conn, args.keeper_uid)
        channel = Channel(conn)
        try:
            serve(channel, pins)
        except BaseException as exc:
            try:
                channel.send(failure=type(exc).__name__, message=str(exc)[:512])
            except OSError:
                pass
            raise
        finally:
            channel.reader.close()


if __name__ == "__main__":
    main()
