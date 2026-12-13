"""疑似端末で CLI の複数行入力・EOF と処理中の Ctrl+C を確認する。"""
import os
from pathlib import Path
import pty
import select
import subprocess
import sys
import time


def until(fd, needle):
    deadline = time.monotonic() + 30
    seen = b""
    while needle not in seen:
        timeout = deadline - time.monotonic()
        if timeout <= 0 or not select.select([fd], [], [], timeout)[0]:
            raise TimeoutError("CLI response timed out")
        data = os.read(fd, 4096)
        if not data:
            raise EOFError("CLI exited")
        seen += data
    return seen


def run(interrupt):
    cmd = sys.argv[1:]
    if interrupt:
        cmd[1:1] = ["--import", Path(__file__).resolve().with_name("hold-response.mjs").as_uri()]
    master, slave = pty.openpty()
    child = subprocess.Popen(cmd, stdin=slave, stdout=slave, stderr=slave)
    os.close(slave)
    try:
        until(master, b"shirokumalh> ")
        if interrupt:
            os.write(master, b"SELECT 42; USE ROLE ACCOUNTADMIN;\r")
            until(master, b"test: waiting for interrupt")
            os.write(master, b"\x03")
            assert child.wait(timeout=10) == 130
        else:
            os.write(master, b"SELECT 40 +\r")
            until(master, b"... ")
            os.write(master, b"2 AS ANSWER;\r")
            received = until(master, b"shirokumalh> ")
            assert b"42" in received and b"ANSWER" in received
            os.write(master, b"\x04")
            assert child.wait(timeout=5) == 0
    finally:
        os.close(master)
        if child.poll() is None:
            child.kill()
            child.wait()


run(False)
run(True)
