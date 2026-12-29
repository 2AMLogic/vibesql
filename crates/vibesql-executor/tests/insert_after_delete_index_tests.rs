//! Regression tests for issue #6963: an INSERT into a table that still holds a
//! deleted row slot must index the slot the row is appended to, not the live
//! row count (which pointed the new entry at an earlier row).
//!
//! Covers plain, expression and partial indexes through both the batch path
//! (multi-row INSERT) and the per-row path.

use vibesql_ast::Statement;
use vibesql_executor::{
    CreateIndexExecutor, CreateTableExecutor, DeleteExecutor, ExplainExecutor, InsertExecutor,
    SelectExecutor,
};
use vibesql_parser::Parser;
use vibesql_storage::Database;
use vibesql_types::SqlValue;

fn run(db: &mut Database, sql: &str) {
    match Parser::parse_sql(sql).unwrap_or_else(|e| panic!("parse {sql}: {e:?}")) {
        Statement::CreateTable(s) => {
            CreateTableExecutor::execute(&s, db).unwrap();
        }
        Statement::CreateIndex(s) => {
            CreateIndexExecutor::execute(&s, db).unwrap();
        }
        Statement::Insert(s) => {
            InsertExecutor::execute(db, &s).unwrap();
        }
        Statement::Delete(s) => {
            DeleteExecutor::execute(&s, db).unwrap();
        }
        other => panic!("unsupported setup statement: {other:?}"),
    }
}

/// `(id, v)` rows returned by `SELECT * ... <tail>`, after checking that the
/// plan really goes through `index` (a table scan would mask the bug).
fn lookup(db: &Database, index: &str, tail: &str) -> Vec<(i64, String)> {
    let sql = format!("SELECT * FROM t {tail}");
    let Statement::Explain(explain) =
        Parser::parse_sql(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap()
    else {
        panic!("expected EXPLAIN");
    };
    let plan = ExplainExecutor::execute(&explain, db).unwrap().to_sqlite_eqp();
    assert!(plan.contains(index), "plan for `{sql}` must use {index}: {plan}");

    let Statement::Select(select) = Parser::parse_sql(&sql).unwrap() else {
        panic!("expected SELECT");
    };
    SelectExecutor::new(db)
        .execute(&select)
        .unwrap_or_else(|e| panic!("query failed {sql}: {e:?}"))
        .into_iter()
        .map(|row| match (&row.values[0], &row.values[1]) {
            (SqlValue::Integer(id), SqlValue::Varchar(v) | SqlValue::Character(v)) => {
                (*id, v.to_string())
            }
            other => panic!("unexpected row: {other:?}"),
        })
        .collect()
}

/// Four rows, then delete the first: three live rows in four physical slots.
fn table_with_tombstone(index_sql: &str) -> Database {
    let mut db = Database::new();
    run(&mut db, "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)");
    run(&mut db, index_sql);
    run(&mut db, "INSERT INTO t VALUES (1,'a'),(2,'b'),(3,'c'),(4,'d')");
    run(&mut db, "DELETE FROM t WHERE id = 1");
    let table = db.get_table("t").unwrap();
    assert_eq!((table.row_count(), table.physical_row_count()), (3, 4), "tombstone expected");
    db
}

/// The INSERT shapes under test, each with the rows it adds. A single row and
/// `OR REPLACE` take the per-row path; a plain multi-row INSERT takes the batch
/// path.
const INSERTS: [(&str, &[(i64, &str)]); 3] = [
    ("INSERT INTO t VALUES (5,'e')", &[(5, "e")]),
    ("INSERT INTO t VALUES (5,'e'),(6,'f')", &[(5, "e"), (6, "f")]),
    ("INSERT OR REPLACE INTO t VALUES (5,'e'),(6,'f')", &[(5, "e"), (6, "f")]),
];

fn check(index_sql: &str, index: &str, tail: impl Fn(&str) -> String) {
    for (insert, added) in INSERTS {
        let mut db = table_with_tombstone(index_sql);
        run(&mut db, insert);
        for &(id, v) in added {
            assert_eq!(
                lookup(&db, index, &tail(v)),
                vec![(id, v.to_string())],
                "`{insert}` then lookup of {v:?} via {index}"
            );
        }
    }
}

#[test]
fn plain_index_points_at_appended_row() {
    check("CREATE INDEX tv ON t(v)", "tv", |v| format!("WHERE v = '{v}'"));
}

#[test]
fn expression_index_points_at_appended_row() {
    check("CREATE INDEX tl ON t(lower(v))", "tl", |v| {
        format!("INDEXED BY tl WHERE lower(v) = '{v}'")
    });
}

#[test]
fn partial_index_points_at_appended_row() {
    check("CREATE INDEX tp ON t(v) WHERE v IS NOT NULL", "tp", |v| {
        format!("INDEXED BY tp WHERE v IS NOT NULL AND v = '{v}'")
    });
}

/// More rows than one batch holds, so the batch path inserts in chunks and
/// carries the position from one chunk to the next.
#[test]
fn chunked_batch_insert_points_at_appended_rows() {
    let values: Vec<String> = (5..=1505).map(|id| format!("({id},'r{id}')")).collect();
    let insert = format!("INSERT INTO t VALUES {}", values.join(","));
    let cases = [
        ("tv", "CREATE INDEX tv ON t(v)", "WHERE v ="),
        ("tl", "CREATE INDEX tl ON t(lower(v))", "INDEXED BY tl WHERE lower(v) ="),
        (
            "tp",
            "CREATE INDEX tp ON t(v) WHERE v IS NOT NULL",
            "INDEXED BY tp WHERE v IS NOT NULL AND v =",
        ),
    ];
    for (index, index_sql, predicate) in cases {
        let mut db = table_with_tombstone(index_sql);
        run(&mut db, &insert);
        for id in [5, 1004, 1005, 1505] {
            let v = format!("r{id}");
            assert_eq!(
                lookup(&db, index, &format!("{predicate} '{v}'")),
                vec![(id, v.clone())],
                "lookup of {v:?} via {index}"
            );
        }
    }
}
