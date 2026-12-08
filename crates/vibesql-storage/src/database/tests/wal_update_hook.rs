// ============================================================================
// WAL update chokepoint tests (issue #6892)
// ============================================================================
//
// `Table::update_row*` / `update_column_inplace` emit `WalOp::Update` through
// the table's WAL hook, installed by `Database::get_table_mut`. These tests
// read the WAL back and assert each in-place update is logged exactly once
// (no double-logging from the direct APIs that used to emit their own op),
// and never for temp tables or recovery replay.

use std::collections::HashSet;

use vibesql_catalog::{ColumnSchema, TableSchema};
use vibesql_types::{DataType, SqlValue};

use crate::{
    database::Database,
    wal::{PersistenceConfig, PersistenceEngine, WalOp, WalReader},
    Row,
};

fn persisted_db(dir: &std::path::Path) -> (Database, std::path::PathBuf) {
    let wal_path = dir.join("t.wal");
    let mut db = Database::new();
    let engine = PersistenceEngine::new(&wal_path, PersistenceConfig::default()).unwrap();
    db.enable_persistence(engine);
    let schema = TableSchema::with_primary_key(
        "t".to_string(),
        vec![
            ColumnSchema::new("id".to_string(), DataType::Integer, false),
            ColumnSchema::new("v".to_string(), DataType::Integer, true),
        ],
        vec!["id".to_string()],
    );
    db.create_table(schema).unwrap();
    for i in 1..=3 {
        db.insert_row("t", Row::new(vec![SqlValue::Integer(i), SqlValue::Integer(i * 10)]))
            .unwrap();
    }
    (db, wal_path)
}

/// `(row_id, new_values)` of every `Update` in the WAL, plus the count of
/// all other DML ops (Insert/Delete) after the setup inserts.
fn wal_updates(db: &Database, wal_path: &std::path::Path) -> (Vec<(u64, Vec<SqlValue>)>, usize) {
    db.sync_persistence().unwrap();
    let file = std::fs::File::open(wal_path).unwrap();
    let mut reader = WalReader::open(file).unwrap();
    let mut updates = Vec::new();
    let mut other_dml = 0;
    for entry in reader.read_all().unwrap() {
        match entry.op {
            WalOp::Update { table_name, row_id, new_values, .. } => {
                assert!(table_name.ends_with('t'), "unexpected table {table_name}");
                updates.push((row_id, new_values));
            }
            WalOp::Insert { .. } | WalOp::Delete { .. } => other_dml += 1,
            _ => {}
        }
    }
    // Subtract the three setup inserts.
    (updates, other_dml - 3)
}

#[test]
fn test_table_update_mutators_each_log_one_update() {
    let dir = tempfile::tempdir().unwrap();
    let (mut db, wal_path) = persisted_db(dir.path());

    let changed: HashSet<usize> = [1].into_iter().collect();
    {
        let t = db.get_table_mut("t").unwrap();
        t.update_row(0, Row::new(vec![SqlValue::Integer(1), SqlValue::Integer(11)])).unwrap();
        t.update_row_selective(
            1,
            Row::new(vec![SqlValue::Integer(2), SqlValue::Integer(21)]),
            &changed,
        )
        .unwrap();
        let old = t.get_row(2).unwrap().clone();
        t.update_row_unchecked(
            2,
            Row::new(vec![SqlValue::Integer(3), SqlValue::Integer(31)]),
            &old,
            &changed,
        );
        t.update_column_inplace(2, 1, SqlValue::Integer(32));
    }

    let (updates, other) = wal_updates(&db, &wal_path);
    assert_eq!(other, 0, "in-place updates must not be logged as Insert/Delete");
    assert_eq!(
        updates,
        vec![
            (0, vec![SqlValue::Integer(1), SqlValue::Integer(11)]),
            (1, vec![SqlValue::Integer(2), SqlValue::Integer(21)]),
            (2, vec![SqlValue::Integer(3), SqlValue::Integer(31)]),
            (2, vec![SqlValue::Integer(3), SqlValue::Integer(32)]),
        ]
    );
}

#[test]
fn test_update_row_by_pk_logs_exactly_once() {
    let dir = tempfile::tempdir().unwrap();
    let (mut db, wal_path) = persisted_db(dir.path());

    assert!(db
        .update_row_by_pk("t", SqlValue::Integer(2), vec![("v", SqlValue::Integer(99))])
        .unwrap());
    assert!(db
        .update_row_matching(
            "t",
            |r| r.values[0] == SqlValue::Integer(3),
            vec![("v", SqlValue::Integer(77))]
        )
        .unwrap());

    let (updates, other) = wal_updates(&db, &wal_path);
    assert_eq!(other, 0);
    assert_eq!(
        updates,
        vec![
            (1, vec![SqlValue::Integer(2), SqlValue::Integer(99)]),
            (2, vec![SqlValue::Integer(3), SqlValue::Integer(77)]),
        ],
        "each direct-API update must be logged exactly once"
    );
}

#[test]
fn test_unlogged_accessor_and_disabled_persistence_do_not_log() {
    let dir = tempfile::tempdir().unwrap();
    let (mut db, wal_path) = persisted_db(dir.path());

    // Recovery replay path: hook cleared, nothing logged.
    db.get_table_mut_unlogged("t")
        .unwrap()
        .update_row(0, Row::new(vec![SqlValue::Integer(1), SqlValue::Integer(5)]))
        .unwrap();
    let (updates, _) = wal_updates(&db, &wal_path);
    assert!(updates.is_empty(), "unlogged accessor must not emit: {updates:?}");

    // The next ordinary write access reinstalls the hook.
    db.get_table_mut("t")
        .unwrap()
        .update_row(0, Row::new(vec![SqlValue::Integer(1), SqlValue::Integer(6)]))
        .unwrap();
    let (updates, _) = wal_updates(&db, &wal_path);
    assert_eq!(updates.len(), 1);

    // Without persistence a table never carries a hook.
    let mut plain = Database::new();
    plain
        .create_table(TableSchema::new(
            "p".to_string(),
            vec![ColumnSchema::new("x".to_string(), DataType::Integer, true)],
        ))
        .unwrap();
    plain.insert_row("p", Row::new(vec![SqlValue::Integer(1)])).unwrap();
    let t = plain.get_table_mut("p").unwrap();
    assert!(t.wal_hook().is_none());
    t.update_column_inplace(0, 0, SqlValue::Integer(2));
}
