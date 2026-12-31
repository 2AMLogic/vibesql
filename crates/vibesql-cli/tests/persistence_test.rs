// Integration tests for database file persistence (snapshot / SQL-dump path).
//
// These tests assert the snapshot-on-save behavior: the single `.db` file is a
// SQL text dump whose contents can be inspected directly. WAL is on by default
// (issue #5698), which would instead write a binary checkpoint plus `.wal` /
// `-checkpoints/` sibling files. To keep exercising the snapshot path
// deterministically, every subprocess here runs with a temp `$HOME/.vibesqlrc`
// that sets `wal = false`. The WAL crash-recovery path has its own coverage in
// `wal_recovery_test.rs`.

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use tempfile::TempDir;

/// Get the path to the vibesql binary.
/// Uses CARGO_BIN_EXE_vibesql which is set by cargo during test compilation,
/// pointing to the compiled binary in the target directory.
fn vibesql_binary() -> &'static str {
    env!("CARGO_BIN_EXE_vibesql")
}

/// Create a temp `$HOME` containing a `.vibesqlrc` that disables WAL, so these
/// snapshot-path tests are unaffected by the WAL-on-by-default global default
/// and by any sibling files left in `/tmp` from prior runs.
fn snapshot_home() -> TempDir {
    let home = tempfile::tempdir().expect("create temp home");
    fs::write(home.path().join(".vibesqlrc"), "[database]\nwal = false\n")
        .expect("write .vibesqlrc");
    home
}

fn snapshot_command(home: &TempDir, db: &Path, sql: &str) -> Command {
    let mut command = Command::new(vibesql_binary());
    command.arg("--database").arg(db).args(["-c", sql]).env("HOME", home.path());
    command
}

/// Run `vibesql -c <sql>` against `db` in snapshot (wal = false) mode.
fn run_snapshot(home: &TempDir, db: &str, sql: &str) -> std::process::Output {
    snapshot_command(home, Path::new(db), sql).output().expect("Failed to execute command")
}

/// Each call opens the saved snapshot in a fresh CLI process.
fn snapshot_sql(home: &TempDir, db: &Path, sql: &str) -> Vec<Vec<String>> {
    let out = snapshot_command(home, db, sql).args(["--format", "raw"]).output().unwrap();
    assert!(out.status.success(), "{sql}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout)
        .unwrap()
        .split_terminator('\x1e')
        .map(|row| row.split('\x1f').map(str::to_owned).collect())
        .collect()
}

fn snapshot_error(home: &TempDir, db: &Path, sql: &str, expected: &str) {
    let out = snapshot_command(home, db, sql).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{sql} unexpectedly succeeded");
    assert!(stderr.contains(expected), "{sql}: {stderr}");
}

fn run_snapshot_input(command: &mut Command, input: &str) -> String {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success() && stderr.is_empty(), "{input}: {stdout}\n{stderr}");
    stdout
}

fn assert_snapshot_save_decisions(run: impl Fn(&TempDir, &Path, &str) -> String) {
    for primary_key in ["INTEGER PRIMARY KEY", "INTEGER PRIMARY KEY AUTOINCREMENT"] {
        let home = snapshot_home();
        let db = home.path().join("save_decisions.vbsql");
        let run = |input: &str| run(&home, &db, input);
        let reopen = |query| snapshot_sql(&home, &db, query);
        let rows = || reopen("SELECT id, value FROM t ORDER BY id");

        // Close after each write so a later statement cannot accidentally save it.
        run(&format!("CREATE TABLE t(id {primary_key}, value TEXT);\n"));
        assert!(rows().is_empty());
        run("WITH src AS (SELECT 1 AS [a--b]) INSERT INTO t SELECT *, 'inserted' FROM src;\n");
        assert_eq!(rows(), [["1", "inserted"]]);
        run("UPDATE t SET value = 'updated' WHERE id = 1;\n");
        assert_eq!(rows(), [["1", "updated"]]);
        run("REPLACE INTO t VALUES (1, 'replaced');\n");
        assert_eq!(rows(), [["1", "replaced"]]);
        run("INSERT INTO t VALUES (1, 'upserted') ON CONFLICT(id) DO UPDATE SET value = excluded.value;\n");
        assert_eq!(rows(), [["1", "upserted"]]);
        run("DELETE FROM t WHERE id = 1;\n");
        assert!(rows().is_empty());

        run("ALTER TABLE t ADD COLUMN flag INTEGER DEFAULT 7;\n");
        assert!(reopen("SELECT flag FROM t").is_empty());
        run("BEGIN;\nINSERT INTO t(id, value) VALUES (2, 'pending');\n\
             UPDATE t SET value = 'committed' WHERE id = 2;\n/* transaction end */ COMMIT;\n");
        assert_eq!(reopen("SELECT id, value, flag FROM t"), [["2", "committed", "7"]]);
        run("BEGIN;\nDELETE FROM t WHERE id = 2;\nROLLBACK;\n");
        assert_eq!(rows(), [["2", "committed"]]);
        let pending = run("BEGIN;\nDELETE FROM t WHERE id = 2;\nSELECT COUNT(*) FROM t;\n");
        assert!(pending.contains("0\x1e"), "{primary_key}: {pending}");
        assert_eq!(rows(), [["2", "committed"]], "{primary_key}: closed before COMMIT");

        // A rewrite removes this comment even when the table data is identical.
        let marked = format!("-- Read-only sentinel\n{}", fs::read_to_string(&db).unwrap());
        fs::write(&db, &marked).unwrap();
        let selected = run("WITH words AS (SELECT ' INSERT ' AS word) SELECT 21 * 2 FROM words;\n");
        assert!(selected.contains("42\x1e"), "{primary_key}: {selected}");
        assert_eq!(fs::read_to_string(&db).unwrap(), marked, "{primary_key}: SELECT rewrote dump");

        run("TRUNCATE TABLE t;\n");
        assert!(rows().is_empty());
        run("DROP TABLE t;\n");
        snapshot_error(&home, &db, "SELECT * FROM t", "Table 't' not found");
    }
}

#[test]
fn script_saves_only_writes_and_transaction_boundaries() {
    assert_snapshot_save_decisions(|home, db, input| {
        let mut command = Command::new(vibesql_binary());
        command.arg("--database").arg(db).args(["--stdin", "--format", "raw"]);
        run_snapshot_input(command.env("HOME", home.path()), input)
    });
}

#[cfg(target_os = "linux")]
#[test]
fn repl_saves_only_writes_and_transaction_boundaries() {
    assert_snapshot_save_decisions(|home, db, input| {
        // Use util-linux's script to give the CLI a terminal so it enters the REPL.
        let mut command = Command::new("script");
        command
            .args([
                "--quiet",
                "--return",
                "--echo",
                "never",
                "--command",
                "exec \"$VIBESQL_TEST_BIN\" --database \"$VIBESQL_TEST_DB\" --format raw",
                "/dev/null",
            ])
            .env("HOME", home.path())
            .env("SHELL", "/bin/sh")
            .env("TERM", "dumb")
            .env("VIBESQL_TEST_BIN", vibesql_binary())
            .env("VIBESQL_TEST_DB", db);
        let transcript = run_snapshot_input(&mut command, &format!("{input}\\quit\n"));
        assert!(transcript.contains("vibesql> "), "{transcript}");
        assert!(!transcript.contains("Error:"), "{input}: {transcript}");
        transcript
    });
}

#[test]
fn autoincrement_survives_snapshot_reopen() {
    let home = snapshot_home();
    let db = home.path().join("rows.vbsql");
    let sql = |stmt| snapshot_sql(&home, &db, stmt);

    sql("CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)");
    assert_eq!(sql("SELECT COUNT(*) FROM t"), [["0"]]);
    assert!(sql("SELECT * FROM sqlite_sequence").is_empty());

    sql("INSERT INTO t VALUES (NULL), (NULL), (NULL)");
    sql("DELETE FROM t WHERE id = 3");
    assert_eq!(sql("SELECT name, seq FROM sqlite_sequence"), [["t", "3"]]);

    // A second table is emitted after sqlite_sequence in the same dump.
    sql("CREATE TABLE u(id INTEGER PRIMARY KEY AUTOINCREMENT)");
    sql("INSERT INTO u VALUES (20), (30)");
    sql("DELETE FROM u WHERE id = 30");
    let sequences = "SELECT name, seq FROM sqlite_sequence ORDER BY name";
    assert_eq!(sql(sequences), [["t", "3"], ["u", "30"]]);
    sql("INSERT INTO t VALUES (NULL)");
    sql("INSERT INTO u VALUES (NULL)");
    assert_eq!(sql("SELECT id FROM t ORDER BY id"), [["1"], ["2"], ["4"]]);
    assert_eq!(sql("SELECT id FROM u ORDER BY id"), [["20"], ["31"]]);
    assert_eq!(sql(sequences), [["t", "4"], ["u", "31"]]);
}

#[test]
fn altered_sqlite_sequence_survives_snapshot_reopen() {
    let home = snapshot_home();
    let db = home.path().join("altered.vbsql");
    // Older builds allowed ALTER TABLE sqlite_sequence, so saved files may carry it.
    fs::write(
        &db,
        "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT);
         CREATE TABLE sqlite_sequence(name,seq, note TEXT);
         INSERT INTO sqlite_sequence VALUES ('t',41,'kept');",
    )
    .unwrap();
    let sql = |stmt| snapshot_sql(&home, &db, stmt);

    // Each write reopens the snapshot and saves it again.
    let sequences = "SELECT name, seq, note FROM sqlite_sequence WHERE name = 't'";
    sql("CREATE TABLE unaffected(payload TEXT)");
    assert_eq!(sql(sequences), [["t", "41", "kept"]]);
    sql("INSERT INTO t VALUES (NULL)");
    assert_eq!(sql("SELECT id FROM t"), [["42"]]);
    assert_eq!(sql(sequences), [["t", "42", "kept"]]);

    // A table gaining its first counter row must cope with the extra column.
    sql("CREATE TABLE u(id INTEGER PRIMARY KEY AUTOINCREMENT)");
    sql("INSERT INTO u VALUES (NULL)");
    assert_eq!(
        sql("SELECT name, seq FROM sqlite_sequence ORDER BY name"),
        [["t", "42"], ["u", "1"]]
    );
}

#[test]
fn snapshot_sequence_uses_saved_column_default() {
    let home = snapshot_home();
    let db = home.path().join("default.vbsql");
    for constraint in ["CHECK(note IS NOT NULL)", "NOT NULL"] {
        fs::write(
            &db,
            format!(
                "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT);
                 CREATE TABLE sqlite_sequence(name,seq,note TEXT DEFAULT 'ready' {constraint});"
            ),
        )
        .unwrap();

        snapshot_sql(&home, &db, "INSERT INTO t VALUES (NULL)");
        assert_eq!(snapshot_sql(&home, &db, "SELECT id FROM t"), [["1"]]);
        assert_eq!(
            snapshot_sql(&home, &db, "SELECT name, seq, note FROM sqlite_sequence"),
            [["t", "1", "ready"]]
        );
    }
}

#[test]
fn snapshot_sequence_check_failure_rolls_back_insert() {
    let home = snapshot_home();
    let db = home.path().join("checked.vbsql");
    fs::write(
        &db,
        "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT);
         INSERT INTO t VALUES (40);
         CREATE TABLE sqlite_sequence(name,seq,note TEXT CHECK(seq <= 41));
         INSERT INTO sqlite_sequence VALUES ('t',41,'kept');",
    )
    .unwrap();

    for stmt in ["INSERT INTO t VALUES (NULL)", "INSERT OR FAIL INTO t VALUES (NULL)"] {
        snapshot_error(&home, &db, stmt, "CHECK constraint failed: seq <= 41");
        assert_eq!(snapshot_sql(&home, &db, "SELECT id FROM t"), [["40"]]);
        assert_eq!(
            snapshot_sql(&home, &db, "SELECT name, seq, note FROM sqlite_sequence"),
            [["t", "41", "kept"]]
        );
    }
}

#[test]
fn snapshot_sequence_checks_deferred_foreign_keys_at_commit() {
    let home = snapshot_home();
    let db = home.path().join("deferred.vbsql");
    let sql = |stmt| snapshot_sql(&home, &db, stmt);
    // Either the user row or the new counter can queue the violation.
    let fk = "REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED";
    for (child, counter) in [(fk, ""), ("", fk)] {
        fs::write(
            &db,
            format!(
                "CREATE TABLE parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, pid INTEGER {child});
                 CREATE TABLE sqlite_sequence(name,seq,note INTEGER DEFAULT 99 {counter});"
            ),
        )
        .unwrap();

        snapshot_error(
            &home,
            &db,
            "PRAGMA foreign_keys=ON; INSERT INTO t(pid) VALUES (99)",
            "FOREIGN KEY constraint failed",
        );
        assert!(sql("SELECT * FROM t").is_empty());
        assert!(sql("SELECT * FROM sqlite_sequence").is_empty());

        sql("PRAGMA foreign_keys=ON; BEGIN; INSERT INTO t(pid) VALUES (99);
             INSERT INTO parent VALUES (99); COMMIT");
        assert_eq!(sql("SELECT id, pid FROM t"), [["1", "99"]]);
        assert_eq!(sql("SELECT name, seq, note FROM sqlite_sequence"), [["t", "1", "99"]]);
    }
}

#[test]
fn snapshot_sequence_rejects_names_its_affinity_would_rewrite() {
    let home = snapshot_home();
    let db = home.path().join("affinity.vbsql");
    fs::write(
        &db,
        r#"CREATE TABLE sqlite_sequence(name NUMERIC UNIQUE, seq);
           CREATE TABLE "123"(id INTEGER PRIMARY KEY AUTOINCREMENT);
           CREATE TABLE "0123"(id INTEGER PRIMARY KEY AUTOINCREMENT);
           CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT);"#,
    )
    .unwrap();
    let sql = |stmt| snapshot_sql(&home, &db, stmt);
    let rejected = "sqlite_sequence cannot store table name";

    for table in ["123", "0123"] {
        let insert = format!("INSERT INTO \"{table}\" DEFAULT VALUES");
        snapshot_error(&home, &db, &insert, rejected);
        assert!(snapshot_sql(&home, &db, &format!("SELECT id FROM \"{table}\"")).is_empty());
    }
    assert!(sql("SELECT * FROM sqlite_sequence").is_empty());

    // A representable name keeps one counter, within a connection and across saves.
    sql("INSERT INTO t DEFAULT VALUES; INSERT INTO t DEFAULT VALUES");
    sql("DELETE FROM t WHERE id = 2");
    sql("INSERT INTO t DEFAULT VALUES");
    assert_eq!(sql("SELECT id FROM t ORDER BY id"), [["1"], ["3"]]);

    snapshot_error(&home, &db, "ALTER TABLE t RENAME TO \"456\"", rejected);
    assert_eq!(sql("SELECT name, seq FROM sqlite_sequence"), [["t", "3"]]);
    assert_eq!(sql("SELECT id FROM t ORDER BY id"), [["1"], ["3"]]);
}

#[test]
fn snapshot_typed_sequence_keeps_exact_high_water_mark() {
    let home = snapshot_home();
    for seq_type in ["FLOAT", "REAL"] {
        let db = home.path().join(format!("{seq_type}.vbsql"));
        fs::write(
            &db,
            format!(
                "CREATE TABLE sqlite_sequence(name, seq {seq_type});
                 CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT);"
            ),
        )
        .unwrap();
        let sql = |stmt| snapshot_sql(&home, &db, stmt);

        sql("INSERT INTO t VALUES (1), (2), (3)");
        sql("DELETE FROM t WHERE id = 3");
        sql("ALTER TABLE t RENAME TO u");
        assert_eq!(sql("INSERT INTO u DEFAULT VALUES RETURNING id"), [["4"]], "{seq_type}");

        // Neither float type can hold 2^53 + 1, so the whole write is refused.
        snapshot_error(
            &home,
            &db,
            "INSERT INTO u VALUES (9007199254740993)",
            "sqlite_sequence cannot store value 9007199254740993",
        );
        assert_eq!(sql("SELECT id FROM u ORDER BY id"), [["1"], ["2"], ["4"]]);
        sql("DELETE FROM u WHERE id = 4");
        assert_eq!(sql("INSERT INTO u DEFAULT VALUES RETURNING id"), [["5"]], "{seq_type}");
    }
}

#[test]
fn snapshot_replay_keeps_counter_names_older_builds_wrote_directly() {
    let home = snapshot_home();
    let db = home.path().join("legacy.vbsql");
    // Older builds bypassed affinity when writing counter names.
    fs::write(
        &db,
        r#"CREATE TABLE sqlite_sequence(name NUMERIC UNIQUE, seq);
           CREATE TABLE "0123"(id INTEGER PRIMARY KEY AUTOINCREMENT);
           INSERT INTO sqlite_sequence VALUES ('0123', 3);"#,
    )
    .unwrap();
    let sql = |stmt| snapshot_sql(&home, &db, stmt);

    assert_eq!(sql("SELECT name, typeof(name), seq FROM sqlite_sequence"), [["0123", "text", "3"]]);

    sql("ALTER TABLE \"0123\" RENAME TO t");
    assert_eq!(sql("INSERT INTO t DEFAULT VALUES RETURNING id"), [["4"]]);
}

#[test]
fn snapshot_sequence_check_failure_rolls_back_rename() {
    let home = snapshot_home();
    let db = home.path().join("rename.vbsql");
    fs::write(
        &db,
        "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT);
         CREATE TABLE sqlite_sequence(name,seq,note TEXT CHECK(name <> 'retired'));
         INSERT INTO sqlite_sequence VALUES ('t',41,'kept');",
    )
    .unwrap();
    let sql = |stmt| snapshot_sql(&home, &db, stmt);
    let counters = "SELECT name, seq, note FROM sqlite_sequence";

    snapshot_error(
        &home,
        &db,
        "ALTER TABLE t RENAME TO retired",
        "CHECK constraint failed: name <> 'retired'",
    );
    assert_eq!(sql("SELECT name FROM sqlite_schema WHERE name IN ('t', 'retired')"), [["t"]]);
    assert_eq!(sql(counters), [["t", "41", "kept"]]);

    sql("ALTER TABLE t RENAME TO u");
    assert_eq!(sql(counters), [["u", "41", "kept"]]);
    sql("INSERT INTO u VALUES (NULL)");
    assert_eq!(sql("SELECT id FROM u"), [["42"]]);
}

#[test]
fn snapshot_sequence_rename_checks_deferred_foreign_keys_at_commit() {
    let home = snapshot_home();
    let db = home.path().join("rename_fk.vbsql");
    fs::write(
        &db,
        "CREATE TABLE parent(name TEXT PRIMARY KEY);
         INSERT INTO parent VALUES ('t');
         CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT);
         CREATE TABLE sqlite_sequence(seq, name TEXT REFERENCES parent(name) DEFERRABLE INITIALLY DEFERRED);
         INSERT INTO sqlite_sequence VALUES (41,'t');",
    )
    .unwrap();
    let sql = |stmt| snapshot_sql(&home, &db, stmt);
    snapshot_error(
        &home,
        &db,
        "PRAGMA foreign_keys=ON; ALTER TABLE t RENAME TO u",
        "FOREIGN KEY constraint failed",
    );
    assert!(sql("SELECT id FROM t").is_empty());
    assert_eq!(sql("SELECT seq, name FROM sqlite_sequence"), [["41", "t"]]);

    sql("PRAGMA foreign_keys=ON; BEGIN; ALTER TABLE t RENAME TO u;
         INSERT INTO parent VALUES ('u'); COMMIT");
    assert_eq!(sql("SELECT seq, name FROM sqlite_sequence"), [["41", "u"]]);
    assert!(sql("PRAGMA foreign_key_check").is_empty());
}

#[test]
fn snapshot_reordered_sequence_follows_rename_truncate_and_drop() {
    let home = snapshot_home();
    let db = home.path().join("reordered.vbsql");
    fs::write(
        &db,
        "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT);
         CREATE TABLE other(id INTEGER PRIMARY KEY AUTOINCREMENT);
         CREATE TABLE sqlite_sequence(seq,name);
         INSERT INTO sqlite_sequence VALUES (41,'t'), (7,'other');",
    )
    .unwrap();
    let sql = |stmt| snapshot_sql(&home, &db, stmt);
    let counters = "SELECT seq, name FROM sqlite_sequence ORDER BY name";

    sql("ALTER TABLE t RENAME TO u");
    assert_eq!(sql(counters), [["7", "other"], ["41", "u"]]);
    sql("INSERT INTO u VALUES (NULL)");
    assert_eq!(sql("SELECT id FROM u"), [["42"]]);
    sql("TRUNCATE TABLE u RESTART IDENTITY");
    assert_eq!(sql(counters), [["7", "other"]]);
    sql("INSERT INTO u VALUES (NULL)");
    assert_eq!(sql("SELECT id FROM u"), [["1"]]);
    sql("DROP TABLE u");
    assert_eq!(sql(counters), [["7", "other"]]);
}

#[test]
fn snapshot_saves_truncate_in_any_layout() {
    let home = snapshot_home();
    let db = home.path().join("truncate_layout.vbsql");
    let sql = |stmt| snapshot_sql(&home, &db, stmt);
    sql("CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)");

    for truncate in ["TRUNCATE\nTABLE t", "TRUNCATE\tTABLE t", "/* c */ TRUNCATE TABLE t"] {
        sql("INSERT INTO t VALUES (8)");
        sql(truncate);
        assert!(sql("SELECT id FROM t").is_empty(), "{truncate:?}");
        assert!(sql("SELECT name FROM sqlite_sequence").is_empty(), "{truncate:?}");
    }
}

#[test]
fn snapshot_saves_cte_insert_with_comment_marker_in_identifier() {
    let home = snapshot_home();
    let db = home.path().join("cte_insert.vbsql");
    let sql = |stmt| snapshot_sql(&home, &db, stmt);
    sql("CREATE TABLE t(id INTEGER PRIMARY KEY)");

    sql("WITH src AS (SELECT 41 AS [a--b]) INSERT INTO t SELECT * FROM src");

    assert_eq!(sql("SELECT id FROM t"), [["41"]]);
}

#[test]
fn counter_removal_maintains_unique_index_before_reopen() {
    let home = snapshot_home();
    let db = home.path().join("unique_counter.vbsql");
    let snapshot = "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT);
         INSERT INTO t VALUES (41);
         CREATE TABLE sqlite_sequence(seq, name TEXT UNIQUE);
         INSERT INTO sqlite_sequence VALUES (41,'t');";

    for removal in
        ["TRUNCATE TABLE t", "DROP TABLE t; CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT)"]
    {
        fs::write(&db, snapshot).unwrap();
        // One process, so the insert sees the indexes the removal left behind.
        let rows = snapshot_sql(
            &home,
            &db,
            &format!("{removal}; INSERT INTO t VALUES (NULL); SELECT id FROM t"),
        );
        assert_eq!(rows.last().unwrap(), &["1"], "{removal}");
        assert_eq!(snapshot_sql(&home, &db, "SELECT seq, name FROM sqlite_sequence"), [["1", "t"]]);
    }
}

#[test]
fn snapshot_sequence_foreign_key_rejects_drop_and_truncate() {
    let home = snapshot_home();
    let db = home.path().join("counter_parent.vbsql");
    fs::write(
        &db,
        "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT);
         INSERT INTO t VALUES (3);
         CREATE TABLE sqlite_sequence(seq, name TEXT UNIQUE);
         INSERT INTO sqlite_sequence VALUES (3,'t');
         CREATE TABLE keep(counter TEXT REFERENCES sqlite_sequence(name) ON DELETE RESTRICT);
         INSERT INTO keep VALUES ('t');",
    )
    .unwrap();
    let sql = |stmt| snapshot_sql(&home, &db, stmt);

    for stmt in ["DROP TABLE t", "TRUNCATE TABLE t RESTART IDENTITY"] {
        snapshot_error(
            &home,
            &db,
            &format!("PRAGMA foreign_keys=ON; {stmt}"),
            "FOREIGN KEY constraint violation",
        );
        // The rejection must also leave a later save in the same process intact.
        let out =
            snapshot_command(&home, &db, &format!("PRAGMA foreign_keys=ON; BEGIN; {stmt}; COMMIT"))
                .output()
                .unwrap();
        assert!(String::from_utf8_lossy(&out.stderr).contains("FOREIGN KEY constraint violation"));
        assert_eq!(sql("SELECT id FROM t"), [["3"]], "{stmt}");
        assert_eq!(sql("SELECT seq, name FROM sqlite_sequence"), [["3", "t"]], "{stmt}");
        assert!(sql("PRAGMA foreign_key_check").is_empty(), "{stmt}");
    }
}

#[test]
fn snapshot_rename_keeps_counter_referencing_the_renamed_table() {
    let home = snapshot_home();
    let db = home.path().join("counter_child.vbsql");
    fs::write(
        &db,
        "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT);
         INSERT INTO t VALUES (41);
         CREATE TABLE sqlite_sequence(name, seq INTEGER REFERENCES t(id));
         INSERT INTO sqlite_sequence VALUES ('t',41);",
    )
    .unwrap();
    let sql = |stmt| snapshot_sql(&home, &db, stmt);

    sql("PRAGMA foreign_keys=ON; ALTER TABLE t RENAME TO u");
    assert_eq!(sql("SELECT name, seq FROM sqlite_sequence"), [["u", "41"]]);
    assert_eq!(sql("PRAGMA foreign_key_list(sqlite_sequence)")[0][2], "u");
    assert!(sql("PRAGMA foreign_key_check").is_empty());
}

#[test]
fn existing_autoincrement_dump_restores_explicit_sequence_rows() {
    let home = snapshot_home();
    let db = home.path().join("existing.vbsql");
    fs::write(
        &db,
        "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT);
         INSERT INTO t VALUES (2);
         CREATE TABLE sqlite_sequence(name,seq);
         INSERT INTO sqlite_sequence VALUES ('t',3);
         CREATE TABLE u(id INTEGER PRIMARY KEY AUTOINCREMENT);
         INSERT INTO u VALUES (10);",
    )
    .unwrap();

    // u's sequence row was manually deleted before saving. Restoring its live
    // row must preserve that absence just as it preserves t's saved high-water mark.
    assert_eq!(snapshot_sql(&home, &db, "SELECT name, seq FROM sqlite_sequence"), [["t", "3"]]);
    assert_eq!(snapshot_sql(&home, &db, "SELECT id FROM u"), [["10"]]);
}

/// Remove a database file and any WAL sibling files that a prior (WAL-enabled)
/// run may have left behind, so the snapshot path starts from a clean slate.
fn clean_db(db: &str) {
    let _ = fs::remove_file(db);
    let p = Path::new(db);
    let _ = fs::remove_file(p.with_extension("wal"));
    if let (Some(parent), Some(stem)) = (p.parent(), p.file_stem()) {
        let _ = fs::remove_dir_all(parent.join(format!("{}-checkpoints", stem.to_string_lossy())));
    }
}

#[test]
fn test_command_mode_persistence() {
    let home = snapshot_home();
    let test_db = "/tmp/test_vibesql_cmd_mode.db";

    // Clean up any existing test file (and WAL siblings from earlier runs)
    clean_db(test_db);

    // Create a table
    let output = run_snapshot(&home, test_db, "CREATE TABLE test_users (id INTEGER, name TEXT)");
    assert!(output.status.success(), "CREATE TABLE should succeed");

    // Insert data
    let output = run_snapshot(&home, test_db, "INSERT INTO test_users VALUES (1, 'Alice')");
    assert!(output.status.success(), "INSERT should succeed");

    // Verify the file was created
    assert!(std::path::Path::new(test_db).exists(), "Database file should exist");

    // Verify the file contains the expected SQL (note: identifiers are uppercased)
    let content = fs::read_to_string(test_db).expect("Should be able to read database file");
    assert!(
        content.to_uppercase().contains("CREATE TABLE TEST_USERS"),
        "Database should contain CREATE TABLE statement"
    );
    assert!(content.contains("Alice"), "Database should contain inserted data");

    // Query the data in a new session
    let output = run_snapshot(&home, test_db, "SELECT * FROM test_users");
    assert!(output.status.success(), "SELECT should succeed");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Alice"), "Query should return inserted data");

    // Clean up
    clean_db(test_db);
}

#[test]
fn test_multiple_sessions_persistence() {
    let home = snapshot_home();
    let test_db = "/tmp/test_vibesql_multi_session.db";

    // Clean up any existing test file (and WAL siblings from earlier runs)
    clean_db(test_db);

    // Session 1: Create table
    let output =
        run_snapshot(&home, test_db, "CREATE TABLE products (id INTEGER, name TEXT, price REAL)");
    assert!(output.status.success());

    // Session 2: Insert first row
    let output = run_snapshot(&home, test_db, "INSERT INTO products VALUES (1, 'Widget', 9.99)");
    assert!(output.status.success());

    // Session 3: Insert second row
    let output = run_snapshot(&home, test_db, "INSERT INTO products VALUES (2, 'Gadget', 19.99)");
    assert!(output.status.success());

    // Session 4: Query all data
    let output = run_snapshot(&home, test_db, "SELECT * FROM products");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Widget"), "Should contain first row");
    assert!(stdout.contains("Gadget"), "Should contain second row");

    // Clean up
    clean_db(test_db);
}

#[test]
fn test_binary_file_error_message() {
    // Create a fake binary database file (simulating SQLite with non-UTF8 bytes)
    let home = snapshot_home();
    let test_db = "/tmp/test_vibesql_binary.db";
    clean_db(test_db);
    let mut binary_data = b"SQLite format 3\0".to_vec();
    // Add some non-UTF8 bytes
    binary_data.extend_from_slice(&[0xFF, 0xFE, 0xFD, 0xFC, 0x00, 0x01, 0x02]);
    fs::write(test_db, binary_data).expect("Failed to create test file");

    // Try to open it with vibesql
    let output = run_snapshot(&home, test_db, "SELECT 1");

    assert!(!output.status.success(), "Should fail for binary file");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("binary SQLite database") || stderr.contains("SQL dump format"),
        "Error message should mention binary format and SQL dump format. Got: {}",
        stderr
    );

    // Clean up
    clean_db(test_db);
}

#[test]
fn test_new_database_file_creation() {
    let home = snapshot_home();
    let test_db = "/tmp/test_vibesql_new_file.db";

    // Clean up any existing test file (and WAL siblings from earlier runs)
    clean_db(test_db);

    // Create database with a non-existent file path
    let output = run_snapshot(&home, test_db, "CREATE TABLE new_table (id INTEGER)");
    assert!(output.status.success(), "Should succeed creating new database file");

    // Verify the file was created
    assert!(std::path::Path::new(test_db).exists(), "Database file should be created");

    // Verify it contains the table (note: identifiers are uppercased)
    let content = fs::read_to_string(test_db).expect("Should be able to read database file");
    assert!(
        content.to_uppercase().contains("CREATE TABLE NEW_TABLE"),
        "Database should contain the table"
    );

    // Clean up
    clean_db(test_db);
}

#[test]
fn test_untyped_column_persistence() {
    // Regression test for issue #4324: Untyped columns persist as BLOB, breaking reloads
    // When a table with untyped columns is persisted and reloaded, it should still
    // accept any value type (SQLite type affinity behavior).
    let home = snapshot_home();
    let test_db = "/tmp/test_vibesql_untyped_column.db";

    // Clean up any existing test file (and WAL siblings from earlier runs)
    clean_db(test_db);

    // Session 1: Create table with untyped column
    let output = run_snapshot(&home, test_db, "CREATE TABLE t(a)");
    assert!(output.status.success(), "CREATE TABLE should succeed");

    // Session 2: Insert integer value (this was failing before the fix)
    let output = run_snapshot(&home, test_db, "INSERT INTO t VALUES(1)");
    assert!(
        output.status.success(),
        "INSERT integer should succeed after reload. stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Session 3: Insert string value
    let output = run_snapshot(&home, test_db, "INSERT INTO t VALUES('hello')");
    assert!(output.status.success(), "INSERT string should succeed after reload");

    // Session 4: Insert float value
    let output = run_snapshot(&home, test_db, "INSERT INTO t VALUES(3.14)");
    assert!(output.status.success(), "INSERT float should succeed after reload");

    // Session 5: Query all data to verify persistence
    let output = run_snapshot(&home, test_db, "SELECT * FROM t");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("1"), "Should contain integer value");
    assert!(stdout.contains("hello"), "Should contain string value");
    assert!(stdout.contains("3.14"), "Should contain float value");

    // Clean up
    clean_db(test_db);
}
