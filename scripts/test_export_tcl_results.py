#!/usr/bin/env python3
"""Regression tests for scripts/export_tcl_results.py.

Run with: python3 scripts/test_export_tcl_results.py
"""

import json
import subprocess
import unittest
from unittest import mock

import export_tcl_results


def cli_output(rows):
    """Mimic `vibesql --format json`: the array, then a row-count trailer."""
    stdout = f"{json.dumps(rows)}\n{len(rows)} rows\n"
    return subprocess.CompletedProcess(args=[], returncode=0, stdout=stdout, stderr="")


class NullMetadataTest(unittest.TestCase):
    """SQL NULL metadata stays a string; machine_tag stays nullable."""

    ROW = {
        "run_id": "1",
        "started_at": "2026-01-01T00:00:00",
        "completed_at": None,
        "git_commit": None,
        "total_files": "1",
        "total_tests": "1",
        "passed": "0",
        "failed": "0",
        "skipped": "1",
        "parse_errors": "0",
        "machine_tag": None,
    }

    def test_latest_run(self):
        with mock.patch("subprocess.run", return_value=cli_output([self.ROW])):
            run = export_tcl_results.get_latest_run()

        self.assertEqual(run["started_at"], "2026-01-01T00:00:00")
        self.assertEqual(run["completed_at"], "NULL")
        self.assertEqual(run["git_commit"], "NULL")
        self.assertIsNone(run["machine_tag"])

    def test_history(self):
        with mock.patch("subprocess.run", return_value=cli_output([self.ROW])):
            history = export_tcl_results.get_run_history()

        self.assertEqual(history[0]["date"], "2026-01-01T00:00:00")
        self.assertEqual(history[0]["commit"], "NULL")


if __name__ == "__main__":
    unittest.main()
