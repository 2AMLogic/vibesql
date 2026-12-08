//! Query execution for WASM bindings
//!
//! Delegates read queries (`SELECT`, `WITH ... SELECT`, `VALUES`, `EXPLAIN`, `SHOW`, `DESCRIBE`)
//! to `engine::query_sql_native`.

use wasm_bindgen::prelude::*;

use crate::{engine, Database};

/// Executes a query and serializes its `QueryResult` to a `JsValue`.
pub fn execute_query(db: &Database, sql: &str) -> Result<JsValue, String> {
    let result = engine::query_sql_native(&db.db, sql)?;
    serde_wasm_bindgen::to_value(&result).map_err(|e| format!("Serialization error: {}", e))
}
