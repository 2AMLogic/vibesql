//! Database registry for shared database instances across connections.
//!
//! This module provides a registry that maps database names to shared database
//! instances, allowing multiple connections to the same database to share data.
//!
//! In durable standalone mode ([`DatabaseRegistry::with_persistence`], #6773)
//! every database is opened from `[storage] data_dir` (recovered from its
//! checkpoint + WAL) on first use instead of being created empty in memory.
//! Opening can fail — an invalid or disallowed name, a locked or unreadable
//! database — so [`DatabaseRegistry::get_or_create`] returns a `Result`: a
//! durable server never silently serves a volatile database.

use std::{collections::HashMap, sync::Arc};

use tokio::sync::RwLock;
// Re-export SharedDatabase from executor for backwards compatibility
pub use vibesql_executor::SharedDatabase;
use vibesql_storage::Database;

use crate::persistence::PersistentStore;

/// Type alias for the raw Arc<RwLock<Database>> type.
/// This maintains backwards compatibility with code that expects this type.
pub type SharedDatabaseArc = Arc<RwLock<Database>>;

/// Why the registry could not provide a database.
#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    /// The name is not valid for, or not served by, this durable server.
    #[error("{0}")]
    InvalidName(String),
    /// Opening / recovering the database from disk failed.
    #[error("cannot open database {name:?}: {message}")]
    Open { name: String, message: String },
}

/// Registry managing shared database instances.
///
/// When a connection requests a database by name, the registry either returns
/// an existing shared instance or creates a new one. This ensures all connections
/// to the same database name share the same data.
#[derive(Clone)]
pub struct DatabaseRegistry {
    databases: Arc<RwLock<HashMap<String, SharedDatabase>>>,
    /// `Some` in durable standalone mode: databases are file-backed.
    persistence: Option<Arc<PersistentStore>>,
}

impl DatabaseRegistry {
    /// Create a new empty, in-memory database registry.
    pub fn new() -> Self {
        Self { databases: Arc::new(RwLock::new(HashMap::new())), persistence: None }
    }

    /// Create a registry whose databases are durable, file-backed databases
    /// under `store`'s data directory (#6773).
    pub fn with_persistence(store: Arc<PersistentStore>) -> Self {
        Self { databases: Arc::new(RwLock::new(HashMap::new())), persistence: Some(store) }
    }

    /// The durable store, when this registry is file-backed.
    pub fn persistence(&self) -> Option<&Arc<PersistentStore>> {
        self.persistence.as_ref()
    }

    /// Get or create a shared database instance for the given name.
    ///
    /// If a database with the given name already exists, returns a clone of
    /// its shared handle. Otherwise creates it: empty and in memory for an
    /// in-memory registry (never fails), or recovered from disk for a durable
    /// registry (fails for an invalid/disallowed name or an open error).
    pub async fn get_or_create(&self, name: &str) -> Result<SharedDatabase, RegistryError> {
        self.get_or_create_with(name, |_| ()).await.map(|(db, _)| db)
    }

    /// Like [`DatabaseRegistry::get_or_create`], running `prepare` on the
    /// database before it is shared when (and only when) this call creates
    /// it; its result is returned as `Some`.
    pub async fn get_or_create_with<T>(
        &self,
        name: &str,
        prepare: impl FnOnce(&mut Database) -> T,
    ) -> Result<(SharedDatabase, Option<T>), RegistryError> {
        // First try read lock to check if database exists
        {
            let databases = self.databases.read().await;
            if let Some(db) = databases.get(name) {
                return Ok((db.clone(), None));
            }
        }

        // Need to create - acquire write lock. Held across a durable open so
        // two requests for the same new name never open its files twice.
        let mut databases = self.databases.write().await;

        // Double-check after acquiring write lock (another task may have created it)
        if let Some(db) = databases.get(name) {
            return Ok((db.clone(), None));
        }

        let (db, prepared) = match &self.persistence {
            None => {
                let mut database = Database::new();
                let prepared = prepare(&mut database);
                (SharedDatabase::new(database), prepared)
            }
            Some(store) => {
                store.check_name(name).map_err(|e| RegistryError::InvalidName(e.to_string()))?;
                let open_store = Arc::clone(store);
                let open_name = name.to_string();
                let (mut database, files) =
                    tokio::task::spawn_blocking(move || open_store.open_database(&open_name))
                        .await
                        .map_err(|e| RegistryError::Open {
                            name: name.to_string(),
                            message: e.to_string(),
                        })?
                        .map_err(|e| RegistryError::Open {
                            name: name.to_string(),
                            message: format!("{e:#}"),
                        })?;
                let prepared = prepare(&mut database);
                let db = SharedDatabase::new(database);
                store.track(name, db.clone(), files).await;
                (db, prepared)
            }
        };
        databases.insert(name.to_string(), db.clone());
        Ok((db, Some(prepared)))
    }

    /// Get or create a shared database instance and return the raw Arc type.
    ///
    /// This is provided for backwards compatibility with code that expects
    /// the raw `Arc<RwLock<Database>>` type.
    pub async fn get_or_create_arc(&self, name: &str) -> Result<SharedDatabaseArc, RegistryError> {
        Ok(self.get_or_create(name).await?.into_inner())
    }

    /// Get a shared database instance if it exists.
    ///
    /// Returns None if no database with the given name exists.
    #[allow(dead_code)]
    pub async fn get(&self, name: &str) -> Option<SharedDatabase> {
        let databases = self.databases.read().await;
        databases.get(name).cloned()
    }

    /// List all database names in the registry.
    #[allow(dead_code)]
    pub async fn list_databases(&self) -> Vec<String> {
        let databases = self.databases.read().await;
        databases.keys().cloned().collect()
    }

    /// Get the number of databases in the registry.
    #[allow(dead_code)]
    pub async fn database_count(&self) -> usize {
        let databases = self.databases.read().await;
        databases.len()
    }

    /// Register a pre-built (in-memory) database instance.
    ///
    /// This is useful for benchmarks where the database is pre-loaded with data
    /// before starting the server. Not for durable registries: a registered
    /// database is not file-backed, so durable startup goes through
    /// [`DatabaseRegistry::get_or_create_with`] instead.
    pub async fn register_database(&self, name: &str, db: Database) {
        debug_assert!(
            self.persistence.is_none(),
            "register_database would add a volatile database to a durable registry"
        );
        let mut databases = self.databases.write().await;
        databases.insert(name.to_string(), SharedDatabase::new(db));
    }
}

impl Default for DatabaseRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_get_or_create_new_database() {
        let registry = DatabaseRegistry::new();

        let db1 = registry.get_or_create("testdb").await.unwrap();
        assert_eq!(registry.database_count().await, 1);

        // Same name should return the same database
        let db2 = registry.get_or_create("testdb").await.unwrap();
        assert_eq!(registry.database_count().await, 1);

        // Verify they point to the same database
        assert!(Arc::ptr_eq(db1.as_arc(), db2.as_arc()));
    }

    #[tokio::test]
    async fn test_different_databases() {
        let registry = DatabaseRegistry::new();

        let db1 = registry.get_or_create("db1").await.unwrap();
        let db2 = registry.get_or_create("db2").await.unwrap();

        assert_eq!(registry.database_count().await, 2);
        assert!(!Arc::ptr_eq(db1.as_arc(), db2.as_arc()));
    }

    #[tokio::test]
    async fn test_shared_data_across_connections() {
        let registry = DatabaseRegistry::new();

        // Simulate two connections to the same database
        let db1 = registry.get_or_create("shared").await.unwrap();
        let db2 = registry.get_or_create("shared").await.unwrap();

        // Create a table through first "connection"
        {
            let mut db = db1.write().await;
            let schema = vibesql_catalog::TableSchema::new(
                "users".to_string(),
                vec![vibesql_catalog::ColumnSchema::new(
                    "id".to_string(),
                    vibesql_types::DataType::Integer,
                    true,
                )],
            );
            db.create_table(schema).unwrap();
        }

        // Should be visible through second "connection"
        {
            let db = db2.read().await;
            assert!(db.get_table("users").is_some());
        }
    }

    #[tokio::test]
    async fn test_list_databases() {
        let registry = DatabaseRegistry::new();

        registry.get_or_create("alpha").await.unwrap();
        registry.get_or_create("beta").await.unwrap();
        registry.get_or_create("gamma").await.unwrap();

        let names = registry.list_databases().await;
        assert_eq!(names.len(), 3);
        assert!(names.contains(&"alpha".to_string()));
        assert!(names.contains(&"beta".to_string()));
        assert!(names.contains(&"gamma".to_string()));
    }

    #[tokio::test]
    async fn test_concurrent_query_on_shared_db() {
        let registry = DatabaseRegistry::new();
        let db = registry.get_or_create("testdb").await.unwrap();

        // Setup: create table and insert data
        {
            let mut guard = db.write().await;
            let schema = vibesql_catalog::TableSchema::new(
                "users".to_string(),
                vec![
                    vibesql_catalog::ColumnSchema::new(
                        "id".to_string(),
                        vibesql_types::DataType::Integer,
                        false,
                    ),
                    vibesql_catalog::ColumnSchema::new(
                        "name".to_string(),
                        vibesql_types::DataType::Varchar { max_length: Some(100) },
                        true,
                    ),
                ],
            );
            guard.create_table(schema).unwrap();

            guard
                .insert_row(
                    "users",
                    vibesql_storage::Row::new(vec![
                        vibesql_types::SqlValue::Integer(1),
                        vibesql_types::SqlValue::Varchar(arcstr::ArcStr::from("Alice")),
                    ]),
                )
                .unwrap();
        }

        // Test concurrent reads using the query method
        let result = db.query("SELECT * FROM users").await.unwrap();
        assert_eq!(result.rows.len(), 1);
    }
}
