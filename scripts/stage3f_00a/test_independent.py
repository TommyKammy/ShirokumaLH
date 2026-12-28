"""Synthetic reviewer records only. No capture, signing or external access."""
from hashlib import sha256
import unittest

import independent as scope


def reply():
    negative = [5, 4, 5, 1, 3, 3, 3, 2, 1, 2, 3, 3, 4, 3, 1, 1, 1, 1, 2, 2, 3,
                2, 3, 1, 1, 3, 5, 3, 8, 5, 5, 3, 6]
    lines = [f"00a-{i:03} {2 if i in (27, 28) else 1} {n} {2 if i < 3 else 1}"
             for i, n in enumerate(negative, 1)]
    return "\n".join(["SCOPE", *lines, "END",
                      "AMOUNTS 170 307 444 -581 718 855 992 -1129 1266 1403 1540 -1677"])


class Expansion(unittest.TestCase):
    def test_unbound_scope(self):
        raw = scope.expand()
        self.assertEqual(sha256(raw).hexdigest(),
                         "19cf636474cfdf6f39e4af3cbcf82d48bc12a4f25a5053bdeb0324ec97f5132f")
        self.assertEqual(scope.expand(reply()), raw)
        self.assertNotIn(b"\r", raw)
        self.assertTrue(raw.endswith(b"\n"))
        rows = [s.split("\t") for s in raw.decode().splitlines()[1:]]
        self.assertEqual(len(rows), 288)
        self.assertTrue(all(len(r) == 12 and r[5] == "未記入" and r[-2:] == ["未記入"] * 2
                            for r in rows))
        for env in ("Native", "Workersローカル"):
            self.assertEqual([sum(r[2] == env and tag in r[3] for r in rows)
                              for tag in (":ok", ":ng")], [37, 107])
        self.assertEqual(rows[0][3], "local:ok01:r1")
        self.assertEqual(rows[1][3], "local:ok01:r2")
        self.assertEqual(rows[12][2], "Workersローカル")
        self.assertEqual(rows[-1][8], "再試験時の上限変更")

    def test_inconsistent_instructions(self):
        for before, after in (("SCOPE", "SCOPE\nSCOPE"), ("END", ""), ("AMOUNTS", "AMOUNT"),
                              ("-581", "581"), ("001 1 5 2", "001 1 5 1"),
                              ("00a-002", "00a-001"), ("00a-030 1 5 1\n", ""),
                              ("00a-027 2 5", "00a-027 1 6")):
            with self.subTest(before=before), self.assertRaises(ValueError):
                scope.expand(reply().replace(before, after))

    def test_unverified_binding(self):
        with self.assertRaises(ValueError):
            scope.expand(baseline="f" * 64)
        with self.assertRaises(ValueError):
            scope.expand(reply(), "unapproved")

    def test_reject_drift(self):
        with self.assertRaisesRegex(ValueError, "frozen source changed"):
            scope.read_source(scope.DOCS / "stage-3f-00a/trials.tsv", "0" * 64)


if __name__ == "__main__":
    unittest.main()
