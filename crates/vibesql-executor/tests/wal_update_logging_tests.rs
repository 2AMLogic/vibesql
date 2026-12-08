//! Issue #6892: every SQL path that rewrites an existing row must emit exactly
//! one `WalOp::Update` per rewritten row — never zero (the update is lost on
//! crash) and never an extra Delete+Insert pair (double-logging). End-to-end
//! crash-recovery coverage lives in `vibesql-cli/tests/wal_recovery_test.rs`;
//! these tests pin the exact op stream the executor produces.

use vibesql_ast::Statement;
use vibesql_executor::{CreateIndexExecutor, CreateTableExecutor, InsertExecutor, UpdateExecutor};
use vibesql_parser::Parser;
use vibesql_storage::{
    wal::{PersistenceConfig, PersistenceEngine, WalOp, WalReader},
    Database,
};
use vibesql_types::SqlValue;

fn exec(db: &mut Database, sql: &str) {
    match Parser::parse_sql(sql).expect("parse") {
        Statement::CreateTable(s) => {
            CreateTableExecutor::execute_with_source(&s, db, Some(sql)).expect("CREATE TABLE");
        }
        Statement::CreateIndex(s) => {
            CreateIndexExecutor::execute(&s, db).expect("CREATE INDEX");
        }
        Statement::Insert(s) => {
            InsertExecutor::execute(db, &s).expect("INSERT");
        }
        Statement::Update(s) => {
            UpdateExecutor::execute(&s, db).expect("UPDATE");
        }
        other => panic!("unsupported statement in test: {other:?}"),
    }
}

#[derive(Debug, Default, PartialEq)]
struct DmlCounts {
    inserts: usize,
    updates: usize,
    deletes: usize,
}

/// Run `setup`, then count the DML ops that `body` alone appends to the WAL.
fn dml_ops_for(setup: &[&str], body: &[&str]) -> (DmlCounts, Vec<Vec<SqlValue>>) {
    let dir = tempfile::tempdir().unwrap();
    let wal_path = dir.path().join("w.wal");
    let mut db = Database::new();
    db.enable_persistence(
        PersistenceEngine::new(&wal_path, PersistenceConfig::default()).expect("engine"),
    );
    for sql in setup {
        exec(&mut db, sql);
    }
    db.sync_persistence().unwrap();
    let skip = read_ops(&wal_path).len();
    for sql in body {
        exec(&mut db, sql);
    }
    db.sync_persistence().unwrap();

    let mut counts = DmlCounts::default();
    let mut new_images = Vec::new();
    for op in read_ops(&wal_path).into_iter().skip(skip) {
        match op {
            WalOp::Insert { .. } => counts.inserts += 1,
            WalOp::Delete { .. } => counts.deletes += 1,
            WalOp::Update { new_values, .. } => {
                counts.updates += 1;
                new_images.push(new_values);
            }
            _ => {}
        }
    }
    (counts, new_images)
}

fn read_ops(wal_path: &std::path::Path) -> Vec<WalOp> {
    let mut reader = WalReader::open(std::fs::File::open(wal_path).unwrap()).unwrap();
    reader.read_all().unwrap().into_iter().map(|e| e.op).collect()
}

const SETUP: &[&str] = &[
    "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c INT)",
    "CREATE INDEX t_b ON t(b)",
    "INSERT INTO t VALUES(1, 'x', 10)",
    "INSERT INTO t VALUES(2, 'y', 20)",
    "INSERT INTO t VALUES(3, 'z', 30)",
];

#[test]
fn multi_row_update_logs_one_update_per_row() {
    let (counts, _) = dml_ops_for(SETUP, &["UPDATE t SET c = c + 1 WHERE a >= 2"]);
    assert_eq!(counts, DmlCounts { inserts: 0, updates: 2, deletes: 0 });
}

#[test]
fn indexed_column_pk_update_logs_one_update() {
    let (counts, images) = dml_ops_for(SETUP, &["UPDATE t SET b = 'q' WHERE a = 1"]);
    assert_eq!(counts, DmlCounts { inserts: 0, updates: 1, deletes: 0 });
    assert_eq!(images[0][1], SqlValue::Varchar("q".into()));
}

#[test]
fn upsert_do_update_logs_update_not_insert() {
    let (counts, images) = dml_ops_for(
        SETUP,
        &["INSERT INTO t VALUES(2, 'w', 0) ON CONFLICT(a) DO UPDATE SET b = excluded.b"],
    );
    assert_eq!(counts, DmlCounts { inserts: 0, updates: 1, deletes: 0 });
    assert_eq!(images[0][1], SqlValue::Varchar("w".into()));
}

#[test]
fn replace_logs_delete_plus_insert_not_update() {
    let (counts, _) = dml_ops_for(SETUP, &["REPLACE INTO t VALUES(2, 'r', 0)"]);
    assert_eq!(counts, DmlCounts { inserts: 1, updates: 0, deletes: 1 });
}

#[test]
fn update_matching_no_rows_logs_nothing() {
    let (counts, _) = dml_ops_for(SETUP, &["UPDATE t SET c = 0 WHERE a = 99"]);
    assert_eq!(counts, DmlCounts::default());
}
