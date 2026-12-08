//! Unified SQL dispatch, multi-statement script splitter, and Glass-Box `ExplainExecutor` inspector
//! for VibeSQL WebAssembly bindings.
//!
//! All core logic in this module operates on pure Rust types (`Result<T, String>`) so it can be
//! exercised both natively under `cargo test -p vibesql-wasm-bindings` and across the WASM boundary
//! via `serde-wasm-bindgen`.

use serde::{Deserialize, Serialize};
use vibesql_ast::{ExplainFormat, ExplainStmt, Statement};
use vibesql_parser::parse_with_arena_fallback;

use crate::{ExecuteResult, QueryResult};

/// Output of a single statement inside a multi-statement `run(sql)` script.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatementOutput {
    /// Original SQL text of this statement.
    pub sql: String,
    /// `"query"` when `columns`/`rows` carry a result table, `"execute"` for DDL/DML status.
    pub kind: String,
    /// Column headers (non-empty when `kind == "query"`).
    pub columns: Vec<String>,
    /// JSON-encoded row arrays (matching `QueryResult::rows`).
    pub rows: Vec<String>,
    /// Number of rows returned in `rows`.
    pub row_count: usize,
    /// Number of rows mutated by DML (`INSERT`, `UPDATE`, `DELETE`, `TRUNCATE`).
    pub rows_affected: usize,
    /// Status message for DDL/DML/transaction statements.
    pub message: Option<String>,
}

/// Sub-plan for a `WITH [RECURSIVE]` Common Table Expression.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CteExplainOutput {
    /// CTE identifier.
    pub name: String,
    /// True when declared with `WITH RECURSIVE`.
    pub recursive: bool,
    /// SQLite-style `EXPLAIN QUERY PLAN` tree for the CTE body.
    pub eqp: String,
    /// Physical operator tree for the CTE body.
    pub plan_tree: String,
}

/// Single VDBE-style virtual machine instruction emitted by `ExplainResult::to_sqlite_vm()`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VmInstructionDto {
    pub addr: usize,
    pub opcode: String,
    pub p1: i32,
    pub p2: i32,
    pub p3: i32,
    pub p4: String,
    pub p5: i32,
    pub comment: String,
}

/// Complete Glass-Box X-ray payload returned by `Database::explain(sql)`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExplainOutput {
    /// True when an explainable statement (`SELECT`/`WITH`, `INSERT`, `UPDATE`, `DELETE`,
    /// `EXPLAIN`) was found.
    pub supported: bool,
    /// SQL text of the explained statement.
    pub target_sql: String,
    /// SQLite-compatible `EXPLAIN QUERY PLAN` tree (`QUERY PLAN\n`--SCAN ...`).
    pub eqp: String,
    /// PostgreSQL-style physical operator tree (`Select\n  -> Index Scan ...`).
    pub plan_tree: String,
    /// JSON representation of the physical operator tree.
    pub plan_json: String,
    /// Sub-plans for any `WITH [RECURSIVE]` CTEs attached to the query.
    pub cte_plans: Vec<CteExplainOutput>,
    /// VDBE-style virtual machine bytecode program.
    pub bytecode: Vec<VmInstructionDto>,
    /// Informational message when the input contains only DDL/transaction statements.
    pub message: Option<String>,
}

/// Split a SQL script into individual statements while respecting:
/// - Single-line `--` comments
/// - Multi-line `/* ... */` comments (preserved verbatim for optimizer hints like `/* COLUMNAR */`)
/// - Single-quoted string literals (`'...'` with `''` escaping)
/// - Double-quoted delimited identifiers (`"..."` with `""` escaping)
/// - SQLite bracket-quoted identifiers (`[...]`)
/// - `CREATE TRIGGER ... BEGIN ... [CASE ... END] ... END;` compound bodies vs `BEGIN
///   [TRANSACTION];`
pub fn split_sql_statements(script: &str) -> Vec<String> {
    let mut statements = Vec::new();
    let mut current_statement = String::new();
    let mut in_string = false;
    let mut in_double_quote = false;
    let mut in_bracket = false;
    let mut in_multiline_comment = false;
    let mut begin_depth: u32 = 0;
    let mut case_depth: u32 = 0;
    let mut chars = script.chars().peekable();

    while let Some(ch) = chars.next() {
        let in_quoted_ident = in_double_quote || in_bracket;

        if !in_string
            && !in_quoted_ident
            && !in_multiline_comment
            && ch == '/'
            && chars.peek() == Some(&'*')
        {
            current_statement.push(ch);
            current_statement.push('*');
            chars.next();
            in_multiline_comment = true;
            continue;
        }

        if in_multiline_comment {
            current_statement.push(ch);
            if ch == '*' && chars.peek() == Some(&'/') {
                current_statement.push('/');
                chars.next();
                in_multiline_comment = false;
            }
            continue;
        }

        if !in_string && !in_quoted_ident && ch == '-' && chars.peek() == Some(&'-') {
            for c in chars.by_ref() {
                if c == '\n' {
                    current_statement.push(c);
                    break;
                }
            }
            continue;
        }

        if !in_string && !in_bracket && ch == '"' {
            current_statement.push(ch);
            if in_double_quote && chars.peek() == Some(&'"') {
                chars.next();
                current_statement.push('"');
                continue;
            }
            in_double_quote = !in_double_quote;
            continue;
        }

        if !in_string && !in_double_quote && ch == '[' && !in_bracket {
            in_bracket = true;
            current_statement.push(ch);
            continue;
        }
        if in_bracket && ch == ']' {
            in_bracket = false;
            current_statement.push(ch);
            continue;
        }

        if ch == '\'' && !in_double_quote && !in_bracket {
            current_statement.push(ch);
            if in_string && chars.peek() == Some(&'\'') {
                chars.next();
                current_statement.push('\'');
                continue;
            }
            in_string = !in_string;
            continue;
        }

        if !in_string && !in_double_quote && !in_bracket && ch.is_ascii_alphabetic() {
            let prev_is_ident = current_statement
                .chars()
                .last()
                .is_some_and(|p| p.is_ascii_alphanumeric() || p == '_');
            current_statement.push(ch);

            if !prev_is_ident {
                let rest: String = chars.clone().take_while(|c| c.is_ascii_alphabetic()).collect();
                let next_after_word = chars.clone().nth(rest.len());
                let word_boundary =
                    !next_after_word.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');

                if word_boundary {
                    let word = format!("{}{}", ch, rest).to_uppercase();
                    if word == "BEGIN" {
                        let prefix_upper =
                            current_statement[..current_statement.len() - 1].to_uppercase();
                        let in_body_context = prefix_upper
                            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                            .any(|w| matches!(w, "TRIGGER" | "PROCEDURE" | "FUNCTION"));
                        if in_body_context {
                            for _ in 0..rest.len() {
                                if let Some(c) = chars.next() {
                                    current_statement.push(c);
                                }
                            }
                            let mut peek_chars = chars.clone();
                            while peek_chars.clone().next().is_some_and(|c| c.is_whitespace()) {
                                peek_chars.next();
                            }
                            let next_word: String = peek_chars
                                .clone()
                                .take_while(|c| c.is_ascii_alphabetic())
                                .collect();
                            let is_transaction = peek_chars.clone().next() == Some(';')
                                || next_word.eq_ignore_ascii_case("TRANSACTION")
                                || next_word.eq_ignore_ascii_case("DEFERRED")
                                || next_word.eq_ignore_ascii_case("IMMEDIATE")
                                || next_word.eq_ignore_ascii_case("EXCLUSIVE");
                            if !is_transaction {
                                begin_depth += 1;
                            }
                        }
                        continue;
                    } else if word == "CASE" && begin_depth > 0 {
                        for _ in 0..rest.len() {
                            if let Some(c) = chars.next() {
                                current_statement.push(c);
                            }
                        }
                        case_depth += 1;
                        continue;
                    } else if word == "END" && begin_depth > 0 {
                        for _ in 0..rest.len() {
                            if let Some(c) = chars.next() {
                                current_statement.push(c);
                            }
                        }
                        if case_depth > 0 {
                            case_depth -= 1;
                        } else {
                            begin_depth -= 1;
                        }
                        continue;
                    }
                }
            }
            continue;
        }

        if !in_string && !in_double_quote && !in_bracket && ch == ';' {
            if begin_depth == 0 {
                let trimmed = current_statement.trim();
                if !trimmed.is_empty() && trimmed.chars().any(|c| c != ';' && !c.is_whitespace()) {
                    statements.push(trimmed.to_string());
                }
                current_statement.clear();
            } else {
                current_statement.push(ch);
            }
            continue;
        }

        current_statement.push(ch);
    }

    let trimmed = current_statement.trim();
    if !trimmed.is_empty() && trimmed.chars().any(|c| c != ';' && !c.is_whitespace()) {
        statements.push(trimmed.to_string());
    }

    statements
}

/// Convert a slice of `vibesql_storage::Row` values into JSON-encoded row strings.
pub fn encode_rows_as_json(rows: &[vibesql_storage::Row]) -> Vec<String> {
    rows.iter()
        .map(|row| {
            let json_values: Vec<serde_json::Value> =
                row.values.iter().map(sql_value_to_json).collect();
            serde_json::to_string(&json_values).unwrap_or_else(|_| "[]".to_string())
        })
        .collect()
}

fn sql_value_to_json(v: &vibesql_types::SqlValue) -> serde_json::Value {
    match v {
        vibesql_types::SqlValue::Integer(i) => serde_json::Value::Number((*i).into()),
        vibesql_types::SqlValue::Smallint(i) => serde_json::Value::Number((*i).into()),
        vibesql_types::SqlValue::Bigint(i) => serde_json::Value::Number((*i).into()),
        vibesql_types::SqlValue::Unsigned(u) => serde_json::Value::Number((*u).into()),
        vibesql_types::SqlValue::Float(f) => serde_json::Number::from_f64(*f as f64)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        vibesql_types::SqlValue::Real(f) => serde_json::Number::from_f64(*f as f64)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        vibesql_types::SqlValue::Double(f) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        vibesql_types::SqlValue::Varchar(s) | vibesql_types::SqlValue::Character(s) => {
            let rendered = match s.find('\0') {
                Some(nul_idx) => &s[..nul_idx],
                None => s.as_ref(),
            };
            serde_json::Value::String(rendered.to_string())
        }
        vibesql_types::SqlValue::Boolean(b) => serde_json::Value::Bool(*b),
        vibesql_types::SqlValue::Numeric(n) => serde_json::Number::from_f64(*n)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        vibesql_types::SqlValue::Date(d) => serde_json::Value::String(d.to_string()),
        vibesql_types::SqlValue::Time(t) => serde_json::Value::String(t.to_string()),
        vibesql_types::SqlValue::Timestamp(ts) => serde_json::Value::String(ts.to_string()),
        vibesql_types::SqlValue::Interval(i) => serde_json::Value::String(i.to_string()),
        vibesql_types::SqlValue::Vector(v) => serde_json::Value::Array(
            v.iter()
                .map(|f| {
                    serde_json::Number::from_f64(*f as f64)
                        .map(serde_json::Value::Number)
                        .unwrap_or(serde_json::Value::Null)
                })
                .collect(),
        ),
        vibesql_types::SqlValue::Blob(b) => {
            let hex: String = b.iter().map(|byte| format!("{:02X}", byte)).collect();
            serde_json::Value::String(format!("x'{}'", hex))
        }
        vibesql_types::SqlValue::Null => serde_json::Value::Null,
    }
}

fn parse_statement(sql: &str) -> Result<Statement, String> {
    let stmt = parse_with_arena_fallback(sql).map_err(|e| format!("{}", e))?;
    Ok(vibesql_executor::fill_unbound_placeholders_with_null(stmt))
}

fn format_explain_statement_as_query(
    db: &vibesql_storage::Database,
    explain_stmt: &ExplainStmt,
) -> Result<(Vec<String>, Vec<String>), String> {
    let explain_result = vibesql_executor::ExplainExecutor::execute(explain_stmt, db)
        .map_err(|e| format!("{}", e))?;

    if explain_stmt.query_plan {
        let eqp = explain_result.to_sqlite_eqp();
        let rows: Vec<String> = eqp
            .lines()
            .map(|line| {
                serde_json::to_string(&vec![serde_json::Value::String(line.to_string())])
                    .unwrap_or_else(|_| "[]".to_string())
            })
            .collect();
        Ok((vec!["detail".to_string()], rows))
    } else if matches!(explain_stmt.format, ExplainFormat::Json) {
        let json_plan = explain_result.to_json();
        let row = serde_json::to_string(&vec![serde_json::Value::String(json_plan)])
            .unwrap_or_else(|_| "[]".to_string());
        Ok((vec!["QUERY PLAN".to_string()], vec![row]))
    } else {
        let vm_output = explain_result.to_sqlite_vm();
        let columns: Vec<String> = vibesql_executor::SqliteVmOutput::column_names()
            .into_iter()
            .map(str::to_string)
            .collect();
        let rows: Vec<String> = vm_output
            .to_rows()
            .into_iter()
            .map(|row| {
                let vals: Vec<serde_json::Value> =
                    row.into_iter().map(serde_json::Value::String).collect();
                serde_json::to_string(&vals).unwrap_or_else(|_| "[]".to_string())
            })
            .collect();
        Ok((columns, rows))
    }
}

/// Execute a read-only query (`SELECT`, `WITH ... SELECT`, `VALUES`, `EXPLAIN`, `SHOW TABLES`,
/// `DESCRIBE`) against an immutable `Database`.
pub fn query_sql_native(db: &vibesql_storage::Database, sql: &str) -> Result<QueryResult, String> {
    let statements = split_sql_statements(sql);
    let target_sql = statements.last().map(String::as_str).unwrap_or_else(|| sql.trim());
    if target_sql.is_empty() {
        return Err("Empty SQL query".to_string());
    }

    let stmt = parse_statement(target_sql)?;
    match stmt {
        Statement::Select(select_stmt) => {
            let select_executor = vibesql_executor::SelectExecutor::new(db);
            let result = select_executor
                .execute_with_columns(&select_stmt)
                .map_err(|e| format!("{}", e))?;
            let row_strings = encode_rows_as_json(&result.rows);
            let row_count = row_strings.len();
            Ok(QueryResult { columns: result.columns, rows: row_strings, row_count })
        }
        Statement::Explain(explain_stmt) => {
            let (columns, rows) = format_explain_statement_as_query(db, &explain_stmt)?;
            let row_count = rows.len();
            Ok(QueryResult { columns, rows, row_count })
        }
        Statement::ShowTables(_) => {
            let tables = db.list_tables();
            let rows: Vec<String> = tables
                .into_iter()
                .map(|t| {
                    serde_json::to_string(&vec![serde_json::Value::String(t)])
                        .unwrap_or_else(|_| "[]".to_string())
                })
                .collect();
            let row_count = rows.len();
            Ok(QueryResult { columns: vec!["table_name".to_string()], rows, row_count })
        }
        Statement::Describe(desc_stmt) => describe_table_as_query(db, &desc_stmt.table_name),
        _ => Err("query() requires a SELECT, WITH, VALUES, EXPLAIN, SHOW, or DESCRIBE statement; use run() or execute() for DDL/DML".to_string()),
    }
}

fn describe_table_as_query(
    db: &vibesql_storage::Database,
    table_name: &str,
) -> Result<QueryResult, String> {
    let table = db
        .get_table(table_name)
        .or_else(|| db.get_table(&table_name.to_uppercase()))
        .ok_or_else(|| format!("Table '{}' not found", table_name))?;

    let rows: Vec<String> = table
        .schema
        .columns
        .iter()
        .map(|col| {
            let vals = vec![
                serde_json::Value::String(col.name.clone()),
                serde_json::Value::String(format!("{:?}", col.data_type)),
                serde_json::Value::Bool(col.nullable),
            ];
            serde_json::to_string(&vals).unwrap_or_else(|_| "[]".to_string())
        })
        .collect();
    let row_count = rows.len();
    Ok(QueryResult {
        columns: vec!["column".to_string(), "type".to_string(), "nullable".to_string()],
        rows,
        row_count,
    })
}

/// Execute a single parsed statement against a mutable `Database`, returning a `StatementOutput`.
fn execute_one_statement(
    db: &mut vibesql_storage::Database,
    stmt_sql: &str,
) -> Result<StatementOutput, String> {
    let stmt = parse_statement(stmt_sql)?;

    match stmt {
        Statement::Select(select_stmt) => {
            let select_executor = vibesql_executor::SelectExecutor::new(db);
            let result =
                select_executor.execute_with_columns(&select_stmt).map_err(|e| format!("{}", e))?;
            let rows = encode_rows_as_json(&result.rows);
            let row_count = rows.len();
            Ok(StatementOutput {
                sql: stmt_sql.to_string(),
                kind: "query".to_string(),
                columns: result.columns,
                rows,
                row_count,
                rows_affected: 0,
                message: None,
            })
        }
        Statement::Explain(explain_stmt) => {
            let (columns, rows) = format_explain_statement_as_query(db, &explain_stmt)?;
            let row_count = rows.len();
            Ok(StatementOutput {
                sql: stmt_sql.to_string(),
                kind: "query".to_string(),
                columns,
                rows,
                row_count,
                rows_affected: 0,
                message: None,
            })
        }
        Statement::ShowTables(_) => {
            let qr = query_sql_native(db, stmt_sql)?;
            Ok(StatementOutput {
                sql: stmt_sql.to_string(),
                kind: "query".to_string(),
                columns: qr.columns,
                rows: qr.rows,
                row_count: qr.row_count,
                rows_affected: 0,
                message: None,
            })
        }
        Statement::Describe(desc_stmt) => {
            let qr = describe_table_as_query(db, &desc_stmt.table_name)?;
            Ok(StatementOutput {
                sql: stmt_sql.to_string(),
                kind: "query".to_string(),
                columns: qr.columns,
                rows: qr.rows,
                row_count: qr.row_count,
                rows_affected: 0,
                message: None,
            })
        }
        Statement::CreateTable(create_stmt) => {
            vibesql_executor::CreateTableExecutor::execute_with_source(
                &create_stmt,
                db,
                Some(stmt_sql),
            )
            .map_err(|e| format!("{}", e))?;
            Ok(exec_out(
                stmt_sql,
                0,
                format!("Table '{}' created successfully", create_stmt.table_name),
            ))
        }
        Statement::DropTable(drop_stmt) => {
            let msg = vibesql_executor::DropTableExecutor::execute(&drop_stmt, db)
                .map_err(|e| format!("{}", e))?;
            Ok(exec_out(stmt_sql, 0, msg))
        }
        Statement::AlterTable(alter_stmt) => {
            let msg = vibesql_executor::AlterTableExecutor::execute_with_source(
                &alter_stmt,
                db,
                Some(stmt_sql),
            )
            .map_err(|e| format!("{}", e))?;
            Ok(exec_out(stmt_sql, 0, msg))
        }
        Statement::TruncateTable(trunc_stmt) => {
            let deleted = vibesql_executor::TruncateTableExecutor::execute(&trunc_stmt, db)
                .map_err(|e| format!("{}", e))?;
            Ok(exec_out(
                stmt_sql,
                deleted,
                format!(
                    "Table '{}' truncated ({} row{} removed)",
                    trunc_stmt.table_names.join(", "),
                    deleted,
                    if deleted == 1 { "" } else { "s" }
                ),
            ))
        }
        Statement::CreateIndex(index_stmt) => {
            let msg = vibesql_executor::CreateIndexExecutor::execute_with_source(
                &index_stmt,
                db,
                Some(stmt_sql),
            )
            .map_err(|e| format!("{}", e))?;
            Ok(exec_out(stmt_sql, 0, msg))
        }
        Statement::DropIndex(drop_stmt) => {
            let msg = vibesql_executor::DropIndexExecutor::execute(&drop_stmt, db)
                .map_err(|e| format!("{}", e))?;
            Ok(exec_out(stmt_sql, 0, msg))
        }
        Statement::CreateView(mut view_stmt) => {
            let view_name = view_stmt.view_name.clone();
            view_stmt.sql_definition = Some(stmt_sql.to_string());
            vibesql_executor::advanced_objects::execute_create_view(&view_stmt, db)
                .map_err(|e| format!("{}", e))?;
            Ok(exec_out(stmt_sql, 0, format!("View '{}' created successfully", view_name)))
        }
        Statement::DropView(drop_stmt) => {
            let view_name = drop_stmt.view_name.clone();
            vibesql_executor::advanced_objects::execute_drop_view(&drop_stmt, db)
                .map_err(|e| format!("{}", e))?;
            Ok(exec_out(stmt_sql, 0, format!("View '{}' dropped successfully", view_name)))
        }
        Statement::Insert(insert_stmt) => {
            let outcome = vibesql_executor::InsertExecutor::execute_returning(db, &insert_stmt)
                .map_err(|e| format!("{}", e))?;
            let row_count = outcome.affected_rows;
            db.set_last_changes_count(row_count);
            db.increment_total_changes_count(row_count);

            let msg = format!(
                "{} row{} inserted into '{}'",
                row_count,
                if row_count == 1 { "" } else { "s" },
                insert_stmt.table_name
            );

            if let Some(ret) = outcome.returning {
                let rows = encode_rows_as_json(&ret.rows);
                let ret_count = rows.len();
                Ok(StatementOutput {
                    sql: stmt_sql.to_string(),
                    kind: "query".to_string(),
                    columns: ret.columns,
                    rows,
                    row_count: ret_count,
                    rows_affected: row_count,
                    message: Some(msg),
                })
            } else {
                Ok(exec_out(stmt_sql, row_count, msg))
            }
        }
        Statement::Update(update_stmt) => {
            let (row_count, returning) =
                vibesql_executor::UpdateExecutor::execute_returning(&update_stmt, db)
                    .map_err(|e| format!("{}", e))?;
            db.set_last_changes_count(row_count);
            db.increment_total_changes_count(row_count);

            let msg = format!(
                "{} row{} updated in '{}'",
                row_count,
                if row_count == 1 { "" } else { "s" },
                update_stmt.table_name
            );

            if let Some(ret) = returning {
                let rows = encode_rows_as_json(&ret.rows);
                let ret_count = rows.len();
                Ok(StatementOutput {
                    sql: stmt_sql.to_string(),
                    kind: "query".to_string(),
                    columns: ret.columns,
                    rows,
                    row_count: ret_count,
                    rows_affected: row_count,
                    message: Some(msg),
                })
            } else {
                Ok(exec_out(stmt_sql, row_count, msg))
            }
        }
        Statement::Delete(delete_stmt) => {
            let (row_count, returning) =
                vibesql_executor::DeleteExecutor::execute_returning(&delete_stmt, db)
                    .map_err(|e| format!("{}", e))?;
            db.set_last_changes_count(row_count);
            db.increment_total_changes_count(row_count);

            let msg = format!(
                "{} row{} deleted from '{}'",
                row_count,
                if row_count == 1 { "" } else { "s" },
                delete_stmt.table_name
            );

            if let Some(ret) = returning {
                let rows = encode_rows_as_json(&ret.rows);
                let ret_count = rows.len();
                Ok(StatementOutput {
                    sql: stmt_sql.to_string(),
                    kind: "query".to_string(),
                    columns: ret.columns,
                    rows,
                    row_count: ret_count,
                    rows_affected: row_count,
                    message: Some(msg),
                })
            } else {
                Ok(exec_out(stmt_sql, row_count, msg))
            }
        }
        Statement::Analyze(analyze_stmt) => {
            let msg = vibesql_executor::AnalyzeExecutor::execute(&analyze_stmt, db)
                .map_err(|e| format!("{}", e))?;
            Ok(exec_out(stmt_sql, 0, msg))
        }
        Statement::Reindex(reindex_stmt) => {
            let msg = vibesql_executor::ReindexExecutor::execute(&reindex_stmt, db)
                .map_err(|e| format!("{}", e))?;
            Ok(exec_out(stmt_sql, 0, msg))
        }
        Statement::Vacuum(vacuum_stmt) => {
            if vacuum_stmt.into_file.is_some() {
                return Err("VACUUM INTO is not supported in WASM".to_string());
            }
            db.vacuum_mvcc().map_err(|e| format!("{}", e))?;
            Ok(exec_out(stmt_sql, 0, "VACUUM completed".to_string()))
        }
        Statement::BeginTransaction(begin_stmt) => {
            let msg = vibesql_executor::BeginTransactionExecutor::execute(&begin_stmt, db)
                .map_err(|e| format!("{}", e))?;
            Ok(exec_out(stmt_sql, 0, msg))
        }
        Statement::Commit(commit_stmt) => {
            let msg = vibesql_executor::CommitExecutor::execute(&commit_stmt, db)
                .map_err(|e| format!("{}", e))?;
            Ok(exec_out(stmt_sql, 0, msg))
        }
        Statement::Rollback(rollback_stmt) => {
            let msg = vibesql_executor::RollbackExecutor::execute(&rollback_stmt, db)
                .map_err(|e| format!("{}", e))?;
            Ok(exec_out(stmt_sql, 0, msg))
        }
        Statement::Savepoint(savepoint_stmt) => {
            let msg = vibesql_executor::SavepointExecutor::execute(&savepoint_stmt, db)
                .map_err(|e| format!("{}", e))?;
            Ok(exec_out(stmt_sql, 0, msg))
        }
        Statement::RollbackToSavepoint(rollback_to_stmt) => {
            let msg = vibesql_executor::RollbackToSavepointExecutor::execute(&rollback_to_stmt, db)
                .map_err(|e| format!("{}", e))?;
            Ok(exec_out(stmt_sql, 0, msg))
        }
        Statement::ReleaseSavepoint(release_stmt) => {
            let msg = vibesql_executor::ReleaseSavepointExecutor::execute(&release_stmt, db)
                .map_err(|e| format!("{}", e))?;
            Ok(exec_out(stmt_sql, 0, msg))
        }
        Statement::CreateRole(create_role_stmt) => {
            let msg = vibesql_executor::RoleExecutor::execute_create_role(&create_role_stmt, db)
                .map_err(|e| format!("{}", e))?;
            Ok(exec_out(stmt_sql, 0, msg))
        }
        Statement::DropRole(drop_role_stmt) => {
            let msg = vibesql_executor::RoleExecutor::execute_drop_role(&drop_role_stmt, db)
                .map_err(|e| format!("{}", e))?;
            Ok(exec_out(stmt_sql, 0, msg))
        }
        Statement::CreateDomain(create_domain_stmt) => {
            let msg =
                vibesql_executor::DomainExecutor::execute_create_domain(&create_domain_stmt, db)
                    .map_err(|e| format!("{}", e))?;
            Ok(exec_out(stmt_sql, 0, msg))
        }
        Statement::DropDomain(drop_domain_stmt) => {
            let msg = vibesql_executor::DomainExecutor::execute_drop_domain(&drop_domain_stmt, db)
                .map_err(|e| format!("{}", e))?;
            Ok(exec_out(stmt_sql, 0, msg))
        }
        Statement::CreateSequence(create_seq_stmt) => {
            vibesql_executor::advanced_objects::execute_create_sequence(&create_seq_stmt, db)
                .map_err(|e| format!("{}", e))?;
            Ok(exec_out(
                stmt_sql,
                0,
                format!("Sequence '{}' created successfully", create_seq_stmt.sequence_name),
            ))
        }
        Statement::DropSequence(drop_seq_stmt) => {
            vibesql_executor::advanced_objects::execute_drop_sequence(&drop_seq_stmt, db)
                .map_err(|e| format!("{}", e))?;
            Ok(exec_out(
                stmt_sql,
                0,
                format!("Sequence '{}' dropped successfully", drop_seq_stmt.sequence_name),
            ))
        }
        Statement::AlterSequence(alter_seq_stmt) => {
            vibesql_executor::advanced_objects::execute_alter_sequence(&alter_seq_stmt, db)
                .map_err(|e| format!("{}", e))?;
            Ok(exec_out(
                stmt_sql,
                0,
                format!("Sequence '{}' altered successfully", alter_seq_stmt.sequence_name),
            ))
        }
        Statement::CreateType(create_type_stmt) => {
            let msg = vibesql_executor::TypeExecutor::execute_create_type(&create_type_stmt, db)
                .map_err(|e| format!("{}", e))?;
            Ok(exec_out(stmt_sql, 0, msg))
        }
        Statement::DropType(drop_type_stmt) => {
            let msg = vibesql_executor::TypeExecutor::execute_drop_type(&drop_type_stmt, db)
                .map_err(|e| format!("{}", e))?;
            Ok(exec_out(stmt_sql, 0, msg))
        }
        Statement::CreateTrigger(create_trigger_stmt) => {
            let name = create_trigger_stmt.trigger_name.clone();
            vibesql_executor::TriggerExecutor::create_trigger_with_sql(
                db,
                &create_trigger_stmt,
                Some(stmt_sql),
            )
            .map_err(|e| format!("{}", e))?;
            Ok(exec_out(stmt_sql, 0, format!("Trigger '{}' created successfully", name)))
        }
        Statement::AlterTrigger(alter_trigger_stmt) => {
            let name = alter_trigger_stmt.trigger_name.clone();
            vibesql_executor::TriggerExecutor::alter_trigger(db, &alter_trigger_stmt)
                .map_err(|e| format!("{}", e))?;
            Ok(exec_out(stmt_sql, 0, format!("Trigger '{}' altered successfully", name)))
        }
        Statement::DropTrigger(drop_trigger_stmt) => {
            let name = drop_trigger_stmt.trigger_name.clone();
            vibesql_executor::TriggerExecutor::drop_trigger(db, &drop_trigger_stmt)
                .map_err(|e| format!("{}", e))?;
            Ok(exec_out(stmt_sql, 0, format!("Trigger '{}' dropped successfully", name)))
        }
        Statement::CreateAssertion(create_stmt) => {
            vibesql_executor::advanced_objects::execute_create_assertion(&create_stmt, db)
                .map_err(|e| format!("{}", e))?;
            Ok(exec_out(
                stmt_sql,
                0,
                format!("Assertion '{}' created successfully", create_stmt.assertion_name),
            ))
        }
        Statement::DropAssertion(drop_stmt) => {
            vibesql_executor::advanced_objects::execute_drop_assertion(&drop_stmt, db)
                .map_err(|e| format!("{}", e))?;
            Ok(exec_out(
                stmt_sql,
                0,
                format!("Assertion '{}' dropped successfully", drop_stmt.assertion_name),
            ))
        }
        Statement::SetVariable(set_var_stmt) => {
            vibesql_executor::SchemaExecutor::execute_set_variable(&set_var_stmt, db)
                .map_err(|e| format!("{}", e))?;
            Ok(exec_out(stmt_sql, 0, "Variable updated".to_string()))
        }
        Statement::Pragma(pragma_stmt) => {
            Ok(exec_out(stmt_sql, 0, format!("PRAGMA {}", pragma_stmt.name)))
        }
        _ => Err(format!("Statement type not supported in WASM: {:?}", stmt)),
    }
}

fn exec_out(stmt_sql: &str, rows_affected: usize, message: String) -> StatementOutput {
    StatementOutput {
        sql: stmt_sql.to_string(),
        kind: "execute".to_string(),
        columns: Vec::new(),
        rows: Vec::new(),
        row_count: 0,
        rows_affected,
        message: Some(message),
    }
}

/// Execute a SQL script containing one or more `;`-separated statements and return structured
/// per-statement outputs (both result sets and DDL/DML messages).
pub fn run_sql_native(
    db: &mut vibesql_storage::Database,
    sql: &str,
) -> Result<Vec<StatementOutput>, String> {
    let statements = split_sql_statements(sql);
    if statements.is_empty() {
        return Ok(Vec::new());
    }

    let mut outputs = Vec::with_capacity(statements.len());
    for stmt_sql in &statements {
        outputs.push(execute_one_statement(db, stmt_sql)?);
    }
    Ok(outputs)
}

/// Backward-compatible `execute(sql)` implementation supporting multi-statement scripts,
/// `CREATE INDEX`, `CREATE VIEW`, `ALTER TABLE`, `UPDATE`, `DELETE`, and graceful handling of
/// `SELECT` / `WITH` / `EXPLAIN` queries without throwing `"Use query() method for SELECT
/// statements"`.
pub fn execute_sql_native(
    db: &mut vibesql_storage::Database,
    sql: &str,
) -> Result<ExecuteResult, String> {
    let outputs = run_sql_native(db, sql)?;
    if outputs.is_empty() {
        return Ok(ExecuteResult {
            rows_affected: 0,
            message: "No statements executed".to_string(),
        });
    }

    if outputs.len() == 1 {
        let out = &outputs[0];
        if out.kind == "query" && out.message.is_none() {
            return Ok(ExecuteResult {
                rows_affected: out.row_count,
                message: format!(
                    "{} row{} returned",
                    out.row_count,
                    if out.row_count == 1 { "" } else { "s" }
                ),
            });
        }
        return Ok(ExecuteResult {
            rows_affected: out.rows_affected,
            message: out.message.clone().unwrap_or_else(|| "Command completed".to_string()),
        });
    }

    let total_affected: usize = outputs.iter().map(|o| o.rows_affected).sum();
    let messages: Vec<String> = outputs
        .iter()
        .map(|o| {
            o.message.clone().unwrap_or_else(|| {
                format!("{} row{} returned", o.row_count, if o.row_count == 1 { "" } else { "s" })
            })
        })
        .collect();

    Ok(ExecuteResult { rows_affected: total_affected, message: messages.join("\n") })
}

/// Inspect the last explainable statement in `sql` using `vibesql_executor::ExplainExecutor`,
/// producing SQLite EQP, the physical operator tree, CTE sub-plans, and VDBE-style VM bytecode.
pub fn explain_sql_native(
    db: &vibesql_storage::Database,
    sql: &str,
) -> Result<ExplainOutput, String> {
    let statements = split_sql_statements(sql);
    if statements.is_empty() {
        return Ok(empty_explain(
            "Enter a SQL query to inspect its execution plan and VM bytecode.",
        ));
    }

    // Walk backwards to find the last explainable statement in a multi-statement script
    // (e.g., `CREATE INDEX ...; WITH ... SELECT ...;` explains the trailing `WITH ... SELECT`).
    let mut target: Option<(String, Statement)> = None;
    for stmt_sql in statements.iter().rev() {
        let parsed = parse_statement(stmt_sql)?;
        let unwrapped = match parsed {
            Statement::Explain(inner) => *inner.statement,
            other => other,
        };
        if matches!(
            unwrapped,
            Statement::Select(_)
                | Statement::Insert(_)
                | Statement::Update(_)
                | Statement::Delete(_)
        ) {
            target = Some((stmt_sql.clone(), unwrapped));
            break;
        }
    }

    let Some((target_sql, stmt)) = target else {
        return Ok(empty_explain(
            "DDL / transaction statement has no scan plan. Include a SELECT, WITH, INSERT, UPDATE, or DELETE statement to inspect its query plan and VM bytecode.",
        ));
    };

    // Collect CTE sub-plans if this is a `WITH [RECURSIVE] ... SELECT` query.
    let mut cte_plans = Vec::new();
    if let Statement::Select(ref select_stmt) = stmt {
        if let Some(ref ctes) = select_stmt.with_clause {
            for cte in ctes {
                let cte_explain_stmt = ExplainStmt {
                    statement: Box::new(Statement::Select(cte.query.clone())),
                    format: ExplainFormat::Text,
                    analyze: false,
                    query_plan: false,
                };
                if let Ok(cte_res) =
                    vibesql_executor::ExplainExecutor::execute(&cte_explain_stmt, db)
                {
                    cte_plans.push(CteExplainOutput {
                        name: cte.name.clone(),
                        recursive: cte.recursive,
                        eqp: cte_res.to_sqlite_eqp(),
                        plan_tree: cte_res.to_text(),
                    });
                }
            }
        }
    }

    let explain_stmt = ExplainStmt {
        statement: Box::new(stmt),
        format: ExplainFormat::Text,
        analyze: false,
        query_plan: false,
    };

    let explain_result = vibesql_executor::ExplainExecutor::execute(&explain_stmt, db)
        .map_err(|e| format!("{}", e))?;

    let eqp = explain_result.to_sqlite_eqp();
    let plan_tree = explain_result.to_text();
    let plan_json = explain_result.to_json();
    let vm = explain_result.to_sqlite_vm();

    let bytecode: Vec<VmInstructionDto> = vm
        .instructions
        .into_iter()
        .map(|inst| VmInstructionDto {
            addr: inst.addr,
            opcode: inst.opcode,
            p1: inst.p1,
            p2: inst.p2,
            p3: inst.p3,
            p4: inst.p4,
            p5: inst.p5,
            comment: inst.comment,
        })
        .collect();

    Ok(ExplainOutput {
        supported: true,
        target_sql,
        eqp,
        plan_tree,
        plan_json,
        cte_plans,
        bytecode,
        message: None,
    })
}

fn empty_explain(msg: &str) -> ExplainOutput {
    ExplainOutput {
        supported: false,
        target_sql: String::new(),
        eqp: String::new(),
        plan_tree: String::new(),
        plan_json: String::new(),
        cte_plans: Vec::new(),
        bytecode: Vec::new(),
        message: Some(msg.to_string()),
    }
}
