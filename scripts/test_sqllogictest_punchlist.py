"""Exercise the SQLLogicTest punchlist command with results JSON."""

import json
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path


@unittest.skipUnless(shutil.which("jq"), "the punchlist command requires jq")
class TestSqlLogicTestPunchlist(unittest.TestCase):
    def punchlist(self, data):
        command = Path(__file__).resolve().with_name("sqllogictest")
        with tempfile.TemporaryDirectory() as directory:
            results = Path(directory) / "results.json"
            report = Path(directory) / "punchlist.md"
            results.write_text(json.dumps(data), encoding="utf-8")

            process = subprocess.run(
                ["bash", str(command), "punchlist", "--from", str(results), "--output", str(report)],
                capture_output=True,
                text=True,
            )

            self.assertEqual(process.returncode, 0, process.stderr)
            return report.read_text(encoding="utf-8")

    def test_every_failing_file_is_listed(self):
        paths = [f"select/fail-{number:03}.test" for number in range(1, 121)]
        markdown = self.punchlist(
            {
                "summary": {"total": 120, "passed": 0, "failed": 120, "pass_rate": 0.0},
                "detailed_failures": [
                    {"file_path": path, "failures": [{"error_message": "Wrong\nresult"}]}
                    for path in paths
                ],
            }
        )

        listed = [line for line in markdown.splitlines() if line.startswith("- [ ] ")]
        self.assertEqual(listed, [f"- [ ] {path} - Wrong result" for path in paths])

    def test_mixed_results_include_the_failing_file(self):
        counts = {"passed": 1, "failed": 1}
        summary = {"total": 2, **counts, "pass_rate": 50.0}
        category = {**summary, "skipped": 0}
        cumulative_summary = {
            **counts,
            "total_available_files": 3,
            "total_tested_files": 2,
            "pass_rate": 50.0,
        }
        formats = {
            "runner": {"summary": summary, "categories": {"select": category}},
            "cumulative": {
                "summary": cumulative_summary,
                "categories": {"select": {"total": 2, **counts}},
            },
            "flat": {**summary, "categories": {"select": category}},
            "flat badge": {
                **counts,
                "total_tested": 2,
                "pass_rate": 50.0,
                "categories": {"select": category},
            },
        }
        failures = [
            {
                "file_path": "select/failing.test",
                "failures": [{"error_message": "Wrong result"}],
            }
        ]

        for name, data in formats.items():
            with self.subTest(format=name):
                markdown = self.punchlist({**data, "detailed_failures": failures})

                self.assertRegex(markdown, r"(?m)^Pass rate: 50(?:\.0)?% \(1/2 files\)$")
                self.assertRegex(markdown, r"(?m)^- \[ \] select: 50(?:\.0)?% \(1/2\)$")
                self.assertIn("## Failing Files (1)", markdown)
                self.assertIn("- [ ] select/failing.test - Wrong result", markdown)
