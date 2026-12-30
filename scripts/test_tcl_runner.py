"""Regression tests for the native Tcl worker."""

import errno
import io
import sys
import unittest
from contextlib import redirect_stderr, redirect_stdout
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

    def test_setup_failure_and_success_are_checkpointed_in_both_job_modes(self):
        def run_file(file_path, shim_path, verbose, timeout):
            if file_path == "broken.test":
                raise OSError(errno.ENOSPC, "No space left on device")
            row = tcl_runner.TestResult("ok", file_path, "native-tcl", "passed", "")
            return 1, 0, 0, [], [row]

        for jobs in ("1", "3"):
            with self.subTest(jobs=jobs):
                batches = []

                def record_batch(rows, run_id, db_path, vibesql_path):
                    batches.append((run_id, [(row.file_path, row.status) for row in rows]))

                argv = [
                    "tcl_runner.py", "--native-tcl", "--jobs", jobs, "--batch-size", "1",
                    "--vibesql", sys.executable, "--results-db", "results.vbsql",
                    "--files", "broken.test", "healthy.test",
                ]
                with (
                    patch.object(sys, "argv", argv),
                    patch.object(tcl_runner, "_run_native_tcl_file", side_effect=run_file),
                    patch.object(tcl_runner, "allocate_run_id", return_value=7),
                    patch.object(tcl_runner, "upsert_run_summary"),
                    patch.object(tcl_runner, "insert_detail_rows", side_effect=record_batch),
                    redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()),
                    self.assertRaises(SystemExit) as exit_status,
                ):
                    tcl_runner.main()

                self.assertEqual(exit_status.exception.code, 1)
                self.assertCountEqual(batches, [
                    (7, [("broken.test", "error")]),
                    (7, [("healthy.test", "passed")]),
                ])
