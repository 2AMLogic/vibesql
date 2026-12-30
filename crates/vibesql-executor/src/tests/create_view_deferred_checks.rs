//! Checks `CREATE VIEW` leaves to query time, and `likelihood()`'s probability
//! argument (altertab.test 21.0-21.3; part of #6174).
//!
//! SQLite never resolves a view body at `CREATE VIEW` time, so a misused row
//! value, a bad `likelihood()` probability and an unmatched compound ORDER BY
//! term all surface later: when the view is queried, and (for the ORDER BY
//! term) on the next ALTER-time schema re-parse. Expected behavior was checked
//! against sqlite3.

use vibesql_ast::Statement;
use vibesql_storage::Database;

use crate::errors::ExecutorError;

const UNMATCHED: &str = "1st ORDER BY term does not match any column in the result set";

fn exec(db: &mut Database, sql: &str) -> Result<(), ExecutorError> {
    run(db, vibesql_parser::Parser::parse_sql(sql).expect("parse"), sql)
}

fn run(db: &mut Database, stmt: Statement, sql: &str) -> Result<(), ExecutorError> {
    match stmt {
        Statement::CreateTable(s) => {
            crate::CreateTableExecutor::execute_with_source(&s, db, Some(sql)).map(|_| ())
        }
        Statement::CreateView(mut s) => {
            s.sql_definition = Some(sql.to_string());
            crate::advanced_objects::execute_create_view(&s, db)
        }
        Statement::AlterTable(s) => {
            crate::alter::AlterTableExecutor::execute_with_source(&s, db, Some(sql)).map(|_| ())
        }
        Statement::Select(s) => crate::SelectExecutor::new(db).execute(&s).map(|_| ()),
        other => panic!("unexpected statement: {:?}", other),
    }
}

fn setup(sqls: &[&str]) -> Database {
    let mut db = Database::new();
    for sql in sqls {
        exec(&mut db, sql).unwrap_or_else(|e| panic!("setup `{}` failed: {}", sql, e));
    }
    db
}

fn error_of(db: &mut Database, sql: &str) -> String {
    match exec(db, sql) {
        Ok(()) => panic!("`{}` unexpectedly succeeded", sql),
        Err(e) => e.to_string(),
    }
}

#[test]
fn likelihood_probability_must_be_a_float_literal_in_range() {
    let mut db = Database::new();
    for good in ["0.0", "0.5", "1.0", "(0.5)", "1e-1", ".5"] {
        let sql = format!("SELECT likelihood(7, {})", good);
        exec(&mut db, &sql).unwrap_or_else(|e| panic!("`{}` failed: {}", sql, e));
        // The CLI's parser types float literals differently (func3-5.1).
        let stmt = vibesql_parser::parse_with_arena_fallback(&sql).expect("parse");
        run(&mut db, stmt, &sql).unwrap_or_else(|e| panic!("arena `{}` failed: {}", sql, e));
    }
    for bad in ["0", "1", "1.5", "-0.5", "0.25+0.25", "'0.5'", "NULL", "(1,2)", "nosuch"] {
        let sql = format!("SELECT likelihood(7, {})", bad);
        assert_eq!(
            error_of(&mut db, &sql),
            "second argument to likelihood() must be a constant between 0.0 and 1.0",
            "{sql}"
        );
    }
}

#[test]
fn create_view_defers_compile_time_checks_to_query_time() {
    // altertab.test 21.0 / 21.2
    let mut db = setup(&[
        "CREATE TABLE a(b)",
        "CREATE VIEW c AS SELECT NULL INTERSECT SELECT NULL ORDER BY \
         likelihood(NULL, (d, (SELECT c)))",
        "CREATE VIEW r AS SELECT (1,2)",
        "CREATE VIEW l AS SELECT likelihood(b, 2) FROM a",
    ]);
    assert_eq!(error_of(&mut db, "SELECT * FROM c"), UNMATCHED);
    assert_eq!(error_of(&mut db, "SELECT * FROM r"), "row value misused");
    assert!(error_of(&mut db, "SELECT * FROM l").starts_with("second argument to likelihood()"));
}

#[test]
fn alter_reports_unmatched_compound_order_by_term_in_a_view() {
    // altertab.test 21.3 and the bare-column flavour of the same error
    for body in [
        "SELECT NULL INTERSECT SELECT NULL ORDER BY likelihood(NULL, (d, (SELECT c)))",
        "SELECT NULL AS n UNION SELECT 1 ORDER BY nosuch",
        "SELECT b FROM a UNION SELECT 1 ORDER BY b+1",
    ] {
        let view = format!("CREATE VIEW c AS {}", body);
        let mut db = setup(&["CREATE TABLE a(b)", &view]);
        assert_eq!(
            error_of(&mut db, "ALTER TABLE a RENAME TO e"),
            format!("error in view c: {UNMATCHED}"),
            "{body}"
        );
    }
}

#[test]
fn alter_accepts_compound_views_whose_order_by_terms_match() {
    for body in [
        "SELECT b AS n FROM a UNION SELECT 1 ORDER BY n",
        "SELECT b FROM a UNION SELECT 1 ORDER BY B COLLATE nocase",
        "SELECT b FROM a UNION SELECT 1 ORDER BY a.b",
        "SELECT upper(b) FROM a UNION SELECT 1 ORDER BY upper(b)",
        "SELECT * FROM a UNION SELECT 1 ORDER BY b",
        "SELECT b FROM a UNION SELECT 1 ORDER BY 1",
        "SELECT b COLLATE nocase FROM a UNION SELECT 1 ORDER BY b",
        "SELECT b COLLATE nocase COLLATE binary FROM a UNION SELECT 1 ORDER BY b",
        "SELECT 1 UNION SELECT b COLLATE nocase FROM a ORDER BY b",
        "SELECT upper(b) COLLATE nocase FROM a UNION SELECT 1 ORDER BY upper(b)",
    ] {
        let view = format!("CREATE VIEW c AS {}", body);
        let mut db = setup(&["CREATE TABLE a(b)", &view]);
        exec(&mut db, "CREATE TABLE t(x)").unwrap();
        // An unrelated rename first, so the view is checked as written.
        exec(&mut db, "ALTER TABLE t RENAME TO u").unwrap_or_else(|e| panic!("{body}: {e}"));
        exec(&mut db, "ALTER TABLE a RENAME TO e").unwrap_or_else(|e| panic!("{body}: {e}"));
        exec(&mut db, "SELECT * FROM c").unwrap_or_else(|e| panic!("{body}: {e}"));
    }
}
