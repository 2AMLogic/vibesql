//! Glass-Box SQL dispatch, CTE, multi-statement script, and `ExplainExecutor` tests.

use crate::engine::{
    execute_sql_native, explain_sql_native, query_sql_native, run_sql_native, split_sql_statements,
};

#[test]
fn test_split_sql_statements_handles_quotes_comments_and_triggers() {
    let script = r#"
        -- Setup table with embedded semicolons in strings and quoted identifiers
        CREATE TABLE "semi;table" (id INTEGER PRIMARY KEY, note TEXT);
        /* Multi-line comment with ; inside */
        INSERT INTO "semi;table" VALUES (1, 'hello; world'), (2, 'it''s; fine');
        CREATE TRIGGER trg_audit AFTER INSERT ON "semi;table"
        BEGIN
            UPDATE "semi;table" SET note = CASE WHEN NEW.id > 0 THEN 'ok;done' ELSE 'no' END WHERE id = NEW.id;
        END;
        BEGIN TRANSACTION;
        SELECT * FROM "semi;table";
        COMMIT;
    "#;

    let stmts = split_sql_statements(script);
    assert_eq!(stmts.len(), 6, "Expected 6 statements, got: {:?}", stmts);
    assert!(stmts[0].starts_with("CREATE TABLE"));
    assert!(stmts[1].contains("INSERT INTO"));
    assert!(stmts[2].contains("CREATE TRIGGER") && stmts[2].ends_with("END"));
    assert_eq!(stmts[3], "BEGIN TRANSACTION");
    assert!(stmts[4].starts_with("SELECT"));
    assert_eq!(stmts[5], "COMMIT");
}

#[test]
fn test_with_cte_and_recursive_cte_work_across_query_execute_and_run() {
    let mut db = vibesql_storage::Database::new();
    run_sql_native(
        &mut db,
        r#"
        CREATE TABLE employees (id INTEGER PRIMARY KEY, name TEXT, manager_id INTEGER, salary INTEGER);
        INSERT INTO employees VALUES
            (1, 'Ada', NULL, 200000),
            (2, 'Grace', 1, 175000),
            (3, 'Margaret', 2, 160000);
        "#,
    )
    .expect("setup failed");

    let recursive_sql = r#"
        WITH RECURSIVE org AS (
            SELECT id, name, 0 AS depth FROM employees WHERE manager_id IS NULL
            UNION ALL
            SELECT e.id, e.name, o.depth + 1
            FROM employees e
            JOIN org o ON e.manager_id = o.id
        )
        SELECT id, name, depth FROM org ORDER BY depth;
    "#;

    // 1. query_sql_native handles WITH RECURSIVE
    let qr = query_sql_native(&db, recursive_sql).expect("WITH RECURSIVE query failed");
    assert_eq!(qr.row_count, 3);
    assert_eq!(qr.columns, vec!["id", "name", "depth"]);

    // 2. execute_sql_native no longer throws "Use query() method for SELECT statements"
    let er = execute_sql_native(&mut db, recursive_sql).expect("execute() on WITH failed");
    assert_eq!(er.rows_affected, 3);
    assert!(er.message.contains("3 rows returned"));

    // 3. run_sql_native returns structured query rows
    let outputs = run_sql_native(&mut db, recursive_sql).expect("run() on WITH failed");
    assert_eq!(outputs.len(), 1);
    assert_eq!(outputs[0].kind, "query");
    assert_eq!(outputs[0].row_count, 3);
}

#[test]
fn test_create_index_create_view_update_delete_and_multi_statement_script() {
    let mut db = vibesql_storage::Database::new();
    let outputs = run_sql_native(
        &mut db,
        r#"
        CREATE TABLE items (id INTEGER PRIMARY KEY, category TEXT, price INTEGER);
        CREATE INDEX idx_items_category ON items(category, price);
        INSERT INTO items VALUES (1, 'ic', 100), (2, 'ic', 250), (3, 'pcb', 80);
        UPDATE items SET price = price + 25 WHERE category = 'ic';
        DELETE FROM items WHERE category = 'pcb';
        CREATE VIEW ic_items AS SELECT id, price FROM items WHERE category = 'ic';
        SELECT id, price FROM ic_items ORDER BY price DESC;
        "#,
    )
    .expect("multi-statement script failed");

    assert_eq!(outputs.len(), 7);
    assert_eq!(outputs[3].rows_affected, 2); // UPDATE
    assert_eq!(outputs[4].rows_affected, 1); // DELETE

    let final_select = outputs.last().unwrap();
    assert_eq!(final_select.kind, "query");
    assert_eq!(final_select.row_count, 2);
    assert_eq!(final_select.rows[0], "[2,275]");
    assert_eq!(final_select.rows[1], "[1,125]");
}

#[test]
fn test_explain_glass_box_exposes_eqp_plan_tree_cte_plans_and_bytecode() {
    let mut db = vibesql_storage::Database::new();
    run_sql_native(
        &mut db,
        r#"
        CREATE TABLE sensors (id INTEGER PRIMARY KEY, zone TEXT, reading DOUBLE);
        CREATE INDEX idx_sensors_zone ON sensors(zone);
        INSERT INTO sensors VALUES (1, 'north', 42.5), (2, 'south', 19.0);
        "#,
    )
    .expect("setup failed");

    // Indexed lookup should surface SEARCH ... USING INDEX in EQP and SeekGE in VM bytecode
    let indexed_explain =
        explain_sql_native(&db, "SELECT id, reading FROM sensors WHERE zone = 'north';")
            .expect("explain failed");
    assert!(indexed_explain.supported);
    assert!(
        indexed_explain.eqp.contains("QUERY PLAN")
            && indexed_explain.eqp.contains("idx_sensors_zone"),
        "Expected index in EQP, got:\n{}",
        indexed_explain.eqp
    );
    assert!(!indexed_explain.plan_tree.is_empty());
    assert!(
        indexed_explain.bytecode.iter().any(|op| op.opcode == "Init")
            && indexed_explain.bytecode.iter().any(|op| op.opcode == "ResultRow"),
        "Expected VDBE bytecode instructions, got: {:?}",
        indexed_explain.bytecode
    );

    // CTE query should also populate cte_plans
    let cte_explain = explain_sql_native(
        &db,
        "WITH north_zone AS (SELECT id, reading FROM sensors WHERE zone = 'north') SELECT * FROM north_zone;",
    )
    .expect("CTE explain failed");
    assert!(cte_explain.supported);
    assert_eq!(cte_explain.cte_plans.len(), 1);
    assert_eq!(cte_explain.cte_plans[0].name, "north_zone");
    assert!(cte_explain.cte_plans[0].eqp.contains("idx_sensors_zone"));

    // Explicit EXPLAIN QUERY PLAN in run_sql_native / query_sql_native works as a query too
    let eqp_qr = query_sql_native(
        &db,
        "EXPLAIN QUERY PLAN SELECT id, reading FROM sensors WHERE zone = 'north';",
    )
    .expect("EXPLAIN QUERY PLAN query() failed");
    assert_eq!(eqp_qr.columns, vec!["detail"]);
    assert!(eqp_qr.rows.iter().any(|r| r.contains("idx_sensors_zone")));
}
