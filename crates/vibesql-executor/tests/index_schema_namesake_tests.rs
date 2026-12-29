//! Regression tests for issue #6974: `ALTER TABLE ... RENAME TO` and
//! `DROP TABLE` matched physical indexes on the bare table name, so they also
//! moved or destroyed the indexes of a same-named table in another schema,
//! whose `UNIQUE` constraints then stopped being enforced.

use vibesql_executor::{
    AlterTableExecutor, CreateIndexExecutor, CreateTableExecutor, DropTableExecutor, ExecutorError,
    InsertExecutor,
};
use vibesql_parser::Parser;
use vibesql_storage::Database;

fn exec(db: &mut Database, sql: &str) -> Result<(), ExecutorError> {
    match Parser::parse_sql(sql).expect("test SQL should parse") {
        vibesql_ast::Statement::CreateTable(s) => {
            CreateTableExecutor::execute_with_source(&s, db, Some(sql)).map(|_| ())
        }
        vibesql_ast::Statement::CreateIndex(s) => CreateIndexExecutor::execute(&s, db).map(|_| ()),
        vibesql_ast::Statement::AlterTable(s) => {
            AlterTableExecutor::execute_with_source(&s, db, Some(sql)).map(|_| ())
        }
        vibesql_ast::Statement::DropTable(s) => DropTableExecutor::execute(&s, db).map(|_| ()),
        vibesql_ast::Statement::Insert(s) => InsertExecutor::execute(db, &s).map(|_| ()),
        other => panic!("unexpected statement in test: {other:?}"),
    }
}

fn exec_ok(db: &mut Database, sql: &str) {
    exec(db, sql).unwrap_or_else(|e| panic!("statement should succeed: {sql}: {e}"));
}

fn database(setup: &[&str]) -> Database {
    let mut db = Database::new();
    db.catalog.attach_database("aux", ":memory:").expect("ATTACH DATABASE");
    for sql in setup {
        exec_ok(&mut db, sql);
    }
    db
}

/// Storage key of `name` in `schema` (`main` indexes are stored bare).
fn index_key(db: &Database, schema: &str, name: &str) -> String {
    match schema {
        "main" => name.to_string(),
        "temp" => format!("{}.{name}", db.catalog.temp_schema_name()),
        other => format!("{other}.{name}"),
    }
}

fn has_index(db: &Database, schema: &str, name: &str) -> bool {
    let key = index_key(db, schema, name);
    db.list_indexes().iter().any(|k| k.eq_ignore_ascii_case(&key))
}

/// The `table_name` the physical index is attached to.
fn indexed_table(db: &Database, schema: &str, name: &str) -> String {
    let index = db.get_index(&index_key(db, schema, name)).expect("physical index should exist");
    index.table_name.to_lowercase()
}

/// A second identical row must be rejected by `table`'s `UNIQUE` index.
fn assert_unique_enforced(db: &mut Database, table: &str) {
    exec_ok(db, &format!("INSERT INTO {table} VALUES(1)"));
    assert!(
        exec(db, &format!("INSERT INTO {table} VALUES(1)")).is_err(),
        "UNIQUE must still be enforced on {table}"
    );
}

/// `(schema, index)` for each namesake table `t`, in creation order.
const NAMESAKES: [(&str, &str); 3] = [("main", "i"), ("temp", "j"), ("aux", "k")];

fn three_namesakes() -> Database {
    database(&[
        "CREATE TABLE t(a)",
        "CREATE UNIQUE INDEX i ON t(a)",
        "CREATE TEMP TABLE t(a)",
        "CREATE UNIQUE INDEX temp.j ON t(a)",
        "CREATE TABLE aux.t(a)",
        "CREATE UNIQUE INDEX aux.k ON t(a)",
    ])
}

/// Every namesake other than `changed` keeps its index on `t`, and `UNIQUE` is
/// enforced on the one an unqualified `t` now resolves to.
fn assert_others_untouched(db: &mut Database, changed: &str, context: &str) {
    for (schema, index) in NAMESAKES.iter().filter(|(schema, _)| *schema != changed) {
        assert!(has_index(db, schema, index), "{context}: lost {schema}.{index}");
        assert_eq!(indexed_table(db, schema, index), "t", "{context}: moved {schema}.{index}");
    }
    assert_unique_enforced(db, "t");
}

/// `(statement target, schema it resolves to)`; unqualified `t` is the temp one.
const TARGETS: [(&str, &str); 4] =
    [("main.t", "main"), ("temp.t", "temp"), ("aux.t", "aux"), ("t", "temp")];

#[test]
fn rename_leaves_other_schemas_indexes_in_place() {
    for (target, changed) in TARGETS {
        let mut db = three_namesakes();
        let sql = format!("ALTER TABLE {target} RENAME TO u");
        exec_ok(&mut db, &sql);

        let (_, index) = NAMESAKES.iter().find(|(schema, _)| *schema == changed).unwrap();
        assert_eq!(indexed_table(&db, changed, index), "u", "{sql}: index should follow");
        assert_others_untouched(&mut db, changed, &sql);
    }
}

#[test]
fn drop_leaves_other_schemas_indexes_in_place() {
    for (target, changed) in TARGETS {
        let mut db = three_namesakes();
        let sql = format!("DROP TABLE {target}");
        exec_ok(&mut db, &sql);

        let (_, index) = NAMESAKES.iter().find(|(schema, _)| *schema == changed).unwrap();
        assert!(!has_index(&db, changed, index), "{sql}: {changed}.{index} should be gone");
        assert_others_untouched(&mut db, changed, &sql);
    }
}

#[test]
fn lone_temp_or_attached_table_keeps_indexes_on_rename_and_loses_them_on_drop() {
    for (create, schema) in [("CREATE TEMP TABLE t", "temp"), ("CREATE TABLE aux.t", "aux")] {
        for constraint in ["", " PRIMARY KEY", " UNIQUE"] {
            let mut db = database(&[&format!("{create}(a TEXT{constraint}, b)")]);
            exec_ok(&mut db, &format!("CREATE UNIQUE INDEX {schema}.x ON t(b)"));
            let has_implicit = !constraint.is_empty();

            exec_ok(&mut db, "ALTER TABLE t RENAME TO u");
            assert_eq!(indexed_table(&db, schema, "x"), "u");
            if has_implicit {
                assert_eq!(indexed_table(&db, schema, "sqlite_autoindex_u_1"), "u");
            }
            exec_ok(&mut db, "INSERT INTO u VALUES('p', 1)");
            assert!(exec(&mut db, "INSERT INTO u VALUES('q', 1)").is_err(), "{create}{constraint}");
            if has_implicit {
                assert!(exec(&mut db, "INSERT INTO u VALUES('p', 2)").is_err());
            }

            exec_ok(&mut db, "DROP TABLE u");
            assert_eq!(db.list_indexes(), Vec::<String>::new(), "{create}{constraint}");
        }
    }
}

/// An implicit index must belong to the table that declared the constraint even
/// when a TEMP namesake shadows the bare name. (An `aux` table in the same
/// position cannot be created yet, see #6968.)
#[test]
fn implicit_index_created_under_a_temp_namesake_belongs_to_its_own_table() {
    let create = "CREATE TABLE main.t(a TEXT UNIQUE)";
    let autoindex = "sqlite_autoindex_t_1";
    let mut db = database(&["CREATE TEMP TABLE t(z)", create]);
    assert!(has_index(&db, "main", autoindex));

    exec_ok(&mut db, "DROP TABLE temp.t");
    assert!(has_index(&db, "main", autoindex), "dropped with the temp table");

    exec_ok(&mut db, "CREATE TEMP TABLE t(z)");
    exec_ok(&mut db, "DROP TABLE main.t");
    assert!(!has_index(&db, "main", autoindex), "stranded by DROP TABLE");
    exec_ok(&mut db, create);
}

#[test]
fn spatial_indexes_of_other_schemas_survive_drop_and_rename() {
    for sql in ["DROP TABLE main.g", "ALTER TABLE main.g RENAME TO h"] {
        let mut db = database(&[
            "CREATE TABLE g(p POINT)",
            "CREATE TEMP TABLE g(p POINT)",
            "CREATE SPATIAL INDEX temp.s ON g(p)",
        ]);
        exec_ok(&mut db, sql);
        let key = index_key(&db, "temp", "s");
        assert!(db.spatial_index_exists(&key), "{sql} removed the temp table's spatial index");

        exec_ok(&mut db, "DROP TABLE temp.g");
        assert!(!db.spatial_index_exists(&key));
    }
}
