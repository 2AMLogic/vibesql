//! Bind column qualifiers to the names used by scan schemas and predicate planning.
//! An unaliased FROM main.t has one scan key ("main.t") and two SQL spellings
//! for its columns (t.x and main.t.x). An explicit alias replaces the table name.
use std::borrow::Cow;

use vibesql_ast::{
    visitor::{
        transform_expression, transform_select_children, walk_select, ExpressionMutVisitor,
        ExpressionVisitor,
    },
    ColumnIdentifier, Expression, FromClause, SelectItem, SelectStmt,
};
use vibesql_catalog::Catalog;

use super::SelectExecutor;
use crate::ExecutorError;

struct HasQualifiedTable(bool);

impl ExpressionVisitor for HasQualifiedTable {
    fn visit_from_table(&mut self, name: &str) {
        self.0 |= name.contains('.');
    }
}

impl SelectExecutor<'_> {
    pub(super) fn bind_qualified_tables<'a>(
        &self,
        stmt: &'a SelectStmt,
    ) -> Result<Cow<'a, SelectStmt>, ExecutorError> {
        let mut qualified = HasQualifiedTable(false);
        walk_select(&mut qualified, stmt);
        if !qualified.0 {
            return Ok(Cow::Borrowed(stmt));
        }
        let mut binder = Binder {
            catalog: &self.database.catalog,
            scopes: Vec::new(),
            ctes: Vec::new(),
            defer_unknown: self.outer_schema.is_some()
                || self.trigger_context.is_some()
                || self.procedural_context.is_some(),
            error: None,
        };
        let stmt = binder.visit_select(stmt.clone());
        match binder.error {
            Some(error) => Err(error),
            None => Ok(Cow::Owned(stmt)),
        }
    }
}

struct Source {
    /// Base table or view, absent for a derived relation.
    name: Option<String>,
    key: String,
    visible: String,
    column_aliases: Option<Vec<String>>,
}

impl Source {
    fn collect(from: &FromClause, ctes: &[String], sources: &mut Vec<Self>) {
        let (alias, columns) = match from {
            FromClause::Table { name, alias, column_aliases, .. } => {
                let bare = name.split_once('.').map_or(name.as_str(), |(_, table)| table);
                let is_cte = ctes.iter().any(|cte| cte.eq_ignore_ascii_case(name));
                sources.push(Self {
                    name: (!is_cte).then(|| name.clone()),
                    key: alias.as_ref().unwrap_or(name).clone(),
                    visible: alias.as_deref().unwrap_or(bare).to_owned(),
                    column_aliases: column_aliases.clone(),
                });
                return;
            }
            FromClause::Join { left, right, alias, .. } => {
                Self::collect(left, ctes, sources);
                Self::collect(right, ctes, sources);
                let Some(alias) = alias else { return };
                (alias, None)
            }
            FromClause::Values { alias, column_aliases, .. }
            | FromClause::Subquery { alias, column_aliases, .. } => (alias, column_aliases.clone()),
            FromClause::TableFunction { name, alias, column_aliases, .. } => {
                (alias.as_ref().unwrap_or(name), column_aliases.clone())
            }
        };
        sources.push(Self {
            name: None,
            key: alias.clone(),
            visible: alias.clone(),
            column_aliases: columns,
        });
    }

    fn has_column(&self, column: &str, catalog: &Catalog) -> bool {
        if column == "*" {
            return true;
        }
        if let Some(aliases) = &self.column_aliases {
            return aliases.iter().any(|alias| alias.eq_ignore_ascii_case(column));
        }
        // Derived and virtual sources without an explicit column list are
        // validated against their actual schema when the FROM is executed.
        self.name.as_deref().and_then(|name| catalog.get_table(name)).is_none_or(|table| {
            table.get_column_index(column).is_some()
                || (!table.without_rowid && matches!(column, "rowid" | "_rowid_" | "oid"))
        })
    }

    fn in_schema(&self, schema: &str, catalog: &Catalog) -> bool {
        let Some(name) = &self.name else { return false };
        if let Some((owner, _)) = name.split_once('.') {
            return schema.eq_ignore_ascii_case(owner);
        }
        let owner = catalog.resolve_table_schema_name(name).or_else(|| {
            catalog.get_view(name).map(|v| v.schema.clone().unwrap_or_else(|| "main".to_owned()))
        });
        owner.is_some_and(|owner| {
            catalog
                .canonical_schema_name(&owner)
                .eq_ignore_ascii_case(&catalog.canonical_schema_name(schema))
        })
    }
}

fn lookup<'a>(
    scope: &'a [Source],
    catalog: &Catalog,
    col: &ColumnIdentifier,
) -> Result<Option<&'a Source>, ExecutorError> {
    let Some(table) = col.table_canonical() else { return Ok(None) };
    let mut matches = scope.iter().filter(|source| {
        (source.visible.eq_ignore_ascii_case(table)
            || (!col.is_table_quoted() && source.key.eq_ignore_ascii_case(table)))
            && col.schema_canonical().is_none_or(|schema| source.in_schema(schema, catalog))
            && source.has_column(col.column_canonical(), catalog)
    });
    let Some(first) = matches.next() else { return Ok(None) };
    // Same-key duplicates keep the executor's USING/NATURAL JOIN rules.
    if matches.any(|other| !other.key.eq_ignore_ascii_case(&first.key)) {
        return Err(ExecutorError::AmbiguousColumnName { column_name: col.display().to_owned() });
    }
    Ok(Some(first))
}

/// Recover the physical source of a view column so its collation follows
/// the same binding as its value, including through a table alias.
pub(in crate::select) fn qualified_column_source(
    catalog: &Catalog,
    stmt: &SelectStmt,
    col: &ColumnIdentifier,
) -> Option<String> {
    let mut scope = Vec::new();
    let ctes: Vec<_> = stmt.with_clause.iter().flatten().map(|cte| cte.name.clone()).collect();
    Source::collect(stmt.from.as_ref()?, &ctes, &mut scope);
    let source = lookup(&scope, catalog, col).ok()??;
    source.name.clone()
}

struct Binder<'a> {
    catalog: &'a Catalog,
    scopes: Vec<Vec<Source>>,
    ctes: Vec<String>,
    defer_unknown: bool,
    error: Option<ExecutorError>,
}

impl Binder<'_> {
    fn resolve(&self, col: &ColumnIdentifier) -> Result<Option<&str>, ExecutorError> {
        for scope in self.scopes.iter().rev() {
            if let Some(source) = lookup(scope, self.catalog, col)? {
                return Ok(Some(&source.key));
            }
        }
        if self.defer_unknown {
            return Ok(None);
        }
        Err(ExecutorError::NoSuchColumn { column_ref: col.display().to_owned() })
    }
}

impl ExpressionMutVisitor for Binder<'_> {
    fn visit_select(&mut self, mut stmt: SelectStmt) -> SelectStmt {
        // CTE bodies and compound arms are siblings of this FROM scope. Scalar
        // subqueries, by contrast, can correlate to it.
        let cte_depth = self.ctes.len();
        let with = stmt.with_clause.take().map(|ctes| {
            ctes.into_iter()
                .map(|mut cte| {
                    self.ctes.push(cte.name.clone());
                    cte.query = Box::new(self.visit_select(*cte.query));
                    cte
                })
                .collect()
        });
        let compound = stmt.set_operation.take().map(|mut op| {
            op.right = Box::new(self.visit_select(*op.right));
            op
        });
        // Compound ORDER BY resolves against output expressions from every arm.
        let compound_order = if compound.is_some() { stmt.order_by.take() } else { None };
        let mut scope = Vec::new();
        if let Some(from) = &stmt.from {
            Source::collect(from, &self.ctes, &mut scope);
        }
        // t.* includes every matching unaliased schema.t, in FROM order.
        let mut items = Vec::with_capacity(stmt.select_list.len());
        for item in stmt.select_list {
            if let SelectItem::QualifiedWildcard { qualifier, alias } = &item {
                let matches = scope.iter().filter(|s| s.visible.eq_ignore_ascii_case(qualifier));
                if matches.clone().any(|s| !s.key.eq_ignore_ascii_case(qualifier)) {
                    items.extend(matches.map(|s| SelectItem::QualifiedWildcard {
                        qualifier: s.key.clone(),
                        alias: alias.clone(),
                    }));
                    continue;
                }
            }
            items.push(item);
        }
        stmt.select_list = items;
        self.scopes.push(scope);
        let mut stmt = transform_select_children(self, stmt);
        if let Some(items) = compound_order {
            let previous = std::mem::replace(&mut self.defer_unknown, true);
            stmt.order_by = Some(
                items
                    .into_iter()
                    .map(|mut item| {
                        item.expr = transform_expression(self, item.expr);
                        item
                    })
                    .collect(),
            );
            self.defer_unknown = previous;
        }
        self.scopes.pop();
        self.ctes.truncate(cte_depth);
        stmt.with_clause = with;
        stmt.set_operation = compound;
        stmt
    }

    fn post_visit_expression(&mut self, expr: Expression) -> Expression {
        let Expression::ColumnRef(col) = &expr else { return expr };
        let Some(table) = col.table_canonical() else { return expr };
        match self.resolve(col) {
            Ok(Some(key)) if col.is_fully_qualified() || !key.eq_ignore_ascii_case(table) => {
                Expression::ColumnRef(ColumnIdentifier::qualified(
                    key,
                    false,
                    col.column_display(),
                    col.is_column_quoted(),
                ))
            }
            Err(error) => {
                self.error.get_or_insert(error);
                expr
            }
            _ => expr,
        }
    }
}
