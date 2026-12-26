"""Offline preparation for a quiescent Basin v2 restore. No cloud credentials.

The staged directory is written deterministically so an interrupted local run
can be resumed after validating the existing output. Transfer plans are split
into bounded part manifests; no destination object is overwritten.
"""
import argparse
import gzip
import hashlib
import io
import json
import os
import re
import shutil
import tempfile
import time
import uuid
from pathlib import Path

import fastavro

KEY_PATTERN = re.compile(r"[a-zA-Z0-9_./-]+")
CHECKSUM_PATTERN = re.compile(r"[0-9a-f]{64}")
BUCKET_PATTERN = re.compile(r"[a-z0-9][a-z0-9-]{1,61}[a-z0-9]")
TABLE_PATTERN = re.compile(r"[A-Za-z0-9_]+/tables/[A-Za-z0-9_]+")
STATE_NAME = ".restore-state.json"
STAGING_NAME = ".staging"
DEFAULT_PART_BYTES = 16 * 1024 * 1024
DEFAULT_PART_OBJECTS = 1000
READ_CHUNK = 1024 * 1024


def require(ok, message):
    if not ok:
        raise ValueError(message)


def digest(data):
    return hashlib.sha256(data).hexdigest()


def avro(data, rewrite):
    reader = fastavro.reader(io.BytesIO(data))
    require(reader.codec == "null", "expected uncompressed Avro")
    require(reader.metadata.get("content", "data") == "data", "unsupported manifest content")
    schema = json.loads(reader.metadata["avro.schema"])
    headers = {k: v for k, v in reader.metadata.items() if k not in ("avro.schema", "avro.codec")}
    # Keep the source sync marker so a retried conversion is byte-identical.
    marker = (getattr(reader, "_header", None) or {}).get("sync")
    if not isinstance(marker, bytes) or len(marker) != 16:
        marker = digest(data).encode("ascii")[:16]
    records = list(reader)
    for row in records:
        rewrite(row)
    out = io.BytesIO()
    fastavro.writer(out, schema, records, metadata=headers, strict=True, sync_marker=marker)
    out.seek(0)
    result = fastavro.reader(out)
    require(list(result) == records, "Avro round trip changed records")
    require(all(result.metadata.get(k) == v for k, v in headers.items()), "lost Avro metadata")
    return out.getvalue()


def metadata(raw):
    require(isinstance(raw, (bytes, bytearray)), "invalid table metadata")
    compressed = raw.startswith(b"\x1f\x8b")
    try:
        doc = json.loads(gzip.decompress(raw) if compressed else raw)
    except (OSError, ValueError) as exc:
        raise ValueError("invalid table metadata") from exc
    require(isinstance(doc, dict) and doc.get("format-version") == 2, "only Iceberg v2")
    require(not doc.get("statistics") and not doc.get("partition-statistics"),
            "unsupported statistics files")
    return doc, compressed


def _validate_index(index, target):
    require(isinstance(index, dict), "invalid index")
    source = index.get("bucket")
    require(isinstance(target, str) and BUCKET_PATTERN.fullmatch(target), "invalid bucket")
    require(isinstance(source, str) and BUCKET_PATTERN.fullmatch(source), "invalid bucket")
    require(source != target, "destination must be independent")
    require(index.get("quiescent") is True and type(index.get("unsettled")) is int
            and index.get("unsettled") == 0, "unsettled source")
    tables = index.get("tables")
    objects = index.get("objects")
    require(isinstance(tables, dict) and tables, "empty inventory")
    require(isinstance(objects, dict) and objects, "empty inventory")
    expected = {}
    for key, checksum in objects.items():
        require(isinstance(key, str) and KEY_PATTERN.fullmatch(key)
                and all(part not in ("", ".", "..") for part in key.split("/")), "unsafe key")
        require(isinstance(checksum, str) and CHECKSUM_PATTERN.fullmatch(checksum),
                "invalid checksum")
        expected[key] = checksum
    return source, expected, tables


def _mapped_uuid(source, target, name, ident):
    value = str(uuid.uuid5(
        uuid.NAMESPACE_URL,
        f"shirokuma-iceberg-restore-v1/{source}/{target}/{name}/{ident}",
    ))
    require(value != ident, "invalid UUID mapping")
    return value


def _plan(index, target, read_checked, size_of):
    source, expected, tables = _validate_index(index, target)
    old = "s3://" + source + "/"
    new = "s3://" + target + "/"
    rewrites, copied = {}, set()
    mapping, registrations, roots = {}, {}, {}
    table_order = []
    metadata_info = {}
    history_nodes = {}
    history_edges = {}
    roles = {}

    def claim(key, role):
        require(roles.setdefault(key, role) == role, "conflicting object roles")

    def key_of(uri):
        require(isinstance(uri, str) and uri.startswith(old)
                and uri[len(old):] in expected, "foreign or missing object")
        return uri[len(old):]

    for name, uri in sorted(tables.items(), key=lambda item: str(item[0])):
        require(isinstance(name, str) and TABLE_PATTERN.fullmatch(name), "invalid table")
        require(isinstance(uri, str), "invalid table location")
        metadata_key = key_of(uri)
        require(metadata_key.endswith(".metadata.json"), "invalid table location")
        doc, compressed = metadata(read_checked(metadata_key))
        ident = doc.get("table-uuid")
        require(isinstance(ident, str), "duplicate or invalid UUID")
        try:
            canonical = str(uuid.UUID(ident))
        except (AttributeError, TypeError, ValueError) as exc:
            raise ValueError("duplicate or invalid UUID") from exc
        require(canonical == ident and ident not in mapping, "duplicate or invalid UUID")
        location = doc.get("location")
        require(isinstance(location, str), "invalid table location")
        root = location.rstrip("/") + "/"
        require(root.startswith(old) and len(root) > len(old)
                and metadata_key.startswith(root[len(old):]), "invalid table location")
        claim(metadata_key, "metadata")
        require(not any(existing.startswith(root) or root.startswith(existing)
                        for existing in roots.values()), "overlapping table locations")
        roots[ident] = root
        mapping[ident] = _mapped_uuid(source, target, name, ident)
        registrations[name] = new + metadata_key
        table_order.append((ident, metadata_key))
        metadata_info[metadata_key] = (ident, doc, compressed)
        history_nodes[ident] = {metadata_key}

    # References may be shared inside the transfer set: the referenced object
    # must be listed in the backup inventory. References outside the included
    # objects stay rejected, even for a surviving clone whose source table was
    # already removed from the catalog.
    def local_key(uri):
        return key_of(uri)

    def history_key(uri, ident):
        key = key_of(uri)
        require(key.startswith(roots[ident][len(old):]), "cross-table reference")
        return key

    def rewrite_data(row):
        require(isinstance(row, dict), "invalid manifest entry")
        data = row.get("data_file")
        require(isinstance(data, dict), "invalid manifest entry")
        require(data.get("content") == 0 and isinstance(data.get("file_format"), str)
                and data.get("file_format").upper() == "PARQUET",
                "delete files and non-Parquet files are unsupported")
        require(data.get("referenced_data_file") in (None, ""),
                "unsupported referenced data file")
        key = local_key(data.get("file_path"))
        require(key.endswith(".parquet"), "bad Parquet reference")
        size = data.get("file_size_in_bytes")
        require(type(size) is int and size >= 0 and size == size_of(key), "bad Parquet reference")
        copied.add(key)
        data["file_path"] = new + key

    def rewrite_manifest(row):
        require(isinstance(row, dict), "invalid manifest list")
        require(row.get("content", 0) == 0, "unsupported delete manifest")
        key = local_key(row.get("manifest_path"))
        require(key.endswith(".avro"), "bad manifest")
        claim(key, "manifest")
        length = row.get("manifest_length")
        require(type(length) is int and length == size_of(key), "bad manifest")
        if key not in rewrites:
            rewrites[key] = avro(read_checked(key), rewrite_data)
        row["manifest_path"] = new + key
        row["manifest_length"] = len(rewrites[key])

    def discover_history(ident, current_key):
        stack = [current_key]
        while stack:
            key = stack.pop()
            if key in history_edges:
                continue
            claim(key, "metadata")
            if key in metadata_info:
                info_ident, doc, _ = metadata_info[key]
                require(info_ident == ident, "cross-table reference")
            else:
                doc, compressed = metadata(read_checked(key))
                require(doc.get("table-uuid") == ident, "inconsistent metadata history")
                location = doc.get("location")
                require(isinstance(location, str)
                        and location.rstrip("/") + "/" == roots[ident],
                        "inconsistent metadata history")
                metadata_info[key] = (ident, doc, compressed)
            log = doc.get("metadata-log", [])
            require(isinstance(log, list), "invalid metadata log")
            previous_keys = []
            seen_in_log = set()
            for entry in log:
                require(isinstance(entry, dict), "invalid metadata log")
                previous = history_key(entry.get("metadata-file"), ident)
                require(previous.endswith(".metadata.json") and previous != key,
                        "invalid metadata log")
                require(previous not in seen_in_log, "duplicate metadata log entry")
                seen_in_log.add(previous)
                previous_keys.append(previous)
                if previous not in history_nodes[ident]:
                    history_nodes[ident].add(previous)
                    stack.append(previous)
            history_edges[key] = previous_keys

    def reject_cycles(ident):
        color = {}
        for start in sorted(history_nodes[ident]):
            if color.get(start, 0):
                continue
            color[start] = 1
            stack = [(start, 0)]
            while stack:
                node, index = stack[-1]
                children = history_edges[node]
                if index == len(children):
                    color[node] = 2
                    stack.pop()
                    continue
                child = children[index]
                stack[-1] = (node, index + 1)
                state = color.get(child, 0)
                if state == 1:
                    raise ValueError("cyclic metadata history")
                if state == 0:
                    color[child] = 1
                    stack.append((child, 0))

    for ident, current_key in table_order:
        discover_history(ident, current_key)
        # A cumulative metadata-log (for example C -> A,B and B -> A) is a
        # shared-ancestor DAG. Only a back edge to an active ancestor is a cycle.
        reject_cycles(ident)

    for ident, current_key in table_order:
        for key in sorted(history_nodes[ident]):
            info_ident, doc, compressed = metadata_info[key]
            require(info_ident == ident, "cross-table reference")
            location = doc.get("location")
            require(isinstance(location, str)
                    and location.rstrip("/") + "/" == roots[ident],
                    "inconsistent metadata history")
            doc["table-uuid"] = mapping[ident]
            doc["location"] = new + location[len(old):]

            log = doc.get("metadata-log", [])
            for entry in log:
                previous = history_key(entry.get("metadata-file"), ident)
                entry["metadata-file"] = new + previous

            snapshots = doc.get("snapshots", [])
            require(isinstance(snapshots, list), "invalid snapshots")
            snapshot_ids = set()
            for snapshot in snapshots:
                require(isinstance(snapshot, dict), "invalid snapshot")
                snapshot_id = snapshot.get("snapshot-id")
                require(type(snapshot_id) is int and snapshot_id not in snapshot_ids,
                        "invalid snapshot")
                snapshot_ids.add(snapshot_id)
                path = local_key(snapshot.get("manifest-list"))
                require(path.endswith(".avro"), "bad manifest list")
                claim(path, "manifest-list")
                if path not in rewrites:
                    rewrites[path] = avro(read_checked(path), rewrite_manifest)
                snapshot["manifest-list"] = new + path

            current = doc.get("current-snapshot-id")
            if current not in (None, -1):
                require(type(current) is int and current in snapshot_ids,
                        "missing current snapshot")
            refs = doc.get("refs")
            if refs is not None:
                require(isinstance(refs, dict), "invalid refs")
                for ref_name, ref in refs.items():
                    require(isinstance(ref_name, str) and ref_name, "invalid refs")
                    require(isinstance(ref, dict), "invalid refs")
                    snapshot_id = ref.get("snapshot-id")
                    require(type(snapshot_id) is int and snapshot_id in snapshot_ids,
                            "missing ref snapshot")

            packed = json.dumps(doc, separators=(",", ":"), allow_nan=False).encode()
            require(b"s3://" not in packed.replace(new.encode(), b""),
                    "unhandled storage location")
            rewrites[key] = gzip.compress(packed, mtime=0) if compressed else packed

    require(not (set(rewrites) & copied), "conflicting object roles")
    require(set(rewrites) | copied == set(expected), "unreferenced or unsupported files")
    objects = {}
    for key in sorted(expected):
        objects[key] = digest(rewrites[key]) if key in rewrites else expected[key]
    result = {"bucket": target, "tables": registrations, "uuids": mapping, "objects": objects}
    return result, rewrites, copied


def prepare(index, read, target):
    """Check the entire source before returning any uploadable data."""
    _, expected, _ = _validate_index(index, target)
    files = {}
    for key in expected:
        raw = read(key)
        require(isinstance(raw, (bytes, bytearray)), "invalid object")
        raw = bytes(raw)
        require(digest(raw) == expected[key], "source checksum mismatch")
        files[key] = raw

    def read_checked(key):
        raw = files[key]
        require(digest(raw) == expected[key], "source checksum mismatch")
        return raw

    result, rewrites, _ = _plan(index, target, read_checked, lambda key: len(files[key]))
    out = {key: rewrites[key] if key in rewrites else files[key] for key in files}
    require(set(out) == set(files), "unreferenced or unsupported files")
    return result, out


def _readable_object(objects_dir, key):
    path = objects_dir / key
    require(not path.is_symlink(), "invalid object file")
    require(path.resolve().is_relative_to(objects_dir.resolve()), "object escapes backup")
    require(path.is_file(), "missing object")
    return path


def _hash_file(path):
    hasher = hashlib.sha256()
    size = 0
    with path.open("rb") as handle:
        while True:
            chunk = handle.read(READ_CHUNK)
            if not chunk:
                break
            hasher.update(chunk)
            size += len(chunk)
    return size, hasher.hexdigest()


def _commit_new(path, temp):
    try:
        os.link(temp, path)
    except FileExistsError as exc:
        raise FileExistsError(f"refusing to overwrite existing file: {path}") from exc
    finally:
        try:
            os.unlink(temp)
        except FileNotFoundError:
            pass


def _atomic_new(path, data, staging):
    fd, temp = tempfile.mkstemp(dir=staging, prefix="tmp-")
    try:
        with os.fdopen(fd, "wb") as handle:
            handle.write(data)
            handle.flush()
        _commit_new(path, temp)
    except BaseException:
        try:
            os.unlink(temp)
        except FileNotFoundError:
            pass
        raise


def _ensure_parent(root, key):
    current = root
    for part in key.split("/")[:-1]:
        current = current / part
        if current.exists() or current.is_symlink():
            if current.is_symlink() or not current.is_dir():
                raise FileExistsError("invalid existing output path")
        else:
            current.mkdir(mode=0o700)
            if current.is_symlink() or not current.is_dir():
                raise FileExistsError("invalid existing output path")
    require(current.resolve().is_relative_to(root.resolve()), "invalid output path")


def _regular_existing(path):
    if path.is_symlink() or not path.is_file():
        raise FileExistsError("invalid existing output file")


def _copy_new(source, dest, checksum, size, staging):
    fd, temp = tempfile.mkstemp(dir=staging, prefix="copy-")
    try:
        hasher = hashlib.sha256()
        total = 0
        with source.open("rb") as reader, os.fdopen(fd, "wb") as writer:
            while True:
                chunk = reader.read(READ_CHUNK)
                if not chunk:
                    break
                hasher.update(chunk)
                total += len(chunk)
                writer.write(chunk)
            writer.flush()
        require(total == size and hasher.hexdigest() == checksum, "source checksum mismatch")
        _commit_new(dest, temp)
    except BaseException:
        try:
            os.unlink(temp)
        except FileNotFoundError:
            pass
        raise


def _check_existing_output(output, expected_keys):
    allowed = {STATE_NAME, STAGING_NAME, "objects", "parts"}
    for entry in output.iterdir():
        if entry.name not in allowed:
            raise FileExistsError("output contains unexpected entries")
    for name in ("objects", "parts", STAGING_NAME):
        path = output / name
        if path.exists() or path.is_symlink():
            if path.is_symlink() or not path.is_dir():
                raise FileExistsError("invalid existing output directory")
    objects_dir = output / "objects"
    allowed_dirs = set()
    for key in expected_keys:
        parts = key.split("/")[:-1]
        for end in range(1, len(parts) + 1):
            allowed_dirs.add("/".join(parts[:end]))
    if objects_dir.exists():
        for root, dirs, files in os.walk(objects_dir, followlinks=False):
            base = Path(root)
            for name in dirs:
                child = base / name
                if child.is_symlink():
                    raise FileExistsError("invalid existing output directory")
                if child.relative_to(objects_dir).as_posix() not in allowed_dirs:
                    raise FileExistsError("unexpected existing output directory")
            for name in files:
                child = base / name
                if child.is_symlink() or not child.is_file():
                    raise FileExistsError("invalid existing output file")
                key = child.relative_to(objects_dir).as_posix()
                if key not in expected_keys:
                    raise FileExistsError("unexpected existing output object")
    parts_dir = output / "parts"
    if parts_dir.exists():
        for child in parts_dir.iterdir():
            if child.is_symlink() or not child.is_file() or not child.name.endswith(".json"):
                raise FileExistsError("unexpected existing output part")


def _prepare_staging(output):
    staging = output / STAGING_NAME
    if staging.exists() or staging.is_symlink():
        if staging.is_symlink() or not staging.is_dir():
            raise FileExistsError("invalid staging directory")
        shutil.rmtree(staging)
    staging.mkdir(mode=0o700)
    return staging


def _write_parts(output, objects_dir, target, result, sizes, staging, part_bytes, part_objects):
    parts_dir = output / "parts"
    if parts_dir.exists() or parts_dir.is_symlink():
        if parts_dir.is_symlink() or not parts_dir.is_dir():
            raise FileExistsError("invalid parts directory")
    else:
        parts_dir.mkdir(mode=0o700)

    summaries = []
    expected_names = set()
    part_index = 0
    items = []
    item_bytes = 0

    def flush():
        nonlocal part_index, items, item_bytes
        if not items:
            return
        doc = {"format": 1, "bucket": target, "part": part_index, "items": items}
        raw = json.dumps(doc, separators=(",", ":"), allow_nan=False).encode()
        rel = f"parts/{part_index:06d}.json"
        path = output / rel
        if path.exists() or path.is_symlink():
            _regular_existing(path)
            if path.read_bytes() != raw:
                raise FileExistsError("existing output part differs")
        else:
            _atomic_new(path, raw, staging)
        summaries.append({
            "path": rel,
            "sha256": digest(raw),
            "size": len(raw),
            "items": len(items),
            "bytes": item_bytes,
        })
        expected_names.add(path.name)
        part_index += 1
        items = []
        item_bytes = 0

    def add_item(item):
        nonlocal items, item_bytes
        items.append(item)
        item_bytes += item["length"]
        if len(items) >= part_objects:
            flush()

    for key in sorted(result["objects"]):
        size = sizes[key]
        checksum = result["objects"][key]
        if size == 0:
            if len(items) >= part_objects:
                flush()
            add_item({
                "key": key,
                "object_sha256": checksum,
                "size": 0,
                "offset": 0,
                "length": 0,
                "sha256": digest(b""),
            })
            continue
        path = objects_dir / key
        _regular_existing(path)
        with path.open("rb") as handle:
            offset = 0
            while offset < size:
                length = min(part_bytes, size - offset)
                if items and (item_bytes + length > part_bytes
                              or len(items) >= part_objects):
                    flush()
                hasher = hashlib.sha256()
                remaining = length
                while remaining:
                    chunk = handle.read(min(READ_CHUNK, remaining))
                    require(chunk, "short read")
                    hasher.update(chunk)
                    remaining -= len(chunk)
                add_item({
                    "key": key,
                    "object_sha256": checksum,
                    "size": size,
                    "offset": offset,
                    "length": length,
                    "sha256": hasher.hexdigest(),
                })
                offset += length
    flush()

    for entry in parts_dir.iterdir():
        if entry.is_symlink() or not entry.is_file() or entry.name not in expected_names:
            raise FileExistsError("unexpected output part file")
    require(summaries, "empty inventory")
    return summaries


def stage(source, target, output, *, part_bytes=DEFAULT_PART_BYTES,
          part_objects=DEFAULT_PART_OBJECTS):
    source = Path(source)
    output = Path(output)
    require(type(part_bytes) is int and part_bytes > 0, "invalid part size")
    require(type(part_objects) is int and part_objects > 0, "invalid part object count")
    require(isinstance(target, str) and BUCKET_PATTERN.fullmatch(target), "invalid bucket")
    objects_dir_source = source / "objects"
    require(not objects_dir_source.is_symlink() and objects_dir_source.is_dir(),
            "invalid objects directory")
    source_resolved = source.resolve()
    output_resolved = output.resolve()
    require(not output_resolved.is_relative_to(source_resolved), "output inside backup")
    require(not source_resolved.is_relative_to(output_resolved), "backup inside output")

    index_bytes = (source / "index.json").read_bytes()
    try:
        index = json.loads(index_bytes)
    except ValueError as exc:
        raise ValueError("invalid index") from exc
    source_bucket, expected, _ = _validate_index(index, target)

    sizes = {}
    for key, checksum in expected.items():
        path = _readable_object(objects_dir_source, key)
        size, actual = _hash_file(path)
        require(actual == checksum, "source checksum mismatch")
        sizes[key] = size

    cache = {}

    def read_checked(key):
        if key not in cache:
            path = _readable_object(objects_dir_source, key)
            raw = path.read_bytes()
            require(digest(raw) == expected[key], "source checksum mismatch")
            cache[key] = raw
        return cache[key]

    result, rewrites, _ = _plan(index, target, read_checked, sizes.__getitem__)
    plan_payload = json.dumps({
        "bucket": result["bucket"],
        "tables": result["tables"],
        "uuids": result["uuids"],
        "objects": result["objects"],
    }, sort_keys=True, separators=(",", ":"), allow_nan=False).encode()
    state = {
        "format": 1,
        "source_bucket": source_bucket,
        "source_index_sha256": digest(index_bytes),
        "target_bucket": target,
        "part_bytes": part_bytes,
        "part_objects": part_objects,
        "plan_sha256": digest(plan_payload),
    }
    state_path = output / STATE_NAME

    if output.exists() or output.is_symlink():
        if output.is_symlink() or not output.is_dir():
            raise FileExistsError("output already exists")
        if (output / "index.json").exists() or (output / "index.json").is_symlink():
            raise FileExistsError("output already complete")
        if state_path.is_symlink() or not state_path.is_file():
            raise FileExistsError("output already exists")
        try:
            saved = json.loads(state_path.read_text())
        except (OSError, ValueError) as exc:
            raise FileExistsError("invalid output state") from exc
        if saved != state:
            raise FileExistsError("output belongs to another transfer")
        _check_existing_output(output, set(expected))
        staging = _prepare_staging(output)
    else:
        output.mkdir(mode=0o700, exist_ok=False)
        staging = _prepare_staging(output)
        _atomic_new(state_path, json.dumps(state, indent=2, sort_keys=True).encode() + b"\n",
                    staging)

    objects_dir = output / "objects"
    if objects_dir.exists() or objects_dir.is_symlink():
        if objects_dir.is_symlink() or not objects_dir.is_dir():
            raise FileExistsError("invalid output objects directory")
    else:
        objects_dir.mkdir(mode=0o700)

    sizes_out = {}
    for key in sorted(result["objects"]):
        dest = objects_dir / key
        _ensure_parent(objects_dir, key)
        checksum = result["objects"][key]
        if key in rewrites:
            data = rewrites[key]
            expected_size = len(data)
            if dest.exists() or dest.is_symlink():
                _regular_existing(dest)
                existing_size, existing_sha = _hash_file(dest)
                if existing_size != expected_size or existing_sha != checksum:
                    raise FileExistsError("existing output object differs")
            else:
                _atomic_new(dest, data, staging)
        else:
            expected_size = sizes[key]
            if dest.exists() or dest.is_symlink():
                _regular_existing(dest)
                existing_size, existing_sha = _hash_file(dest)
                if existing_size != expected_size or existing_sha != checksum:
                    raise FileExistsError("existing output object differs")
            else:
                source_path = _readable_object(objects_dir_source, key)
                _copy_new(source_path, dest, checksum, expected_size, staging)
        sizes_out[key] = expected_size

    summaries = _write_parts(output, objects_dir, target, result, sizes_out, staging,
                             part_bytes, part_objects)
    index_doc = {
        "bucket": result["bucket"],
        "tables": result["tables"],
        "uuids": result["uuids"],
        "objects": result["objects"],
        "parts": summaries,
    }
    raw_index = (json.dumps(index_doc, indent=2) + "\n").encode()
    _atomic_new(output / "index.json", raw_index, staging)
    shutil.rmtree(staging, ignore_errors=True)
    try:
        state_path.unlink()
    except OSError:
        pass


def audit_commit(namespace, archive, sink, target):
    """Prepare one conditional commit, for a new empty Pipelines sink only."""
    require(re.fullmatch(r"audit_[0-9a-f]{32}", namespace), "invalid audit namespace")
    require(archive["table-uuid"] != sink["table-uuid"], "archive must be separate")
    require(not sink.get("snapshots") and sink.get("current-snapshot-id", -1) in (None, -1)
            and not sink.get("refs") and sink["last-sequence-number"] == 0, "sink not empty")
    require(sink["format-version"] == 2, "only Iceberg v2")
    for field in ("format-version", "schemas", "current-schema-id", "partition-specs",
                  "default-spec-id", "sort-orders", "default-sort-order-id", "last-column-id"):
        require(archive[field] == sink[field], "incompatible audit schema or partitioning")
    paths = [doc["location"].rstrip("/") + "/" for doc in (archive, sink)]
    require(re.fullmatch(r"[a-z0-9][a-z0-9-]{1,61}[a-z0-9]", target) and
            all(path.startswith(f"s3://{target}/") for path in paths)
            and not paths[0].startswith(paths[1]) and not paths[1].startswith(paths[0]),
            "archive must be local to destination")
    snapshots = sorted(archive["snapshots"], key=lambda s: s["sequence-number"])
    now = time.time_ns() // 1_000_000
    require(snapshots and len(snapshots) == archive["last-sequence-number"]
            and len({s["snapshot-id"] for s in snapshots}) == len(snapshots), "incomplete archive")
    require(now - len(snapshots) >= sink["last-updated-ms"], "check sink clock")
    parent = None
    updates = []
    for i, snapshot in enumerate(snapshots):
        require(snapshot["summary"]["operation"] == "append" and
                snapshot.get("parent-snapshot-id") == parent and
                snapshot["sequence-number"] == i + 1 and
                snapshot["manifest-list"].startswith(archive["location"].rstrip("/") + "/"),
                "expected complete linear archive")
        # The sink rejects snapshots older than its creation. Only change the
        # catalog timestamp in this copy. Audit timestamps live in the Parquet.
        copy = dict(snapshot, **{"timestamp-ms": now - len(snapshots) + i})
        parent = snapshot["snapshot-id"]
        updates.extend([{"action": "add-snapshot", "snapshot": copy},
                        {"action": "set-snapshot-ref", "ref-name": "main",
                         "type": "branch", "snapshot-id": parent}])
    require(parent == archive["current-snapshot-id"], "unexpected archive head")
    return {"identifier": {"namespace": [namespace], "name": "events"},
            "requirements": [{"type": "assert-table-uuid", "uuid": sink["table-uuid"]},
                             {"type": "assert-ref-snapshot-id", "ref": "main", "snapshot-id": None}],
            "updates": updates}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(required=True, dest="command")
    copy = commands.add_parser("stage", help="prepare objects and registration plan")
    copy.add_argument("source", type=Path)
    copy.add_argument("target_bucket")
    copy.add_argument("output", type=Path)
    copy.add_argument("--part-bytes", type=int, default=DEFAULT_PART_BYTES)
    copy.add_argument("--part-objects", type=int, default=DEFAULT_PART_OBJECTS)
    audit = commands.add_parser("audit", help="prepare conditional commit from catalog metadata")
    audit.add_argument("target_bucket")
    audit.add_argument("namespace")
    audit.add_argument("archive", type=Path)
    audit.add_argument("sink", type=Path)
    audit.add_argument("output", type=Path)
    args = parser.parse_args()
    os.umask(0o077)
    if args.command == "stage":
        stage(args.source, args.target_bucket, args.output,
              part_bytes=args.part_bytes, part_objects=args.part_objects)
    else:
        plan = audit_commit(args.namespace, json.loads(args.archive.read_bytes()),
                            json.loads(args.sink.read_bytes()), args.target_bucket)
        with args.output.open("x") as f:
            json.dump(plan, f, allow_nan=False)
