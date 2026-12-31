// ============================================================================
// WAL Persistence API
// ============================================================================
//
// This module provides WAL (Write-Ahead Log) persistence methods for the
// Database struct. Enables durable storage through async persistence.

use vibesql_catalog::TriggerDefinition;

use super::{
    indexes::{IndexData, IndexMetadata},
    Database,
};
use crate::{
    persistence::binary::catalog::{decode_trigger_image, encode_trigger_image},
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

    /// A shared handle to the persistence engine, if enabled.
    ///
    /// Lets a multi-threaded owner (the durable standalone server, #6773) run
    /// a durability barrier ([`crate::wal::PersistenceEngine::sync`] /
    /// [`crate::wal::PersistenceEngine::flush_wait`]) *after* releasing its
    /// lock on the database: a barrier covers every entry sent before it, and
    /// entries are sent while the mutation holds the lock, so waiting for the
    /// I/O outside the lock is still ordered after the caller's own writes.
    pub fn persistence_engine_handle(&self) -> Option<std::sync::Arc<PersistenceEngine>> {
        self.persistence_engine.clone()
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
    ///
    /// Errors (and logs nothing) when the image cannot be logged: it is larger
    /// than a WAL entry can be ([`crate::wal::writer::MAX_WAL_ENTRY_SIZE`]) or
    /// its schema cannot be encoded. The ALTER executor then fails the
    /// statement and rolls the in-memory change back (#6912).
    pub fn emit_wal_replace_table(&self, table_name: &str) -> Result<(), StorageError> {
        self.emit_wal_table_image(table_name, true, self.wal_image_size_limit)
    }

    /// Lower the size limit on ALTER table images, so tests can reach the
    /// "image too large to log" paths without a 4 GiB table.
    #[doc(hidden)]
    pub fn set_wal_image_size_limit_for_testing(&mut self, bytes: usize) {
        self.wal_image_size_limit = bytes;
    }

    /// Check, before an ALTER mutates anything, that `table_name`'s current
    /// image fits in one WAL entry, so an ALTER whose image could never be
    /// logged fails up front instead of after changing the table.
    pub fn check_wal_table_image_fits(&self, table_name: &str) -> Result<(), StorageError> {
        match self.wal_table_image_entry_len(table_name)? {
            Some(len) => checked_wal_entry_len(len, self.wal_image_size_limit),
            None => Ok(()),
        }
    }

    /// Serialized WAL entry size of `table_name`'s full image, computed
    /// without materializing a copy of its rows (`None`: not logged).
    pub(crate) fn wal_table_image_entry_len(
        &self,
        table_name: &str,
    ) -> Result<Option<usize>, StorageError> {
        let Some(op) = self.build_wal_table_image(table_name, false)? else {
            return Ok(None);
        };
        let mut counter = crate::wal::writer::ByteCounter::default();
        op.serialize(&mut counter)?;
        if let Some(table) = self.get_table(table_name) {
            for (_, row) in table.scan_live() {
                counter.0 += 8; // rowid
                crate::wal::entry::write_sql_values(&mut counter, &row.values)?;
            }
        }
        // Entry header (lsn + timestamp) and the image's row count.
        Ok(Some(counter.0 + 16 + 8))
    }

    /// Log a schema-only image of `table_name` (its rows are unchanged).
    ///
    /// Called for each FK child table whose `REFERENCES` clause a parent
    /// `RENAME TO` / `RENAME COLUMN` rewrote, in the same transaction as the
    /// parent's own image, so recovery does not restore a child that still
    /// references the old parent name ("foreign key mismatch").
    ///
    /// Held to the same size limit as the parent's image, and errors the same
    /// way: a child image that cannot be logged must fail the parent's ALTER.
    pub fn emit_wal_replace_table_schema(&self, table_name: &str) -> Result<(), StorageError> {
        self.emit_wal_table_image(table_name, false, self.wal_image_size_limit)
    }

    /// Log `table_name`'s image, refusing one larger than `max_entry_size`.
    pub(crate) fn emit_wal_table_image(
        &self,
        table_name: &str,
        with_rows: bool,
        max_entry_size: usize,
    ) -> Result<(), StorageError> {
        if let Some(op) = self.build_wal_table_image(table_name, with_rows)? {
            wal_op_fits(&op, max_entry_size)?;
            self.emit_wal_op(op);
        }
        Ok(())
    }

    /// Build the `ReplaceTable` op for `table_name`, or `None` when the table
    /// is not logged (no persistence, temp / ATTACHed table, no such table).
    pub(crate) fn build_wal_table_image(
        &self,
        table_name: &str,
        with_rows: bool,
    ) -> Result<Option<WalOp>, StorageError> {
        if !self.persistence_enabled() || self.is_temp_table(table_name) {
            return Ok(None);
        }
        let Some(table) = self.get_table(table_name) else {
            return Ok(None);
        };
        let mut schema_data = Vec::new();
        crate::persistence::binary::schema_record::write_table_schema_record(
            &mut schema_data,
            &table.schema,
        )?;
        let rows = with_rows.then(|| {
            table
                .scan_live()
                .map(|(pos, row)| crate::wal::WalTableRow {
                    rowid: crate::table::effective_rowid(&table.schema, row, pos),
                    values: row.values.to_vec(),
                })
                .collect()
        });
        Ok(Some(WalOp::ReplaceTable {
            table_id: self.table_name_to_id(table_name),
            table_name: table_name.to_string(),
            schema_data,
            indexes: self.wal_index_images_for_table(table_name),
            rows,
        }))
    }

    /// Every index definition of `table_name` (B-tree, spatial, IVFFlat,
    /// HNSW) as the live engine holds it after the ALTER.
    fn wal_index_images_for_table(&self, table_name: &str) -> Vec<crate::wal::WalIndexImage> {
        let mut images = Vec::new();
        for meta in self.persistable_btree_indexes() {
            if !meta.matches_table(table_name) {
                continue;
            }
            let catalog_meta = self.index_catalog_entry(meta);
            let bare_table =
                meta.table_name.rsplit_once('.').map_or(meta.table_name.as_str(), |(_, t)| t);
            let qualified = format!("{}.{}", meta.schema, bare_table);
            images.push(crate::wal::WalIndexImage {
                index_name: meta.index_name.clone(),
                is_unique: meta.unique,
                definition: WalIndexDefinition {
                    table_name: meta.table_name.clone(),
                    qualified_table_name: qualified,
                    schema: meta.schema.clone(),
                    columns: meta.columns.clone(),
                    where_clause: catalog_meta.and_then(|m| m.where_clause.as_deref().cloned()),
                    sql_source: catalog_meta.and_then(|m| m.sql_source.clone()),
                    kind: crate::wal::WalIndexKind::BTree,
                },
            });
        }

        // Spatial / vector indexes: catalog definitions (their bodies are
        // rebuilt from the rows after replay, like a replayed CREATE INDEX).
        let (table_schema, bare_table) = match table_name.split_once('.') {
            Some((s, t)) => (s.to_string(), t),
            None => (self.catalog.get_current_schema().to_string(), table_name),
        };
        let ast_metric = crate::wal::recovery::ast_metric;
        for meta in self.catalog.get_schema_indexes(&table_schema) {
            let meta_table =
                meta.table_name.rsplit_once('.').map_or(meta.table_name.as_str(), |(_, t)| t);
            if !meta_table.eq_ignore_ascii_case(bare_table) {
                continue;
            }
            let kind = match &meta.index_type {
                vibesql_catalog::IndexType::RTree => crate::wal::WalIndexKind::Spatial,
                vibesql_catalog::IndexType::IVFFlat { metric, lists } => {
                    crate::wal::WalIndexKind::IVFFlat { metric: ast_metric(metric), lists: *lists }
                }
                vibesql_catalog::IndexType::Hnsw { metric, m, ef_construction } => {
                    crate::wal::WalIndexKind::Hnsw {
                        metric: ast_metric(metric),
                        m: *m,
                        ef_construction: *ef_construction,
                    }
                }
                _ => continue,
            };
            let [column] = meta.columns.as_slice() else { continue };
            let Some(column_name) = column.column_name() else { continue };
            images.push(crate::wal::WalIndexImage {
                index_name: meta.name.clone(),
                is_unique: false,
                definition: WalIndexDefinition {
                    table_name: meta.table_name.clone(),
                    qualified_table_name: format!("{}.{}", table_schema, bare_table),
                    schema: meta.schema.clone(),
                    columns: vec![vibesql_ast::IndexColumn::new_column(
                        column_name.to_string(),
                        vibesql_ast::OrderDirection::Asc,
                    )],
                    where_clause: None,
                    sql_source: meta.sql_source.clone(),
                    kind,
                },
            });
        }
        images
    }

    /// Whether triggers in `schema` are session-scoped (temp, or an ATTACHed
    /// database, #6310) and so never written to a checkpoint or the WAL.
    pub(crate) fn is_session_trigger_schema(&self, schema: Option<&str>) -> bool {
        schema.is_some_and(|s| {
            s.eq_ignore_ascii_case(vibesql_catalog::TEMP_SCHEMA)
                || self.catalog.is_attached_schema(s)
        })
    }

    /// The `PutTrigger` op for `trigger`, or `None` when it is not logged.
    /// Errors when the definition could not be read back by recovery.
    fn build_wal_put_trigger(
        &self,
        trigger: &TriggerDefinition,
    ) -> Result<Option<WalOp>, StorageError> {
        if !self.persistence_enabled() || self.is_session_trigger_schema(trigger.schema.as_deref())
        {
            return Ok(None);
        }
        let definition_data = encode_trigger_image(trigger)?;
        // Refuse a predicate recovery would read back differently (possible
        // only without verbatim SQL text): it could silently stop firing.
        if decode_trigger_image(&definition_data)?.when_condition != trigger.when_condition {
            return Err(StorageError::NotImplemented(format!(
                "trigger {}: WHEN condition cannot be preserved for crash recovery",
                trigger.name
            )));
        }
        let op = WalOp::PutTrigger { definition_data };
        wal_op_fits(&op, crate::wal::writer::MAX_WAL_ENTRY_SIZE)?;
        Ok(Some(op))
    }

    /// Check, before `CREATE TRIGGER` mutates anything, that `trigger` can be
    /// logged for crash recovery.
    pub fn check_wal_trigger(&self, trigger: &TriggerDefinition) -> Result<(), StorageError> {
        self.build_wal_put_trigger(trigger).map(|_| ())
    }

    /// Log the creation or replacement of `trigger` (WAL format v9, #6914).
    pub fn emit_wal_put_trigger(&self, trigger: &TriggerDefinition) {
        match self.build_wal_put_trigger(trigger) {
            Ok(Some(op)) => self.emit_wal_op(op),
            Ok(None) => {}
            // Loud, non-log-level surfacing: the CLI installs no `log` backend.
            Err(e) => eprintln!(
                "warning: trigger '{}' cannot be logged for crash recovery: {}",
                trigger.name, e
            ),
        }
    }

    /// Log the drop of a trigger (WAL format v9, #6914).
    pub fn emit_wal_drop_trigger(&self, schema: Option<&str>, name: &str) {
        if !self.is_session_trigger_schema(schema) {
            self.emit_wal_op(WalOp::DropTrigger {
                schema: schema.map(str::to_string),
                name: name.to_string(),
            });
        }
    }

    /// The persistent trigger definitions in creation order, to hand to
    /// [`Database::emit_wal_trigger_changes`] after an `ALTER TABLE`. Empty
    /// without persistence.
    pub fn wal_trigger_snapshot(&self) -> Vec<TriggerDefinition> {
        if !self.persistence_enabled() {
            return Vec::new();
        }
        let mut triggers: Vec<TriggerDefinition> = self
            .catalog
            .iter_triggers()
            .filter(|t| !self.is_session_trigger_schema(t.schema.as_deref()))
            .cloned()
            .collect();
        triggers.sort_by_key(|t| {
            let schema = t.schema.as_deref().unwrap_or(vibesql_catalog::DEFAULT_SCHEMA);
            self.catalog.creation_seq(schema, &t.name).unwrap_or(u64::MAX)
        });
        triggers
    }

    /// Log every persistent trigger that differs from the `before` snapshot.
    ///
    /// Preserve creation order so replay keeps the relative firing order.
    pub fn emit_wal_trigger_changes(&self, before: &[TriggerDefinition]) {
        for trigger in self.wal_trigger_snapshot() {
            if !before.contains(&trigger) {
                self.emit_wal_put_trigger(&trigger);
            }
        }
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

    /// Whether a table constraint generated this index, so reloading the
    /// `CREATE TABLE` recreates it and writers must not dump it.
    ///
    /// `sqlite_autoindex_` is a reserved prefix. The WITHOUT ROWID prefix is
    /// not, so that one also requires the index to be the owning table's
    /// primary key. The table name inside it is not checked: `RENAME TO`
    /// keeps the original one.
    pub fn is_constraint_generated_index(&self, index: &IndexMetadata) -> bool {
        let lower = index.index_name.to_lowercase();
        if lower.starts_with("sqlite_autoindex_") {
            return true;
        }
        if !lower.starts_with(vibesql_catalog::WITHOUT_ROWID_PK_INDEX_PREFIX)
            || !index.unique
            || index.is_partial()
        {
            return false;
        }
        let bare = index.table_name.rsplit('.').next().unwrap_or(&index.table_name);
        let table = self.catalog.get_table(&format!("{}.{}", index.schema, bare));
        table
            .filter(|table| table.without_rowid)
            .and_then(|table| table.primary_key.as_ref())
            .is_some_and(|key| {
                key.len() == index.columns.len()
                    && key.iter().zip(&index.columns).all(|(column, part)| {
                        part.column_name().is_some_and(|name| name.eq_ignore_ascii_case(column))
                    })
            })
    }

    /// The indexes defined on the table `schema.table`, with their catalog
    /// definitions. `schema` must already be resolved.
    pub fn indexes_on_table<'a>(
        &'a self,
        schema: &'a str,
        table: &'a str,
    ) -> impl Iterator<Item = (&'a IndexMetadata, Option<&'a vibesql_catalog::IndexMetadata>)> {
        self.indexes_with_catalog_entries().filter(move |(metadata, entry)| {
            let owner = entry.map_or(&metadata.schema, |entry| &entry.schema);
            owner.eq_ignore_ascii_case(schema) && same_bare_name(&metadata.table_name, table)
        })
    }

    /// Whether `column_name` of the table `table_name` resolves to is a key
    /// column of a B-tree, vector or spatial index. Expression key parts have
    /// no column name and do not count.
    pub fn has_index_on_column(&self, table_name: &str, column_name: &str) -> bool {
        let Some(schema) = self.catalog.resolve_table_schema_name(table_name) else {
            return false;
        };
        let owns = |owner: &str, table: &str| {
            owner.eq_ignore_ascii_case(&schema) && same_bare_name(table, table_name)
        };
        self.indexes_with_vector_metadata().any(|(_, metadata, vector)| {
            let owner = vector.map_or(&metadata.schema, |entry| &entry.schema);
            owns(owner, &metadata.table_name)
                && metadata.columns.iter().any(|part| {
                    part.column_name().is_some_and(|name| name.eq_ignore_ascii_case(column_name))
                })
        }) || self.iter_spatial_index_metadata().any(|metadata| {
            owns(&metadata.schema, &metadata.table_name)
                && metadata.column_name.eq_ignore_ascii_case(column_name)
        })
    }

    /// The B-tree, IVFFlat and HNSW indexes that belong in a persisted or
    /// exported image of the database, as `(storage key, metadata)` in
    /// creation order.
    ///
    /// Indexes of TEMP and ATTACHed tables are left out: their tables are not
    /// written, so reloading such an index fails, or binds it to a same-named
    /// `main` table (issue #6967).
    pub fn persistable_indexes(&self) -> impl Iterator<Item = (&str, &IndexMetadata)> {
        self.persistable_indexes_with_vector_metadata().map(|(key, metadata, _)| (key, metadata))
    }

    /// B-tree definitions for checkpoint records and WAL table images. Both
    /// formats store vector indexes separately with their catalog parameters.
    pub(crate) fn persistable_btree_indexes(&self) -> impl Iterator<Item = &IndexMetadata> {
        self.persistable_indexes_with_vector_metadata()
            .filter_map(|(_, metadata, vector)| vector.is_none().then_some(metadata))
    }

    /// Include the vector catalog entry so the SQL writer can render its DDL
    /// using the same metadata that determined ownership.
    pub(crate) fn persistable_indexes_with_vector_metadata(
        &self,
    ) -> impl Iterator<Item = (&str, &IndexMetadata, Option<&vibesql_catalog::IndexMetadata>)> {
        self.indexes_with_vector_metadata().filter(|(_, metadata, vector)| {
            let schema = vector.map_or(metadata.schema.as_str(), |entry| entry.schema.as_str());
            !self.is_session_scoped_schema(schema)
        })
    }

    /// The persistent user indexes under names that stay distinct in a flat
    /// namespace (JSON and SQLite export), which tables and views share. An
    /// index keeps its declared name unless a table, a view or an earlier
    /// index (`main` ones go first) has it, in which case it is prefixed with
    /// its schema. The result is in creation order.
    pub fn persistable_indexes_with_export_names(&self) -> Vec<(String, &IndexMetadata)> {
        let indexes: Vec<&IndexMetadata> = self
            .persistable_indexes()
            .map(|(_, metadata)| metadata)
            .filter(|metadata| !self.is_constraint_generated_index(metadata))
            .collect();
        let is_main = |metadata: &IndexMetadata| {
            metadata.schema.eq_ignore_ascii_case(vibesql_catalog::DEFAULT_SCHEMA)
        };
        let mut taken: std::collections::HashSet<String> = self
            .catalog
            .list_all_tables()
            .into_iter()
            .chain(self.catalog.list_views())
            .map(|name| name.rsplit('.').next().unwrap_or(&name).to_lowercase())
            .collect();
        let mut names = vec![String::new(); indexes.len()];
        let mut order: Vec<usize> = (0..indexes.len()).collect();
        order.sort_by_key(|&position| !is_main(indexes[position]));
        for position in order {
            let metadata = indexes[position];
            let mut name = metadata.index_name.clone();
            if !taken.insert(name.to_lowercase()) {
                let qualified = format!("{}.{}", metadata.schema, metadata.index_name);
                name = qualified.clone();
                let mut suffix = 1;
                while !taken.insert(name.to_lowercase()) {
                    suffix += 1;
                    name = format!("{qualified}_{suffix}");
                }
            }
            names[position] = name;
        }
        names.into_iter().zip(indexes).collect()
    }

    /// Every index with its catalog definition. A vector body's storage tag is
    /// always `main`, so its definition (and owning schema) is found by vector
    /// ownership; a schema-scoped lookup could hit a same-named index of
    /// another kind first.
    pub fn indexes_with_catalog_entries(
        &self,
    ) -> impl Iterator<Item = (&IndexMetadata, Option<&vibesql_catalog::IndexMetadata>)> {
        self.indexes_with_vector_metadata().map(|(_, metadata, vector)| {
            (metadata, vector.or_else(|| self.index_catalog_entry(metadata)))
        })
    }

    /// The spatial counterpart of [`Self::persistable_indexes`].
    pub fn persistable_spatial_indexes(
        &self,
    ) -> impl Iterator<Item = &super::operations::SpatialIndexMetadata> {
        self.iter_spatial_index_metadata()
            .filter(|metadata| !self.is_session_scoped_schema(&metadata.schema))
    }

    /// Vector bodies have globally unique storage keys tagged `main`. Their
    /// owning schema and DDL parameters come from the catalog (#6908).
    pub(crate) fn indexes_with_vector_metadata(
        &self,
    ) -> impl Iterator<Item = (&str, &IndexMetadata, Option<&vibesql_catalog::IndexMetadata>)> {
        use vibesql_catalog::IndexType;

        self.operations.iter_indexes().map(|(key, metadata, data)| {
            let vector = if matches!(data, Some(IndexData::IVFFlat { .. } | IndexData::Hnsw { .. }))
            {
                self.catalog.list_all_indexes().into_iter().find(|entry| {
                    matches!(entry.index_type, IndexType::IVFFlat { .. } | IndexType::Hnsw { .. })
                        && entry.name.eq_ignore_ascii_case(&metadata.index_name)
                        && entry.table_name.eq_ignore_ascii_case(&metadata.table_name)
                })
            } else {
                None
            };
            (key, metadata, vector)
        })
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

/// Refuse a WAL op whose framed entry would exceed `max_entry_size` bytes.
fn wal_op_fits(op: &WalOp, max_entry_size: usize) -> Result<(), StorageError> {
    let mut counter = crate::wal::writer::ByteCounter::default();
    op.serialize(&mut counter)?;
    // lsn + timestamp header of the entry.
    checked_wal_entry_len(counter.0 + 16, max_entry_size)
}

/// [`crate::wal::writer::checked_entry_len`] with a statement-level message.
fn checked_wal_entry_len(entry_len: usize, max_entry_size: usize) -> Result<(), StorageError> {
    crate::wal::writer::checked_entry_len(entry_len, max_entry_size).map(|_| ()).map_err(|e| {
        StorageError::Other(format!("cannot log the change for crash recovery: {}", e))
    })
}

/// Case-insensitive table-name comparison that ignores schema qualifiers.
fn same_bare_name(left: &str, right: &str) -> bool {
    let bare = |name: &str| name.rsplit('.').next().unwrap_or(name).to_lowercase();
    bare(left) == bare(right)
}
