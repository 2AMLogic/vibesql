"""Regression tests for the native Tcl worker."""

import errno
import io
import unittest
from contextlib import redirect_stdout
from unittest.mock import patch

import tcl_runner


class NativeTclWorkerTests(unittest.TestCase):
    @patch.object(tcl_runner, "resolve_tclsh", return_value="tclsh")
    def test_workdir_creation_failure_returns_error_marker(self, _resolve_tclsh):
        error = OSError(errno.ENOSPC, "No space left on device")
        output = io.StringIO()
        with patch.object(tcl_runner.tempfile, "mkdtemp", side_effect=error), redirect_stdout(output):
            result = tcl_runner.run_native_tcl("example.test", "shim.tcl")

        self.assertEqual(output.getvalue(), f"Error running example.test: {error}\n")
        marker = tcl_runner.TestResult(
            test_name="RUNNER ERROR",
            file_path="example.test",
            test_type="native-tcl",
            status="error",
            sql="",
            error_message=str(error),
        )
        self.assertEqual(result, (0, 1, 0, [f"RUNNER ERROR: {error}"], [marker]))
