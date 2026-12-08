//! Regression tests for issue #6787: WAL replay applies `Insert` / `Update` /
//! `Delete` straight to the `Table`, bypassing `Database`-level index
//! maintenance, so recovery must rebuild the user index bodies of every table
//! that replayed DML touched.
//!
//! Kept in its own file (included from `recovery.rs`) so the recovery module's
//! main test block stays untouched.

use tempfile::TempDir;
use vibesql_catalog::{ColumnSchema, TableSchema};
use vibesql_types::{DataType, SqlValue};

use super::*;
use crate::wal::{checkpoint::CheckpointWriter, entry::WalEntry, writer::WalWriter};

fn text(s: &str) -> SqlValue {
    SqlValue::Varchar(arcstr::ArcStr::from(s))
}

fn people_schema() -> TableSchema {
    TableSchema::new(
        "people".to_string(),
        vec![
            ColumnSchema::new("id".to_string(), DataType::Integer, false),
            ColumnSchema::new("name".to_string(), DataType::Varchar { max_length: Some(50) }, true),
        ],
    )
}

fn create_table_op() -> WalOp {
    WalOp::CreateTable {
        table_id: 0,
        table_name: "main.people".into(),
        schema_data: crate::database::serialize_table_schema(&people_schema()),
    }
}

fn insert_op(row_id: u64, id: i64, name: &str) -> WalOp {
    WalOp::Insert {
        table_id: 0,
        table_name: "main.people".into(),
        row_id,
        values: vec![SqlValue::Integer(id), text(name)],
        rowid: Some(row_id + 1),
    }
}

fn update_op(row_id: u64, id: i64, old: &str, new: &str) -> WalOp {
    WalOp::Update {
        table_id: 0,
        table_name: "main.people".into(),
        row_id,
        old_values: vec![SqlValue::Integer(id), text(old)],
        new_values: vec![SqlValue::Integer(id), text(new)],
        // v7-style positional op (no row identity).
        rowid: None,
        new_rowid: None,
    }
}

fn delete_op(row_id: u64, id: i64, name: &str) -> WalOp {
    WalOp::Delete {
        table_id: 0,
        table_name: "main.people".into(),
        row_id,
        old_values: vec![SqlValue::Integer(id), text(name)],
        // v7-style positional op (no row identity).
        rowid: None,
    }
}

/// `CREATE [UNIQUE] INDEX <name> ON people(<column>)`.
fn create_index_op(name: &str, column: &str, unique: bool) -> WalOp {
    WalOp::CreateIndex {
        index_id: 0,
        index_name: name.to_string(),
        table_id: 0,
        column_indices: vec![],
        is_unique: unique,
        definition: Some(WalIndexDefinition {
            table_name: "people".to_string(),
            qualified_table_name: "main.people".to_string(),
            schema: "main".to_string(),
            columns: vec![vibesql_ast::IndexColumn::new_column(
                column.to_string(),
                vibesql_ast::OrderDirection::Asc,
            )],
            where_clause: None,
            sql_source: Some(format!(
                "CREATE {}INDEX {name} ON people({column})",
                if unique { "UNIQUE " } else { "" }
            )),
            kind: crate::wal::WalIndexKind::BTree,
        }),
    }
}

/// Write `ops` as auto-commit entries with LSNs 1..=ops.len().
fn write_wal(path: &Path, ops: &[WalOp]) {
    let file = File::create(path).unwrap();
    let mut writer = WalWriter::create(file).unwrap();
    for (i, op) in ops.iter().enumerate() {
        writer.append(&WalEntry::new(i as u64 + 1, 0, op.clone())).unwrap();
    }
    writer.flush().unwrap();
}

fn write_checkpoint(db: &Database, dir: &Path, lsn: Lsn) {
    let data = db.to_uncompressed_bytes().unwrap();
    let mut writer = CheckpointWriter::new(dir).unwrap();
    writer.create_checkpoint(lsn, &data, db.list_tables().len() as u32).unwrap();
}

fn recover(checkpoint_dir: &Path, wal: &Path) -> Database {
    RecoveryManager::new(checkpoint_dir).with_wal(wal).recover().unwrap().0
}

/// Raw physical row ids stored in `index` under `key` (sorted). Reads the
/// index body directly, so a stale entry for a deleted row is visible even
/// though `lookup_by_index` would filter it out.
fn index_rows(db: &Database, index: &str, key: &str) -> Vec<usize> {
    let data = db.get_index_data(index).unwrap_or_else(|| panic!("index {index} has no body"));
    let mut rows = data.get(&[text(key)]).unwrap_or_default();
    rows.sort_unstable();
    rows
}

/// The `id` of every row `index` maps `key` to, read through the raw body
/// (physical positions can shift when a checkpoint compacts the table). A row
/// that the entry points at but that is deleted, or whose `name` no longer
/// equals `key`, is reported negated, so a stale entry is visible even though
/// `lookup_by_index` would filter a deleted row out.
fn index_ids(db: &Database, index: &str, key: &str) -> Vec<i64> {
    let table = db.get_table("main.people").unwrap();
    let mut ids: Vec<i64> = index_rows(db, index, key)
        .into_iter()
        .map(|idx| {
            let row = &table.scan()[idx];
            let SqlValue::Integer(id) = row.values[0] else { panic!("id must be an integer") };
            if table.is_row_deleted(idx) || row.values[1] != text(key) {
                -id
            } else {
                id
            }
        })
        .collect();
    ids.sort_unstable();
    ids
}

/// Asserts the `name` index body exactly matches the final rows after
/// [`post_checkpoint_dml`]: id 1 renamed `ann` -> `anna`, id 2 (`bob`)
/// deleted, id 3 (`cy`) untouched, id 4 (`dee`) inserted.
fn assert_name_index_matches_final_rows(db: &Database, index: &str, when: &str) {
    assert_eq!(index_ids(db, index, "dee"), vec![4], "{when}: replayed INSERT");
    assert_eq!(index_ids(db, index, "anna"), vec![1], "{when}: replayed UPDATE new key");
    assert_eq!(index_ids(db, index, "ann"), Vec::<i64>::new(), "{when}: replayed UPDATE old key");
    assert_eq!(index_ids(db, index, "bob"), Vec::<i64>::new(), "{when}: replayed DELETE");
    assert_eq!(index_ids(db, index, "cy"), vec![3], "{when}: untouched row");
}

fn pre_checkpoint_ops() -> Vec<WalOp> {
    vec![
        create_table_op(),
        create_index_op("people_name", "name", true),
        insert_op(0, 1, "ann"),
        insert_op(1, 2, "bob"),
        insert_op(2, 3, "cy"),
    ]
}

fn post_checkpoint_dml() -> Vec<WalOp> {
    vec![insert_op(3, 4, "dee"), update_op(0, 1, "ann", "anna"), delete_op(1, 2, "bob")]
}

/// Case A of #6787: the index is in the checkpoint; INSERT / UPDATE / DELETE
/// are only in the replayed WAL tail. The recovered index body must reflect
/// all three, and a checkpoint taken after recovery must persist the correct
/// body.
#[test]
fn test_replayed_dml_rebuilds_checkpointed_index_body() {
    let temp_dir = TempDir::new().unwrap();
    let checkpoint_dir = temp_dir.path().join("checkpoints");
    let wal_path = temp_dir.path().join("test.wal");

    // Checkpoint holding the table, its UNIQUE index and three rows.
    let pre = pre_checkpoint_ops();
    write_wal(&wal_path, &pre);
    let db = recover(&checkpoint_dir, &wal_path);
    assert_eq!(index_ids(&db, "people_name", "bob"), vec![2], "precondition");
    write_checkpoint(&db, &checkpoint_dir, pre.len() as Lsn);

    // Crash after DML that never reached a checkpoint.
    let mut ops = pre;
    ops.extend(post_checkpoint_dml());
    write_wal(&wal_path, &ops);
    let db = recover(&checkpoint_dir, &wal_path);
    assert_eq!(db.get_table("main.people").unwrap().row_count(), 3);
    assert_name_index_matches_final_rows(&db, "people_name", "after replay");

    // Through the public lookup path too (what the planner's index scan uses).
    let hit = db.lookup_by_index("people_name", &[text("dee")]).unwrap();
    assert_eq!(hit.map(|rows| rows.len()), Some(1), "indexed lookup must find the replayed row");

    // A checkpoint taken after recovery persists the corrected state.
    write_checkpoint(&db, &checkpoint_dir, ops.len() as Lsn);
    let db = recover(&checkpoint_dir, &wal_path);
    assert_name_index_matches_final_rows(&db, "people_name", "after post-recovery checkpoint");
}

/// Case B of #6787: the index itself is created in the replayed WAL segment
/// (its body is built from the rows present at that point), and DML after it
/// must still land in the body.
#[test]
fn test_replayed_dml_after_replayed_create_index_lands_in_body() {
    let temp_dir = TempDir::new().unwrap();
    let checkpoint_dir = temp_dir.path().join("checkpoints");
    let wal_path = temp_dir.path().join("test.wal");

    let mut ops = pre_checkpoint_ops();
    // A second, non-unique index created AFTER the first rows exist.
    ops.push(create_index_op("people_name_late", "name", false));
    ops.extend(post_checkpoint_dml());
    write_wal(&wal_path, &ops);

    let db = recover(&checkpoint_dir, &wal_path);
    assert_name_index_matches_final_rows(&db, "people_name", "index created before the rows");
    assert_name_index_matches_final_rows(&db, "people_name_late", "index created after the rows");
}

/// Tables that replayed DML touched get their expression / partial index
/// bodies emptied and handed to the executor's pending-rebuild contract
/// (storage cannot evaluate expressions or predicates); untouched tables keep
/// theirs.
#[test]
fn test_mark_expression_and_partial_indexes_pending() {
    let mut db = Database::new();
    db.create_table(people_schema()).unwrap();
    let expr_col = vibesql_ast::IndexColumn::Expression {
        expr: Box::new(vibesql_parser::Parser::parse_expression_sql("lower(name)").unwrap()),
        direction: vibesql_ast::OrderDirection::Asc,
    };
    db.create_index_with_keys(
        "people_lower".to_string(),
        "people".to_string(),
        false,
        vec![expr_col],
        vec![(vec![text("ann")], 0)],
    )
    .unwrap();
    db.create_index(
        "people_id".to_string(),
        "people".to_string(),
        false,
        vec![vibesql_ast::IndexColumn::new_column(
            "id".to_string(),
            vibesql_ast::OrderDirection::Asc,
        )],
    )
    .unwrap();
    assert!(!db.is_index_pending_rebuild("people_lower"), "precondition: body populated");

    assert_eq!(db.mark_expression_and_partial_indexes_pending("main.people"), 1);
    assert!(db.is_index_pending_rebuild("people_lower"));
    assert!(index_rows(&db, "people_lower", "ann").is_empty(), "stale body must be cleared");
    assert!(!db.is_index_pending_rebuild("people_id"), "plain index is rebuilt by storage");
}

/// Spatial / vector bodies on a table touched by replayed DML (follow-up to
/// #6786, which persists these indexes in checkpoints and builds their bodies
/// after replay): the index is in the checkpoint, and an INSERT plus a DELETE
/// land only in the WAL tail. Every body must reflect the final live rows.
#[test]
fn test_replayed_dml_spatial_and_vector_bodies_match_final_rows() {
    use vibesql_ast::VectorDistanceMetric as M;

    let temp_dir = TempDir::new().unwrap();
    let checkpoint_dir = temp_dir.path().join("checkpoints");
    let wal_path = temp_dir.path().join("test.wal");

    let schema = TableSchema::new(
        "docs".to_string(),
        vec![
            ColumnSchema::new("id".to_string(), DataType::Integer, false),
            ColumnSchema::new("emb".to_string(), DataType::Vector { dimensions: 2 }, true),
            ColumnSchema::new(
                "geom".to_string(),
                DataType::Varchar { max_length: Some(100) },
                true,
            ),
        ],
    );
    let insert = |i: u64| WalOp::Insert {
        table_id: 0,
        table_name: "main.docs".into(),
        row_id: i,
        values: vec![
            SqlValue::Integer(i as i64),
            SqlValue::Vector(vec![i as f32, 1.0]),
            text(&format!("POINT({i} {i})")),
        ],
        rowid: Some(i + 1),
    };
    let index = |name: &str, col: &str, kind: crate::wal::WalIndexKind| WalOp::CreateIndex {
        index_id: 0,
        index_name: name.to_string(),
        table_id: 0,
        column_indices: vec![],
        is_unique: false,
        definition: Some(WalIndexDefinition {
            table_name: "docs".to_string(),
            qualified_table_name: "main.docs".to_string(),
            schema: "main".to_string(),
            columns: vec![vibesql_ast::IndexColumn::new_column(
                col.to_string(),
                vibesql_ast::OrderDirection::Asc,
            )],
            where_clause: None,
            sql_source: None,
            kind,
        }),
    };

    let mut ops = vec![
        WalOp::CreateTable {
            table_id: 0,
            table_name: "main.docs".into(),
            schema_data: crate::database::serialize_table_schema(&schema),
        },
        insert(0),
        insert(1),
        insert(2),
        index("docs_geo", "geom", crate::wal::WalIndexKind::Spatial),
        index("docs_ivf", "emb", crate::wal::WalIndexKind::IVFFlat { metric: M::Cosine, lists: 2 }),
        index(
            "docs_hnsw",
            "emb",
            crate::wal::WalIndexKind::Hnsw { metric: M::L2, m: 8, ef_construction: 40 },
        ),
    ];
    write_wal(&wal_path, &ops);
    let db = recover(&checkpoint_dir, &wal_path);
    assert_eq!(db.get_spatial_index("docs_geo").expect("precondition").len(), 3);
    write_checkpoint(&db, &checkpoint_dir, ops.len() as Lsn);

    // WAL tail: one INSERT, one DELETE -> 3 live rows.
    ops.push(insert(3));
    ops.push(WalOp::Delete {
        table_id: 0,
        table_name: "main.docs".into(),
        row_id: 1,
        old_values: vec![
            SqlValue::Integer(1),
            SqlValue::Vector(vec![1.0, 1.0]),
            text("POINT(1 1)"),
        ],
        rowid: None,
    });
    write_wal(&wal_path, &ops);

    let assert_bodies = |db: &Database, when: &str| {
        let spatial = db.get_spatial_index("docs_geo").unwrap_or_else(|| panic!("{when}: spatial"));
        assert_eq!(spatial.len(), 3, "{when}: spatial body must match the 3 live rows");
        let ivf = db.get_ivfflat_indexes_for_table("docs");
        assert_eq!(ivf.len(), 1, "{when}: IVFFlat index");
        assert_eq!(ivf[0].1.len(), 3, "{when}: IVFFlat body must match the 3 live rows");
        let hnsw = db.get_hnsw_indexes_for_table("docs");
        assert_eq!(hnsw.len(), 1, "{when}: HNSW index");
        assert_eq!(hnsw[0].1.len(), 3, "{when}: HNSW body must match the 3 live rows");
    };
    let db = recover(&checkpoint_dir, &wal_path);
    assert_bodies(&db, "after replay");

    write_checkpoint(&db, &checkpoint_dir, ops.len() as Lsn);
    let db = recover(&checkpoint_dir, &wal_path);
    assert_bodies(&db, "after post-recovery checkpoint");
}
