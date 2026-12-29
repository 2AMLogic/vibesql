//! Regression tests for WAL format v8 row identity (issues #6893 / #6900).
//!
//! Replay used to address `Update` / `Delete` ops by the physical position
//! logged by the live engine. Positions are not stable: the live table
//! compacts once more than half its rows are deleted, and the checkpoint
//! writer stores only live rows (so a table reloaded from a checkpoint is
//! renumbered while the live one still has tombstones). v8 ops carry the
//! row's effective rowid and replay locates rows by it. v8 also adds
//! `ReplaceTable`, the whole-table image logged after an ALTER TABLE.
//!
//! Kept in its own file (included from `recovery.rs`) so the recovery module's
//! main test block stays untouched.

use tempfile::TempDir;
use vibesql_catalog::{ColumnSchema, TableSchema};
use vibesql_types::{DataType, SqlValue};

use super::*;
use crate::{
    persistence::binary::io::{write_u32, write_u64},
    wal::{
        checkpoint::CheckpointWriter,
        engine::{PersistenceConfig, PersistenceEngine},
        entry::{WalEntry, WalIndexImage, WalOpTag, WalTableRow},
    },
    Row,
};

fn text(s: &str) -> SqlValue {
    SqlValue::Varchar(arcstr::ArcStr::from(s))
}

/// `t(k INTEGER, v VARCHAR)` — no primary key, so rows are addressed by their
/// implicit rowids.
fn kv_schema() -> TableSchema {
    TableSchema::new(
        "t".to_string(),
        vec![
            ColumnSchema::new("k".to_string(), DataType::Integer, false),
            ColumnSchema::new("v".to_string(), DataType::Varchar { max_length: None }, true),
        ],
    )
}

/// A file-backed, persistence-enabled database holding `t` with rows
/// `k = 1..=n` (`v = "r<k>"`).
fn persisted_db(wal_path: &Path, n: i64) -> Database {
    let mut db = Database::new();
    db.enable_persistence(PersistenceEngine::new(wal_path, PersistenceConfig::default()).unwrap());
    db.create_table(kv_schema()).unwrap();
    for k in 1..=n {
        db.insert_row("t", Row::new(vec![SqlValue::Integer(k), text(&format!("r{k}"))])).unwrap();
    }
    db
}

/// Checkpoint the live database exactly like the CLI does
/// (`WalState::checkpoint`): flush, snapshot at the engine's LSN, truncate.
fn checkpoint(db: &Database, dir: &Path) {
    db.flush_persistence().unwrap();
    let lsn = db.persistence_next_lsn().unwrap().saturating_sub(1);
    let data = db.to_uncompressed_bytes().unwrap();
    CheckpointWriter::new(dir).unwrap().create_checkpoint(lsn, &data, 1).unwrap();
    db.truncate_persistence_wal(lsn, Some(0)).unwrap();
}

fn delete_k(db: &mut Database, k: i64) {
    assert!(db.delete_row_matching("t", |r| r.values[0] == SqlValue::Integer(k)).unwrap());
}

fn set_v(db: &mut Database, k: i64, v: &str) {
    let updated = db
        .update_row_matching("t", |r| r.values[0] == SqlValue::Integer(k), vec![("v", text(v))])
        .unwrap();
    assert!(updated);
}

/// `(k, v)` of every live row, sorted by k.
fn live_rows(db: &Database) -> Vec<(i64, SqlValue)> {
    let table = db.get_table("main.t").expect("table t");
    let mut rows: Vec<(i64, SqlValue)> = table
        .scan_live()
        .map(|(_, r)| {
            let k = match &r.values[0] {
                SqlValue::Integer(k) => *k,
                other => panic!("unexpected k {other:?}"),
            };
            (k, r.values[1].clone())
        })
        .collect();
    rows.sort_by_key(|(k, _)| *k);
    rows
}

/// Effective rowid of the live row with key `k`.
fn rowid_of(db: &Database, k: i64) -> u64 {
    let table = db.get_table("main.t").unwrap();
    let (pos, _) =
        table.scan_live().find(|(_, r)| r.values[0] == SqlValue::Integer(k)).expect("row k");
    table.effective_rowid_at(pos).unwrap()
}

fn crash_and_recover(db: Database, checkpoint_dir: &Path, wal_path: &Path) -> Database {
    db.sync_persistence().unwrap();
    drop(db);
    RecoveryManager::new(checkpoint_dir).with_wal(wal_path).recover().unwrap().0
}

/// Issue #6893 repro: the live table compacts between the checkpoint and the
/// crash. After deleting 4 of 6 rows the survivors k=5, k=6 move from
/// positions 4, 5 to 0, 1, and the UPDATE / DELETE after that log those new
/// positions. Positional replay (which never compacts) then hit tombstones 0
/// and 1: the update was dropped and k=5 survived.
#[test]
fn test_row_ops_after_compaction_replay_by_rowid() {
    let temp = TempDir::new().unwrap();
    let checkpoint_dir = temp.path().join("checkpoints");
    let wal_path = temp.path().join("t.wal");
    let mut db = persisted_db(&wal_path, 6);
    checkpoint(&db, &checkpoint_dir);

    for k in 1..=4 {
        delete_k(&mut db, k);
    }
    // Precondition: the table really compacted (positions renumbered).
    assert_eq!(db.get_table("main.t").unwrap().physical_row_count(), 2, "table must compact");
    set_v(&mut db, 6, "X");
    delete_k(&mut db, 5);
    let expected = live_rows(&db);
    assert_eq!(expected, vec![(6, text("X"))]);

    let recovered = crash_and_recover(db, &checkpoint_dir, &wal_path);
    assert_eq!(live_rows(&recovered), expected);
}

/// The other way positions drift: a checkpoint written while the live table
/// holds a tombstone stores only live rows, so the reloaded table is
/// renumbered (k=2, k=3 move from positions 1, 2 to 0, 1) while the live
/// table is not. Positional replay then updated position 2 (out of bounds)
/// and deleted position 1 — k=3, the wrong row.
#[test]
fn test_row_ops_after_checkpoint_with_tombstones_replay_by_rowid() {
    let temp = TempDir::new().unwrap();
    let checkpoint_dir = temp.path().join("checkpoints");
    let wal_path = temp.path().join("t.wal");
    let mut db = persisted_db(&wal_path, 3);

    delete_k(&mut db, 1); // 1 of 3 deleted: no compaction, a tombstone stays.
    assert_eq!(db.get_table("main.t").unwrap().physical_row_count(), 3);
    checkpoint(&db, &checkpoint_dir);

    set_v(&mut db, 3, "X"); // logged at live position 2
    delete_k(&mut db, 2); // logged at live position 1
    let expected = live_rows(&db);
    assert_eq!(expected, vec![(3, text("X"))]);

    let recovered = crash_and_recover(db, &checkpoint_dir, &wal_path);
    assert_eq!(live_rows(&recovered), expected);
}

/// Issue #6900 (1): a rowid change made through the table update path (what
/// `UPDATE t SET rowid = N` does on a table without an INTEGER PRIMARY KEY)
/// is logged as the update's new rowid and restored by replay; later ops
/// address the row by its new rowid.
#[test]
fn test_update_changing_rowid_replays_new_rowid() {
    let temp = TempDir::new().unwrap();
    let checkpoint_dir = temp.path().join("checkpoints");
    let wal_path = temp.path().join("t.wal");
    let mut db = persisted_db(&wal_path, 2);
    checkpoint(&db, &checkpoint_dir);

    {
        let table = db.get_table_mut("t").unwrap();
        let mut row = table.get_row(0).unwrap().clone();
        row.row_id = Some(10);
        table.update_row(0, row).unwrap();
    }
    set_v(&mut db, 1, "moved");
    assert_eq!(rowid_of(&db, 1), 10);

    let recovered = crash_and_recover(db, &checkpoint_dir, &wal_path);
    assert_eq!(rowid_of(&recovered, 1), 10, "the new rowid must survive the crash");
    assert_eq!(rowid_of(&recovered, 2), 2);
    assert_eq!(live_rows(&recovered), vec![(1, text("moved")), (2, text("r2"))]);
}

/// Issue #6900 (2): a `ReplaceTable` image swaps the schema and rows, keeps
/// each row's rowid, and later rowid-keyed ops find their rows in it.
#[test]
fn test_replace_table_image_replays_schema_rows_and_later_ops() {
    let temp = TempDir::new().unwrap();
    let checkpoint_dir = temp.path().join("checkpoints");
    let wal_path = temp.path().join("t.wal");
    let mut db = persisted_db(&wal_path, 3);
    checkpoint(&db, &checkpoint_dir);

    // Stand-in for ALTER TABLE t ADD COLUMN w INTEGER DEFAULT 7 after a
    // delete: rewrite schema + rows in place, then log the image.
    delete_k(&mut db, 1);
    {
        let table = db.get_table_mut("t").unwrap();
        let mut w = ColumnSchema::new("w".to_string(), DataType::Integer, true);
        w.set_default(vibesql_ast::Expression::Literal(SqlValue::Integer(7)));
        table.schema_mut().add_column(w).unwrap();
        for row in table.rows_mut() {
            row.values.push(SqlValue::Integer(7));
        }
    }
    let schema = db.get_table("main.t").unwrap().schema.clone();
    db.catalog.replace_table_schema("main.t", schema);
    db.emit_wal_replace_table("main.t").unwrap();
    set_v(&mut db, 3, "after-alter");

    let recovered = crash_and_recover(db, &checkpoint_dir, &wal_path);
    let table = recovered.get_table("main.t").unwrap();
    assert_eq!(table.schema.columns.len(), 3, "ALTER's new column must survive");
    assert_eq!(
        table.schema.columns[2].default_value,
        Some(vibesql_ast::Expression::Literal(SqlValue::Integer(7))),
        "the column default must survive"
    );
    let rows: Vec<Vec<SqlValue>> = table.scan_live().map(|(_, r)| r.values.to_vec()).collect();
    assert_eq!(
        rows,
        vec![
            vec![SqlValue::Integer(2), text("r2"), SqlValue::Integer(7)],
            vec![SqlValue::Integer(3), text("after-alter"), SqlValue::Integer(7)],
        ]
    );
    assert_eq!(rowid_of(&recovered, 2), 2, "image rows keep their rowids");
    assert_eq!(rowid_of(&recovered, 3), 3);
    let catalog_cols = recovered.catalog.get_table("t").unwrap().columns.len();
    assert_eq!(catalog_cols, 3, "the catalog copy of the schema must be replaced too");
}

/// `ReplaceTable` (full and schema-only) serializes and decodes losslessly.
#[test]
fn test_replace_table_op_roundtrip() {
    let mut schema_data = Vec::new();
    crate::persistence::binary::schema_record::write_table_schema_record(
        &mut schema_data,
        &kv_schema(),
    )
    .unwrap();
    let index = WalIndexImage {
        index_name: "i_v".into(),
        is_unique: true,
        definition: crate::wal::WalIndexDefinition {
            table_name: "t".into(),
            qualified_table_name: "main.t".into(),
            schema: "main".into(),
            columns: vec![vibesql_ast::IndexColumn::Column {
                column_name: "v".into(),
                direction: vibesql_ast::OrderDirection::Desc,
                prefix_length: None,
                collation: Some("nocase".into()),
                is_quoted: false,
            }],
            where_clause: None,
            sql_source: Some("CREATE UNIQUE INDEX i_v ON t(v COLLATE nocase DESC)".into()),
            kind: crate::wal::WalIndexKind::BTree,
        },
    };
    for rows in [
        Some(vec![
            WalTableRow { rowid: 2, values: vec![SqlValue::Integer(2), text("b")] },
            WalTableRow { rowid: u64::MAX, values: vec![SqlValue::Integer(-1), SqlValue::Null] },
        ]),
        None,
    ] {
        let entry = WalEntry::new(
            9,
            1,
            WalOp::ReplaceTable {
                table_id: 3,
                table_name: "main.t".into(),
                schema_data: schema_data.clone(),
                indexes: vec![index.clone()],
                rows,
            },
        );
        let mut buf = Vec::new();
        entry.serialize(&mut buf).unwrap();
        assert_eq!(WalEntry::deserialize(&mut &buf[..]).unwrap(), entry);
    }
}

/// Issue #6900 review (5): an ALTER image too large for one WAL entry is
/// refused with an error and nothing is logged.
#[test]
fn test_oversized_table_image_is_refused_and_not_logged() {
    let temp = TempDir::new().unwrap();
    let checkpoint_dir = temp.path().join("checkpoints");
    let wal_path = temp.path().join("t.wal");
    let mut db = persisted_db(&wal_path, 3);
    checkpoint(&db, &checkpoint_dir);
    {
        let table = db.get_table_mut("t").unwrap();
        table.rows_mut()[0].values[1] = text("changed-without-logging");
    }
    // The pre-ALTER size check computes the exact entry size without copying
    // the rows.
    let mut full = Vec::new();
    WalEntry::new(1, 1, db.build_wal_table_image("main.t", true).unwrap().unwrap())
        .serialize(&mut full)
        .unwrap();
    assert_eq!(db.wal_table_image_entry_len("main.t").unwrap(), Some(full.len()));

    let err = db.emit_wal_table_image("main.t", true, 64).unwrap_err();
    assert!(err.to_string().contains("exceeds the maximum entry size"), "{err}");
    assert!(db.emit_wal_table_image("main.t", true, usize::MAX).is_ok());

    let recovered = crash_and_recover(db, &checkpoint_dir, &wal_path);
    assert_eq!(
        recovered.get_table("main.t").unwrap().schema.columns.len(),
        2,
        "the image accepted under the real limit replays normally"
    );
}

/// Issue #6900 review (6): a storage-API insert without a rowid is assigned
/// a fresh one, never `position + 1`, which after a compaction can repeat a
/// survivor's rowid.
#[test]
fn test_storage_insert_after_compaction_gets_unique_rowid() {
    let temp = TempDir::new().unwrap();
    let wal_path = temp.path().join("t.wal");
    let mut db = persisted_db(&wal_path, 5);
    // Delete 3 of 5 rows: once the table compacts, survivors k=3 and k=5 keep
    // rowids 3 and 5 at positions 0 and 1, so the next position + 1 is 3.
    for k in [1, 2, 4] {
        delete_k(&mut db, k);
    }
    db.get_table_mut("main.t").unwrap().compact_if_needed();
    assert_eq!(db.get_table("main.t").unwrap().row_count(), 2, "table must have compacted");
    db.insert_row("main.t", Row::new(vec![SqlValue::Integer(9), text("new")])).unwrap();
    let rowids: Vec<u64> = {
        let table = db.get_table("main.t").unwrap();
        table.scan_live().map(|(pos, _)| table.effective_rowid_at(pos).unwrap()).collect()
    };
    let mut unique = rowids.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), rowids.len(), "duplicate rowids: {rowids:?}");
    assert_eq!(rowid_of(&db, 9), 6, "next rowid after the maximum ever assigned");
}

/// Wrap `op_bytes` in a WAL record (`[len][crc][lsn][ts][op]`).
fn raw_record(lsn: u64, op_bytes: &[u8]) -> Vec<u8> {
    let mut data = Vec::new();
    write_u64(&mut data, lsn).unwrap();
    write_u64(&mut data, 0).unwrap();
    data.extend_from_slice(op_bytes);
    let mut record = Vec::new();
    write_u32(&mut record, data.len() as u32).unwrap();
    write_u32(&mut record, crate::wal::writer::crc32(&data)).unwrap();
    record.extend_from_slice(&data);
    record
}

/// The v7 on-disk bytes of `op`: the v8 serialization minus the row identity
/// trailer (two absent flags for `Update`, one for `Delete`).
fn v7_bytes(op: &WalOp) -> Vec<u8> {
    let mut bytes = Vec::new();
    op.serialize(&mut bytes).unwrap();
    let trailer = match op {
        WalOp::Update { rowid: None, new_rowid: None, .. } => 2,
        WalOp::Delete { rowid: None, .. } => 1,
        WalOp::Update { .. } | WalOp::Delete { .. } => panic!("v7 ops carry no rowids"),
        _ => 0,
    };
    assert!(bytes[bytes.len() - trailer..].iter().all(|&b| b == 0));
    bytes.truncate(bytes.len() - trailer);
    bytes
}

/// Backward compatibility: a WAL written by a format-v7 binary — `Update` /
/// `Delete` without the rowid trailer — still decodes entry-for-entry and
/// replays by physical position, exactly as before the v8 bump.
#[test]
fn test_v7_wal_replays_update_and_delete_by_position() {
    let temp = TempDir::new().unwrap();
    let checkpoint_dir = temp.path().join("checkpoints");
    let wal_path = temp.path().join("t.wal");

    let insert = |pos: u64, k: i64| WalOp::Insert {
        table_id: 0,
        table_name: "main.t".into(),
        row_id: pos,
        values: vec![SqlValue::Integer(k), text(&format!("r{k}"))],
        rowid: Some(pos + 1),
    };
    let ops = vec![
        WalOp::CreateTable {
            table_id: 0,
            table_name: "main.t".into(),
            schema_data: crate::database::serialize_table_schema(&kv_schema()),
        },
        insert(0, 1),
        insert(1, 2),
        insert(2, 3),
        WalOp::Update {
            table_id: 0,
            table_name: "main.t".into(),
            row_id: 2,
            old_values: vec![SqlValue::Integer(3), text("r3")],
            new_values: vec![SqlValue::Integer(3), text("X")],
            rowid: None,
            new_rowid: None,
        },
        WalOp::Delete {
            table_id: 0,
            table_name: "main.t".into(),
            row_id: 0,
            old_values: vec![SqlValue::Integer(1), text("r1")],
            rowid: None,
        },
        WalOp::TxnCommit { txn_id: 99 },
    ];

    let mut file = Vec::new();
    file.extend_from_slice(crate::wal::format::WAL_MAGIC);
    write_u32(&mut file, 7).unwrap();
    write_u64(&mut file, 0).unwrap();
    file.extend_from_slice(&[0u8; 16]);
    for (i, op) in ops.iter().enumerate() {
        file.extend(raw_record(i as u64 + 1, &v7_bytes(op)));
    }
    std::fs::write(&wal_path, file).unwrap();

    let (db, stats) = RecoveryManager::new(&checkpoint_dir).with_wal(&wal_path).recover().unwrap();
    assert_eq!(stats.last_lsn, 7, "every v7 entry must decode");
    assert_eq!((stats.updates_applied, stats.deletes_applied), (1, 1));
    assert_eq!(live_rows(&db), vec![(2, text("r2")), (3, text("X"))]);
}

/// A v7 `Update` decodes with both rowids absent and leaves the stream
/// aligned for the next entry.
#[test]
fn test_v7_update_and_delete_decode_without_rowids() {
    let update = WalOp::Update {
        table_id: 1,
        table_name: "main.t".into(),
        row_id: 4,
        old_values: vec![SqlValue::Integer(1)],
        new_values: vec![SqlValue::Integer(2)],
        rowid: None,
        new_rowid: None,
    };
    let delete = WalOp::Delete {
        table_id: 1,
        table_name: "main.t".into(),
        row_id: 5,
        old_values: vec![SqlValue::Null],
        rowid: None,
    };
    let mut buf = Vec::new();
    for (lsn, op) in [(1u64, &update), (2, &delete)] {
        write_u64(&mut buf, lsn).unwrap();
        write_u64(&mut buf, 0).unwrap();
        buf.extend(v7_bytes(op));
    }
    write_u64(&mut buf, 3).unwrap();
    write_u64(&mut buf, 0).unwrap();
    buf.push(WalOpTag::TxnCommit as u8);
    write_u64(&mut buf, 9).unwrap();

    let mut reader = &buf[..];
    assert_eq!(WalEntry::deserialize_versioned(&mut reader, 7).unwrap().op, update);
    assert_eq!(WalEntry::deserialize_versioned(&mut reader, 7).unwrap().op, delete);
    assert_eq!(
        WalEntry::deserialize_versioned(&mut reader, 7).unwrap().op,
        WalOp::TxnCommit { txn_id: 9 }
    );
    assert!(reader.is_empty());
}

/// Schema-blob trailer v2 (#6900) carries column defaults, collations,
/// generated expressions and the exact-INTEGER flag.
#[test]
fn test_schema_blob_trailer_v2_roundtrips_column_fields() {
    let mut schema = kv_schema();
    schema.columns[1].set_default(vibesql_ast::Expression::Literal(text("dflt")));
    schema.columns[1].collation = Some("nocase".to_string());
    schema.columns[0].is_exact_integer_type = false;
    let decoded = deserialize_table_schema(&crate::database::serialize_table_schema(&schema))
        .expect("v2 blob");
    assert_eq!(decoded.columns[1].default_value, schema.columns[1].default_value);
    assert_eq!(decoded.columns[1].collation.as_deref(), Some("nocase"));
    assert!(!decoded.columns[0].is_exact_integer_type);
    assert_eq!(decoded.columns[0].default_value, None);
}

/// A blob with a version-1 trailer (written before #6900) still decodes; its
/// columns simply carry no defaults.
#[test]
fn test_schema_blob_trailer_v1_still_parses() {
    let schema = kv_schema();
    let mut blob = crate::database::serialize_table_schema(&schema);
    // Strip the v2 section (4 bytes per column without defaults / collation /
    // generated expression) and relabel the trailer as version 1.
    blob.truncate(blob.len() - 4 * schema.columns.len());
    let mut trailer_at = schema.name.len() + 1 + 4;
    for col in &schema.columns {
        trailer_at += col.name.len() + 1 + format!("{:?}", col.data_type).len() + 1 + 1;
    }
    assert_eq!(blob[trailer_at], 2);
    blob[trailer_at] = 1;
    let decoded = deserialize_table_schema(&blob).expect("v1 blob");
    assert_eq!(decoded.columns.len(), 2);
    assert!(decoded.columns.iter().all(|c| c.default_value.is_none()));
}

/// `(k, effective rowid)` of every live row, sorted by k.
fn key_rowids(db: &Database) -> Vec<(i64, u64)> {
    live_rows(db).into_iter().map(|(k, _)| (k, rowid_of(db, k))).collect()
}

/// Every `Insert` op in the flushed WAL as `(k, logged position, logged rowid)`.
fn logged_inserts(wal_path: &Path) -> Vec<(i64, u64, Option<u64>)> {
    let file = std::fs::File::open(wal_path).unwrap();
    let mut reader = crate::wal::reader::WalReader::open(std::io::BufReader::new(file)).unwrap();
    reader
        .read_all()
        .unwrap()
        .into_iter()
        .filter_map(|entry| match entry.op {
            WalOp::Insert { row_id, values, rowid, .. } => match values[0] {
                SqlValue::Integer(k) => Some((k, row_id, rowid)),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// Issue #6963: insert keys 5.. while a tombstone is retained and check that
/// change events, the WAL and replay all identify the appended slots.
fn check_inserts_after_tombstone(keys: &[i64], batch: bool) {
    let temp = TempDir::new().unwrap();
    let checkpoint_dir = temp.path().join("checkpoints");
    let wal_path = temp.path().join("t.wal");
    let mut db = persisted_db(&wal_path, 4);

    delete_k(&mut db, 1);
    let table = db.get_table("main.t").unwrap();
    assert_eq!(
        (table.row_count(), table.physical_row_count()),
        (3, 4),
        "a tombstone must remain before the append"
    );

    let mut events = db.enable_change_events(16);
    let rows: Vec<Row> = keys
        .iter()
        .map(|&k| Row::new(vec![SqlValue::Integer(k), text(&format!("r{k}"))]))
        .collect();
    if batch {
        db.insert_rows_batch("t", rows).unwrap();
    } else {
        for row in rows {
            db.insert_row("t", row).unwrap();
        }
    }

    let positions: Vec<usize> = (4..4 + keys.len()).collect();
    for (&k, &position) in keys.iter().zip(&positions) {
        let row = db.get_table("main.t").unwrap().get_row(position).expect("appended slot");
        assert_eq!(row.values[0], SqlValue::Integer(k));
    }
    let event_positions: Vec<usize> =
        events.recv_all().iter().map(|event| event.row_index()).collect();
    assert_eq!(event_positions, positions, "change events must name the appended slots");

    db.flush_persistence().unwrap();
    db.sync_persistence().unwrap();
    let logged: Vec<_> =
        logged_inserts(&wal_path).into_iter().filter(|(k, _, _)| keys.contains(k)).collect();
    let expected_log: Vec<_> = keys
        .iter()
        .zip(&positions)
        .map(|(&k, &position)| (k, position as u64, Some(k as u64)))
        .collect();
    assert_eq!(logged, expected_log, "WAL inserts must carry the appended slot and its rowid");

    let expected = key_rowids(&db);
    let recovered = crash_and_recover(db, &checkpoint_dir, &wal_path);
    assert_eq!(key_rowids(&recovered), expected, "replay must keep every row's rowid");
}

#[test]
fn test_insert_row_after_tombstone_logs_appended_slot() {
    check_inserts_after_tombstone(&[5], false);
}

#[test]
fn test_insert_rows_batch_after_tombstone_logs_appended_slots() {
    check_inserts_after_tombstone(&[5, 6], true);
}

/// Issue #6916: deleting blob metadata is logged, so the deleted blobs stay
/// deleted (and the others resolvable) after a crash.
#[test]
fn test_deleted_blob_metadata_stays_deleted_after_crash() {
    use crate::{
        BlobId, BlobMetadata, BlobMetadataLookup, BlobStorageConfig, BlobStorageService,
        DatabaseBlobMetadataLookup,
    };

    let temp = TempDir::new().unwrap();
    let checkpoint_dir = temp.path().join("checkpoints");
    let wal_path = temp.path().join("t.wal");
    let mut db = persisted_db(&wal_path, 0);
    let blobs = BlobStorageService::new(BlobStorageConfig::default());
    let ids: Vec<BlobId> = (0..3).map(|_| BlobId::new()).collect();
    for (id, size) in ids.iter().zip(10..) {
        let metadata = BlobMetadata::new(id.clone(), size, "text/plain".to_string());
        blobs.store_metadata(&mut db, &metadata).unwrap();
    }
    checkpoint(&db, &checkpoint_dir);
    blobs.delete_metadata(&mut db, &ids[1]);

    let recovered = crash_and_recover(db, &checkpoint_dir, &wal_path);
    let lookup = DatabaseBlobMetadataLookup::new(&recovered);
    let sizes: Vec<_> = ids.iter().map(|id| lookup.blob_size(id)).collect();
    assert_eq!(sizes, vec![Some(10), None, Some(12)]);
}
