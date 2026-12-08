//! Storage-related SQL functions
//!
//! Functions for working with blob/file storage:
//! - `STORAGE_URL(blob_id)` - Generate URL for accessing a blob
//! - `STORAGE_SIZE(blob_id)` - Size in bytes of a stored blob
//!
//! ## Blob metadata access (#6444)
//!
//! `STORAGE_SIZE` is the only scalar function that reads blob metadata. Per
//! the operator ruling on #6444 (2026-12-08) it receives a **narrow lookup** —
//! an `Option<&dyn BlobMetadataLookup>` that can only answer "size of blob
//! `id`" — rather than a database handle; `eval_scalar_function()` itself
//! still has no database access. The evaluators build the lookup from their
//! own database (see [`super::eval_blob_lookup_function`]).
use vibesql_storage::{BlobId, BlobMetadataLookup};
use vibesql_types::SqlValue;

use crate::errors::ExecutorError;

/// STORAGE_URL(blob_id TEXT) -> TEXT
///
/// Generate a URL for accessing a stored blob.
/// For local filesystem, returns a relative path.
/// For cloud storage, could return a signed URL.
///
/// Example:
///   SELECT STORAGE_URL(blob_id) FROM files;
pub fn eval_storage_url(args: &[SqlValue]) -> Result<SqlValue, ExecutorError> {
    if args.len() != 1 {
        return Err(ExecutorError::UnsupportedExpression(
            "STORAGE_URL requires exactly 1 argument".to_string(),
        ));
    }

    match &args[0] {
        SqlValue::Null => Ok(SqlValue::Null),
        SqlValue::Varchar(blob_id_str) => {
            // For now, simply construct a URL from the blob ID
            // In a full implementation, this would consult the BlobStorageService
            let url = format!("/storage/blobs/{}", blob_id_str);
            Ok(SqlValue::Varchar(arcstr::ArcStr::from(url)))
        }
        _ => Err(ExecutorError::UnsupportedExpression(
            "STORAGE_URL argument must be TEXT".to_string(),
        )),
    }
}

/// STORAGE_SIZE(blob_id TEXT) -> BIGINT
///
/// Get the size in bytes of a stored blob, as recorded in the blob metadata
/// store (the `vibesql_storage` system table written by
/// `BlobStorageService::store_metadata`).
///
/// Semantics:
/// - `NULL` argument → `NULL`.
/// - Non-TEXT argument → error (unchanged).
/// - Returns `NULL` (never an error) when the size is unknown: no `lookup` is available (a context
///   with no database, or a schema-attached CHECK / generated-column / index expression, which are
///   deliberately given no lookup), the text is not a valid blob id, or no metadata is recorded for
///   that id.
/// - Otherwise returns the recorded size as `BIGINT`.
pub fn eval_storage_size(
    args: &[SqlValue],
    lookup: Option<&dyn BlobMetadataLookup>,
) -> Result<SqlValue, ExecutorError> {
    if args.len() != 1 {
        return Err(ExecutorError::UnsupportedExpression(
            "STORAGE_SIZE requires exactly 1 argument".to_string(),
        ));
    }

    match &args[0] {
        SqlValue::Null => Ok(SqlValue::Null),
        SqlValue::Varchar(blob_id_str) => {
            let size = lookup
                .zip(BlobId::parse(blob_id_str.trim()))
                .and_then(|(lookup, id)| lookup.blob_size(&id));
            Ok(size.map(SqlValue::Bigint).unwrap_or(SqlValue::Null))
        }
        _ => Err(ExecutorError::UnsupportedExpression(
            "STORAGE_SIZE argument must be TEXT".to_string(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_storage_url_function() {
        let blob_id =
            SqlValue::Varchar(arcstr::ArcStr::from("550e8400-e29b-41d4-a716-446655440000"));
        let result = eval_storage_url(&[blob_id]).unwrap();

        match result {
            SqlValue::Varchar(url) => {
                assert!(url.starts_with("/storage/blobs/"));
                assert!(url.contains("550e8400"));
            }
            _ => panic!("Expected VARCHAR result"),
        }
    }

    #[test]
    fn test_storage_url_null() {
        let result = eval_storage_url(&[SqlValue::Null]).unwrap();
        assert_eq!(result, SqlValue::Null);
    }

    #[test]
    fn test_storage_url_wrong_arg_count() {
        let err = eval_storage_url(&[]).unwrap_err();
        match err {
            ExecutorError::UnsupportedExpression(msg) => {
                assert!(msg.contains("requires exactly 1 argument"));
            }
            _ => panic!("Expected UnsupportedExpression error"),
        }
    }

    /// Mock lookup that knows exactly one blob.
    struct OneBlob(BlobId, i64);

    impl BlobMetadataLookup for OneBlob {
        fn blob_size(&self, id: &BlobId) -> Option<i64> {
            (id == &self.0).then_some(self.1)
        }
    }

    fn text(s: &str) -> SqlValue {
        SqlValue::Varchar(arcstr::ArcStr::from(s))
    }

    #[test]
    fn test_storage_size_null() {
        let mock = OneBlob(BlobId::new(), 7);
        assert_eq!(eval_storage_size(&[SqlValue::Null], None).unwrap(), SqlValue::Null);
        assert_eq!(eval_storage_size(&[SqlValue::Null], Some(&mock)).unwrap(), SqlValue::Null);
    }

    #[test]
    fn test_storage_size_found() {
        let id = BlobId::new();
        let mock = OneBlob(id.clone(), 1234);
        let result = eval_storage_size(&[text(&id.to_string())], Some(&mock)).unwrap();
        assert_eq!(result, SqlValue::Bigint(1234));
        // Case and surrounding whitespace are normalized by UUID parsing.
        let upper = format!(" {} ", id.to_string().to_uppercase());
        assert_eq!(
            eval_storage_size(&[text(&upper)], Some(&mock)).unwrap(),
            SqlValue::Bigint(1234)
        );
    }

    #[test]
    fn test_storage_size_missing_blob_is_null() {
        let mock = OneBlob(BlobId::new(), 1234);
        let other = BlobId::new().to_string();
        assert_eq!(eval_storage_size(&[text(&other)], Some(&mock)).unwrap(), SqlValue::Null);
    }

    #[test]
    fn test_storage_size_invalid_id_is_null() {
        let mock = OneBlob(BlobId::new(), 1234);
        assert_eq!(eval_storage_size(&[text("not-a-uuid")], Some(&mock)).unwrap(), SqlValue::Null);
    }

    #[test]
    fn test_storage_size_no_lookup_is_null() {
        let id = BlobId::new().to_string();
        assert_eq!(eval_storage_size(&[text(&id)], None).unwrap(), SqlValue::Null);
    }

    #[test]
    fn test_storage_size_wrong_type_and_arity() {
        let mock = OneBlob(BlobId::new(), 1);
        match eval_storage_size(&[SqlValue::Integer(5)], Some(&mock)).unwrap_err() {
            ExecutorError::UnsupportedExpression(msg) => assert!(msg.contains("must be TEXT")),
            e => panic!("unexpected error: {e:?}"),
        }
        match eval_storage_size(&[], Some(&mock)).unwrap_err() {
            ExecutorError::UnsupportedExpression(msg) => {
                assert!(msg.contains("requires exactly 1 argument"))
            }
            e => panic!("unexpected error: {e:?}"),
        }
    }
}
