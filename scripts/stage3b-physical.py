#!/usr/bin/env python3
"""Physical read-back verification for the Stage 3B local engine trial.

Reads only local copies of the actual bucket objects produced by the Node
orchestrator (and, for source, actually downloaded from local SeaweedFS).
Checks manifests with fastavro, Parquet rows with the preinstalled DuckDB CLI,
transfer parts, shared CLONE objects, history and relocation invariants.
"""
from __future__ import annotations

import argparse
import copy
import gzip
import hashlib
import io
import json
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

import fastavro

BUCKET_RE = re.compile(r"[a-z0-9][a-z0-9-]{1,61}[a-z0-9]")
SAFE_KEY_RE = re.compile(r"[A-Za-z0-9_./-]+")


class VerifyError(Exception):
    pass


class Checks:
    def __init__(self) -> None:
        self.checks: list[dict] = []
        self.failures: list[dict] = []

    def check(self, name: str, condition: bool, detail=None) -> None:
        entry = {"name": name, "ok": bool(condition)}
        if detail is not None:
            entry["detail"] = detail
        self.checks.append(entry)
        if not condition:
            self.failures.append({"name": name, "detail": detail})

    def require(self, condition: bool, name: str, detail=None) -> None:
        self.check(name, condition, detail)
        if not condition:
            raise VerifyError(f"{name}: {detail!r}" if detail is not None else name)


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def parse_s3_uri(uri: str, expected_bucket: str | None = None) -> tuple[str, str]:
    if not isinstance(uri, str) or not uri.startswith("s3://"):
        raise VerifyError(f"not an s3 URI: {uri!r}")
    rest = uri[5:]
    if "/" not in rest:
        raise VerifyError(f"s3 URI has no key: {uri!r}")
    bucket, key = rest.split("/", 1)
    if not BUCKET_RE.fullmatch(bucket):
        raise VerifyError(f"invalid bucket in URI: {uri!r}")
    if not key or not SAFE_KEY_RE.fullmatch(key) or any(p in ("", ".", "..") for p in key.split("/")):
        raise VerifyError(f"unsafe key in URI: {uri!r}")
    if expected_bucket is not None and bucket != expected_bucket:
        raise VerifyError(f"foreign bucket {bucket} (expected {expected_bucket}) in {uri}")
    return bucket, key


def decode_metadata(raw: bytes) -> tuple[dict, bool]:
    compressed = raw.startswith(b"\x1f\x8b")
    try:
        doc = json.loads(gzip.decompress(raw) if compressed else raw)
    except (OSError, ValueError) as exc:
        raise VerifyError(f"invalid table metadata: {exc}") from exc
    if not isinstance(doc, dict) or doc.get("format-version") != 2:
        raise VerifyError("expected Iceberg format-version 2 metadata")
    if doc.get("statistics") or doc.get("partition-statistics"):
        raise VerifyError("statistics files are not supported by restore_iceberg.py")
    return doc, compressed


def avro_records(raw: bytes, expected_content: str = "data") -> list[dict]:
    reader = fastavro.reader(io.BytesIO(raw))
    if reader.codec != "null":
        raise VerifyError(f"expected uncompressed Avro, got codec {reader.codec!r}")
    content = reader.metadata.get("content", "data")
    if isinstance(content, bytes):
        content = content.decode()
    if content != expected_content:
        raise VerifyError(f"unexpected Avro content metadata: {content!r}")
    return list(reader)


def table_root_key(doc: dict, bucket: str, metadata_key: str) -> str:
    location = doc.get("location")
    _, loc_key = parse_s3_uri(location, bucket)
    root = loc_key.rstrip("/") + "/"
    if not metadata_key.startswith(root) or metadata_key == root:
        raise VerifyError(f"metadata {metadata_key} is outside table location {loc_key}")
    return root


def normalize_metadata(doc: dict) -> str:
    value = copy.deepcopy(doc)
    value["table-uuid"] = "<table-uuid>"
    value["location"] = "<location>"
    for entry in value.get("metadata-log", []) or []:
        entry["metadata-file"] = "<metadata-file>"
    for snapshot in value.get("snapshots", []) or []:
        snapshot["manifest-list"] = "<manifest-list>"
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False)


def contains_text(value, needle: str) -> bool:
    if isinstance(value, str):
        return needle in value
    if isinstance(value, bytes):
        return needle.encode() in value
    if isinstance(value, dict):
        return any(contains_text(k, needle) or contains_text(v, needle) for k, v in value.items())
    if isinstance(value, (list, tuple)):
        return any(contains_text(item, needle) for item in value)
    return False


def string_values(value):
    if isinstance(value, str):
        yield value
    elif isinstance(value, dict):
        for key, item in value.items():
            yield from string_values(key)
            yield from string_values(item)
    elif isinstance(value, (list, tuple)):
        for item in value:
            yield from string_values(item)


def sort_rows(rows: list[list[str | None]]) -> list[list[str | None]]:
    return sorted(rows, key=lambda row: (int(row[0]) if row[0] is not None else -1, str(row[1])))


def object_file(objects_dir: Path, key: str) -> Path:
    _, safe = parse_s3_uri("s3://bucket/" + key)
    path = objects_dir / safe
    if not path.is_file() or path.is_symlink():
        raise VerifyError(f"missing object file: {key}")
    if not path.resolve().is_relative_to(objects_dir.resolve()):
        raise VerifyError(f"object escapes directory: {key}")
    return path


def verify_objects_dir(backup_dir: Path, object_hashes: dict[str, str]) -> None:
    objects_dir = backup_dir / "objects"
    expected = set(object_hashes)
    for key, checksum in object_hashes.items():
        path = object_file(objects_dir, key)
        actual = sha256(path.read_bytes())
        if actual != checksum:
            raise VerifyError(f"object checksum mismatch for {key}")
    seen: set[str] = set()
    for root, dirs, files in os.walk(objects_dir, followlinks=False):
        base = Path(root)
        for name in dirs + files:
            child = base / name
            if child.is_symlink():
                raise VerifyError(f"symlink in backup objects: {child}")
        for name in files:
            rel = (base / name).relative_to(objects_dir).as_posix()
            seen.add(rel)
    if seen != expected:
        extra = sorted(seen - expected)[:5]
        missing = sorted(expected - seen)[:5]
        raise VerifyError(f"backup objects != index (extra={extra}, missing={missing})")


def verify_parts(stage_output: Path, target_bucket: str, object_hashes: dict[str, str]) -> dict:
    index_path = stage_output / "index.json"
    index = json.loads(index_path.read_text())
    if index.get("bucket") != target_bucket:
        raise VerifyError("stage output bucket mismatch")
    if index.get("objects") != object_hashes:
        raise VerifyError("stage output objects != read-back objects")
    parts = index.get("parts")
    if not isinstance(parts, list) or not parts:
        raise VerifyError("missing transfer parts")
    objects_dir = stage_output / "objects"
    covered: dict[str, list[tuple[int, int]]] = {key: [] for key in object_hashes}
    chunk_total = 0
    byte_total = 0
    item_total = 0
    cached: dict[str, bytes] = {}
    for part_number, summary in enumerate(parts):
        rel = summary.get("path")
        if rel != f"parts/{part_number:06d}.json":
            raise VerifyError(f"unexpected part path {rel!r}")
        path = stage_output / rel
        raw = path.read_bytes()
        if len(raw) != summary.get("size") or sha256(raw) != summary.get("sha256"):
            raise VerifyError(f"part summary mismatch: {rel}")
        doc = json.loads(raw)
        if (
            doc.get("format") != 1
            or doc.get("bucket") != target_bucket
            or doc.get("part") != part_number
            or not isinstance(doc.get("items"), list)
        ):
            raise VerifyError(f"invalid part document: {rel}")
        items = doc["items"]
        if len(items) != summary.get("items") or sum(i["length"] for i in items) != summary.get("bytes"):
            raise VerifyError(f"part item/byte summary mismatch: {rel}")
        for item in items:
            key = item.get("key")
            if key not in object_hashes:
                raise VerifyError(f"part references unknown key {key!r}")
            digest = object_hashes[key]
            if item.get("object_sha256") != digest:
                raise VerifyError(f"part object digest mismatch for {key}")
            if key not in cached:
                cached[key] = object_file(objects_dir, key).read_bytes()
                if sha256(cached[key]) != digest:
                    raise VerifyError(f"stage output object mismatch for {key}")
            size = len(cached[key])
            if item.get("size") != size:
                raise VerifyError(f"part object size mismatch for {key}")
            offset = item.get("offset")
            length = item.get("length")
            if not isinstance(offset, int) or not isinstance(length, int) or offset < 0 or length < 0:
                raise VerifyError(f"invalid range for {key}")
            if offset + length > size:
                raise VerifyError(f"range outside object for {key}")
            if size == 0 and length != 0:
                raise VerifyError(f"non-empty chunk for zero-byte object {key}")
            data = cached[key][offset : offset + length]
            if sha256(data) != item.get("sha256"):
                raise VerifyError(f"chunk checksum mismatch for {key}@{offset}+{length}")
            covered[key].append((offset, length))
            chunk_total += 1
            item_total += 1
            byte_total += length
    for key in object_hashes:
        if key not in cached:
            cached[key] = object_file(objects_dir, key).read_bytes()
        size = len(cached[key])
        ranges = sorted(covered[key])
        cursor = 0
        for offset, length in ranges:
            if offset != cursor:
                raise VerifyError(f"gap/overlap in part ranges for {key} at {cursor} (next {offset})")
            cursor += length
        if cursor != size:
            raise VerifyError(f"part ranges cover {cursor} of {size} bytes for {key}")
    return {"parts": len(parts), "chunks": chunk_total, "bytes": byte_total, "items": item_total}


class TableClosure:
    def __init__(self, table_key: str, metadata_key: str, doc: dict):
        self.table_key = table_key
        self.metadata_key = metadata_key
        self.doc = doc
        self.metadata: dict[str, dict] = {metadata_key: doc}
        self.manifest_lists: set[str] = set()
        self.manifests: set[str] = set()
        self.data_files: dict[str, int] = {}
        self.manifest_rows: dict[str, list[dict]] = {}
        self.manifest_list_rows: dict[str, list[dict]] = {}
        self.snapshot_info: dict[int, dict] = {}


def load_table_closure(
    table_key: str,
    metadata_uri: str,
    bucket: str,
    objects_dir: Path,
    object_hashes: dict[str, str],
    object_bytes: dict[str, bytes],
) -> TableClosure:
    def get_bytes(key: str) -> bytes:
        if key not in object_bytes:
            raw = object_file(objects_dir, key).read_bytes()
            if sha256(raw) != object_hashes.get(key):
                raise VerifyError(f"object checksum mismatch for {key}")
            object_bytes[key] = raw
        return object_bytes[key]

    _, current_key = parse_s3_uri(metadata_uri, bucket)
    current_doc, _ = decode_metadata(get_bytes(current_key))
    closure = TableClosure(table_key, current_key, current_doc)
    ident = current_doc.get("table-uuid")
    if not isinstance(ident, str):
        raise VerifyError(f"missing table uuid for {table_key}")
    root = table_root_key(current_doc, bucket, current_key)

    stack = [current_key]
    while stack:
        key = stack.pop()
        doc = closure.metadata.get(key)
        if doc is None:
            doc, _ = decode_metadata(get_bytes(key))
            if doc.get("table-uuid") != ident:
                raise VerifyError(f"inconsistent UUID in metadata history for {table_key}: {key}")
            if table_root_key(doc, bucket, key) != root:
                raise VerifyError(f"inconsistent location in metadata history for {table_key}: {key}")
            closure.metadata[key] = doc
        for entry in doc.get("metadata-log", []) or []:
            previous = entry.get("metadata-file")
            _, prev_key = parse_s3_uri(previous, bucket)
            if not prev_key.endswith(".metadata.json") or prev_key == key:
                raise VerifyError(f"invalid metadata-log entry for {table_key}: {previous}")
            if not prev_key.startswith(root):
                raise VerifyError(f"metadata history crosses table root for {table_key}: {prev_key}")
            if prev_key not in closure.metadata:
                stack.append(prev_key)
            elif closure.metadata[prev_key].get("table-uuid") != ident:
                raise VerifyError(f"metadata UUID mismatch for {table_key}: {prev_key}")

        snapshots = doc.get("snapshots", [])
        if not isinstance(snapshots, list):
            raise VerifyError(f"invalid snapshots for {table_key}")
        seen_ids: set[int] = set()
        for snapshot in snapshots:
            sid = snapshot.get("snapshot-id")
            if not isinstance(sid, int) or sid in seen_ids:
                raise VerifyError(f"duplicate/invalid snapshot id for {table_key}: {sid}")
            seen_ids.add(sid)
            _, list_key = parse_s3_uri(snapshot.get("manifest-list"), bucket)
            if not list_key.endswith(".avro"):
                raise VerifyError(f"bad manifest-list path for {table_key}: {list_key}")
            closure.manifest_lists.add(list_key)
            if list_key not in closure.manifest_list_rows:
                rows = avro_records(get_bytes(list_key))
                for row in rows:
                    if row.get("content", 0) != 0:
                        raise VerifyError(f"delete manifest list is unsupported: {list_key}")
                    _, manifest_key = parse_s3_uri(row.get("manifest_path"), bucket)
                    if not manifest_key.endswith(".avro"):
                        raise VerifyError(f"bad manifest path: {manifest_key}")
                    manifest_size = len(get_bytes(manifest_key))
                    if row.get("manifest_length") != manifest_size:
                        raise VerifyError(f"manifest length mismatch for {manifest_key}")
                    closure.manifests.add(manifest_key)
                closure.manifest_list_rows[list_key] = rows
        current = doc.get("current-snapshot-id")
        if current not in (None, -1) and current not in seen_ids:
            raise VerifyError(f"current snapshot {current} missing from metadata for {table_key}")
        refs = doc.get("refs")
        if isinstance(refs, dict):
            for ref_name, ref in refs.items():
                if not isinstance(ref_name, str) or not isinstance(ref, dict):
                    raise VerifyError(f"invalid ref for {table_key}")
                if ref.get("snapshot-id") not in seen_ids:
                    raise VerifyError(f"ref {ref_name} points to missing snapshot for {table_key}")

    for manifest_key in sorted(closure.manifests):
        if manifest_key in closure.manifest_rows:
            continue
        rows = avro_records(get_bytes(manifest_key))
        for row in rows:
            if not isinstance(row, dict) or not isinstance(row.get("data_file"), dict):
                raise VerifyError(f"invalid manifest entry in {manifest_key}")
            data_file = row["data_file"]
            if data_file.get("content") != 0 or str(data_file.get("file_format", "")).upper() != "PARQUET":
                raise VerifyError(f"delete/non-Parquet data file is unsupported in {manifest_key}")
            if data_file.get("referenced_data_file") not in (None, ""):
                raise VerifyError(f"referenced_data_file is unsupported in {manifest_key}")
            _, data_key = parse_s3_uri(data_file.get("file_path"), bucket)
            if not data_key.endswith(".parquet"):
                raise VerifyError(f"bad Parquet path: {data_key}")
            data_bytes = get_bytes(data_key)
            if data_file.get("file_size_in_bytes") != len(data_bytes):
                raise VerifyError(f"Parquet size mismatch for {data_key}")
            record_count = data_file.get("record_count")
            if not isinstance(record_count, int) or record_count < 0:
                raise VerifyError(f"invalid record_count for {data_key}")
            previous_count = closure.data_files.setdefault(data_key, record_count)
            if previous_count != record_count:
                raise VerifyError(f"conflicting record_count for {data_key}")
        closure.manifest_rows[manifest_key] = rows

    for snapshot in current_doc.get("snapshots", []) or []:
        _, list_key = parse_s3_uri(snapshot.get("manifest-list"), bucket)
        files: list[str] = []
        for manifest_row in closure.manifest_list_rows[list_key]:
            _, manifest_key = parse_s3_uri(manifest_row.get("manifest_path"), bucket)
            for entry in closure.manifest_rows[manifest_key]:
                if entry.get("status") == 2:
                    continue
                data_file = entry["data_file"]
                _, data_key = parse_s3_uri(data_file.get("file_path"), bucket)
                if data_key not in files:
                    files.append(data_key)
        closure.snapshot_info[snapshot["snapshot-id"]] = {
            "sequence": snapshot.get("sequence-number"),
            "files": sorted(files),
        }
    return closure


def duckdb_bin() -> str:
    configured = os.environ.get("DUCKDB")
    if configured:
        return configured
    found = shutil.which("duckdb")
    if not found:
        raise VerifyError("DuckDB CLI is required for physical Parquet read-back")
    return found


def read_parquet_rows(path: Path, columns: list[str]) -> list[list[str | None]]:
    quoted_path = str(path).replace("'", "''")
    select = ", ".join(f"CAST({column} AS VARCHAR)" for column in columns)
    sql = f"SELECT {select} FROM read_parquet('{quoted_path}')"
    result = subprocess.run(
        [duckdb_bin(), "-json", "-c", sql],
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode != 0:
        raise VerifyError(f"DuckDB failed on {path}: {result.stderr.strip()}")
    text = result.stdout.strip()
    rows = json.loads(text if text else "[]")
    out = []
    for row in rows:
        values = list(row.values())
        if len(values) != len(columns):
            raise VerifyError(f"unexpected DuckDB row shape for {path}: {row!r}")
        out.append(values)
    return out


def check_stage(
    name: str,
    cfg: dict,
    previous: dict | None,
    checks: Checks,
    expected_tables: dict[str, str],
    expected_snapshots: dict[str, list[list[str | None]]],
    expected_current: dict[str, list[list[str | None]]],
) -> dict:
    backup_dir = Path(cfg["backup"])
    bucket = cfg["bucket"]
    index = json.loads((backup_dir / "index.json").read_text())
    checks.require(index.get("bucket") == bucket, f"{name}: backup bucket", index.get("bucket"))
    checks.require(index.get("quiescent") is True and index.get("unsettled") == 0, f"{name}: quiescent inventory")
    object_hashes = index.get("objects")
    checks.require(isinstance(object_hashes, dict) and bool(object_hashes), f"{name}: non-empty object inventory")
    verify_objects_dir(backup_dir, object_hashes)
    checks.check(f"{name}: actual object bytes match inventory", True, {"objects": len(object_hashes)})

    parts_metrics = None
    stage_output = cfg.get("stage_output")
    stage_index = None
    if stage_output:
        stage_output = Path(stage_output)
        parts_metrics = verify_parts(stage_output, bucket, object_hashes)
        checks.check(f"{name}: transfer parts cover all objects", True, parts_metrics)
        stage_index = json.loads((stage_output / "index.json").read_text())

    objects_dir = backup_dir / "objects"
    object_bytes: dict[str, bytes] = {}
    closures: dict[str, TableClosure] = {}
    for logical, table_key in expected_tables.items():
        uri = index.get("tables", {}).get(table_key)
        if not isinstance(uri, str):
            raise VerifyError(f"{name}: missing table {table_key}")
        parse_s3_uri(uri, bucket)
        closures[logical] = load_table_closure(
            table_key, uri, bucket, objects_dir, object_hashes, object_bytes
        )
    checks.check(f"{name}: metadata/manifest closure parsed", True, {
        logical: len(
            set(closures[logical].metadata)
            | closures[logical].manifest_lists
            | closures[logical].manifests
            | set(closures[logical].data_files)
        )
        for logical in closures
    })

    all_referenced: dict[str, str] = {}
    for logical, closure in closures.items():
        roles: dict[str, str] = {key: "metadata" for key in closure.metadata}
        for key in closure.manifest_lists:
            if roles.setdefault(key, "manifest-list") != "manifest-list":
                raise VerifyError(f"{name}/{logical}: role conflict for {key}")
        for key in closure.manifests:
            if roles.setdefault(key, "manifest") != "manifest":
                raise VerifyError(f"{name}/{logical}: role conflict for {key}")
        for key in closure.data_files:
            if roles.setdefault(key, "data") != "data":
                raise VerifyError(f"{name}/{logical}: role conflict for {key}")
        if not set(roles).issubset(object_hashes):
            missing = sorted(set(roles) - set(object_hashes))[:5]
            raise VerifyError(f"{name}/{logical}: references outside inventory: {missing}")
        for key, role in roles.items():
            if key in all_referenced and all_referenced[key] != role:
                raise VerifyError(f"{name}: conflicting roles for shared object {key}")
            all_referenced[key] = role
    if set(all_referenced) != set(object_hashes):
        missing = sorted(set(all_referenced) - set(object_hashes))[:5]
        extra = sorted(set(object_hashes) - set(all_referenced))[:5]
        raise VerifyError(f"{name}: inventory != table closure union (missing={missing}, extra={extra})")
    checks.check(f"{name}: every inventory object is referenced exactly by role", True)

    role_sets = {}
    for logical, closure in closures.items():
        role_sets[logical] = {
            "metadata": set(closure.metadata),
            "manifest-list": closure.manifest_lists,
            "manifest": closure.manifests,
            "data": set(closure.data_files),
        }
    shared_roles = {
        role: sorted(role_sets["source"][role] & role_sets["clone"][role])
        for role in ("metadata", "manifest-list", "manifest", "data")
    }
    checks.require(len(shared_roles["manifest-list"]) > 0, f"{name}: shared CLONE manifest list present", shared_roles["manifest-list"])
    checks.require(len(shared_roles["manifest"]) > 0, f"{name}: shared CLONE manifest present", shared_roles["manifest"])
    checks.require(len(shared_roles["data"]) > 0, f"{name}: shared CLONE Parquet present", shared_roles["data"])
    checks.require(len(shared_roles["metadata"]) == 0, f"{name}: table metadata not shared")
    if previous is not None:
        checks.require(shared_roles == previous["shared_roles"], f"{name}: shared object keys preserved")

    rows_by_file: dict[str, list[list[str | None]]] = {}
    for logical, closure in closures.items():
        for key, expected_count in sorted(closure.data_files.items()):
            path = object_file(objects_dir, key)
            rows = sort_rows(read_parquet_rows(path, ["ID", "LABEL"]))
            if len(rows) != expected_count:
                raise VerifyError(f"{name}/{logical}: {key} has {len(rows)} rows, manifest says {expected_count}")
            rows_by_file[f"{name}:{key}"] = rows
        for snapshot_id, info in sorted(closure.snapshot_info.items()):
            rows: list[list[str | None]] = []
            for key in info["files"]:
                rows.extend(rows_by_file[f"{name}:{key}"])
            rows = sort_rows(rows)
            expected = expected_snapshots.get(str(info["sequence"]))
            if expected is not None and rows != expected:
                raise VerifyError(
                    f"{name}/{logical}: snapshot seq {info['sequence']} rows mismatch: {rows} != {expected}"
                )
            if snapshot_id == closure.doc.get("current-snapshot-id"):
                current_expected = expected_current.get(logical)
                if current_expected is not None and rows != current_expected:
                    raise VerifyError(f"{name}/{logical}: current rows mismatch: {rows} != {current_expected}")
    checks.check(f"{name}: physical Parquet rows and manifest counts match", True, {
        logical: {str(k): v["sequence"] for k, v in closures[logical].snapshot_info.items()}
        for logical in closures
    })

    uuids = {logical: closures[logical].doc["table-uuid"] for logical in closures}
    checks.require(len(set(uuids.values())) == len(uuids), f"{name}: distinct table UUIDs", uuids)
    for logical, closure in closures.items():
        doc = closure.doc
        checks.require(doc.get("location", "").startswith(f"s3://{bucket}/"), f"{name}/{logical}: location in bucket")
        expected_prefix = f"s3://{bucket}/"
        for key, metadata_doc in closure.metadata.items():
            for value in string_values(metadata_doc):
                if "s3://" in value and not value.startswith(expected_prefix):
                    raise VerifyError(
                        f"{name}/{logical}: storage location outside target bucket in metadata {key}: {value}"
                    )
        for rows in list(closure.manifest_list_rows.values()) + list(closure.manifest_rows.values()):
            for value in string_values(rows):
                if "s3://" in value and not value.startswith(expected_prefix):
                    raise VerifyError(
                        f"{name}/{logical}: storage location outside target bucket in manifest: {value}"
                    )
        if previous is not None:
            old_uri = f"s3://{previous['bucket']}/"
            for key in closure.metadata:
                # decode_metadata already parsed gzip/uncompressed JSON; scan the structured value.
                if contains_text(closure.metadata[key], old_uri):
                    raise VerifyError(f"{name}/{logical}: old bucket URI remains in metadata {key}")
            for rows in list(closure.manifest_list_rows.values()) + list(closure.manifest_rows.values()):
                if contains_text(rows, old_uri):
                    raise VerifyError(f"{name}/{logical}: old bucket URI remains in manifest Avro")

    if stage_index is not None:
        checks.require(stage_index.get("bucket") == bucket, f"{name}: stage index bucket")
        checks.require(stage_index.get("objects") == object_hashes, f"{name}: stage index objects")
        mapping = stage_index.get("uuids")
        checks.require(isinstance(mapping, dict) and len(mapping) == len(uuids), f"{name}: uuid mapping shape", mapping)
        if previous is not None:
            for logical in closures:
                old_uuid = previous["uuids"][logical]
                new_uuid = uuids[logical]
                checks.require(mapping.get(old_uuid) == new_uuid, f"{name}/{logical}: uuid mapping rewritten", {
                    "old": old_uuid, "new": new_uuid, "mapped": mapping.get(old_uuid)
                })
                checks.require(old_uuid != new_uuid, f"{name}/{logical}: uuid changed")

    normalized = {logical: normalize_metadata(closures[logical].doc) for logical in closures}
    if previous is not None:
        for logical in closures:
            checks.require(normalized[logical] == previous["normalized"][logical], f"{name}/{logical}: metadata preserved except relocation")
            checks.require(uuids[logical] != previous["uuids"][logical], f"{name}/{logical}: uuid differs from previous stage")
            for key in closures[logical].data_files:
                checks.require(object_hashes[key] == previous["object_hashes"][key], f"{name}/{logical}: Parquet bytes unchanged", key)

    total_rows = sum(len(rows) for key, rows in rows_by_file.items() if key.startswith(name + ":"))
    result = {
        "bucket": bucket,
        "uuids": uuids,
        "normalized": normalized,
        "shared_roles": shared_roles,
        "object_hashes": object_hashes,
        "closures": closures,
        "parts": parts_metrics,
        "total_parquet_rows_read": total_rows,
    }
    checks.check(f"{name}: stage complete", True, {
        "tables": len(closures),
        "objects": len(object_hashes),
        "shared": {k: len(v) for k, v in shared_roles.items()},
        "parts": parts_metrics,
        "parquet_rows_read": total_rows,
    })
    return result


def verify_config(config_path: Path) -> tuple[dict, int]:
    config = json.loads(config_path.read_text())
    checks = Checks()
    expected_tables = config["tables"]
    expected_snapshots = {
        str(key): sort_rows([[None if v is None else str(v) for v in row] for row in value])
        for key, value in config["expected_snapshots"].items()
    }
    expected_current = {
        key: sort_rows([[None if v is None else str(v) for v in row] for row in value])
        for key, value in config["expected_current"].items()
    }
    metrics: dict[str, dict] = {}
    previous = None
    try:
        for name in ("source", "dest1", "dest2"):
            stage = config["stages"][name]
            result = check_stage(
                name, stage, previous, checks, expected_tables,
                expected_snapshots, expected_current,
            )
            metrics[name] = {
                "bucket": result["bucket"],
                "uuids": result["uuids"],
                "objects": len(result["object_hashes"]),
                "shared": {k: len(v) for k, v in result["shared_roles"].items()},
                "parts": result["parts"],
                "parquet_rows_read": result["total_parquet_rows_read"],
            }
            previous = result
    except Exception as exc:  # noqa: BLE001 - report every failure as JSON for the orchestrator
        if not checks.failures:
            checks.failures.append({"name": "verification", "detail": str(exc)})
        report = {
            "ok": False,
            "checks": checks.checks,
            "failures": checks.failures,
            "metrics": metrics,
            "limitations": config.get("limitations", []),
        }
        return report, 1
    report = {
        "ok": True,
        "checks": checks.checks,
        "failures": [],
        "metrics": metrics,
        "limitations": config.get("limitations", []),
    }
    return report, 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    verify = sub.add_parser("verify", help="verify local read-back copies of real bucket objects")
    verify.add_argument("--config", type=Path, required=True)
    args = parser.parse_args()
    if args.command == "verify":
        report, code = verify_config(args.config)
        print(json.dumps(report, ensure_ascii=False, sort_keys=True))
        return code
    return 2


if __name__ == "__main__":
    sys.exit(main())
