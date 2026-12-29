//! Narrow, read-only blob-metadata lookup for SQL scalar functions (#6444).
//!
//! The `STORAGE_SIZE(blob_id)` scalar function needs to answer exactly one
//! question — "how many bytes is blob `id`?" — from the blob metadata store:
//! the `vibesql_storage` system table that
//! [`BlobStorageService::store_metadata`](super::BlobStorageService::store_metadata)
//! writes into the caller's [`Database`], or, on a replicated server, the
//! [`REPLICATED_BLOB_TABLE`] that uploads are proposed into (#6916).
//!
//! Per the operator ruling on #6444 (2026-12-08), the executor does **not**
//! thread a general `&Database` / executor context through its scalar-function
//! dispatcher. Instead the storage scalar functions receive only a
//! `&dyn BlobMetadataLookup`: a trait object that can answer size for a blob id
//! and nothing else. It cannot enumerate blobs, read other tables, or mutate
//! anything, and (having no `Any` supertrait) it cannot be downcast back to the
//! database it wraps.

use super::{service::BLOB_METADATA_TABLE, BlobId};
use crate::database::Database;

/// Table a replicated server stores uploaded blobs in (`id VARCHAR(64)
/// PRIMARY KEY, content_type, size, created_at, data`).
pub const REPLICATED_BLOB_TABLE: &str = "__vibesql_blobs";

/// Read-only lookup of blob metadata by blob id.
///
/// This is the entire surface that blob-aware SQL scalar functions (today:
/// `STORAGE_SIZE`) are given. Implementations must be side-effect free.
pub trait BlobMetadataLookup {
    /// Size in bytes of the blob `id`, or `None` when no metadata is recorded
    /// for it (never uploaded, deleted, or no metadata store at all).
    fn blob_size(&self, id: &BlobId) -> Option<i64>;
}

/// [`BlobMetadataLookup`] backed by a [`Database`]'s blob tables:
/// `vibesql_storage` (standalone, see
/// [`BlobStorageService`](super::BlobStorageService)) and then
/// [`REPLICATED_BLOB_TABLE`]. Blob ids are UUIDs, so whichever table records
/// an id answers for it. Both are searched by index, not scanned.
///
/// The wrapped database is private: holders of this adapter (or of a
/// `&dyn BlobMetadataLookup` built from it) can only call
/// [`BlobMetadataLookup::blob_size`].
#[derive(Clone, Copy)]
pub struct DatabaseBlobMetadataLookup<'a> {
    db: &'a Database,
}

impl<'a> DatabaseBlobMetadataLookup<'a> {
    /// Wrap `db` as a size-only blob metadata lookup.
    pub fn new(db: &'a Database) -> Self {
        Self { db }
    }
}

impl std::fmt::Debug for DatabaseBlobMetadataLookup<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DatabaseBlobMetadataLookup").finish_non_exhaustive()
    }
}

impl BlobMetadataLookup for DatabaseBlobMetadataLookup<'_> {
    fn blob_size(&self, id: &BlobId) -> Option<i64> {
        let id = id.to_string();
        [BLOB_METADATA_TABLE, REPLICATED_BLOB_TABLE].into_iter().find_map(|name| {
            let table = self.db.get_table(name)?;
            // The two tables order their columns differently.
            let size_column = table.schema.get_column_index("size")?;
            match *table.find_row_by_text_id(&id)?.get(size_column)? {
                vibesql_types::SqlValue::Bigint(size) | vibesql_types::SqlValue::Integer(size) => {
                    Some(size)
                }
                _ => None,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use vibesql_types::{DataType, SqlValue};

    use super::*;
    use crate::blob::{BlobMetadata, BlobStorageConfig, BlobStorageService};

    fn service() -> BlobStorageService {
        BlobStorageService::new(BlobStorageConfig {
            backend: "memory".to_string(),
            config: serde_json::json!({}),
        })
    }

    #[test]
    fn no_metadata_table_yields_none() {
        let db = Database::new();
        assert_eq!(DatabaseBlobMetadataLookup::new(&db).blob_size(&BlobId::new()), None);
    }

    #[test]
    fn stored_metadata_size_is_returned_and_missing_id_is_none() {
        let mut db = Database::new();
        let svc = service();
        let id = BlobId::new();
        svc.store_metadata(&mut db, &BlobMetadata::new(id.clone(), 4096, "image/png".into()))
            .unwrap();
        let lookup = DatabaseBlobMetadataLookup::new(&db);
        assert_eq!(lookup.blob_size(&id), Some(4096));
        assert_eq!(lookup.blob_size(&BlobId::new()), None);

        svc.delete_metadata(&mut db, &id);
        assert_eq!(DatabaseBlobMetadataLookup::new(&db).blob_size(&id), None);
    }

    /// The metadata table as `store_metadata` creates it (and always has): no
    /// primary key and no index, holding one row per `(id, size)` pair.
    fn keyless_metadata_table(db: &mut Database, rows: &[(&BlobId, i64)]) {
        let svc = service();
        for (id, size) in rows {
            let metadata = BlobMetadata::new((*id).clone(), *size, "text/plain".into());
            svc.store_metadata(db, &metadata).unwrap();
        }
        let schema = &db.get_table(BLOB_METADATA_TABLE).unwrap().schema;
        assert!(schema.primary_key.is_none() && schema.unique_constraints.is_empty());
    }

    fn size_of(db: &Database, id: &BlobId) -> Option<i64> {
        DatabaseBlobMetadataLookup::new(db).blob_size(id)
    }

    /// Positions the blob id index holds for `id`. Panics if there is no index.
    fn indexed(db: &Database, id: &BlobId) -> Vec<usize> {
        let table = db.get_table(BLOB_METADATA_TABLE).unwrap();
        table.blob_id_candidates(&id.to_string()).expect("blob id index").to_vec()
    }

    #[test]
    fn keyless_table_is_indexed_after_persist_and_reload() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (BlobId::new(), BlobId::new());
        let mut db = Database::new();
        keyless_metadata_table(&mut db, &[(&a, 10), (&b, 20)]);

        let binary = dir.path().join("blobs.vbsql");
        db.save_binary(&binary).unwrap();
        let json = dir.path().join("blobs.json");
        db.save_json(&json).unwrap();

        for loaded in [Database::load_binary(&binary).unwrap(), Database::load_json(&json).unwrap()]
        {
            assert_eq!(indexed(&loaded, &a), [0]);
            assert_eq!(indexed(&loaded, &b), [1]);
            assert_eq!(size_of(&loaded, &a), Some(10));
            assert_eq!(size_of(&loaded, &b), Some(20));
        }
    }

    #[test]
    fn lookup_goes_through_the_index_rather_than_scanning() {
        let (a, b) = (BlobId::new(), BlobId::new());
        let mut db = Database::new();
        keyless_metadata_table(&mut db, &[(&a, 10)]);

        // `rows_mut` bypasses index maintenance, so a row renamed this way is
        // visible to a scan but not to the index.
        db.get_table_mut(BLOB_METADATA_TABLE).unwrap().rows_mut()[0].values[0] =
            SqlValue::Varchar(b.to_string().into());
        assert_eq!(size_of(&db, &b), None);
        assert_eq!(size_of(&db, &a), None, "a stale index entry is re-checked against its row");
    }

    #[test]
    fn duplicate_ids_reload_and_accept_new_blobs_without_losing_rows() {
        let dir = tempfile::tempdir().unwrap();
        let (dup, new) = (BlobId::new(), BlobId::new());
        let mut db = Database::new();
        keyless_metadata_table(&mut db, &[(&dup, 1), (&dup, 2)]);
        let path = dir.path().join("dups.vbsql");
        db.save_binary(&path).unwrap();

        let mut loaded = Database::load_binary(&path).unwrap();
        keyless_metadata_table(&mut loaded, &[(&new, 3)]);
        assert_eq!(loaded.get_table(BLOB_METADATA_TABLE).unwrap().scan_live().count(), 3);
        assert_eq!(size_of(&loaded, &dup), Some(1), "the first duplicate wins, as before");
        assert_eq!(size_of(&loaded, &new), Some(3));

        // Deleting the id removes every row recording it, and nothing else.
        service().delete_metadata(&mut loaded, &dup);
        assert_eq!(size_of(&loaded, &dup), None);
        assert_eq!(size_of(&loaded, &new), Some(3));
        assert_eq!(loaded.get_table(BLOB_METADATA_TABLE).unwrap().scan_live().count(), 1);
    }

    #[test]
    fn deleting_earlier_blobs_leaves_the_others_resolvable() {
        let svc = service();
        let ids: Vec<BlobId> = (0..5).map(|_| BlobId::new()).collect();
        let mut db = Database::new();
        keyless_metadata_table(&mut db, &ids.iter().zip(100..).collect::<Vec<_>>());
        // User indexes on the metadata table must follow deletions and compaction.
        db.create_fulltext_index("user_type_idx", BLOB_METADATA_TABLE, &["content_type"]).unwrap();
        db.create_index(
            "user_size_idx".into(),
            BLOB_METADATA_TABLE.into(),
            false,
            vec![vibesql_ast::IndexColumn::new_column(
                "size".into(),
                vibesql_ast::OrderDirection::Asc,
            )],
        )
        .unwrap();

        // Deleting the second, then enough to force compaction.
        let mut deleted = Vec::new();
        for victim in [1, 0, 3] {
            svc.delete_metadata(&mut db, &ids[victim]);
            deleted.push(victim);
            let fulltext = db.lookup_fulltext_index("user_type_idx").unwrap();
            let postings = fulltext.index().postings("plain");
            assert_eq!(postings.len(), ids.len() - deleted.len());
            let index = db.get_index_data("user_size_idx").unwrap();
            for (i, id) in ids.iter().enumerate() {
                let live = !deleted.contains(&i);
                let size = 100 + i as i64;
                assert_eq!(size_of(&db, id), live.then_some(size), "blob {i} after {deleted:?}");
                let hits = index.get_single(&SqlValue::Bigint(size)).unwrap_or_default();
                assert_eq!(hits.len(), usize::from(live), "user index, blob {i}");
                if live {
                    let table = db.get_table(BLOB_METADATA_TABLE).unwrap();
                    assert_eq!(table.scan()[hits[0]].get(1), Some(&SqlValue::Bigint(size)));
                    assert!(postings.iter().any(|posting| posting.doc_id == hits[0] as u64));
                }
            }
        }
        assert_eq!(db.get_table(BLOB_METADATA_TABLE).unwrap().scan().len(), 2, "compacted");
    }

    #[test]
    fn index_follows_updates_that_change_the_id() {
        let (a, b, c) = (BlobId::new(), BlobId::new(), BlobId::new());
        let mut db = Database::new();
        keyless_metadata_table(&mut db, &[(&a, 10)]);
        let text = |id: &BlobId| SqlValue::Varchar(id.to_string().into());

        let table = db.get_table_mut(BLOB_METADATA_TABLE).unwrap();
        let mut row = table.scan()[0].clone();
        row.values[0] = text(&b);
        table.update_row(0, row).unwrap();
        assert_eq!((size_of(&db, &a), size_of(&db, &b)), (None, Some(10)));

        db.get_table_mut(BLOB_METADATA_TABLE).unwrap().update_column_inplace(0, 0, text(&c));
        assert_eq!((size_of(&db, &b), size_of(&db, &c)), (None, Some(10)));
    }

    #[test]
    fn replicated_table_is_searched_by_primary_key() {
        let mut db = Database::new();
        let column = |name: &str, data_type| {
            vibesql_catalog::ColumnSchema::new(name.to_string(), data_type, true)
        };
        db.create_table(vibesql_catalog::TableSchema::with_primary_key(
            REPLICATED_BLOB_TABLE.to_string(),
            vec![
                column("id", DataType::Varchar { max_length: Some(64) }),
                column("content_type", DataType::Varchar { max_length: Some(255) }),
                column("size", DataType::Bigint),
            ],
            vec!["id".to_string()],
        ))
        .unwrap();
        let (a, b) = (BlobId::new(), BlobId::new());
        for (id, size) in [(&a, 7), (&b, 8)] {
            let row = crate::Row::from_vec(vec![
                SqlValue::Varchar(id.to_string().into()),
                SqlValue::Varchar("text/plain".into()),
                SqlValue::Bigint(size),
            ]);
            db.insert_row(REPLICATED_BLOB_TABLE, row).unwrap();
        }
        assert_eq!((size_of(&db, &a), size_of(&db, &b)), (Some(7), Some(8)));
        assert_eq!(size_of(&db, &BlobId::new()), None);

        // A standalone metadata table alongside it does not hide its blobs.
        let c = BlobId::new();
        keyless_metadata_table(&mut db, &[(&c, 9)]);
        assert_eq!((size_of(&db, &a), size_of(&db, &c)), (Some(7), Some(9)));

        db.get_table_mut(REPLICATED_BLOB_TABLE).unwrap().delete_by_indices(&[0]);
        assert_eq!((size_of(&db, &a), size_of(&db, &b)), (None, Some(8)));
    }
}
