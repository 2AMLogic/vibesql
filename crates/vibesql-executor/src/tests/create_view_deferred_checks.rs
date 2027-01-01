//! Checks `CREATE VIEW` leaves to query time, and `likelihood()`'s probability
//! argument (altertab.test 21.0-21.3; part of #6174).
//!
//! SQLite never resolves a view body at `CREATE VIEW` time, so a misused row
//! value, a bad `likelihood()` probability and an unmatched compound ORDER BY
//! term all surface later: when the view is queried, and (for the ORDER BY
//! term) on the next ALTER-time schema re-parse. Expected behavior was checked
//! against sqlite3.

use vibesql_ast::Statement;
use vibesql_storage::{Database, Row};
use vibesql_types::SqlValue;

use crate::errors::ExecutorError;

const UNMATCHED: &str = "1st ORDER BY term does not match any column in the result set";
const BAD_PROBABILITY: &str =
    "second argument to likelihood() must be a constant between 0.0 and 1.0";

fn exec(db: &mut Database, sql: &str) -> Result<Vec<Row>, ExecutorError> {
    run(db, vibesql_parser::Parser::parse_sql(sql).expect("parse"), sql)
}

fn run(db: &mut Database, stmt: Statement, sql: &str) -> Result<Vec<Row>, ExecutorError> {
    match stmt {
        Statement::CreateTable(s) => {
            crate::CreateTableExecutor::execute_with_source(&s, db, Some(sql)).map(|_| vec![])
        }
        Statement::CreateView(mut s) => {
            s.sql_definition = Some(sql.to_string());
            crate::advanced_objects::execute_create_view(&s, db).map(|_| vec![])
        }
        Statement::AlterTable(s) => {
            crate::alter::AlterTableExecutor::execute_with_source(&s, db, Some(sql)).map(|_| vec![])
        }
        Statement::Insert(s) => crate::InsertExecutor::execute(db, &s).map(|_| vec![]),
        Statement::Select(s) => crate::SelectExecutor::new(db).execute(&s),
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
        Ok(_) => panic!("`{}` unexpectedly succeeded", sql),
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
        assert_eq!(error_of(&mut db, &sql), BAD_PROBABILITY, "{sql}");
    }
}

#[test]
fn likelihood_is_validated_in_every_select_arm_and_clause() {
    let mut db = setup(&["CREATE TABLE a(b)"]);
    for sql in [
        "SELECT 1 UNION ALL SELECT likelihood(7,2)",
        "SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT likelihood(7,2) FROM a",
        "SELECT 1 LIMIT likelihood(1,2)",
        "SELECT 1 LIMIT 0 OFFSET likelihood(1,2)",
        "SELECT 1 FROM a JOIN a AS other ON likelihood(1,2)",
        "SELECT 1 WHERE 0 AND likelihood(1,2)",
        "SELECT CASE WHEN 0 THEN (SELECT likelihood(1,2)) END",
        "WITH c AS (SELECT likelihood(7,2)) SELECT * FROM c LIMIT 0",
        "VALUES(likelihood(1,2))",
    ] {
        assert_eq!(error_of(&mut db, sql), BAD_PROBABILITY, "{sql}");
        let stmt = vibesql_parser::parse_with_arena_fallback(sql).expect("parse");
        assert!(
            matches!(run(&mut db, stmt, sql), Err(ExecutorError::LikelihoodProbability)),
            "{sql}"
        );
    }
    exec(&mut db, "WITH unused AS (SELECT likelihood(7,2)) SELECT 1").unwrap();
    let cache = crate::cache::PreparedStatementCache::new(1);
    assert_eq!(
        cache.get_or_prepare("SELECT likelihood(7, ?)").unwrap_err().to_string(),
        BAD_PROBABILITY
    );
}

#[test]
fn prepared_insert_validates_likelihood_before_binding() {
    let mut db = setup(&["CREATE TABLE t(x)"]);
    let mut session = crate::SessionMut::new(&mut db);
    for sql in [
        "INSERT INTO t SELECT likelihood(7, ?)",
        "WITH c AS (SELECT likelihood(7, ?)) INSERT INTO t SELECT * FROM c",
        "INSERT INTO t WITH c AS (SELECT likelihood(7, ?)) SELECT * FROM c",
    ] {
        assert!(
            matches!(
                session.prepare(sql),
                Err(crate::SessionError::PreparedStatement(
                    crate::cache::PreparedStatementError::ValidationError(
                        ExecutorError::LikelihoodProbability
                    )
                ))
            ),
            "{sql}"
        );
    }

    let stmt = session.prepare("INSERT INTO t SELECT likelihood(?, 0.5)").unwrap();
    session.execute_prepared_mut(&stmt, &[SqlValue::Integer(7)]).unwrap();
    assert_eq!(
        exec(&mut db, "SELECT x FROM t").unwrap()[0].values.as_slice(),
        &[SqlValue::Integer(7)]
    );
}

#[test]
fn likelihood_validates_only_referenced_named_windows() {
    let mut db = Database::new();
    for sql in [
        "SELECT 1 WINDOW w AS (ORDER BY likelihood(7,2))",
        "WITH c AS (SELECT likelihood(7,2)) \
         SELECT 1 WINDOW w AS (ORDER BY (SELECT * FROM c))",
        "SELECT (SELECT row_number() OVER w WINDOW w AS (ORDER BY 1)) \
         WINDOW w AS (ORDER BY likelihood(7,2))",
    ] {
        assert_eq!(
            exec(&mut db, sql).unwrap()[0].values.as_slice(),
            &[SqlValue::Integer(1)],
            "{sql}"
        );
    }
    for sql in [
        "SELECT row_number() OVER w WINDOW w AS (ORDER BY likelihood(7,2))",
        "WITH c AS (SELECT likelihood(7,2)) \
         SELECT row_number() OVER w WINDOW w AS (ORDER BY (SELECT * FROM c))",
        "SELECT row_number() OVER chained \
         WINDOW base AS (ORDER BY likelihood(7,2)), chained AS (BASE)",
        "SELECT (SELECT row_number() OVER w WINDOW w AS (ORDER BY likelihood(7,2)))",
    ] {
        assert_eq!(error_of(&mut db, sql), BAD_PROBABILITY, "{sql}");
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
        "SELECT b FROM a UNION SELECT 1 ORDER BY other.b",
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
        "SELECT rowid FROM a UNION SELECT 2 ORDER BY oid",
        "SELECT a.b+1 FROM a UNION SELECT 1 ORDER BY b+1",
        "SELECT 1 UNION SELECT upper(b) COLLATE nocase FROM a ORDER BY upper(b)",
        "SELECT abs(b) COLLATE nocase FROM a UNION SELECT 1 ORDER BY abs(b) COLLATE nocase COLLATE binary",
        "SELECT a.* FROM a UNION SELECT 1 ORDER BY a.b",
        "SELECT value FROM json_each('[2]') AS j UNION SELECT 1 ORDER BY j.value",
        "SELECT json FROM json_each('[2]') AS j UNION SELECT '[]' ORDER BY j.json",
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

#[test]
fn qualified_compound_order_by_sorts_by_the_bound_source_before_limit() {
    let mut db = setup(&[
        "CREATE TABLE a(x)",
        "CREATE TABLE b(x)",
        "INSERT INTO a VALUES ('a')",
        "INSERT INTO b VALUES ('z')",
    ]);
    for sql in [
        "SELECT a.x COLLATE nocase, b.x FROM a,b UNION ALL SELECT 'z','a' ORDER BY b.x LIMIT 1",
        "SELECT a.x COLLATE nocase, b.x FROM main.a,main.b UNION ALL SELECT 'z','a' ORDER BY main.b.x LIMIT 1",
        "SELECT a.x COLLATE nocase, q.x FROM main.a,main.b AS q UNION ALL SELECT 'z','a' ORDER BY main.q.x LIMIT 1",
        "SELECT 'z','a' UNION ALL SELECT a.x COLLATE nocase, b.x FROM a,b ORDER BY b.x LIMIT 1",
    ] {
        let rows = exec(&mut db, sql).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].values.iter().map(ToString::to_string).collect::<Vec<_>>(), ["z", "a"], "{sql}");
    }
}

#[test]
fn compound_order_by_matches_wildcard_output_names_in_projection_order() {
    let mut db = setup(&[
        "CREATE TABLE a(x)",
        "CREATE TABLE b(x)",
        "INSERT INTO a VALUES (1)",
        "INSERT INTO b VALUES (9)",
        "CREATE TABLE t(x)",
    ]);
    for (sql, expected) in [
        ("SELECT * FROM a CROSS JOIN b UNION ALL SELECT 4, 2 AS x ORDER BY x LIMIT 1", [1, 9]),
        ("SELECT * FROM a CROSS JOIN b UNION ALL SELECT 4, 2 ORDER BY b.x LIMIT 1", [4, 2]),
        (
            "SELECT a.*, b.x AS x FROM a CROSS JOIN b UNION ALL SELECT 4, 2 ORDER BY x LIMIT 1",
            [1, 9],
        ),
    ] {
        let rows = exec(&mut db, sql).unwrap();
        assert_eq!(rows.len(), 1, "{sql}");
        assert_eq!(rows[0].values.as_slice(), &expected.map(SqlValue::Integer), "{sql}");
    }

    exec(&mut db, "CREATE VIEW v AS SELECT * FROM a CROSS JOIN b UNION ALL SELECT 4, 2 ORDER BY x")
        .unwrap();
    exec(&mut db, "ALTER TABLE t RENAME TO renamed").unwrap();
    let rows = exec(&mut db, "SELECT * FROM v").unwrap();
    assert_eq!(rows[0].values.as_slice(), &[SqlValue::Integer(1), SqlValue::Integer(9)]);
}

#[test]
fn compound_order_by_uses_the_derived_tables_real_column_names() {
    let mut db = Database::new();
    for (sql, expected) in [
        (
            "SELECT * FROM (SELECT 1 AS x, 9+0) AS s \
             UNION ALL SELECT 4 AS col1, 2 ORDER BY col1 LIMIT 1",
            [1, 9],
        ),
        (
            "SELECT * FROM (SELECT 1 AS x, 9+0 AS col1) AS s \
             UNION ALL SELECT 4 AS col1, 2 ORDER BY col1 LIMIT 1",
            [4, 2],
        ),
        (
            "SELECT * FROM (VALUES (1, 9)) AS s \
             UNION ALL SELECT 4 AS col1, 2 ORDER BY col1 LIMIT 1",
            [1, 9],
        ),
        (
            "SELECT * FROM (VALUES (1, 9)) AS s \
             UNION ALL SELECT 4, 2 ORDER BY s.column2 LIMIT 1",
            [4, 2],
        ),
    ] {
        let rows = exec(&mut db, sql).unwrap();
        assert_eq!(rows.len(), 1, "{sql}");
        assert_eq!(rows[0].values.as_slice(), &expected.map(SqlValue::Integer), "{sql}");
    }
}

#[test]
fn compound_order_by_retains_the_outer_collation_for_sorting() {
    let mut db = setup(&[
        "CREATE TABLE a(b)",
        "INSERT INTO a VALUES ('z')",
        "CREATE TABLE t(x)",
        "CREATE VIEW v(n) AS SELECT 'a' UNION ALL SELECT upper(b) COLLATE nocase FROM a \
         ORDER BY upper(b) COLLATE nocase COLLATE binary",
    ]);
    exec(&mut db, "ALTER TABLE t RENAME TO renamed").unwrap();
    let rows = exec(&mut db, "SELECT n FROM v").unwrap();
    assert_eq!(rows.iter().map(|row| row.values[0].to_string()).collect::<Vec<_>>(), ["Z", "a"]);
}

#[test]
fn compound_order_by_resolves_aliased_join_columns() {
    let mut db = setup(&[
        "CREATE TABLE a(x)",
        "CREATE TABLE b(x)",
        "INSERT INTO a VALUES(2)",
        "INSERT INTO b VALUES(2)",
        "CREATE TABLE t(c)",
        "CREATE VIEW v AS SELECT x FROM (a JOIN b USING(x)) AS j UNION SELECT 3 ORDER BY j.x",
    ]);
    exec(&mut db, "ALTER TABLE t RENAME TO renamed").unwrap();
    let rows = exec(&mut db, "SELECT * FROM v").unwrap();
    assert_eq!(rows.iter().map(|row| row.values[0].to_string()).collect::<Vec<_>>(), ["2", "3"]);
}

#[test]
fn compound_order_by_resolves_qualified_schema_table_columns() {
    let mut db = setup(&["CREATE TABLE a(b)", "CREATE TABLE t(c)"]);
    let bodies = [
        "SELECT m.name FROM sqlite_master m UNION SELECT 'x' ORDER BY name",
        "SELECT sqlite_master.name FROM sqlite_master UNION SELECT 'x' ORDER BY name",
        "SELECT m.name FROM sqlite_schema m UNION ALL SELECT 'x' ORDER BY name",
        "SELECT m.name FROM main.sqlite_master m UNION SELECT 'x' ORDER BY m.name",
        "SELECT m.rowid, m.name FROM sqlite_master m UNION SELECT 9, 'x' ORDER BY rowid",
    ];
    for sql in bodies {
        exec(&mut db, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let rows = exec(&mut db, bodies[0]).unwrap();
    assert_eq!(
        rows.iter().map(|row| row.values[0].to_string()).collect::<Vec<_>>(),
        ["a", "t", "x"]
    );
    let rows =
        exec(&mut db, "SELECT * FROM sqlite_temp_master UNION SELECT 1,'x',2,3,4 ORDER BY name");
    assert_eq!(rows.unwrap().len(), 1);

    // The ALTER-time view check binds the same sources.
    exec(&mut db, &format!("CREATE VIEW v AS {}", bodies[0])).unwrap();
    exec(&mut db, "ALTER TABLE t RENAME TO renamed").unwrap();
    exec(&mut db, "SELECT * FROM v").unwrap();
}

#[test]
fn compound_order_by_binds_qualified_wildcard_beside_aliased_using_join() {
    let mut db = setup(&[
        "CREATE TABLE a(x, y)",
        "CREATE TABLE b(x, z)",
        "CREATE TABLE c(x, w)",
        "INSERT INTO a VALUES(1, 2)",
        "INSERT INTO b VALUES(1, 3)",
        "INSERT INTO c VALUES(1, 7)",
        "CREATE TABLE t(c)",
    ]);
    let sql = "SELECT a.* FROM a CROSS JOIN (b JOIN c USING (x)) AS j \
               UNION ALL SELECT 4 AS sort_key, 5 ORDER BY sort_key DESC";
    let values = |rows: Vec<Row>| {
        rows.iter()
            .map(|row| row.values.iter().map(ToString::to_string).collect::<Vec<_>>())
            .collect::<Vec<_>>()
    };
    assert_eq!(values(exec(&mut db, sql).unwrap()), [["4", "5"], ["1", "2"]]);

    exec(&mut db, &format!("CREATE VIEW v AS {sql}")).unwrap();
    exec(&mut db, "ALTER TABLE t RENAME TO renamed").unwrap();
    assert_eq!(values(exec(&mut db, "SELECT * FROM v").unwrap()), [["4", "5"], ["1", "2"]]);
}

#[test]
fn compound_order_by_searches_later_arms_past_aliased_natural_join() {
    let mut db = setup(&[
        "CREATE TABLE a(x)",
        "CREATE TABLE b(y)",
        "CREATE TABLE c(x, z)",
        "INSERT INTO a VALUES(1)",
        "INSERT INTO b VALUES(2)",
        "INSERT INTO c VALUES(1, 3)",
        "CREATE TABLE t(c)",
    ]);
    let values = |rows: Vec<Row>| {
        rows.iter()
            .map(|row| row.values.iter().map(ToString::to_string).collect::<Vec<_>>())
            .collect::<Vec<_>>()
    };
    // Without shared columns the wildcard order is known.
    let disjoint = "SELECT * FROM (a NATURAL JOIN b) AS j \
                    UNION ALL SELECT 4 AS sort_key, 5 ORDER BY sort_key DESC";
    assert_eq!(values(exec(&mut db, disjoint).unwrap()), [["4", "5"], ["1", "2"]]);
    let first_arm = "SELECT * FROM (a NATURAL JOIN b) AS j \
                     UNION ALL SELECT 0, 5 ORDER BY y";
    assert_eq!(values(exec(&mut db, first_arm).unwrap()), [["1", "2"], ["0", "5"]]);
    // With shared columns the order is unknown, but a later arm's alias binds.
    let shared = "SELECT a.x, c.* FROM (a NATURAL JOIN c) AS j \
                  UNION ALL SELECT 4 AS sort_key, 5, 6 ORDER BY sort_key DESC";
    assert_eq!(values(exec(&mut db, shared).unwrap()), [["4", "5", "6"], ["1", "1", "3"]]);

    for (view, sql) in [("v", disjoint), ("w", shared)] {
        exec(&mut db, &format!("CREATE VIEW {view} AS {sql}")).unwrap();
    }
    exec(&mut db, "ALTER TABLE t RENAME TO renamed").unwrap();
    assert_eq!(values(exec(&mut db, "SELECT * FROM v").unwrap()), [["4", "5"], ["1", "2"]]);
    assert_eq!(
        values(exec(&mut db, "SELECT * FROM w").unwrap()),
        [["4", "5", "6"], ["1", "1", "3"]]
    );
}
