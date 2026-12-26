import importlib.util
import json
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

MODULE_PATH = Path(__file__).with_name("stage3b-physical.py")
spec = importlib.util.spec_from_file_location("stage3b_physical", MODULE_PATH)
physical = importlib.util.module_from_spec(spec)
assert spec.loader is not None
spec.loader.exec_module(physical)


class PhysicalVerifierTests(unittest.TestCase):
    def test_s3_uri_and_relocation_normalization(self):
        self.assertEqual(
            physical.parse_s3_uri("s3://warehouse/d_x/meta.json", "warehouse"),
            ("warehouse", "d_x/meta.json"),
        )
        for bad, pattern in [
            ("s3://warehouse/../escape", "unsafe key"),
            ("s3://warehouse/a", "foreign bucket"),
            ("http://warehouse/a", "not an s3 URI"),
        ]:
            with self.assertRaisesRegex(physical.VerifyError, pattern):
                physical.parse_s3_uri(bad, "other" if "a" in bad and "warehouse" in bad else None)

        doc = {
            "table-uuid": "11111111-1111-4111-8111-111111111111",
            "location": "s3://one/table",
            "metadata-log": [{"metadata-file": "s3://one/table/old.metadata.json", "timestamp-ms": 1}],
            "snapshots": [{"snapshot-id": 42, "manifest-list": "s3://one/table/list.avro", "sequence-number": 1}],
            "schemas": [{"schema-id": 0, "fields": []}],
            "properties": {"keep": "yes"},
        }
        moved = {
            **doc,
            "table-uuid": "22222222-2222-4222-8222-222222222222",
            "location": "s3://two/table",
            "metadata-log": [{"metadata-file": "s3://two/table/old.metadata.json", "timestamp-ms": 1}],
            "snapshots": [{"snapshot-id": 42, "manifest-list": "s3://two/table/list.avro", "sequence-number": 1}],
        }
        self.assertEqual(physical.normalize_metadata(doc), physical.normalize_metadata(moved))
        changed = {**moved, "properties": {"keep": "no"}}
        self.assertNotEqual(physical.normalize_metadata(doc), physical.normalize_metadata(changed))
        changed_snapshot = {
            **moved,
            "snapshots": [{"snapshot-id": 43, "manifest-list": "s3://two/table/list.avro", "sequence-number": 1}],
        }
        self.assertNotEqual(physical.normalize_metadata(doc), physical.normalize_metadata(changed_snapshot))

    def test_metadata_rejects_v1_and_statistics(self):
        for doc in [
            {"format-version": 1},
            {"format-version": 2, "statistics": [{"snapshot-id": 1}]},
            {"format-version": 2, "partition-statistics": [{"snapshot-id": 1}]},
        ]:
            raw = json.dumps(doc).encode()
            with self.assertRaises(physical.VerifyError):
                physical.decode_metadata(raw)

    def test_verify_parts_accepts_coverage_and_rejects_gaps_or_tampering(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            objects = {
                "a/one.bin": b"abcdef",
                "a/two.bin": b"xyz",
            }
            hashes = {key: physical.sha256(data) for key, data in objects.items()}
            for key, data in objects.items():
                path = root / "objects" / key
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(data)
            items = [
                {
                    "key": "a/one.bin",
                    "object_sha256": hashes["a/one.bin"],
                    "size": 6,
                    "offset": 0,
                    "length": 4,
                    "sha256": physical.sha256(b"abcd"),
                },
                {
                    "key": "a/one.bin",
                    "object_sha256": hashes["a/one.bin"],
                    "size": 6,
                    "offset": 4,
                    "length": 2,
                    "sha256": physical.sha256(b"ef"),
                },
                {
                    "key": "a/two.bin",
                    "object_sha256": hashes["a/two.bin"],
                    "size": 3,
                    "offset": 0,
                    "length": 3,
                    "sha256": physical.sha256(b"xyz"),
                },
            ]

            def write_parts(chunks):
                parts_dir = root / "parts"
                parts_dir.mkdir(exist_ok=True)
                summary = []
                for index, chunk in enumerate(chunks):
                    raw = json.dumps(
                        {"format": 1, "bucket": "target", "part": index, "items": chunk},
                        separators=(",", ":"),
                    ).encode()
                    name = f"{index:06d}.json"
                    (parts_dir / name).write_bytes(raw)
                    summary.append({
                        "path": f"parts/{name}",
                        "sha256": physical.sha256(raw),
                        "size": len(raw),
                        "items": len(chunk),
                        "bytes": sum(item["length"] for item in chunk),
                    })
                (root / "index.json").write_text(json.dumps({
                    "bucket": "target",
                    "objects": hashes,
                    "parts": summary,
                }))

            write_parts([items[:2], items[2:]])
            metrics = physical.verify_parts(root, "target", hashes)
            self.assertEqual(metrics, {"parts": 2, "chunks": 3, "bytes": 9, "items": 3})

            # A missing byte range is rejected.
            write_parts([items[:1], items[1:]])
            broken = json.loads((root / "parts" / "000001.json").read_text())
            broken["items"][0]["offset"] = 3
            broken["items"][0]["length"] = 3
            broken["items"][0]["sha256"] = physical.sha256(b"def")
            raw = json.dumps(broken, separators=(",", ":")).encode()
            part_path = root / "parts" / "000001.json"
            part_path.write_bytes(raw)
            index = json.loads((root / "index.json").read_text())
            index["parts"][1]["sha256"] = physical.sha256(raw)
            index["parts"][1]["size"] = len(raw)
            index["parts"][1]["bytes"] = sum(item["length"] for item in broken["items"])
            (root / "index.json").write_text(json.dumps(index))
            with self.assertRaisesRegex(physical.VerifyError, "gap/overlap"):
                physical.verify_parts(root, "target", hashes)

            # A chunk with the wrong digest is rejected.
            write_parts([items[:2], items[2:]])
            broken = json.loads((root / "parts" / "000000.json").read_text())
            broken["items"][0]["sha256"] = physical.sha256(b"tampered")
            raw = json.dumps(broken, separators=(",", ":")).encode()
            (root / "parts" / "000000.json").write_bytes(raw)
            index = json.loads((root / "index.json").read_text())
            index["parts"][0]["sha256"] = physical.sha256(raw)
            index["parts"][0]["size"] = len(raw)
            (root / "index.json").write_text(json.dumps(index))
            with self.assertRaisesRegex(physical.VerifyError, "chunk checksum mismatch"):
                physical.verify_parts(root, "target", hashes)

    def test_contains_text_handles_avro_bytes_fields(self):
        value = {"bounds": b"\x00s3://old/x", "path": "s3://new/x", "nested": [b"\xff"]}
        self.assertTrue(physical.contains_text(value, "s3://old/"))
        self.assertTrue(physical.contains_text(value, "s3://new/"))
        self.assertFalse(physical.contains_text(value, "s3://missing/"))
        self.assertEqual(
            list(physical.string_values({"a": ["s3://one/x", 2], "b": b"ignored"})),
            ["a", "s3://one/x", "b"],
        )

    @unittest.skipUnless(shutil.which("duckdb"), "DuckDB CLI not installed")
    def test_duckdb_reads_parquet_rows(self):
        with tempfile.TemporaryDirectory() as tmp:
            parquet = Path(tmp) / "data.parquet"
            subprocess.run(
                [
                    shutil.which("duckdb"),
                    "-c",
                    f"COPY (SELECT * FROM (VALUES (2, 'two'), (1, 'one')) t(ID, LABEL)) "
                    f"TO '{parquet}' (FORMAT parquet)",
                ],
                check=True,
                capture_output=True,
                text=True,
            )
            rows = physical.sort_rows(physical.read_parquet_rows(parquet, ["ID", "LABEL"]))
            self.assertEqual(rows, [["1", "one"], ["2", "two"]])


if __name__ == "__main__":
    unittest.main()
