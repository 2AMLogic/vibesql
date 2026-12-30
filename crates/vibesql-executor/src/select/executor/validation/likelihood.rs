use vibesql_ast::{
    visitor::{walk_select, ExpressionVisitor, VisitResult},
    Expression, SelectStmt,
};
use vibesql_types::SqlValue;

use crate::{errors::ExecutorError, select::cte::compute_needed_ctes};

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

struct ProbabilityCheck {
    invalid: bool,
}

impl ExpressionVisitor for ProbabilityCheck {
    fn visit_select_ctes(&mut self, stmt: &SelectStmt) {
        if let Some(ctes) = &stmt.with_clause {
            for (cte, needed) in ctes.iter().zip(compute_needed_ctes(ctes, stmt)) {
                if needed && !self.invalid {
                    walk_select(self, &cte.query);
                }
            }
        }
    }

    fn should_visit_select_order_by(&self, stmt: &SelectStmt) -> bool {
        stmt.set_operation.is_none()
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
