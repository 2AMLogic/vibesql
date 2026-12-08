//! Complete binary encoding of a [`TableSchema`] (issue #6900 review).
//!
//! The `CreateTable` WAL schema blob and the checkpoint catalog record carry
//! only columns, the primary key and flags, and rebuild CHECK / FOREIGN KEY
//! constraints, the INTEGER PRIMARY KEY rowid alias, AUTOINCREMENT, STRICT and
//! key collations by re-parsing the verbatim `CREATE TABLE` text
//! (`sql_source`). Several ALTER TABLE variants (ALTER/MODIFY/CHANGE COLUMN,
//! ADD/DROP CONSTRAINT) clear that text, after which those properties could
//! not be rebuilt and were silently lost on reload.
//!
//! This record stores every [`TableSchema`] field directly, so the schema the
//! live engine had is restored exactly, with or without `sql_source`. It is
//! used by the WAL `ReplaceTable` op (format v8) and by the checkpoint catalog
//! (format v21) for tables that have no `sql_source`.
//!
//! Layout (all fields always present, in this order):
//! name; columns (count, then per column: name, type, nullable, default expr?,
//! generated expr?, collation?, exact-INTEGER flag); primary key?; primary-key
//! collations?; unique constraints; unique-constraint collations; CHECK
//! constraints (name + expr); foreign keys; storage format; rowid alias
//! column?; WITHOUT ROWID; STRICT; AUTOINCREMENT; strict types; is-view;
//! sql_source?.

use std::io::{Read, Write};

use vibesql_catalog::{
    ColumnSchema, ForeignKeyConstraint, ReferentialAction, StorageFormat, StrictType, TableSchema,
};

use super::{
    expression::{read_expression, write_expression},
    io::{
        read_bool, read_string, read_u32, read_u8, write_bool, write_string, write_u32, write_u8,
    },
};
use crate::StorageError;

fn write_opt_string<W: Write>(w: &mut W, s: Option<&str>) -> Result<(), StorageError> {
    write_bool(w, s.is_some())?;
    if let Some(s) = s {
        write_string(w, s)?;
    }
    Ok(())
}

fn read_opt_string<R: Read>(r: &mut R) -> Result<Option<String>, StorageError> {
    Ok(if read_bool(r)? { Some(read_string(r)?) } else { None })
}

fn write_opt_expr<W: Write>(
    w: &mut W,
    e: Option<&vibesql_ast::Expression>,
) -> Result<(), StorageError> {
    write_bool(w, e.is_some())?;
    if let Some(e) = e {
        write_expression(w, e)?;
    }
    Ok(())
}

fn read_opt_expr<R: Read>(r: &mut R) -> Result<Option<vibesql_ast::Expression>, StorageError> {
    Ok(if read_bool(r)? { Some(read_expression(r)?) } else { None })
}

fn write_strings<W: Write>(w: &mut W, v: &[String]) -> Result<(), StorageError> {
    write_u32(w, v.len() as u32)?;
    v.iter().try_for_each(|s| write_string(w, s))
}

fn read_strings<R: Read>(r: &mut R) -> Result<Vec<String>, StorageError> {
    let n = read_u32(r)? as usize;
    (0..n).map(|_| read_string(r)).collect()
}

fn write_opt_strings<W: Write>(w: &mut W, v: &[Option<String>]) -> Result<(), StorageError> {
    write_u32(w, v.len() as u32)?;
    v.iter().try_for_each(|s| write_opt_string(w, s.as_deref()))
}

fn read_opt_strings<R: Read>(r: &mut R) -> Result<Vec<Option<String>>, StorageError> {
    let n = read_u32(r)? as usize;
    (0..n).map(|_| read_opt_string(r)).collect()
}

fn write_indices<W: Write>(w: &mut W, v: &[usize]) -> Result<(), StorageError> {
    write_u32(w, v.len() as u32)?;
    v.iter().try_for_each(|&i| write_u32(w, i as u32))
}

fn read_indices<R: Read>(r: &mut R) -> Result<Vec<usize>, StorageError> {
    let n = read_u32(r)? as usize;
    (0..n).map(|_| read_u32(r).map(|i| i as usize)).collect()
}

fn action_tag(a: &ReferentialAction) -> u8 {
    match a {
        ReferentialAction::NoAction => 0,
        ReferentialAction::Restrict => 1,
        ReferentialAction::Cascade => 2,
        ReferentialAction::SetNull => 3,
        ReferentialAction::SetDefault => 4,
    }
}

fn read_action<R: Read>(r: &mut R) -> Result<ReferentialAction, StorageError> {
    Ok(match read_u8(r)? {
        0 => ReferentialAction::NoAction,
        1 => ReferentialAction::Restrict,
        2 => ReferentialAction::Cascade,
        3 => ReferentialAction::SetNull,
        4 => ReferentialAction::SetDefault,
        t => return Err(StorageError::IoError(format!("Invalid referential action tag {t}"))),
    })
}

/// Write the complete record for `schema`.
pub fn write_table_schema_record<W: Write>(
    w: &mut W,
    schema: &TableSchema,
) -> Result<(), StorageError> {
    write_string(w, &schema.name)?;
    write_u32(w, schema.columns.len() as u32)?;
    for col in &schema.columns {
        write_string(w, &col.name)?;
        write_string(w, &crate::persistence::save::format_data_type(&col.data_type))?;
        write_bool(w, col.nullable)?;
        write_opt_expr(w, col.default_value.as_ref())?;
        write_opt_expr(w, col.generated_expr.as_ref())?;
        write_opt_string(w, col.collation.as_deref())?;
        write_bool(w, col.is_exact_integer_type)?;
    }
    write_bool(w, schema.primary_key.is_some())?;
    if let Some(pk) = &schema.primary_key {
        write_strings(w, pk)?;
    }
    write_bool(w, schema.primary_key_collations.is_some())?;
    if let Some(c) = &schema.primary_key_collations {
        write_opt_strings(w, c)?;
    }
    write_u32(w, schema.unique_constraints.len() as u32)?;
    for u in &schema.unique_constraints {
        write_strings(w, u)?;
    }
    write_u32(w, schema.unique_constraint_collations.len() as u32)?;
    for c in &schema.unique_constraint_collations {
        write_opt_strings(w, c)?;
    }
    write_u32(w, schema.check_constraints.len() as u32)?;
    for (name, expr) in &schema.check_constraints {
        write_string(w, name)?;
        write_expression(w, expr)?;
    }
    write_u32(w, schema.foreign_keys.len() as u32)?;
    for fk in &schema.foreign_keys {
        write_opt_string(w, fk.name.as_deref())?;
        write_strings(w, &fk.column_names)?;
        write_indices(w, &fk.column_indices)?;
        write_string(w, &fk.parent_table)?;
        write_strings(w, &fk.parent_column_names)?;
        write_indices(w, &fk.parent_column_indices)?;
        write_u8(w, action_tag(&fk.on_delete))?;
        write_u8(w, action_tag(&fk.on_update))?;
        write_bool(w, fk.is_deferrable)?;
        write_bool(w, fk.initially_deferred)?;
    }
    write_u8(w, matches!(schema.storage_format, StorageFormat::Columnar) as u8)?;
    write_bool(w, schema.rowid_alias_column.is_some())?;
    if let Some(i) = schema.rowid_alias_column {
        write_u32(w, i as u32)?;
    }
    write_bool(w, schema.without_rowid)?;
    write_bool(w, schema.strict)?;
    write_bool(w, schema.is_autoincrement)?;
    write_u32(w, schema.strict_types.len() as u32)?;
    for st in &schema.strict_types {
        write_string(w, st.keyword())?;
    }
    write_bool(w, schema.is_view)?;
    write_opt_string(w, schema.sql_source.as_deref())?;
    Ok(())
}

/// Read a record written by [`write_table_schema_record`].
pub fn read_table_schema_record<R: Read>(r: &mut R) -> Result<TableSchema, StorageError> {
    let name = read_string(r)?;
    let ncols = read_u32(r)? as usize;
    let mut columns = Vec::with_capacity(ncols.min(4096));
    for _ in 0..ncols {
        let col_name = read_string(r)?;
        let data_type = super::catalog::parse_data_type(&read_string(r)?)?;
        let nullable = read_bool(r)?;
        let mut col = ColumnSchema::new(col_name, data_type, nullable);
        col.default_value = read_opt_expr(r)?;
        col.generated_expr = read_opt_expr(r)?;
        col.collation = read_opt_string(r)?;
        col.is_exact_integer_type = read_bool(r)?;
        columns.push(col);
    }
    let mut schema = TableSchema::new(name, columns);
    schema.primary_key = if read_bool(r)? { Some(read_strings(r)?) } else { None };
    schema.primary_key_collations = if read_bool(r)? { Some(read_opt_strings(r)?) } else { None };
    let n = read_u32(r)? as usize;
    schema.unique_constraints = (0..n).map(|_| read_strings(r)).collect::<Result<_, _>>()?;
    let n = read_u32(r)? as usize;
    schema.unique_constraint_collations =
        (0..n).map(|_| read_opt_strings(r)).collect::<Result<_, _>>()?;
    let n = read_u32(r)? as usize;
    schema.check_constraints = (0..n)
        .map(|_| Ok((read_string(r)?, read_expression(r)?)))
        .collect::<Result<_, StorageError>>()?;
    let n = read_u32(r)? as usize;
    let mut fks = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        fks.push(ForeignKeyConstraint {
            name: read_opt_string(r)?,
            column_names: read_strings(r)?,
            column_indices: read_indices(r)?,
            parent_table: read_string(r)?,
            parent_column_names: read_strings(r)?,
            parent_column_indices: read_indices(r)?,
            on_delete: read_action(r)?,
            on_update: read_action(r)?,
            is_deferrable: read_bool(r)?,
            initially_deferred: read_bool(r)?,
        });
    }
    schema.foreign_keys = fks;
    schema.storage_format =
        if read_u8(r)? == 1 { StorageFormat::Columnar } else { StorageFormat::Row };
    schema.rowid_alias_column = if read_bool(r)? { Some(read_u32(r)? as usize) } else { None };
    schema.without_rowid = read_bool(r)?;
    schema.strict = read_bool(r)?;
    schema.is_autoincrement = read_bool(r)?;
    let n = read_u32(r)? as usize;
    schema.strict_types = (0..n)
        .map(|_| {
            let kw = read_string(r)?;
            StrictType::classify(&kw)
                .ok_or_else(|| StorageError::IoError(format!("Invalid STRICT type '{kw}'")))
        })
        .collect::<Result<_, _>>()?;
    schema.is_view = read_bool(r)?;
    schema.sql_source = read_opt_string(r)?;
    Ok(schema)
}

#[cfg(test)]
mod tests {
    use vibesql_types::{DataType, SqlValue};

    use super::*;

    #[test]
    fn test_record_roundtrips_every_field() {
        let mut schema = TableSchema::with_primary_key(
            "Child".to_string(),
            vec![
                ColumnSchema::new("id".to_string(), DataType::Integer, false),
                ColumnSchema::new("pid".to_string(), DataType::Integer, true),
                ColumnSchema::new("v".to_string(), DataType::Varchar { max_length: None }, true),
            ],
            vec!["id".to_string()],
        );
        schema.columns[2].default_value =
            Some(vibesql_ast::Expression::Literal(SqlValue::Integer(7)));
        schema.columns[2].collation = Some("nocase".to_string());
        schema.primary_key_collations = Some(vec![None]);
        schema.unique_constraints = vec![vec!["v".to_string()]];
        schema.unique_constraint_collations = vec![vec![Some("nocase".to_string())]];
        schema.check_constraints =
            vec![("c1".to_string(), vibesql_ast::Expression::Literal(SqlValue::Boolean(true)))];
        schema.foreign_keys = vec![ForeignKeyConstraint {
            name: Some("fk".to_string()),
            column_names: vec!["pid".to_string()],
            column_indices: vec![1],
            parent_table: "p".to_string(),
            parent_column_names: vec!["id".to_string()],
            parent_column_indices: vec![0],
            on_delete: ReferentialAction::Cascade,
            on_update: ReferentialAction::SetNull,
            is_deferrable: true,
            initially_deferred: true,
        }];
        schema.rowid_alias_column = Some(0);
        schema.strict = true;
        schema.is_autoincrement = true;
        schema.strict_types = vec![StrictType::Integer, StrictType::Int, StrictType::Text];

        let mut buf = Vec::new();
        write_table_schema_record(&mut buf, &schema).unwrap();
        let decoded = read_table_schema_record(&mut &buf[..]).unwrap();
        assert_eq!(decoded, schema);
    }
}
