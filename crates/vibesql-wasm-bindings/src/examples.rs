//! Example database loading for WASM bindings
//!
//! This module provides methods to load pre-built example databases
//! that demonstrate SQL features like JOINs, aggregates, and recursive queries.

use wasm_bindgen::prelude::*;

use crate::{engine, Database, ExecuteResult};

/// Loads the Employees example database (hierarchical org structure)
/// Demonstrates recursive queries with WITH RECURSIVE
pub fn load_employees_impl(db: &mut Database) -> Result<JsValue, String> {
    let sql = include_str!("../../../web-demo/examples/employees.sql");

    engine::run_sql_native(&mut db.db, sql)?;

    let result = ExecuteResult {
        rows_affected: 35,
        message: "Employees database loaded successfully (35 employees)".to_string(),
    };

    serde_wasm_bindgen::to_value(&result).map_err(|e| format!("Serialization error: {}", e))
}

/// Loads the Northwind example database (classic sales/orders database)
/// Demonstrates JOINs, aggregates, and relational database concepts
pub fn load_northwind_impl(db: &mut Database) -> Result<JsValue, String> {
    let sql = include_str!("../../../web-demo/examples/northwind.sql");

    engine::run_sql_native(&mut db.db, sql)?;

    let result = ExecuteResult {
        rows_affected: 143,
        message: "Northwind database loaded successfully (5 tables, 143 rows)".to_string(),
    };

    serde_wasm_bindgen::to_value(&result).map_err(|e| format!("Serialization error: {}", e))
}
