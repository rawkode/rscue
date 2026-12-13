"""Check the correctness gates used by the CLI benchmarks."""
import contextlib
import io
from pathlib import Path
import subprocess
import unittest
from unittest.mock import patch

import bench_projects as bench


class ProjectBenchmarks(unittest.TestCase):
    def test_compare_json_streams(self):
        first = bench.documents('{"a":true, "b":1}\n[2]')
        self.assertTrue(bench.equal(first, bench.documents('{"b":1.0,"a":true}[2e0]')))
        self.assertFalse(bench.equal(first, bench.documents('{"b":1,"a":1}[2]')))
        self.assertFalse(bench.equal(first, bench.documents('[2]{"a":true,"b":1}')))
        self.assertFalse(bench.equal(bench.documents("9007199254740993.0"),
                                     bench.documents("9007199254740992.0")))

    def test_reject_invalid_streams(self):
        for output in ("", "1\n[", '{"a":1,"a":2}', "NaN", "Infinity"):
            with self.subTest(output=output), self.assertRaises(ValueError):
                bench.documents(output)

    def test_failed_sample_cannot_contribute_a_partial_median(self):
        seen = []
        stdout = io.StringIO()
        stderr = io.StringIO()

        def run(args, **kwargs):
            binary = args[0]
            seen.append(binary)
            if binary == "old" and seen.count(binary) == 2:
                raise subprocess.TimeoutExpired(args, 90)
            return subprocess.CompletedProcess(args, 0, b'{"ok":true}', b"")

        with patch.object(bench, "run", run), contextlib.redirect_stdout(stdout), \
                contextlib.redirect_stderr(stderr):
            ok = bench.benchmark(Path("."), "project", ".", ["go", "old", "new"], 5)
        self.assertFalse(ok)
        self.assertEqual(seen.count("go"), 5)
        self.assertEqual(seen.count("new"), 5)
        self.assertEqual(seen.count("old"), 2)
        self.assertNotIn("old", stdout.getvalue())
        self.assertIn("old", stderr.getvalue())
        self.assertEqual(len(stdout.getvalue().splitlines()), 2)


if __name__ == "__main__":
    unittest.main()
