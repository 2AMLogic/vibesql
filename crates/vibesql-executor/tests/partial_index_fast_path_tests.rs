//! Issue #6984: the fast path's covering-index scan used partial indexes whose
//! predicate the query did not imply, and built result rows from normalized
//! index keys. That omitted matching rows, returned rows the WHERE clause
//! excludes, ignored `ORDER BY`, and turned integers into (lossy) doubles.
//!
//! The covering scan is gone; these tests pin the invariant that an index never
//! changes a query's result. Every case runs with no index, with the index
//! created before the rows are inserted, and with it created afterwards, both
//! through `SelectExecutor::execute` and through
//! `SelectExecutor::execute_fast_path` (the prepared-statement entry point).

use vibesql_executor::{CreateIndexExecutor, CreateTableExecutor, InsertExecutor, SelectExecutor};
use vibesql_parser::Parser;
use vibesql_storage::Database;
use vibesql_types::SqlValue;

/// 2^53 + 1: the smallest positive integer an `f64` index key cannot represent.
const BIG: i64 = 9_007_199_254_740_993;

fn exec(db: &mut Database, sql: &str) {
    match Parser::parse_sql(sql).expect("parse") {
        vibesql_ast::Statement::CreateTable(stmt) => {
            CreateTableExecutor::execute(&stmt, db).expect("create table");
        }
        vibesql_ast::Statement::CreateIndex(stmt) => {
            CreateIndexExecutor::execute(&stmt, db).expect("create index");
        }
        vibesql_ast::Statement::Insert(stmt) => {
            InsertExecutor::execute(db, &stmt).expect("insert");
        }
        other => panic!("unsupported statement: {other:?}"),
    }
}

#[derive(Debug, Clone, Copy)]
enum IndexTiming {
    Absent,
    BeforeInsert,
    AfterInsert,
}

fn build(table: &str, index: &str, insert: &str, timing: IndexTiming) -> Database {
    let mut db = Database::new();
    exec(&mut db, table);
    if matches!(timing, IndexTiming::BeforeInsert) {
        exec(&mut db, index);
    }
    exec(&mut db, insert);
    if matches!(timing, IndexTiming::AfterInsert) {
        exec(&mut db, index);
    }
    db
}

/// Assert `query` yields exactly `expected` (values, types and order) however
/// the index is (or is not) set up and whichever executor entry point is used.
fn assert_rows(table: &str, index: &str, insert: &str, query: &str, expected: &[&[i64]]) {
    let expected: Vec<Vec<SqlValue>> =
        expected.iter().map(|row| row.iter().copied().map(SqlValue::Integer).collect()).collect();
    // Compare debug renderings so that `Integer(2)` and `Double(2.0)` can
    // never be considered equal.
    let expected = format!("{expected:?}");

    let vibesql_ast::Statement::Select(select) = Parser::parse_sql(query).expect("parse") else {
        panic!("not a SELECT: {query}");
    };

    for timing in [IndexTiming::Absent, IndexTiming::BeforeInsert, IndexTiming::AfterInsert] {
        let db = build(table, index, insert, timing);
        let executor = SelectExecutor::new(&db);
        for (entry_point, result) in [
            ("execute", executor.execute(&select)),
            ("execute_fast_path", executor.execute_fast_path(&select)),
        ] {
            let rows: Vec<Vec<SqlValue>> =
                result.expect("select").into_iter().map(|row| row.values.to_vec()).collect();
            assert_eq!(
                format!("{rows:?}"),
                expected,
                "{query} via {entry_point}, index {timing:?}"
            );
        }
    }
}

#[test]
fn unimplied_partial_index_does_not_omit_rows() {
    assert_rows(
        "CREATE TABLE t(x INTEGER)",
        "CREATE INDEX i ON t(x) WHERE x > 5",
        "INSERT INTO t VALUES (2),(9)",
        "SELECT x FROM t WHERE x = 2",
        &[&[2]],
    );
}

#[test]
fn unimplied_partial_index_on_other_column_does_not_omit_rows() {
    assert_rows(
        "CREATE TABLE t(x INTEGER, f INTEGER)",
        "CREATE INDEX i ON t(x) WHERE f = 1",
        "INSERT INTO t VALUES (2,0),(2,1)",
        "SELECT x FROM t WHERE x = 2",
        &[&[2], &[2]],
    );
}

#[test]
fn residual_where_term_is_applied() {
    assert_rows(
        "CREATE TABLE t(x INTEGER, z INTEGER)",
        "CREATE INDEX i ON t(x) WHERE x > 0",
        "INSERT INTO t VALUES (2,0),(2,1)",
        "SELECT x FROM t WHERE x = 2 AND z = 1",
        &[&[2]],
    );
}

#[test]
fn order_by_is_honored() {
    assert_rows(
        "CREATE TABLE t(x INTEGER, y INTEGER)",
        "CREATE INDEX i ON t(x,y) WHERE y > 0",
        "INSERT INTO t VALUES (2,3),(2,9),(2,5)",
        "SELECT y FROM t WHERE x = 2 ORDER BY y DESC",
        &[&[9], &[5], &[3]],
    );
}

#[test]
fn large_integers_keep_their_precision() {
    assert_rows(
        "CREATE TABLE t(x INTEGER)",
        "CREATE INDEX i ON t(x) WHERE x > 0",
        "INSERT INTO t VALUES (9007199254740993),(9007199254740992)",
        "SELECT x FROM t WHERE x = 9007199254740993",
        &[&[BIG]],
    );
}

#[test]
fn implied_partial_index_returns_stored_integers() {
    assert_rows(
        "CREATE TABLE t(x INTEGER)",
        "CREATE INDEX i ON t(x) WHERE x > 0",
        "INSERT INTO t VALUES (2),(9)",
        "SELECT x FROM t WHERE x > 0 AND x = 2",
        &[&[2]],
    );
    assert_rows(
        "CREATE TABLE t(x INTEGER)",
        "CREATE INDEX i ON t(x) WHERE x > 0",
        "INSERT INTO t VALUES (9007199254740993),(9007199254740992)",
        "SELECT x FROM t WHERE x > 0 AND x = 9007199254740993",
        &[&[BIG]],
    );
}

#[test]
fn limit_and_offset_apply_after_filtering_and_ordering() {
    assert_rows(
        "CREATE TABLE t(x INTEGER, y INTEGER)",
        "CREATE INDEX i ON t(x,y) WHERE y > 0",
        "INSERT INTO t VALUES (2,3),(2,9),(2,5),(1,7),(2,1)",
        "SELECT y FROM t WHERE x = 2 ORDER BY y DESC LIMIT 2 OFFSET 1",
        &[&[5], &[3]],
    );
    assert_rows(
        "CREATE TABLE t(x INTEGER, z INTEGER)",
        "CREATE INDEX i ON t(x) WHERE x > 0",
        "INSERT INTO t VALUES (1,0),(2,1),(2,2),(2,3),(2,4)",
        "SELECT z FROM t WHERE x = 2 LIMIT 2 OFFSET 1",
        &[&[2], &[3]],
    );
}

/// A query the secondary-index lookup declines reaches the primary-key range
/// shortcut, which must not drop the conjuncts other than the `BETWEEN`.
#[test]
fn primary_key_range_does_not_drop_other_where_terms() {
    for query in [
        "SELECT id FROM t WHERE tag = 'a' AND id BETWEEN 1 AND 2",
        "SELECT id FROM t WHERE id BETWEEN 1 AND 2 AND tag = 'a'",
    ] {
        assert_rows(
            "CREATE TABLE t(id INT PRIMARY KEY, tag TEXT)",
            "CREATE INDEX i ON t(tag) WHERE id >= 1 AND id <= 2",
            "INSERT INTO t VALUES (1,'a'),(2,'b'),(3,'a')",
            query,
            &[&[1]],
        );
    }
}

/// The streaming-aggregate shortcut shares the range extraction. It is only
/// reachable through `execute`, so this does not use `assert_rows`.
#[test]
fn streaming_aggregate_does_not_drop_other_where_terms() {
    let db = build(
        "CREATE TABLE t(id INT PRIMARY KEY, tag TEXT)",
        "CREATE INDEX i ON t(tag)",
        "INSERT INTO t VALUES (1,'a'),(2,'b'),(3,'a')",
        IndexTiming::Absent,
    );
    let vibesql_ast::Statement::Select(select) =
        Parser::parse_sql("SELECT COUNT(id) FROM t WHERE tag = 'a' AND id BETWEEN 1 AND 2")
            .expect("parse")
    else {
        panic!("not a SELECT");
    };
    let rows = SelectExecutor::new(&db).execute(&select).expect("select");
    assert_eq!(format!("{:?}", rows[0].values.to_vec()), format!("{:?}", [SqlValue::Integer(1)]));
}
