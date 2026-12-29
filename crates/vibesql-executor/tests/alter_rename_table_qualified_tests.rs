//! Regression tests for issue #6961: a schema-qualified
//! `ALTER TABLE main.t RENAME TO u` must treat dependent objects the way
//! `ALTER TABLE t RENAME TO u` does — keep the table's triggers and rewrite
//! the trigger bodies, views and child `REFERENCES` clauses that name it —
//! while leaving a same-named table in another schema alone.
//!
//! The expected dependent-object behavior was checked against sqlite3 3.45.1.

use vibesql_ast::Statement;
use vibesql_executor::{
    AlterTableExecutor, CreateIndexExecutor, CreateTableExecutor, InsertExecutor, SelectExecutor,
    TriggerExecutor, ViewExecutor,
};
use vibesql_parser::Parser;
use vibesql_storage::Database;
use vibesql_types::SqlValue;

fn exec(db: &mut Database, sql: &str) {
    let stmt = Parser::parse_sql(sql).unwrap_or_else(|e| panic!("parse `{sql}`: {e:?}"));
    let result = match stmt {
        Statement::CreateTable(s) => {
            CreateTableExecutor::execute_with_source(&s, db, Some(sql)).map(|_| ())
        }
        Statement::CreateIndex(s) => CreateIndexExecutor::execute(&s, db).map(|_| ()),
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
        other => panic!("unsupported statement in test helper: {other:?}"),
    };
    result.unwrap_or_else(|e| panic!("execute `{sql}`: {e:?}"));
}

fn query(db: &Database, sql: &str) -> Vec<Vec<String>> {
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
                    SqlValue::Null => "NULL".to_string(),
                    other => other.to_string(),
                })
                .collect()
        })
        .collect()
}

/// `type|name|tbl_name|sql` for every object in `master`, in listing order.
fn schema_rows(db: &Database, master: &str) -> Vec<String> {
    query(db, &format!("SELECT type, name, tbl_name, sql FROM {master}"))
        .into_iter()
        .map(|row| row.join("|"))
        .collect()
}

/// [`schema_rows`] of `sqlite_temp_master`, sorted: its listing order is not
/// deterministic.
fn temp_schema_rows(db: &Database) -> Vec<String> {
    let mut rows = schema_rows(db, "sqlite_temp_master");
    rows.sort();
    rows
}

/// The `tbl_name|sql` of one object in `master`.
fn object(db: &Database, master: &str, name: &str) -> String {
    let rows = query(db, &format!("SELECT tbl_name, sql FROM {master} WHERE name = '{name}'"));
    assert_eq!(rows.len(), 1, "expected one {master} row named {name}");
    rows[0].join("|")
}

/// The reproduction from the issue, plus a second trigger on `t` so that the
/// relative listing order is observable.
fn dependents_fixture() -> Database {
    let mut db = Database::new();
    for sql in [
        "CREATE TABLE t(a PRIMARY KEY, b)",
        "CREATE TABLE c(x REFERENCES t(a))",
        "CREATE TABLE log(a)",
        "CREATE TABLE fired(n)",
        "CREATE INDEX i ON t(b)",
        "CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO fired VALUES (1); END",
        "CREATE TRIGGER other AFTER INSERT ON log BEGIN DELETE FROM t; END",
        "CREATE TRIGGER tr2 AFTER DELETE ON t BEGIN INSERT INTO fired VALUES (2); END",
        "CREATE VIEW v AS SELECT a FROM t",
    ] {
        exec(&mut db, sql);
    }
    db
}

#[test]
fn qualified_rename_matches_unqualified_rename() {
    let mut unqualified = dependents_fixture();
    exec(&mut unqualified, "ALTER TABLE t RENAME TO u");
    let expected = schema_rows(&unqualified, "sqlite_master");

    for source in ["main.t", "MAIN.T", "Main.t"] {
        let mut db = dependents_fixture();
        exec(&mut db, &format!("ALTER TABLE {source} RENAME TO u"));
        assert_eq!(schema_rows(&db, "sqlite_master"), expected, "ALTER TABLE {source}");
    }
}

#[test]
fn qualified_rename_retargets_dependents() {
    let mut db = dependents_fixture();
    exec(&mut db, "ALTER TABLE main.t RENAME TO u");

    for (name, tbl_name, needle) in [
        ("tr", "u", "ON \"u\""),
        ("tr2", "u", "ON \"u\""),
        ("other", "log", "DELETE FROM \"u\""),
        ("v", "v", "FROM \"u\""),
        ("c", "c", "REFERENCES \"u\"(a)"),
    ] {
        let row = object(&db, "sqlite_master", name);
        assert!(row.starts_with(&format!("{tbl_name}|")), "{name}: {row}");
        assert!(row.contains(needle), "{name}: {row}");
    }

    let triggers: Vec<Vec<String>> =
        query(&db, "SELECT name FROM sqlite_master WHERE type = 'trigger'");
    assert_eq!(triggers, [["tr"], ["other"], ["tr2"]], "original creation order");

    // The rewritten objects are live, not just relabelled.
    exec(&mut db, "INSERT INTO u VALUES (1, 2)");
    assert_eq!(query(&db, "SELECT a FROM v"), [["1"]]);
    exec(&mut db, "INSERT INTO log VALUES (0)");
    assert_eq!(query(&db, "SELECT n FROM fired"), [["1"], ["2"]]);
    assert!(query(&db, "SELECT a FROM u").is_empty());
}

#[test]
fn renaming_main_table_leaves_temp_namesake_dependents_alone() {
    let mut db = Database::new();
    for sql in [
        "CREATE TABLE t(a PRIMARY KEY, b)",
        "CREATE TABLE log(a)",
        // Main objects first: once `temp.t` exists, `main.` is not enough
        // for CREATE TRIGGER to pick the main table.
        "CREATE TABLE fired(n)",
        "CREATE TRIGGER tr AFTER INSERT ON main.t BEGIN INSERT INTO fired VALUES (1); END",
        "CREATE VIEW v AS SELECT a FROM t",
        // No PRIMARY KEY on the namesake: implicit index names are not yet
        // scoped per schema.
        "CREATE TEMP TABLE t(a, b)",
        "CREATE TEMP TABLE tc(x REFERENCES t(a))",
        "CREATE TEMP TRIGGER ttr AFTER INSERT ON temp.t BEGIN SELECT 1; END",
        "CREATE TEMP TRIGGER tlog AFTER INSERT ON log BEGIN DELETE FROM t; END",
        "CREATE TEMP VIEW tv AS SELECT a FROM t",
    ] {
        exec(&mut db, sql);
    }
    let temp_before = temp_schema_rows(&db);

    exec(&mut db, "ALTER TABLE main.t RENAME TO u");

    assert_eq!(temp_schema_rows(&db), temp_before);
    assert!(object(&db, "sqlite_master", "tr").starts_with("u|"));
    assert!(object(&db, "sqlite_master", "v").contains("FROM \"u\""));

    // `temp.ttr` is still bound to `temp.t`, and `main.tr` to `main.u`.
    exec(&mut db, "INSERT INTO temp.t VALUES (1, 2)");
    assert!(query(&db, "SELECT n FROM fired").is_empty());
    exec(&mut db, "INSERT INTO u VALUES (1, 2)");
    assert_eq!(query(&db, "SELECT n FROM fired"), [["1"]]);
}

#[test]
fn renaming_temp_table_leaves_main_namesake_dependents_alone() {
    let mut db = Database::new();
    for sql in [
        "CREATE TABLE t(a PRIMARY KEY)",
        "CREATE TABLE c(x REFERENCES t(a))",
        "CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT 1; END",
        "CREATE VIEW v AS SELECT a FROM t",
    ] {
        exec(&mut db, sql);
    }
    // Taken before `temp.t` exists, which shadows `main.t` in this listing.
    let main_before = schema_rows(&db, "sqlite_master");
    for sql in [
        "CREATE TEMP TABLE t(a)",
        "CREATE TEMP TABLE tc(x REFERENCES t(a))",
        "CREATE TEMP TRIGGER ttr AFTER INSERT ON temp.t BEGIN SELECT 1; END",
    ] {
        exec(&mut db, sql);
    }

    exec(&mut db, "ALTER TABLE temp.t RENAME TO u");

    assert_eq!(schema_rows(&db, "sqlite_master"), main_before);
    assert!(object(&db, "sqlite_temp_master", "ttr").starts_with("u|"));
    assert!(object(&db, "sqlite_temp_master", "tc").contains("REFERENCES \"u\"(a)"));
}

#[test]
fn temp_objects_without_a_temp_namesake_follow_the_main_table() {
    let mut db = Database::new();
    for sql in [
        "CREATE TABLE t(a)",
        "CREATE TABLE log(a)",
        "CREATE TEMP TRIGGER tt AFTER INSERT ON main.t BEGIN SELECT 1; END",
        "CREATE TEMP TRIGGER tlog AFTER INSERT ON log BEGIN DELETE FROM t; END",
        "CREATE VIEW v AS SELECT a FROM t",
        // Same name as the main view: each must be rewritten.
        "CREATE TEMP VIEW v AS SELECT a FROM t",
    ] {
        exec(&mut db, sql);
    }

    exec(&mut db, "ALTER TABLE main.t RENAME TO u");

    assert!(object(&db, "sqlite_temp_master", "tt").starts_with("u|"));
    assert!(object(&db, "sqlite_temp_master", "tlog").contains("DELETE FROM \"u\""));
    assert!(object(&db, "sqlite_temp_master", "v").contains("FROM \"u\""));
    assert!(object(&db, "sqlite_master", "v").contains("FROM \"u\""));
}

#[test]
fn qualified_rename_of_attached_table_keeps_its_dependents() {
    let mut db = Database::new();
    db.catalog.attach_database("aux", ":memory:").expect("ATTACH aux");
    for sql in [
        "CREATE TABLE t(a PRIMARY KEY)",
        "CREATE TABLE c(x REFERENCES t(a))",
        "CREATE TABLE log(a)",
        "CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT 1; END",
        "CREATE TRIGGER other AFTER INSERT ON log BEGIN DELETE FROM t; END",
        "CREATE VIEW v AS SELECT a FROM t",
        // No PRIMARY KEY on the namesake, as above.
        "CREATE TABLE aux.t(a)",
        "CREATE TABLE aux.c(x REFERENCES t(a))",
        "CREATE TABLE aux.log(a)",
        "CREATE TRIGGER aux.tr AFTER INSERT ON t BEGIN SELECT 1; END",
        "CREATE TRIGGER aux.other AFTER INSERT ON log BEGIN DELETE FROM t; END",
        "CREATE VIEW aux.v AS SELECT a FROM t",
    ] {
        exec(&mut db, sql);
    }
    let main_before = schema_rows(&db, "sqlite_master");

    exec(&mut db, "ALTER TABLE aux.t RENAME TO u");

    assert_eq!(schema_rows(&db, "sqlite_master"), main_before);
    for (name, tbl_name, needle) in [
        ("tr", "u", "ON \"u\""),
        ("other", "log", "DELETE FROM \"u\""),
        ("v", "v", "FROM \"u\""),
        ("c", "c", "REFERENCES \"u\"(a)"),
    ] {
        let row = object(&db, "aux.sqlite_master", name);
        assert!(row.starts_with(&format!("{tbl_name}|")), "{name}: {row}");
        assert!(row.contains(needle), "{name}: {row}");
    }
}

fn run_all(db: &mut Database, statements: &[&str]) {
    for sql in statements {
        exec(db, sql);
    }
}

fn attached_db() -> Database {
    let mut db = Database::new();
    db.catalog.attach_database("aux", ":memory:").expect("ATTACH aux");
    db
}

#[test]
fn renaming_attached_parent_rebinds_the_only_child_in_catalog() {
    let mut db = attached_db();
    run_all(
        &mut db,
        &[
            "CREATE TABLE aux.t(a PRIMARY KEY)",
            "CREATE TABLE aux.c(x REFERENCES t(a))",
            "ALTER TABLE aux.t RENAME TO u",
        ],
    );

    let child = db.catalog.get_table("aux.c").expect("catalog aux.c");
    assert_eq!(child.foreign_keys[0].parent_table, "u");
    assert!(object(&db, "aux.sqlite_master", "c").contains("REFERENCES \"u\""));
}

#[test]
fn views_reading_a_same_named_relation_keep_their_rows() {
    let mut db = attached_db();
    run_all(
        &mut db,
        &[
            "CREATE TABLE t(a)",
            "INSERT INTO t VALUES (1)",
            "CREATE TEMP VIEW t AS SELECT 2 AS a",
            "CREATE TEMP VIEW v AS SELECT a FROM t",
            "CREATE VIEW w AS WITH t AS (SELECT 3 AS a) SELECT t.a FROM t",
            "CREATE TABLE aux(a)",
            "CREATE TABLE aux.foo(a)",
            "INSERT INTO aux.foo VALUES (4)",
            "CREATE TEMP VIEW f AS SELECT a FROM aux.foo",
            "ALTER TABLE main.t RENAME TO u",
            "ALTER TABLE main.aux RENAME TO z",
        ],
    );

    assert_eq!(query(&db, "SELECT a FROM v"), [["2"]]);
    assert_eq!(query(&db, "SELECT a FROM w"), [["3"]]);
    assert_eq!(query(&db, "SELECT a FROM f"), [["4"]]);
}

#[test]
fn temp_trigger_on_attached_namesake_keeps_its_header() {
    let mut db = attached_db();
    run_all(
        &mut db,
        &[
            "CREATE TABLE t(a)",
            "CREATE TABLE aux.t(a)",
            "CREATE TEMP TRIGGER tt AFTER INSERT ON aux.t BEGIN SELECT a FROM t; END",
            "ALTER TABLE main.t RENAME TO u",
        ],
    );

    let trigger = object(&db, "sqlite_temp_master", "tt");
    assert!(trigger.contains("ON aux.t "), "{trigger}");
}

#[test]
fn when_clause_follows_the_rename() {
    let mut db = Database::new();
    run_all(
        &mut db,
        &[
            "CREATE TABLE t(a)",
            "CREATE TABLE log(a)",
            "CREATE TRIGGER tr AFTER INSERT ON t WHEN EXISTS (SELECT 1 FROM t) \
             BEGIN INSERT INTO log VALUES (new.a); END",
            "ALTER TABLE main.t RENAME TO u",
            "INSERT INTO u VALUES (1)",
        ],
    );

    assert_eq!(query(&db, "SELECT a FROM log"), [["1"]]);
}

#[test]
fn legacy_rename_still_moves_the_trigger_target() {
    let mut db = Database::new();
    db.set_legacy_alter_table(true);
    run_all(
        &mut db,
        &[
            "CREATE TABLE t(a)",
            "CREATE TABLE log(a)",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO log VALUES (new.a); END",
            "ALTER TABLE main.t RENAME TO u",
            "INSERT INTO u VALUES (1)",
            "CREATE TABLE t(a)",
            "INSERT INTO t VALUES (2)",
        ],
    );

    assert_eq!(query(&db, "SELECT a FROM log"), [["1"]]);
}
