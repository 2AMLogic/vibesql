use vibesql_ast::{
    visitor::{walk_select, walk_window_spec, ExpressionVisitor, VisitResult},
    Expression, InsertSource, SelectStmt, Statement,
};
use vibesql_types::SqlValue;

use crate::{
    errors::ExecutorError,
    select::{cte::compute_needed_ctes, window::referenced_window_specs},
};

/// Check the probability before execution, including expressions on paths
/// that can produce no rows or never be evaluated.
pub(crate) fn validate_likelihood_calls(stmt: &SelectStmt) -> Result<(), ExecutorError> {
    let mut check = ProbabilityCheck { invalid: false };
    walk_select(&mut check, stmt);
    if check.invalid {
        return Err(ExecutorError::LikelihoodProbability);
    }
    Ok(())
}

pub(crate) fn validate_prepared_likelihood_calls(stmt: &Statement) -> Result<(), ExecutorError> {
    match stmt {
        Statement::Select(select) => validate_likelihood_calls(select),
        Statement::Insert(insert) => {
            let InsertSource::Select(select) = &insert.source else { return Ok(()) };
            if let Some(ctes) = &insert.with_clause {
                for (cte, needed) in ctes.iter().zip(compute_needed_ctes(ctes, select, false)) {
                    if needed {
                        validate_likelihood_calls(&cte.query)?;
                    }
                }
            }
            validate_likelihood_calls(select)
        }
        _ => Ok(()),
    }
}

struct ProbabilityCheck {
    invalid: bool,
}

impl ExpressionVisitor for ProbabilityCheck {
    fn visit_select_ctes(&mut self, stmt: &SelectStmt) {
        if let Some(ctes) = &stmt.with_clause {
            for (cte, needed) in ctes.iter().zip(compute_needed_ctes(ctes, stmt, true)) {
                if needed && !self.invalid {
                    walk_select(self, &cte.query);
                }
            }
        }
    }

    fn should_visit_select_order_by(&self, stmt: &SelectStmt) -> bool {
        stmt.set_operation.is_none()
    }

    fn visit_select_window_definitions(&mut self, stmt: &SelectStmt) -> VisitResult {
        for spec in referenced_window_specs(stmt) {
            if walk_window_spec(self, spec).should_stop() {
                return VisitResult::Stop;
            }
        }
        VisitResult::Continue
    }

    fn pre_visit_expression(&mut self, expr: &Expression) -> VisitResult {
        if let Expression::Function { name, args, .. } = expr {
            if args.len() == 2
                && name.canonical() == "likelihood"
                && !is_probability_literal(&args[1])
            {
                self.invalid = true;
            }
        }
        if self.invalid {
            VisitResult::Stop
        } else {
            VisitResult::Continue
        }
    }
}

fn is_probability_literal(expr: &Expression) -> bool {
    // The standard and arena parsers use different types for float literals.
    match expr {
        Expression::Literal(SqlValue::Numeric(p) | SqlValue::Double(p) | SqlValue::Real(p)) => {
            (0.0..=1.0).contains(p)
        }
        Expression::Literal(SqlValue::Float(p)) => (0.0..=1.0).contains(p),
        _ => false,
    }
}
