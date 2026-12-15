"""Check descriptor ownership without requiring user namespaces or cgroups."""
import contextlib
import io
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from compare import invoke, readers, writers


class Pipeline(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.task = Path(work.name)
        self.output = self.task / "stdout.pipe"
        self.errors = self.task / "stderr.pipe"
        os.mkfifo(self.output, 0o600)
        os.mkfifo(self.errors, 0o600)

    def test_launch_results(self):
        args = [sys.executable, "-c", "print(42)"]
        self.assertEqual(invoke(args, self.task, subprocess.PIPE), 42)
        with readers(self.task) as fd, writers(self.task) as (out, err):
            self.assertIsNone(invoke(args, self.task, out, err))
            self.assertEqual(os.read(fd, 3), b"42\n")
        self.assertTrue(out.closed and err.closed)
        with self.assertRaises(OSError):
            os.fstat(fd)

    def test_failure_diagnostics(self):
        for detail in (b"", b"setup failed"):
            with contextlib.redirect_stderr(io.StringIO()) as log:
                with self.assertRaisesRegex(RuntimeError, "launch"):
                    with readers(self.task) as fd, writers(self.task) as (out, err):
                        args = [sys.executable, "-c", "import sys; sys.stderr.write(sys.argv[1]); sys.exit(1)",
                                detail.decode()]
                        invoke(args, self.task, out, err)
            self.assertEqual(log.getvalue(), "task stderr: setup failed\n" if detail else "")
            self.assertTrue(out.closed and err.closed)
            with self.assertRaises(OSError):
                os.fstat(fd)

    def test_partial_open(self):
        self.errors.unlink()
        self.errors.mkdir()
        with open(self.output, "r+b", buffering=0):
            count = len(os.listdir("/proc/self/fd"))
            for opener in readers, writers:
                with self.assertRaises(IsADirectoryError), opener(self.task):
                    self.fail("opened invalid second stream")
                self.assertEqual(len(os.listdir("/proc/self/fd")), count)


if __name__ == "__main__":
    unittest.main()
