//! Schema-qualified DML must read and maintain the target table's explicit
//! (`CREATE INDEX`) indexes, exactly as the unqualified spelling does
//! (issue #6978). `temp.o` used to miss the index owned by the session temp
//! schema: duplicates were accepted and indexed reads returned wrong rows.

use vibesql_executor::{
    CreateIndexExecutor, CreateTableExecutor, DeleteExecutor, ExecutorError, InsertExecutor,
    SelectExecutor, UpdateExecutor,
};
use vibesql_parser::Parser;
use vibesql_storage::Database;
use vibesql_types::SqlValue;

fn run(db: &mut Database, sql: &str) -> Result<(), ExecutorError> {
    match Parser::parse_sql(sql).expect(sql) {
        vibesql_ast::Statement::CreateTable(s) => CreateTableExecutor::execute(&s, db).map(drop),
        vibesql_ast::Statement::CreateIndex(s) => CreateIndexExecutor::execute(&s, db).map(drop),
        vibesql_ast::Statement::Insert(s) => InsertExecutor::execute(db, &s).map(drop),
        vibesql_ast::Statement::Update(s) => UpdateExecutor::execute(&s, db).map(drop),
        vibesql_ast::Statement::Delete(s) => DeleteExecutor::execute(&s, db).map(drop),
        other => panic!("unsupported statement: {other:?}"),
    }
}

fn run_all(db: &mut Database, statements: &[&str]) {
    for sql in statements {
        run(db, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

/// The integers returned by a single-column query, sorted.
fn ints(db: &Database, sql: &str) -> Vec<i64> {
    let vibesql_ast::Statement::Select(stmt) = Parser::parse_sql(sql).expect(sql) else {
        panic!("expected SELECT: {sql}");
    };
    let mut values: Vec<i64> = SelectExecutor::new(db)
        .execute(&stmt)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .iter()
        .map(|row| match row.values[0] {
            SqlValue::Integer(i) | SqlValue::Bigint(i) => i,
            ref other => panic!("{sql}: unexpected value {other:?}"),
        })
        .collect();
    values.sort_unstable();
    values
}

fn temp_table(index_ddl: &str) -> Database {
    let mut db = Database::new();
    run_all(&mut db, &["CREATE TEMP TABLE o(x INTEGER)", index_ddl]);
    db
}

fn assert_unique_violation(db: &mut Database, sql: &str) {
    let error = run(db, sql).expect_err(sql).to_string();
    assert_eq!(error, "UNIQUE constraint failed: o.x", "{sql}");
}

#[test]
fn temp_unique_index_rejects_duplicates_in_every_spelling() {
    for first in ["o", "temp.o"] {
        for second in ["o", "temp.o"] {
            let mut db = temp_table("CREATE UNIQUE INDEX ou ON o(x)");
            run_all(&mut db, &[&format!("INSERT INTO {first} VALUES(1)")]);
            assert_unique_violation(&mut db, &format!("INSERT INTO {second} VALUES(1)"));
            assert_eq!(ints(&db, "SELECT x FROM o"), [1], "{first} then {second}");
        }
    }
}

#[test]
fn temp_unique_index_rejects_duplicates_within_one_insert() {
    let mut db = temp_table("CREATE UNIQUE INDEX ou ON o(x)");
    assert_unique_violation(&mut db, "INSERT INTO temp.o VALUES(1),(1)");
    assert!(ints(&db, "SELECT x FROM o").is_empty());
}

#[test]
fn conflict_clauses_skip_duplicates_through_every_qualifier() {
    for schema in ["temp", "main", "aux"] {
        let mut db = Database::new();
        db.catalog.attach_database("aux", ":memory:").unwrap();
        run_all(
            &mut db,
            &[
                &format!("CREATE TABLE {schema}.o(x INTEGER)"),
                &format!("CREATE UNIQUE INDEX {schema}.ou ON o(x)"),
                &format!("INSERT INTO {schema}.o VALUES(1)"),
                &format!("INSERT OR IGNORE INTO {schema}.o VALUES(1)"),
                &format!("INSERT INTO {schema}.o VALUES(1) ON CONFLICT DO NOTHING"),
            ],
        );
        assert_unique_violation(&mut db, &format!("INSERT INTO {schema}.o VALUES(1)"));
        assert_eq!(ints(&db, &format!("SELECT x FROM {schema}.o")), [1], "{schema}");
    }
}

#[test]
fn temp_qualified_insert_is_visible_to_indexed_reads() {
    let mut db = temp_table("CREATE INDEX n ON o(x)");
    run_all(&mut db, &["INSERT INTO o VALUES(1)", "INSERT INTO temp.o VALUES(2)"]);
    assert_eq!(ints(&db, "SELECT x FROM o WHERE x=2"), [2]);
    assert_eq!(ints(&db, "SELECT x FROM temp.o WHERE x=2"), [2]);
}

#[test]
fn temp_qualified_delete_and_update_leave_no_stale_entries() {
    let mut db = temp_table("CREATE UNIQUE INDEX ou ON o(x)");
    run_all(&mut db, &["INSERT INTO o VALUES(1)", "DELETE FROM temp.o", "INSERT INTO o VALUES(1)"]);
    run_all(&mut db, &["UPDATE temp.o SET x=5", "INSERT INTO o VALUES(1)"]);
    assert_unique_violation(&mut db, "INSERT INTO o VALUES(5)");
    assert_eq!(ints(&db, "SELECT x FROM o WHERE x=5"), [5]);
    run_all(&mut db, &["DELETE FROM temp.o WHERE x=5", "INSERT INTO temp.o VALUES(5)"]);
    assert_eq!(ints(&db, "SELECT x FROM o"), [1, 5]);
}

#[test]
fn qualified_dml_touches_only_the_target_schema_indexes() {
    let mut db = Database::new();
    db.catalog.attach_database("aux", ":memory:").unwrap();
    run_all(
        &mut db,
        &[
            "CREATE TABLE main.o(x INTEGER)",
            "CREATE TEMP TABLE o(x INTEGER)",
            "CREATE TABLE aux.o(x INTEGER)",
            "CREATE UNIQUE INDEX main.mi ON o(x)",
            "CREATE UNIQUE INDEX temp.ti ON o(x)",
            "CREATE UNIQUE INDEX aux.ai ON o(x)",
        ],
    );
    // The same key is free in each schema, and taken only in its own.
    for schema in ["main", "temp", "aux"] {
        run_all(&mut db, &[&format!("INSERT INTO {schema}.o VALUES(1)")]);
        assert_unique_violation(&mut db, &format!("INSERT INTO {schema}.o VALUES(1)"));
    }
    // An unqualified name means the temp table, and only its index.
    assert_unique_violation(&mut db, "INSERT INTO o VALUES(1)");

    // Clearing `main.o` frees its key and no other schema's.
    run_all(&mut db, &["DELETE FROM main.o"]);
    assert_unique_violation(&mut db, "INSERT INTO temp.o VALUES(1)");
    assert_unique_violation(&mut db, "INSERT INTO aux.o VALUES(1)");
    run_all(&mut db, &["INSERT INTO main.o VALUES(1)"]);
    for schema in ["main", "temp", "aux"] {
        assert_eq!(ints(&db, &format!("SELECT x FROM {schema}.o WHERE x=1")), [1], "{schema}");
    }
}

#[test]
#[ignore = "#6986: qualified UPDATE writes to the shadowing TEMP table"]
fn qualified_update_of_a_shadowed_table_writes_the_named_table() {
    let mut db = Database::new();
    run_all(
        &mut db,
        &[
            "CREATE TABLE main.o(x INTEGER)",
            "CREATE TEMP TABLE o(x INTEGER)",
            "INSERT INTO main.o VALUES(1)",
            "INSERT INTO temp.o VALUES(2)",
            "UPDATE main.o SET x=9",
        ],
    );
    assert_eq!(ints(&db, "SELECT x FROM main.o"), [9]);
    assert_eq!(ints(&db, "SELECT x FROM temp.o"), [2]);
}

#[test]
fn create_index_on_temp_qualified_table_indexes_the_temp_table() {
    let mut db = temp_table("CREATE UNIQUE INDEX ou ON temp.o(x)");
    run_all(&mut db, &["INSERT INTO o VALUES(1)"]);
    assert_unique_violation(&mut db, "INSERT INTO temp.o VALUES(1)");
}

#[test]
fn same_index_name_in_another_schema_does_not_hide_a_unique_index() {
    let mut db = Database::new();
    db.catalog.attach_database("aux", ":memory:").unwrap();
    run_all(
        &mut db,
        &[
            "CREATE TABLE o(x INTEGER)",
            "CREATE UNIQUE INDEX same ON o(x)",
            "CREATE TABLE aux.a(x INTEGER)",
            "CREATE INDEX aux.same ON a(x)",
            "INSERT INTO main.o VALUES(1)",
            "INSERT INTO main.o VALUES(2)",
            "INSERT OR IGNORE INTO main.o VALUES(2)",
        ],
    );
    let error = run(&mut db, "UPDATE main.o SET x=2 WHERE x+0=1").expect_err("UPDATE").to_string();
    assert!(error.contains("UNIQUE constraint failed: o.x"), "{error}");
    assert_eq!(ints(&db, "SELECT x FROM main.o"), [1, 2]);
}

/// Index names are per schema, so the listed name of a `main` index must not
/// resolve to a same-named index elsewhere.
#[test]
fn same_index_name_in_another_schema_is_not_read_through_a_main_table() {
    let mut db = Database::new();
    db.catalog.attach_database("aux", ":memory:").unwrap();
    run_all(
        &mut db,
        &[
            "CREATE TABLE o(x INTEGER)",
            "CREATE INDEX same ON o(x)",
            "CREATE TABLE aux.a(x INTEGER)",
            "CREATE UNIQUE INDEX aux.same ON a(x)",
            "INSERT INTO aux.a VALUES(7)",
            "INSERT INTO main.o VALUES(1)",
            // `aux.same` is UNIQUE and holds 7; `main.same` is neither.
            "INSERT OR IGNORE INTO main.o VALUES(7)",
        ],
    );
    assert_eq!(ints(&db, "SELECT x FROM main.o WHERE x=7"), [7]);
    assert_eq!(ints(&db, "SELECT x FROM o WHERE x=1"), [1]);
    assert_eq!(ints(&db, "SELECT x FROM aux.a WHERE x=7"), [7]);
}

#[test]
fn qualified_insert_after_delete_indexes_the_appended_row_in_main() {
    let mut db = Database::new();
    run_all(
        &mut db,
        &[
            "CREATE TABLE o(x INTEGER)",
            "CREATE UNIQUE INDEX main.same ON o(x)",
            "INSERT INTO o VALUES(1),(2),(3),(4)",
            "DELETE FROM o WHERE x=1",
        ],
    );
    let table = db.get_table("main.o").unwrap();
    assert_eq!((table.row_count(), table.physical_row_count()), (3, 4));

    run_all(
        &mut db,
        &[
            "CREATE TEMP TABLE o(y INTEGER)",
            "CREATE UNIQUE INDEX temp.same ON o(y)",
            "INSERT INTO temp.o VALUES(5)",
            "INSERT INTO main.o VALUES(5)",
            "INSERT INTO main.o VALUES(6),(7)",
        ],
    );
    assert!(db.has_index_on_column("main.o", "x"));
    assert_unique_violation(&mut db, "INSERT INTO main.o VALUES(5)");
    assert_eq!(ints(&db, "SELECT x FROM main.o INDEXED BY same WHERE x>=5"), [5, 6, 7]);
    assert_eq!(ints(&db, "SELECT y FROM temp.o INDEXED BY same WHERE y>=5"), [5]);
}

/// `main.o` and a TEMP `o` holding the same row, with `main_ddl` run first so
/// its index belongs to `main`.
fn shadowed_tables(columns: &str, main_ddl: &[&str]) -> Database {
    let mut db = Database::new();
    run_all(&mut db, &[&format!("CREATE TABLE main.o({columns})")]);
    run_all(&mut db, main_ddl);
    run_all(&mut db, &[&format!("CREATE TEMP TABLE o({columns})")]);
    db
}

#[test]
fn temp_primary_key_delete_keeps_main_index_entries() {
    let mut db = shadowed_tables(
        "id INTEGER PRIMARY KEY, x INTEGER",
        &["CREATE UNIQUE INDEX main_ix ON o(x)", "INSERT INTO main.o VALUES(1,7)"],
    );
    run_all(&mut db, &["INSERT INTO temp.o VALUES(1,7)", "DELETE FROM temp.o WHERE id=1"]);
    assert_eq!(ints(&db, "SELECT id FROM main.o WHERE x=7"), [1]);
    assert_unique_violation(&mut db, "INSERT INTO main.o VALUES(2,7)");
}

#[test]
fn temp_primary_key_update_keeps_main_index_entries() {
    let mut db = shadowed_tables(
        "id INTEGER PRIMARY KEY, x INTEGER",
        &["CREATE UNIQUE INDEX main_ix ON o(x)", "INSERT INTO main.o VALUES(1,7)"],
    );
    run_all(&mut db, &["INSERT INTO temp.o VALUES(1,7)"]);
    assert!(db
        .update_row_by_pk("o", SqlValue::Integer(1), vec![("x", SqlValue::Integer(8))])
        .unwrap());
    assert_eq!(ints(&db, "SELECT id FROM main.o WHERE x=7"), [1]);
    assert_unique_violation(&mut db, "INSERT INTO main.o VALUES(2,7)");
}

#[test]
fn temp_compaction_keeps_main_expression_index() {
    let mut db = shadowed_tables(
        "x INTEGER",
        &["CREATE INDEX main.main_ix ON o(x+1)", "INSERT INTO main.o VALUES(10),(20)"],
    );
    run_all(&mut db, &["INSERT INTO temp.o VALUES(1),(2),(3)", "DELETE FROM temp.o WHERE x<=2"]);
    assert_eq!(ints(&db, "SELECT x FROM main.o WHERE x+1=11"), [10]);
}

#[test]
fn targeted_do_nothing_matches_the_shadowed_table_index() {
    let mut db = shadowed_tables("x INTEGER", &["CREATE UNIQUE INDEX main.main_ix ON o(x)"]);
    run_all(
        &mut db,
        &[
            "INSERT INTO main.o VALUES(7) ON CONFLICT(x) DO NOTHING",
            "INSERT INTO main.o VALUES(7) ON CONFLICT(x) DO NOTHING",
        ],
    );
    assert_eq!(ints(&db, "SELECT x FROM main.o"), [7]);
}
