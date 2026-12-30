// ============================================================================
// Database Debug and Utility Functions
// ============================================================================

use super::core::Database;
use crate::StorageError;

impl Database {
    // ============================================================================
    // Debug and Utilities
    // ============================================================================

    /// Get debug information about database state
    pub fn debug_info(&self) -> String {
        let mut output = String::new();
        output.push_str("=== Database Debug Info ===\n");
        output.push_str(&format!("Tables: {}\n", self.list_tables().len()));
        for table_name in self.list_tables() {
            if let Some(table) = self.get_table(&table_name) {
                output.push_str(&format!(
                    "  - {} ({} rows, {} columns)\n",
                    table_name,
                    table.row_count(),
                    table.schema.column_count()
                ));
            }
        }
        output
    }

    /// Dump all table contents in readable format
    pub fn dump_tables(&self) -> String {
        let mut output = String::new();
        for table_name in self.list_tables() {
            if let Ok(dump) = self.dump_table(&table_name) {
                output.push_str(&dump);
                output.push('\n');
            }
        }
        output
    }

    /// Dump a specific table's contents
    pub fn dump_table(&self, name: &str) -> Result<String, StorageError> {
        let table =
            self.get_table(name).ok_or_else(|| StorageError::TableNotFound(name.to_string()))?;

        let mut output = String::new();
        output.push_str(&format!("=== Table: {} ===\n", name));

        let col_names: Vec<String> = table.schema.columns.iter().map(|c| c.name.clone()).collect();
        output.push_str(&format!("{}\n", col_names.join(" | ")));
        output.push_str(&format!("{}\n", "-".repeat(col_names.join(" | ").len())));

        for row in table.scan() {
            let values: Vec<String> = row.values.iter().map(|v| format!("{}", v)).collect();
            output.push_str(&format!("{}\n", values.join(" | ")));
        }

        output.push_str(&format!("({} rows)\n", table.row_count()));
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use vibesql_catalog::{ColumnSchema, TableSchema};
    use vibesql_types::{DataType, SqlValue};

    use super::*;
    use crate::Row;

    fn database_with_users() -> Database {
        let mut db = Database::new();
        let schema = TableSchema::new(
            "users".into(),
            vec![
                ColumnSchema::new("id".into(), DataType::Integer, false),
                ColumnSchema::new("name".into(), DataType::Varchar { max_length: Some(100) }, true),
            ],
        );
        db.create_table(schema).unwrap();
        for (id, name) in [(1, "Alice"), (2, "Bob")] {
            let row = Row::new(vec![SqlValue::Integer(id), SqlValue::Varchar(name.into())]);
            db.insert_row("users", row).unwrap();
        }
        db
    }

    #[test]
    fn test_debug_info() {
        let info = database_with_users().debug_info();
        assert!(info.contains("Database Debug Info"));
        assert!(info.contains("Tables: 1"));
        assert!(info.contains("users (2 rows, 2 columns)"));
    }

    #[test]
    fn test_dump_table() {
        let dump = database_with_users().dump_table("users").unwrap();
        for line in ["=== Table: users ===", "id | name", "1 | Alice", "2 | Bob", "(2 rows)"] {
            assert!(dump.lines().any(|actual| actual == line), "missing {line:?} in {dump}");
        }
    }

    #[test]
    fn test_dump_table_not_found() {
        let err = Database::new().dump_table("missing").unwrap_err();
        assert!(matches!(err, StorageError::TableNotFound(name) if name == "missing"));
    }

    #[test]
    fn test_dump_tables() {
        let mut db = database_with_users();
        db.create_table(TableSchema::new(
            "orders".into(),
            vec![ColumnSchema::new("id".into(), DataType::Integer, false)],
        ))
        .unwrap();
        db.insert_row("orders", Row::new(vec![SqlValue::Integer(100)])).unwrap();

        let dump = db.dump_tables();
        for table in ["users", "orders"] {
            assert!(dump.contains(&db.dump_table(table).unwrap()));
        }
    }
}
