"""Offline checks on the preview manifest and the actual source tarball."""

import hashlib
import re
import sys
import tarfile
from pathlib import Path


def require(ok, detail):
    if not ok:
        raise ValueError(detail)


def check_versions(bundle, name):
    def read(path):
        member = bundle.getmember(f"{name}/samples/quickstart/locks/{path}")
        require(member.isfile(), path)
        with bundle.extractfile(member) as stream:
            return stream.read().decode()

    for profile in ("sql", "notebook", "dbt", "large", "superset"):
        lines = read(f"{profile}.txt").splitlines()
        require(
            lines
            and all(re.fullmatch(r"[a-z0-9.-]+==[\w.+-]+", line) for line in lines),
            profile,
        )
        pinned = dict(line.split("==") for line in lines)
        require(len(lines) == len(pinned), f"duplicate pin in {profile}")
        for line in read(f"{profile}.in").splitlines():
            if line.startswith("-r "):
                base = Path(line[3:]).with_suffix(".txt")
                require(set(read(base).splitlines()) <= set(lines), line)
            else:
                key, value = line.lower().split("==")
                require(pinned[key.split("[")[0]] == value, line)
    refs = re.findall(r"@sha256:[0-9a-f]{64}", read("compose.yaml"))
    require(len(set(refs)) == 4, "expected four pinned container images")


def check_bundle(archive):
    name = archive.name.removesuffix(".tar.gz")
    checksum, filename = archive.with_name(name + ".sha256").read_text().split()
    require(filename == archive.name, "checksum filename")
    require(hashlib.sha256(archive.read_bytes()).hexdigest() == checksum, "checksum")
    with tarfile.open(archive) as bundle:
        check_versions(bundle, name)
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
            "scripts/quickstart_publication.py",
            "scripts/mart_generation.py",
            "scripts/sales_fixture.py",
            "samples/quickstart/analysis.ipynb",
        ]:
            require(bundle.getmember(f"{name}/{path}").isfile(), path)
    print("PASS preview package", name, len(members))


if __name__ == "__main__":
    check_bundle(Path(sys.argv[1]))
