//! Regression tests for issue #6975: the `main.` qualifier must survive in
//! `CREATE TRIGGER ... ON main.t`, in `ALTER TABLE ... RENAME TO` rewrites and
//! in `sqlite_master`, when a temp table shadows the main one.
//!
//! The expected behavior was checked against sqlite3 3.45.1.

use vibesql_ast::Statement;
use vibesql_executor::{
    AlterTableExecutor, CreateTableExecutor, InsertExecutor, SelectExecutor, TriggerExecutor,
    UpdateExecutor, ViewExecutor,
};
use vibesql_parser::Parser;
use vibesql_storage::Database;
use vibesql_types::SqlValue;

fn try_exec(db: &mut Database, sql: &str) -> Result<(), String> {
    let stmt = Parser::parse_sql(sql).unwrap_or_else(|e| panic!("parse `{sql}`: {e:?}"));
    match stmt {
        Statement::CreateTable(s) => {
            CreateTableExecutor::execute_with_source(&s, db, Some(sql)).map(|_| ())
        }
        Statement::CreateTrigger(s) => {
            TriggerExecutor::create_trigger_with_sql(db, &s, Some(sql)).map(|_| ())
        }
        Statement::CreateView(mut s) => {
            s.sql_definition = Some(sql.to_string());
            ViewExecutor::execute_create_view(&s, db).map(|_| ())
        }
        Statement::AlterTable(s) => {
            AlterTableExecutor::execute_with_source(&s, db, Some(sql)).map(|_| ())
        }
        Statement::Insert(s) => InsertExecutor::execute(db, &s).map(|_| ()),
        Statement::Update(s) => UpdateExecutor::execute(&s, db).map(|_| ()),
        other => panic!("unsupported statement in test helper: {other:?}"),
    }
    .map_err(|e| e.to_string())
}

fn run_all(db: &mut Database, statements: &[&str]) {
    for sql in statements {
        try_exec(db, sql).unwrap_or_else(|e| panic!("execute `{sql}`: {e}"));
    }
}

fn query(db: &Database, sql: &str) -> Vec<String> {
    let stmt = Parser::parse_sql(sql).expect("parse SELECT");
    let Statement::Select(select) = stmt else { panic!("expected SELECT") };
    SelectExecutor::new(db)
        .execute(&select)
        .unwrap_or_else(|e| panic!("execute `{sql}`: {e:?}"))
        .into_iter()
        .map(|row| {
            row.values
                .iter()
                .map(|value| match value {
                    SqlValue::Varchar(s) | SqlValue::Character(s) => s.to_string(),
                    other => other.to_string(),
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

/// The stored text of the object `name` listed in `master`, if any.
fn sql_of(db: &Database, master: &str, name: &str) -> Vec<String> {
    query(db, &format!("SELECT sql FROM {master} WHERE name = '{name}'"))
}

/// `t` in both `main` and `temp`, with different columns so that a lookup of
/// the wrong one cannot go unnoticed.
fn shadowed_db() -> Database {
    let mut db = Database::new();
    run_all(&mut db, &["CREATE TABLE t(a, b)", "CREATE TEMP TABLE t(x)", "CREATE TABLE log(v)"]);
    db
}

#[test]
fn trigger_on_main_table_binds_to_main() {
    let mut db = shadowed_db();
    let trigger = "CREATE TRIGGER trg AFTER INSERT ON main.t WHEN new.b > 0 \
                   BEGIN INSERT INTO log VALUES (new.a); END";
    run_all(&mut db, &[trigger]);

    assert_eq!(sql_of(&db, "sqlite_master", "trg"), [trigger]);
    assert!(sql_of(&db, "sqlite_temp_master", "trg").is_empty());

    run_all(&mut db, &["INSERT INTO temp.t VALUES (1)", "INSERT INTO main.t VALUES (2, 3)"]);
    assert_eq!(query(&db, "SELECT v FROM log"), ["2"]);
}

#[test]
fn trigger_body_and_new_row_resolve_without_a_when_clause() {
    let mut db = shadowed_db();
    run_all(
        &mut db,
        &[
            "CREATE TRIGGER trg AFTER INSERT ON main.t BEGIN INSERT INTO log VALUES (new.b); END",
            "INSERT INTO main.t VALUES (2, 3)",
        ],
    );
    assert_eq!(query(&db, "SELECT v FROM log"), ["3"]);
}

#[test]
fn trigger_target_errors_name_the_main_schema() {
    let mut db = Database::new();
    db.catalog.attach_database("aux", ":memory:").expect("ATTACH aux");
    run_all(&mut db, &["CREATE TABLE t(a)", "CREATE TEMP TABLE only_temp(a)"]);

    for sql in [
        "CREATE TRIGGER x AFTER INSERT ON main.only_temp BEGIN SELECT 1; END",
        "CREATE TEMP TRIGGER x AFTER INSERT ON main.only_temp BEGIN SELECT 1; END",
    ] {
        let err = try_exec(&mut db, sql).expect_err(sql);
        assert!(err.contains("main.only_temp") && !err.contains("main.main"), "{sql}: {err}");
    }

    let sql = "CREATE TRIGGER aux.x AFTER INSERT ON main.t BEGIN SELECT 1; END";
    let err = try_exec(&mut db, sql).expect_err(sql);
    assert!(err.contains("trigger x cannot reference objects in database main"), "{err}");
}

#[test]
fn rename_rewrites_only_references_naming_the_renamed_schema() {
    let mut db = Database::new();
    run_all(
        &mut db,
        &[
            "CREATE TABLE t(a)",
            "CREATE TABLE log(v)",
            "CREATE VIEW v AS SELECT a FROM main.t",
            "CREATE TEMP TABLE t(a)",
            "CREATE TEMP VIEW qualified AS SELECT main.t.a FROM main.t",
            "CREATE TEMP VIEW implicit AS SELECT t.a FROM main.t",
            "CREATE TEMP VIEW on_temp AS SELECT a FROM temp.t",
            "CREATE TEMP VIEW on_temp_qualified AS SELECT temp.t.a FROM temp.t",
            "CREATE TEMP VIEW bare AS SELECT t.a FROM t",
            "CREATE TEMP TRIGGER body AFTER INSERT ON log \
             BEGIN SELECT a FROM main.t; END",
            "ALTER TABLE main.t RENAME TO u",
        ],
    );

    assert_eq!(sql_of(&db, "sqlite_master", "v"), [r#"CREATE VIEW v AS SELECT a FROM main."u""#]);
    for (name, expected) in [
        ("qualified", r#"SELECT main."u".a FROM main."u""#),
        ("implicit", r#"SELECT "u".a FROM main."u""#),
        ("on_temp", "SELECT a FROM temp.t"),
        ("on_temp_qualified", "SELECT temp.t.a FROM temp.t"),
        ("bare", "SELECT t.a FROM t"),
    ] {
        assert_eq!(
            sql_of(&db, "sqlite_temp_master", name),
            [format!("CREATE VIEW {name} AS {expected}")],
            "{name}"
        );
    }
    let body = sql_of(&db, "sqlite_temp_master", "body");
    assert!(body[0].contains(r#"FROM main."u""#), "{body:?}");

    // The rewritten views are live, and each reads its own table. (`qualified`
    // and `implicit` are only checked as text: a column qualified by table name
    // does not yet resolve against `FROM main.<table>`, renamed or not.)
    run_all(&mut db, &["INSERT INTO main.u VALUES (1)", "INSERT INTO temp.t VALUES (2)"]);
    for (view, row) in [("v", "1"), ("on_temp", "2")] {
        assert_eq!(query(&db, &format!("SELECT * FROM {view}")), [row], "{view}");
    }
    run_all(&mut db, &["INSERT INTO log VALUES (0)"]);
}

#[test]
fn renaming_temp_table_leaves_main_qualified_references() {
    let mut db = Database::new();
    run_all(
        &mut db,
        &[
            "CREATE TABLE t(a)",
            "CREATE TEMP TABLE t(a)",
            "CREATE TEMP VIEW on_main AS SELECT main.t.a, t.a AS again FROM main.t",
            "CREATE TEMP VIEW on_temp AS SELECT temp.t.a FROM temp.t",
            "ALTER TABLE temp.t RENAME TO u",
        ],
    );

    assert_eq!(
        sql_of(&db, "sqlite_temp_master", "on_main"),
        ["CREATE VIEW on_main AS SELECT main.t.a, t.a AS again FROM main.t"]
    );
    assert_eq!(
        sql_of(&db, "sqlite_temp_master", "on_temp"),
        [r#"CREATE VIEW on_temp AS SELECT temp."u".a FROM temp."u""#]
    );
}

#[test]
fn sqlite_master_shows_the_main_tables_own_text() {
    let mut db = shadowed_db();
    assert_eq!(sql_of(&db, "sqlite_master", "t"), ["CREATE TABLE t(a, b)"]);
    assert_eq!(sql_of(&db, "sqlite_temp_master", "t"), ["CREATE TABLE t(x)"]);

    // Editing the listed row edits the table it was listed from.
    db.set_writable_schema(true);
    run_all(
        &mut db,
        &["UPDATE sqlite_master SET sql = 'CREATE TABLE t(a, b) /* main */' WHERE name = 't'"],
    );
    assert_eq!(sql_of(&db, "sqlite_master", "t"), ["CREATE TABLE t(a, b) /* main */"]);
    assert_eq!(sql_of(&db, "sqlite_temp_master", "t"), ["CREATE TABLE t(x)"]);
}
