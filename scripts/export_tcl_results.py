#!/usr/bin/env python3
"""
Export TCL test results to website data format.

Reads test results from the TCL test database and exports conformance data
for the web demo.

Usage:
    python scripts/export_tcl_results.py
    python scripts/export_tcl_results.py --output web-demo/public/conformance/
"""

import argparse
import json
import os
import re
import subprocess
import sys
from datetime import datetime
from pathlib import Path
from typing import Any, Dict, List, Optional


# Default paths
RESULTS_DB = os.path.expanduser("~/.vibesql/test_results/tcl_test_results.vbsql")
VIBESQL_BIN = "./target/release/vibesql"


def get_repo_root() -> Path:
    """Get the repository root directory."""
    return Path(__file__).parent.parent


def query_db(sql: str, db_path: str = RESULTS_DB) -> List[Dict[str, Optional[str]]]:
    """Query the database and return one column-name -> value dict per row.

    The CLI's JSON output encodes each value as a string, or null for SQL NULL.
    Returns an empty list if the query fails.
    """
    try:
        result = subprocess.run(
            [VIBESQL_BIN, db_path, "--format", "json", "-c", sql],
            capture_output=True,
            text=True,
            timeout=30,
        )
        if result.returncode != 0:
            return []
        # A row-count trailer follows the array, so decode only the leading value.
        rows, _ = json.JSONDecoder().raw_decode(result.stdout.lstrip())
        return rows
    except Exception as e:
        print(f"Error querying database: {e}", file=sys.stderr)
        return []


def as_text(value: Optional[str]) -> str:
    """Keep metadata fields strings in the version 1.0 export.

    The web demo types them as non-nullable, and SQL NULL has always been
    exported as the string "NULL".
    """
    return "NULL" if value is None else value


def get_latest_run() -> Optional[Dict]:
    """Get the latest test run that has per-test detail rows.

    A summary row in ``tcl_test_runs`` can outpace ``tcl_test_results`` when a
    run records zero detail rows. The per-file/per-category exports key off this
    run_id against the detail table, so returning the bare ``MAX(run_id)``
    summary would yield empty per-file data for the "latest" run. We restrict to
    the latest run that actually has detail rows, falling back to the latest
    summary run only when no detail rows exist at all.
    """
    rows = query_db("""
        SELECT run_id, started_at, completed_at, git_commit,
               total_files, total_tests, passed, failed, skipped, parse_errors,
               machine_tag
        FROM tcl_test_runs
        WHERE run_id = COALESCE(
            (SELECT MAX(run_id) FROM tcl_test_results),
            (SELECT MAX(run_id) FROM tcl_test_runs)
        )
        LIMIT 1
    """)

    if not rows:
        return None

    row = rows[0]
    return {
        "run_id": int(row["run_id"]) if row["run_id"] else 0,
        "started_at": as_text(row["started_at"]),
        "completed_at": as_text(row["completed_at"]),
        "git_commit": as_text(row["git_commit"]),
        "total_files": int(row["total_files"]) if row["total_files"] else 0,
        "total_tests": int(row["total_tests"]) if row["total_tests"] else 0,
        "passed": int(row["passed"]) if row["passed"] else 0,
        "failed": int(row["failed"]) if row["failed"] else 0,
        "skipped": int(row["skipped"]) if row["skipped"] else 0,
        "parse_errors": int(row["parse_errors"]) if row["parse_errors"] else 0,
        "machine_tag": row.get("machine_tag") or None,
    }


def get_results_by_file(run_id: int) -> List[Dict]:
    """Get test results grouped by file."""
    rows = query_db(f"""
        SELECT file_path,
               COUNT(*) as total,
               SUM(CASE WHEN status = 'passed' THEN 1 ELSE 0 END) as passed,
               SUM(CASE WHEN status = 'failed' THEN 1 ELSE 0 END) as failed,
               SUM(CASE WHEN status = 'skipped' THEN 1 ELSE 0 END) as skipped
        FROM tcl_test_results
        WHERE run_id = {run_id}
        GROUP BY file_path
        ORDER BY file_path
    """)

    return [
        {
            "file": row["file_path"].split('/')[-1],
            "path": row["file_path"],
            "total": int(row["total"]) if row["total"] else 0,
            "passed": int(row["passed"]) if row["passed"] else 0,
            "failed": int(row["failed"]) if row["failed"] else 0,
            "skipped": int(row["skipped"]) if row["skipped"] else 0,
        }
        for row in rows
    ]


def get_results_by_category(by_file: List[Dict]) -> Dict[str, Dict]:
    """Fold per-file totals into categories (test file prefix)."""
    # Group by category (file name prefix like 'select', 'where', etc.)
    categories: Dict[str, Dict] = {}

    for entry in by_file:
        # Remove .test extension and trailing numbers
        category = re.sub(r'\d*\.test$', '', entry["file"]) or "other"
        totals = categories.setdefault(
            category, {"total": 0, "passed": 0, "failed": 0, "skipped": 0}
        )
        for key in totals:
            totals[key] += entry[key]

    # Calculate pass rates
    for cat in categories.values():
        testable = cat["total"] - cat["skipped"]
        cat["pass_rate"] = round(cat["passed"] / testable * 100, 1) if testable > 0 else 0.0

    return categories


def get_failure_patterns(run_id: int, limit: int = 20) -> List[Dict]:
    """Get common failure patterns."""
    rows = query_db(f"""
        SELECT error_message,
               COUNT(*) as count
        FROM tcl_test_results
        WHERE run_id = {run_id}
        AND status = 'failed'
        AND error_message IS NOT NULL
        GROUP BY error_message
        ORDER BY count DESC
        LIMIT {limit}
    """)

    return [
        {
            "error": row["error_message"][:100] if row["error_message"] else "Unknown",
            "count": int(row["count"]) if row["count"] else 0,
        }
        for row in rows
    ]


def get_run_history(limit: int = 10) -> List[Dict]:
    """Get recent test run history."""
    rows = query_db(f"""
        SELECT run_id, started_at, git_commit,
               total_tests, passed, failed, skipped
        FROM tcl_test_runs
        ORDER BY run_id DESC
        LIMIT {limit}
    """)

    return [
        {
            "run_id": int(row["run_id"]) if row["run_id"] else 0,
            "date": as_text(row["started_at"]),
            "commit": as_text(row["git_commit"]),
            "total": int(row["total_tests"]) if row["total_tests"] else 0,
            "passed": int(row["passed"]) if row["passed"] else 0,
            "failed": int(row["failed"]) if row["failed"] else 0,
            "skipped": int(row["skipped"]) if row["skipped"] else 0,
            "pass_rate": round(
                int(row["passed"]) / (int(row["total_tests"]) - int(row["skipped"])) * 100, 1
            )
                if row["total_tests"] and row["skipped"]
                and int(row["total_tests"]) > int(row["skipped"]) else 0.0,
        }
        for row in rows
    ]


def export_tcl_results(output_dir: Optional[Path] = None, verbose: bool = False) -> Dict:
    """Export TCL test results to JSON format."""
    if output_dir is None:
        output_dir = get_repo_root() / "web-demo" / "public" / "conformance"

    output_dir.mkdir(parents=True, exist_ok=True)

    # Check if database exists
    if not os.path.exists(RESULTS_DB):
        print(f"TCL results database not found: {RESULTS_DB}", file=sys.stderr)
        print("Run: make test-tcl to generate test results", file=sys.stderr)
        return {}

    # Get latest run
    latest_run = get_latest_run()
    if not latest_run:
        print("No test runs found in database", file=sys.stderr)
        return {}

    run_id = latest_run["run_id"]

    if verbose:
        print(f"Exporting run {run_id} from {latest_run['started_at']}")

    by_file = get_results_by_file(run_id)

    # Build export data
    export_data = {
        "version": "1.0",
        "generated_at": datetime.now().isoformat(),
        "latest_run": latest_run,
        "summary": {
            "total_tests": latest_run["total_tests"],
            "passed": latest_run["passed"],
            "failed": latest_run["failed"],
            "skipped": latest_run["skipped"],
            "pass_rate": round(latest_run["passed"] / (latest_run["total_tests"] - latest_run["skipped"]) * 100, 1)
                if latest_run["total_tests"] > latest_run["skipped"] else 0.0,
            # machine_tag: which host produced this run (None -> "unknown/local")
            "machine_tag": latest_run.get("machine_tag"),
        },
        "categories": get_results_by_category(by_file),
        "by_file": by_file,
        "failure_patterns": get_failure_patterns(run_id),
        "history": get_run_history(),
    }

    # Write JSON file
    output_file = output_dir / "tcl_results.json"
    with open(output_file, 'w') as f:
        json.dump(export_data, f, indent=2)

    if verbose:
        print(f"Exported to: {output_file}")
        print(f"  Pass rate: {export_data['summary']['pass_rate']}%")
        print(f"  Categories: {len(export_data['categories'])}")

    # Write badge JSON for shields.io
    badge_dir = get_repo_root() / "web-demo" / "public" / "badges"
    badge_dir.mkdir(parents=True, exist_ok=True)

    pass_rate = export_data['summary']['pass_rate']
    if pass_rate >= 90:
        color = "brightgreen"
    elif pass_rate >= 70:
        color = "green"
    elif pass_rate >= 50:
        color = "yellow"
    else:
        color = "red"

    badge = {
        "schemaVersion": 1,
        "label": "TCL Tests",
        "message": f"{pass_rate:.1f}%",
        "color": color
    }

    badge_file = badge_dir / "tcl-tests.json"
    with open(badge_file, 'w') as f:
        json.dump(badge, f, indent=2)

    if verbose:
        print(f"Badge written to: {badge_file}")

    return export_data


def main():
    parser = argparse.ArgumentParser(description="Export TCL test results to website format")
    parser.add_argument("--output", "-o", help="Output directory", default=None)
    parser.add_argument("--verbose", "-v", action="store_true")

    args = parser.parse_args()

    output_dir = Path(args.output) if args.output else None
    result = export_tcl_results(output_dir, args.verbose)

    if not result:
        return 1

    print(f"TCL test results exported: {result['summary']['pass_rate']}% pass rate")
    return 0


if __name__ == "__main__":
    sys.exit(main())
