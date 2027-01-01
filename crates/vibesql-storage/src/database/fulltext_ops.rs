//! Full-text index registration and maintenance (#6797, epic #6775).
//!
//! Binds the standalone [`FulltextIndex`] postings primitive to a table: a
//! definition is `(schema, index name) → (table, ordered text columns)`.
//! Persistence restores definitions and builds postings lazily.
//!
//! Definitions live beside, never inside, the ordered-key `IndexManager`, so
//! a full-text index can't be probed as, or rebuilt into, a B-tree. They are
//! part of `Operations`, so transaction and savepoint rollback restore them
//! together with the other indexes.
//!
//! # Documents
//!
//! Each live row is one document whose [`DocId`] is the row's **physical
//! position** (the index into [`Table::scan`], as used by the other indexes).
//! Positions have gaps while deleted rows await compaction and are renumbered
//! by it, so an id is meaningful only for the table state it was built from:
//! [`FulltextLookup`] borrows that table, and resolves ids with
//! [`FulltextLookup::row`].
//!
//! The fields of a document are the string values of the indexed columns.
//! `NULL` (and, since SQLite type affinity permits them in text columns,
//! non-string values) contributes no terms; the row still counts as a
//! document.
//!
//! # Maintenance
//!
//! Postings are not patched by individual write paths. The maintained body
//! records the table's content stamp, which every row mutator in [`Table`]
//! clears, and the next lookup rebuilds from the live rows if the stamp
//! differs. This covers every way rows change (`Database` API, direct
//! `&mut Table` writes, truncate, compaction, rollback, partially failed
//! writes) without a hook per path, and unchanged data reuses the body. The
//! cost is a full O(corpus) rebuild on the first lookup after any write to the
//! table, including writes to unindexed columns.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use vibesql_catalog::{Catalog, TableSchema, DEFAULT_SCHEMA, TEMP_SCHEMA};
use vibesql_types::{DataType, SqlValue};

use super::{
    indexes::fulltext::{DocId, FulltextIndex},
    Database,
};
use crate::{Row, StorageError, Table};

/// The definition of a registered full-text index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FulltextIndexMetadata {
    /// Index name as given at creation (matched case-insensitively).
    pub index_name: String,
    /// Schema owning the table and therefore the index.
    pub schema: String,
    /// Unqualified table name.
    pub table_name: String,
    /// Indexed text columns, in definition order.
    pub columns: Vec<String>,
}

impl FulltextIndexMetadata {
    /// Decode the plain, ordered list of fields used by SQL dumps and WAL images.
    pub fn from_index_columns(
        index_name: String,
        schema: String,
        table_name: String,
        columns: Vec<vibesql_ast::IndexColumn>,
    ) -> Result<Self, StorageError> {
        let columns = columns
            .into_iter()
            .map(|part| match part {
                vibesql_ast::IndexColumn::Column {
                    column_name,
                    direction: vibesql_ast::OrderDirection::Asc,
                    prefix_length: None,
                    collation: None,
                    ..
                } => Ok(column_name),
                _ => Err(StorageError::InvalidIndexColumn(format!(
                    "full-text index '{index_name}' requires plain columns"
                ))),
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { index_name, schema, table_name, columns })
    }

    pub(super) fn wal_definition(&self) -> crate::wal::WalIndexDefinition {
        crate::wal::WalIndexDefinition {
            table_name: self.table_name.clone(),
            qualified_table_name: format!("{}.{}", self.schema, self.table_name),
            schema: self.schema.clone(),
            columns: self
                .columns
                .iter()
                .map(|c| {
                    vibesql_ast::IndexColumn::new_column(
                        c.clone(),
                        vibesql_ast::OrderDirection::Asc,
                    )
                })
                .collect(),
            where_clause: None,
            sql_source: None,
            kind: crate::wal::WalIndexKind::Fulltext,
        }
    }
}

/// Definitions detached during a table rename. Only the storage registry
/// can mint a batch, so its names are unique and belong to a single owner.
#[derive(Debug, Default)]
pub struct DetachedFulltextIndexes {
    entries: Vec<DetachedDefinition>,
}

#[derive(Debug)]
struct DetachedDefinition {
    metadata: FulltextIndexMetadata,
    /// DROP COLUMN can leave a definition unreadable. Renaming that table
    /// carries its definition and its lookup error along with it.
    had_indexable_columns: bool,
}

/// A current full-text body together with the table it describes.
///
/// Holding it borrows the database, so the rows it resolves to can't change
/// underneath it.
#[derive(Debug)]
pub struct FulltextLookup<'a> {
    metadata: &'a FulltextIndexMetadata,
    index: Arc<FulltextIndex>,
    table: &'a Table,
}

impl<'a> FulltextLookup<'a> {
    /// The index definition.
    pub fn metadata(&self) -> &'a FulltextIndexMetadata {
        self.metadata
    }

    /// Postings and corpus statistics over the table's live rows. The `Arc` is
    /// the same across lookups while the table is unchanged.
    pub fn index(&self) -> &Arc<FulltextIndex> {
        &self.index
    }

    /// The live row behind a posting.
    pub fn row(&self, doc_id: DocId) -> Option<&'a Row> {
        self.table.get_row(usize::try_from(doc_id).ok()?)
    }
}

/// Postings built from one table state.
#[derive(Debug, Clone)]
struct Body {
    content_stamp: u64,
    /// Column positions the fields were read from; a schema change that moves
    /// them invalidates the body even if no row was touched.
    positions: Vec<usize>,
    index: Arc<FulltextIndex>,
}

#[derive(Debug)]
struct Entry {
    metadata: FulltextIndexMetadata,
    /// Key of the table in `Database::tables`.
    table_key: String,
    body: Mutex<Option<Body>>,
}

impl Entry {
    fn body(&self) -> MutexGuard<'_, Option<Body>> {
        // A body is only ever replaced wholesale, so it is valid even if a
        // building thread panicked.
        self.body.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The body for `table`'s current rows, rebuilding it if it is stale.
    fn current(&self, table: &Table) -> Result<Arc<FulltextIndex>, StorageError> {
        let positions = resolve_columns(&table.schema, &self.metadata.columns)?;
        let content_stamp = table.content_stamp();
        let mut body = self.body();
        if let Some(body) = body.as_ref() {
            if body.content_stamp == content_stamp && body.positions == positions {
                return Ok(Arc::clone(&body.index));
            }
        }
        let index = Arc::new(build(table, &positions));
        *body = Some(Body { content_stamp, positions, index: Arc::clone(&index) });
        Ok(index)
    }
}

impl Clone for Entry {
    fn clone(&self) -> Self {
        Entry {
            metadata: self.metadata.clone(),
            table_key: self.table_key.clone(),
            body: Mutex::new(self.body().clone()),
        }
    }
}

/// `(schema, index name)`, both lowercased.
type Key = (String, String);

fn key(schema: &str, index_name: &str) -> Key {
    (schema.to_lowercase(), index_name.to_lowercase())
}

/// All full-text definitions of a database.
#[derive(Debug, Clone, Default)]
pub(super) struct FulltextRegistry {
    entries: BTreeMap<Key, Entry>,
}

impl FulltextRegistry {
    pub(super) fn contains(&self, schema: &str, index_name: &str) -> bool {
        self.entries.contains_key(&key(schema, index_name))
    }

    /// Discard the definitions and cached bodies for this physical table.
    pub(super) fn drop_table(&mut self, table_key: &str) {
        self.entries.retain(|_, entry| entry.table_key != table_key);
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
    }

    /// Resolve a bare or `schema.index` name, searching temp, the current
    /// schema, `main`, then attached databases for a bare one.
    fn resolve(&self, catalog: &Catalog, name: &str) -> Option<Key> {
        let candidate = |schema: &str, index_name: &str| {
            let key = key(schema, index_name);
            self.entries.contains_key(&key).then_some(key)
        };
        if let Some((schema, index_name)) = name.split_once('.') {
            let schema = if schema.eq_ignore_ascii_case(TEMP_SCHEMA) {
                catalog.temp_schema_name()
            } else {
                schema
            };
            return candidate(schema, index_name);
        }
        [catalog.temp_schema_name(), catalog.get_current_schema(), DEFAULT_SCHEMA]
            .into_iter()
            .find_map(|schema| candidate(schema, name))
            .or_else(|| catalog.attached_databases().iter().find_map(|a| candidate(&a.name, name)))
    }
}

/// Map column names to positions, rejecting anything that isn't a distinct,
/// plain (not generated) character column.
fn resolve_columns<S: AsRef<str>>(
    schema: &TableSchema,
    columns: &[S],
) -> Result<Vec<usize>, StorageError> {
    if columns.is_empty() {
        return Err(StorageError::InvalidIndexColumn(
            "a full-text index needs at least one column".to_string(),
        ));
    }
    let mut positions = Vec::with_capacity(columns.len());
    for name in columns {
        let name = name.as_ref();
        let position =
            schema.get_column_index(name).ok_or_else(|| StorageError::ColumnNotFound {
                column_name: name.to_string(),
                table_name: schema.name.clone(),
            })?;
        let column = &schema.columns[position];
        let is_text = matches!(
            column.data_type,
            DataType::Character { .. }
                | DataType::Varchar { .. }
                | DataType::CharacterLargeObject
                | DataType::Name
        );
        let problem = if !is_text {
            Some("is not a text column")
        } else if column.generated_expr.is_some() {
            Some("is a generated column")
        } else if positions.contains(&position) {
            Some("is listed more than once")
        } else {
            None
        };
        if let Some(problem) = problem {
            return Err(StorageError::InvalidIndexColumn(format!(
                "full-text index column '{name}' {problem}"
            )));
        }
        positions.push(position);
    }
    Ok(positions)
}

/// Index every live row of `table`.
fn build(table: &Table, positions: &[usize]) -> FulltextIndex {
    FulltextIndex::from_documents(table.scan_live().map(|(position, row)| {
        let fields = positions.iter().filter_map(|&column| match row.values.get(column) {
            Some(SqlValue::Varchar(text) | SqlValue::Character(text)) => Some(text.as_str()),
            _ => None,
        });
        (position as DocId, fields)
    }))
}

impl Database {
    // ============================================================================
    // Full-text indexes (experimental storage API, #6797)
    // ============================================================================

    /// Register a full-text index on `columns` of `table_name` and backfill it
    /// from the table's live rows. The index belongs to the table's schema.
    ///
    /// # Errors
    ///
    /// Nothing changes if the table or a column is missing, the column list is
    /// empty or repeats a column, a column is not a plain text column, or the
    /// name is unusable or already taken in the schema.
    pub fn create_fulltext_index<S: AsRef<str>>(
        &mut self,
        index_name: &str,
        table_name: &str,
        columns: &[S],
    ) -> Result<(), StorageError> {
        let (table_key, table) = self.fulltext_table(table_name)?;
        let (schema, bare_table) =
            table_key.split_once('.').unwrap_or((DEFAULT_SCHEMA, &table_key));
        self.validate_fulltext_index_name(schema, index_name)?;

        let positions = resolve_columns(&table.schema, columns)?;
        let metadata = FulltextIndexMetadata {
            index_name: index_name.to_string(),
            schema: schema.to_string(),
            table_name: bare_table.to_string(),
            columns: positions.iter().map(|&p| table.schema.columns[p].name.clone()).collect(),
        };
        let body = Body {
            content_stamp: table.content_stamp(),
            index: Arc::new(build(table, &positions)),
            positions,
        };
        let entry_key = key(schema, index_name);
        if self.persistence_enabled() {
            self.emit_wal_create_index_with_definition(
                self.table_name_to_id(index_name),
                index_name,
                Vec::new(),
                false,
                metadata.wal_definition(),
            );
        }
        let entry = Entry { metadata, table_key, body: Mutex::new(Some(body)) };

        self.snapshot_operations_for_mutation();
        self.operations.fulltext.entries.insert(entry_key, entry);
        Ok(())
    }

    fn validate_fulltext_index_name(&self, schema: &str, name: &str) -> Result<(), StorageError> {
        if name.is_empty() || name.contains('.') {
            return Err(StorageError::Other(format!(
                "invalid full-text index name '{name}': it must be non-empty and unqualified"
            )));
        }
        let folded = name.to_ascii_lowercase();
        if folded.starts_with("sqlite_")
            || folded.starts_with(vibesql_catalog::WITHOUT_ROWID_PK_INDEX_PREFIX)
        {
            return Err(StorageError::Other(format!(
                "object name reserved for internal use: {name}"
            )));
        }
        if self.index_name_exists_in_schema(schema, name)
            || self.table_or_view_exists_in_schema(schema, name)
        {
            return Err(StorageError::IndexAlreadyExists(name.to_string()));
        }
        Ok(())
    }

    /// Drop a full-text index (bare or `schema.index` name).
    pub fn drop_fulltext_index(&mut self, index_name: &str) -> Result<(), StorageError> {
        let key = self
            .operations
            .fulltext
            .resolve(&self.catalog, index_name)
            .ok_or_else(|| StorageError::IndexNotFound(index_name.to_string()))?;
        self.snapshot_operations_for_mutation();
        if let Some(entry) = self.operations.fulltext.entries.remove(&key) {
            let meta = entry.metadata;
            self.emit_wal_drop_index_in_schema(
                self.table_name_to_id(&meta.index_name),
                &meta.index_name,
                &meta.schema,
                &meta.table_name,
            );
        }
        Ok(())
    }

    /// Discard the maintained body and build it again from the live rows.
    /// Lookups already do this when needed; this is for diagnostics.
    pub fn rebuild_fulltext_index(&self, index_name: &str) -> Result<(), StorageError> {
        let entry = self.fulltext_entry(index_name)?;
        *entry.body() = None;
        self.lookup_fulltext_index(index_name).map(|_| ())
    }

    /// The current postings of a full-text index, rebuilding them first if the
    /// table's rows changed since they were built.
    ///
    /// # Errors
    ///
    /// Also fails if an indexed column has since been dropped or changed to an
    /// unsupported type.
    pub fn lookup_fulltext_index(
        &self,
        index_name: &str,
    ) -> Result<FulltextLookup<'_>, StorageError> {
        let entry = self.fulltext_entry(index_name)?;
        let table = self
            .tables
            .get(&entry.table_key)
            .filter(|_| self.catalog.table_exists(&entry.table_key))
            .ok_or_else(|| StorageError::TableNotFound(entry.table_key.clone()))?;
        Ok(FulltextLookup { metadata: &entry.metadata, index: entry.current(table)?, table })
    }

    /// The definition of a full-text index (bare or `schema.index` name).
    pub fn get_fulltext_index_metadata(&self, index_name: &str) -> Option<&FulltextIndexMetadata> {
        self.fulltext_entry(index_name).ok().map(|entry| &entry.metadata)
    }

    /// Whether `schema` holds a full-text index called `index_name`.
    pub fn fulltext_index_exists_in_schema(&self, schema: &str, index_name: &str) -> bool {
        self.operations.fulltext.contains(&self.catalog.canonical_schema_name(schema), index_name)
    }

    /// Definitions of the full-text indexes on a table, ordered by name.
    pub fn list_fulltext_indexes_for_table(&self, table_name: &str) -> Vec<&FulltextIndexMetadata> {
        let Ok((table_key, _)) = self.fulltext_table(table_name) else {
            return Vec::new();
        };
        self.operations
            .fulltext
            .entries
            .values()
            .filter(|entry| entry.table_key == table_key)
            .map(|entry| &entry.metadata)
            .collect()
    }

    pub(crate) fn fulltext_indexes(&self) -> impl Iterator<Item = &FulltextIndexMetadata> {
        self.operations.fulltext.entries.values().map(|entry| &entry.metadata)
    }

    pub(crate) fn persistable_fulltext_indexes(
        &self,
    ) -> impl Iterator<Item = &FulltextIndexMetadata> {
        self.fulltext_indexes().filter(|m| !self.is_session_scoped_schema(&m.schema))
    }

    /// Load a persisted definition. ALTER may have removed or changed a field.
    /// Keep the definition in that case: lookup reports the column error.
    pub fn restore_fulltext_index(
        &mut self,
        mut metadata: FulltextIndexMetadata,
    ) -> Result<(), StorageError> {
        let owner = format!("{}.{}", metadata.schema, metadata.table_name);
        let (table_key, table) = self.fulltext_table(&owner)?;
        let (schema, name) = table_key.split_once('.').unwrap_or((DEFAULT_SCHEMA, &table_key));
        if !schema.eq_ignore_ascii_case(&self.catalog.canonical_schema_name(&metadata.schema)) {
            return Err(StorageError::Other(format!("Invalid full-text index owner '{owner}'")));
        }
        metadata.schema = schema.to_owned();
        metadata.table_name = name.to_owned();
        self.validate_fulltext_index_name(schema, &metadata.index_name)?;
        if metadata.columns.is_empty() {
            return Err(StorageError::InvalidIndexColumn(format!(
                "full-text index '{}' has no fields",
                metadata.index_name
            )));
        }
        if let Err(error) = resolve_columns(&table.schema, &metadata.columns) {
            // DROP/RENAME COLUMN can invalidate an existing definition. Retain it
            // across reopen, report it, and let lookup return the precise error.
            eprintln!(
                "warning: restored unreadable full-text index '{}.{}': {error}",
                schema, metadata.index_name
            );
        }
        self.snapshot_operations_for_mutation();
        self.operations.fulltext.entries.insert(
            key(&metadata.schema, &metadata.index_name),
            Entry { metadata, table_key, body: Mutex::new(None) },
        );
        Ok(())
    }

    /// Detach the table's registrations for the drop/create steps of RENAME.
    pub fn take_fulltext_indexes_for_table(&mut self, table_name: &str) -> DetachedFulltextIndexes {
        let Ok((table_key, table)) = self.fulltext_table(table_name) else {
            return DetachedFulltextIndexes::default();
        };
        let entries: Vec<_> = self
            .operations
            .fulltext
            .entries
            .values()
            .filter(|entry| entry.table_key == table_key)
            .map(|entry| DetachedDefinition {
                metadata: entry.metadata.clone(),
                had_indexable_columns: resolve_columns(&table.schema, &entry.metadata.columns)
                    .is_ok(),
            })
            .collect();
        if !entries.is_empty() {
            self.snapshot_operations_for_mutation();
            self.operations.fulltext.drop_table(&table_key);
        }
        DetachedFulltextIndexes { entries }
    }

    /// Restore a detached batch on a renamed table in its original schema.
    /// A conflict leaves the registry untouched and the batch available to retry.
    pub fn restore_fulltext_indexes(
        &mut self,
        definitions: &DetachedFulltextIndexes,
        new_table_name: &str,
    ) -> Result<(), StorageError> {
        if definitions.entries.is_empty() {
            return Ok(());
        }
        let (table_key, table) = self.fulltext_table(new_table_name)?;
        let (schema, bare_table) =
            table_key.split_once('.').unwrap_or((DEFAULT_SCHEMA, &table_key));
        for def in &definitions.entries {
            if !schema.eq_ignore_ascii_case(&def.metadata.schema) {
                return Err(StorageError::Other(
                    "a full-text index must stay in its owning schema during rename".into(),
                ));
            }
            self.validate_fulltext_index_name(schema, &def.metadata.index_name)?;
            if def.had_indexable_columns {
                resolve_columns(&table.schema, &def.metadata.columns)?;
            }
        }
        self.snapshot_operations_for_mutation();
        for def in &definitions.entries {
            let mut metadata = def.metadata.clone();
            metadata.table_name = bare_table.to_string();
            self.operations.fulltext.entries.insert(
                key(schema, &metadata.index_name),
                Entry { metadata, table_key: table_key.clone(), body: Mutex::new(None) },
            );
        }
        Ok(())
    }

    /// Carry a column rename into the definitions on `table_name`, returning
    /// how many changed.
    pub(super) fn rename_column_in_fulltext_indexes(
        &mut self,
        table_name: &str,
        old_column: &str,
        new_column: &str,
    ) -> usize {
        let Ok((table_key, _)) = self.fulltext_table(table_name) else {
            return 0;
        };
        let mut renamed = 0;
        for entry in self.operations.fulltext.entries.values_mut() {
            if entry.table_key != table_key {
                continue;
            }
            let mut changed = false;
            for column in &mut entry.metadata.columns {
                if column.eq_ignore_ascii_case(old_column) {
                    *column = new_column.to_string();
                    changed = true;
                }
            }
            renamed += usize::from(changed);
        }
        renamed
    }

    fn fulltext_table(&self, table_name: &str) -> Result<(String, &Table), StorageError> {
        self.resolve_table_key_for_write(table_name)
            .filter(|key| self.catalog.table_exists(key))
            .and_then(|key| self.tables.get(&key).map(|table| (key, table)))
            .ok_or_else(|| StorageError::TableNotFound(table_name.to_string()))
    }

    fn fulltext_entry(&self, index_name: &str) -> Result<&Entry, StorageError> {
        self.operations
            .fulltext
            .resolve(&self.catalog, index_name)
            .and_then(|key| self.operations.fulltext.entries.get(&key))
            .ok_or_else(|| StorageError::IndexNotFound(index_name.to_string()))
    }
}
