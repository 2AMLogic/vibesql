// ============================================================================
// Spatial / IVFFlat / HNSW index persistence through the binary format
// ============================================================================
//
// Issue #6786: before binary format v20 a spatial index was never written to
// the binary snapshot / checkpoint (it lives in a separate storage map), and an
// IVFFlat / HNSW index was written to the B-tree index section with no kind or
// parameters, so it reloaded as a plain B-tree index. These tests cover:
//
// - snapshot save + load (uncompressed and compressed) of every kind, with the catalog type +
//   parameters, populated bodies that answer searches, and no B-tree duplicates;
// - checkpoint + WAL recovery, where the bodies must be built AFTER replay so a post-checkpoint row
//   is indexed too;
// - a v19 (pre-#6786) file still loading, with its vector index reloading as B-tree exactly as
//   before;
// - a newer-than-supported file still being a hard error.

use tempfile::TempDir;
use vibesql_ast::{IndexColumn, OrderDirection};
use vibesql_catalog::{
    ColumnSchema, IndexMetadata, IndexType, IndexedColumn, SortOrder, TableSchema,
    VectorDistanceMetric as M,
};
use vibesql_types::{DataType, SqlValue};

use crate::{
    persistence::binary::{format::VERSION, write_catalog, write_data, write_header},
    wal::{CheckpointWriter, RecoveryManager, WalEntry, WalOp, WalWriter},
    Database, Row, StorageError,
};

fn docs_row(i: i64) -> Row {
    Row::new(vec![
        SqlValue::Integer(i),
        SqlValue::Vector(vec![i as f32, 1.0]),
        SqlValue::Varchar(arcstr::ArcStr::from(format!("POINT({i} {i})"))),
    ])
}

/// `docs(id, emb VECTOR(2), geom)` with three rows and a plain B-tree index on
/// `id` (both halves: storage body + catalog entry, as the executor does).
fn docs_db() -> Database {
    let mut db = Database::new();
    db.create_table(TableSchema::new(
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
    ))
    .unwrap();
    for i in 0..3 {
        db.insert_row("docs", docs_row(i)).unwrap();
    }
    db.create_index(
        "docs_id".to_string(),
        "docs".to_string(),
        false,
        vec![IndexColumn::new_column("id".to_string(), OrderDirection::Asc)],
    )
    .unwrap();
    db.catalog.add_index(catalog_index("docs_id", "id", IndexType::BTree)).unwrap();
    db
}

fn catalog_index(name: &str, column: &str, index_type: IndexType) -> IndexMetadata {
    IndexMetadata::new(
        name.to_string(),
        "docs".to_string(),
        index_type,
        vec![IndexedColumn::new_column(column.to_string(), SortOrder::Ascending)],
        false,
    )
    .with_schema("main".to_string())
}

/// [`docs_db`] plus a spatial, an IVFFlat (cosine, 2 lists) and an HNSW
/// (inner product, m = 8, ef_construction = 40) index, registered in the
/// catalog and with bodies built from the rows — the state the live
/// `CREATE INDEX` executor leaves behind.
fn docs_db_with_spatial_and_vector_indexes() -> Database {
    let mut db = docs_db();
    db.catalog.add_index(catalog_index("docs_geo", "geom", IndexType::RTree)).unwrap();
    db.catalog
        .add_index(catalog_index(
            "docs_ivf",
            "emb",
            IndexType::IVFFlat { metric: M::Cosine, lists: 2 },
        ))
        .unwrap();
    db.catalog
        .add_index(catalog_index(
            "docs_hnsw",
            "emb",
            IndexType::Hnsw { metric: M::InnerProduct, m: 8, ef_construction: 40 },
        ))
        .unwrap();
    assert_eq!(crate::wal::recovery::build_deferred_spatial_and_vector_indexes(&mut db), 3);
    db
}

/// Assert the three `docs` spatial/vector indexes exist with the right
/// catalog type and parameters, that each body holds `rows` entries with the
/// same parameters, and that the bodies answer searches.
fn assert_docs_spatial_and_vector_indexes(db: &Database, rows: usize) {
    let kind_of = |n: &str| db.catalog.find_index_by_name(n).expect(n).index_type.clone();
    assert!(matches!(kind_of("docs_geo"), IndexType::RTree), "{:?}", kind_of("docs_geo"));
    assert!(
        matches!(kind_of("docs_ivf"), IndexType::IVFFlat { metric: M::Cosine, lists: 2 }),
        "{:?}",
        kind_of("docs_ivf")
    );
    assert!(
        matches!(
            kind_of("docs_hnsw"),
            IndexType::Hnsw { metric: M::InnerProduct, m: 8, ef_construction: 40 }
        ),
        "{:?}",
        kind_of("docs_hnsw")
    );
    assert!(matches!(kind_of("docs_id"), IndexType::BTree), "{:?}", kind_of("docs_id"));

    // Spatial body: populated and answers an envelope query (POINT(1 1)).
    let spatial = db.get_spatial_index("docs_geo").expect("spatial body restored");
    assert_eq!(spatial.len(), rows, "spatial body built from the loaded rows");
    let hits = spatial.locate_in_envelope(&rstar::AABB::from_corners([0.5, 0.5], [1.5, 1.5]));
    assert_eq!(hits.len(), 1, "exactly POINT(1 1) lies in the envelope; got {hits:?}");
    let table = db.get_table("docs").unwrap();
    let hit_row = table.scan_live().find(|(idx, _)| *idx == hits[0]).expect("hit is a live row").1;
    assert_eq!(hit_row.values[0], SqlValue::Integer(1));

    // IVFFlat body: right parameters, populated, nearest neighbour correct.
    let ivf = db.get_ivfflat_indexes_for_table("docs");
    assert_eq!(ivf.len(), 1, "IVFFlat body restored");
    assert_eq!(ivf[0].1.len(), rows);
    assert_eq!(ivf[0].1.num_lists(), 2);
    assert_eq!(ivf[0].1.metric(), vibesql_ast::VectorDistanceMetric::Cosine);

    // HNSW body: right parameters, populated, answers a k-NN search.
    let hnsw = db.get_hnsw_indexes_for_table("docs");
    assert_eq!(hnsw.len(), 1, "HNSW body restored");
    assert_eq!(hnsw[0].1.len(), rows);
    assert_eq!(hnsw[0].1.m(), 8);
    assert_eq!(hnsw[0].1.ef_construction(), 40);
    assert_eq!(hnsw[0].1.metric(), vibesql_ast::VectorDistanceMetric::InnerProduct);
    assert_eq!(db.search_hnsw_index("docs_hnsw", &[1.0, 1.0], 2).unwrap().len(), 2);
    // Inner product with [1, 0] is maximized by the largest first component.
    let best = db.search_hnsw_index("docs_hnsw", &[1.0, 0.0], 1).unwrap();
    assert_eq!(best.len(), 1);
    assert_eq!(best[0].0, rows - 1, "row with the largest x must win; got {best:?}");
    assert!(!db.search_ivfflat_index("docs_ivf", &[1.0, 1.0], 1).unwrap().is_empty());
}

#[test]
fn test_spatial_and_vector_indexes_survive_binary_snapshot_reload() {
    let db = docs_db_with_spatial_and_vector_indexes();
    assert_docs_spatial_and_vector_indexes(&db, 3);
    let temp_dir = TempDir::new().unwrap();

    let path = temp_dir.path().join("snap.vbsql");
    db.save_binary(&path).unwrap();
    let reloaded = Database::load_binary(&path).unwrap();
    assert_docs_spatial_and_vector_indexes(&reloaded, 3);
    let mut storage_indexes = reloaded.list_indexes();
    storage_indexes.sort();
    assert_eq!(
        storage_indexes,
        vec!["docs_hnsw", "docs_id", "docs_ivf"],
        "IndexManager holds the B-tree + vector bodies once each (no B-tree duplicates)"
    );

    // Saving the reloaded database again is stable.
    let path2 = temp_dir.path().join("snap2.vbsql");
    reloaded.save_binary(&path2).unwrap();
    assert_docs_spatial_and_vector_indexes(&Database::load_binary(&path2).unwrap(), 3);

    // The default (compressed) save/load path goes through the same reader.
    let zpath = temp_dir.path().join("snap.vbsqlz");
    db.save_compressed(&zpath).unwrap();
    assert_docs_spatial_and_vector_indexes(&Database::load_compressed(&zpath).unwrap(), 3);
}

/// A checkpoint holding spatial / vector indexes is recovered with those
/// indexes, and their bodies are built AFTER WAL replay so a row inserted
/// after the checkpoint is indexed too.
#[test]
fn test_spatial_and_vector_indexes_survive_checkpoint_recovery() {
    let temp_dir = TempDir::new().unwrap();
    let db = docs_db_with_spatial_and_vector_indexes();

    let checkpoint_dir = temp_dir.path().join("checkpoints");
    let checkpoint_lsn = 100;
    CheckpointWriter::new(&checkpoint_dir)
        .unwrap()
        .create_checkpoint(checkpoint_lsn, &db.to_uncompressed_bytes().unwrap(), 1)
        .unwrap();

    // Checkpoint only (no WAL file): bodies are built from the checkpoint rows.
    let wal_path = temp_dir.path().join("test.wal");
    let (recovered, _) =
        RecoveryManager::new(&checkpoint_dir).with_wal(&wal_path).recover().unwrap();
    assert_docs_spatial_and_vector_indexes(&recovered, 3);

    // Post-checkpoint WAL: one more row, which replay writes straight to the
    // table (no index maintenance).
    let mut writer = WalWriter::create(std::fs::File::create(&wal_path).unwrap()).unwrap();
    let insert = WalOp::Insert {
        table_id: 0,
        table_name: "main.docs".into(),
        row_id: 3,
        values: docs_row(3).values.to_vec(),
        rowid: Some(4),
    };
    writer.append(&WalEntry::new(checkpoint_lsn + 1, 0, insert)).unwrap();
    writer.flush().unwrap();
    drop(writer);

    let (recovered, stats) =
        RecoveryManager::new(&checkpoint_dir).with_wal(&wal_path).recover().unwrap();
    assert_eq!(stats.checkpoint_lsn, checkpoint_lsn);
    assert_docs_spatial_and_vector_indexes(&recovered, 4);
}

/// Serialize `db` exactly as a v19 (pre-#6786) binary would have: the v19
/// writer had no spatial/vector section and wrote every `IndexManager` entry
/// (vector bodies included) to the B-tree index section. `db` must hold no
/// catalog spatial/vector entries so the current writer emits the vector body
/// in the B-tree section and an empty (count = 0) v20 section, which is then
/// cut out.
fn v19_bytes(db: &Database) -> Vec<u8> {
    let mut header = Vec::new();
    write_header(&mut header).unwrap();
    header[5] = 19;
    let mut catalog = Vec::new();
    write_catalog(&mut catalog, db).unwrap();
    // This fixture has no full-text definitions (v22).
    assert_eq!(catalog.split_off(catalog.len() - 4), [0; 4]);
    // Drop the trailing v21 complete-schema section first.
    let mut v21_section = Vec::new();
    crate::persistence::binary::catalog::write_full_schema_section(&mut v21_section, db).unwrap();
    assert!(catalog.ends_with(&v21_section), "v21 section expected at the end");
    catalog.truncate(catalog.len() - v21_section.len());
    let section_start = catalog.len() - 4;
    assert_eq!(&catalog[section_start..], &[0, 0, 0, 0], "empty v20 section expected at the end");
    catalog.truncate(section_start);
    let mut data = Vec::new();
    write_data(&mut data, db).unwrap();
    [header, catalog, data].concat()
}

/// Older (v19) files still load, with their indexes coming back exactly as
/// before #6786: the vector index reloads as a B-tree index, and the table
/// rows plus the plain B-tree index are intact. Covers both the snapshot
/// loader and the checkpoint-recovery loader.
#[test]
fn test_v19_file_still_loads_with_prior_index_behavior() {
    let mut db = docs_db();
    // v19-era state: the IVFFlat body sits in the IndexManager. (Its catalog
    // entry is omitted only so the current writer reproduces v19's layout;
    // the v19 writer never consulted the catalog type.)
    db.create_ivfflat_index(
        "docs_ivf".to_string(),
        "docs".to_string(),
        "main.docs",
        "emb".to_string(),
        1,
        2,
        2,
        vibesql_ast::VectorDistanceMetric::Cosine,
    )
    .unwrap();
    let bytes = v19_bytes(&db);

    let check = |loaded: &Database| {
        assert_eq!(loaded.get_table("docs").unwrap().row_count(), 3);
        let ivf = loaded.catalog.find_index_by_name("docs_ivf").expect("docs_ivf reloads");
        assert!(matches!(ivf.index_type, IndexType::BTree), "pre-v20 behavior: B-tree");
        let id = loaded.catalog.find_index_by_name("docs_id").expect("docs_id reloads");
        assert!(matches!(id.index_type, IndexType::BTree));
        assert!(loaded.index_exists("docs_id"));
        assert!(loaded.catalog.find_index_by_name("docs_geo").is_none());
    };

    let temp_dir = TempDir::new().unwrap();
    let path = temp_dir.path().join("old.vbsql");
    std::fs::write(&path, &bytes).unwrap();
    check(&Database::load_binary(&path).unwrap());

    let checkpoint_dir = temp_dir.path().join("checkpoints");
    CheckpointWriter::new(&checkpoint_dir).unwrap().create_checkpoint(7, &bytes, 1).unwrap();
    let (recovered, _) = RecoveryManager::new(&checkpoint_dir).recover().unwrap();
    check(&recovered);
}

/// A file from a newer format version is a hard error naming the newer
/// version — never a silently empty or index-less database.
#[test]
fn test_newer_format_version_is_hard_error() {
    let db = docs_db_with_spatial_and_vector_indexes();
    let mut bytes = db.to_uncompressed_bytes().unwrap();
    assert_eq!(bytes[5], 21, "spatial and vector indexes fit the v21 layout");
    bytes[5] = VERSION + 1;
    let temp_dir = TempDir::new().unwrap();
    let path = temp_dir.path().join("future.vbsql");
    std::fs::write(&path, &bytes).unwrap();
    let err = Database::load_binary(&path).unwrap_err();
    assert!(
        matches!(err, StorageError::UnsupportedFormatVersion { .. }),
        "expected UnsupportedFormatVersion, got {err:?}"
    );
    assert!(err.to_string().contains("newer version of VibeSQL"), "{err}");
}
