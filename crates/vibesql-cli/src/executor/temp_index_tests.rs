//! Indexes of TEMP tables are session-scoped and must not reach any persisted
//! or exported image of the database (#6967).

use super::SqlExecutor;

/// Both CLI persistence paths: the SQL dump and the WAL-backed checkpoint.
const WAL_MODES: [bool; 2] = [false, true];

/// One TEMP table per way of getting an index onto it.
const TEMP_OBJECTS: &[&str] = &[
    "CREATE TEMP TABLE t_btree (y INTEGER)",
    "CREATE INDEX temp_btree ON t_btree(y)",
    "CREATE TEMP TABLE t_spatial (g TEXT)",
    "CREATE SPATIAL INDEX temp_spatial ON t_spatial(g)",
    "CREATE TEMP TABLE t_ivf (v VECTOR(3))",
    "CREATE INDEX temp_ivf ON t_ivf USING ivfflat (v vector_l2_ops)",
    "CREATE TEMP TABLE t_hnsw (v VECTOR(3))",
    "CREATE INDEX temp_hnsw ON t_hnsw USING hnsw (v vector_l2_ops)",
    // Implicit constraint indexes are persisted by the checkpoint too.
    "CREATE TEMP TABLE t_implicit (a TEXT PRIMARY KEY, b INTEGER UNIQUE)",
    "CREATE TEMP TABLE t_worowid (a INTEGER PRIMARY KEY, b TEXT) WITHOUT ROWID",
];

/// Run `statements` in a file-backed session, save, then re-open the file.
/// `check` sees the live session just after the save.
fn save_and_reopen(
    wal: bool,
    statements: &[&str],
    check: impl FnOnce(&mut SqlExecutor),
) -> (tempfile::TempDir, SqlExecutor) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m.vbsql").to_str().unwrap().to_string();

    {
        let mut ex = SqlExecutor::new_with_wal(Some(path.clone()), wal).unwrap();
        for sql in statements {
            ex.execute(sql).unwrap_or_else(|e| panic!("wal={wal}: {sql}: {e}"));
        }
        ex.save_database(&path).unwrap();
        check(&mut ex);
    }

    let reopened = SqlExecutor::new_with_wal(Some(path), wal)
        .unwrap_or_else(|e| panic!("wal={wal}: re-open failed: {e}"));
    (dir, reopened)
}

/// Names of every index in the database, whichever registry holds it.
fn index_names(ex: &SqlExecutor) -> Vec<String> {
    let mut names = ex.db.list_indexes();
    names.extend(ex.db.list_spatial_indexes());
    names.extend(ex.db.catalog.list_all_indexes().into_iter().map(|m| m.name.clone()));
    names.sort();
    names.dedup();
    names
}

#[test]
fn test_temp_table_indexes_are_not_persisted() {
    let statements =
        [&["CREATE TABLE m_t (x INTEGER)", "CREATE INDEX mi ON m_t(x)"][..], TEMP_OBJECTS].concat();

    for wal in WAL_MODES {
        let (_dir, ex) = save_and_reopen(wal, &statements, |live| {
            // Saving leaves the session's own indexes alone.
            for name in ["temp_btree", "temp_ivf", "temp_hnsw"] {
                assert!(live.db.index_exists(name), "wal={wal}: {name} dropped by save");
            }
            assert!(live.db.spatial_index_exists("temp_spatial"), "wal={wal}");
        });

        assert!(ex.db.get_table("m_t").is_some(), "wal={wal}");
        assert_eq!(index_names(&ex), ["mi"], "wal={wal}");
    }
}

#[test]
fn test_temp_unique_index_does_not_rebind_to_same_named_main_table() {
    let statements = [
        "CREATE TABLE t (x INTEGER)",
        "CREATE TEMP TABLE t (x INTEGER)",
        // Unqualified `t` resolves to the TEMP table.
        "CREATE UNIQUE INDEX temp_unique ON t(x)",
    ];

    for wal in WAL_MODES {
        let (_dir, mut ex) = save_and_reopen(wal, &statements, |live| {
            live.execute("INSERT INTO t VALUES (1)").unwrap();
            assert!(live.execute("INSERT INTO t VALUES (1)").is_err(), "wal={wal}");
        });

        assert!(index_names(&ex).is_empty(), "wal={wal}: {:?}", index_names(&ex));
        ex.execute("INSERT INTO main.t VALUES (1)").unwrap();
        ex.execute("INSERT INTO main.t VALUES (1)")
            .unwrap_or_else(|e| panic!("wal={wal}: main.t gained a UNIQUE index: {e}"));
    }
}

#[test]
fn test_temp_namesake_does_not_replace_main_index() {
    // A bare-name lookup resolves to the TEMP index first; filtering on that
    // result would drop `main`'s index along with the TEMP one.
    let statements = [
        "CREATE TABLE m_t (x INTEGER, g TEXT)",
        "CREATE INDEX same ON m_t(x)",
        "CREATE SPATIAL INDEX same_spatial ON m_t(g)",
        "CREATE TEMP TABLE tt (y INTEGER, h TEXT)",
        "CREATE INDEX same ON tt(y) WHERE y > 0",
        "CREATE SPATIAL INDEX same_spatial ON tt(h)",
    ];

    for wal in WAL_MODES {
        let (_dir, ex) = save_and_reopen(wal, &statements, |_| {});

        let index = ex.db.get_index("same").unwrap_or_else(|| panic!("wal={wal}: main.same lost"));
        assert_eq!(index.table_name, "m_t", "wal={wal}");
        let catalog = ex.db.catalog.get_index("m_t", "same").unwrap();
        assert!(catalog.where_clause.is_none(), "wal={wal}: took the TEMP predicate");
        let spatial = ex.db.get_spatial_index_metadata("same_spatial").unwrap();
        assert_eq!(spatial.table_name, "m_t", "wal={wal}");
    }
}

#[test]
fn test_temp_table_indexes_are_not_exported() {
    let statements =
        [&["CREATE TABLE m_t (x INTEGER)", "CREATE INDEX mi ON m_t(x)"][..], TEMP_OBJECTS].concat();
    let mut ex = SqlExecutor::new(None).unwrap();
    for sql in &statements {
        ex.execute(sql).unwrap();
    }
    let dir = tempfile::tempdir().unwrap();

    let json_path = dir.path().join("m.json");
    ex.db.save_json(&json_path).unwrap();
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&json_path).unwrap()).unwrap();
    let json_indexes: Vec<&str> =
        json["indexes"].as_array().unwrap().iter().map(|i| i["name"].as_str().unwrap()).collect();
    assert_eq!(json_indexes, ["mi"]);

    let sqlite_path = dir.path().join("m.sqlite");
    let result = crate::sqlite_io::export_sqlite(&ex.db, &sqlite_path).unwrap();
    assert!(result.warnings.is_empty(), "{:?}", result.warnings);
    let conn = rusqlite::Connection::open(&sqlite_path).unwrap();
    let mut query = conn.prepare("SELECT name FROM sqlite_master WHERE type = 'index'").unwrap();
    let sqlite_indexes: Vec<String> =
        query.query_map([], |row| row.get(0)).unwrap().map(Result::unwrap).collect();
    assert_eq!(sqlite_indexes, ["mi"]);
}
