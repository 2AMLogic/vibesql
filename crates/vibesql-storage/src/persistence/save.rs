// ============================================================================
// SQL Dump Generation (Save Operations)
// ============================================================================
//
// Generates SQL statements that recreate the database state including:
// - Schemas
// - Tables with column definitions
// - Indexes
// - Data (INSERT statements)
// - Roles and privileges
//
// IMPORTANT: This module uses atomic writes to prevent database corruption.
// All writes go to a temporary file first, then are atomically renamed to the
// target path. This ensures that even if the process crashes mid-write, the
// original database file remains intact.

use std::{
    borrow::Cow,
    fs::{self, File},
    io::{BufWriter, Write},
    path::Path,
};

use vibesql_parser::{Keyword, Lexer, Token};

use crate::{Database, SpatialIndexMetadata, StorageError};

#[derive(Clone, Copy, PartialEq, Eq)]
enum DumpFormat {
    Current,
    Rollback,
}

impl Database {
    /// Save database state as SQL dump (human-readable, portable)
    ///
    /// Generates SQL statements that recreate the database state including:
    /// - Schemas
    /// - Tables with column definitions
    /// - Indexes
    /// - Data (INSERT statements)
    /// - Roles and privileges
    ///
    /// # Atomicity
    ///
    /// This function uses atomic writes to prevent corruption:
    /// 1. Writes to a temporary file in the same directory
    /// 2. Flushes and syncs the buffer to ensure all data is on disk
    /// 3. Atomically renames the temp file to the target path
    ///
    /// This ensures the database file is never in a partial/corrupt state,
    /// even if the process crashes or is interrupted mid-write.
    ///
    /// # Example
    /// ```no_run
    /// # use vibesql_storage::Database;
    /// let db = Database::new();
    /// db.save_sql_dump("database.sql").unwrap();
    /// ```
    pub fn save_sql_dump<P: AsRef<Path>>(&self, path: P) -> Result<(), StorageError> {
        self.save_dump(path.as_ref(), DumpFormat::Current)
    }

    /// Export a recovered database for the v21 binary's SQL dump loader.
    ///
    /// Recover the checkpoint and WAL with this binary first. Load the dump
    /// into a fresh database on the previous binary. It cannot create full-text
    /// indexes, so this export omits their definitions but keeps the indexed
    /// columns, text values and effective rowids. If all three rowid aliases
    /// are shadowed and SQL cannot reproduce the rowids, the export fails
    /// before replacing the destination. DDL containing quoted content that the
    /// old SQL splitter cannot replay faithfully also fails export. Keep the
    /// original files for the full-text definitions.
    pub fn save_rollback_sql_dump<P: AsRef<Path>>(&self, path: P) -> Result<(), StorageError> {
        self.save_dump(path.as_ref(), DumpFormat::Rollback)
    }

    fn save_dump(&self, path_ref: &Path, format: DumpFormat) -> Result<(), StorageError> {
        // Create temp file in the same directory to ensure atomic rename works
        // (rename across filesystems would fail)
        let temp_path = {
            let parent = path_ref.parent().unwrap_or(Path::new("."));
            let file_name = path_ref.file_name().map(|s| s.to_string_lossy().to_string());
            let temp_name = format!(
                ".{}.tmp.{}",
                file_name.unwrap_or_else(|| "database".to_string()),
                std::process::id()
            );
            parent.join(temp_name)
        };

        // Write to temp file - clean up on error
        let result = self.write_sql_dump_to_file(&temp_path, format);
        if let Err(e) = &result {
            // Clean up temp file on error
            let _ = fs::remove_file(&temp_path);
            return Err(e.clone());
        }

        // Atomically rename temp file to target path
        fs::rename(&temp_path, path_ref).map_err(|e| {
            // Clean up temp file on rename failure
            let _ = fs::remove_file(&temp_path);
            StorageError::NotImplemented(format!("Failed to rename temp file to target: {}", e))
        })?;

        Ok(())
    }

    /// Internal helper to write the SQL dump to a file
    fn write_sql_dump_to_file(&self, path: &Path, format: DumpFormat) -> Result<(), StorageError> {
        let file = File::create(path).map_err(|e| {
            StorageError::NotImplemented(format!("Failed to create temp file: {}", e))
        })?;

        let mut writer = BufWriter::new(file);

        // Header
        writeln!(writer, "-- VibeSQL Database Dump")
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
        writeln!(writer, "-- Generated: {}", chrono::Utc::now())
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
        writeln!(writer, "--")
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
        writeln!(writer)
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;

        // Export schemas (except built-in schemas which always exist)
        writeln!(writer, "-- Schemas")
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
        for schema_name in &self.catalog.list_schemas() {
            // Skip built-in schemas - they are recreated automatically on load
            // Skip default schema and all temp schemas (temp_1, temp_2, etc.)
            if schema_name != vibesql_catalog::DEFAULT_SCHEMA
                && !vibesql_catalog::Catalog::is_temp_schema(schema_name)
                // Attached schemas are session-scoped (#6310) and never persisted.
                && !self.catalog.is_attached_schema(schema_name)
            {
                write_dump_ddl(
                    &mut writer,
                    &format!("CREATE SCHEMA {}", quote_identifier(schema_name)),
                    format,
                )?;
            }
        }
        writeln!(writer)
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;

        // Export roles
        writeln!(writer, "-- Roles")
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
        for role_name in &self.catalog.list_roles() {
            write_dump_ddl(&mut writer, &format!("CREATE ROLE {}", role_name), format)?;
        }
        writeln!(writer)
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;

        // Export tables and data
        writeln!(writer, "-- Tables and Data")
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;

        // Iterate through all schemas except temp schemas
        // We must NOT use get_table() which follows shadowing rules - temp tables would
        // incorrectly override main schema tables in the dump.
        for schema_name in &self.catalog.list_schemas() {
            // Skip all temp schemas (temp_1, temp_2, etc.) and attached
            // schemas (#6310) - they are session-scoped
            if vibesql_catalog::Catalog::is_temp_schema(schema_name)
                || self.catalog.is_attached_schema(schema_name)
            {
                continue;
            }

            // Get tables directly from this schema
            let schema_tables = if let Some(schema) = self.catalog.get_schema(schema_name) {
                schema.list_tables()
            } else {
                continue;
            };

            for table_name in &schema_tables {
                // Use fully qualified name to bypass temp table shadowing
                let qualified_name = format!("{}.{}", schema_name, table_name);
                let Some(table) = self.tables.get(&qualified_name) else {
                    continue;
                };

                // Echo the table's *original* declared spelling, not the
                // lowercase canonical catalog key. SQLite preserves the original
                // case (including quoted reserved words like `"create"`) in
                // sqlite_master, and the dump must round-trip that spelling so a
                // reload reproduces the same `sqlite_master.name` (issue #5618).
                // `table.schema.name` retains the verbatim name; `table_name`
                // (from `schema.list_tables()`) is the case-folded key.
                let original_name = &table.schema.name;
                // The replay parser flattens qualified names, so an embedded
                // dot needs an explicit owner even for a table in main.
                let quoted_output_name =
                    quote_schema_object(schema_name, original_name, original_name.contains('.'));
                let schema = &table.schema;

                // Preserve the captured CREATE TABLE for sqlite_master.sql (#5619).
                let source = schema
                    .sql_source
                    .as_deref()
                    .filter(|_| schema_name == vibesql_catalog::DEFAULT_SCHEMA)
                    .and_then(|src| main_dump_ddl(src, Keyword::Table, original_name));
                if let Some(src) = source {
                    write_dump_ddl(&mut writer, &src, format)?;
                } else {
                    let mut ddl = Vec::new();
                    write_create_table_ddl(&mut ddl, &quoted_output_name, schema)?;
                    write_dump_ddl(&mut writer, std::str::from_utf8(&ddl).unwrap(), format)?;
                }
                write_table_data(&mut writer, table, schema, &quoted_output_name, format)?;

                writeln!(writer)
                    .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
            }
        }

        // Export indexes (skip auto-generated indexes which are recreated by constraints)
        writeln!(writer, "-- Indexes")
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
        // Indexes of TEMP and attached tables are session-scoped and never
        // reach the loop (#6310, #6967).
        for (_, metadata, vector) in self.persistable_indexes_with_vector_metadata() {
            // Skip auto-generated indexes - these are automatically created by constraints:
            // - "sqlite_autoindex_<table>_<n>" indexes are created by PRIMARY KEY/UNIQUE
            //   constraints (follows SQLite naming convention for implicit indexes)
            // - the WITHOUT ROWID PK internal index (issue #5882) is regenerated from the CREATE
            //   TABLE DDL on reload, so it must not be dumped as a CREATE INDEX
            if self.is_constraint_generated_index(metadata) {
                continue;
            }
            let owner = vector.map_or(metadata.schema.as_str(), |entry| entry.schema.as_str());
            let table_name = metadata.bare_table_name.as_str();
            let catalog_meta = vector.or_else(|| self.index_catalog_entry(metadata));
            // Preserve the main-schema index's captured SQL (#6734).
            let source = catalog_meta
                .and_then(|m| m.sql_source.as_deref())
                .filter(|_| owner.eq_ignore_ascii_case(vibesql_catalog::DEFAULT_SCHEMA))
                .and_then(|src| main_dump_ddl(src, Keyword::Index, table_name));
            if let Some(src) = source {
                write_dump_ddl(&mut writer, &src, format)?;
                continue;
            }
            let mut ddl = Vec::new();
            // IVFFlat / HNSW indexes share the B-tree index manager but need
            // their `USING ivfflat|hnsw ... WITH (...)` DDL, or the reload
            // recreates them as B-trees (issue #6890).
            if let (Some(vector), [vibesql_ast::IndexColumn::Column { column_name, .. }]) =
                (vector, metadata.columns.as_slice())
            {
                write_special_index(
                    &mut ddl,
                    &vector.index_type,
                    owner,
                    &metadata.index_name,
                    table_name,
                    column_name,
                )?;
                write_dump_ddl(&mut writer, std::str::from_utf8(&ddl).unwrap(), format)?;
                continue;
            }
            write!(ddl, "CREATE")
                .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
            if metadata.unique {
                write!(ddl, " UNIQUE")
                    .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
            }
            // Emit the index name with its original case (#5579). The
            // IndexManager's *storage key* is normalized to lowercase for
            // case-insensitive lookup (see `make_index_key`), whereas
            // `metadata.index_name` preserves the name exactly as the user wrote
            // it in `CREATE INDEX`, matching sqlite3 — whose `.dump` and
            // `sqlite_master.name`/`.sql` retain the original spelling while
            // still resolving names case-insensitively.
            //
            // Identifiers (index name, table name, column names) must be quoted so
            // that names with embedded special characters (spaces, quotes, parens)
            // round-trip correctly when the dump is re-lexed on reload. Without
            // quoting, a table named `t1'x1` produces an unterminated string
            // literal (`... ON t1'x1 (...`) and the reload aborts.
            write!(
                ddl,
                " INDEX {} ON {} (",
                quote_dump_index_name(owner, &metadata.index_name, table_name),
                quote_identifier(table_name)
            )
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;

            for (i, col) in metadata.columns.iter().enumerate() {
                if i > 0 {
                    write!(ddl, ", ")
                        .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
                }
                // Handle both column references and expression indexes
                use vibesql_ast::IndexColumn;
                match col {
                    IndexColumn::Column { column_name, .. } => {
                        write!(ddl, "{}", quote_identifier(column_name)).map_err(|e| {
                            StorageError::NotImplemented(format!("Write error: {}", e))
                        })?;
                    }
                    IndexColumn::Expression { expr, .. } => {
                        use vibesql_ast::pretty_print::ToSql;
                        write!(ddl, "{}", expr.to_sql()).map_err(|e| {
                            StorageError::NotImplemented(format!("Write error: {}", e))
                        })?;
                    }
                }
                // Emit a valid SQL sort keyword. Only DESC needs to be written;
                // ASC is the default. The `{:?}` Debug form (`Asc`/`Desc`) is not
                // valid SQL and would fail to re-lex.
                use vibesql_ast::OrderDirection;
                if col.direction() == OrderDirection::Desc {
                    write!(ddl, " DESC")
                        .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
                }
            }

            write!(ddl, ")")
                .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;

            // Emit WHERE clause for partial indexes so they round-trip through
            // the SQL-dump persistence path. The catalog-side IndexMetadata
            // carries the predicate; the storage-side metadata does not, so
            // we look it up by owning schema and name.
            if let Some(where_expr) = catalog_meta.and_then(|m| m.where_clause.as_deref()) {
                use vibesql_ast::pretty_print::ToSql;
                write!(ddl, " WHERE {}", where_expr.to_sql())
                    .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
            }

            write_dump_ddl(&mut writer, std::str::from_utf8(&ddl).unwrap(), format)?;
        }
        // Spatial indexes live outside the B-tree index manager, so the loop
        // above never saw them and the dump silently dropped them (issue
        // #6890). Session-scoped ones are left out, as above.
        for meta in self.persistable_spatial_indexes() {
            let mut ddl = Vec::new();
            write_spatial_index(&mut ddl, meta, &meta.schema)?;
            write_dump_ddl(&mut writer, std::str::from_utf8(&ddl).unwrap(), format)?;
        }
        if format == DumpFormat::Current {
            for meta in self.persistable_fulltext_indexes() {
                write_fulltext_index(&mut writer, meta, &meta.schema)?;
            }
        }
        writeln!(writer)
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;

        // Export views
        writeln!(writer, "-- Views")
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
        // Iterate view definitions directly rather than via `list_views()` +
        // `get_view()`: views are keyed per schema (#6490), so a name-only
        // `get_view` always resolves to the same (temp-then-main-then-attached
        // priority) entry — iterating by name could write the same main-schema
        // view's SQL twice whenever an attached schema holds a same-named view.
        for view_def in self.catalog.iter_views() {
            // Skip temp views (`CREATE TEMP VIEW`): they are session-scoped
            // and must not survive into the next session via the SQL dump
            // (issue #5940, Cluster A). Views in attached schemas are
            // likewise session-scoped (#6310).
            if view_def.is_temp()
                || view_def.schema.as_deref().is_some_and(|s| self.catalog.is_attached_schema(s))
                // The schema may also be embedded in the stored name (a
                // legacy pre-#6490 snapshot stored the qualified name).
                || view_def.name.split_once('.').is_some_and(|(s, _)| self.catalog.is_attached_schema(s))
            {
                continue;
            }
            // Use stored SQL definition if available, otherwise create a minimal definition
            let sql = view_def.sql_definition.as_ref().map_or_else(
                || {
                    // Fallback: create a representation from the stored query
                    // This is a minimal representation and may not be fully accurate
                    format!("CREATE VIEW {} AS {:?}", view_def.name, view_def.query)
                },
                |s| s.clone(),
            );
            // Strip trailing semicolons before adding one
            write_dump_ddl(&mut writer, sql.trim(), format)?;
        }
        writeln!(writer)
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;

        // Export triggers
        //
        // Triggers must be emitted *after* views so that INSTEAD OF triggers (which
        // require their target view to already exist) can be reconstructed when the
        // dump is reloaded. We can only round-trip triggers whose original SQL text
        // was preserved on creation; without that text we have no way to reproduce
        // the BEGIN ... END action body, so we skip with a comment instead of writing
        // garbage that would fail to parse on reload.
        writeln!(writer, "-- Triggers")
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
        // Iterate trigger definitions directly. Triggers are keyed per schema, so
        // a name-only `get_trigger` could return the temp namesake of a main
        // trigger; iterating definitions keeps every non-temp trigger visible.
        for trigger_def in self.catalog.iter_triggers() {
            // Skip temp triggers (`CREATE TEMP TRIGGER`): they are
            // session-scoped and must not survive into the next session via
            // the SQL dump (issue #5940, Cluster A). Triggers in attached
            // schemas are likewise session-scoped (#6310).
            if trigger_def.is_temp()
                || trigger_def.schema.as_deref().is_some_and(|s| self.catalog.is_attached_schema(s))
            {
                continue;
            }
            match trigger_def.sql_definition.as_ref() {
                Some(sql) => {
                    write_dump_ddl(&mut writer, sql.trim(), format)?;
                }
                None => {
                    writeln!(
                        writer,
                        "-- Skipped trigger '{}' (no preserved SQL text)",
                        trigger_def.name
                    )
                    .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
                }
            }
        }
        writeln!(writer)
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;

        writeln!(writer, "-- End of dump")
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;

        // Flush the buffer and sync to disk to ensure data durability
        // This is critical for atomic writes - we need all data on disk before rename
        writer
            .flush()
            .map_err(|e| StorageError::NotImplemented(format!("Failed to flush buffer: {}", e)))?;

        // Get the underlying file to sync it to disk
        let file = writer
            .into_inner()
            .map_err(|e| StorageError::NotImplemented(format!("Failed to get file: {}", e)))?;
        file.sync_all()
            .map_err(|e| StorageError::NotImplemented(format!("Failed to sync file: {}", e)))?;

        Ok(())
    }
}

/// The legacy dump splitter discards line breaks inside literals and treats
/// backslashes as escapes, unlike the SQL lexer. A row value can be emitted
/// as a hex BLOB cast to text, but arbitrary DDL has contexts (such as
/// identifiers and constraints) where such a rewrite is not valid SQL.
/// Refuse an unsafe rollback dump before it replaces the destination.
fn write_dump_ddl<W: Write>(
    writer: &mut W,
    ddl: &str,
    format: DumpFormat,
) -> Result<(), StorageError> {
    if format == DumpFormat::Rollback {
        let tokens = Lexer::new(ddl)
            .tokenize()
            .map_err(|e| StorageError::Other(format!("Cannot export rollback DDL: {e:?}")))?;
        for token in tokens {
            let unsafe_literal = match token {
                Token::String(value) => {
                    // The earlier splitter consumes the next character after
                    // a backslash. An odd run before a doubled or closing
                    // quote changes where it thinks the literal ends.
                    value.contains(['\r', '\n'])
                        || value.split('\'').any(|part| {
                            let backslashes = part.len() - part.trim_end_matches('\\').len();
                            backslashes % 2 != 0
                        })
                }
                Token::DelimitedIdentifier(value) => value.contains(['\r', '\n']),
                _ => false,
            };
            if unsafe_literal {
                return Err(StorageError::Other(
                    "Cannot export rollback DDL with a line break or backslash in quoted content"
                        .into(),
                ));
            }
        }
    }
    writeln!(writer, "{};", ddl.trim_end().trim_end_matches(';'))
        .map_err(|e| StorageError::IoError(e.to_string()))
}

/// Emit a reconstructed `CREATE TABLE <quoted_output_name> (...);` statement
/// from a `TableSchema`'s columns and constraints.
///
/// Extracted from [`Database::write_sql_dump_to_file`]'s per-table loop so
/// [`Database::save_attached_schema_sql_dump`] (#6362) can reuse the exact
/// same column/constraint/FK formatting without duplicating it. Unlike the
/// whole-database dump, this reconstruction path is always used for an
/// attached schema's own file (never the `sql_source`-verbatim shortcut,
/// which — for a schema-qualified table like `aux.t` — would still contain
/// the `aux.` qualifier baked into the original CREATE TABLE text and fail to
/// reload as a standalone database).
///
/// For each column, determine whether it had NO declared type at all in the
/// original `CREATE TABLE` text (e.g. `CREATE TABLE t(a)` — as opposed to an
/// explicit `CREATE TABLE t(a BLOB)`, which also parses to
/// `DataType::BinaryLargeObject` and must NOT be treated as typeless).
/// Returns `Some(vec)` aligned 1:1 with `schema.columns` when
/// the check could be performed, `None` when it could not (see below) — in
/// either case, `write_create_table_ddl` treats an unknown/absent entry as
/// "type declared", which reproduces the exact behavior this function is
/// replacing.
///
/// `TableSchema::sql_source` is the right thing to re-parse here — NOT the
/// same "verbatim shortcut" this function's own doc comment says
/// `write_create_table_ddl` deliberately avoids: that avoidance is about
/// output-side table-name qualification (`aux.` baked into the emitted
/// `CREATE TABLE` line and, separately, `sql_source` going stale after an
/// `ALTER TABLE ADD/DROP/RENAME COLUMN`), not about the *type text* of an
/// individual column that still exists. `sql_source` is kept in lockstep
/// with the live column set by every ALTER TABLE path
/// (`update_sql_source_after_alter` et al. in
/// `vibesql-executor/src/alter/mod.rs`): it is rewritten in place when the
/// edit can be applied to it, or invalidated to `None` when it can't. So a
/// present `sql_source` is exactly as trustworthy here as it already is for
/// the STRICT/rowid-alias/AUTOINCREMENT rehydration in
/// `vibesql-storage/src/persistence/binary/constraints.rs`, which relies on
/// the identical invariant. When `sql_source` is `None` (never captured, or
/// invalidated by an ALTER this function can't safely reconstruct from) or
/// fails to re-parse as a bare `CREATE TABLE`, every column conservatively
/// falls back to "type declared" — the original (typeless-losing) behavior —
/// rather than guessing.
fn typeless_columns_from_sql_source(schema: &vibesql_catalog::TableSchema) -> Option<Vec<bool>> {
    let src = schema.sql_source.as_deref()?;
    let stmt = vibesql_parser::Parser::parse_sql(src).ok()?;
    let create = match stmt {
        vibesql_ast::Statement::CreateTable(create) => create,
        _ => return None,
    };
    // CREATE TABLE ... AS SELECT carries no column type declarations at all;
    // every column type there is inferred, never "typeless" in this sense.
    if create.as_query.is_some() {
        return None;
    }
    Some(
        schema
            .columns
            .iter()
            .map(|col| {
                create
                    .columns
                    .iter()
                    .find(|c| c.name.eq_ignore_ascii_case(&col.name))
                    .map(|c| c.type_source.is_none())
                    .unwrap_or(false)
            })
            .collect(),
    )
}

fn write_create_table_ddl<W: Write>(
    writer: &mut W,
    quoted_output_name: &str,
    schema: &vibesql_catalog::TableSchema,
) -> Result<(), StorageError> {
    // Which columns had NO declared type at all in the original `CREATE
    // TABLE` (e.g. `CREATE TABLE t(a)`), so their type token can be omitted
    // below instead of defaulting to a literal "BLOB" (issue #6481). `None`
    // when this can't be determined (no captured `sql_source`, or it fails
    // to re-parse) — every column then falls back to always emitting a type,
    // the pre-#6481 behavior.
    let typeless_columns = typeless_columns_from_sql_source(schema);

    write!(writer, "CREATE TABLE {} (", quoted_output_name)
        .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;

    for (i, col) in schema.columns.iter().enumerate() {
        if i > 0 {
            write!(writer, ", ")
                .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
        }
        let is_typeless =
            typeless_columns.as_ref().and_then(|v| v.get(i)).copied().unwrap_or(false);
        if is_typeless {
            // No declared type: emit just the column name, matching SQLite's
            // (and this engine's own same-session/main-schema) rendering of
            // a typeless column, e.g. `CREATE TABLE t2 (d, e, f)`.
            write!(writer, "{}", quote_identifier(&col.name))
                .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
        } else {
            // Format column type, preserving INT vs INTEGER distinction for rowid alias behavior
            let type_str = format_column_type(&col.data_type, col.is_exact_integer_type);
            write!(writer, "{} {}", quote_identifier(&col.name), type_str)
                .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
        }

        if schema.is_autoincrement && schema.rowid_alias_column == Some(i) {
            write!(writer, " PRIMARY KEY AUTOINCREMENT")
                .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
        }

        // Handle generated columns (AS expression syntax)
        if let Some(ref generated_expr) = col.generated_expr {
            use vibesql_ast::pretty_print::ToSql;
            write!(writer, " AS ({})", generated_expr.to_sql())
                .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
        } else {
            // Only non-generated columns can have DEFAULT, COLLATE, NOT NULL
            // Add DEFAULT clause if present
            if let Some(ref default_expr) = col.default_value {
                use vibesql_ast::pretty_print::ToSql;
                write!(writer, " DEFAULT {}", default_expr.to_sql())
                    .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
            }
            // Add COLLATE clause if present
            if let Some(ref collation) = col.collation {
                write!(writer, " COLLATE {}", collation)
                    .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
            }
            if !col.nullable {
                write!(writer, " NOT NULL")
                    .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
            }
        }
    }

    // Add PRIMARY KEY constraint if present
    if let Some(pk_cols) = schema.primary_key.as_ref().filter(|_| !schema.is_autoincrement) {
        let quoted_pk: Vec<String> = pk_cols.iter().map(|c| quote_identifier(c)).collect();
        write!(writer, ", PRIMARY KEY ({})", quoted_pk.join(", "))
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
    }

    // Add UNIQUE constraints
    for unique_cols in &schema.unique_constraints {
        let quoted_uniq: Vec<String> = unique_cols.iter().map(|c| quote_identifier(c)).collect();
        write!(writer, ", UNIQUE ({})", quoted_uniq.join(", "))
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
    }

    // Add CHECK constraints
    // We always output CONSTRAINT <name> CHECK (<expr>) to preserve user-provided names.
    // For unnamed constraints, the name equals the expression text, which will be
    // re-derived when the table is reloaded.
    for (constraint_name, check_expr) in &schema.check_constraints {
        use vibesql_ast::pretty_print::ToSql;
        let expr_text = check_expr.to_sql();
        // An unnamed CHECK's stored "name" is the verbatim source
        // text of its expression (whitespace preserved), so it
        // differs from `to_sql()` only by operator spacing (e.g.
        // `d > 0` vs `d>0`). Compare with all whitespace removed to
        // recognize that case; otherwise a spaced source form would
        // be misread as a user-provided name and emitted as a bogus
        // `CONSTRAINT d > 0` identifier.
        let strip_ws = |s: &str| s.split_whitespace().collect::<String>();
        if strip_ws(constraint_name) != strip_ws(&expr_text) {
            // User-provided name: emit it with the re-rendered expr.
            write!(writer, ", CONSTRAINT {} CHECK ({})", constraint_name, expr_text)
                .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
        } else {
            // Unnamed: emit the verbatim source text so the reloaded
            // constraint's violation message round-trips byte-exact.
            write!(writer, ", CHECK ({})", constraint_name)
                .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
        }
    }

    // Add FOREIGN KEY constraints
    for fk in &schema.foreign_keys {
        let fk_cols: Vec<String> = fk.column_names.iter().map(|c| quote_identifier(c)).collect();

        // Filter out empty parent column names (unresolved references)
        let non_empty_parent_cols: Vec<String> = fk
            .parent_column_names
            .iter()
            .filter(|c| !c.is_empty())
            .map(|c| quote_identifier(c))
            .collect();

        if non_empty_parent_cols.is_empty() {
            // No resolved parent columns - omit column list (defaults to PK)
            write!(
                writer,
                ", FOREIGN KEY ({}) REFERENCES {}",
                fk_cols.join(", "),
                quote_identifier(&fk.parent_table)
            )
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
        } else {
            write!(
                writer,
                ", FOREIGN KEY ({}) REFERENCES {} ({})",
                fk_cols.join(", "),
                quote_identifier(&fk.parent_table),
                non_empty_parent_cols.join(", ")
            )
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
        }

        // Add ON DELETE clause if not NO ACTION
        match &fk.on_delete {
            vibesql_catalog::ReferentialAction::NoAction => {}
            vibesql_catalog::ReferentialAction::Cascade => {
                write!(writer, " ON DELETE CASCADE")
                    .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
            }
            vibesql_catalog::ReferentialAction::SetNull => {
                write!(writer, " ON DELETE SET NULL")
                    .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
            }
            vibesql_catalog::ReferentialAction::SetDefault => {
                write!(writer, " ON DELETE SET DEFAULT")
                    .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
            }
            vibesql_catalog::ReferentialAction::Restrict => {
                write!(writer, " ON DELETE RESTRICT")
                    .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
            }
        }

        // Add ON UPDATE clause if not NO ACTION
        match &fk.on_update {
            vibesql_catalog::ReferentialAction::NoAction => {}
            vibesql_catalog::ReferentialAction::Cascade => {
                write!(writer, " ON UPDATE CASCADE")
                    .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
            }
            vibesql_catalog::ReferentialAction::SetNull => {
                write!(writer, " ON UPDATE SET NULL")
                    .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
            }
            vibesql_catalog::ReferentialAction::SetDefault => {
                write!(writer, " ON UPDATE SET DEFAULT")
                    .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
            }
            vibesql_catalog::ReferentialAction::Restrict => {
                write!(writer, " ON UPDATE RESTRICT")
                    .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
            }
        }

        // Emit DEFERRABLE clause so deferred-FK semantics survive
        // a persistence round-trip. Without this, `.vbsql` dump
        // and reload would lose `INITIALLY DEFERRED` and the TCL
        // shim's batched-process model would degrade fkey6 tests
        // back to immediate enforcement.
        if fk.is_deferrable {
            if fk.initially_deferred {
                write!(writer, " DEFERRABLE INITIALLY DEFERRED")
                    .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
            } else {
                write!(writer, " DEFERRABLE INITIALLY IMMEDIATE")
                    .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
            }
        }
    }

    // Close the column definitions
    write!(writer, ")").map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;

    // Add WITHOUT ROWID / STRICT clauses for SQLite compatibility
    // (Issue #4803, #5837). SQLite accepts both together, comma-
    // separated: `) WITHOUT ROWID, STRICT`.
    if schema.without_rowid {
        write!(writer, " WITHOUT ROWID")
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
    }
    if schema.strict {
        let sep = if schema.without_rowid { "," } else { "" };
        write!(writer, "{} STRICT", sep)
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
    }

    writeln!(writer, ";")
        .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;

    Ok(())
}

impl Database {
    /// Persist an attached schema's tables (definitions + live row data),
    /// indexes, views, and triggers to its own file, in the
    /// reconstructed-DDL SQL-dump format (#6362 Phase 2, #6407).
    ///
    /// Attached-database persistence is deliberately snapshot-only regardless
    /// of whether the *main* database is WAL-active (see the ATTACH DATABASE
    /// issue's Scope note): each attachment gets its own independent
    /// `.vbsql`-style dump, written and reloaded through the same SQL-dump
    /// machinery as a normal snapshot-only database. The written file is a
    /// standalone, self-contained database — when re-loaded (e.g. by a later
    /// `ATTACH` of the same path) its tables/indexes/views/triggers land in
    /// the loader's own default schema, exactly like any other `.vbsql`
    /// file; the caller is responsible for re-homing them into the
    /// attachment's schema name in the live session.
    ///
    /// Views and triggers defined inside this schema embed the attachment's
    /// schema qualifier in their captured SQL text (e.g. a `CREATE VIEW
    /// aux.v1 AS SELECT x FROM aux.t` captured while `aux` was the
    /// attachment's name). Since the on-disk file is standalone (reloaded
    /// into an ordinary default schema), that qualifier is stripped via
    /// [`strip_schema_qualifier`] before being written, so the dump is
    /// schema-relative and reloads cleanly regardless of what alias a future
    /// session attaches this same file under (issue #6407). Only the exact
    /// unquoted `schema_name.` qualifier is stripped — everything else in the
    /// captured text (including references to *other* schemas) is left
    /// untouched.
    ///
    /// Index metadata (including partial `WHERE` predicates and expression
    /// columns) is likewise persisted; table names inside `CREATE INDEX` are
    /// reconstructed from structured metadata (not verbatim text) and are
    /// already schema-relative, mirroring [`write_create_table_ddl`].
    pub fn save_attached_schema_sql_dump<P: AsRef<Path>>(
        &self,
        schema_name: &str,
        path: P,
    ) -> Result<(), StorageError> {
        let path_ref = path.as_ref();

        let temp_path = {
            let parent = path_ref.parent().unwrap_or(Path::new("."));
            let file_name = path_ref.file_name().map(|s| s.to_string_lossy().to_string());
            let temp_name = format!(
                ".{}.tmp.{}",
                file_name.unwrap_or_else(|| "database".to_string()),
                std::process::id()
            );
            parent.join(temp_name)
        };

        let result = self.write_attached_schema_dump_to_file(schema_name, &temp_path);
        if let Err(e) = &result {
            let _ = fs::remove_file(&temp_path);
            return Err(e.clone());
        }

        fs::rename(&temp_path, path_ref).map_err(|e| {
            let _ = fs::remove_file(&temp_path);
            StorageError::NotImplemented(format!("Failed to rename temp file to target: {}", e))
        })?;

        Ok(())
    }

    fn write_attached_schema_dump_to_file(
        &self,
        schema_name: &str,
        path: &Path,
    ) -> Result<(), StorageError> {
        let file = File::create(path).map_err(|e| {
            StorageError::NotImplemented(format!("Failed to create temp file: {}", e))
        })?;
        let mut writer = BufWriter::new(file);

        writeln!(writer, "-- VibeSQL Attached Database Dump")
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
        writeln!(writer, "-- Generated: {}", chrono::Utc::now())
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
        writeln!(writer)
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;

        let table_names = self
            .catalog
            .get_schema(schema_name)
            .map(|schema| schema.list_tables())
            .unwrap_or_default();

        for table_name in &table_names {
            let Some(table_schema) =
                self.catalog.get_schema(schema_name).and_then(|s| s.get_table(table_name, true))
            else {
                continue;
            };
            let qualified_name = format!("{}.{}", schema_name, table_name);
            let Some(table) = self.tables.get(&qualified_name) else {
                continue;
            };

            // The output file is standalone, so an explicit qualifier uses
            // main, the owner after reload.
            let original_name = &table_schema.name;
            let quoted_output_name = quote_schema_object(
                vibesql_catalog::DEFAULT_SCHEMA,
                original_name,
                original_name.contains('.'),
            );

            write_create_table_ddl(&mut writer, &quoted_output_name, table_schema)?;
            write_table_data(
                &mut writer,
                table,
                table_schema,
                &quoted_output_name,
                DumpFormat::Current,
            )?;
            writeln!(writer)
                .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
        }

        // Indexes owned by this attached schema (#6407). Mirrors the main
        // dump's index-emission loop (`write_sql_dump_to_file`), but instead
        // of *skipping* attached-schema indexes, this is the attached-schema
        // dump itself, so we emit exactly the indexes whose owning schema
        // matches `schema_name`. Table names are reconstructed from
        // structured metadata (`metadata.table_name`, always bare for an
        // index — see `CreateIndexExecutor`), so they are already
        // schema-relative and need no qualifier stripping.
        writeln!(writer, "-- Indexes")
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
        for (_, metadata, vector) in self.indexes_with_vector_metadata() {
            let owner = vector.map_or(metadata.schema.as_str(), |v| v.schema.as_str());
            if !owner.eq_ignore_ascii_case(schema_name) {
                continue;
            }
            // Skip auto-generated indexes - these are automatically created by constraints:
            // - "sqlite_autoindex_<table>_<n>" indexes are created by PRIMARY KEY/UNIQUE
            //   constraints (follows SQLite naming convention for implicit indexes)
            // - the WITHOUT ROWID PK internal index (issue #5882) is regenerated from the CREATE
            //   TABLE DDL on reload, so it must not be dumped as a CREATE INDEX
            // Use the unqualified name. The storage key includes the schema
            // prefix (e.g. `aux.sqlite_autoindex_t_1`).
            if self.is_constraint_generated_index(metadata) {
                continue;
            }

            let table_name = metadata.bare_table_name.as_str();
            if let (Some(vector), [vibesql_ast::IndexColumn::Column { column_name, .. }]) =
                (vector, metadata.columns.as_slice())
            {
                write_special_index(
                    &mut writer,
                    &vector.index_type,
                    vibesql_catalog::DEFAULT_SCHEMA,
                    &metadata.index_name,
                    table_name,
                    column_name,
                )?;
                continue;
            }

            write!(writer, "CREATE")
                .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
            if metadata.unique {
                write!(writer, " UNIQUE")
                    .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
            }
            write!(
                writer,
                " INDEX {} ON {} (",
                quote_dump_index_name(
                    vibesql_catalog::DEFAULT_SCHEMA,
                    &metadata.index_name,
                    table_name,
                ),
                quote_identifier(table_name)
            )
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;

            for (i, col) in metadata.columns.iter().enumerate() {
                if i > 0 {
                    write!(writer, ", ")
                        .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
                }
                use vibesql_ast::IndexColumn;
                match col {
                    IndexColumn::Column { column_name, .. } => {
                        write!(writer, "{}", quote_identifier(column_name)).map_err(|e| {
                            StorageError::NotImplemented(format!("Write error: {}", e))
                        })?;
                    }
                    IndexColumn::Expression { expr, .. } => {
                        use vibesql_ast::pretty_print::ToSql;
                        let expr_sql = strip_schema_qualifier(&expr.to_sql(), schema_name);
                        write!(writer, "{}", expr_sql).map_err(|e| {
                            StorageError::NotImplemented(format!("Write error: {}", e))
                        })?;
                    }
                }
                use vibesql_ast::OrderDirection;
                if col.direction() == OrderDirection::Desc {
                    write!(writer, " DESC")
                        .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
                }
            }

            write!(writer, ")")
                .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;

            // Look up the catalog entry via the schema-qualified table name
            // (`Catalog::get_index`, exact `schema.table.index` targeting)
            // rather than `find_index_by_name` (bare-name-only, first match
            // across every schema): an attached schema could otherwise
            // collide with a same-named index elsewhere and silently pull
            // the wrong WHERE predicate. This also sidesteps the storage
            // `IndexManager`'s schema-prefixed map key (`make_index_key`),
            // which never matches the catalog's bare `index.name`.
            let qualified_table = format!("{schema_name}.{table_name}");
            if let Some(catalog_meta) =
                self.catalog.get_index(&qualified_table, &metadata.index_name)
            {
                if let Some(where_expr) = catalog_meta.where_clause.as_deref() {
                    use vibesql_ast::pretty_print::ToSql;
                    let where_sql = strip_schema_qualifier(&where_expr.to_sql(), schema_name);
                    write!(writer, " WHERE {}", where_sql)
                        .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
                }
            }

            writeln!(writer, ";")
                .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
        }
        for meta in self
            .iter_spatial_index_metadata()
            .filter(|m| m.schema.eq_ignore_ascii_case(schema_name))
        {
            write_spatial_index(&mut writer, meta, vibesql_catalog::DEFAULT_SCHEMA)?;
        }
        writeln!(writer)
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;

        // In an attachment's own file the target schema is main.
        for meta in self.fulltext_indexes().filter(|m| m.schema.eq_ignore_ascii_case(schema_name)) {
            write_fulltext_index(&mut writer, meta, vibesql_catalog::DEFAULT_SCHEMA)?;
        }

        // Views owned by this attached schema (#6407). A view created as
        // `CREATE VIEW aux.v1 AS SELECT x FROM aux.t` is homed in the `aux`
        // schema (`ViewDefinition::schema`, since #6490) with a bare
        // (unqualified) `ViewDefinition::name`; its captured `sql_definition`
        // text still embeds the qualifier throughout (name and any table
        // references), so that is stripped below to make the emitted
        // statement schema-relative and standalone-loadable. Iterate view
        // definitions directly rather than via `list_views()` + `get_view()`:
        // a name-only `get_view` always resolves to the same
        // (temp-then-main-then-attached priority) entry, so iterating by name
        // would silently skip every non-`main` schema's same-named view
        // (issue #6296's trigger-listing bug, applied to views).
        writeln!(writer, "-- Views")
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
        // Emitted in the schema's own creation order (#6508), not
        // `iter_views()`'s underlying `HashMap` iteration order — otherwise
        // the dump text itself scrambles view order before a fresh reload
        // even gets a chance to preserve it, since the reload assigns each
        // view a *new* creation ordinal in the order its `CREATE VIEW`
        // statement appears in this file.
        let mut owned_views: Vec<&vibesql_catalog::ViewDefinition> = self
            .catalog
            .iter_views()
            .filter(|view_def| {
                if view_def.is_temp() {
                    return false;
                }
                view_def.schema.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(schema_name))
                    // A legacy pre-#6490 snapshot may still carry the schema
                    // embedded in the stored name.
                    || view_def
                        .name
                        .split_once('.')
                        .is_some_and(|(s, _)| s.eq_ignore_ascii_case(schema_name))
            })
            .collect();
        owned_views.sort_by_key(|view_def| {
            let bare_name = view_def.name.split_once('.').map(|(_, n)| n).unwrap_or(&view_def.name);
            self.catalog.creation_seq(schema_name, bare_name).unwrap_or(u64::MAX)
        });
        for view_def in owned_views {
            let sql = view_def.sql_definition.as_ref().map_or_else(
                || {
                    let bare_name =
                        view_def.name.split_once('.').map(|(_, n)| n).unwrap_or(&view_def.name);
                    format!("CREATE VIEW {} AS {:?}", bare_name, view_def.query)
                },
                |s| s.clone(),
            );
            let sql = strip_schema_qualifier(sql.trim_end_matches(';').trim(), schema_name);
            writeln!(writer, "{};", sql)
                .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
        }
        writeln!(writer)
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;

        // Triggers owned by this attached schema (#6407). Only triggers with
        // preserved SQL text can round-trip (same limitation as the main
        // dump); the trigger's `BEGIN ... END` action body is stored as raw
        // SQL text (`TriggerAction::RawSql`), so the same qualifier-stripping
        // pass covers both the header (`ON aux.t`) and the body
        // (`INSERT INTO aux.t2 ...`).
        writeln!(writer, "-- Triggers")
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
        // Emitted in the schema's own creation order (#6508) — same rationale
        // as the views loop above: `iter_triggers()` iterates a `HashMap`, so
        // without an explicit sort the dump text itself scrambles trigger
        // order before a fresh reload ever runs.
        let mut owned_triggers: Vec<&vibesql_catalog::TriggerDefinition> = self
            .catalog
            .iter_triggers()
            .filter(|trigger_def| {
                if trigger_def.is_temp() {
                    return false;
                }
                trigger_def.schema.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(schema_name))
            })
            .collect();
        owned_triggers.sort_by_key(|trigger_def| {
            self.catalog.creation_seq(schema_name, &trigger_def.name).unwrap_or(u64::MAX)
        });
        for trigger_def in owned_triggers {
            match trigger_def.sql_definition.as_ref() {
                Some(sql) => {
                    let sql = strip_schema_qualifier(sql.trim_end_matches(';').trim(), schema_name);
                    writeln!(writer, "{};", sql)
                        .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
                }
                None => {
                    writeln!(
                        writer,
                        "-- Skipped trigger '{}' (no preserved SQL text)",
                        trigger_def.name
                    )
                    .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
                }
            }
        }
        writeln!(writer)
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;

        writer
            .flush()
            .map_err(|e| StorageError::NotImplemented(format!("Failed to flush buffer: {}", e)))?;
        let file = writer
            .into_inner()
            .map_err(|e| StorageError::NotImplemented(format!("Failed to get file: {}", e)))?;
        file.sync_all()
            .map_err(|e| StorageError::NotImplemented(format!("Failed to sync file: {}", e)))?;

        Ok(())
    }
}

fn write_fulltext_index<W: Write>(
    writer: &mut W,
    meta: &crate::FulltextIndexMetadata,
    schema: &str,
) -> Result<(), StorageError> {
    let fields: Vec<_> = meta.columns.iter().map(|c| quote_identifier(c)).collect();
    writeln!(
        writer,
        "CREATE FULLTEXT INDEX {} ON {} ({});",
        quote_identifier(&meta.index_name),
        quote_schema_object(schema, &meta.table_name, true),
        fields.join(", ")
    )
    .map_err(|e| StorageError::IoError(e.to_string()))
}

/// Emit `INSERT INTO ...` statements for a table's live (non-deleted) rows.
///
/// Shared by the verbatim and reconstructed CREATE TABLE paths so that a table
/// whose original source text is preserved (issue #5619) still dumps its data
/// identically. Generated columns are skipped — they cannot be inserted
/// directly — and only live rows (via `scan_live`) are written.
fn write_table_data<W: Write>(
    writer: &mut W,
    table: &crate::Table,
    schema: &vibesql_catalog::TableSchema,
    quoted_output_name: &str,
    format: DumpFormat,
) -> Result<(), StorageError> {
    if table.row_count() == 0 {
        return Ok(());
    }

    writeln!(writer).map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;

    // Find indices of non-generated columns.
    let non_generated_indices: Vec<usize> = schema
        .columns
        .iter()
        .enumerate()
        .filter(|(_, col)| col.generated_expr.is_none())
        .map(|(i, _)| i)
        .collect();

    // INTEGER PRIMARY KEY already stores the rowid in a declared column.
    let needs_rowid = format == DumpFormat::Rollback
        && !schema.without_rowid
        && schema.rowid_alias_column.is_none();
    let rowid_column = if needs_rowid {
        ["rowid", "_rowid_", "oid"].into_iter().find(|name| schema.get_column_index(name).is_none())
    } else {
        None
    };
    let column_list = if rowid_column.is_some()
        || non_generated_indices.len() < schema.columns.len()
    {
        let names: Vec<_> = rowid_column
            .into_iter()
            .map(str::to_owned)
            .chain(non_generated_indices.iter().map(|&i| quote_identifier(&schema.columns[i].name)))
            .collect();
        format!(" ({})", names.join(", "))
    } else {
        String::new()
    };

    for (ordinal, (position, row)) in table.scan_live().enumerate() {
        write!(writer, "INSERT INTO {}{} VALUES (", quoted_output_name, column_list)
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;

        if needs_rowid {
            let rowid = crate::table::effective_rowid(schema, row, position);
            if rowid_column.is_some() {
                write!(writer, "{}", rowid as i64)
                    .map_err(|e| StorageError::IoError(e.to_string()))?;
            } else if rowid != ordinal as u64 + 1 {
                return Err(StorageError::Other(format!(
                    "Cannot export rowid {} of {quoted_output_name}: all rowid aliases are shadowed",
                    rowid as i64
                )));
            }
        }
        for (n, &col_idx) in non_generated_indices.iter().enumerate() {
            if n > 0 || rowid_column.is_some() {
                write!(writer, ", ").map_err(|e| StorageError::IoError(e.to_string()))?;
            }
            let value = &row.values[col_idx];
            let literal = match (format, value) {
                // The previous loader strips line breaks even inside quoted literals.
                (
                    DumpFormat::Rollback,
                    vibesql_types::SqlValue::Varchar(s) | vibesql_types::SqlValue::Character(s),
                ) => {
                    format!("CAST({} AS TEXT)", sql_blob_literal(s.bytes()))
                }
                _ => sql_value_to_literal(value),
            };
            write!(writer, "{literal}").map_err(|e| StorageError::IoError(e.to_string()))?;
        }
        writeln!(writer, ");")
            .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))?;
    }

    Ok(())
}

fn write_spatial_index<W: Write>(
    writer: &mut W,
    meta: &SpatialIndexMetadata,
    schema: &str,
) -> Result<(), StorageError> {
    write_special_index(
        writer,
        &vibesql_catalog::IndexType::RTree,
        schema,
        &meta.index_name,
        &meta.table_name,
        &meta.column_name,
    )
}

/// Emit the DDL of a spatial / IVFFlat / HNSW index through the catalog's
/// shared renderer, quoting each identifier.
fn write_special_index<W: Write>(
    writer: &mut W,
    index_type: &vibesql_catalog::IndexType,
    schema: &str,
    index_name: &str,
    table_name: &str,
    column_name: &str,
) -> Result<(), StorageError> {
    let sql = index_type
        .special_create_sql(
            &quote_dump_index_name(schema, index_name, table_name),
            &quote_identifier(table_name),
            &quote_identifier(column_name),
        )
        .expect("spatial and vector index kinds have special DDL");
    writeln!(writer, "{};", sql)
        .map_err(|e| StorageError::NotImplemented(format!("Write error: {}", e)))
}

/// Strip an unquoted `<schema_name>.` qualifier from every position it
/// appears as a whole-identifier prefix in `sql`, leaving everything else
/// untouched (issue #6407).
///
/// Used when persisting an attached schema's views/triggers/index
/// expressions to their own standalone file: captured SQL text for an object
/// created as `CREATE VIEW aux.v1 AS SELECT x FROM aux.t` embeds the
/// attachment's schema name (`aux`) throughout, which cannot be replayed
/// into a fresh default-schema reload target without stripping it first. The
/// caller re-adds the (possibly different) schema name the file is attached
/// under in the *new* session, so only the exact qualifier used at save time
/// needs removing here — everything else in the text (including references
/// to *other* schemas) round-trips byte-for-byte.
///
/// This is a lexical, quote-aware scan rather than a full parse: it tracks
/// single-quoted string literals (`'...'`, with `''`-doubling), double-quoted
/// identifiers (`"..."`, with `""`-doubling), backtick-quoted identifiers,
/// and bracket-quoted identifiers (`[...]`) so a qualifier-shaped substring
/// inside a literal or a quoted identifier is never touched. A match must be
/// a whole identifier (anchored on a word boundary) immediately followed by
/// `.`; comparison is ASCII case-insensitive, matching SQL identifier
/// semantics.
/// Known limitations, none of which affect any path this function is used
/// from (all three need SQL text this engine's own DDL reconstruction never
/// produces):
///   * A schema name written pre-quoted (e.g. `"aux".v1`) is not recognized — attachment schema
///     names are ordinary identifiers and are never written quoted here.
///   * `--` and `/* */` comments are not treated as spans, so a qualifier mentioned *inside a
///     comment* in the captured SQL is rewritten like any other occurrence. Cosmetic only: the
///     comment text changes, the statement's meaning does not.
///   * A **table alias** that happens to equal the schema name is stripped along with real
///     qualifiers: `SELECT aux.x FROM t AS aux` becomes `SELECT x FROM t AS aux`. Harmless for a
///     single-table query (the column still resolves), but it can make a join's column reference
///     ambiguous. Pinned by `strip_schema_qualifier_also_strips_an_alias_matching_the_schema_name`
///     so the behavior is at least known rather than accidental.
fn strip_schema_qualifier(sql: &str, schema_name: &str) -> String {
    // Byte-oriented scan, but every byte that is *emitted* is emitted as part
    // of a `&str` slice of the original input — never as `byte as char`, which
    // would decode UTF-8 continuation bytes as Latin-1 and mojibake any
    // non-ASCII text in the captured SQL (a string literal, a Unicode
    // identifier, a comment). This is safe because no ASCII byte ever appears
    // inside a multi-byte UTF-8 sequence, so an ASCII delimiter match can
    // never land mid-character.
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];

        // Copy quoted spans verbatim (never treat their contents as an
        // identifier to match against) — EXCEPT when the span is a schema
        // qualifier: a quoted identifier whose content matches schema_name and
        // whose next byte is '.'. `CREATE TRIGGER 'on'.trig5` / `"ON".trig4`
        // carry the attachment's schema as the user wrote it (#6708), and the
        // attached-db dump must elide that qualifier exactly like the bare
        // `on.trig5` form below — the reload session has no such schema (the
        // file being reloaded IS that schema), so keeping it fails with a
        // spurious "unknown database". A quoted span immediately followed by
        // '.' is an identifier in any valid SQLite text (a string literal
        // followed by '.' is not valid SQL), so matching on content+dot is
        // safe even though single quotes can also delimit string literals.
        if matches!(b, b'\'' | b'"' | b'`' | b'[') {
            let (close, doubled) = match b {
                b'\'' => (b'\'', true),
                b'"' => (b'"', true),
                b'`' => (b'`', false),
                _ => (b']', false),
            };
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == close {
                    // A doubled closing delimiter (`''` / `""`) is an escaped
                    // literal delimiter, not the end of the span.
                    if doubled && i + 1 < bytes.len() && bytes[i + 1] == close {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            // #6708: qualifier-shaped quoted span — content equals the schema
            // name (doubled delimiters collapsed for the comparison) and a
            // '.' immediately follows the span. Drop both.
            let inner = &sql[start + 1..i - 1];
            let close_str = char::from(close).to_string();
            let unescaped: String = if doubled {
                inner.replace(&close_str.repeat(2), &close_str)
            } else {
                inner.to_string()
            };
            if i < bytes.len() && bytes[i] == b'.' && unescaped.eq_ignore_ascii_case(schema_name) {
                i += 1;
                continue;
            }
            out.push_str(&sql[start..i]);
            continue;
        }

        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            let mut j = i;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            let ident = &sql[start..j];
            // The preceding byte must be an ASCII non-word byte. Requiring
            // ASCII (rather than merely "not an ASCII word byte") keeps a
            // non-ASCII identifier character — e.g. the `é` in `caféaux.t` —
            // from being mistaken for a word boundary.
            let boundary_ok = start == 0 || {
                let prev = bytes[start - 1];
                prev.is_ascii() && !(prev.is_ascii_alphanumeric() || prev == b'_')
            };
            if boundary_ok
                && j < bytes.len()
                && bytes[j] == b'.'
                && ident.eq_ignore_ascii_case(schema_name)
            {
                // Drop the identifier and the following '.' — the qualifier
                // is elided entirely.
                i = j + 1;
                continue;
            }
            out.push_str(ident);
            i = j;
            continue;
        }

        // Any other byte: copy the whole UTF-8 character it starts, verbatim.
        let mut end = i + 1;
        while end < bytes.len() && (bytes[end] & 0xC0) == 0x80 {
            end += 1;
        }
        out.push_str(&sql[i..end]);
        i = end;
    }

    out
}

/// Add the owner when captured main-schema DDL has a bare, dotted table
/// name. The executor removes this qualifier again when capturing the SQL.
fn main_dump_ddl<'a>(source: &'a str, kind: Keyword, table_name: &str) -> Option<Cow<'a, str>> {
    if !table_name.contains('.') {
        return Some(Cow::Borrowed(source));
    }
    let tokens = Lexer::new(source).tokenize_with_spans().ok()?;
    let kind_index = tokens.iter().position(
        |(token, _)| matches!(token, Token::Keyword { keyword, .. } if *keyword == kind),
    )?;
    let name = &tokens[kind_index + 1..];
    let name = if matches!(name.first(), Some((Token::Keyword { keyword: Keyword::If, .. }, _))) {
        name.get(3..)?
    } else {
        name
    };
    let [(_, span), suffix @ ..] = name else { return None };
    if matches!(suffix.first(), Some((Token::Symbol('.'), _)))
        || matches!(
            suffix,
            [(Token::Keyword { keyword: Keyword::On, .. }, _), _, (Token::Symbol('.'), _), ..]
        )
    {
        // The index name or the table reference already carries a qualifier.
        return Some(Cow::Borrowed(source));
    }
    let mut qualified = source.to_owned();
    qualified.insert_str(span.start, "main.");
    Some(Cow::Owned(qualified))
}

fn quote_dump_index_name(schema: &str, index_name: &str, table_name: &str) -> String {
    // An explicit index owner makes replay treat its ON target as a bare
    // table name, including any literal dots.
    quote_schema_object(schema, index_name, table_name.contains('.'))
}

fn quote_schema_object(schema: &str, name: &str, qualify_main: bool) -> String {
    let name = quote_identifier(name);
    if qualify_main || schema != vibesql_catalog::DEFAULT_SCHEMA {
        format!("{}.{name}", quote_identifier(schema))
    } else {
        name
    }
}

/// Quote an identifier if it contains special characters or starts with a digit.
/// Uses double-quote style quoting (SQL standard / SQLite).
fn quote_identifier(name: &str) -> String {
    // Check if the identifier needs quoting:
    // - starts with a digit
    // - contains non-alphanumeric characters (except underscore)
    // - is empty
    let needs_quoting = name.is_empty()
        || name.starts_with(|c: char| c.is_ascii_digit())
        || !name.chars().all(|c| c.is_alphanumeric() || c == '_')
        // A keyword-named identifier (e.g. `create`, `select`) must be quoted so
        // a reload re-lexes it as an identifier rather than the keyword token,
        // preserving the original spelling/case in sqlite_master (issue #5618).
        || vibesql_parser::is_keyword(name);

    if needs_quoting {
        // Escape any embedded double-quotes by doubling them
        format!("\"{}\"", name.replace('"', "\"\""))
    } else {
        name.to_string()
    }
}

/// Format a column type, preserving the INT vs INTEGER distinction for rowid alias behavior.
/// In SQLite, only `INTEGER PRIMARY KEY` is a rowid alias, not `INT PRIMARY KEY`.
fn format_column_type(data_type: &vibesql_types::DataType, is_exact_integer_type: bool) -> String {
    use vibesql_types::DataType;

    match data_type {
        DataType::Integer => {
            if is_exact_integer_type {
                "INTEGER".to_string()
            } else {
                "INT".to_string()
            }
        }
        _ => format_data_type(data_type),
    }
}

pub(super) fn format_data_type(data_type: &vibesql_types::DataType) -> String {
    use vibesql_types::DataType;

    match data_type {
        DataType::Integer => "INTEGER".to_string(),
        DataType::Smallint => "SMALLINT".to_string(),
        DataType::Bigint => "BIGINT".to_string(),
        DataType::Unsigned => "BIGINT UNSIGNED".to_string(),
        DataType::Float { precision } => format!("FLOAT({})", precision),
        DataType::Real => "REAL".to_string(),
        DataType::DoublePrecision => "DOUBLE PRECISION".to_string(),
        DataType::Varchar { max_length } => {
            if let Some(len) = max_length {
                format!("VARCHAR({})", len)
            } else {
                "VARCHAR".to_string()
            }
        }
        DataType::Character { length } => format!("CHAR({})", length),
        DataType::Boolean => "BOOLEAN".to_string(),
        DataType::Date => "DATE".to_string(),
        DataType::Time { .. } => "TIME".to_string(),
        DataType::Timestamp { with_timezone } => {
            if *with_timezone {
                "TIMESTAMP WITH TIME ZONE".to_string()
            } else {
                "TIMESTAMP".to_string()
            }
        }
        DataType::Interval { start_field, end_field: _ } => {
            // Simplified interval representation for now
            format!("INTERVAL {:?}", start_field)
        }
        DataType::Numeric { precision, scale } => {
            format!("NUMERIC({}, {})", precision, scale)
        }
        DataType::Decimal { precision, scale } => {
            format!("DECIMAL({}, {})", precision, scale)
        }
        DataType::CharacterLargeObject => "CLOB".to_string(),
        DataType::Name => "VARCHAR(128)".to_string(),
        DataType::BinaryLargeObject => "BLOB".to_string(),
        DataType::Bit { length } => {
            if let Some(len) = length {
                format!("BIT({})", len)
            } else {
                "BIT".to_string()
            }
        }
        DataType::Vector { dimensions } => format!("VECTOR({})", dimensions),
        DataType::UserDefined { type_name } => type_name.clone(),
        DataType::Null => "NULL".to_string(),
    }
}

/// Convert a SqlValue to its SQL literal representation
pub(super) fn sql_value_to_literal(value: &vibesql_types::SqlValue) -> String {
    use vibesql_types::SqlValue;

    match value {
        SqlValue::Null => "NULL".to_string(),
        SqlValue::Integer(n) => n.to_string(),
        SqlValue::Smallint(n) => n.to_string(),
        SqlValue::Bigint(n) => n.to_string(),
        SqlValue::Unsigned(n) => n.to_string(),
        SqlValue::Numeric(f) => {
            // Handle special float values that would be parsed as identifiers
            if f.is_nan() {
                "'NaN'".to_string()
            } else if f.is_infinite() {
                if f.is_sign_positive() {
                    "'Infinity'".to_string()
                } else {
                    "'-Infinity'".to_string()
                }
            } else {
                format_f64_for_sql(*f)
            }
        }
        SqlValue::Float(f) => {
            if f.is_nan() {
                "'NaN'".to_string()
            } else if f.is_infinite() {
                if f.is_sign_positive() {
                    "'Infinity'".to_string()
                } else {
                    "'-Infinity'".to_string()
                }
            } else {
                format_f32_for_sql(*f)
            }
        }
        SqlValue::Real(f) => {
            // Real is now f64 (SQLite REAL is 8-byte IEEE float)
            if f.is_nan() {
                "'NaN'".to_string()
            } else if f.is_infinite() {
                if f.is_sign_positive() {
                    "'Infinity'".to_string()
                } else {
                    "'-Infinity'".to_string()
                }
            } else {
                format_f64_for_sql(*f)
            }
        }
        SqlValue::Double(f) => {
            if f.is_nan() {
                "'NaN'".to_string()
            } else if f.is_infinite() {
                if f.is_sign_positive() {
                    "'Infinity'".to_string()
                } else {
                    "'-Infinity'".to_string()
                }
            } else {
                format_f64_for_sql(*f)
            }
        }
        SqlValue::Character(s) | SqlValue::Varchar(s) => format!("'{}'", s.replace('\'', "''")),
        SqlValue::Boolean(b) => if *b { "TRUE" } else { "FALSE" }.to_string(),
        SqlValue::Date(d) => format!("DATE '{}'", d),
        SqlValue::Time(t) => format!("TIME '{}'", t),
        SqlValue::Timestamp(ts) => format!("TIMESTAMP '{}'", ts),
        SqlValue::Interval(i) => format!("INTERVAL '{}'", i),
        SqlValue::Vector(v) => {
            // Tag the little-endian f32 bytes so dump replay can recover the exact
            // components (including signed zero and NaN payloads).
            let blob = sql_blob_literal(v.iter().flat_map(|f| f.to_le_bytes()));
            format!("vibesql_dump_vector({blob})")
        }
        SqlValue::Blob(b) => sql_blob_literal(b.iter().copied()),
    }
}

fn sql_blob_literal(bytes: impl Iterator<Item = u8>) -> String {
    use std::fmt::Write as _;

    let mut literal = String::from("x'");
    for byte in bytes {
        write!(literal, "{byte:02X}").expect("writing to a String cannot fail");
    }
    literal.push('\'');
    literal
}

/// Format f64 for SQL literal with proper type preservation.
/// Ensures whole numbers like 5200000.0 include the ".0" suffix
/// so they're parsed as REAL, not INTEGER, when the dump is reloaded.
fn format_f64_for_sql(n: f64) -> String {
    // Use ryu for shortest round-trip representation
    let mut buffer = ryu::Buffer::new();
    let s = buffer.format(n);
    s.to_string()
}

/// Format f32 for SQL literal with proper type preservation.
/// Ensures whole numbers like 5200000.0 include the ".0" suffix
/// so they're parsed as REAL, not INTEGER, when the dump is reloaded.
fn format_f32_for_sql(n: f32) -> String {
    // Use ryu for shortest round-trip representation at f32 precision
    let mut buffer = ryu::Buffer::new();
    let s = buffer.format(n);
    s.to_string()
}

#[cfg(test)]
mod tests {
    use crate::Database;

    /// Issue #5940, Cluster A: the SQL dump must exclude temp views and temp
    /// triggers. They are session-scoped, so re-emitting their `CREATE TEMP …`
    /// text would re-materialize them in the next session — a persistence leak.
    /// Non-temp views/triggers must still appear in the dump.
    #[test]
    fn test_sql_dump_excludes_temp_views_and_triggers() {
        let parse = |sql: &str| vibesql_parser::arena_parser::parse_select_to_owned(sql).unwrap();

        let mut db = Database::new();

        // Backing table so the defining SELECTs reference something real.
        let schema = vibesql_catalog::TableSchema::new(
            "t".to_string(),
            vec![vibesql_catalog::ColumnSchema {
                name: "a".to_string(),
                data_type: vibesql_types::DataType::Integer,
                nullable: true,
                default_value: None,
                generated_expr: None,
                collation: None,
                is_exact_integer_type: true,
            }],
        );
        db.create_table_with_identifier(schema, vibesql_catalog::TableIdentifier::new("t", false))
            .unwrap();

        // Persistent view — must appear in the dump.
        db.catalog
            .create_view(vibesql_catalog::ViewDefinition::new_with_sql(
                "v_main".to_string(),
                None,
                parse("SELECT a FROM t"),
                false,
                "CREATE VIEW v_main AS SELECT a FROM t".to_string(),
            ))
            .unwrap();

        // Temp view — must NOT appear in the dump.
        db.catalog
            .create_view(
                vibesql_catalog::ViewDefinition::new_with_sql(
                    "v_temp".to_string(),
                    None,
                    parse("SELECT a FROM t"),
                    false,
                    "CREATE TEMP VIEW v_temp AS SELECT a FROM t".to_string(),
                )
                .with_schema(Some("temp".to_string())),
            )
            .unwrap();

        // Persistent trigger — must appear in the dump.
        db.catalog
            .create_trigger(vibesql_catalog::TriggerDefinition::new_with_sql(
                "tr_main".to_string(),
                vibesql_ast::TriggerTiming::After,
                vibesql_ast::TriggerEvent::Insert,
                "t".to_string(),
                vibesql_ast::TriggerGranularity::Row,
                None,
                vibesql_ast::TriggerAction::RawSql("SELECT 1".to_string()),
                "CREATE TRIGGER tr_main AFTER INSERT ON t BEGIN SELECT 1; END".to_string(),
            ))
            .unwrap();

        // Temp trigger — must NOT appear in the dump.
        db.catalog
            .create_trigger(
                vibesql_catalog::TriggerDefinition::new_with_sql(
                    "tr_temp".to_string(),
                    vibesql_ast::TriggerTiming::After,
                    vibesql_ast::TriggerEvent::Insert,
                    "t".to_string(),
                    vibesql_ast::TriggerGranularity::Row,
                    None,
                    vibesql_ast::TriggerAction::RawSql("SELECT 2".to_string()),
                    "CREATE TEMP TRIGGER tr_temp AFTER INSERT ON t BEGIN SELECT 2; END".to_string(),
                )
                .with_schema(Some("temp".to_string())),
            )
            .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dump.sql");
        db.save_sql_dump(&path).unwrap();
        let dump = std::fs::read_to_string(&path).unwrap();

        assert!(dump.contains("v_main"), "persistent view must appear in dump");
        assert!(dump.contains("tr_main"), "persistent trigger must appear in dump");
        assert!(
            !dump.contains("v_temp"),
            "temp view must NOT appear in the SQL dump, got:\n{dump}"
        );
        assert!(
            !dump.contains("tr_temp"),
            "temp trigger must NOT appear in the SQL dump, got:\n{dump}"
        );
    }

    // ========================================================================
    // write_create_table_ddl typeless-column reconstruction (#6481)
    //
    // Regenerated attached-schema DDL (`write_create_table_ddl`, used by
    // `save_attached_schema_sql_dump`) must preserve the "no declared type"
    // distinction for a column that had none in the original `CREATE TABLE`,
    // instead of defaulting every undeclared-type column to a literal
    // "BLOB" — the process-boundary bug from issue #6481.
    // ========================================================================

    #[test]
    fn test_attached_schema_dump_omits_type_for_typeless_column() {
        let mut db = Database::new();
        db.catalog.attach_database("aux", ":memory:").unwrap();

        let columns = vec![
            vibesql_catalog::ColumnSchema {
                name: "d".to_string(),
                data_type: vibesql_types::DataType::BinaryLargeObject,
                nullable: true,
                default_value: None,
                generated_expr: None,
                collation: None,
                is_exact_integer_type: false,
            },
            vibesql_catalog::ColumnSchema {
                name: "e".to_string(),
                data_type: vibesql_types::DataType::Varchar { max_length: None },
                nullable: true,
                default_value: None,
                generated_expr: None,
                collation: None,
                is_exact_integer_type: false,
            },
        ];
        let mut schema = vibesql_catalog::TableSchema::new("t2".to_string(), columns);
        // Mirrors the stripped (unqualified) form `create_table.rs` stores
        // for an attached-schema table (the `aux.` qualifier is never kept
        // in `sql_source`).
        schema.set_sql_source("CREATE TABLE t2(d, e TEXT)");
        db.create_table_with_identifier(
            schema,
            vibesql_catalog::TableIdentifier::qualified("aux", false, "t2", false),
        )
        .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aux.vbsql");
        db.save_attached_schema_sql_dump("aux", &path).unwrap();
        let dump = std::fs::read_to_string(&path).unwrap();

        // Column `e`'s declared type is reconstructed from `data_type`
        // (`Varchar { max_length: None }`) via `format_column_type`, which
        // always renders the canonical "VARCHAR" spelling rather than
        // preserving the original "TEXT" text from `sql_source` — a
        // pre-existing, unrelated normalization of this reconstruction path
        // (see `typeless_columns_from_sql_source`'s doc comment). This
        // assertion only pins that a *typed* column still gets a concrete,
        // non-empty type token, alongside the typeless column `d` getting
        // none at all.
        assert!(
            dump.contains("CREATE TABLE t2 (d, e VARCHAR)"),
            "typeless column must be emitted with no type token, got:\n{dump}"
        );
        assert!(
            !dump.to_uppercase().contains("BLOB"),
            "typeless column must never be reconstructed as BLOB, got:\n{dump}"
        );
    }

    #[test]
    fn test_attached_schema_dump_keeps_explicit_blob_type() {
        // An explicit `BLOB` declaration must still round-trip as a
        // concrete type, not regress to typeless/empty.
        let mut db = Database::new();
        db.catalog.attach_database("aux", ":memory:").unwrap();

        let columns = vec![vibesql_catalog::ColumnSchema {
            name: "a".to_string(),
            data_type: vibesql_types::DataType::BinaryLargeObject,
            nullable: true,
            default_value: None,
            generated_expr: None,
            collation: None,
            is_exact_integer_type: false,
        }];
        let mut schema = vibesql_catalog::TableSchema::new("t3".to_string(), columns);
        schema.set_sql_source("CREATE TABLE t3(a BLOB)");
        db.create_table_with_identifier(
            schema,
            vibesql_catalog::TableIdentifier::qualified("aux", false, "t3", false),
        )
        .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aux.vbsql");
        db.save_attached_schema_sql_dump("aux", &path).unwrap();
        let dump = std::fs::read_to_string(&path).unwrap();

        assert!(
            dump.contains("CREATE TABLE t3 (a BLOB)"),
            "explicit BLOB declaration must round-trip as BLOB, got:\n{dump}"
        );
    }

    #[test]
    fn test_attached_schema_dump_falls_back_to_typed_without_sql_source() {
        // No `sql_source` (e.g. a programmatically-built schema) must fall
        // back to the pre-#6481 behavior of always emitting a type, rather
        // than guessing a column is typeless.
        let mut db = Database::new();
        db.catalog.attach_database("aux", ":memory:").unwrap();

        let columns = vec![vibesql_catalog::ColumnSchema {
            name: "a".to_string(),
            data_type: vibesql_types::DataType::BinaryLargeObject,
            nullable: true,
            default_value: None,
            generated_expr: None,
            collation: None,
            is_exact_integer_type: false,
        }];
        let schema = vibesql_catalog::TableSchema::new("t4".to_string(), columns);
        db.create_table_with_identifier(
            schema,
            vibesql_catalog::TableIdentifier::qualified("aux", false, "t4", false),
        )
        .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aux.vbsql");
        db.save_attached_schema_sql_dump("aux", &path).unwrap();
        let dump = std::fs::read_to_string(&path).unwrap();

        assert!(
            dump.contains("CREATE TABLE t4 (a BLOB)"),
            "no sql_source must fall back to always emitting a type, got:\n{dump}"
        );
    }

    // ========================================================================
    // strip_schema_qualifier (#6407)
    //
    // The attached-schema dump writer relies on this lexical pass to turn
    // captured, schema-qualified view/trigger SQL text into the
    // schema-relative text a standalone reload target can replay. It is the
    // one place in the round-trip that rewrites user SQL, so its
    // never-touch-a-literal guarantees are asserted directly rather than only
    // through the end-to-end ATTACH tests.
    // ========================================================================

    use super::strip_schema_qualifier as strip;

    #[test]
    fn test_strip_schema_qualifier_removes_every_occurrence() {
        assert_eq!(
            strip("CREATE VIEW aux.v1 AS SELECT aux.t.x FROM aux.t", "aux"),
            "CREATE VIEW v1 AS SELECT t.x FROM t"
        );
    }

    #[test]
    fn test_strip_schema_qualifier_is_case_insensitive() {
        assert_eq!(strip("SELECT * FROM AuX.t", "aux"), "SELECT * FROM t");
        assert_eq!(strip("SELECT * FROM aux.t", "AUX"), "SELECT * FROM t");
    }

    #[test]
    fn test_strip_schema_qualifier_requires_whole_identifier_match() {
        // Only a whole identifier immediately followed by `.` is a qualifier.
        assert_eq!(strip("SELECT * FROM myaux.t", "aux"), "SELECT * FROM myaux.t");
        assert_eq!(strip("SELECT * FROM aux_2.t", "aux"), "SELECT * FROM aux_2.t");
        assert_eq!(strip("SELECT * FROM auxiliary.t", "aux"), "SELECT * FROM auxiliary.t");
        // A bare mention with no following `.` is not a qualifier either.
        assert_eq!(strip("SELECT aux FROM t", "aux"), "SELECT aux FROM t");
    }

    #[test]
    fn test_strip_schema_qualifier_leaves_other_schemas_alone() {
        assert_eq!(
            strip("SELECT * FROM aux.t JOIN other.u ON 1=1", "aux"),
            "SELECT * FROM t JOIN other.u ON 1=1"
        );
    }

    #[test]
    fn test_strip_schema_qualifier_never_edits_string_literals() {
        // A qualifier-shaped substring inside a string literal is data, not
        // SQL — rewriting it would silently corrupt the user's values.
        assert_eq!(
            strip("SELECT * FROM aux.t WHERE label = 'aux.t is the source'", "aux"),
            "SELECT * FROM t WHERE label = 'aux.t is the source'"
        );
        // `''`-doubling inside the literal must not be read as the end of the
        // span (which would leave the tail unprotected).
        assert_eq!(strip("SELECT 'it''s aux.t' FROM aux.t", "aux"), "SELECT 'it''s aux.t' FROM t");
    }

    #[test]
    fn test_strip_schema_qualifier_never_edits_quoted_identifiers() {
        // AMENDED by #6708 (2026-09-21): a quoted schema qualifier IS now
        // stripped when its content matches the schema name. The original
        // contract ("this engine's own DDL reconstruction never emits one")
        // was falsified by the preserved-SQL path: a trigger's verbatim
        // `sql_definition` keeps the qualifier exactly as the user wrote it
        // (`CREATE TRIGGER "ON".trig4 ...`, `'on'.trig5 ...`), and the
        // attached-db dump reloads into a session where that schema does not
        // exist (the file IS the schema) — keeping the qualifier fails the
        // reload with a spurious "unknown database" (measured: the
        // alter-3.2.9 round-trip). Quoted spans that do not match the schema
        // name remain verbatim:
        assert_eq!(strip(r#"SELECT * FROM "other".t"#, "aux"), r#"SELECT * FROM "other".t"#);
        assert_eq!(strip("SELECT * FROM `other`.t", "aux"), "SELECT * FROM `other`.t");
        // A column literally named `aux.x` via quoting is untouched, while an
        // unquoted qualifier in the same statement still goes.
        assert_eq!(strip(r#"SELECT "aux.x" FROM aux.t"#, "aux"), r#"SELECT "aux.x" FROM t"#);
    }

    #[test]
    fn test_strip_schema_qualifier_preserves_non_ascii_text() {
        // Regression guard: a byte-wise `byte as char` copy decodes UTF-8
        // continuation bytes as Latin-1 and mojibakes any non-ASCII text.
        let sql = "SELECT * FROM aux.t WHERE name = 'café ☕ Ünïcödé'";
        assert_eq!(strip(sql, "aux"), "SELECT * FROM t WHERE name = 'café ☕ Ünïcödé'");
        // …including outside quotes, where the identifier scanner runs.
        assert_eq!(strip("-- café note\nSELECT 1", "aux"), "-- café note\nSELECT 1");
    }

    #[test]
    fn test_strip_schema_qualifier_no_op_when_schema_absent() {
        let sql = "CREATE VIEW v1 AS SELECT x FROM t WHERE x > 0";
        assert_eq!(strip(sql, "aux"), sql);
    }

    #[test]
    fn strip_schema_qualifier_also_strips_an_alias_matching_the_schema_name() {
        // Documented limitation, pinned so it is known rather than accidental
        // (#6476 review note 1): the scan is lexical, so a *table alias* that
        // happens to equal the schema name is indistinguishable from a real
        // schema qualifier and is stripped too.
        assert_eq!(strip("SELECT aux.x FROM t AS aux", "aux"), "SELECT x FROM t AS aux");
        // The alias in the FROM clause itself is left intact — only the
        // `alias.` *prefix* on a column reference is removed.
        assert_eq!(
            strip("SELECT aux.x, b.y FROM t AS aux JOIN u AS b ON aux.x = b.x", "aux"),
            "SELECT x, b.y FROM t AS aux JOIN u AS b ON x = b.x"
        );
    }

    #[test]
    fn strip_schema_qualifier_strips_quoted_qualifier_forms() {
        // #6708: a schema qualifier written in any of SQLite's four quoting
        // forms must be elided exactly like the bare form — the attached-db
        // dump reloads into a session where that schema does not exist (the
        // file IS the schema), so keeping the qualifier fails the reload with
        // a spurious "unknown database".
        assert_eq!(
            strip("CREATE TRIGGER 'on'.trig5 AFTER INSERT ON t1 BEGIN SELECT 1; END", "on"),
            "CREATE TRIGGER trig5 AFTER INSERT ON t1 BEGIN SELECT 1; END"
        );
        assert_eq!(
            strip("CREATE TRIGGER \"ON\".trig4 AFTER INSERT ON 'ON' BEGIN SELECT 1; END", "on"),
            "CREATE TRIGGER trig4 AFTER INSERT ON 'ON' BEGIN SELECT 1; END"
        );
        assert_eq!(strip("CREATE INDEX `on`.i1 ON t1(a)", "on"), "CREATE INDEX i1 ON t1(a)");
        assert_eq!(strip("CREATE INDEX [on].i2 ON t1(a)", "on"), "CREATE INDEX i2 ON t1(a)");
        // A quoted span NOT matching the schema name, or not followed by '.',
        // is copied verbatim — including string literals in trigger bodies.
        assert_eq!(strip("INSERT INTO t VALUES ('on')", "on"), "INSERT INTO t VALUES ('on')");
        assert_eq!(strip("SELECT 'off'.x", "on"), "SELECT 'off'.x");
        // Doubled-delimiter escapes inside the qualifier unescape before the
        // comparison: 'o''n' is the identifier `o'n` (embedded apostrophe),
        // so it matches a schema spelled the same way — not `on`.
        assert_eq!(strip("CREATE TRIGGER 'o''n'.tr FROM t", "o'n"), "CREATE TRIGGER tr FROM t");
        assert_eq!(
            strip("CREATE TRIGGER 'o''n'.tr FROM t", "on"),
            "CREATE TRIGGER 'o''n'.tr FROM t"
        );
    }

    #[test]
    fn strip_schema_qualifier_rewrites_inside_comments() {
        // Documented limitation, pinned (#6476 review note 2): `--` and
        // `/* */` are not treated as spans, so a qualifier inside a comment
        // is rewritten like any other occurrence. Cosmetic — the comment text
        // changes, the statement's meaning does not.
        assert_eq!(
            strip("-- reads aux.t\nSELECT x FROM aux.t", "aux"),
            "-- reads t\nSELECT x FROM t"
        );
        assert_eq!(
            strip("SELECT x /* from aux.t */ FROM aux.t", "aux"),
            "SELECT x /* from t */ FROM t"
        );
    }
}
