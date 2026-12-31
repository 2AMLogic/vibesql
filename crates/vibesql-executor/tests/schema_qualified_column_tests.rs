//! Column references bind to the relation exposed by FROM, including its schema (#7009).
use vibesql_ast::Statement;
use vibesql_executor::{
    advanced_objects::execute_create_view, readonly::ReadOnlyQuery, CreateIndexExecutor,
    CreateTableExecutor, InsertExecutor,
};
use vibesql_parser::Parser;
use vibesql_storage::Database;

fn exec(db: &mut Database, sql: &str) {
    match Parser::parse_sql(sql).expect(sql) {
        Statement::CreateTable(s) => CreateTableExecutor::execute(&s, db).map(drop),
        Statement::Insert(s) => InsertExecutor::execute(db, &s).map(drop),
        Statement::CreateView(s) => execute_create_view(&s, db),
        Statement::CreateIndex(s) => CreateIndexExecutor::execute(&s, db).map(drop),
        other => panic!("unexpected setup statement {other:?}"),
    }
    .expect(sql);
}

fn assert_row(db: &Database, sql: &str, expected: &[&str]) {
    let result = db.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    assert_eq!(result.rows.len(), 1, "{sql}: {:?}", result.rows);
    let values: Vec<_> = result.rows[0].values.iter().map(ToString::to_string).collect();
    assert_eq!(values, expected, "{sql}");
}

#[test]
fn main_qualifiers_in_selects_and_views() {
    let mut db = Database::new();
    exec(&mut db, "CREATE TABLE u(a)");
    exec(&mut db, "INSERT INTO u VALUES(1)");
    for (view, qualifier) in [("qualified", "main.u"), ("implicit", "u")] {
        let query = format!("SELECT {qualifier}.a FROM main.u");
        assert_row(&db, &query, &["1"]);
        exec(&mut db, &format!("CREATE VIEW {view} AS {query}"));
        assert_row(&db, &format!("SELECT a FROM {view}"), &["1"]);
    }
    for (sql, missing) in [
        ("SELECT temp.u.a FROM main.u", "temp.u.a"),
        ("SELECT main.u.a FROM main.u AS z", "main.u.a"),
    ] {
        assert!(
            matches!(db.query(sql),
            Err(vibesql_executor::readonly::ReadOnlyError::ExecutionError(
                vibesql_executor::ExecutorError::NoSuchColumn { column_ref }
            )) if column_ref == missing),
            "{sql}"
        );
    }
}

#[test]
fn temp_and_attached_qualifiers_use_the_requested_schema() {
    let mut db = Database::new();
    db.catalog.attach_database("aux", ":memory:").unwrap();
    exec(&mut db, "CREATE TABLE main.u(a)");
    exec(&mut db, "CREATE TEMP TABLE u(a)");
    exec(&mut db, "CREATE TABLE aux.t(x)");
    exec(&mut db, "INSERT INTO main.u VALUES(1)");
    exec(&mut db, "INSERT INTO temp.u VALUES(2)");
    exec(&mut db, "INSERT INTO aux.t VALUES(3)");
    assert_row(&db, "SELECT u.a, temp.u.a FROM temp.u", &["2", "2"]);
    assert_row(&db, "SELECT aux.t.x, t.x FROM aux.t", &["3", "3"]);
    assert_row(&db, "SELECT main.u.a, temp.u.a FROM main.u CROSS JOIN temp.u", &["1", "2"]);
    assert_row(&db, "SELECT u.* FROM main.u CROSS JOIN temp.u", &["1", "2"]);
    assert!(db.query("SELECT u.a FROM main.u CROSS JOIN temp.u").is_err());
}

#[test]
fn qualified_predicates_keep_declared_collation_and_affinity() {
    let mut db = Database::new();
    exec(&mut db, "CREATE TABLE u(a TEXT COLLATE NOCASE, n INTEGER)");
    exec(&mut db, "INSERT INTO u VALUES('x', 12), ('other', 12), ('x', 13)");
    for hint in ["", "INDEXED BY idx_n"] {
        if !hint.is_empty() {
            exec(&mut db, "CREATE INDEX idx_n ON u(n)");
        }
        assert_row(
            &db,
            &format!("SELECT u.n FROM main.u {hint} WHERE u.a = 'X' AND main.u.n = '012'"),
            &["12"],
        );
        assert_row(
            &db,
            &format!("SELECT z.n FROM main.u AS z {hint} WHERE z.a = 'X' AND z.n = '012'"),
            &["12"],
        );
    }
}

#[test]
fn nested_scopes_bind_their_own_qualifiers() {
    let mut db = Database::new();
    exec(&mut db, "CREATE TABLE main.u(a, b)");
    exec(&mut db, "CREATE TEMP TABLE u(a)");
    exec(&mut db, "INSERT INTO main.u VALUES(1, 3)");
    exec(&mut db, "INSERT INTO temp.u VALUES(2)");
    assert_row(&db, "SELECT (SELECT u.a FROM temp.u), u.a FROM main.u", &["2", "1"]);
    assert_row(&db, "SELECT (SELECT u.b FROM temp.u) FROM main.u", &["3"]);
    assert_row(&db, "WITH w AS (SELECT u.b FROM main.u) SELECT w.b FROM w", &["3"]);
    assert_row(
        &db,
        "SELECT u.a FROM main.u UNION ALL SELECT u.a FROM temp.u ORDER BY temp.u.a DESC LIMIT 1",
        &["2"],
    );
}

#[test]
fn prepared_pk_lookup_validates_the_schema_qualifier() {
    use vibesql_executor::Session;
    use vibesql_types::SqlValue;

    let mut db = Database::new();
    exec(&mut db, "CREATE TABLE u(a INTEGER PRIMARY KEY)");
    exec(&mut db, "INSERT INTO u VALUES(1)");
    let session = Session::new(&db);
    let params = [SqlValue::Integer(1)];
    let valid = session.prepare("SELECT u.a FROM main.u WHERE main.u.a = ?").unwrap();
    let result = session.execute_prepared(&valid, &params).unwrap();
    assert_eq!(result.rows().unwrap()[0].values[0].to_string(), "1");
    for sql in [
        "SELECT temp.u.a FROM main.u WHERE u.a = ?",
        "SELECT u.a FROM main.u WHERE temp.u.a = ?",
        "SELECT u.a FROM main.u AS z WHERE z.a = ?",
    ] {
        let stmt = session.prepare(sql).unwrap();
        assert!(session.execute_prepared(&stmt, &params).is_err(), "{sql}");
    }
}

#[test]
fn view_column_collation_follows_the_from_source_through_an_alias() {
    let mut db = Database::new();
    exec(&mut db, "CREATE TABLE main.u(a TEXT COLLATE NOCASE)");
    exec(&mut db, "CREATE TEMP TABLE u(a TEXT)");
    exec(&mut db, "INSERT INTO main.u VALUES('x')");
    exec(&mut db, "CREATE TEMP VIEW v AS SELECT z.a FROM main.u AS z");
    assert_row(&db, "SELECT count(*) FROM v WHERE a = 'X'", &["1"]);
}
