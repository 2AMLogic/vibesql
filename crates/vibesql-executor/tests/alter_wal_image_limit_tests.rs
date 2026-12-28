//! Issue #6912: an ALTER TABLE whose *result* is too large to log as one WAL
//! entry must fail without changing anything — in the session and after crash
//! recovery. The size check before the ALTER only sees the old image, so these
//! tests use a limit between the old and the new one.

use std::path::{Path, PathBuf};

use vibesql_ast::Statement;
use vibesql_executor::{
    AlterTableExecutor, BeginTransactionExecutor, CommitExecutor, CreateTableExecutor,
    ExecutorError, InsertExecutor, RollbackExecutor,
};
use vibesql_parser::Parser;
use vibesql_storage::{
    wal::{CheckpointWriter, PersistenceConfig, PersistenceEngine, RecoveryManager},
    Database,
};
use vibesql_types::SqlValue;

/// Larger than the image of [`SETUP`]'s table, smaller than it grows to below.
const LIMIT: usize = 1024;

const SETUP: &[&str] = &[
    "CREATE TABLE t(a INTEGER, b TEXT)",
    "INSERT INTO t VALUES(1, 'x')",
    "INSERT INTO t VALUES(2, 'y')",
    "INSERT INTO t VALUES(3, 'z')",
];

/// Three rows of 400 bytes each push the image past [`LIMIT`].
fn add_big_column() -> String {
    format!("ALTER TABLE t ADD COLUMN payload TEXT DEFAULT '{}'", "x".repeat(400))
}

fn long_name() -> String {
    "r".repeat(420)
}

fn try_exec(db: &mut Database, sql: &str) -> Result<(), ExecutorError> {
    match Parser::parse_sql(sql).expect("parse") {
        Statement::CreateTable(s) => {
            CreateTableExecutor::execute_with_source(&s, db, Some(sql))?;
        }
        Statement::Insert(s) => {
            InsertExecutor::execute(db, &s)?;
        }
        Statement::AlterTable(s) => {
            AlterTableExecutor::execute_with_source(&s, db, Some(sql))?;
        }
        Statement::BeginTransaction(s) => {
            BeginTransactionExecutor::execute(&s, db)?;
        }
        Statement::Commit(s) => {
            CommitExecutor::execute(&s, db)?;
        }
        Statement::Rollback(s) => {
            RollbackExecutor::execute(&s, db)?;
        }
        other => panic!("unsupported statement in test: {other:?}"),
    }
    Ok(())
}

fn exec(db: &mut Database, sql: &str) {
    try_exec(db, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn assert_too_large(db: &mut Database, sql: &str) {
    let err = try_exec(db, sql).expect_err("image is over the limit");
    assert!(err.to_string().contains("exceeds the maximum entry size"), "{err}");
}

struct Fixture {
    dir: tempfile::TempDir,
    db: Database,
}

impl Fixture {
    /// A persisted database holding [`SETUP`], checkpointed like the CLI does.
    fn new(setup: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Database::new();
        db.enable_persistence(
            PersistenceEngine::new(wal_path(dir.path()), PersistenceConfig::default())
                .expect("engine"),
        );
        for sql in setup {
            exec(&mut db, sql);
        }
        db.flush_persistence().unwrap();
        let lsn = db.persistence_next_lsn().unwrap().saturating_sub(1);
        let data = db.to_uncompressed_bytes().unwrap();
        CheckpointWriter::new(checkpoint_dir(dir.path()))
            .unwrap()
            .create_checkpoint(lsn, &data, 1)
            .unwrap();
        db.truncate_persistence_wal(lsn, Some(0)).unwrap();
        db.set_wal_image_size_limit_for_testing(LIMIT);
        Self { dir, db }
    }

    fn crash_and_recover(self) -> Database {
        self.db.sync_persistence().unwrap();
        drop(self.db);
        RecoveryManager::new(checkpoint_dir(self.dir.path()))
            .with_wal(wal_path(self.dir.path()))
            .recover()
            .unwrap()
            .0
    }
}

fn wal_path(dir: &Path) -> PathBuf {
    dir.join("t.wal")
}

fn checkpoint_dir(dir: &Path) -> PathBuf {
    dir.join("checkpoints")
}

/// Everything a caller can see of `table`: column names as both schema copies
/// hold them, the stored CREATE TABLE text, and every row with its rowid.
#[derive(Debug, PartialEq)]
struct TableState {
    columns: Vec<String>,
    catalog_columns: Vec<String>,
    sql: Option<String>,
    rows: Vec<(u64, Vec<SqlValue>)>,
}

fn state(db: &Database, table: &str) -> Option<TableState> {
    let stored = db.get_table(table)?;
    let catalog = db.catalog.get_table(table).expect("catalog entry");
    Some(TableState {
        columns: stored.schema.columns.iter().map(|c| c.name.clone()).collect(),
        catalog_columns: catalog.columns.iter().map(|c| c.name.clone()).collect(),
        sql: stored.schema.sql_source.clone(),
        rows: stored
            .scan_live()
            .map(|(pos, row)| (stored.effective_rowid_at(pos).unwrap(), row.values.to_vec()))
            .collect(),
    })
}

/// The part of [`TableState`] recovery must reproduce exactly.
fn rows_and_columns(db: &Database, table: &str) -> (Vec<String>, Vec<(u64, Vec<SqlValue>)>) {
    let s = state(db, table).expect("table exists");
    assert_eq!(s.columns, s.catalog_columns);
    (s.columns, s.rows)
}

#[test]
fn autocommit_add_column_over_limit_changes_nothing() {
    let mut f = Fixture::new(SETUP);
    let before = state(&f.db, "t").unwrap();
    let expected = rows_and_columns(&f.db, "t");

    assert_too_large(&mut f.db, &add_big_column());
    assert!(!f.db.in_transaction());
    assert_eq!(state(&f.db, "t").unwrap(), before);

    // The session stays usable and later writes replay against the old shape.
    exec(&mut f.db, "INSERT INTO t VALUES(4, 'w')");
    let after = rows_and_columns(&f.db, "t");
    assert_eq!(after.0, expected.0);
    assert_eq!(after.1.len(), 4);

    let recovered = f.crash_and_recover();
    assert_eq!(rows_and_columns(&recovered, "t"), after);
}

#[test]
fn autocommit_rename_table_over_limit_changes_nothing() {
    let mut f = Fixture::new(SETUP);
    let before = state(&f.db, "t").unwrap();
    let expected = rows_and_columns(&f.db, "t");
    // The image holds the name in its header and schema record.
    let new_name = long_name();

    assert_too_large(&mut f.db, &format!("ALTER TABLE t RENAME TO {new_name}"));
    assert_eq!(state(&f.db, "t").unwrap(), before);
    assert!(state(&f.db, &new_name).is_none());

    let recovered = f.crash_and_recover();
    assert_eq!(rows_and_columns(&recovered, "t"), expected);
    assert!(recovered.get_table(&new_name).is_none());
}

#[test]
fn rejected_alter_in_transaction_keeps_earlier_work_committable() {
    for alter in [add_big_column(), format!("ALTER TABLE t RENAME TO {}", long_name())] {
        let mut f = Fixture::new(SETUP);
        exec(&mut f.db, "BEGIN");
        exec(&mut f.db, "INSERT INTO t VALUES(4, 'w')");
        let before = state(&f.db, "t").unwrap();
        let expected = rows_and_columns(&f.db, "t");

        assert_too_large(&mut f.db, &alter);
        assert!(f.db.in_transaction());
        assert_eq!(state(&f.db, "t").unwrap(), before);

        exec(&mut f.db, "COMMIT");
        let recovered = f.crash_and_recover();
        assert_eq!(rows_and_columns(&recovered, "t"), expected);
        assert!(recovered.get_table(&long_name()).is_none());
    }
}

#[test]
fn alter_within_limit_is_logged_and_recovered() {
    let mut f = Fixture::new(SETUP);
    exec(&mut f.db, "ALTER TABLE t ADD COLUMN c INTEGER DEFAULT 7");
    assert!(!f.db.in_transaction());
    exec(&mut f.db, "ALTER TABLE t RENAME TO u");
    let expected = rows_and_columns(&f.db, "u");
    assert_eq!(expected.0, ["a", "b", "c"]);

    let recovered = f.crash_and_recover();
    assert_eq!(rows_and_columns(&recovered, "u"), expected);
    assert!(recovered.get_table("t").is_none());
}

#[test]
fn successful_alter_in_transaction_waits_for_commit_and_rolls_back() {
    for (end, committed) in [("COMMIT", true), ("ROLLBACK", false)] {
        let mut f = Fixture::new(SETUP);
        let original = rows_and_columns(&f.db, "t");
        exec(&mut f.db, "BEGIN");
        exec(&mut f.db, "ALTER TABLE t ADD COLUMN c INTEGER DEFAULT 7");
        let altered = rows_and_columns(&f.db, "t");
        exec(&mut f.db, end);
        let expected = if committed { altered } else { original };
        assert_eq!(rows_and_columns(&f.db, "t"), expected, "{end}");

        let recovered = f.crash_and_recover();
        assert_eq!(rows_and_columns(&recovered, "t"), expected, "{end} after recovery");
    }
}

#[test]
fn autocommit_alter_keeps_defer_foreign_keys() {
    let mut f = Fixture::new(SETUP);
    f.db.set_defer_foreign_keys(true);
    exec(&mut f.db, "ALTER TABLE t ADD COLUMN c INTEGER");
    assert!(f.db.defer_foreign_keys());
    assert_too_large(&mut f.db, &add_big_column());
    assert!(f.db.defer_foreign_keys());
}
