"""macOS-only synthetic restore rehearsal. A second filesystem is NOT a second disk."""
from contextlib import contextmanager
import os
from pathlib import Path
import secrets
import shutil
import subprocess
import tempfile

import vault00 as keeper


def disk(*args, key=None):
    subprocess.run(["/usr/bin/hdiutil", *args], input=key, check=True, timeout=90)


@contextmanager
def mounted(image, mount, key, readonly=False):
    mode = ["-readonly"] if readonly else []
    disk("attach", image, *mode, "-mountpoint", mount, "-nobrowse", "-stdinpass", key=key)
    try:
        keeper.need(mount.stat().st_dev != image.stat().st_dev, "same filesystem")
        if readonly:
            keeper.need(os.statvfs(mount).f_flag & os.ST_RDONLY, "backup is writable")
        yield mount
    finally:
        disk("detach", mount)


def fixture(root):
    root.mkdir(mode=0o700)
    proofs = root / "samples"
    proofs.mkdir()
    for n in range(288):
        keeper.write(proofs / f"{n}.json", keeper.blob(dict(synthetic=True, ordinal=n,
                                                          outcome="failure" if n % 7 == 0 else "test")))
    keeper.write(root / "dummy.txt", b"SYNTHETIC. No evidence or authorizations.\n")


def drill():
    base = Path(tempfile.mkdtemp(prefix="lh-restore-")).resolve()
    image, mount = base / "fixture.dmg", base / "mnt"
    try:
        mount.mkdir()
        key = secrets.token_hex(32).encode()
        disk("create", "-size", "128m", "-fs", "APFS", "-volname", "LH-Disposable",
             "-encryption", "AES-256", "-stdinpass", image, key=key)
        src, archive = base / "input", base / "private"
        fixture(src)
        archive.mkdir(mode=0o700)
        pin = keeper.record(archive, keeper.EMPTY, "synthetic", "disposable", src)
        pin = keeper.record(archive, pin, "revoked", "exercise rejection")
        pin = keeper.record(archive, pin, "synthetic", "exercise renewal", src)
        with mounted(image, mount, key):
            size = keeper.replicate(archive, pin, mount / "backup")
        shutil.rmtree(src)
        shutil.rmtree(archive)
        with mounted(image, mount, key, readonly=True):
            count = keeper.replicate(mount / "backup", pin, base / "restored")
            keeper.need(size == count and count == 581, "file count")
        print("SYNTHETIC ONLY. Encrypted APFS image, detach, read-only remount, restored",
              count, "files. Two generations and one revocation. Not independent media.")
    finally:
        if not os.path.ismount(mount):
            shutil.rmtree(base)


if __name__ == "__main__":
    drill()
