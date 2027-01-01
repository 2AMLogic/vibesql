//! Bind compound SELECT ordering terms to result columns without evaluating
//! rows. The query sorter and ALTER's view check use the same binding.

use std::collections::HashMap;

use vibesql_ast::{
    visitor::{transform_expression, ExpressionMutVisitor},
    ColumnIdentifier, Expression, SelectItem, SelectStmt,
};
use vibesql_storage::Database;
use vibesql_types::SqlValue;

use super::cte::{collect_from_sources, CteResult, WildcardSource};

pub(crate) enum OrderByBinding {
    Ordinal(i64),
    Column(usize),
    Unmatched,
    /// A wildcard or a source could not be resolved from the available schema.
    Unresolved,
}

pub(crate) struct CompoundOrderBy<'a> {
    arms: Vec<Arm<'a>>,
}

impl<'a> CompoundOrderBy<'a> {
    pub(crate) fn new(
        stmt: &'a SelectStmt,
        database: &Database,
        ctes: &HashMap<String, CteResult>,
    ) -> Self {
        let arms = std::iter::successors(Some(stmt), |arm| {
            arm.set_operation.as_ref().map(|op| op.right.as_ref())
        })
        .map(|arm| Arm::new(arm, database, ctes))
        .collect();
        Self { arms }
    }

    pub(crate) fn bind(&self, expr: &Expression) -> OrderByBinding {
        let term = strip_collate(expr);
        if let Expression::Literal(SqlValue::Integer(ordinal)) = term {
            return OrderByBinding::Ordinal(*ordinal);
        }

        // SQLite searches each arm in order, trying result names before
        // comparisons to that arm's bound result expressions.
        for arm in &self.arms {
            match arm.bind(term) {
                OrderByBinding::Unmatched => (),
                binding => return binding,
            }
        }
        OrderByBinding::Unmatched
    }
}

pub(crate) fn strip_collate(mut expr: &Expression) -> &Expression {
    while let Expression::Collate { expr: inner, .. } = expr {
        expr = inner;
    }
    expr
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SourceColumn {
    source: usize,
    column: usize,
}

enum Projection<'a> {
    Expression(&'a Expression, Option<&'a str>),
    Column(SourceColumn, Option<&'a str>),
    /// A wildcard column whose position among its source's columns is unknown.
    /// It still counts towards the positions of later projections.
    UnorderedColumn(SourceColumn, Option<&'a str>),
    ValuesColumn(String),
}

impl Projection<'_> {
    fn projected_name<'a>(&'a self, sources: &'a [WildcardSource]) -> Option<&'a str> {
        match self {
            Self::Column(column, None) | Self::UnorderedColumn(column, None) => {
                Some(sources[column.source].columns[column.column].name.as_str())
            }
            Self::Expression(_, alias)
            | Self::Column(_, alias)
            | Self::UnorderedColumn(_, alias) => *alias,
            Self::ValuesColumn(name) => Some(name),
        }
    }
}

struct Arm<'a> {
    sources: Option<Vec<WildcardSource>>,
    projections: Option<Vec<Projection<'a>>>,
}

impl<'a> Arm<'a> {
    fn new(stmt: &'a SelectStmt, database: &Database, ctes: &HashMap<String, CteResult>) -> Self {
        let sources = match &stmt.from {
            Some(from) => collect_from_sources(from, database, ctes),
            None => Some(Vec::new()),
        };
        let projections = Self::projections(stmt, sources.as_deref());
        Self { sources, projections }
    }

    fn projections(
        stmt: &'a SelectStmt,
        sources: Option<&[WildcardSource]>,
    ) -> Option<Vec<Projection<'a>>> {
        if let Some(rows) = &stmt.values {
            let width = rows.first().map_or(0, Vec::len);
            return Some(
                (1..=width)
                    .map(|ordinal| Projection::ValuesColumn(format!("column{ordinal}")))
                    .collect(),
            );
        }

        let mut projections = Vec::new();
        for item in &stmt.select_list {
            let (qualifier, aliases) = match item {
                SelectItem::Expression { expr, alias, .. } => {
                    projections.push(Projection::Expression(strip_collate(expr), alias.as_deref()));
                    continue;
                }
                SelectItem::Wildcard { alias } => (None, alias),
                SelectItem::QualifiedWildcard { qualifier, alias } => {
                    (Some(qualifier.as_str()), alias)
                }
            };
            let mut aliases = aliases.iter().flatten();
            for (source, relation) in sources?.iter().enumerate() {
                if let Some(name) = qualifier {
                    if !matches_qualifier(relation, name) {
                        // A join alias refers to the joined output, whose
                        // wildcard order may differ from the base relations.
                        if is_join_alias(relation, name) {
                            return None;
                        }
                        continue;
                    }
                }
                for (column, definition) in relation.columns.iter().enumerate() {
                    if definition.hidden_for_qualified_star
                        || (qualifier.is_none() && definition.hidden_for_star)
                    {
                        continue;
                    }
                    let projection = if relation.wildcard_order_known {
                        Projection::Column
                    } else {
                        Projection::UnorderedColumn
                    };
                    projections.push(projection(
                        SourceColumn { source, column },
                        aliases.next().map(String::as_str),
                    ));
                }
            }
        }
        Some(projections)
    }

    fn bind(&self, term: &Expression) -> OrderByBinding {
        let Some(projections) = &self.projections else { return OrderByBinding::Unresolved };
        let column_ref = match term {
            Expression::ColumnRef(column) => Some(column),
            _ => None,
        };
        if let Some(column) = column_ref.filter(|column| column.table_canonical().is_none()) {
            // Expanded wildcard names participate in the same left-to-right
            // lookup as explicit aliases. A duplicate name in the FROM
            // sources does not make the preceding output name ambiguous.
            let sources = self.sources.as_deref().unwrap_or_default();
            if let Some((position, projection)) =
                projections.iter().enumerate().find(|(_, projection)| {
                    projection
                        .projected_name(sources)
                        .is_some_and(|name| name.eq_ignore_ascii_case(column.column_canonical()))
                })
            {
                if matches!(projection, Projection::UnorderedColumn(_, None)) {
                    return OrderByBinding::Unresolved;
                }
                return OrderByBinding::Column(position);
            }
        }

        let term_column =
            column_ref.and_then(|column| bind_column(self.sources.as_deref()?, column));
        let mut bound_term = None;
        for (position, projection) in projections.iter().enumerate() {
            let matched = match projection {
                Projection::Expression(expr, _) => {
                    term == *expr
                        || self.sources.as_deref().is_some_and(|sources| {
                            let bound_term =
                                bound_term.get_or_insert_with(|| bind_expression(term, sources));
                            bound_term.as_ref().is_some_and(|bound_term| {
                                bind_expression(expr, sources).as_ref() == Some(bound_term)
                            })
                        })
                }
                Projection::Column(column, _) => term_column == Some(*column),
                // The term names this column, but not a known position. A term
                // naming anything else can still bind in a later arm.
                Projection::UnorderedColumn(column, _) => {
                    if term_column == Some(*column) {
                        return OrderByBinding::Unresolved;
                    }
                    false
                }
                Projection::ValuesColumn(_) => false,
            };
            if matched {
                return OrderByBinding::Column(position);
            }
        }
        if self.sources.is_some() {
            OrderByBinding::Unmatched
        } else {
            OrderByBinding::Unresolved
        }
    }
}

fn matches_qualifier(source: &WildcardSource, table: &str) -> bool {
    source.qualifier.eq_ignore_ascii_case(table)
        || (source.owner.is_some()
            && source
                .qualifier
                .split_once('.')
                .is_some_and(|(_, bare)| bare.eq_ignore_ascii_case(table)))
}

fn is_join_alias(source: &WildcardSource, qualifier: &str) -> bool {
    source.join_aliases.iter().any(|alias| alias.eq_ignore_ascii_case(qualifier))
}

fn bind_column(sources: &[WildcardSource], column: &ColumnIdentifier) -> Option<SourceColumn> {
    let table = column.table_canonical();
    let name = column.column_canonical();
    let candidates = sources.iter().enumerate().filter(|(_, source)| {
        table.is_none_or(|table| matches_qualifier(source, table) || is_join_alias(source, table))
            && column.schema_canonical().is_none_or(|schema| {
                source.owner.as_deref().is_some_and(|owner| {
                    owner.eq_ignore_ascii_case(schema)
                        || (schema == "temp" && vibesql_catalog::Catalog::is_temp_schema(owner))
                })
            })
    });
    let mut declared = candidates.clone().flat_map(|(source, relation)| {
        relation.columns.iter().enumerate().filter_map(move |(index, definition)| {
            (definition.name.eq_ignore_ascii_case(name)
                && (!definition.hidden_for_star
                    || table.is_some_and(|table| matches_qualifier(relation, table))))
            .then_some(SourceColumn { source, column: index })
        })
    });
    if let Some(first) = declared.next() {
        return declared.next().is_none().then_some(first);
    }
    if matches!(name, "rowid" | "_rowid_" | "oid") {
        let mut rowids = candidates.filter_map(|(source, relation)| {
            relation.rowid_index.map(|column| SourceColumn { source, column })
        });
        let first = rowids.next()?;
        return rowids.next().is_none().then_some(first);
    }
    None
}

fn bind_expression(expr: &Expression, sources: &[WildcardSource]) -> Option<Expression> {
    struct BindColumns<'a> {
        sources: &'a [WildcardSource],
        unresolved: bool,
    }

    impl ExpressionMutVisitor for BindColumns<'_> {
        fn visit_select(&mut self, stmt: SelectStmt) -> SelectStmt {
            // Nested SELECTs do not share this arm's local binding scope.
            self.unresolved = true;
            stmt
        }

        fn post_visit_expression(&mut self, expr: Expression) -> Expression {
            if let Expression::ColumnRef(column) = &expr {
                if let Some(bound) = bind_column(self.sources, column) {
                    // Compare using source/column positions instead of the
                    // SQL spellings (e.g. a.b vs b, or rowid vs oid).
                    return Expression::ColumnRef(ColumnIdentifier::qualified(
                        &bound.source.to_string(),
                        false,
                        &bound.column.to_string(),
                        false,
                    ));
                }
                self.unresolved = true;
            }
            expr
        }
    }

    let mut binder = BindColumns { sources, unresolved: false };
    let bound = transform_expression(&mut binder, expr.clone());
    (!binder.unresolved).then_some(bound)
}
