"""One local 00a measurement peer. No archive paths, approval files or network endpoints."""
import argparse
from contextlib import contextmanager
import ctypes
import os
from pathlib import Path
import socket
import struct

from source00 import private_clone

if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("socket", type=Path)
    peer = parser.add_mutually_exclusive_group(required=True)
    peer.add_argument("--keeper-uid", type=int)
    peer.add_argument("--personal", action="store_true", help="same-user local development")
    args = parser.parse_args()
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


def check_peer(sock, uid):
    # Only the explicit --personal alternative omits the other user's UID.
    if uid is None:
        need(os.geteuid() > 0 and peer_uid(sock) == os.geteuid(), "personal peer identity")
    else:
        separated(sock, uid)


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
    if uid is None:
        need(not path.parent.stat().st_mode & 0o077, "private socket directory required")
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as server:
        server.bind(str(path))
        try:
            mode = 0o600 if uid is None else 0o660
            path.chmod(mode)
            need((uid is None or path.stat().st_gid == path.parent.stat().st_gid) and
                 (path.stat().st_mode & 0o777) == mode, "socket group or mode")
            server.listen(1)
            server.settimeout(300)
            with server.accept()[0] as conn:
                check_peer(conn, uid)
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


def main(args):
    from collect00 import pins
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as conn:
        conn.connect(str(args.socket))
        check_peer(conn, args.keeper_uid)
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
    main(args)
