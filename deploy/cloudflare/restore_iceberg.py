"""Offline preparation for a small, quiescent Basin v2 restore. No cloud credentials."""
import argparse
import gzip
import hashlib
import io
import json
import os
import re
import time
import uuid
from pathlib import Path

import fastavro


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
    records = list(reader)
    for row in records:
        rewrite(row)
    out = io.BytesIO()
    fastavro.writer(out, schema, records, metadata=headers, strict=True)
    out.seek(0)
    result = fastavro.reader(out)
    require(list(result) == records, "Avro round trip changed records")
    require(all(result.metadata.get(k) == v for k, v in headers.items()), "lost Avro metadata")
    return out.getvalue()


def metadata(raw):
    compressed = raw.startswith(b"\x1f\x8b")
    doc = json.loads(gzip.decompress(raw) if compressed else raw)
    require(doc["format-version"] == 2, "only Iceberg v2")
    require(not doc.get("statistics") and not doc.get("partition-statistics"), "unsupported statistics files")
    return doc, compressed


def prepare(index, read, target):
    """Check the entire source before returning any uploadable data."""
    source = index["bucket"]
    for bucket in (source, target):
        require(re.fullmatch(r"[a-z0-9][a-z0-9-]{1,61}[a-z0-9]", bucket), "invalid bucket")
    require(source != target, "destination must be independent")
    require(index["quiescent"] is True and type(index["unsettled"]) is int
            and index["unsettled"] == 0, "unsettled source")
    require(index["tables"] and index["objects"], "empty inventory")
    files = {}
    for key, checksum in index["objects"].items():
        require(re.fullmatch(r"[a-zA-Z0-9_./-]+", key) and
                all(part not in ("", ".", "..") for part in key.split("/")), "unsafe key")
        raw = read(key)
        require(digest(raw) == checksum, "source checksum mismatch")
        files[key] = raw
    old = "s3://" + source + "/"
    new = "s3://" + target + "/"
    out, mapping, registrations, roots = {}, {}, {}, {}
    pending = []

    def key_of(uri):
        require(uri.startswith(old) and uri[len(old):] in files, "foreign or missing object")
        return uri[len(old):]

    # Physical paths are relative to a different bucket. Leave business values,
    # row IDs, operation evidence and replay records untouched.
    for name, uri in index["tables"].items():
        require(re.fullmatch(r"[A-Za-z0-9_]+/tables/[A-Za-z0-9_]+", name), "invalid table")
        doc, _ = metadata(files[key_of(uri)])
        ident = doc["table-uuid"]
        require(str(uuid.UUID(ident)) == ident and ident not in mapping, "duplicate or invalid UUID")
        root = doc["location"].rstrip("/") + "/"
        require(root.startswith(old) and len(root) > len(old) and uri.startswith(root)
                and uri.endswith(".metadata.json"), "invalid table location")
        require(not any(r.startswith(root) or root.startswith(r) for r in roots.values()),
                "overlapping table locations")
        roots[ident] = root
        pending.append((ident, key_of(uri)))
        mapping[ident] = str(uuid.uuid4())
        registrations[name] = new + key_of(uri)

    # All references, including a shared cached manifest, must stay in the
    # current table. Refuse cross-table copies even inside the same bucket.
    def local_key(uri, ident):
        require(uri.startswith(roots[ident]), "cross-table reference")
        return key_of(uri)

    def relocate_data(row, ident):
        data = row["data_file"]
        require(data["content"] == 0 and data["file_format"].upper() == "PARQUET",
                "delete files and non-Parquet files are unsupported")
        key = local_key(data["file_path"], ident)
        require(key.endswith(".parquet") and len(files[key]) == data["file_size_in_bytes"],
                "bad Parquet reference")
        out[key] = files[key]
        data["file_path"] = new + key

    def relocate_manifest(row, ident):
        require(row.get("content", 0) == 0, "unsupported delete manifest")
        key = local_key(row["manifest_path"], ident)
        require(key.endswith(".avro") and row["manifest_length"] == len(files[key]), "bad manifest")
        if key not in out:
            out[key] = avro(files[key], lambda entry: relocate_data(entry, ident))
        row.update(manifest_path=new + key, manifest_length=len(out[key]))

    while pending:
        ident, key = pending.pop()
        if key in out:
            continue
        doc, compressed = metadata(files[key])
        require(doc["table-uuid"] == ident and doc["location"].rstrip("/") + "/" == roots[ident],
                "inconsistent metadata history")
        doc["table-uuid"] = mapping[ident]
        doc["location"] = new + doc["location"][len(old):]
        for entry in doc.get("metadata-log", []):
            previous = local_key(entry["metadata-file"], ident)
            require(previous.endswith(".metadata.json") and previous != key, "invalid metadata log")
            pending.append((ident, previous))
            entry["metadata-file"] = new + previous
        if doc.get("current-snapshot-id") not in (None, -1):
            require(any(s["snapshot-id"] == doc["current-snapshot-id"] for s in doc["snapshots"]),
                    "missing current snapshot")
        for snapshot in doc.get("snapshots", []):
            path = local_key(snapshot["manifest-list"], ident)
            require(path.endswith(".avro"), "bad manifest list")
            if path not in out:
                out[path] = avro(files[path], lambda row: relocate_manifest(row, ident))
            snapshot["manifest-list"] = new + path
        packed = json.dumps(doc, separators=(",", ":"), allow_nan=False).encode()
        require(b"s3://" not in packed.replace(new.encode(), b""), "unhandled storage location")
        out[key] = gzip.compress(packed, mtime=0) if compressed else packed
    require(out.keys() == files.keys(), "unreferenced or unsupported files")
    return {"bucket": target, "tables": registrations, "uuids": mapping,
            "objects": {k: digest(v) for k, v in out.items()}}, out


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


def stage(source, target, output):
    require(not output.resolve().is_relative_to(source.resolve()), "output inside backup")
    require(not (source / "objects").is_symlink(), "invalid objects directory")
    index = json.loads((source / "index.json").read_bytes())

    def read(key):
        path = source / "objects" / key
        require(path.resolve().is_relative_to((source / "objects").resolve()), "object escapes backup")
        return path.read_bytes()

    result, files = prepare(index, read, target)
    output.mkdir(mode=0o700, exist_ok=False)
    for key, data in files.items():
        path = output / "objects" / key
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("xb") as f:
            f.write(data)
    # Only a complete directory has a registration plan.
    tmp = output / "index.partial"
    tmp.write_text(json.dumps(result, indent=2) + "\n")
    tmp.rename(output / "index.json")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(required=True, dest="command")
    copy = commands.add_parser("stage", help="prepare objects and registration plan")
    copy.add_argument("source", type=Path)
    copy.add_argument("target_bucket")
    copy.add_argument("output", type=Path)
    audit = commands.add_parser("audit", help="prepare conditional commit from catalog metadata")
    audit.add_argument("target_bucket")
    audit.add_argument("namespace")
    audit.add_argument("archive", type=Path)
    audit.add_argument("sink", type=Path)
    audit.add_argument("output", type=Path)
    args = parser.parse_args()
    os.umask(0o077)
    if args.command == "stage":
        stage(args.source, args.target_bucket, args.output)
    else:
        plan = audit_commit(args.namespace, json.loads(args.archive.read_bytes()),
                            json.loads(args.sink.read_bytes()), args.target_bucket)
        with args.output.open("x") as f:
            json.dump(plan, f, allow_nan=False)
