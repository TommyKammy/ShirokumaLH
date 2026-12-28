"""00a keeper. Serial, create-only receipts. Pins are supplied from outside this tree."""
import argparse
from contextlib import contextmanager
from datetime import datetime
import fcntl
import hashlib
import json
import os
from pathlib import Path
import stat
import tempfile

EMPTY = "0"*64


def need(ok, message):
    if not ok:
        raise ValueError(message)


def now():
    return datetime.now().astimezone()


def blob(obj):
    return (json.dumps(obj, ensure_ascii=False, sort_keys=True, allow_nan=False,
                       separators=(",", ":")) + "\n").encode()


def digest(data):
    return hashlib.sha256(data).hexdigest()


def write(path, data):
    with os.fdopen(os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o400), "wb") as f:
        f.write(data)
        f.flush()
        os.fsync(f.fileno())
    need(path.read_bytes() == data, "readback")
    return digest(data)


def clean(path):
    path = Path(os.path.abspath(path))
    need(path.resolve() == path, "indirect path")
    return path


def apart(a, b):
    need(a != b and a not in b.parents and b not in a.parents, "overlapping storage")


def inventory(path, target=None):
    """Do not dereference entries in a submission. Keep empty dirs out of the format."""
    result = {}

    def visit(fd, prefix):
        names = sorted(os.listdir(fd))
        need(names, "empty directory")
        for name in names:
            key = prefix + name
            need(name.isprintable() and not name.startswith("."), "invalid name")
            info = os.stat(name, dir_fd=fd, follow_symlinks=False)
            flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
            if stat.S_ISDIR(info.st_mode):
                child = os.open(name, flags | os.O_DIRECTORY, dir_fd=fd)
                try:
                    if target:
                        (target / key).mkdir(mode=0o700)
                    visit(child, key + "/")
                finally:
                    os.close(child)
                continue
            need(stat.S_ISREG(info.st_mode) and info.st_nlink == 1, "not a single regular file")
            with os.fdopen(os.open(name, flags, dir_fd=fd), "rb") as src:
                before = os.fstat(src.fileno())
                need(os.path.samestat(info, before) and before.st_nlink == 1, "source replaced")
                data = src.read()
                after = os.fstat(src.fileno())
                need(before.st_ctime_ns == after.st_ctime_ns and before.st_size == len(data), "changed")
            if target:
                write(target / key, data)
            result[key] = [len(data), digest(data)]
        need(names == sorted(os.listdir(fd)), "inventory changed")

    fd = os.open(clean(path), os.O_RDONLY | os.O_NOFOLLOW | os.O_DIRECTORY)
    try:
        visit(fd, "")
    finally:
        os.close(fd)
    return result


@contextmanager
def lock(root, shared=False):
    root = clean(root)
    need(root.is_dir() and not (root.stat().st_mode & 0o077), "private directory required")
    fd = os.open(root, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        fcntl.flock(fd, (fcntl.LOCK_SH if shared else fcntl.LOCK_EX) | fcntl.LOCK_NB)
        yield
        if not shared:
            os.fsync(fd)
    finally:
        os.close(fd)


def history(root, pin, *, recovering=False):
    """An interrupted transaction or unrecognised entry must not look current."""
    prior = EMPTY
    chain = []
    entries = sorted(clean(root).iterdir())
    if recovering:
        entries = [p for p in entries if not p.name.startswith(".pending-")]
    for i, entry in enumerate(entries, 1):
        need(entry.name == f"{i:08d}" and not entry.is_symlink(), "sequence or pending transaction")
        files = inventory(entry)
        need("receipt.json" in files, "missing receipt")
        raw = (entry / "receipt.json").read_bytes()
        item = json.loads(raw)
        need(raw == blob(item) and item["sequence"] == i and item["previous"] == prior,
             "receipt chain")
        expected = {"payload/" + k: v for k, v in item["files"].items()}
        del files["receipt.json"]
        need(files == expected, "sealed files changed")
        prior = digest(raw)
        chain.append(item)
    need(pin == prior, "stale or untrusted head")
    return chain


def append(root, chain, kind, generation, reason, source=None, *, expected=None):
    need(reason.strip() and type(generation) is int and generation > 0, "receipt fields")
    seq = len(chain) + 1
    prev = digest(blob(chain[-1])) if chain else EMPTY
    if source:
        source = clean(source)
        apart(clean(root), source)
        before = inventory(source)
        need(expected is None or expected == before, "changed before commit")
    stage = Path(tempfile.mkdtemp(prefix=".pending-", dir=root))
    files = {}
    if source:
        payload = stage / "payload"
        payload.mkdir(mode=0o700)
        files = inventory(source, payload)
        need(before == files == inventory(payload) == inventory(source), "copy changed")
    receipt = dict(sequence=seq, generation=generation, previous=prev, kind=kind, reason=reason,
                   recorded=now().isoformat(), files=files)
    receipt.update(unit="00a", status=kind)
    pin = write(stage / "receipt.json", blob(receipt))
    dest = root / f"{seq:08d}"
    need(not dest.exists(), "existing receipt")
    stage.rename(dest)
    history(root, pin)
    return pin


def record(root, pin, kind, reason, source=None):
    with lock(root):
        chain = history(root, pin)
        last = chain[-1] if chain else None
        gen = last["generation"] if last else 0
        if kind in ("ready", "synthetic"):
            need(not last or last["kind"] == "revoked", "previous generation still live")
            need(source, "submission required")
            need(all(item["kind"] == kind for item in chain if item["kind"] in ("synthetic", "ready")),
                 "mixed archive purpose")
            gen += 1
        elif kind == "revoked":
            need(last and last["kind"] != kind and not source, "no current generation")
        else:
            raise ValueError("unsupported receipt")
        return append(root, chain, kind, gen, reason, source)


def quarantine(root, pin, reason):
    """Keeper only. Retain interrupted bytes as a sibling, never publish them."""
    with lock(root):
        chain = history(root, pin, recovering=True)
        pending = list(root.glob(".pending-*"))
        need(reason.strip() and len(pending) == 1 and pending[0].is_dir()
             and not pending[0].is_symlink(), "unexpected interruption")
        parked = Path(tempfile.mkdtemp(prefix="invalid-", dir=root.parent))
        pending[0].rename(parked / "interrupted")
        # An unfinished copy cannot authorize work. Revoke a live generation too.
        gen = chain[-1]["generation"] + int(chain[-1]["kind"] == "revoked") if chain else 1
        return append(root, chain, "revoked", gen, f"{reason} | {parked.name}")


def replicate(source, pin, target):
    with lock(source, shared=True):
        return _copy(source, pin, target)


def _copy(source, pin, target):
    source, target = clean(source), clean(target)
    apart(source, target)
    need(not target.exists(), "destination exists")
    need(history(source, pin), "no archive")
    target.mkdir(mode=0o700)
    copied = inventory(source, target)
    need(inventory(target) == copied == inventory(source), "restore mismatch")
    history(target, pin)
    history(source, pin)
    return len(copied)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("synthetic", "ready", "revoked", "verify", "backup", "restore", "quarantine"))
    parser.add_argument("root", type=Path)
    parser.add_argument("--head", required=True)
    parser.add_argument("--source", type=Path)
    parser.add_argument("--destination", type=Path)
    parser.add_argument("--reason")
    args = parser.parse_args()
    if args.action == "quarantine":
        need(args.reason, "reason required")
        print(quarantine(args.root, args.head, args.reason))
    elif args.action == "verify":
        with lock(args.root, shared=True):
            entries = history(args.root, args.head)
        need(entries, "empty")
        print(len(entries), entries[-1]["kind"], entries[-1]["recorded"])
    elif args.action in ("backup", "restore"):
        need(args.destination, "destination required")
        print("verified files", replicate(args.root, args.head, args.destination))
    else:
        need(args.reason, "reason required")
        print(record(args.root, args.head, args.action, args.reason, args.source))


if __name__ == "__main__":
    main()
