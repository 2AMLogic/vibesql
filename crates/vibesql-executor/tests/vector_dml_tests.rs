//! Storing vectors through SQL statements with a bound `SqlValue::Vector` (#6982).

use vibesql_executor::{CreateTableExecutor, PreparedExecutionResult, SessionError, SessionMut};
use vibesql_parser::Parser;
use vibesql_storage::Database;
use vibesql_types::SqlValue;

fn create_table(db: &mut Database, sql: &str) {
    match Parser::parse_sql(sql).expect("CREATE TABLE should parse") {
        vibesql_ast::Statement::CreateTable(stmt) => {
            CreateTableExecutor::execute(&stmt, db).expect("CREATE TABLE should execute");
        }
        other => panic!("Expected CREATE TABLE, got {:?}", other),
    }
}

fn setup() -> Database {
    let mut db = Database::new();
    create_table(
        &mut db,
        "CREATE TABLE items (id INTEGER PRIMARY KEY, tag VARCHAR(20), emb VECTOR(4))",
    );
    db
}

/// Prepare and execute a DML statement, returning the number of affected rows.
fn run(db: &mut Database, sql: &str, params: &[SqlValue]) -> Result<usize, SessionError> {
    let mut session = SessionMut::new(db);
    let stmt = session.prepare(sql)?;
    match session.execute_prepared_mut(&stmt, params)? {
        PreparedExecutionResult::RowsAffected(n) => Ok(n),
        other => panic!("Expected rows affected, got {:?}", other),
    }
}

/// Return the single selected column of every row, in the query's order.
fn column(db: &mut Database, sql: &str) -> Vec<SqlValue> {
    let mut session = SessionMut::new(db);
    let stmt = session.prepare(sql).expect("SELECT should prepare");
    match session.execute_prepared_mut(&stmt, &[]).expect("SELECT should execute") {
        PreparedExecutionResult::Select(result) => {
            result.rows.iter().map(|row| row.values[0].clone()).collect()
        }
        other => panic!("Expected SELECT result, got {:?}", other),
    }
}

fn embeddings(db: &mut Database, table: &str) -> Vec<SqlValue> {
    column(db, &format!("SELECT emb FROM {table} ORDER BY id"))
}

fn vector(values: [f32; 4]) -> SqlValue {
    SqlValue::Vector(values.to_vec())
}

fn text(value: &str) -> SqlValue {
    SqlValue::Varchar(value.into())
}

fn insert(db: &mut Database, id: i64, tag: &str, emb: SqlValue) {
    let rows = run(
        db,
        "INSERT INTO items (id, tag, emb) VALUES (?, ?, ?)",
        &[SqlValue::Integer(id), text(tag), emb],
    )
    .expect("INSERT should succeed");
    assert_eq!(rows, 1);
}

#[test]
fn insert_stores_bound_vector() {
    let mut db = setup();
    insert(&mut db, 1, "a", vector([1.0, 2.0, 3.0, 4.0]));
    // Positional form, without a column list
    run(&mut db, "INSERT INTO items VALUES (2, 'b', ?)", &[vector([-1.5, 0.0, 0.25, 8.0])])
        .unwrap();

    assert_eq!(
        embeddings(&mut db, "items"),
        [vector([1.0, 2.0, 3.0, 4.0]), vector([-1.5, 0.0, 0.25, 8.0])]
    );
}

#[test]
fn update_stores_bound_vector() {
    let mut db = setup();
    insert(&mut db, 1, "a", vector([1.0, 0.0, 0.0, 0.0]));
    insert(&mut db, 2, "b", vector([0.0, 1.0, 0.0, 0.0]));

    // Primary-key point update
    let rows = run(
        &mut db,
        "UPDATE items SET emb = ? WHERE id = ?",
        &[vector([0.0, 0.0, 1.0, 0.0]), SqlValue::Integer(1)],
    )
    .unwrap();
    assert_eq!(rows, 1);
    assert_eq!(
        embeddings(&mut db, "items"),
        [vector([0.0, 0.0, 1.0, 0.0]), vector([0.0, 1.0, 0.0, 0.0])]
    );

    // Update matching by a non-key predicate
    let rows = run(
        &mut db,
        "UPDATE items SET emb = ? WHERE tag = ?",
        &[vector([0.0, 0.0, 0.0, 1.0]), text("b")],
    )
    .unwrap();
    assert_eq!(rows, 1);
    assert_eq!(
        embeddings(&mut db, "items"),
        [vector([0.0, 0.0, 1.0, 0.0]), vector([0.0, 0.0, 0.0, 1.0])]
    );
}

#[test]
fn insert_select_copies_vectors() {
    let mut db = setup();
    create_table(
        &mut db,
        "CREATE TABLE dst (id INTEGER PRIMARY KEY, tag VARCHAR(20), emb VECTOR(4))",
    );
    insert(&mut db, 1, "a", vector([1.0, 2.0, 3.0, 4.0]));
    insert(&mut db, 2, "b", vector([5.0, 6.0, 7.0, 8.0]));
    insert(&mut db, 3, "c", SqlValue::Null);

    // The column list and WHERE clause keep this off the bulk-transfer path.
    let rows = run(
        &mut db,
        "INSERT INTO dst (id, tag, emb) SELECT id, tag, emb FROM items WHERE id > ?",
        &[SqlValue::Integer(1)],
    )
    .unwrap();

    assert_eq!(rows, 2);
    assert_eq!(embeddings(&mut db, "dst"), [vector([5.0, 6.0, 7.0, 8.0]), SqlValue::Null]);
}

#[test]
fn wrong_dimensions_are_rejected_and_table_is_unchanged() {
    let mut db = setup();
    insert(&mut db, 1, "a", vector([1.0, 2.0, 3.0, 4.0]));
    let short = SqlValue::Vector(vec![1.0, 2.0]);

    for (sql, params) in [
        ("INSERT INTO items (id, tag, emb) VALUES (2, 'b', ?)", vec![short.clone()]),
        ("UPDATE items SET emb = ? WHERE id = 1", vec![short.clone()]),
        ("UPDATE items SET emb = ? WHERE tag = 'a'", vec![short.clone()]),
    ] {
        let error = run(&mut db, sql, &params).expect_err(sql).to_string();
        assert!(error.contains("Type mismatch"), "{sql}: {error}");
        assert_eq!(column(&mut db, "SELECT id FROM items"), [SqlValue::Integer(1)], "{sql}");
        assert_eq!(embeddings(&mut db, "items"), [vector([1.0, 2.0, 3.0, 4.0])], "{sql}");
    }
}

#[test]
fn null_is_accepted_and_non_vector_values_are_rejected() {
    let mut db = setup();
    insert(&mut db, 1, "a", SqlValue::Null);
    insert(&mut db, 2, "b", vector([1.0, 2.0, 3.0, 4.0]));
    run(&mut db, "UPDATE items SET emb = ? WHERE id = 2", &[SqlValue::Null]).unwrap();
    assert_eq!(embeddings(&mut db, "items"), [SqlValue::Null, SqlValue::Null]);

    for value in [text("[1.0, 2.0, 3.0, 4.0]"), SqlValue::Integer(7)] {
        for sql in [
            "INSERT INTO items (id, tag, emb) VALUES (3, 'c', ?)",
            "UPDATE items SET emb = ? WHERE id = 1",
            "UPDATE items SET emb = ? WHERE tag = 'a'",
        ] {
            let error = run(&mut db, sql, std::slice::from_ref(&value)).expect_err(sql).to_string();
            assert!(error.contains("Type mismatch"), "{sql}: {error}");
        }
    }
    assert_eq!(embeddings(&mut db, "items"), [SqlValue::Null, SqlValue::Null]);
}

#[test]
fn inserted_vector_survives_save_and_reload() {
    let mut db = setup();
    insert(&mut db, 1, "a", vector([0.1, -2.5, 3.0, 1.0e-6]));

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vectors.vbsql");
    db.save(&path).expect("save should succeed");
    let mut reloaded = Database::load(&path).expect("reload should succeed");

    assert_eq!(embeddings(&mut reloaded, "items"), [vector([0.1, -2.5, 3.0, 1.0e-6])]);
}
