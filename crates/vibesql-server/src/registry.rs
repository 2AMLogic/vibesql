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

use tokio::sync::{OnceCell, RwLock};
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
    /// Per-name in-flight creation slots. Creating (in durable mode:
    /// recovering) a database happens in its slot, never under the
    /// `databases` lock, so a slow recovery blocks only requests for that
    /// same name.
    opening: Arc<std::sync::Mutex<HashMap<String, Arc<OnceCell<SharedDatabase>>>>>,
    /// `Some` in durable standalone mode: databases are file-backed.
    persistence: Option<Arc<PersistentStore>>,
    /// Busy timeout given to the single-writer gate of every database this
    /// registry creates or registers (`[server] busy_timeout_ms`, #6910).
    busy_timeout_ms: u64,
}

impl DatabaseRegistry {
    /// Create a new empty, in-memory database registry.
    pub fn new() -> Self {
        Self::build(None)
    }

    /// Create a registry whose databases are durable, file-backed databases
    /// under `store`'s data directory (#6773).
    pub fn with_persistence(store: Arc<PersistentStore>) -> Self {
        Self::build(Some(store))
    }

    fn build(persistence: Option<Arc<PersistentStore>>) -> Self {
        Self {
            databases: Arc::new(RwLock::new(HashMap::new())),
            opening: Arc::default(),
            persistence,
            busy_timeout_ms: vibesql_executor::DEFAULT_BUSY_TIMEOUT_MS,
        }
    }

    /// Set the single-writer busy timeout (#6910) of the databases this
    /// registry creates or registers from now on.
    pub fn with_busy_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.busy_timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
        self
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
    ///
    /// Concurrency (#6773 review): the registry-wide lock is held only for map
    /// lookups and inserts, never across a (possibly slow) durable recovery.
    /// Concurrent requests for the same new name share one in-flight slot;
    /// requests for other names are unaffected. The creation runs on a
    /// detached task, so a requester that is cancelled (e.g. an HTTP client
    /// that gave up) does not abandon it: it completes, registers the
    /// database, and keeps its file lock *owned by the registry* — the next
    /// request finds it instead of failing with "locked by another process".
    pub async fn get_or_create_with<T, F>(
        &self,
        name: &str,
        prepare: F,
    ) -> Result<(SharedDatabase, Option<T>), RegistryError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Database) -> T + Send + 'static,
    {
        if let Some(db) = self.databases.read().await.get(name) {
            return Ok((db.clone(), None));
        }
        if let Some(store) = &self.persistence {
            store.check_name(name).map_err(|e| RegistryError::InvalidName(e.to_string()))?;
        }

        let slot = Arc::clone(
            self.opening
                .lock()
                .expect("registry slots poisoned")
                .entry(name.to_string())
                .or_default(),
        );
        let registry = self.clone();
        let owned_name = name.to_string();
        let task = tokio::spawn(async move {
            let mut prepared = None;
            let db = slot
                .get_or_try_init(|| async {
                    let db =
                        registry.create(&owned_name, |db| prepared = Some(prepare(db))).await?;
                    registry.databases.write().await.insert(owned_name.clone(), db.clone());
                    Ok::<_, RegistryError>(db)
                })
                .await?
                .clone();
            Ok((db, prepared))
        });
        task.await.map_err(|e| RegistryError::Open {
            name: name.to_string(),
            message: format!("database creation task failed: {e}"),
        })?
    }

    /// Create database `name` (in durable mode: lock and recover it).
    async fn create(
        &self,
        name: &str,
        prepare: impl FnOnce(&mut Database),
    ) -> Result<SharedDatabase, RegistryError> {
        let Some(store) = &self.persistence else {
            let mut database = Database::new();
            prepare(&mut database);
            return Ok(self.share(database));
        };
        let open_store = Arc::clone(store);
        let open_name = name.to_string();
        let open_error = |message: String| RegistryError::Open { name: name.to_string(), message };
        let (mut database, files) =
            tokio::task::spawn_blocking(move || open_store.open_database(&open_name))
                .await
                .map_err(|e| open_error(e.to_string()))?
                .map_err(|e| open_error(format!("{e:#}")))?;
        prepare(&mut database);
        let db = self.share(database);
        store.track(name, db.clone(), files).await;
        Ok(db)
    }

    /// Wrap a database for sharing, with this registry's busy timeout.
    fn share(&self, database: Database) -> SharedDatabase {
        let db = SharedDatabase::new(database);
        db.writer_gate().set_busy_timeout_ms(self.busy_timeout_ms);
        db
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
        let shared = self.share(db);
        let mut databases = self.databases.write().await;
        databases.insert(name.to_string(), shared);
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

    fn durable_registry(dir: &std::path::Path) -> DatabaseRegistry {
        let config = crate::config::StorageConfig {
            data_dir: Some(dir.to_path_buf()),
            ..Default::default()
        };
        DatabaseRegistry::with_persistence(
            crate::persistence::PersistentStore::new(&config).unwrap(),
        )
    }

    /// Concurrent first requests for one durable name share a single open
    /// (a second open would fail on the file lock).
    #[tokio::test(flavor = "multi_thread")]
    async fn test_concurrent_durable_opens_share_one_instance() {
        let dir = tempfile::TempDir::new().unwrap();
        let registry = durable_registry(dir.path());
        let opens: Vec<_> = (0..8)
            .map(|_| {
                let registry = registry.clone();
                tokio::spawn(async move { registry.get_or_create("app").await.unwrap() })
            })
            .collect();
        let mut dbs = Vec::new();
        for open in opens {
            dbs.push(open.await.unwrap());
        }
        assert!(dbs.iter().all(|db| Arc::ptr_eq(db.as_arc(), dbs[0].as_arc())));
    }

    /// A requester cancelled mid-open must not strand the open (and its file
    /// lock): the next request gets the database, not "locked".
    #[tokio::test(flavor = "multi_thread")]
    async fn test_cancelled_open_does_not_strand_database() {
        let dir = tempfile::TempDir::new().unwrap();
        let registry = durable_registry(dir.path());
        for _ in 0..20 {
            let r = registry.clone();
            let requester = tokio::spawn(async move { r.get_or_create("app").await });
            tokio::task::yield_now().await;
            requester.abort();
            let _ = requester.await;
        }
        registry.get_or_create("app").await.expect("must not be locked by a stranded open");
        assert!(registry.get_or_create("Bad").await.is_err());
    }

    /// A slow open of one name does not block requests for another: the
    /// registry lock is not held across the open.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_open_in_flight_does_not_block_other_names() {
        let registry = DatabaseRegistry::new();
        registry.get_or_create("ready").await.unwrap();
        let slow = {
            let registry = registry.clone();
            tokio::spawn(async move {
                registry
                    .get_or_create_with("slow", |_| {
                        std::thread::sleep(std::time::Duration::from_millis(500))
                    })
                    .await
                    .unwrap()
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let started = std::time::Instant::now();
        registry.get_or_create("ready").await.unwrap();
        registry.get_or_create("other").await.unwrap();
        assert!(started.elapsed() < std::time::Duration::from_millis(300));
        slow.await.unwrap();
    }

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
