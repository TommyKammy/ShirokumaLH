"""Offline checks on the preview manifest and the actual source tarball."""

import hashlib
import re
import sys
import tarfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
LOCKS = ROOT / "samples/quickstart/locks"


def require(ok, detail):
    if not ok:
        raise ValueError(detail)


def check_versions():
    for profile in ("sql", "notebook", "dbt", "large", "superset"):
        lines = (LOCKS / f"{profile}.txt").read_text().splitlines()
        require(
            lines
            and all(re.fullmatch(r"[a-z0-9.-]+==[\w.+-]+", line) for line in lines),
            profile,
        )
        pinned = dict(line.split("==") for line in lines)
        require(len(lines) == len(pinned), f"duplicate pin in {profile}")
        for line in (LOCKS / f"{profile}.in").read_text().splitlines():
            if line.startswith("-r "):
                base = (LOCKS / line[3:]).with_suffix(".txt")
                require(set(base.read_text().splitlines()) <= set(lines), line)
            else:
                key, value = line.lower().split("==")
                require(pinned[key.split("[")[0]] == value, line)
    refs = re.findall(r"@sha256:[0-9a-f]{64}", (LOCKS / "compose.yaml").read_text())
    require(len(set(refs)) == 4, "expected four pinned container images")


def check_bundle(archive):
    name = archive.name.removesuffix(".tar.gz")
    checksum = archive.with_name(name + ".sha256").read_text().split()[0]
    require(hashlib.sha256(archive.read_bytes()).hexdigest() == checksum, "checksum")
    with tarfile.open(archive) as bundle:
        members = bundle.getmembers()
        for m in members:
            parts = Path(m.name).parts
            require(
                parts[0] == name and ".." not in parts and (m.isfile() or m.isdir()),
                m.name,
            )
            require(
                not set(parts).intersection(
                    {
                        ".git",
                        ".github",
                        "node_modules",
                        "target",
                        "__pycache__",
                        ".venv",
                    }
                ),
                m.name,
            )
        listed = archive.with_name(name + ".files").read_text().splitlines()
        require(
            [m.name.rstrip("/") for m in members] == [s.rstrip("/") for s in listed],
            "file list",
        )
        for path in [
            "LICENSE",
            "README.md",
            "scripts/quickstart.sh",
            "scripts/preview-check.sh",
            "samples/quickstart/analysis.ipynb",
        ]:
            require(bundle.getmember(f"{name}/{path}").isfile(), path)
    print("PASS preview package", name, len(members))


if __name__ == "__main__":
    check_versions()
    check_bundle(Path(sys.argv[1]))
