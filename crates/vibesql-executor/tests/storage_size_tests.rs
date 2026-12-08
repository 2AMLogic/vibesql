//! End-to-end tests for #6444: `STORAGE_SIZE(blob_id)` returns the real blob
//! size recorded by `BlobStorageService::store_metadata` (the `vibesql_storage`
//! system table) through the narrow `BlobMetadataLookup`, and NULL when the
//! blob is unknown or the expression is schema-attached.

use vibesql_ast::Statement;
use vibesql_executor::{CreateTableExecutor, InsertExecutor, SelectExecutor};
use vibesql_parser::Parser;
use vibesql_storage::{BlobId, BlobMetadata, BlobStorageService, Database};
use vibesql_types::SqlValue;

fn exec(db: &mut Database, sql: &str) -> Result<(), String> {
    match Parser::parse_sql(sql).map_err(|e| e.to_string())? {
        Statement::CreateTable(create) => {
            CreateTableExecutor::execute_with_source(&create, db, Some(sql))
                .map(|_| ())
                .map_err(|e| e.to_string())
        }
        Statement::Insert(ins) => {
            InsertExecutor::execute(db, &ins).map(|_| ()).map_err(|e| e.to_string())
        }
        other => panic!("unsupported statement in test: {other:?}"),
    }
}

fn query(db: &Database, sql: &str) -> Vec<Vec<SqlValue>> {
    let Statement::Select(select) = Parser::parse_sql(sql).expect("parse") else {
        panic!("expected SELECT");
    };
    let result = SelectExecutor::new(db)
        .execute_with_columns(&select)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.rows.into_iter().map(|r| r.values.to_vec()).collect()
}

/// Store metadata for a blob of `size` bytes the same way the server's upload
/// handler does, returning its id.
fn store_blob(db: &mut Database, size: i64) -> BlobId {
    let id = BlobId::new();
    BlobStorageService::new_default()
        .store_metadata(db, &BlobMetadata::new(id.clone(), size, "text/plain".to_string()))
        .expect("store_metadata");
    id
}

#[test]
fn storage_size_returns_recorded_size() {
    let mut db = Database::new();
    let id = store_blob(&mut db, 22);

    let rows = query(&db, &format!("SELECT STORAGE_SIZE('{id}')"));
    assert_eq!(rows, vec![vec![SqlValue::Bigint(22)]]);
}

#[test]
fn storage_size_unknown_blob_or_no_metadata_store_is_null() {
    // No vibesql_storage table at all (pure in-memory session, nothing stored).
    let mut db = Database::new();
    let probe = BlobId::new();
    assert_eq!(query(&db, &format!("SELECT STORAGE_SIZE('{probe}')")), vec![vec![SqlValue::Null]]);

    // Table exists, but not this id; and a non-UUID string.
    store_blob(&mut db, 10);
    assert_eq!(query(&db, &format!("SELECT STORAGE_SIZE('{probe}')")), vec![vec![SqlValue::Null]]);
    assert_eq!(query(&db, "SELECT STORAGE_SIZE('nope')"), vec![vec![SqlValue::Null]]);
    assert_eq!(query(&db, "SELECT STORAGE_SIZE(NULL)"), vec![vec![SqlValue::Null]]);
}

#[test]
fn storage_size_over_table_column_projection_and_where() {
    let mut db = Database::new();
    let small = store_blob(&mut db, 5);
    let big = store_blob(&mut db, 5000);
    let gone = BlobId::new();

    exec(&mut db, "CREATE TABLE files (name TEXT, blob_id TEXT)").unwrap();
    exec(
        &mut db,
        &format!(
            "INSERT INTO files VALUES ('a', '{small}'), ('b', '{big}'), ('c', '{gone}'), ('d', NULL)"
        ),
    )
    .unwrap();

    let rows = query(&db, "SELECT name, STORAGE_SIZE(blob_id) FROM files ORDER BY name");
    let sizes: Vec<SqlValue> = rows.into_iter().map(|r| r[1].clone()).collect();
    assert_eq!(
        sizes,
        vec![SqlValue::Bigint(5), SqlValue::Bigint(5000), SqlValue::Null, SqlValue::Null]
    );

    let rows = query(&db, "SELECT name FROM files WHERE STORAGE_SIZE(blob_id) > 100");
    assert_eq!(rows, vec![vec![SqlValue::Varchar("b".into())]]);

    // Joined (multi-table) evaluation path.
    exec(&mut db, "CREATE TABLE owners (name TEXT)").unwrap();
    exec(&mut db, "INSERT INTO owners VALUES ('a'), ('b')").unwrap();
    let rows = query(
        &db,
        "SELECT o.name, STORAGE_SIZE(f.blob_id) FROM owners o JOIN files f ON o.name = f.name \
         ORDER BY o.name",
    );
    let sizes: Vec<SqlValue> = rows.into_iter().map(|r| r[1].clone()).collect();
    assert_eq!(sizes, vec![SqlValue::Bigint(5), SqlValue::Bigint(5000)]);
}

/// Schema-attached expressions (here a CHECK constraint) are deliberately not
/// given the lookup, so they cannot depend on another table's contents:
/// STORAGE_SIZE evaluates to NULL there even for a known blob.
#[test]
fn storage_size_is_null_in_check_constraint() {
    let mut db = Database::new();
    let id = store_blob(&mut db, 42);
    exec(&mut db, "CREATE TABLE t (b TEXT CHECK (STORAGE_SIZE(b) IS NULL))").unwrap();
    exec(&mut db, &format!("INSERT INTO t VALUES ('{id}')"))
        .expect("CHECK sees NULL: no blob lookup in schema-attached context");
}
