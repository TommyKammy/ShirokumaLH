import copy
import gzip
import io
import json
import shutil
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import fastavro

import restore_iceberg
from restore_iceberg import audit_commit, digest, metadata, prepare, stage

SYNC = b"0123456789abcdef"


def encode_many(fields, rows, sync=SYNC):
    schema = {"name": "manifest", "type": "record",
              "fields": [{"name": k, "type": v} for k, v in fields.items()]}
    buf = io.BytesIO()
    fastavro.writer(buf, schema, rows, metadata={"iceberg": "test"},
                    strict=True, sync_marker=sync)
    return buf.getvalue()


def encode(fields, **values):
    return encode_many(fields, [values])


def record(raw):
    return records(raw)[0]


def records(raw):
    reader = fastavro.reader(io.BytesIO(raw))
    assert reader.metadata["iceberg"] == "test"
    return list(reader)


def encode_doc(doc, compressed):
    data = json.dumps(doc).encode()
    return gzip.compress(data, mtime=0) if compressed else data


def write_backup(base, index, files):
    base = Path(base)
    (base / "objects").mkdir(parents=True)
    for key, data in files.items():
        path = base / "objects" / key
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
    (base / "index.json").write_text(json.dumps(index))
    return base


def shared_fixture(main_data=b"row-main", wap_data=b"row-wap"):
    source_uuid = "abcdef01-1234-4123-8123-abcdef012345"
    clone_uuid = "11111111-2222-4333-8444-555555555555"
    origin = "s3://original/t/"
    clone_origin = "s3://original/c/"
    old_props = {"shirokuma.op.id": "old-op", "state": "old"}
    current_props = {"shirokuma.op.id": source_uuid, "evidence": "main", "keep": "yes"}
    clone_props = {"shirokuma.op.id": clone_uuid, "clone": "done"}

    def manifest(data_path, data):
        data_file = {"content": 0, "file_format": "PARQUET",
                     "file_path": data_path, "file_size_in_bytes": len(data)}
        nested = {"type": "record", "name": "Data", "fields": [
            {"name": k, "type": "string" if isinstance(v, str) else "long"}
            for k, v in data_file.items()]}
        return encode({"data_file": nested}, data_file=data_file)

    def manifest_list(manifest_path, manifest_bytes, snapshot_id):
        return encode({"manifest_path": "string", "manifest_length": "long",
                       "content": "int", "added_snapshot_id": "long"},
                      manifest_path=manifest_path, manifest_length=len(manifest_bytes),
                      content=0, added_snapshot_id=snapshot_id)

    main_manifest = manifest(origin + "one.parquet", main_data)
    wap_manifest = manifest(origin + "wap.parquet", wap_data)
    main_list = manifest_list(origin + "one.avro", main_manifest, 42)
    wap_list = manifest_list(origin + "wap.avro", wap_manifest, 43)

    base = {
        "format-version": 2,
        "table-uuid": source_uuid,
        "location": origin[:-1],
        "last-updated-ms": 100,
        "last-column-id": 22,
        "current-schema-id": 0,
        "schemas": [{"type": "struct", "schema-id": 0, "fields": []}],
        "partition-specs": [{"spec-id": 0, "fields": []}],
        "default-spec-id": 0,
        "sort-orders": [{"order-id": 0, "fields": []}],
        "default-sort-order-id": 0,
        "properties": old_props,
        "current-snapshot-id": -1,
        "last-sequence-number": 0,
        "snapshots": [],
        "snapshot-log": [],
        "metadata-log": [],
        "refs": {},
    }
    old = {**base}
    main_snapshot = {
        "snapshot-id": 42,
        "sequence-number": 1,
        "timestamp-ms": 200,
        "summary": {"operation": "append"},
        "manifest-list": origin + "list.avro",
        "schema-id": 0,
    }
    wap_snapshot = {
        "snapshot-id": 43,
        "parent-snapshot-id": 42,
        "sequence-number": 2,
        "timestamp-ms": 201,
        "summary": {"operation": "append", "shirokuma.op.wap": "wap"},
        "manifest-list": origin + "wap-list.avro",
        "schema-id": 0,
    }
    current = {
        **base,
        "location": origin[:-1],
        "last-updated-ms": 201,
        "last-sequence-number": 2,
        "current-snapshot-id": 42,
        "snapshots": [main_snapshot, wap_snapshot],
        "snapshot-log": [{"snapshot-id": 42, "timestamp-ms": 200}],
        "metadata-log": [{"metadata-file": origin + "old.metadata.json",
                          "timestamp-ms": 100}],
        "refs": {
            "main": {"snapshot-id": 42, "type": "branch"},
            "branch-wap-1": {"snapshot-id": 43, "type": "branch"},
        },
        "properties": current_props,
    }
    clone = {
        **base,
        "table-uuid": clone_uuid,
        "location": clone_origin[:-1],
        "last-updated-ms": 300,
        "last-sequence-number": 1,
        "current-snapshot-id": 42,
        "snapshots": [copy.deepcopy(main_snapshot)],
        "snapshot-log": [{"snapshot-id": 42, "timestamp-ms": 200}],
        "metadata-log": [],
        "refs": {"main": {"snapshot-id": 42, "type": "branch"}},
        "properties": clone_props,
    }
    files = {
        "t/old.metadata.json": json.dumps(old).encode(),
        "t/current.metadata.json": gzip.compress(json.dumps(current).encode(), mtime=0),
        "t/list.avro": main_list,
        "t/one.avro": main_manifest,
        "t/one.parquet": main_data,
        "t/wap-list.avro": wap_list,
        "t/wap.avro": wap_manifest,
        "t/wap.parquet": wap_data,
        "c/current.metadata.json": json.dumps(clone).encode(),
    }
    index = {
        "bucket": "original",
        "quiescent": True,
        "unsettled": 0,
        "tables": {
            "db/tables/t": origin + "current.metadata.json",
            "db/tables/c": clone_origin + "current.metadata.json",
        },
        "objects": {k: digest(v) for k, v in files.items()},
    }
    info = {
        "source_uuid": source_uuid,
        "clone_uuid": clone_uuid,
        "old_props": old_props,
        "current_props": current_props,
        "clone_props": clone_props,
        "current_refs": current["refs"],
        "snapshot_log": current["snapshot-log"],
        "wap_summary": wap_snapshot["summary"],
    }
    return index, files, info


class Restore(unittest.TestCase):
    def setUp(self):
        self.origin = "s3://original/table/"
        self.uuid = "abcdef01-1234-4123-8123-abcdef012345"
        data = {"content": 0, "file_format": "PARQUET",
                "file_path": self.origin + "a.parquet", "file_size_in_bytes": 3}
        nested = {"type": "record", "name": "Data", "fields": [
            {"name": k, "type": "string" if isinstance(v, str) else "long"}
            for k, v in data.items()]}
        manifest = encode({"data_file": nested}, data_file=data)
        manifests = encode({"manifest_path": "string", "manifest_length": "long"},
                           manifest_path=self.origin + "a.avro", manifest_length=len(manifest))
        self.doc = {"format-version": 2, "table-uuid": self.uuid, "location": self.origin[:-1],
                    "current-snapshot-id": 42, "last-sequence-number": 1,
                    "current-schema-id": 0, "schemas": [], "partition-specs": [],
                    "default-spec-id": 0, "default-sort-order-id": 0, "sort-orders": [],
                    "last-column-id": 22, "properties": {"shirokuma.op.id": self.uuid},
                    "snapshots": [{"snapshot-id": 42, "sequence-number": 1,
                                   "timestamp-ms": 1, "summary": {"operation": "append"},
                                   "manifest-list": self.origin + "list.avro"}]}
        self.files = {"table/a.parquet": b'row', "table/a.avro": manifest,
                      "table/list.avro": manifests,
                      "table/a.metadata.json": gzip.compress(json.dumps(self.doc).encode())}
        self.index = {"bucket": "original", "quiescent": True, "unsettled": 0,
                      "tables": {"db/tables/t": self.origin + "a.metadata.json"},
                      "objects": {k: digest(v) for k, v in self.files.items()}}

    def test_copy(self):
        before = self.files.copy()
        index, files = prepare(self.index, self.files.__getitem__, "longer-destination")
        self.assertEqual(before, self.files)
        self.assertEqual(files["table/a.parquet"], b'row')
        doc, compressed = metadata(files["table/a.metadata.json"])
        self.assertTrue(compressed)
        self.assertNotEqual(doc["table-uuid"], self.uuid)
        self.assertEqual(doc["table-uuid"], index["uuids"][self.uuid])
        self.assertEqual(doc["properties"], self.doc["properties"])
        self.assertEqual(doc["current-snapshot-id"], 42)
        self.assertEqual(record(files["table/a.avro"])["data_file"]["file_path"],
                         "s3://longer-destination/table/a.parquet")
        self.assertEqual(record(files["table/list.avro"])["manifest_length"], len(files["table/a.avro"]))

    def test_refusals(self):
        for changes in ({"quiescent": False}, {"unsettled": 1}, {"unsettled": False},
                        {"tables": {"db/tables/t": "s3://foreign/table/a.metadata.json"}},
                        {"objects": {**self.index["objects"], "table/a.parquet": "bad"}}):
            with self.subTest(changes=changes), self.assertRaises(ValueError):
                prepare({**self.index, **changes}, self.files.__getitem__, "dst")
        with self.assertRaises(ValueError):
            prepare(self.index, self.files.__getitem__, "original")
        del self.index["objects"]["table/a.parquet"]
        with self.assertRaises(ValueError):
            prepare(self.index, self.files.__getitem__, "dst")

    def test_history(self):
        old = "table/old.metadata.json"
        self.doc["metadata-log"] = [{"metadata-file": self.origin + "old.metadata.json"}]
        self.files["table/a.metadata.json"] = json.dumps(self.doc).encode()
        before = {**self.doc, "metadata-log": []}
        self.files[old] = json.dumps(before).encode()
        self.index["objects"] = {k: digest(v) for k, v in self.files.items()}
        index, files = prepare(self.index, self.files.__getitem__, "dst")
        latest = json.loads(files["table/a.metadata.json"])
        self.assertEqual(json.loads(files[old])["table-uuid"], index["uuids"][self.uuid])
        self.assertEqual(latest["metadata-log"][0]["metadata-file"], "s3://dst/" + old)
        for change in ({"table-uuid": "another"}, {"location": "s3://original/elsewhere"},
                       {"current-snapshot-id": 99}, {"properties": {"path": "s3://foreign/data"}}):
            self.files[old] = json.dumps({**before, **change}).encode()
            self.index["objects"][old] = digest(self.files[old])
            with self.subTest(change=change), self.assertRaises(ValueError):
                prepare(self.index, self.files.__getitem__, "dst")

    def test_manifest_bounds(self):
        manifest = self.files["table/a.avro"]
        shared_path = "s3://original/other/a.avro"
        files = {k: v for k, v in self.files.items() if k != "table/a.avro"}
        files["other/a.avro"] = manifest
        files["table/list.avro"] = encode(
            {"manifest_path": "string", "manifest_length": "long", "content": "int"},
            manifest_path=shared_path, manifest_length=len(manifest), content=0)
        self.index["objects"] = {k: digest(v) for k, v in files.items()}
        result, out = prepare(self.index, files.__getitem__, "dst")
        self.assertEqual(record(out["table/list.avro"])["manifest_path"],
                         "s3://dst/other/a.avro")
        self.assertIn("other/a.avro", result["objects"])
        for path, content in (("s3://original/missing/a.avro", 0),
                              (self.origin + "a.avro", 1)):
            files = {**self.files}
            files["table/list.avro"] = encode(
                {"manifest_path": "string", "manifest_length": "long", "content": "int"},
                manifest_path=path, manifest_length=len(manifest), content=content)
            self.index["objects"] = {k: digest(v) for k, v in files.items()}
            with self.assertRaisesRegex(ValueError, "foreign or missing|delete manifest"):
                prepare(self.index, files.__getitem__, "dst")

    def test_no_overwrite(self):
        with tempfile.TemporaryDirectory() as d:
            src, out = Path(d) / "backup", Path(d) / "out"
            (src / "objects/table").mkdir(parents=True)
            for k, data in self.files.items():
                (src / "objects" / k).write_bytes(data)
            (src / "index.json").write_text(json.dumps(self.index))
            with self.assertRaises(ValueError):
                stage(src, "dst", src / "bad")
            stage(src, "dst", out)
            with self.assertRaises(FileExistsError):
                stage(src, "dst", out)

    def test_audit(self):
        ns = "audit_" + "a" * 32
        original = copy.deepcopy(self.doc)
        sink = {**self.doc, "location": "s3://original/sink", "table-uuid": "other",
                "snapshots": [], "current-snapshot-id": -1, "last-sequence-number": 0,
                "last-updated-ms": 10}
        with self.assertRaises(ValueError):
            audit_commit(ns, self.doc, sink, "wrong-target")
        plan = audit_commit(ns, self.doc, sink, "original")
        self.assertEqual(plan["requirements"][0]["uuid"], "other")
        self.assertIsNone(plan["requirements"][1]["snapshot-id"])
        self.assertEqual(plan["updates"][-1]["snapshot-id"], 42)
        self.assertEqual(self.doc, original)
        for changes in ({"snapshots": [1]}, {"current-snapshot-id": 50}, {"schemas": [1]},
                        {"location": self.doc["location"]}, {"refs": {"main": {}}},
                        {"location": "s3://elsewhere/sink"}, {"table-uuid": self.uuid}):
            with self.assertRaises(ValueError):
                audit_commit(ns, self.doc, {**sink, **changes}, "original")
        for changes in ({"summary": {"operation": "delete"}}, {"parent-snapshot-id": 3},
                        {"manifest-list": "s3://foreign/list.avro"}):
            archive = copy.deepcopy(self.doc)
            archive["snapshots"][0].update(changes)
            with self.assertRaises(ValueError):
                audit_commit(ns, archive, sink, "original")


def history_fixture():
    table_uuid = "bbbbbbbb-2222-4222-8222-bbbbbbbbbbbb"
    origin = "s3://original/h/"
    location = origin[:-1]
    keys = ["h/a.metadata.json", "h/b.metadata.json",
            "h/c.metadata.json", "h/d.metadata.json"]
    logs = {
        "h/a.metadata.json": [],
        "h/b.metadata.json": [("h/a.metadata.json", 100)],
        "h/c.metadata.json": [("h/b.metadata.json", 200), ("h/a.metadata.json", 100)],
        "h/d.metadata.json": [("h/c.metadata.json", 310), ("h/b.metadata.json", 200),
                              ("h/a.metadata.json", 100)],
    }
    base = {
        "format-version": 2,
        "table-uuid": table_uuid,
        "location": location,
        "last-column-id": 22,
        "current-schema-id": 0,
        "schemas": [{"type": "struct", "schema-id": 0, "fields": []}],
        "partition-specs": [{"spec-id": 0, "fields": []}],
        "default-spec-id": 0,
        "sort-orders": [{"order-id": 0, "fields": []}],
        "default-sort-order-id": 0,
        "current-snapshot-id": -1,
        "last-sequence-number": 0,
        "snapshots": [],
        "snapshot-log": [],
        "refs": {},
    }
    files = {}
    properties = {}
    for generation, key in enumerate(keys):
        doc = {
            **base,
            "last-updated-ms": 100 + generation,
            "metadata-log": [
                {"metadata-file": "s3://original/" + previous, "timestamp-ms": timestamp}
                for previous, timestamp in logs[key]
            ],
            "properties": {"generation": key, "shirokuma.op.id": table_uuid},
        }
        compressed = key.endswith("d.metadata.json")
        files[key] = encode_doc(doc, compressed)
        properties[key] = doc["properties"]
    index = {
        "bucket": "original",
        "quiescent": True,
        "unsettled": 0,
        "tables": {"db/tables/h": origin + "d.metadata.json"},
        "objects": {k: digest(v) for k, v in files.items()},
    }
    info = {
        "uuid": table_uuid,
        "keys": keys,
        "logs": logs,
        "properties": properties,
    }
    return index, files, info


def audit_events_fixture():
    namespace = "audit_" + "b" * 32
    archive_uuid = "cccccccc-3333-4333-8333-cccccccccccc"
    events_uuid = "dddddddd-4444-4444-8444-dddddddddddd"
    archive_location = "s3://original/db/tables/events_archive"
    events_location = "s3://original/db/tables/events"
    archive_root = archive_location + "/"
    archive_key = "db/tables/events_archive/current.metadata.json"
    events_key = "db/tables/events/current.metadata.json"
    first_data, second_data = b"event-one", b"event-two"

    def manifest(data_path, data):
        data_file = {"content": 0, "file_format": "PARQUET",
                     "file_path": data_path, "file_size_in_bytes": len(data)}
        nested = {"type": "record", "name": "Data", "fields": [
            {"name": k, "type": "string" if isinstance(v, str) else "long"}
            for k, v in data_file.items()]}
        return encode({"data_file": nested}, data_file=data_file)

    first_manifest = manifest(archive_root + "d1.parquet", first_data)
    second_manifest = manifest(archive_root + "d2.parquet", second_data)
    list_fields = {"manifest_path": "string", "manifest_length": "long",
                   "content": "int", "added_snapshot_id": "long"}
    first_list = encode(
        list_fields, manifest_path=archive_root + "m1.avro",
        manifest_length=len(first_manifest), content=0, added_snapshot_id=10)
    second_list = encode_many(list_fields, [
        {"manifest_path": archive_root + "m1.avro",
         "manifest_length": len(first_manifest), "content": 0, "added_snapshot_id": 10},
        {"manifest_path": archive_root + "m2.avro",
         "manifest_length": len(second_manifest), "content": 0, "added_snapshot_id": 11},
    ])
    base = {
        "format-version": 2,
        "last-column-id": 22,
        "current-schema-id": 0,
        "schemas": [{"type": "struct", "schema-id": 0, "fields": []}],
        "partition-specs": [{"spec-id": 0, "fields": []}],
        "default-spec-id": 0,
        "sort-orders": [{"order-id": 0, "fields": []}],
        "default-sort-order-id": 0,
    }
    archive = {
        **base,
        "table-uuid": archive_uuid,
        "location": archive_location,
        "last-updated-ms": 1011,
        "last-sequence-number": 2,
        "current-snapshot-id": 11,
        "snapshots": [
            {"snapshot-id": 10, "sequence-number": 1, "timestamp-ms": 1000,
             "summary": {"operation": "append"},
             "manifest-list": archive_root + "l1.avro", "schema-id": 0},
            {"snapshot-id": 11, "parent-snapshot-id": 10, "sequence-number": 2,
             "timestamp-ms": 1001, "summary": {"operation": "append"},
             "manifest-list": archive_root + "l2.avro", "schema-id": 0},
        ],
        "snapshot-log": [{"snapshot-id": 10, "timestamp-ms": 1000},
                         {"snapshot-id": 11, "timestamp-ms": 1001}],
        "metadata-log": [],
        "refs": {"main": {"snapshot-id": 11, "type": "branch"}},
        "properties": {"shirokuma.op.id": archive_uuid, "archive": "yes"},
    }
    sink = {
        **base,
        "table-uuid": events_uuid,
        "location": events_location,
        "last-updated-ms": 10,
        "last-sequence-number": 0,
        "current-snapshot-id": -1,
        "snapshots": [],
        "snapshot-log": [],
        "metadata-log": [],
        "refs": {},
        "properties": {"shirokuma.op.id": events_uuid, "events": "new"},
    }
    plan = audit_commit(namespace, archive, sink, "original")
    events = copy.deepcopy(sink)
    events["snapshots"] = []
    events["refs"] = {}
    for update in plan["updates"]:
        if update["action"] == "add-snapshot":
            events["snapshots"].append(copy.deepcopy(update["snapshot"]))
        elif update["action"] == "set-snapshot-ref":
            events["refs"][update["ref-name"]] = {
                "snapshot-id": update["snapshot-id"], "type": update["type"]}
    events["current-snapshot-id"] = events["refs"]["main"]["snapshot-id"]
    events["last-sequence-number"] = archive["last-sequence-number"]
    events["last-updated-ms"] = max(s["timestamp-ms"] for s in events["snapshots"])
    events["snapshot-log"] = [{"snapshot-id": s["snapshot-id"],
                               "timestamp-ms": s["timestamp-ms"]}
                              for s in events["snapshots"]]
    files = {
        archive_key: encode_doc(archive, True),
        events_key: encode_doc(events, False),
        "db/tables/events_archive/m1.avro": first_manifest,
        "db/tables/events_archive/m2.avro": second_manifest,
        "db/tables/events_archive/l1.avro": first_list,
        "db/tables/events_archive/l2.avro": second_list,
        "db/tables/events_archive/d1.parquet": first_data,
        "db/tables/events_archive/d2.parquet": second_data,
    }
    index = {
        "bucket": "original",
        "quiescent": True,
        "unsettled": 0,
        "tables": {
            "db/tables/events_archive": archive_root + "current.metadata.json",
            "db/tables/events": events_location + "/current.metadata.json",
        },
        "objects": {k: digest(v) for k, v in files.items()},
    }
    info = {
        "namespace": namespace,
        "plan": plan,
        "archive": copy.deepcopy(archive),
        "events": copy.deepcopy(events),
        "archive_uuid": archive_uuid,
        "events_uuid": events_uuid,
    }
    return index, files, info


class Transfer(unittest.TestCase):
    def test_shared_clone_history_and_wap(self):
        index, files, info = shared_fixture()
        before = copy.deepcopy(files)
        result, out = prepare(index, files.__getitem__, "destination")
        self.assertEqual(set(result), {"bucket", "tables", "uuids", "objects"})
        self.assertEqual(result["bucket"], "destination")
        self.assertEqual(set(result["tables"]), {"db/tables/t", "db/tables/c"})
        self.assertEqual(set(out), set(files))
        self.assertEqual(before, files)

        new_t = result["uuids"][info["source_uuid"]]
        new_c = result["uuids"][info["clone_uuid"]]
        self.assertNotEqual(new_t, info["source_uuid"])
        self.assertNotEqual(new_c, info["clone_uuid"])
        self.assertNotEqual(new_t, new_c)
        self.assertEqual(result["tables"]["db/tables/t"],
                         "s3://destination/t/current.metadata.json")
        self.assertEqual(result["tables"]["db/tables/c"],
                         "s3://destination/c/current.metadata.json")

        doc, compressed = metadata(out["t/current.metadata.json"])
        old, _ = metadata(out["t/old.metadata.json"])
        clone, _ = metadata(out["c/current.metadata.json"])
        self.assertTrue(compressed)
        self.assertEqual(doc["table-uuid"], new_t)
        self.assertEqual(doc["location"], "s3://destination/t")
        self.assertEqual(doc["properties"], info["current_props"])
        self.assertEqual(doc["refs"], info["current_refs"])
        self.assertEqual(doc["snapshot-log"], info["snapshot_log"])
        self.assertEqual(doc["current-snapshot-id"], 42)
        self.assertEqual(doc["last-sequence-number"], 2)
        self.assertEqual(doc["metadata-log"][0]["metadata-file"],
                         "s3://destination/t/old.metadata.json")
        self.assertEqual(old["table-uuid"], new_t)
        self.assertEqual(old["location"], "s3://destination/t")
        self.assertEqual(old["properties"], info["old_props"])
        self.assertEqual(clone["table-uuid"], new_c)
        self.assertEqual(clone["location"], "s3://destination/c")
        self.assertEqual(clone["metadata-log"], [])
        self.assertEqual(clone["properties"], info["clone_props"])

        shared_list = "s3://destination/t/list.avro"
        self.assertEqual(doc["snapshots"][0]["manifest-list"], shared_list)
        self.assertEqual(clone["snapshots"][0]["manifest-list"], shared_list)
        listed = record(out["t/list.avro"])
        self.assertEqual(listed["manifest_path"], "s3://destination/t/one.avro")
        self.assertEqual(listed["manifest_length"], len(out["t/one.avro"]))
        self.assertEqual(record(out["t/one.avro"])["data_file"]["file_path"],
                         "s3://destination/t/one.parquet")
        self.assertEqual(out["t/one.parquet"], files["t/one.parquet"])

        wap = next(s for s in doc["snapshots"] if s["snapshot-id"] == 43)
        self.assertEqual(wap["parent-snapshot-id"], 42)
        self.assertEqual(wap["summary"], info["wap_summary"])
        self.assertEqual(wap["manifest-list"], "s3://destination/t/wap-list.avro")
        self.assertEqual(record(out["t/wap.avro"])["data_file"]["file_path"],
                         "s3://destination/t/wap.parquet")
        self.assertEqual(out["t/wap.parquet"], files["t/wap.parquet"])
        self.assertEqual(result["objects"]["t/one.parquet"], index["objects"]["t/one.parquet"])
        self.assertEqual(result["objects"]["t/wap.parquet"], index["objects"]["t/wap.parquet"])

    def test_shared_clone_after_source_removed(self):
        index, files, info = shared_fixture()
        # The source table is gone; only the clone is registered. Shared
        # manifests and data remain under the old source root in the inventory.
        kept = ["c/current.metadata.json", "t/list.avro", "t/one.avro", "t/one.parquet"]
        files = {key: files[key] for key in kept}
        index = {
            **index,
            "tables": {"db/tables/c": index["tables"]["db/tables/c"]},
            "objects": {k: digest(v) for k, v in files.items()},
        }
        result, out = prepare(index, files.__getitem__, "dst")
        new_c = result["uuids"][info["clone_uuid"]]
        clone, _ = metadata(out["c/current.metadata.json"])
        self.assertEqual(clone["table-uuid"], new_c)
        self.assertEqual(clone["snapshots"][0]["manifest-list"], "s3://dst/t/list.avro")
        self.assertEqual(record(out["t/one.avro"])["data_file"]["file_path"],
                         "s3://dst/t/one.parquet")
        self.assertEqual(out["t/one.parquet"], files["t/one.parquet"])
        self.assertEqual(set(result["tables"]), {"db/tables/c"})

    def test_shared_reference_refusals(self):
        # A reference outside the included inventory stays rejected.
        index, files, info = shared_fixture()
        files = dict(files)
        clone = metadata(files["c/current.metadata.json"])[0]
        clone["snapshots"][0]["manifest-list"] = "s3://original/missing/list.avro"
        files["c/current.metadata.json"] = json.dumps(clone).encode()
        index = {**index, "objects": {k: digest(v) for k, v in files.items()}}
        with self.assertRaisesRegex(ValueError, "foreign or missing"):
            prepare(index, files.__getitem__, "dst")
        files = dict(files)
        files["c/current.metadata.json"] = json.dumps(
            metadata(files["c/current.metadata.json"])[0]).encode()
        clone = metadata(files["c/current.metadata.json"])[0]
        clone["snapshots"][0]["manifest-list"] = "s3://foreign/t/list.avro"
        files["c/current.metadata.json"] = json.dumps(clone).encode()
        index = {**index, "objects": {k: digest(v) for k, v in files.items()}}
        with self.assertRaisesRegex(ValueError, "foreign or missing"):
            prepare(index, files.__getitem__, "dst")

        def mutated(change):
            idx, footprint, _ = shared_fixture()
            footprint = dict(footprint)
            change(footprint)
            idx = {**idx, "objects": {k: digest(v) for k, v in footprint.items()}}
            return idx, footprint

        with self.subTest("cross-table history"), self.assertRaisesRegex(ValueError, "cross-table"):
            def change(frame):
                doc = metadata(frame["c/current.metadata.json"])[0]
                doc["metadata-log"] = [{"metadata-file": "s3://original/t/old.metadata.json"}]
                frame["c/current.metadata.json"] = json.dumps(doc).encode()
            idx, frame = mutated(change)
            prepare(idx, frame.__getitem__, "dst")

        with self.subTest("dangling ref"), self.assertRaisesRegex(ValueError, "missing ref snapshot"):
            def change(frame):
                doc = metadata(frame["t/current.metadata.json"])[0]
                doc["refs"]["branch-wap-1"]["snapshot-id"] = 999
                frame["t/current.metadata.json"] = json.dumps(doc).encode()
            idx, frame = mutated(change)
            prepare(idx, frame.__getitem__, "dst")

        with self.subTest("duplicate uuid"), self.assertRaisesRegex(ValueError, "UUID"):
            def change(frame):
                doc = metadata(frame["c/current.metadata.json"])[0]
                doc["table-uuid"] = info["source_uuid"]
                frame["c/current.metadata.json"] = json.dumps(doc).encode()
            idx, frame = mutated(change)
            prepare(idx, frame.__getitem__, "dst")

        with self.subTest("cyclic history"), self.assertRaisesRegex(ValueError, "cyclic"):
            def change(frame):
                doc = metadata(frame["t/old.metadata.json"])[0]
                doc["metadata-log"] = [{"metadata-file": "s3://original/t/current.metadata.json"}]
                frame["t/old.metadata.json"] = json.dumps(doc).encode()
            idx, frame = mutated(change)
            prepare(idx, frame.__getitem__, "dst")

        with self.subTest("overlapping roots"), self.assertRaisesRegex(ValueError, "overlapping"):
            def change(frame):
                doc = metadata(frame["c/current.metadata.json"])[0]
                doc["location"] = "s3://original/t"
                frame["t/clone.metadata.json"] = json.dumps(doc).encode()
                frame["c/current.metadata.json"] = json.dumps(doc).encode()
            idx, frame = mutated(change)
            idx["tables"] = {**idx["tables"], "db/tables/c": "s3://original/t/clone.metadata.json"}
            prepare(idx, frame.__getitem__, "dst")

    def test_large_split_and_determinism(self):
        index, files, info = shared_fixture(main_data=b"M" * 150, wap_data=b"W" * 20)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            backup = write_backup(root / "backup", index, files)
            out = root / "out"
            stage(backup, "split-destination", out, part_bytes=64, part_objects=3)
            doc = json.loads((out / "index.json").read_text())
            self.assertEqual(set(doc), {"bucket", "tables", "uuids", "objects", "parts"})
            self.assertEqual(doc["bucket"], "split-destination")
            self.assertEqual(set(doc["objects"]), set(files))
            self.assertGreater(len(doc["parts"]), 1)

            seen = {}
            for number, summary in enumerate(doc["parts"]):
                self.assertEqual(summary["path"], f"parts/{number:06d}.json")
                raw = (out / summary["path"]).read_bytes()
                self.assertEqual(digest(raw), summary["sha256"])
                self.assertEqual(len(raw), summary["size"])
                part = json.loads(raw)
                self.assertEqual(part["format"], 1)
                self.assertEqual(part["bucket"], "split-destination")
                self.assertEqual(part["part"], number)
                self.assertEqual(len(part["items"]), summary["items"])
                self.assertEqual(sum(item["length"] for item in part["items"]), summary["bytes"])
                self.assertLessEqual(summary["bytes"], 64)
                self.assertLessEqual(len(part["items"]), 3)
                for item in part["items"]:
                    key = item["key"]
                    self.assertIn(key, doc["objects"])
                    self.assertEqual(item["object_sha256"], doc["objects"][key])
                    data = (out / "objects" / key).read_bytes()
                    self.assertEqual(item["size"], len(data))
                    self.assertLessEqual(item["length"], 64)
                    chunk = data[item["offset"]:item["offset"] + item["length"]]
                    self.assertEqual(len(chunk), item["length"])
                    self.assertEqual(digest(chunk), item["sha256"])
                    seen.setdefault(key, []).append(item)
            self.assertEqual(set(seen), set(doc["objects"]))
            self.assertEqual({p.relative_to(out / "objects").as_posix()
                              for p in (out / "objects").rglob("*") if p.is_file()},
                             set(files))
            for key, items in seen.items():
                offset = 0
                for item in sorted(items, key=lambda entry: entry["offset"]):
                    self.assertEqual(item["offset"], offset)
                    offset += item["length"]
                self.assertEqual(offset, len((out / "objects" / key).read_bytes()))
            big = seen["t/one.parquet"]
            self.assertGreater(len(big), 1)
            self.assertGreater(len({entry["offset"] for entry in big}), 1)
            # The shared clone object is one transfer object, not one per table.
            self.assertEqual(sorted(entry["offset"] for entry in big),
                             [0, 64, 128])

            result, data = prepare(index, files.__getitem__, "split-destination")
            self.assertEqual(result["bucket"], doc["bucket"])
            self.assertEqual(result["tables"], doc["tables"])
            self.assertEqual(result["uuids"], doc["uuids"])
            self.assertEqual(result["objects"], doc["objects"])
            again_result, again_data = prepare(index, files.__getitem__, "split-destination")
            self.assertEqual(result, again_result)
            self.assertEqual(data, again_data)
            out2 = root / "out2"
            stage(backup, "split-destination", out2, part_bytes=64, part_objects=3)
            self.assertEqual((out / "index.json").read_bytes(),
                             (out2 / "index.json").read_bytes())
            for key in files:
                self.assertEqual((out / "objects" / key).read_bytes(),
                                 (out2 / "objects" / key).read_bytes())

    def test_interruption_resume_and_overwrite_refusal(self):
        index, files, info = shared_fixture()
        original = restore_iceberg._commit_new

        def interrupt_at(limit):
            counter = {"n": 0}

            def fail(path, temp):
                counter["n"] += 1
                if counter["n"] == limit:
                    raise RuntimeError("interrupted")
                return original(path, temp)

            return fail

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            backup = write_backup(root / "backup", index, files)
            out = root / "out"
            with mock.patch.object(restore_iceberg, "_commit_new", side_effect=interrupt_at(3)):
                with self.assertRaisesRegex(RuntimeError, "interrupted"):
                    stage(backup, "dst", out, part_bytes=64, part_objects=2)
            self.assertFalse((out / "index.json").exists())
            self.assertTrue((out / ".restore-state.json").exists())
            completed = {}
            for path in (out / "objects").rglob("*"):
                if path.is_file():
                    completed[path.relative_to(out)] = (path.read_bytes(), path.stat().st_ino)
            self.assertTrue(completed)
            stage(backup, "dst", out, part_bytes=64, part_objects=2)
            self.assertTrue((out / "index.json").exists())
            self.assertFalse((out / ".restore-state.json").exists())
            self.assertFalse((out / ".staging").exists())
            for rel, (data, inode) in completed.items():
                path = out / rel
                self.assertEqual(path.read_bytes(), data)
                self.assertEqual(path.stat().st_ino, inode)

            fresh = root / "fresh"
            stage(backup, "dst", fresh, part_bytes=64, part_objects=2)
            self.assertEqual((out / "index.json").read_bytes(),
                             (fresh / "index.json").read_bytes())

            before = (out / "index.json").read_bytes()
            with self.assertRaises(FileExistsError):
                stage(backup, "dst", out, part_bytes=64, part_objects=2)
            self.assertEqual((out / "index.json").read_bytes(), before)

            late = root / "late"

            def fail_index(path, temp):
                if Path(path).name == "index.json":
                    raise RuntimeError("late interruption")
                return original(path, temp)

            with mock.patch.object(restore_iceberg, "_commit_new", side_effect=fail_index):
                with self.assertRaisesRegex(RuntimeError, "late interruption"):
                    stage(backup, "dst", late, part_bytes=64, part_objects=2)
            self.assertFalse((late / "index.json").exists())
            self.assertTrue((late / ".restore-state.json").exists())
            parts_before = {path.name: (path.read_bytes(), path.stat().st_ino)
                            for path in (late / "parts").iterdir()}
            self.assertTrue(parts_before)
            stage(backup, "dst", late, part_bytes=64, part_objects=2)
            self.assertTrue((late / "index.json").exists())
            for name, (data, inode) in parts_before.items():
                path = late / "parts" / name
                self.assertEqual(path.read_bytes(), data)
                self.assertEqual(path.stat().st_ino, inode)

            tamper = root / "tamper"
            with mock.patch.object(restore_iceberg, "_commit_new", side_effect=interrupt_at(3)):
                with self.assertRaisesRegex(RuntimeError, "interrupted"):
                    stage(backup, "dst", tamper, part_bytes=64, part_objects=2)
            victim = next(path for path in (tamper / "objects").rglob("*") if path.is_file())
            victim.write_bytes(b"tampered")
            with self.assertRaises(FileExistsError):
                stage(backup, "dst", tamper, part_bytes=64, part_objects=2)
            self.assertEqual(victim.read_bytes(), b"tampered")
            self.assertFalse((tamper / "index.json").exists())

            other = root / "other"
            with mock.patch.object(restore_iceberg, "_commit_new", side_effect=interrupt_at(3)):
                with self.assertRaisesRegex(RuntimeError, "interrupted"):
                    stage(backup, "dst", other, part_bytes=64, part_objects=2)
            state_before = (other / ".restore-state.json").read_bytes()
            with self.assertRaises(FileExistsError):
                stage(backup, "other-dst", other, part_bytes=64, part_objects=2)
            with self.assertRaises(FileExistsError):
                stage(backup, "dst", other, part_bytes=128, part_objects=2)
            self.assertEqual((other / ".restore-state.json").read_bytes(), state_before)
            self.assertFalse((other / "index.json").exists())

            unrelated = root / "unrelated"
            unrelated.mkdir()
            keep = unrelated / "keep"
            keep.write_bytes(b"keep")
            with self.assertRaises(FileExistsError):
                stage(backup, "dst", unrelated, part_bytes=64, part_objects=2)
            self.assertEqual(keep.read_bytes(), b"keep")
            self.assertEqual([path.name for path in unrelated.iterdir()], ["keep"])

            existing_file = root / "file"
            existing_file.write_bytes(b"file")
            with self.assertRaises(FileExistsError):
                stage(backup, "dst", existing_file, part_bytes=64, part_objects=2)
            self.assertEqual(existing_file.read_bytes(), b"file")

            bad = root / "bad"
            write_backup(bad, index, files)
            damaged = bad / "objects/t/one.parquet"
            damaged.write_bytes(damaged.read_bytes() + b"x")
            missing = root / "never"
            with self.assertRaises(ValueError):
                stage(bad, "dst", missing, part_bytes=64, part_objects=2)
            self.assertFalse(missing.exists())

            with self.assertRaises(ValueError):
                stage(backup, "dst", backup / "inside", part_bytes=64, part_objects=2)

    def test_second_transfer(self):
        index, files, info = shared_fixture()
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            backup = write_backup(root / "backup", index, files)
            out1 = root / "out1"
            stage(backup, "middle", out1, part_bytes=64, part_objects=2)
            index1 = json.loads((out1 / "index.json").read_text())

            next_backup = root / "next-backup"
            shutil.copytree(out1 / "objects", next_backup / "objects")
            next_index = {
                "bucket": "middle",
                "quiescent": True,
                "unsettled": 0,
                "tables": index1["tables"],
                "objects": index1["objects"],
            }
            (next_backup / "index.json").write_text(json.dumps(next_index))
            out2 = root / "out2"
            stage(next_backup, "final", out2, part_bytes=80, part_objects=3)
            index2 = json.loads((out2 / "index.json").read_text())
            self.assertEqual(index2["bucket"], "final")
            self.assertEqual(set(index2["uuids"]), set(index1["uuids"].values()))
            new_t = index2["uuids"][index1["uuids"][info["source_uuid"]]]
            new_c = index2["uuids"][index1["uuids"][info["clone_uuid"]]]
            self.assertNotIn(new_t, (info["source_uuid"], index1["uuids"][info["source_uuid"]]))
            self.assertNotEqual(new_t, new_c)
            self.assertEqual(set(index2["objects"]), set(files))

            doc, compressed = metadata((out2 / "objects/t/current.metadata.json").read_bytes())
            old, _ = metadata((out2 / "objects/t/old.metadata.json").read_bytes())
            clone, _ = metadata((out2 / "objects/c/current.metadata.json").read_bytes())
            self.assertTrue(compressed)
            self.assertEqual(doc["table-uuid"], new_t)
            self.assertEqual(doc["location"], "s3://final/t")
            self.assertEqual(doc["properties"], info["current_props"])
            self.assertEqual(doc["refs"], info["current_refs"])
            self.assertEqual(doc["snapshot-log"], info["snapshot_log"])
            self.assertEqual(doc["metadata-log"][0]["metadata-file"],
                             "s3://final/t/old.metadata.json")
            self.assertEqual(old["table-uuid"], new_t)
            self.assertEqual(old["location"], "s3://final/t")
            self.assertEqual(clone["table-uuid"], new_c)
            self.assertEqual(clone["location"], "s3://final/c")
            self.assertEqual(clone["metadata-log"], [])
            shared_list = "s3://final/t/list.avro"
            self.assertEqual(doc["snapshots"][0]["manifest-list"], shared_list)
            self.assertEqual(clone["snapshots"][0]["manifest-list"], shared_list)
            self.assertEqual(record((out2 / "objects/t/list.avro").read_bytes())["manifest_path"],
                             "s3://final/t/one.avro")
            self.assertEqual(record((out2 / "objects/t/one.avro").read_bytes())
                             ["data_file"]["file_path"], "s3://final/t/one.parquet")
            wap = next(s for s in doc["snapshots"] if s["snapshot-id"] == 43)
            self.assertEqual(wap["summary"], info["wap_summary"])
            self.assertEqual(wap["manifest-list"], "s3://final/t/wap-list.avro")
            self.assertEqual(record((out2 / "objects/t/wap.avro").read_bytes())
                             ["data_file"]["file_path"], "s3://final/t/wap.parquet")
            self.assertEqual((out2 / "objects/t/one.parquet").read_bytes(), files["t/one.parquet"])
            self.assertEqual((out2 / "objects/t/wap.parquet").read_bytes(), files["t/wap.parquet"])
            self.assertEqual(index2["tables"]["db/tables/t"],
                             "s3://final/t/current.metadata.json")
            self.assertEqual(index2["tables"]["db/tables/c"],
                             "s3://final/c/current.metadata.json")
            with self.assertRaises(FileExistsError):
                stage(next_backup, "final", out2, part_bytes=80, part_objects=3)

    def test_cumulative_metadata_history_and_second_transfer(self):
        index, files, info = history_fixture()
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            backup = write_backup(root / "backup", index, files)
            out1 = root / "out1"
            stage(backup, "middle", out1, part_bytes=64, part_objects=2)
            index1 = json.loads((out1 / "index.json").read_text())
            new_uuid = index1["uuids"][info["uuid"]]
            self.assertNotEqual(new_uuid, info["uuid"])
            for key in info["keys"]:
                doc, compressed = metadata((out1 / "objects" / key).read_bytes())
                self.assertEqual(compressed, key.endswith("d.metadata.json"))
                self.assertEqual(doc["table-uuid"], new_uuid)
                self.assertEqual(doc["location"], "s3://middle/h")
                self.assertEqual(doc["properties"], info["properties"][key])
                self.assertEqual(
                    [(entry["metadata-file"], entry["timestamp-ms"])
                     for entry in doc["metadata-log"]],
                    [("s3://middle/" + previous, timestamp)
                     for previous, timestamp in info["logs"][key]],
                )
            self.assertEqual(index1["tables"],
                             {"db/tables/h": "s3://middle/h/d.metadata.json"})
            self.assertEqual(set(index1["objects"]), set(files))

            next_backup = root / "next-backup"
            shutil.copytree(out1 / "objects", next_backup / "objects")
            next_index = {
                "bucket": "middle",
                "quiescent": True,
                "unsettled": 0,
                "tables": index1["tables"],
                "objects": index1["objects"],
            }
            (next_backup / "index.json").write_text(json.dumps(next_index))
            out2 = root / "out2"
            stage(next_backup, "final", out2, part_bytes=64, part_objects=2)
            index2 = json.loads((out2 / "index.json").read_text())
            self.assertEqual(set(index2["uuids"]), {new_uuid})
            final_uuid = index2["uuids"][new_uuid]
            self.assertNotIn(final_uuid, (info["uuid"], new_uuid))
            for key in info["keys"]:
                doc, _ = metadata((out2 / "objects" / key).read_bytes())
                self.assertEqual(doc["table-uuid"], final_uuid)
                self.assertEqual(doc["location"], "s3://final/h")
                self.assertEqual(doc["properties"], info["properties"][key])
                self.assertEqual(
                    [(entry["metadata-file"], entry["timestamp-ms"])
                     for entry in doc["metadata-log"]],
                    [("s3://final/" + previous, timestamp)
                     for previous, timestamp in info["logs"][key]],
                )
            self.assertEqual(index2["tables"],
                             {"db/tables/h": "s3://final/h/d.metadata.json"})
            self.assertEqual(set(index2["objects"]), set(files))

    def test_metadata_history_duplicate_and_cycle_refusals(self):
        index, files, info = history_fixture()
        origin = "s3://original/"
        doc, compressed = metadata(files["h/d.metadata.json"])
        duplicate = copy.deepcopy(doc)
        duplicate["metadata-log"] = [duplicate["metadata-log"][0],
                                     duplicate["metadata-log"][0]]
        broken = dict(files)
        broken["h/d.metadata.json"] = encode_doc(duplicate, compressed)
        idx = {**index, "objects": {k: digest(v) for k, v in broken.items()}}
        with self.assertRaisesRegex(ValueError, "duplicate metadata log entry"):
            prepare(idx, broken.__getitem__, "dst")

        cycle_files = dict(files)
        first, first_compressed = metadata(cycle_files["h/a.metadata.json"])
        first["metadata-log"] = [{"metadata-file": origin + "h/b.metadata.json",
                                  "timestamp-ms": 50}]
        cycle_files["h/a.metadata.json"] = encode_doc(first, first_compressed)
        second, second_compressed = metadata(cycle_files["h/b.metadata.json"])
        second["metadata-log"] = [{"metadata-file": origin + "h/a.metadata.json",
                                   "timestamp-ms": 40}]
        cycle_files["h/b.metadata.json"] = encode_doc(second, second_compressed)
        idx = {**index, "objects": {k: digest(v) for k, v in cycle_files.items()}}
        with self.assertRaisesRegex(ValueError, "cyclic metadata history"):
            prepare(idx, cycle_files.__getitem__, "dst")

        cycle3 = dict(files)
        for key, next_key in (("h/a.metadata.json", "h/b.metadata.json"),
                              ("h/b.metadata.json", "h/c.metadata.json"),
                              ("h/c.metadata.json", "h/a.metadata.json")):
            doc, compressed = metadata(cycle3[key])
            doc["metadata-log"] = [{"metadata-file": origin + next_key,
                                    "timestamp-ms": 1}]
            cycle3[key] = encode_doc(doc, compressed)
        idx = {**index, "objects": {k: digest(v) for k, v in cycle3.items()}}
        with self.assertRaisesRegex(ValueError, "cyclic metadata history"):
            prepare(idx, cycle3.__getitem__, "dst")

    def test_audit_events_archive_shared_transfer(self):
        index, files, info = audit_events_fixture()
        plan = info["plan"]
        self.assertEqual(plan["identifier"],
                         {"namespace": [info["namespace"]], "name": "events"})
        self.assertEqual(plan["requirements"][0],
                         {"type": "assert-table-uuid", "uuid": info["events_uuid"]})
        self.assertEqual(plan["requirements"][1],
                         {"type": "assert-ref-snapshot-id", "ref": "main",
                          "snapshot-id": None})
        self.assertEqual([s["manifest-list"] for s in info["events"]["snapshots"]],
                         [s["manifest-list"] for s in info["archive"]["snapshots"]])
        self.assertNotEqual(info["events"]["snapshots"][0]["timestamp-ms"],
                            info["archive"]["snapshots"][0]["timestamp-ms"])
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            backup = write_backup(root / "backup", index, files)
            out1 = root / "out1"
            stage(backup, "middle", out1, part_bytes=64, part_objects=2)
            index1 = json.loads((out1 / "index.json").read_text())
            archive_new = index1["uuids"][info["archive_uuid"]]
            events_new = index1["uuids"][info["events_uuid"]]
            self.assertNotEqual(archive_new, events_new)
            archive_doc, compressed = metadata(
                (out1 / "objects/db/tables/events_archive/current.metadata.json").read_bytes())
            events_doc, _ = metadata(
                (out1 / "objects/db/tables/events/current.metadata.json").read_bytes())
            self.assertTrue(compressed)
            self.assertEqual(archive_doc["table-uuid"], archive_new)
            self.assertEqual(events_doc["table-uuid"], events_new)
            self.assertEqual(archive_doc["location"], "s3://middle/db/tables/events_archive")
            self.assertEqual(events_doc["location"], "s3://middle/db/tables/events")
            self.assertEqual(archive_doc["properties"], info["archive"]["properties"])
            self.assertEqual(events_doc["properties"], info["events"]["properties"])
            archive_lists = [s["manifest-list"] for s in archive_doc["snapshots"]]
            events_lists = [s["manifest-list"] for s in events_doc["snapshots"]]
            self.assertEqual(archive_lists, [
                "s3://middle/db/tables/events_archive/l1.avro",
                "s3://middle/db/tables/events_archive/l2.avro"])
            self.assertEqual(events_lists, archive_lists)
            self.assertEqual([s["timestamp-ms"] for s in archive_doc["snapshots"]],
                             [1000, 1001])
            self.assertEqual([s["timestamp-ms"] for s in events_doc["snapshots"]],
                             [s["timestamp-ms"] for s in info["events"]["snapshots"]])
            self.assertEqual(events_doc["current-snapshot-id"], 11)
            self.assertEqual(events_doc["refs"],
                             {"main": {"snapshot-id": 11, "type": "branch"}})
            self.assertEqual(archive_doc["refs"],
                             {"main": {"snapshot-id": 11, "type": "branch"}})
            self.assertEqual([s["snapshot-id"] for s in events_doc["snapshots"]], [10, 11])
            self.assertEqual(events_doc["snapshots"][1]["parent-snapshot-id"], 10)
            listed = records((out1 / "objects/db/tables/events_archive/l2.avro").read_bytes())
            self.assertEqual([row["manifest_path"] for row in listed], [
                "s3://middle/db/tables/events_archive/m1.avro",
                "s3://middle/db/tables/events_archive/m2.avro"])
            manifest_one = (out1 / "objects/db/tables/events_archive/m1.avro").read_bytes()
            manifest_two = (out1 / "objects/db/tables/events_archive/m2.avro").read_bytes()
            self.assertEqual([row["manifest_length"] for row in listed],
                             [len(manifest_one), len(manifest_two)])
            self.assertEqual(record(manifest_one)["data_file"]["file_path"],
                             "s3://middle/db/tables/events_archive/d1.parquet")
            self.assertEqual(
                (out1 / "objects/db/tables/events_archive/d1.parquet").read_bytes(),
                b"event-one")
            self.assertEqual(set(index1["objects"]), set(files))

            next_backup = root / "next-backup"
            shutil.copytree(out1 / "objects", next_backup / "objects")
            next_index = {
                "bucket": "middle",
                "quiescent": True,
                "unsettled": 0,
                "tables": index1["tables"],
                "objects": index1["objects"],
            }
            (next_backup / "index.json").write_text(json.dumps(next_index))
            out2 = root / "out2"
            stage(next_backup, "final", out2, part_bytes=80, part_objects=3)
            index2 = json.loads((out2 / "index.json").read_text())
            self.assertEqual(set(index2["uuids"]), {archive_new, events_new})
            archive_final = index2["uuids"][archive_new]
            events_final = index2["uuids"][events_new]
            self.assertNotIn(archive_final, (info["archive_uuid"], archive_new))
            self.assertNotIn(events_final, (info["events_uuid"], events_new))
            self.assertNotEqual(archive_final, events_final)
            archive_doc2, _ = metadata(
                (out2 / "objects/db/tables/events_archive/current.metadata.json").read_bytes())
            events_doc2, _ = metadata(
                (out2 / "objects/db/tables/events/current.metadata.json").read_bytes())
            self.assertEqual(archive_doc2["table-uuid"], archive_final)
            self.assertEqual(events_doc2["table-uuid"], events_final)
            final_lists = [
                "s3://final/db/tables/events_archive/l1.avro",
                "s3://final/db/tables/events_archive/l2.avro",
            ]
            self.assertEqual([s["manifest-list"] for s in archive_doc2["snapshots"]],
                             final_lists)
            self.assertEqual([s["manifest-list"] for s in events_doc2["snapshots"]],
                             final_lists)
            self.assertEqual([s["timestamp-ms"] for s in events_doc2["snapshots"]],
                             [s["timestamp-ms"] for s in info["events"]["snapshots"]])
            self.assertEqual(events_doc2["properties"], info["events"]["properties"])
            self.assertEqual(archive_doc2["properties"], info["archive"]["properties"])
            self.assertEqual(set(index2["objects"]), set(files))


if __name__ == "__main__":
    unittest.main()
