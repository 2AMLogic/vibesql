//! Narrow, read-only blob-metadata lookup for SQL scalar functions (#6444).
//!
//! The `STORAGE_SIZE(blob_id)` scalar function needs to answer exactly one
//! question — "how many bytes is blob `id`?" — from the blob metadata store
//! (the `vibesql_storage` system table that
//! [`BlobStorageService::store_metadata`](super::BlobStorageService::store_metadata)
//! writes into the caller's [`Database`]).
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

/// Read-only lookup of blob metadata by blob id.
///
/// This is the entire surface that blob-aware SQL scalar functions (today:
/// `STORAGE_SIZE`) are given. Implementations must be side-effect free.
pub trait BlobMetadataLookup {
    /// Size in bytes of the blob `id`, or `None` when no metadata is recorded
    /// for it (never uploaded, deleted, or no metadata store at all).
    fn blob_size(&self, id: &BlobId) -> Option<i64>;
}

/// [`BlobMetadataLookup`] backed by a [`Database`]'s `vibesql_storage` system
/// table — the same table [`BlobStorageService`](super::BlobStorageService)
/// persists metadata into.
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
        let table = self.db.get_table(BLOB_METADATA_TABLE)?;
        let id_str = id.to_string();
        table.scan().iter().find_map(|row| match (row.get(0), row.get(1)) {
            (Some(vibesql_types::SqlValue::Varchar(row_id)), Some(size))
                if row_id.as_str() == id_str =>
            {
                match *size {
                    vibesql_types::SqlValue::Bigint(s) => Some(s),
                    vibesql_types::SqlValue::Integer(s) => Some(s),
                    _ => None,
                }
            }
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests {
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
}
