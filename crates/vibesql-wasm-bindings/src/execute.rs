//! DDL, DML, and transaction execution for WASM bindings
//!
//! Delegates statement and script execution to `engine::execute_sql_native`.

use wasm_bindgen::prelude::*;

use crate::{engine, Database};

/// Executes one or more DDL/DML statements and serializes `ExecuteResult` to a `JsValue`.
pub fn execute_statement(db: &mut Database, sql: &str) -> Result<JsValue, String> {
    let result = engine::execute_sql_native(&mut db.db, sql)?;
    serde_wasm_bindgen::to_value(&result).map_err(|e| format!("Serialization error: {}", e))
}
