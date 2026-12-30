"""Fetch pinned NYC TLC Yellow Taxi months into a local directory."""

import hashlib
import sys
from pathlib import Path
from tempfile import NamedTemporaryFile
from urllib.request import urlopen


def inputs(root, fetch=False):
    manifest = Path(__file__).with_name("stage3n_tlc.sha256")
    for i, line in enumerate(manifest.read_text().splitlines()):
        checksum, name = line.split()
        path = root / name
        if fetch and not path.exists():
            month = f"{2019 + i // 12}-{1 + i % 12:02d}"
            url = f"https://d37ci6vzurychx.cloudfront.net/trip-data/yellow_tripdata_{month}.parquet"
            with (
                urlopen(url, timeout=120) as source,
                NamedTemporaryFile(dir=root) as tmp,
            ):
                while chunk := source.read(1024 * 1024):
                    tmp.write(chunk)
                tmp.flush()
                verify(Path(tmp.name), checksum)
                path.hardlink_to(tmp.name)
        verify(path, checksum)
        yield path


def verify(path, checksum):
    with path.open("rb") as src:
        if hashlib.file_digest(src, "sha256").hexdigest() != checksum:
            raise ValueError(f"TLC source mismatch: {path}")


if __name__ == "__main__":
    root = Path(sys.argv[1])
    root.mkdir(parents=True, exist_ok=True)
    for path in inputs(root, True):
        print(path, flush=True)
