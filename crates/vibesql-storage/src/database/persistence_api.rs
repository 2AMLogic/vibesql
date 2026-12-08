// ============================================================================
// WAL Persistence API
// ============================================================================
//
// This module provides WAL (Write-Ahead Log) persistence methods for the
// Database struct. Enables durable storage through async persistence.

use super::Database;
use crate::{
    wal::{PersistenceEngine, WalIndexDefinition, WalIndexOwner, WalOp},
    StorageError,
};

impl Database {
    // ============================================================================
    // WAL Persistence Support
    // ============================================================================

    /// Enable WAL-based async persistence
    ///
    /// Creates a persistence engine that writes changes to a WAL file in the background.
    /// All subsequent DML and DDL operations will be logged to the WAL for durability.
    ///
    /// # Arguments
    /// * `engine` - A pre-configured PersistenceEngine instance
    ///
    /// # Example
    /// ```text
    /// use vibesql_storage::{Database, PersistenceEngine, PersistenceConfig};
    ///
    /// let mut db = Database::new();
    /// let engine = PersistenceEngine::new("/path/to/wal.log", PersistenceConfig::default())?;
    /// db.enable_persistence(engine);
    /// ```
    pub fn enable_persistence(&mut self, engine: PersistenceEngine) {
        self.persistence_engine = Some(std::sync::Arc::new(engine));
        // Tables pick up a WAL update hook bound to the new engine lazily, the
        // next time `get_table_mut` hands them out (#6892).
    }

    /// Check if WAL persistence is enabled
    pub fn persistence_enabled(&self) -> bool {
        self.persistence_engine.is_some()
    }

    /// Get persistence statistics (if enabled)
    pub fn persistence_stats(&self) -> Option<crate::wal::PersistenceStats> {
        self.persistence_engine.as_ref().map(|e| e.stats())
    }

    /// Get the next WAL log-sequence-number the engine will assign (if enabled).
    ///
    /// Returns `None` when persistence is not enabled. Used by the CLI to stamp
    /// a checkpoint at the current LSN so the WAL can be truncated up to it.
    pub fn persistence_next_lsn(&self) -> Option<crate::wal::Lsn> {
        self.persistence_engine.as_ref().map(|e| e.next_lsn())
    }

    /// Emit a WAL operation to the persistence engine (if enabled)
    ///
    /// This is a no-op if persistence is not enabled, providing zero overhead
    /// when WAL is disabled.
    pub(super) fn emit_wal_op(&self, op: WalOp) {
        if let Some(engine) = &self.persistence_engine {
            if let Err(e) = engine.send(op) {
                log::error!("Failed to emit WAL op: {}", e);
            }
        }
    }

    /// Get the next table ID and increment the counter
    pub(super) fn next_table_id(&mut self) -> u32 {
        let id = self.next_table_id;
        self.next_table_id += 1;
        id
    }

    /// Compute a table ID from table name using hash (for consistent mapping)
    ///
    /// This is used when we don't have a monotonic table ID assigned at creation time,
    /// such as for tables created before WAL was enabled.
    pub(super) fn table_name_to_id(&self, name: &str) -> u32 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        name.hash(&mut hasher);
        hasher.finish() as u32
    }

    /// Durability barrier for all WAL entries emitted so far.
    ///
    /// When persistence is enabled with a file-backed engine, this blocks
    /// until every entry emitted before the call has been written, flushed,
    /// and synced to stable storage (`File::sync_data`), and returns `Ok`
    /// only if that whole barrier succeeded (#6774). An append/flush/sync
    /// failure — including one from an earlier automatic batch — is returned
    /// as an error; once the WAL writer has failed, every later call fails
    /// too.
    ///
    /// Preconditions and limits:
    /// * With **no persistence engine** this is a no-op that returns `Ok(())`: nothing is made
    ///   durable. Callers that need durability must enable persistence first (see
    ///   [`Database::persistence_enabled`]).
    /// * In `Volatile` durability mode the engine discards entries, so there is nothing to sync.
    /// * An engine over an in-memory sink reports [`Database::persistence_provides_durable_sync`]
    ///   as `false`; its barrier is only a flush.
    /// * An error does not roll back in-memory state that was already applied (e.g. a transaction
    ///   committed before its commit-time sync).
    pub fn sync_persistence(&self) -> Result<(), StorageError> {
        if let Some(engine) = &self.persistence_engine {
            engine.sync()
        } else {
            Ok(())
        }
    }

    /// Write and flush all emitted WAL entries to the OS and wait, **without**
    /// a storage sync (#6774).
    ///
    /// Afterwards the entries are in the WAL file (they survive a process
    /// crash, not a power loss). Used before a checkpoint: the fsynced
    /// checkpoint then covers them, so a WAL fsync would be redundant. Errors
    /// (including sticky earlier writer failures) are returned. No-op without
    /// persistence.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn flush_persistence(&self) -> Result<(), StorageError> {
        match &self.persistence_engine {
            Some(engine) => engine.flush_wait(),
            None => Ok(()),
        }
    }

    /// Whether [`Database::sync_persistence`] reaches stable storage: `true`
    /// only for an enabled, file-backed persistence engine.
    pub fn persistence_provides_durable_sync(&self) -> bool {
        self.persistence_engine.as_ref().is_some_and(|e| e.provides_durable_sync())
    }

    /// Truncate the live WAL after a checkpoint at `checkpoint_lsn` (#6801).
    ///
    /// Routes the truncation through the persistence engine's writer thread
    /// so the running writer is redirected to the replacement WAL file and
    /// later commits keep reaching the current WAL pathname (a plain
    /// [`crate::wal::truncate_wal`] on the path would leave the engine
    /// appending to the old, unlinked inode). See
    /// [`crate::wal::PersistenceEngine::truncate_wal`] for the error contract.
    ///
    /// Returns `Ok(None)` when persistence is not enabled.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn truncate_persistence_wal(
        &self,
        checkpoint_lsn: crate::wal::Lsn,
        safety_buffer: Option<u64>,
    ) -> Result<Option<crate::wal::TruncateResult>, StorageError> {
        match &self.persistence_engine {
            Some(engine) => engine.truncate_wal(checkpoint_lsn, safety_buffer).map(Some),
            None => Ok(None),
        }
    }

    /// Emit a WAL delete entry for persistence
    ///
    /// Called by the DELETE executor before rows are removed.
    /// Captures old_values for recovery replay.
    pub fn emit_wal_delete(
        &self,
        table_name: &str,
        row_id: u64,
        old_values: Vec<vibesql_types::SqlValue>,
    ) {
        // Session-scoped tables (temp schemas, ATTACHed database schemas) are
        // never persisted to WAL (#6310).
        if !self.persistence_enabled() || self.is_temp_table(table_name) {
            return;
        }
        // Stable row identity (WAL format v8, #6893): every caller emits the
        // Delete while the row is still stored at `row_id`, so its effective
        // rowid can be read here. Replay locates the row by this rowid rather
        // than by the physical position, which compaction and checkpoints
        // (tombstones are not written) both renumber.
        let rowid = self.get_table(table_name).and_then(|t| t.effective_rowid_at(row_id as usize));
        self.emit_wal_op(WalOp::Delete {
            table_id: self.table_name_to_id(table_name),
            table_name: table_name.to_string(),
            row_id,
            old_values,
            rowid,
        });
    }

    /// Log a full image of `table_name` — its schema and every live row with
    /// its effective rowid — as a `WalOp::ReplaceTable` (WAL format v8,
    /// #6900).
    ///
    /// Called after a successful `ALTER TABLE`. ALTER rewrites rows and the
    /// schema directly (ADD COLUMN with a default fills every row, DROP
    /// COLUMN removes a value from every row, RENAME TO re-inserts the rows
    /// under the new name, RENAME COLUMN / constraint changes edit the
    /// schema) without going through any logged path, so without this op a
    /// crash before the next checkpoint lost the ALTER and every later row op
    /// on the table replayed against the old shape. Replay swaps the whole
    /// table for the image, which is deterministic regardless of which ALTER
    /// variant produced it. Temp / ATTACHed tables are never logged (#6310).
    pub fn emit_wal_replace_table(&self, table_name: &str) {
        if !self.persistence_enabled() || self.is_temp_table(table_name) {
            return;
        }
        let Some(table) = self.get_table(table_name) else {
            return;
        };
        let rows = table
            .scan_live()
            .map(|(pos, row)| crate::wal::WalTableRow {
                rowid: crate::table::effective_rowid(&table.schema, row, pos),
                values: row.values.to_vec(),
            })
            .collect();
        self.emit_wal_op(WalOp::ReplaceTable {
            table_id: self.table_name_to_id(table_name),
            table_name: table_name.to_string(),
            schema_data: super::table_api::serialize_table_schema(&table.schema),
            rows,
        });
    }

    /// Emit a WAL create index entry for persistence
    ///
    /// Called by the CREATE INDEX executor after index is created.
    pub fn emit_wal_create_index(
        &self,
        index_id: u32,
        index_name: &str,
        table_name: &str,
        column_indices: Vec<u32>,
        is_unique: bool,
    ) {
        // Indexes on session-scoped tables (temp schemas, ATTACHed database
        // schemas) are never persisted to WAL (#6310).
        if self.is_temp_table(table_name) {
            return;
        }
        self.emit_wal_op(WalOp::CreateIndex {
            index_id,
            index_name: index_name.to_string(),
            table_id: self.table_name_to_id(table_name),
            column_indices,
            is_unique,
            definition: None,
        });
    }

    /// Emit a WAL create index entry carrying the full index definition
    /// (WAL format v6+, issue #6741), so crash recovery can faithfully rebuild
    /// the index — key-part expressions, per-part collation/direction, the
    /// partial-index `WHERE` predicate, the owning schema and the verbatim
    /// `CREATE INDEX` text for `sqlite_master.sql`.
    ///
    /// Called by the B-tree CREATE INDEX executor after the index is created.
    /// `definition.qualified_table_name` is the schema-qualified table the
    /// index was built on. Indexes on session-scoped tables (temp schemas,
    /// ATTACHed database schemas) are never persisted to WAL (#6310).
    pub fn emit_wal_create_index_with_definition(
        &self,
        index_id: u32,
        index_name: &str,
        column_indices: Vec<u32>,
        is_unique: bool,
        definition: WalIndexDefinition,
    ) {
        if self.is_temp_table(&definition.qualified_table_name)
            || self.is_session_scoped_schema(&definition.schema)
        {
            return;
        }
        self.emit_wal_op(WalOp::CreateIndex {
            index_id,
            index_name: index_name.to_string(),
            table_id: self.table_name_to_id(&definition.qualified_table_name),
            column_indices,
            is_unique,
            definition: Some(definition),
        });
    }

    /// Emit a WAL drop index entry for persistence
    ///
    /// Called by the DROP INDEX executor before index is dropped. This thin
    /// form carries no owning schema, so recovery cannot tell which schema's
    /// index to drop and only logs it; prefer
    /// [`Database::emit_wal_drop_index_in_schema`] whenever the owning schema
    /// is known.
    pub fn emit_wal_drop_index(&self, index_id: u32, index_name: &str) {
        self.emit_wal_op(WalOp::DropIndex {
            index_id,
            index_name: index_name.to_string(),
            owner: None,
        });
    }

    /// Emit a WAL drop index entry naming the index's owning `schema` and
    /// stored `table_name` (WAL format v6+, issue #6741), so crash recovery
    /// drops exactly this index. Indexes in session-scoped schemas (temp,
    /// ATTACHed databases) are never persisted to WAL (#6310), so dropping one
    /// emits nothing — replaying it could otherwise drop a same-named index
    /// in `main`.
    pub fn emit_wal_drop_index_in_schema(
        &self,
        index_id: u32,
        index_name: &str,
        schema: &str,
        table_name: &str,
    ) {
        if self.is_session_scoped_schema(schema) {
            return;
        }
        self.emit_wal_op(WalOp::DropIndex {
            index_id,
            index_name: index_name.to_string(),
            owner: Some(WalIndexOwner {
                schema: schema.to_string(),
                table_name: table_name.to_string(),
            }),
        });
    }

    /// Whether `schema` is session-scoped (a temp schema or an ATTACHed
    /// database schema) and therefore never persisted to WAL (#6310).
    fn is_session_scoped_schema(&self, schema: &str) -> bool {
        vibesql_catalog::Catalog::is_temp_schema(schema) || self.catalog.is_attached_schema(schema)
    }

    // ============================================================================
    // AUTO_INCREMENT / LAST_INSERT_ROWID Support
    // ============================================================================

    /// Get the last auto-generated ID from an INSERT operation
    ///
    /// Returns the most recent value generated by AUTO_INCREMENT during an INSERT.
    /// This is used to implement LAST_INSERT_ROWID() and LAST_INSERT_ID() functions.
    ///
    /// Returns 0 if no auto-generated values have been produced yet.
    ///
    /// # Example
    /// ```text
    /// // Create table with AUTO_INCREMENT
    /// db.execute("CREATE TABLE users (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(100))")?;
    ///
    /// // Insert a row (ID is auto-generated)
    /// db.execute("INSERT INTO users (name) VALUES ('Alice')")?;
    ///
    /// // Get the generated ID
    /// let id = db.last_insert_rowid();
    /// assert_eq!(id, 1);
    /// ```
    pub fn last_insert_rowid(&self) -> i64 {
        self.last_insert_rowid
    }

    /// Set the last auto-generated ID
    ///
    /// This is called internally by the INSERT executor when a sequence value
    /// is generated for an AUTO_INCREMENT column.
    ///
    /// For multi-row inserts, this will be the ID of the *first* row inserted
    /// (following MySQL semantics for batch inserts).
    pub fn set_last_insert_rowid(&mut self, id: i64) {
        self.last_insert_rowid = id;
    }

    // ============================================================================
    // changes() Support (Row Modification Count)
    // ============================================================================

    /// Get the number of rows changed by the last INSERT/UPDATE/DELETE statement
    ///
    /// Returns the count of rows affected by the most recent DML operation.
    /// This is used to implement the SQLite changes() function.
    ///
    /// Returns 0 if no DML operations have been performed yet.
    ///
    /// # Example
    /// ```text
    /// // Insert multiple rows
    /// db.execute("INSERT INTO users (name) VALUES ('Alice'), ('Bob'), ('Carol')")?;
    ///
    /// // Get the number of rows inserted
    /// let changes = db.last_changes_count();
    /// assert_eq!(changes, 3);
    ///
    /// // Delete some rows
    /// db.execute("DELETE FROM users WHERE name = 'Alice'")?;
    /// assert_eq!(db.last_changes_count(), 1);
    /// ```
    pub fn last_changes_count(&self) -> usize {
        self.last_changes_count
    }

    /// Set the number of rows changed by the last DML statement
    ///
    /// This is called internally by INSERT, UPDATE, and DELETE executors
    /// after completing their operations.
    pub fn set_last_changes_count(&mut self, count: usize) {
        self.last_changes_count = count;
    }

    // ============================================================================
    // total_changes() Support (Cumulative Row Modification Count)
    // ============================================================================

    /// Get the total number of rows changed since the database connection was opened
    ///
    /// Returns the cumulative count of rows affected by all INSERT, UPDATE, and DELETE
    /// operations since the database was created. This is used to implement the
    /// SQLite total_changes() function.
    ///
    /// Returns 0 for a new database connection.
    ///
    /// # Example
    /// ```text
    /// // Insert rows
    /// db.execute("INSERT INTO users (name) VALUES ('Alice'), ('Bob')")?;
    /// assert_eq!(db.last_changes_count(), 2);  // Last operation: 2 rows
    ///
    /// // Delete a row
    /// db.execute("DELETE FROM users WHERE name = 'Alice'")?;
    /// assert_eq!(db.last_changes_count(), 1);  // Last operation: 1 row
    ///
    /// // Total changes accumulates
    /// assert_eq!(db.total_changes_count(), 3); // 2 + 1 = 3 rows total
    /// ```
    pub fn total_changes_count(&self) -> usize {
        self.total_changes_count
    }

    /// Increment the total changes count by the specified amount
    ///
    /// This is called internally by INSERT, UPDATE, and DELETE executors
    /// after completing their operations, in addition to set_last_changes_count().
    pub fn increment_total_changes_count(&mut self, count: usize) {
        self.total_changes_count += count;
    }

    // ============================================================================
    // sqlite_search_count Support (TCL Test Compatibility)
    // ============================================================================

    /// Get the current search count
    ///
    /// Returns the number of rows examined during query execution.
    /// This is used to implement sqlite_search_count() for TCL test compatibility.
    ///
    /// In SQLite, this tracks "MoveTo" and "Next" VDBE operations.
    /// In VibeSQL, this tracks rows read during table/index scans.
    ///
    /// # Example
    /// ```text
    /// // Reset before query
    /// db.reset_search_count();
    ///
    /// // Execute query...
    /// db.execute("SELECT * FROM users WHERE id = 1")?;
    ///
    /// // Get count of rows examined
    /// let count = db.search_count();
    /// ```
    pub fn search_count(&self) -> u64 {
        self.search_count.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Reset the search count to zero
    ///
    /// Call this before executing a query to measure how many rows
    /// were examined by that specific query.
    pub fn reset_search_count(&self) {
        self.search_count.store(0, std::sync::atomic::Ordering::Relaxed);
    }

    /// Increment the search count by a specified amount
    ///
    /// Called internally by the executor when rows are examined during
    /// table scans, index scans, or other row-reading operations.
    ///
    /// # Arguments
    /// * `count` - Number of rows examined (typically 1 for row-by-row, or batch size for columnar)
    pub fn increment_search_count(&self, count: u64) {
        self.search_count.fetch_add(count, std::sync::atomic::Ordering::Relaxed);
    }
}
