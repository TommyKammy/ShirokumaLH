"""Self-contained PEP 517 build backend (stdlib only, no network downloads).

The verification environments do not ship setuptools/pip build backends and
external package acquisition is not allowed.  This backend reads pyproject.toml
using the standard library and produces a standard wheel / sdist with generated
METADATA, entry_points.txt, WHEEL and RECORD.  It intentionally keeps no
prebuilt dist-info metadata in the source tree.
"""

from __future__ import annotations

import base64
import csv
import hashlib
import io
import tarfile
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent


def _load_project() -> dict:
    import tomllib

    with (ROOT / "pyproject.toml").open("rb") as handle:
        data = tomllib.load(handle)
    return data


def _normalize(name: str) -> str:
    return "".join(ch if ch.isalnum() or ch == "-" else "_" for ch in name).lower().replace("-", "_")


def _dist_info_name(project: dict) -> str:
    return f"{_normalize(project['name'])}-{project['version']}.dist-info"


def _metadata_text(project: dict) -> str:
    lines = [
        "Metadata-Version: 2.1",
        f"Name: {project['name']}",
        f"Version: {project['version']}",
    ]
    if project.get("description"):
        lines.append(f"Summary: {project['description']}")
    if project.get("requires-python"):
        lines.append(f"Requires-Python: {project['requires-python']}")
    for dependency in project.get("dependencies", []):
        lines.append(f"Requires-Dist: {dependency}")
    for extra, dependencies in project.get("optional-dependencies", {}).items():
        lines.append(f"Provides-Extra: {extra}")
        for dependency in dependencies:
            lines.append(f'Requires-Dist: {dependency}; extra == "{extra}"')
    return "\n".join(lines) + "\n"


def _entry_points_text(project: dict) -> str:
    sections: list[str] = []
    for group, entries in sorted(project.get("entry-points", {}).items()):
        sections.append(f"[{group}]")
        for name, target in sorted(entries.items()):
            sections.append(f"{name} = {target}")
        sections.append("")
    return "\n".join(sections)


def _wheel_text() -> str:
    return (
        "Wheel-Version: 1.0\n"
        "Generator: shirokumalh-bi-build-backend\n"
        "Root-Is-Purelib: true\n"
        "Tag: py3-none-any\n"
    )


def _package_files() -> list[tuple[str, bytes]]:
    files: list[tuple[str, bytes]] = []
    package = ROOT / "shirokumalh_bi"
    for path in sorted(package.rglob("*.py")):
        if "__pycache__" in path.parts:
            continue
        files.append((path.relative_to(ROOT).as_posix(), path.read_bytes()))
    return files


def _hash_record(data: bytes) -> str:
    digest = hashlib.sha256(data).digest()
    return "sha256=" + base64.urlsafe_b64encode(digest).rstrip(b"=").decode("ascii")


def _build_wheel_bytes() -> tuple[str, bytes]:
    data = _load_project()
    project = data["project"]
    dist_info = _dist_info_name(project)
    wheel_name = f"{_normalize(project['name'])}-{project['version']}-py3-none-any.whl"
    files = _package_files()
    files.append((f"{dist_info}/METADATA", _metadata_text(project).encode("utf-8")))
    files.append((f"{dist_info}/WHEEL", _wheel_text().encode("utf-8")))
    files.append((f"{dist_info}/entry_points.txt", _entry_points_text(project).encode("utf-8")))
    record_rows: list[list[str]] = []
    for name, payload in files:
        record_rows.append([name, _hash_record(payload), str(len(payload))])
    record_name = f"{dist_info}/RECORD"
    record_buffer = io.StringIO()
    writer = csv.writer(record_buffer, lineterminator="\n")
    for row in record_rows:
        writer.writerow(row)
    writer.writerow([record_name, "", ""])
    record_bytes = record_buffer.getvalue().encode("utf-8")
    files.append((record_name, record_bytes))
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w", compression=zipfile.ZIP_DEFLATED) as archive:
        for name, payload in files:
            archive.writestr(name, payload)
    return wheel_name, buffer.getvalue()


def get_requires_for_build_wheel(config_settings=None):  # noqa: ANN001
    return []


def get_requires_for_build_sdist(config_settings=None):  # noqa: ANN001
    return []


def get_requires_for_build_editable(config_settings=None):  # noqa: ANN001
    return []


def prepare_metadata_for_build_wheel(metadata_directory, config_settings=None):  # noqa: ANN001
    data = _load_project()
    project = data["project"]
    dist_info = _dist_info_name(project)
    target = Path(metadata_directory) / dist_info
    target.mkdir(parents=True, exist_ok=True)
    (target / "METADATA").write_text(_metadata_text(project), encoding="utf-8")
    (target / "WHEEL").write_text(_wheel_text(), encoding="utf-8")
    (target / "entry_points.txt").write_text(_entry_points_text(project), encoding="utf-8")
    return dist_info


def build_wheel(wheel_directory, config_settings=None, metadata_directory=None):  # noqa: ANN001
    wheel_name, payload = _build_wheel_bytes()
    target = Path(wheel_directory)
    target.mkdir(parents=True, exist_ok=True)
    (target / wheel_name).write_bytes(payload)
    return wheel_name


def build_sdist(sdist_directory, config_settings=None):  # noqa: ANN001
    data = _load_project()
    project = data["project"]
    base = f"{_normalize(project['name'])}-{project['version']}"
    filename = f"{base}.tar.gz"
    target = Path(sdist_directory)
    target.mkdir(parents=True, exist_ok=True)
    paths: list[Path] = [ROOT / "pyproject.toml", ROOT / "_build_backend.py", ROOT / "README.md"]
    paths.extend(sorted((ROOT / "shirokumalh_bi").rglob("*.py")))
    paths.extend(sorted((ROOT / "tests").rglob("*.py")))
    paths.extend(sorted((ROOT / "tests").rglob("*.mjs")))
    with tarfile.open(target / filename, "w:gz") as archive:
        for path in paths:
            if not path.is_file() or "__pycache__" in path.parts:
                continue
            relative = path.relative_to(ROOT).as_posix()
            archive.add(path, arcname=f"{base}/{relative}")
        payload = _metadata_text(project).encode("utf-8")
        info = tarfile.TarInfo(f"{base}/PKG-INFO")
        info.size = len(payload)
        info.mode = 0o644
        archive.addfile(info, io.BytesIO(payload))
    return filename
