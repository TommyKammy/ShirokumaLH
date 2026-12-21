import copy
import gzip
import io
import json
import tempfile
import unittest
from pathlib import Path

import fastavro

from restore_iceberg import audit_commit, digest, metadata, prepare, stage


def encode(fields, **values):
    schema = {"name": "manifest", "type": "record",
              "fields": [{"name": k, "type": v} for k, v in fields.items()]}
    buf = io.BytesIO()
    fastavro.writer(buf, schema, [values], metadata={"iceberg": "test"})
    return buf.getvalue()


def record(raw):
    reader = fastavro.reader(io.BytesIO(raw))
    assert reader.metadata["iceberg"] == "test"
    return next(reader)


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
        for path, content in (("s3://original/other/a.avro", 0), (self.origin + "a.avro", 1)):
            manifest = self.files["table/a.avro"]
            files = {**self.files, path.removeprefix("s3://original/"): manifest}
            files["table/list.avro"] = encode(
                {"manifest_path": "string", "manifest_length": "long", "content": "int"},
                manifest_path=path, manifest_length=len(manifest), content=content)
            self.index["objects"] = {k: digest(v) for k, v in files.items()}
            with self.assertRaisesRegex(ValueError, "cross-table|delete manifest"):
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


if __name__ == "__main__":
    unittest.main()
