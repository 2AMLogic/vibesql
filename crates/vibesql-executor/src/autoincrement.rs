//! AUTOINCREMENT bookkeeping via a real `sqlite_sequence` table (issue #6173).
//!
//! SQLite's `AUTOINCREMENT` keyword (only legal on a single-column `INTEGER
//! PRIMARY KEY`, i.e. the rowid alias) guarantees a NULL-inserted rowid is
//! always larger than any rowid the table has EVER held — even across a full
//! `DELETE FROM <table>` and a process restart. A plain (non-AUTOINCREMENT)
//! `INTEGER PRIMARY KEY` has no such guarantee: once every row is deleted, the
//! next NULL insert reuses rowid 1.
//!
//! SQLite implements this by lazily creating a real table, `sqlite_sequence
//! (name, seq)`, the first time any `AUTOINCREMENT` table is created, and
//! maintaining one row per AUTOINCREMENT table: `seq` is the high-water mark
//! (the largest rowid the table has ever held, explicit or auto-generated).
//! VibeSQL mirrors this design exactly — `sqlite_sequence` is a genuine
//! catalog table (not a virtual/computed one), so ordinary `SELECT` / `UPDATE`
//! / `DELETE` against it flow through the normal executor pipeline for free,
//! and its row data persists via the same WAL/snapshot machinery as any user
//! table. Only the lazy creation, the per-INSERT bookkeeping, and the
//! DROP-TABLE cleanup are special-cased here.
//!
//! Reference: <https://sqlite.org/autoinc.html>

use std::sync::LazyLock;

use vibesql_catalog::{ColumnSchema, TableIdentifier, TableSchema};
use vibesql_storage::{Database, Row, Table};
use vibesql_types::{DataType, SqlValue};

use crate::errors::ExecutorError;

/// The reserved system table name (SQLite's own spelling, always lowercase).
pub const SQLITE_SEQUENCE_TABLE: &str = "sqlite_sequence";

/// Whether `name` refers to the `sqlite_sequence` system table (case-insensitive,
/// matching SQLite's identifier folding).
pub fn is_sqlite_sequence_table(name: &str) -> bool {
    name.eq_ignore_ascii_case(SQLITE_SEQUENCE_TABLE)
}

/// Schema for the lazily-created `sqlite_sequence` table.
///
/// SQLite declares both columns with no type at all (`CREATE TABLE
/// sqlite_sequence(name,seq)`), which gives them BLOB/NONE affinity — no
/// coercion is applied to inserted/updated values (verified against sqlite3
/// 3.51.0: `UPDATE sqlite_sequence SET seq='a-string'` stores the literal
/// string, not an error or a coerced 0). VibeSQL's `DataType::BinaryLargeObject`
/// is exactly this "no affinity" passthrough type (used for any column
/// declared without a type, e.g. `CREATE TABLE t(a)` — see
/// `vibesql-parser/src/parser/create/table.rs`), so it round-trips arbitrary
/// values through a normal `UPDATE sqlite_sequence` unchanged.
static STANDARD_SEQUENCE_SCHEMA: LazyLock<TableSchema> = LazyLock::new(|| {
    let mut schema = TableSchema::new(
        SQLITE_SEQUENCE_TABLE.to_string(),
        vec![
            ColumnSchema::new("name".to_string(), DataType::BinaryLargeObject, true),
            ColumnSchema::new("seq".to_string(), DataType::BinaryLargeObject, true),
        ],
    );
    schema.set_sql_source(format!("CREATE TABLE {}(name,seq)", SQLITE_SEQUENCE_TABLE));
    schema
});

/// The schema-qualified physical name of the `sqlite_sequence` table living in
/// `owning_schema` (e.g. `main.sqlite_sequence` or `temp_7.sqlite_sequence`).
///
/// Each database — `main` plus every session's temp schema — keeps its OWN
/// `sqlite_sequence` table, exactly like SQLite (autoinc-4.x). The owning
/// schema is supplied EXPLICITLY by the caller (resolved from the original,
/// possibly-qualified statement text) rather than re-derived here from the
/// bare table name: a bare-name re-resolution re-applies temp-shadows-main and
/// therefore misroutes an explicitly-qualified `INSERT INTO main.t1` to
/// `temp.sqlite_sequence` whenever a same-named table exists in the temp
/// schema (issue #6350). This mirrors [`remove_sequence_entry`]'s API shape,
/// which `drop_table.rs`/`truncate` already use correctly.
fn sequence_table_in(owning_schema: &str) -> String {
    format!("{}.{}", owning_schema, SQLITE_SEQUENCE_TABLE)
}

/// The standard sequence has two nullable, untyped columns and no constraints
/// or indexes. Writes can use the direct storage path in that case.
fn is_standard_sequence(db: &Database, qualified: &str) -> bool {
    db.get_table(qualified).is_some_and(|table| {
        let schema = &table.schema;
        schema.columns == STANDARD_SEQUENCE_SCHEMA.columns
            && schema.storage_format == STANDARD_SEQUENCE_SCHEMA.storage_format
            && schema.primary_key.is_none()
            && schema.unique_constraints.is_empty()
            && schema.check_constraints.is_empty()
            && schema.foreign_keys.is_empty()
            && !schema.strict
            && !schema.without_rowid
            && db.catalog.indexes_for_resolved_table(qualified).next().is_none()
    })
}

/// Customized sequence writes can fail SQL validation after the user table
/// has been written. Arm statement rollback for those writes.
pub(crate) fn insert_needs_sequence_scope(db: &Database, target: &TableIdentifier) -> bool {
    if !db.catalog.get_table_by_identifier(target).is_some_and(|schema| schema.is_autoincrement) {
        return false;
    }
    let owner = db.catalog.resolve_table_schema_name(target.display());
    let owner = owner.as_deref().unwrap_or_else(|| db.catalog.get_current_schema());
    !is_standard_sequence(db, &sequence_table_in(owner))
}

/// Lazily create the `sqlite_sequence` table in `owning_schema` if it does not
/// already exist there. Safe to call unconditionally — a no-op when the table
/// is already present (e.g. a second `CREATE TABLE ... AUTOINCREMENT` in the
/// same schema, or a table reloaded from a snapshot that already created it).
///
/// `owning_schema` is the schema (`main` or a `temp_*` schema) that owns the
/// AUTOINCREMENT table, resolved by the caller from the original (possibly
/// schema-qualified) statement — NOT re-derived from the bare table name here
/// (issue #6350; see [`sequence_table_in`]). A `CREATE TEMP TABLE ...
/// AUTOINCREMENT` issued while the current schema is `main` thus still gets
/// its `sqlite_sequence` in the temp schema (autoinc-4.x).
///
/// Uses [`Database::create_table_with_identifier`] directly, bypassing the
/// user-facing `sqlite_`-prefix reservation guard (`is_reserved_object_name`)
/// that would otherwise reject this name — this is engine-internal DDL, not
/// user-issued. Because that low-level API emits its own WAL `CreateTable` op
/// and inserts into both the catalog and storage, the table persists exactly
/// like any user table (issue #6173's core design point).
pub fn ensure_sqlite_sequence_table(
    database: &mut Database,
    owning_schema: &str,
) -> Result<(), ExecutorError> {
    let qualified = sequence_table_in(owning_schema);
    if database.get_table(&qualified).is_some() {
        return Ok(());
    }
    database
        .create_table_with_identifier(
            STANDARD_SEQUENCE_SCHEMA.clone(),
            TableIdentifier::qualified(owning_schema, false, SQLITE_SEQUENCE_TABLE, false),
        )
        .map_err(|e| ExecutorError::StorageError(e.to_string()))
}

/// SQLite's effective "read `seq` as an integer" semantics for the fallback
/// path used when computing the next AUTOINCREMENT rowid: a valid integer (or
/// an integer-valued real) parses as itself; NULL, a non-numeric TEXT value,
/// or a value that doesn't fit in `i64` (verified against sqlite3 3.51.0:
/// `UPDATE sqlite_sequence SET seq='-12345678901234567890'` — 20 digits,
/// outside `i64` range — behaves exactly like an unparseable value) all
/// return `None`, signaling "ignore me, fall back to the table's actual max
/// rowid" to the caller.
fn parse_seq_value(value: &SqlValue) -> Option<i64> {
    match value {
        SqlValue::Integer(v) | SqlValue::Bigint(v) => Some(*v),
        SqlValue::Smallint(v) => Some(*v as i64),
        SqlValue::Unsigned(v) => i64::try_from(*v).ok(),
        SqlValue::Float(f) => parse_seq_real(f64::from(*f)),
        SqlValue::Real(f) | SqlValue::Double(f) | SqlValue::Numeric(f) => parse_seq_real(*f),
        SqlValue::Varchar(s) | SqlValue::Character(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn parse_seq_real(f: f64) -> Option<i64> {
    // `i64::MAX as f64` rounds up to 2^63, which is out of range.
    (f.fract() == 0.0 && f >= i64::MIN as f64 && f < i64::MAX as f64).then_some(f as i64)
}

/// Resolve the saved layout once per scan and match the exact display name.
fn sequence_name_filter<'a>(table: &Table, name: &'a str) -> impl Fn(&Row) -> bool + Clone + 'a {
    let name_col = table.schema.get_column_index("name");
    move |row| {
        let value = name_col.and_then(|index| row.values.get(index));
        matches!(value, Some(SqlValue::Varchar(s) | SqlValue::Character(s)) if s.as_str() == name)
    }
}

fn lookup_sequence_row<'a>(table: &'a Table, table_display_name: &str) -> Option<(usize, &'a Row)> {
    let matches = sequence_name_filter(table, table_display_name);
    table.scan_live().find(|(_, row)| matches(row))
}

/// A saved definition can give `name` or `seq` a type that rewrites the value
/// (NUMERIC stores `"0123"` as 123; REAL rounds integers above 2^53). Such a
/// counter is lost or lowered, so fail the originating statement, which rolls
/// the write back.
fn ensure_counter_preserved(
    database: &Database,
    seq_table: &str,
    name: &str,
    seq: Option<i64>,
) -> Result<(), ExecutorError> {
    let Some((table, (_, row))) = database
        .get_table(seq_table)
        .and_then(|table| Some((table, lookup_sequence_row(table, name)?)))
    else {
        return Err(ExecutorError::SqliteCompatError(format!(
            "sqlite_sequence cannot store table name {name:?}"
        )));
    };
    match seq {
        Some(seq) if read_sequence_value(table, row) != Some(seq) => Err(
            ExecutorError::SqliteCompatError(format!("sqlite_sequence cannot store value {seq}")),
        ),
        _ => Ok(()),
    }
}

fn read_sequence_value(table: &Table, row: &Row) -> Option<i64> {
    let seq_col = table.schema.get_column_index("seq")?;
    row.values.get(seq_col).and_then(parse_seq_value)
}

/// The `sqlite_sequence.seq` high-water mark for `table_display_name`, or
/// `None` when no row exists yet, or the stored value is NULL/non-numeric/
/// out-of-range (see [`parse_seq_value`]) — either way, "nothing to combine
/// with the table's own max rowid".
///
/// `owning_schema` is the schema the statement's target table actually
/// resolved to (honoring any explicit `main.`/`temp.` qualifier — issue
/// #6350; see [`sequence_table_in`]).
///
/// Used both by [`compute_next_autoincrement_rowid`] (the INTEGER PRIMARY KEY
/// -named-column NULL-fill path in `insert/defaults.rs`) and by the
/// `rowid`/`_rowid_`/`oid` pseudo-column auto-allocation path in
/// `insert/execution.rs` — both paths auto-generate the SAME logical value
/// (the IPK column value IS the rowid) and must agree, or the row's *stored*
/// column value and its *tracked* high-water mark (`Table::max_rowid_signed`,
/// which future allocations read from) silently diverge.
pub fn sequence_high_water_mark(
    database: &Database,
    table_display_name: &str,
    owning_schema: &str,
) -> Option<i64> {
    let table = database.get_table(&sequence_table_in(owning_schema))?;
    let (_, row) = lookup_sequence_row(table, table_display_name)?;
    read_sequence_value(table, row)
}

/// Compute the rowid a NULL/omitted INTEGER PRIMARY KEY insert into an
/// AUTOINCREMENT table must receive.
///
/// SQLite semantics (verified against sqlite3 3.51.0, autoinc.test): the new
/// rowid is `max(table's actual current max rowid, sqlite_sequence.seq) + 1`
/// — NOT simply `sqlite_sequence.seq + 1`. This is what makes a manually
/// lowered `UPDATE sqlite_sequence SET seq=5` a no-op when the table's real
/// max rowid is already higher, while a manually RAISED value (`seq=1234`
/// when the table's max is 124) IS honored. An invalid stored `seq` (NULL, a
/// non-numeric string, or one that doesn't fit `i64`) is ignored — the
/// computation falls back to the table's actual max rowid alone.
///
/// `owning_schema` is the schema the statement's target table actually
/// resolved to (honoring any explicit `main.`/`temp.` qualifier — issue
/// #6350; see [`sequence_table_in`]).
pub fn compute_next_autoincrement_rowid(
    database: &Database,
    storage_table_name: &str,
    table_display_name: &str,
    owning_schema: &str,
) -> Result<i64, ExecutorError> {
    let table_max = database.get_table(storage_table_name).and_then(|t| t.max_rowid_signed());
    let seq_val = sequence_high_water_mark(database, table_display_name, owning_schema);
    let combined = match (table_max, seq_val) {
        (Some(a), Some(b)) => a.max(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => 0,
    };
    combined
        .checked_add(1)
        .ok_or_else(|| ExecutorError::SqliteCompatError("database or disk is full".to_string()))
}

/// Bump (or lazily create) the `sqlite_sequence` entry for `table_display_name`
/// after a successfully-completed INSERT statement against an AUTOINCREMENT
/// table.
///
/// `min_value` is the highest rowid this statement considered assigning to a
/// row of the target table — explicit or auto-generated, and INCLUDING rows
/// later discarded by `OR IGNORE` / `ON CONFLICT DO NOTHING` (SQLite still
/// bumps the sequence for those, verified against sqlite3 3.51.0), or `0` when
/// the statement processed no candidate rows at all (e.g. an `INSERT ...
/// SELECT` whose SELECT yields zero rows still creates a `(table, 0)`
/// sqlite_sequence row on its first successful run — sqlite3 3.51.0,
/// autoinc-9.1). A statement that fails outright (no `OR IGNORE`/`ON CONFLICT`
/// rescue) never reaches this call, so its bookkeeping never happens —
/// matching SQLite's whole-statement rollback.
///
/// The stored value is always `max(existing stored value, min_value)` — a
/// smaller explicit/auto rowid never lowers the tracked high-water mark.
///
/// `owning_schema` is the schema the statement's target table actually
/// resolved to (honoring any explicit `main.`/`temp.` qualifier — issue
/// #6350; see [`sequence_table_in`]).
pub fn bump_sequence_after_insert(
    database: &mut Database,
    table_display_name: &str,
    owning_schema: &str,
    min_value: i64,
) -> Result<(), ExecutorError> {
    ensure_sqlite_sequence_table(database, owning_schema)?;

    // Target the `sqlite_sequence` in the SAME database as the table being
    // inserted into, so a main table's counter never lands in
    // `temp.sqlite_sequence` and vice-versa (autoinc-4.x, issues #6173/#6350).
    let seq_table = sequence_table_in(owning_schema);
    let table = database
        .get_table(&seq_table)
        .ok_or_else(|| ExecutorError::TableNotFound(seq_table.clone()))?;
    let existing = lookup_sequence_row(table, table_display_name);
    let high_water_mark = existing
        .and_then(|(_, row)| read_sequence_value(table, row))
        .unwrap_or(i64::MIN)
        .max(min_value);
    let seq = SqlValue::Integer(high_water_mark);

    if is_standard_sequence(database, &seq_table) {
        let result = if existing.is_some() {
            database
                .update_row_matching(
                    &seq_table,
                    sequence_name_filter(table, table_display_name),
                    vec![("seq", seq)],
                )
                .map(|_| ())
        } else {
            let name = SqlValue::Varchar(arcstr::ArcStr::from(table_display_name));
            database.insert_row(&seq_table, Row::new(vec![name, seq]))
        };
        return result.map_err(ExecutorError::from);
    }

    if let Some((index, row)) = existing {
        let row = row.clone();
        crate::update::update_sequence_column(database, &seq_table, index, row, "seq", seq)?;
    } else {
        let name = SqlValue::Varchar(arcstr::ArcStr::from(table_display_name));
        crate::insert::insert_sequence_counter(database, owning_schema, name, seq)?;
    }
    ensure_counter_preserved(database, &seq_table, table_display_name, Some(high_water_mark))
}

/// Remove the `sqlite_sequence` entry for a dropped or truncated AUTOINCREMENT
/// table (SQLite: `DROP TABLE` on an AUTOINCREMENT table removes its
/// `sqlite_sequence` row, but the `sqlite_sequence` table itself stays
/// behind). A no-op if the owning schema's `sqlite_sequence` doesn't exist (or
/// has no row for this table) — dropping a table before its first successful
/// INSERT is normal.
///
/// `owning_schema` is the schema (`main` or a `temp_*` schema) that held the
/// table, so the row is removed from the correct database's `sqlite_sequence`
/// (autoinc-4.x). It MUST be captured by the caller BEFORE the table is dropped
/// from the catalog, since it can no longer be resolved from the table name
/// afterwards.
pub fn remove_sequence_entry(
    database: &mut Database,
    table_display_name: &str,
    owning_schema: &str,
) -> Result<(), ExecutorError> {
    let seq_table = sequence_table_in(owning_schema);
    let Some(table) = database.get_table(&seq_table) else {
        return Ok(());
    };
    let matches = sequence_name_filter(table, table_display_name);
    // A saved definition may be referenced by foreign keys, so apply their
    // actions as a DELETE would before removing the counter.
    let rows: Vec<Row> =
        table.scan_live().filter(|(_, row)| matches(row)).map(|(_, row)| row.clone()).collect();
    for row in &rows {
        crate::delete::integrity::check_no_child_references(database, &seq_table, row)?;
    }
    // Re-read the table: the foreign key actions above may have changed it.
    if let Some(table) = database.get_table(&seq_table) {
        let matches = sequence_name_filter(table, table_display_name);
        while database.delete_row_matching(&seq_table, &matches)? {}
        crate::expression_index_maintenance::rebuild_expression_indexes_after_compaction(
            database, &seq_table,
        );
        crate::partial_index_maintenance::rebuild_partial_indexes_after_compaction(
            database, &seq_table,
        );
    }
    Ok(())
}

/// Retarget the `sqlite_sequence` row (if any) for a table that has just been
/// renamed via `ALTER TABLE ... RENAME TO ...`, so its AUTOINCREMENT
/// high-water mark survives the rename under the new name.
///
/// Mirrors SQLite's `sqlite3AlterRenameTable` (`alter.c`), which runs `UPDATE
/// sqlite_sequence SET name = %Q WHERE name = %Q` (new, old) unconditionally
/// whenever a `sqlite_sequence` table exists in the renamed table's schema —
/// this nested UPDATE is NOT gated on `legacy_alter_table`, unlike the
/// dependent trigger/view/FK-body rewrite pass RENAME TO also runs. Without
/// it, a renamed AUTOINCREMENT table's `seq` row is silently orphaned under
/// its old name: the next NULL-rowid INSERT can no longer find it via
/// [`lookup_sequence_row`], so AUTOINCREMENT's "never reuse a rowid"
/// guarantee is lost across a rename (alter.test alter-4.3, issue #6174).
///
/// A no-op if the owning schema's `sqlite_sequence` doesn't exist (or has no
/// row for this table) — renaming a table before its first AUTOINCREMENT
/// insert is normal. `owning_schema` is the schema (`main` or a `temp_*`
/// schema) that owned the table both before AND after the rename — `RENAME
/// TO` never moves a table across schemas, only within one.
pub fn rename_sequence_entry(
    database: &mut Database,
    old_display_name: &str,
    new_display_name: &str,
    owning_schema: &str,
) -> Result<(), ExecutorError> {
    let seq_table = sequence_table_in(owning_schema);
    let Some((index, row)) = database
        .get_table(&seq_table)
        .and_then(|table| lookup_sequence_row(table, old_display_name))
    else {
        return Ok(());
    };
    let row = row.clone();
    let name = SqlValue::Varchar(arcstr::ArcStr::from(new_display_name));
    crate::update::update_sequence_column(database, &seq_table, index, row, "name", name)?;
    ensure_counter_preserved(database, &seq_table, new_display_name, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_sqlite_sequence_table() {
        assert!(is_sqlite_sequence_table("sqlite_sequence"));
        assert!(is_sqlite_sequence_table("SQLITE_SEQUENCE"));
        assert!(is_sqlite_sequence_table("Sqlite_Sequence"));
        assert!(!is_sqlite_sequence_table("sqlite_master"));
        assert!(!is_sqlite_sequence_table("t1"));
    }

    #[test]
    fn test_parse_seq_value() {
        assert_eq!(parse_seq_value(&SqlValue::Integer(1234)), Some(1234));
        assert_eq!(parse_seq_value(&SqlValue::Null), None);
        assert_eq!(parse_seq_value(&SqlValue::Varchar(arcstr::ArcStr::from("a-string"))), None);
        assert_eq!(
            parse_seq_value(&SqlValue::Varchar(arcstr::ArcStr::from("-12345678901234567890"))),
            None
        );
        assert_eq!(parse_seq_value(&SqlValue::Varchar(arcstr::ArcStr::from("42"))), Some(42));
    }

    /// Helper: read a `sqlite_sequence` row for `name` from `owning_schema`'s
    /// `sqlite_sequence` table, exactly as the production paths do.
    fn lookup_in(db: &Database, owning_schema: &str, name: &str) -> Option<Option<i64>> {
        let table = db.get_table(&sequence_table_in(owning_schema))?;
        let (_, row) = lookup_sequence_row(table, name)?;
        Some(read_sequence_value(table, row))
    }

    #[test]
    fn test_ensure_sqlite_sequence_table_idempotent() {
        let mut db = Database::new();
        assert!(db.catalog.get_table(SQLITE_SEQUENCE_TABLE).is_none());
        ensure_sqlite_sequence_table(&mut db, "main").unwrap();
        assert!(db.catalog.get_table(SQLITE_SEQUENCE_TABLE).is_some());
        // Calling again must not error (idempotent).
        ensure_sqlite_sequence_table(&mut db, "main").unwrap();
    }

    #[test]
    fn test_bump_sequence_creates_and_upserts() {
        let mut db = Database::new();
        bump_sequence_after_insert(&mut db, "t1", "main", 12).unwrap();
        assert_eq!(lookup_in(&db, "main", "t1"), Some(Some(12)));

        // A smaller explicit value never lowers the tracked max.
        bump_sequence_after_insert(&mut db, "t1", "main", 1).unwrap();
        assert_eq!(lookup_in(&db, "main", "t1"), Some(Some(12)));

        // A larger value raises it.
        bump_sequence_after_insert(&mut db, "t1", "main", 123).unwrap();
        assert_eq!(lookup_in(&db, "main", "t1"), Some(Some(123)));

        // A second table is tracked independently.
        bump_sequence_after_insert(&mut db, "t2", "main", 1).unwrap();
        assert_eq!(lookup_in(&db, "main", "t2"), Some(Some(1)));
        assert_eq!(lookup_in(&db, "main", "t1"), Some(Some(123)));
    }

    #[test]
    fn test_remove_sequence_entry() {
        let mut db = Database::new();
        bump_sequence_after_insert(&mut db, "t1", "main", 5).unwrap();
        bump_sequence_after_insert(&mut db, "t2", "main", 7).unwrap();
        remove_sequence_entry(&mut db, "t1", "main").unwrap();
        assert_eq!(lookup_in(&db, "main", "t1"), None);
        assert_eq!(lookup_in(&db, "main", "t2"), Some(Some(7)));
    }

    #[test]
    fn test_rename_sequence_entry_retargets_row() {
        // ALTER TABLE t1 RENAME TO t2 must carry the AUTOINCREMENT high-water
        // mark over to the new name (alter.test alter-4.3, issue #6174) —
        // without this, the next NULL-rowid insert can no longer find the row
        // and silently restarts numbering from the table's own max rowid.
        let mut db = Database::new();
        bump_sequence_after_insert(&mut db, "t1", "main", 11).unwrap();
        bump_sequence_after_insert(&mut db, "other", "main", 3).unwrap();

        rename_sequence_entry(&mut db, "t1", "t2", "main").unwrap();

        assert_eq!(lookup_in(&db, "main", "t1"), None);
        assert_eq!(lookup_in(&db, "main", "t2"), Some(Some(11)));
        // An unrelated table's row is untouched.
        assert_eq!(lookup_in(&db, "main", "other"), Some(Some(3)));
    }

    #[test]
    fn test_rename_sequence_entry_noop_when_never_autoincrement() {
        // Renaming a table that never had a sqlite_sequence row (or before
        // sqlite_sequence exists at all) must not error or create one.
        let mut db = Database::new();
        rename_sequence_entry(&mut db, "t1", "t2", "main").unwrap();
        assert!(db.catalog.get_table(SQLITE_SEQUENCE_TABLE).is_none());

        bump_sequence_after_insert(&mut db, "unrelated", "main", 1).unwrap();
        rename_sequence_entry(&mut db, "t1", "t2", "main").unwrap();
        assert_eq!(lookup_in(&db, "main", "t2"), None);
        assert_eq!(lookup_in(&db, "main", "unrelated"), Some(Some(1)));
    }

    #[test]
    fn test_bump_sequence_routes_to_explicit_owning_schema() {
        // Same display name tracked independently per owning schema — the
        // explicit `owning_schema` parameter, not any bare-name re-resolution,
        // decides which `sqlite_sequence` receives the bookkeeping (#6350).
        let mut db = Database::new();
        // The session temp schema is created eagerly at connection open.
        let temp_schema = db.catalog.temp_schema_name().to_string();

        bump_sequence_after_insert(&mut db, "t1", "main", 10).unwrap();
        bump_sequence_after_insert(&mut db, "t1", &temp_schema, 20).unwrap();

        assert_eq!(lookup_in(&db, "main", "t1"), Some(Some(10)));
        assert_eq!(lookup_in(&db, &temp_schema, "t1"), Some(Some(20)));

        // Reads are schema-scoped too.
        assert_eq!(sequence_high_water_mark(&db, "t1", "main"), Some(10));
        assert_eq!(sequence_high_water_mark(&db, "t1", &temp_schema), Some(20));
    }
}
