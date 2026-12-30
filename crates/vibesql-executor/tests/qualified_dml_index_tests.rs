//! Schema-qualified DML must read and maintain the target table's explicit
//! (`CREATE INDEX`) indexes, exactly as the unqualified spelling does
//! (issue #6978). `temp.o` used to miss the index owned by the session temp
//! schema: duplicates were accepted and indexed reads returned wrong rows.

use vibesql_executor::{
    BeginTransactionExecutor, CommitExecutor, CreateIndexExecutor, CreateTableExecutor,
    DeleteExecutor, ExecutorError, InsertExecutor, SelectExecutor, TriggerExecutor, UpdateExecutor,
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
        vibesql_ast::Statement::CreateTrigger(s) => {
            TriggerExecutor::create_trigger(db, &s).map(drop)
        }
        vibesql_ast::Statement::BeginTransaction(s) => {
            BeginTransactionExecutor::execute(&s, db).map(drop)
        }
        vibesql_ast::Statement::Commit(s) => CommitExecutor::execute(&s, db).map(drop),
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

fn returning(db: &mut Database, sql: &str) -> Vec<SqlValue> {
    use vibesql_ast::Statement;
    let result = match Parser::parse_sql(sql).expect(sql) {
        Statement::Update(s) => UpdateExecutor::execute_returning(&s, db).expect(sql).1,
        Statement::Delete(s) => DeleteExecutor::execute_returning(&s, db).expect(sql).1,
        Statement::Insert(s) => InsertExecutor::execute_returning(db, &s).expect(sql).returning,
        other => panic!("unsupported statement: {other:?}"),
    };
    result.expect(sql).rows.into_iter().map(|r| r.values[0].clone()).collect()
}

#[test]
fn qualified_dml_returns_and_changes_only_the_target_row() {
    let schemas = ["main", "aux", "temp"];
    for (target, schema) in schemas.iter().enumerate() {
        let mut db = Database::new();
        db.catalog.attach_database("aux", ":memory:").unwrap();
        let mut expected = [vec![10], vec![20], vec![30]];
        for (owner, values) in schemas.iter().zip(&expected) {
            run_all(
                &mut db,
                &[
                    &format!("CREATE TABLE {owner}.o(k INTEGER PRIMARY KEY, v INTEGER)"),
                    &format!("CREATE UNIQUE INDEX {owner}.ix ON o(v)"),
                    &format!("INSERT INTO {owner}.o VALUES(1,{})", values[0]),
                ],
            );
        }

        let initial = expected[target][0];
        for (statement, new_value) in [
            (format!("UPDATE {schema}.o SET v=v+1 WHERE k=1"), Some(initial + 1)),
            (
                format!("INSERT INTO {schema}.o VALUES(1,51) ON CONFLICT(k) DO UPDATE SET v=o.v+1"),
                Some(initial + 2),
            ),
            (
                format!(
                    "INSERT INTO {schema}.o VALUES(3,{}) ON DUPLICATE KEY UPDATE v=52",
                    initial + 2
                ),
                Some(52),
            ),
            (format!("INSERT OR REPLACE INTO {schema}.o VALUES(2,52)"), Some(52)),
            (format!("DELETE FROM {schema}.o WHERE k=2"), None),
        ] {
            let old_value = expected[target][0];
            let sql = format!("{statement} RETURNING v");
            assert_eq!(
                returning(&mut db, &sql),
                [SqlValue::Integer(new_value.unwrap_or(old_value))],
                "{sql}"
            );
            expected[target] = new_value.into_iter().collect();
            for (owner, values) in schemas.iter().zip(&expected) {
                assert_eq!(
                    ints(&db, &format!("SELECT v FROM {owner}.o")),
                    *values,
                    "{sql}, {owner}"
                );
            }
        }
    }
}

#[test]
fn qualified_replace_uses_only_matching_partial_expression_index_keys() {
    let mut db = shadowed_tables(
        "k INTEGER, v INTEGER",
        &[
            "CREATE UNIQUE INDEX main.expr ON o(abs(k)) WHERE v > 0",
            "INSERT INTO main.o VALUES(1,10),(1,0)",
        ],
    );
    run_all(&mut db, &["INSERT INTO temp.o VALUES(1,90)"]);
    assert_eq!(
        returning(&mut db, "INSERT OR REPLACE INTO main.o VALUES(-1,20) RETURNING v"),
        [SqlValue::Integer(20)]
    );
    assert_eq!(ints(&db, "SELECT v FROM main.o ORDER BY v"), [0, 20]);
    assert_eq!(ints(&db, "SELECT v FROM temp.o"), [90]);
}

#[test]
fn qualified_key_updates_and_deletes_cascade_in_the_target_schema() {
    for target in ["main", "aux", "temp"] {
        let mut db = Database::new();
        db.catalog.attach_database("aux", ":memory:").unwrap();
        db.set_foreign_keys_enabled(true);
        for owner in ["main", "aux", "temp"] {
            run_all(&mut db, &[
                &format!("CREATE TABLE {owner}.o(k INTEGER PRIMARY KEY)"),
                &format!("CREATE TABLE {owner}.child(p INTEGER REFERENCES o(k) ON UPDATE CASCADE ON DELETE CASCADE)"),
                &format!("INSERT INTO {owner}.o VALUES(1)"),
                &format!("INSERT INTO {owner}.child VALUES(1)"),
            ]);
        }
        for (stmt, expected_key) in [
            (format!("INSERT INTO {target}.o VALUES(1) ON CONFLICT(k) DO UPDATE SET k=4"), 4),
            (format!("INSERT INTO {target}.o VALUES(4) ON DUPLICATE KEY UPDATE k=5"), 5),
            (format!("UPDATE {target}.o SET k=2 WHERE k=5"), 2),
        ] {
            run_all(&mut db, &[&stmt]);
            assert_eq!(
                ints(&db, &format!("SELECT p FROM {target}.child")),
                [expected_key],
                "{stmt}"
            );
        }
        for owner in ["main", "aux", "temp"] {
            assert_eq!(
                ints(&db, &format!("SELECT p FROM {owner}.child")),
                [if target == owner { 2 } else { 1 }]
            );
        }
        run_all(&mut db, &[&format!("INSERT OR REPLACE INTO {target}.o VALUES(2)")]);
        assert!(ints(&db, &format!("SELECT p FROM {target}.child")).is_empty());
        run_all(
            &mut db,
            &[
                &format!("INSERT INTO {target}.child VALUES(2)"),
                &format!("DELETE FROM {target}.o WHERE k=2"),
            ],
        );
        for owner in ["main", "aux", "temp"] {
            let expected = if target == owner { vec![] } else { vec![1] };
            assert_eq!(ints(&db, &format!("SELECT p FROM {owner}.child")), expected);
        }
    }
}

#[test]
fn qualified_dml_fires_only_triggers_bound_to_its_target() {
    let mut db = Database::new();
    db.set_recursive_triggers(true);
    run_all(
        &mut db,
        &[
            "CREATE TABLE o(k INTEGER PRIMARY KEY, v INTEGER)",
            "CREATE TABLE log(v INTEGER)",
            "CREATE TRIGGER mu AFTER UPDATE ON o BEGIN INSERT INTO log VALUES(NEW.v); END",
            "CREATE TRIGGER md AFTER DELETE ON o BEGIN INSERT INTO log VALUES(OLD.v); END",
            "CREATE TEMP TABLE o(k INTEGER PRIMARY KEY, v INTEGER)",
            "CREATE TEMP TABLE log(v INTEGER)",
            "CREATE TEMP TRIGGER tu AFTER UPDATE ON o BEGIN INSERT INTO log VALUES(NEW.v); END",
            "CREATE TEMP TRIGGER td AFTER DELETE ON o BEGIN INSERT INTO log VALUES(OLD.v); END",
            "INSERT INTO main.o VALUES(1,10)",
            "INSERT INTO temp.o VALUES(1,20)",
            "UPDATE main.o SET v=11 WHERE k=1",
            "INSERT INTO main.o VALUES(1,30) ON CONFLICT(k) DO UPDATE SET v=12",
            "INSERT INTO main.o VALUES(1,30) ON DUPLICATE KEY UPDATE v=13",
            "INSERT OR REPLACE INTO main.o VALUES(1,14)",
            "DELETE FROM main.o WHERE k=1",
            "UPDATE temp.o SET v=21 WHERE k=1",
            "DELETE FROM temp.o WHERE k=1",
        ],
    );
    assert_eq!(ints(&db, "SELECT v FROM main.log"), [11, 12, 13, 13, 14]);
    assert_eq!(ints(&db, "SELECT v FROM temp.log"), [21, 21]);
}

#[test]
fn qualified_upsert_runs_insert_and_update_triggers_and_returns_the_new_image() {
    let mut db = shadowed_tables("k INTEGER PRIMARY KEY, v INTEGER", &[
        "INSERT INTO main.o VALUES(1,10)",
        "CREATE TABLE log(v INTEGER)",
        "CREATE TRIGGER bi BEFORE INSERT ON o BEGIN INSERT INTO log VALUES(NEW.v); END",
        "CREATE TRIGGER au AFTER UPDATE ON o WHEN NEW.v < 50 BEGIN UPDATE o SET v=80 WHERE k=NEW.k; END",
    ]);
    run_all(&mut db, &["INSERT INTO temp.o VALUES(1,20)"]);
    for arm in ["ON CONFLICT(k) DO UPDATE SET v=12", "ON DUPLICATE KEY UPDATE v=12"] {
        let sql = format!("INSERT INTO main.o VALUES(1,99) {arm} RETURNING v");
        assert_eq!(returning(&mut db, &sql), [SqlValue::Integer(12)], "{sql}");
        assert_eq!(ints(&db, "SELECT v FROM main.o"), [80]);
        assert_eq!(ints(&db, "SELECT v FROM temp.o"), [20]);
    }
    assert_eq!(ints(&db, "SELECT v FROM main.log"), [99, 99]);
}

#[test]
fn deferred_fk_recheck_uses_the_original_schema_at_commit() {
    let mut db = Database::new();
    db.set_foreign_keys_enabled(true);
    run_all(
        &mut db,
        &[
            "CREATE TABLE o(k INTEGER PRIMARY KEY)",
            "CREATE TABLE child(p INTEGER REFERENCES o(k) DEFERRABLE INITIALLY DEFERRED)",
            "INSERT INTO main.o VALUES(1)",
            "INSERT INTO main.child VALUES(1)",
            "CREATE TEMP TABLE o(k INTEGER PRIMARY KEY)",
            "CREATE TEMP TABLE child(p INTEGER REFERENCES o(k) DEFERRABLE INITIALLY DEFERRED)",
            "INSERT INTO temp.o VALUES(1)",
            "BEGIN",
            "DELETE FROM main.o WHERE k=1",
        ],
    );
    let error = run(&mut db, "COMMIT").expect_err("main.child is still orphaned");
    assert!(error.to_string().contains("FOREIGN KEY"), "{error}");
}

#[test]
fn qualified_update_from_reads_its_target_and_resolves_the_source_independently() {
    let mut db = Database::new();
    run_all(
        &mut db,
        &[
            "CREATE TABLE main.o(k INTEGER PRIMARY KEY, v INTEGER)",
            "CREATE TEMP TABLE o(k INTEGER PRIMARY KEY, v INTEGER)",
            "CREATE TEMP TABLE src(k INTEGER, delta INTEGER)",
            "INSERT INTO main.o VALUES(1,10)",
            "INSERT INTO temp.o VALUES(2,20)",
            "INSERT INTO src VALUES(1,7)",
            "UPDATE main.o SET v=o.v+src.delta FROM src WHERE o.k=src.k",
        ],
    );
    assert_eq!(ints(&db, "SELECT v FROM main.o"), [17]);
    assert_eq!(ints(&db, "SELECT v FROM temp.o"), [20]);
}

#[test]
fn qualified_pk_fast_paths_invalidate_the_cached_table_for_all_spellings() {
    let mut db =
        shadowed_tables("k INTEGER PRIMARY KEY, v INTEGER", &["INSERT INTO o VALUES(1,10)"]);
    run_all(&mut db, &["INSERT INTO temp.o VALUES(1,20)"]);
    db.pre_warm_columnar_cache(&["o", "main.o"]).unwrap();
    run_all(&mut db, &["UPDATE main.o SET v=9 WHERE k=1", "DELETE FROM temp.o WHERE k=1"]);
    assert_eq!(ints(&db, "SELECT v FROM main.o"), [9]);
    assert_eq!(db.get_columnar("o").unwrap().unwrap().row_count(), 0);
    assert_eq!(db.get_columnar("main.o").unwrap().unwrap().row_count(), 1);
}

#[test]
fn replace_select_processes_conflicts_on_the_named_table() {
    let mut db =
        shadowed_tables("k INTEGER PRIMARY KEY, v INTEGER", &["INSERT INTO o VALUES(1,10)"]);
    run_all(
        &mut db,
        &[
            "INSERT INTO temp.o VALUES(1,20)",
            "CREATE TEMP TABLE src(k INTEGER PRIMARY KEY, v INTEGER)",
            "INSERT INTO src VALUES(1,30)",
            "INSERT OR REPLACE INTO main.o SELECT * FROM src",
        ],
    );
    assert_eq!(ints(&db, "SELECT v FROM main.o"), [30]);
    assert_eq!(ints(&db, "SELECT v FROM temp.o"), [20]);
}
