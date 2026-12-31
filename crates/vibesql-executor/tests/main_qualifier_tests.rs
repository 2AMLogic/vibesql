//! Regression tests for issues #6975 and #7010: the `main.` qualifier must
//! survive in `CREATE [TEMP] TRIGGER ... ON main.t`, in `ALTER TABLE ...
//! RENAME TO` rewrites and in `sqlite_master`, when a temp table shadows the
//! main one.
//!
//! The expected behavior was checked against sqlite3 3.45.1.

use vibesql_ast::Statement;
use vibesql_executor::{
    AlterTableExecutor, CreateTableExecutor, DropTableExecutor, InsertExecutor, SelectExecutor,
    TriggerExecutor, UpdateExecutor, ViewExecutor,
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
        Statement::DropTable(s) => DropTableExecutor::execute(&s, db).map(|_| ()),
        Statement::DropView(s) => vibesql_executor::advanced_objects::execute_drop_view(&s, db),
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

const TEMP_ON_MAIN: &str =
    "CREATE TEMP TRIGGER tm AFTER INSERT ON main.t BEGIN INSERT INTO log VALUES (new.b); END";

/// The `log` rows written so far, emptying the table for the next step.
fn take_log(db: &mut Database) -> Vec<String> {
    let rows = query(db, "SELECT v FROM log ORDER BY v");
    let stmt = Parser::parse_sql("DELETE FROM log").expect("parse DELETE");
    let Statement::Delete(delete) = stmt else { panic!("expected DELETE") };
    vibesql_executor::DeleteExecutor::execute(&delete, db).expect("empty log");
    rows
}

fn triggers_named_tm(db: &Database) -> Vec<String> {
    query(db, "SELECT tbl_name FROM sqlite_temp_master WHERE type = 'trigger' AND name = 'tm'")
}

#[test]
fn temp_trigger_on_main_table_binds_to_main() {
    // Whether `temp.t` exists before the trigger or is created after it. Its
    // columns differ from `main.t`, so `new.b` only resolves against main.
    for temp_first in [true, false] {
        let mut db = Database::new();
        run_all(&mut db, &["CREATE TABLE t(a, b)", "CREATE TABLE log(v)"]);
        let mut steps = ["CREATE TEMP TABLE t(x)", TEMP_ON_MAIN];
        if !temp_first {
            steps.reverse();
        }
        run_all(&mut db, &steps);

        assert_eq!(triggers_named_tm(&db), ["t"], "temp_first={temp_first}");
        assert!(sql_of(&db, "sqlite_master", "tm").is_empty());

        run_all(&mut db, &["INSERT INTO temp.t VALUES (1)", "INSERT INTO t VALUES (2)"]);
        assert!(take_log(&mut db).is_empty(), "temp_first={temp_first}");
        run_all(&mut db, &["INSERT INTO main.t VALUES (3, 4)"]);
        assert_eq!(take_log(&mut db), ["4"], "temp_first={temp_first}");
    }
}

#[test]
fn temp_trigger_on_main_table_resolves_when_and_old_against_main() {
    let mut db = shadowed_db();
    run_all(
        &mut db,
        &[
            "INSERT INTO main.t VALUES (1, 2)",
            "CREATE TEMP TRIGGER tm AFTER UPDATE ON main.t WHEN old.b < new.b \
             BEGIN INSERT INTO log VALUES (old.b); END",
            "UPDATE main.t SET b = 5",
        ],
    );
    assert_eq!(take_log(&mut db), ["2"]);
}

#[test]
fn temp_trigger_on_unqualified_table_still_binds_to_temp() {
    let mut db = shadowed_db();
    run_all(
        &mut db,
        &[
            "CREATE TEMP TRIGGER tm AFTER INSERT ON t BEGIN INSERT INTO log VALUES (new.x); END",
            "INSERT INTO main.t VALUES (2, 3)",
            "INSERT INTO temp.t VALUES (7)",
        ],
    );
    assert_eq!(take_log(&mut db), ["7"]);
}

#[test]
fn renaming_main_table_carries_the_temp_trigger() {
    let mut db = shadowed_db();
    run_all(&mut db, &[TEMP_ON_MAIN, "ALTER TABLE main.t RENAME TO u"]);

    assert_eq!(triggers_named_tm(&db), ["u"]);
    let text = sql_of(&db, "sqlite_temp_master", "tm");
    assert!(text[0].contains(r#"ON main."u""#), "{text:?}");

    run_all(&mut db, &["INSERT INTO temp.t VALUES (1)", "INSERT INTO main.u VALUES (3, 4)"]);
    assert_eq!(take_log(&mut db), ["4"]);
}

#[test]
fn altering_the_temp_namesake_leaves_the_temp_trigger_on_main() {
    let mut db = shadowed_db();
    // sqlite3 3.45.1 rejects the last statement (with an empty `error in
    // trigger tm after rename:`); either way the trigger must stay on main.
    run_all(
        &mut db,
        &[
            TEMP_ON_MAIN,
            "ALTER TABLE temp.t ADD COLUMN b",
            "ALTER TABLE temp.t RENAME COLUMN b TO c",
            "ALTER TABLE temp.t RENAME TO other",
        ],
    );
    assert_eq!(triggers_named_tm(&db), ["t"]);
    assert_eq!(sql_of(&db, "sqlite_temp_master", "tm"), sql_of_created(TEMP_ON_MAIN));

    run_all(&mut db, &["INSERT INTO main.t VALUES (3, 4)"]);
    assert_eq!(take_log(&mut db), ["4"]);

    run_all(
        &mut db,
        &["ALTER TABLE main.t RENAME COLUMN b TO c", "INSERT INTO main.t VALUES (5, 6)"],
    );
    assert_eq!(take_log(&mut db), ["6"]);
}

/// The text `sqlite_temp_master` stores for a `CREATE TEMP TRIGGER`.
fn sql_of_created(sql: &str) -> Vec<String> {
    vec![sql.replacen("CREATE TEMP TRIGGER", "CREATE TRIGGER", 1)]
}

#[test]
fn only_dropping_the_main_table_drops_the_temp_trigger() {
    for (rename, drop_main) in
        [(None, "DROP TABLE main.t"), (Some("ALTER TABLE main.t RENAME TO u"), "DROP TABLE main.u")]
    {
        let mut db = shadowed_db();
        run_all(&mut db, &[TEMP_ON_MAIN, "DROP TABLE temp.t"]);
        assert_eq!(triggers_named_tm(&db), ["t"]);

        run_all(&mut db, &["CREATE TEMP TABLE t(x)", "DROP TABLE t"]);
        assert_eq!(triggers_named_tm(&db), ["t"]);

        if let Some(rename) = rename {
            run_all(&mut db, &[rename]);
        }
        run_all(&mut db, &[drop_main]);
        assert!(triggers_named_tm(&db).is_empty(), "{drop_main}");
    }
}

#[test]
fn temp_trigger_on_main_view_is_dropped_with_the_view() {
    let mut db = Database::new();
    run_all(
        &mut db,
        &[
            "CREATE TABLE b(a)",
            "CREATE TABLE log(v)",
            "CREATE VIEW v AS SELECT a FROM b",
            "CREATE TEMP TRIGGER tm INSTEAD OF INSERT ON main.v WHEN new.a > 0 \
             BEGIN INSERT INTO log VALUES (new.a); END",
            "INSERT INTO main.v VALUES (9)",
        ],
    );
    assert_eq!(take_log(&mut db), ["9"]);

    run_all(&mut db, &["DROP VIEW main.v"]);
    assert!(triggers_named_tm(&db).is_empty());
}

#[test]
fn dropping_a_namesake_view_keeps_the_trigger_on_main_view() {
    for create in ["CREATE TRIGGER", "CREATE TEMP TRIGGER"] {
        let mut db = Database::new();
        db.catalog.attach_database("aux", ":memory:").expect("attach aux");
        let trigger = format!(
            "{create} tv INSTEAD OF INSERT ON main.v BEGIN INSERT INTO log VALUES (new.a); END"
        );
        run_all(
            &mut db,
            &[
                "CREATE TABLE log(v)",
                "CREATE VIEW v AS SELECT 1 AS a",
                "CREATE VIEW aux.v AS SELECT 2 AS a",
                &trigger,
                "DROP VIEW aux.v",
                "INSERT INTO main.v VALUES (7)",
            ],
        );

        assert_eq!(query(&db, "SELECT v FROM log"), ["7"], "{create}");
    }
}

#[test]
fn temp_namesake_neither_suppresses_nor_fires_a_main_view_trigger() {
    for namesake in ["CREATE TEMP TABLE v(a)", "CREATE TEMP VIEW v AS SELECT 3 AS a"] {
        let mut db = Database::new();
        run_all(
            &mut db,
            &[
                "CREATE TABLE log(v)",
                "CREATE VIEW v AS SELECT 1 AS a",
                "CREATE TEMP TRIGGER ti INSTEAD OF INSERT ON main.v \
                 BEGIN INSERT INTO log VALUES (new.a); END",
                "CREATE TEMP TRIGGER tu INSTEAD OF UPDATE ON main.v \
                 BEGIN INSERT INTO log VALUES (new.a); END",
                namesake,
                "INSERT INTO main.v VALUES (7)",
                "UPDATE main.v SET a = 8",
            ],
        );
        assert_eq!(query(&db, "SELECT v FROM log"), ["7", "8"], "{namesake}");

        if namesake.contains("VIEW") {
            try_exec(&mut db, "INSERT INTO temp.v VALUES (9)").unwrap_err();
            assert_eq!(query(&db, "SELECT v FROM log"), ["7", "8"]);
        }
    }
}

#[test]
fn drop_column_checks_the_temp_trigger_against_main_only() {
    let mut db = Database::new();
    run_all(
        &mut db,
        &[
            "CREATE TABLE t(a, b)",
            "CREATE TEMP TABLE t(a, b)",
            "CREATE TABLE log(v)",
            "CREATE TEMP TRIGGER tm AFTER INSERT ON main.t \
             BEGIN INSERT INTO log VALUES (new.b); END",
        ],
    );

    let err = try_exec(&mut db, "ALTER TABLE main.t DROP COLUMN b").unwrap_err();
    assert!(err.contains("no such column: new.b"), "{err}");
    run_all(&mut db, &["ALTER TABLE temp.t DROP COLUMN b", "INSERT INTO main.t VALUES (1, 2)"]);
    assert_eq!(query(&db, "SELECT v FROM log"), ["2"]);
}

#[test]
fn drop_column_resolves_bare_table_in_temp_trigger_body() {
    let mut db = Database::new();
    run_all(
        &mut db,
        &[
            "CREATE TABLE main.t(a, b)",
            "CREATE TEMP TABLE t(c, b)",
            "CREATE TABLE log(v)",
            "INSERT INTO temp.t VALUES (0, 42)",
            "CREATE TEMP TRIGGER tm AFTER INSERT ON main.t \
             BEGIN INSERT INTO log SELECT b FROM t; END",
            "ALTER TABLE main.t DROP COLUMN b",
            "INSERT INTO main.t VALUES (1)",
        ],
    );
    assert_eq!(query(&db, "SELECT v FROM log"), ["42"]);
}

#[test]
fn drop_column_rejects_bare_reference_to_altered_table_without_shadow() {
    let mut db = Database::new();
    run_all(
        &mut db,
        &[
            "CREATE TABLE main.t(a, b)",
            "CREATE TABLE log(v)",
            "CREATE TEMP TRIGGER tm AFTER INSERT ON main.t \
             BEGIN INSERT INTO log SELECT b FROM t; END",
        ],
    );
    let err = try_exec(&mut db, "ALTER TABLE main.t DROP COLUMN b").unwrap_err();
    assert!(err.contains("error in trigger tm after drop column: no such column: b"), "{err}");
}

#[test]
fn rename_column_checks_a_main_trigger_in_its_own_schema() {
    let mut db = Database::new();
    run_all(
        &mut db,
        &[
            "CREATE TABLE t(a,b)",
            "CREATE TEMP TABLE t(a,b)",
            "CREATE TABLE lookup(c)",
            "INSERT INTO lookup VALUES(42)",
            "CREATE TRIGGER tr AFTER INSERT ON main.t BEGIN SELECT c FROM t, lookup; END",
        ],
    );
    let err = try_exec(&mut db, "ALTER TABLE main.t RENAME COLUMN b TO c").unwrap_err();
    assert!(err.contains("error in trigger tr after rename: ambiguous column name: c"), "{err}");
    run_all(&mut db, &["INSERT INTO main.t VALUES (1,2)"]);
    assert_eq!(query(&db, "SELECT b FROM main.t"), ["2"]);
}

#[test]
fn drop_column_checks_views_in_their_attached_schema() {
    let mut db = Database::new();
    db.catalog.attach_database("aux", ":memory:").expect("attach aux");
    run_all(
        &mut db,
        &[
            "CREATE TABLE t(a,b)",
            "CREATE TABLE aux.z(k,spare,other)",
            "CREATE VIEW aux.v AS SELECT k FROM z",
            "ALTER TABLE main.t DROP COLUMN b",
            "CREATE TEMP TABLE z(x)",
            "ALTER TABLE aux.z DROP COLUMN spare",
        ],
    );
    let err = try_exec(&mut db, "ALTER TABLE aux.z DROP COLUMN k").unwrap_err();
    assert!(err.contains("error in view v after drop column: no such column: k"), "{err}");

    // An unrelated attachment can even contain a broken namesake of aux.v.
    db.catalog.attach_database("other", ":memory:").expect("attach other");
    run_all(
        &mut db,
        &["CREATE VIEW other.v AS SELECT k FROM missing", "ALTER TABLE aux.z DROP COLUMN other"],
    );
}

#[test]
fn drop_column_resolves_a_shadowing_view_in_a_temp_trigger_body() {
    let mut db = Database::new();
    run_all(
        &mut db,
        &[
            "CREATE TABLE t(a,b)",
            "CREATE TABLE log(v)",
            "CREATE TEMP TRIGGER tm AFTER INSERT ON main.t BEGIN INSERT INTO log SELECT b FROM t; END",
            "CREATE TEMP VIEW t AS SELECT 42 AS b",
            "ALTER TABLE main.t DROP COLUMN b",
            "INSERT INTO main.t VALUES (1)",
        ],
    );
    assert_eq!(take_log(&mut db), ["42"]);
}

#[test]
fn temp_trigger_keeps_the_view_resolved_at_creation() {
    let mut db = Database::new();
    run_all(
        &mut db,
        &[
            "CREATE TABLE log(v)",
            "CREATE VIEW v AS SELECT 1 AS a",
            "CREATE TEMP TRIGGER tm INSTEAD OF INSERT ON v BEGIN INSERT INTO log VALUES(new.a); END",
            "CREATE TEMP VIEW v AS SELECT 2 AS a",
            "INSERT INTO main.v VALUES (7)",
        ],
    );
    assert_eq!(take_log(&mut db), ["7"]);
    let err = try_exec(&mut db, "INSERT INTO temp.v VALUES (8)").unwrap_err();
    assert!(err.contains("without INSTEAD OF trigger"), "{err}");
    run_all(&mut db, &["DROP VIEW temp.v", "INSERT INTO main.v VALUES (9)"]);
    assert_eq!(take_log(&mut db), ["9"]);

    run_all(&mut db, &["CREATE TEMP VIEW v AS SELECT 3 AS a", "DROP VIEW main.v"]);
    assert!(triggers_named_tm(&db).is_empty());
}

#[test]
fn temp_trigger_fires_on_quoted_main_table_containing_a_period() {
    let mut db = Database::new();
    run_all(
        &mut db,
        &[
            "CREATE TABLE main.\"s.t\"(a)",
            "CREATE TABLE temp.\"s.t\"(z)",
            "CREATE TABLE log(v)",
            "CREATE TEMP TRIGGER tm AFTER INSERT ON main.\"s.t\" \
             BEGIN INSERT INTO log VALUES(new.a); END",
            "INSERT INTO main.\"s.t\" VALUES(42)",
        ],
    );
    assert_eq!(query(&db, "SELECT v FROM log"), ["42"]);
}

#[test]
fn column_rename_updates_the_runtime_when_clause_in_subqueries() {
    let mut db = Database::new();
    run_all(
        &mut db,
        &[
            "CREATE TABLE t(a,b)",
            "CREATE TEMP TABLE t(x)",
            "CREATE TABLE log(v)",
            "CREATE TEMP TRIGGER tm AFTER INSERT ON main.t \
             WHEN EXISTS(SELECT 1 WHERE new.b=7) BEGIN INSERT INTO log VALUES(new.a); END",
            "INSERT INTO main.t VALUES(23,7)",
            "ALTER TABLE main.t RENAME COLUMN b TO c",
            "INSERT INTO main.t VALUES(24,7)",
        ],
    );
    assert_eq!(query(&db, "SELECT v FROM log"), ["23", "24"]);
}

#[test]
fn column_rename_rewrites_schema_qualified_sources_in_trigger_bodies() {
    for alter in ["ALTER TABLE main.t RENAME COLUMN b TO c", "ALTER TABLE t RENAME COLUMN b TO c"] {
        let mut db = Database::new();
        run_all(
            &mut db,
            &[
                "CREATE TABLE t(a,b)",
                "CREATE TABLE log(v)",
                "CREATE TEMP TRIGGER tm AFTER INSERT ON main.t \
                 BEGIN INSERT INTO log SELECT b FROM main.t; END",
                alter,
                "INSERT INTO main.t VALUES(1,2)",
            ],
        );
        assert_eq!(query(&db, "SELECT v FROM log"), ["2"], "{alter}");
    }
}

#[test]
fn temp_trigger_on_qualified_system_table_is_rejected() {
    let mut db = Database::new();
    run_all(
        &mut db,
        &[
            "CREATE TABLE seed(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "INSERT INTO seed DEFAULT VALUES",
        ],
    );
    let err = try_exec(
        &mut db,
        "CREATE TEMP TRIGGER tm AFTER INSERT ON main.sqlite_sequence BEGIN SELECT 1; END",
    )
    .unwrap_err();
    assert!(err.contains("cannot create trigger on system table"), "{err}");
}

#[test]
fn detach_drops_the_binding_of_a_temp_view_trigger() {
    let mut db = Database::new();
    db.catalog.attach_database("aux", ":memory:").unwrap();
    run_all(
        &mut db,
        &[
            "CREATE VIEW aux.v AS SELECT 1 AS a",
            "CREATE TABLE log(v)",
            "CREATE TEMP TRIGGER tm INSTEAD OF INSERT ON aux.v \
             BEGIN INSERT INTO log VALUES(new.a); END",
        ],
    );
    db.catalog.detach_database("aux").unwrap();
    db.catalog.attach_database("aux", ":memory:").unwrap();
    run_all(&mut db, &["CREATE VIEW aux.v AS SELECT 2 AS a"]);
    assert!(try_exec(&mut db, "INSERT INTO aux.v VALUES(42)").is_err());
    assert!(query(&db, "SELECT v FROM log").is_empty());
}
