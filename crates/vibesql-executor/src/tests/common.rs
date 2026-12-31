//! Common test utilities for executor src tests

use vibesql_catalog::{ColumnSchema, TableSchema};
use vibesql_storage::Database;
use vibesql_types::DataType;

/// Sets up a simple users test table with just id and name columns.
/// This table is used across transaction and procedure test files.
#[allow(dead_code)] // Test helper - available for all test modules
pub fn setup_users_table(db: &mut Database) {
    // CREATE TABLE users (id INTEGER NOT NULL, name VARCHAR(50))
    let schema = TableSchema::new(
        "users".to_string(),
        vec![
            ColumnSchema::new("id".to_string(), DataType::Integer, false),
            ColumnSchema::new("name".to_string(), DataType::Varchar { max_length: Some(50) }, true),
        ],
    );
    db.create_table(schema).unwrap();
}
