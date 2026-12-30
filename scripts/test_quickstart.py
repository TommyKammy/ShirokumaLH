"""Regression guards for exact result checks and demo-only cleanup."""

import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

from quickstart import check


class DemoTest(unittest.TestCase):
    def test_comparison_rejects_loss_duplication_and_null_changes(self):
        expected = [(1, None), (2, 0)]
        for actual in [
            expected[:1],
            expected[::-1],
            [expected[0]] * 2,
            [(1, 0), (2, 0)],
        ]:
            with self.subTest(actual=actual), self.assertRaises(RuntimeError):
                check(actual, expected, "negative")

    def test_cleanup_is_scoped_and_idempotent(self):
        import hashlib

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            scripts = root / "scripts"
            scripts.mkdir()
            script = scripts / "quickstart.sh"
            shutil.copyfile(Path(__file__).with_name(script.name), script)
            (scripts / "stage3n_tlc.sha256").write_text(
                hashlib.sha256(b"pinned").hexdigest() + "  01.parquet\n"
            )
            cache = root / "target/lh-quickstart"
            cache.mkdir(parents=True)
            sample = cache / "01.parquet"
            other = cache / "keep"
            other.write_text("user")
            cmd = ["bash", str(script), "clean"]
            sample.symlink_to(other)
            result = subprocess.run(cmd, capture_output=True, check=False)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(b"symbolic link", result.stderr)
            sample.unlink()
            sample.write_text("unrelated")
            self.assertNotEqual(
                subprocess.run(cmd, capture_output=True, check=False).returncode, 0
            )
            self.assertEqual(sample.read_text(), "unrelated")
            sample.write_text("pinned")
            for _ in range(2):
                subprocess.run(cmd, check=True)
            self.assertFalse(sample.exists())
            self.assertEqual(other.read_text(), "user")


if __name__ == "__main__":
    unittest.main()
