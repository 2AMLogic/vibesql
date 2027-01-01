// ============================================================================
// WAL Recovery Integration Tests — issue #5698
// ============================================================================
//
// Phase 1 wired VibeSQL's WAL + crash-recovery engine into the CLI behind the
// `[database] wal = true` config flag. Phase 2 (this file's current state) makes
// committed *row data* (DML) durable across an unclean shutdown by replaying
// Insert/Update/Delete from the WAL, and flips `wal` on by default.
//
// These tests assert:
//
//   * DDL (table schemas) survives an unclean shutdown via WAL replay.
//   * DML (row data) survives an unclean shutdown via WAL replay — both inserts and the
//     post-recovery state of updates/deletes.
//   * Uncommitted rows (BEGIN ... INSERT, no COMMIT before the crash) are NOT replayed.
//   * End-to-end: a real `vibesql` subprocess survives a SIGKILL with both its table schema and its
//     committed rows intact on reopen.

use std::{
    fs,
    path::Path,
    process::{Child, Command, Stdio},
};

use vibesql_catalog::{ColumnSchema, TableSchema};
use vibesql_storage::{
    wal::{PersistenceConfig, PersistenceEngine, RecoveryManager},
    Database, Row,
};
use vibesql_types::{DataType, SqlValue};

fn vibesql_binary() -> &'static str {
    env!("CARGO_BIN_EXE_vibesql")
}

/// Build a minimal single-column table schema for tests.
fn simple_schema(name: &str) -> TableSchema {
    TableSchema::new(
        name.to_string(),
        vec![ColumnSchema::new("id".to_string(), DataType::Integer, true)],
    )
}

/// Derive the WAL sibling paths the CLI uses for a given database path.
fn wal_paths(db_path: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let wal = db_path.with_extension("wal");
    let stem = db_path.file_stem().unwrap().to_string_lossy().to_string();
    let dir = db_path.parent().unwrap().join(format!("{stem}-checkpoints"));
    (wal, dir)
}

// ----------------------------------------------------------------------------
// In-process recovery tests (exercise the WAL replay path directly)
// ----------------------------------------------------------------------------

/// DDL is durable across a crash via WAL replay (no checkpoint written).
///
/// We emit a `CreateTable` op to the WAL, force it to disk with
/// `sync_persistence`, then *forget* to write a checkpoint (simulating a crash
/// before the next `\save`). Recovery must reconstruct the table by replaying
/// the WAL alone.
#[test]
fn test_ddl_survives_crash_via_wal_replay() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("ddl_replay.vbsql");
    let (wal_path, checkpoint_dir) = wal_paths(&db_path);

    // --- Session 1: write DDL to the WAL, flush, then "crash" (no checkpoint).
    {
        let mut db = Database::new();
        let engine = PersistenceEngine::new(&wal_path, PersistenceConfig::default()).unwrap();
        db.enable_persistence(engine);

        db.create_table(simple_schema("survivors")).unwrap();

        // Force the WAL entry to disk. After this, the CreateTable op is durable
        // in the WAL file even though we never created a checkpoint.
        db.sync_persistence().unwrap();
        // `db` drops here (clean engine shutdown) — but the data is already on
        // disk in the WAL, which is what recovery will read.
    }

    // No checkpoint should have been produced by this flow.
    assert!(
        !checkpoint_dir.exists() || fs::read_dir(&checkpoint_dir).unwrap().next().is_none(),
        "no checkpoint should exist; recovery must rely on WAL replay"
    );

    // --- Session 2: recover purely from the WAL and assert the table is back.
    let manager = RecoveryManager::new(&checkpoint_dir).with_wal(&wal_path);
    let (recovered, stats) = manager.recover().unwrap();

    assert!(
        recovered.list_tables().iter().any(|t| t.to_lowercase().contains("survivors")),
        "DDL (table schema) must survive a crash via WAL replay; tables = {:?}",
        recovered.list_tables()
    );
    assert!(stats.tables_created >= 1, "recovery stats should record the replayed CreateTable");
}

/// DML (row data) survives a crash via WAL replay (Phase 2, #5698).
///
/// `RecoveryManager::apply_op` now applies Insert/Update/Delete during replay,
/// routed by the inline `table_name` carried in WAL format v2 DML ops. We emit a
/// CreateTable + a couple of Inserts to the WAL, flush, then "crash" with no
/// checkpoint. Recovery must restore both the schema AND the rows.
#[test]
fn test_dml_survives_crash_via_wal_replay() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("dml_replay.vbsql");
    let (wal_path, checkpoint_dir) = wal_paths(&db_path);

    // --- Session 1: create a table and insert rows, flush, then "crash".
    {
        let mut db = Database::new();
        let engine = PersistenceEngine::new(&wal_path, PersistenceConfig::default()).unwrap();
        db.enable_persistence(engine);

        db.create_table(simple_schema("rows_survive")).unwrap();
        db.insert_row("rows_survive", Row::from_vec(vec![SqlValue::Integer(1)])).unwrap();
        db.insert_row("rows_survive", Row::from_vec(vec![SqlValue::Integer(2)])).unwrap();

        db.sync_persistence().unwrap();
    }

    // No checkpoint was written: recovery relies on WAL replay alone.
    assert!(
        !checkpoint_dir.exists() || fs::read_dir(&checkpoint_dir).unwrap().next().is_none(),
        "no checkpoint should exist; DML must be recovered from the WAL"
    );

    // --- Session 2: recover from the WAL.
    let manager = RecoveryManager::new(&checkpoint_dir).with_wal(&wal_path);
    let (recovered, stats) = manager.recover().unwrap();

    let table_name = recovered
        .list_tables()
        .into_iter()
        .find(|t| t.to_lowercase().contains("rows_survive"))
        .expect("table schema should be recovered via WAL replay");

    assert_eq!(stats.inserts_applied, 2, "both inserts should be replayed");

    let table = recovered.get_table(&table_name).expect("table exists after recovery");
    let rows: Vec<_> = table.scan_live().map(|(_, r)| r.clone()).collect();
    assert_eq!(rows.len(), 2, "both committed rows must survive a crash via WAL replay");
    assert_eq!(rows[0].values[0], SqlValue::Integer(1));
    assert_eq!(rows[1].values[0], SqlValue::Integer(2));
}

/// Uncommitted rows (an open transaction at crash time) are NOT replayed.
///
/// A `TxnBegin` followed by an insert, with no `TxnCommit` before the crash,
/// leaves the insert buffered in the recovery `TransactionTracker` and it must
/// be discarded.
#[test]
fn test_uncommitted_dml_not_replayed() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("uncommitted.vbsql");
    let (wal_path, checkpoint_dir) = wal_paths(&db_path);

    // --- Session 1: one committed (auto-commit) insert, then an OPEN
    // transaction with an insert that never commits before the "crash".
    {
        let mut db = Database::new();
        let engine = PersistenceEngine::new(&wal_path, PersistenceConfig::default()).unwrap();
        db.enable_persistence(engine);

        db.create_table(simple_schema("txn")).unwrap();
        db.insert_row("txn", Row::from_vec(vec![SqlValue::Integer(1)])).unwrap();

        db.begin_transaction().unwrap();
        db.insert_row("txn", Row::from_vec(vec![SqlValue::Integer(2)])).unwrap();
        // No commit_transaction(): simulate a crash mid-transaction.

        db.sync_persistence().unwrap();
    }

    // --- Session 2: recover and assert only the committed row is present.
    let manager = RecoveryManager::new(&checkpoint_dir).with_wal(&wal_path);
    let (recovered, _stats) = manager.recover().unwrap();

    let table_name = recovered
        .list_tables()
        .into_iter()
        .find(|t| t.to_lowercase().contains("txn"))
        .expect("table schema should be recovered");

    let table = recovered.get_table(&table_name).unwrap();
    let rows: Vec<_> = table.scan_live().map(|(_, r)| r.clone()).collect();
    assert_eq!(rows.len(), 1, "only the committed row may survive; uncommitted row discarded");
    assert_eq!(rows[0].values[0], SqlValue::Integer(1));
}

/// Sorted integer ids of every live row in the (single) table whose name
/// contains `needle`.
fn recovered_ids(db: &Database, needle: &str) -> Vec<i64> {
    let name = db
        .list_tables()
        .into_iter()
        .find(|t| t.to_lowercase().contains(needle))
        .unwrap_or_else(|| panic!("table {needle} should be recovered"));
    let mut ids: Vec<i64> = db
        .get_table(&name)
        .unwrap()
        .scan_live()
        .map(|(_, r)| match &r.values[0] {
            SqlValue::Integer(i) => *i,
            other => panic!("unexpected value {other:?}"),
        })
        .collect();
    ids.sort();
    ids
}

/// #6774: a `DURABLE` transaction is acknowledged (its `COMMIT` returns) only
/// after the WAL is synced to stable storage, so it is recoverable from the
/// WAL alone — no checkpoint, and with the engine still running (no
/// shutdown flush that could mask a missing barrier). A later transaction
/// that never commits is not recovered.
///
/// This asserts acknowledgement ordering and WAL-only recovery; the fsync
/// itself is verified by the storage crate's fault-injection tests (a
/// process-level test cannot observe power-loss durability).
#[test]
fn test_acknowledged_durable_transaction_recovers_from_wal_only() {
    use vibesql_storage::wal::TransactionDurability;

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("durable_txn.vbsql");
    let (wal_path, checkpoint_dir) = wal_paths(&db_path);

    let mut db = Database::new();
    db.enable_persistence(PersistenceEngine::new(&wal_path, PersistenceConfig::default()).unwrap());
    assert!(db.persistence_provides_durable_sync(), "file-backed WAL must claim fsync");

    db.create_table(simple_schema("ledger")).unwrap();
    db.begin_transaction_with_durability(TransactionDurability::ForceDurable).unwrap();
    db.insert_row("ledger", Row::from_vec(vec![SqlValue::Integer(1)])).unwrap();
    db.commit_transaction().unwrap();
    let syncs = db.persistence_stats().unwrap().durable_syncs;
    assert!(syncs >= 1, "a DURABLE commit must perform a storage sync");

    // Uncommitted work at "crash" time. Push it to the file so recovery
    // definitely sees (and must discard) it.
    db.begin_transaction().unwrap();
    db.insert_row("ledger", Row::from_vec(vec![SqlValue::Integer(2)])).unwrap();
    db.sync_persistence().unwrap();

    // Recover while the engine is still alive.
    let (recovered, _) =
        RecoveryManager::new(&checkpoint_dir).with_wal(&wal_path).recover().unwrap();
    assert_eq!(recovered_ids(&recovered, "ledger"), vec![1]);
    drop(db);
}

/// #6801: commits made after a checkpoint truncated the WAL must keep
/// reaching the current WAL pathname. Before the fix the live engine kept
/// appending to the old, renamed-over inode, so B was lost on crash.
#[test]
fn test_commits_after_checkpoint_truncation_recover_from_current_wal() {
    use vibesql_storage::wal::CheckpointWriter;

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("post_ckpt.vbsql");
    let (wal_path, checkpoint_dir) = wal_paths(&db_path);

    let mut db = Database::new();
    db.enable_persistence(PersistenceEngine::new(&wal_path, PersistenceConfig::default()).unwrap());
    let mut checkpoints = CheckpointWriter::new(&checkpoint_dir).unwrap();

    db.create_table(simple_schema("post")).unwrap();
    for round in 0..3i64 {
        // A — then checkpoint + truncate exactly like `WalState::checkpoint`.
        db.insert_row("post", Row::from_vec(vec![SqlValue::Integer(round * 10 + 1)])).unwrap();
        db.sync_persistence().unwrap();
        let lsn = db.persistence_next_lsn().unwrap() - 1;
        checkpoints.create_checkpoint(lsn, &db.to_uncompressed_bytes().unwrap(), 1).unwrap();
        db.truncate_persistence_wal(lsn, Some(0)).unwrap();

        // B — synced, but no further checkpoint.
        db.insert_row("post", Row::from_vec(vec![SqlValue::Integer(round * 10 + 2)])).unwrap();
        db.sync_persistence().unwrap();

        let (recovered, _) =
            RecoveryManager::new(&checkpoint_dir).with_wal(&wal_path).recover().unwrap();
        let ids = recovered_ids(&recovered, "post");
        assert!(
            ids.contains(&(round * 10 + 1)) && ids.contains(&(round * 10 + 2)),
            "round {round}: A and B must both be recovered, got {ids:?}"
        );
    }
    drop(db);
}

// ----------------------------------------------------------------------------
// End-to-end subprocess SIGKILL test (exercises the real CLI wiring)
// ----------------------------------------------------------------------------

/// Spawn a real `vibesql` subprocess with WAL enabled via a temp
/// `$HOME/.vibesqlrc`, create a table, SIGKILL the process, then reopen and
/// confirm the table schema survived.
///
/// The CLI checkpoints synchronously after each modification statement (the
/// WAL-active save path), so by the time we hard-kill the process the DDL is
/// already durable on disk in the checkpoint + WAL sibling files. Reopening
/// drives the real `RecoveryManager::recover()` path.
#[cfg(unix)]
#[test]
fn test_subprocess_ddl_survives_sigkill_with_wal() {
    use std::{io::Write, thread, time::Duration};

    let home = tempfile::tempdir().unwrap();
    // Opt into WAL via the real config path (~/.vibesqlrc, resolved from $HOME).
    fs::write(home.path().join(".vibesqlrc"), "[database]\nwal = true\n").unwrap();

    let db_path = home.path().join("crash.vbsql");
    let db_str = db_path.to_string_lossy().to_string();

    // --- Session 1: stdin session. We write the DDL and close stdin so the CLI
    // processes it (script mode reads stdin to EOF), which checkpoints the DDL
    // durably. We then SIGKILL the (now-idle, post-checkpoint) process to prove
    // no *clean* exit path is required for the schema to be durable.
    let mut child: Child = Command::new(vibesql_binary())
        .arg("--database")
        .arg(&db_str)
        .env("HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn vibesql");

    {
        // Take and drop stdin to send EOF after writing the statement.
        let mut stdin = child.stdin.take().expect("child stdin");
        writeln!(stdin, "CREATE TABLE kill_survivor (id INTEGER);").unwrap();
        stdin.flush().unwrap();
    }

    // Wait until the WAL-active save path has actually checkpointed the DDL,
    // then hard-kill the process. We poll for a checkpoint *file* (not just the
    // checkpoint directory, which `WalState::open` creates eagerly before any
    // statement runs) and add a short settle so the write is fully flushed
    // before SIGKILL. Polling (rather than a fixed sleep) makes the test robust
    // to scheduling jitter under a loaded, parallel test runner.
    let (wal_path, checkpoint_dir) = wal_paths(&db_path);
    let has_checkpoint_file = |dir: &Path| {
        fs::read_dir(dir)
            .map(|rd| {
                rd.filter_map(Result::ok).any(|e| e.path().extension().is_some_and(|x| x == "vchk"))
            })
            .unwrap_or(false)
    };
    let mut waited = Duration::ZERO;
    let step = Duration::from_millis(50);
    while !(checkpoint_dir.exists() && has_checkpoint_file(&checkpoint_dir))
        && waited < Duration::from_secs(10)
    {
        thread::sleep(step);
        waited += step;
    }
    // Settle: ensure the checkpoint write + WAL truncate finished on disk.
    thread::sleep(Duration::from_millis(200));

    // Hard kill — SIGKILL, no graceful shutdown / exit-time save.
    let _ = child.kill();
    let _ = child.wait();

    // The WAL/checkpoint sibling files must exist after an opt-in WAL session.
    assert!(
        wal_path.exists() || checkpoint_dir.exists(),
        "WAL sibling files should be created when wal = true (wal={:?}, ckpt={:?})",
        wal_path,
        checkpoint_dir
    );

    // --- Session 2: reopen with WAL still enabled and confirm the table exists.
    let output = Command::new(vibesql_binary())
        .arg("--database")
        .arg(&db_str)
        .arg("-c")
        .arg("SHOW TABLES")
        .env("HOME", home.path())
        .output()
        .expect("failed to reopen vibesql");

    let combined = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(
        combined.to_uppercase().contains("KILL_SURVIVOR"),
        "table schema must survive SIGKILL with wal = true; got output:\n{combined}"
    );
}

/// End-to-end Phase 2 crash recovery: a real `vibesql` subprocess writes
/// committed rows, gets SIGKILLed, and on reopen the rows are still present.
///
/// This is the primary Phase 2 acceptance gate: committed *row data* — not just
/// schema — survives an unclean shutdown. WAL is on by default now, so we do not
/// even need a `~/.vibesqlrc`; we just point at a `.vbsql` file.
#[cfg(unix)]
#[test]
fn test_subprocess_committed_rows_survive_sigkill() {
    use std::{
        io::{BufRead, BufReader, Write},
        sync::mpsc,
        time::Duration,
    };

    // Printed by a SELECT issued after the last INSERT. Script mode runs the
    // statements in order and performs each modifying statement's WAL-active
    // save before moving on, so seeing this marker on stdout means all three
    // inserts have been executed AND checkpointed — a readiness signal instead
    // of a fixed sleep that could be too short on a loaded machine.
    const READY: &str = "rows_crash_ready_marker";

    let home = tempfile::tempdir().unwrap();
    let db_path = home.path().join("rows_crash.vbsql");
    let db_str = db_path.to_string_lossy().to_string();

    // --- Session 1: create a table and insert rows over stdin (each auto-commit
    // modification statement drives the WAL-active save path), then SIGKILL.
    let mut child: Child = Command::new(vibesql_binary())
        .arg("--database")
        .arg(&db_str)
        .env("HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn vibesql");

    {
        let mut stdin = child.stdin.take().expect("child stdin");
        writeln!(stdin, "CREATE TABLE survivors (id INTEGER, label VARCHAR(50));").unwrap();
        writeln!(stdin, "INSERT INTO survivors VALUES (1, 'alpha');").unwrap();
        writeln!(stdin, "INSERT INTO survivors VALUES (2, 'beta');").unwrap();
        writeln!(stdin, "INSERT INTO survivors VALUES (3, 'gamma');").unwrap();
        writeln!(stdin, "SELECT '{READY}' AS ready;").unwrap();
        stdin.flush().unwrap();
        // Drop stdin (EOF) so script mode processes the statements and runs the
        // per-statement WAL-active save for each.
    }

    // Wait (generously) for the readiness marker on the child's stdout.
    let stdout = child.stdout.take().expect("child stdout");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            match line {
                Ok(line) if line.contains(READY) => {
                    let _ = tx.send(());
                    return;
                }
                Ok(_) => {}
                Err(_) => return,
            }
        }
    });
    let ready = rx.recv_timeout(Duration::from_secs(60)).is_ok();

    let _ = child.kill();
    let _ = child.wait();
    assert!(ready, "vibesql never reported that all inserts were executed and saved");

    // --- Session 2: reopen and confirm all three committed rows are present.
    let output = Command::new(vibesql_binary())
        .arg("--database")
        .arg(&db_str)
        .arg("-c")
        .arg("SELECT id, label FROM survivors ORDER BY id")
        .env("HOME", home.path())
        .output()
        .expect("failed to reopen vibesql");

    let combined = String::from_utf8_lossy(&output.stdout).to_string();
    for label in ["alpha", "beta", "gamma"] {
        assert!(
            combined.contains(label),
            "committed row '{label}' must survive SIGKILL with wal on by default; \
             got output:\n{combined}"
        );
    }
}

/// Run a one-shot `vibesql <db> < script` invocation to completion (clean exit).
#[cfg(unix)]
fn run_script(binary: &str, db: &Path, home: &Path, script: &str) -> String {
    use std::io::Write;

    let mut child = Command::new(binary)
        .arg(db)
        .env("HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn vibesql");
    {
        let mut stdin = child.stdin.take().expect("child stdin");
        stdin.write_all(script.as_bytes()).unwrap();
        stdin.flush().unwrap();
        // Drop stdin (EOF) → script mode runs to completion and exits cleanly,
        // writing a checkpoint + truncating the WAL on the way out.
    }
    let out = child.wait_with_output().expect("vibesql did not exit");
    String::from_utf8_lossy(&out.stdout).to_string()
}

/// End-to-end regression for #5766: committed DML written by one CLI *process*
/// must survive when a *subsequent* process re-opens the same file-backed DB
/// under the default (WAL-on) config.
///
/// This is the exact shape of the bug: separate `vibesql <db> < stmt`
/// invocations (which is how the TCL shim drives `execsql`). Before the fix the
/// LSN counter reset to 1 each open, so the post-DELETE checkpoint carried a
/// lower LSN than the pre-DELETE one and recovery resurrected the pre-delete
/// state — the final `SELECT count(*)` returned 3 instead of 2.
#[cfg(unix)]
#[test]
fn test_committed_delete_survives_separate_process_reopen() {
    let home = tempfile::tempdir().unwrap();
    // Default config (WAL on). No ~/.vibesqlrc needed.
    let db_path = home.path().join("crossproc.vbsql");
    let bin = vibesql_binary();

    // Process 1: create + insert 3 rows inside an explicit transaction.
    run_script(
        bin,
        &db_path,
        home.path(),
        "CREATE TABLE t(x);\nBEGIN;\nINSERT INTO t VALUES(1);\n\
         INSERT INTO t VALUES(2);\nINSERT INTO t VALUES(3);\nCOMMIT;\n",
    );

    // Process 2: delete one committed row.
    run_script(bin, &db_path, home.path(), "DELETE FROM t WHERE x=1;\n");

    // Process 3: the deletion must be visible — count is 2, not 3.
    let out = run_script(bin, &db_path, home.path(), "SELECT count(*) AS n FROM t;\n");
    assert!(
        out.contains('2') && !out.contains('3'),
        "committed DELETE must persist across separate process re-opens with WAL on \
         by default (expected count 2); got output:\n{out}"
    );
}

/// Companion to the DELETE case: two bare auto-commit INSERTs issued by two
/// separate processes must *accumulate* (final count 2), and a third process's
/// UPDATE must also persist. Exercises the auto-commit path and UPDATE/INSERT
/// (not just DELETE) across re-opens.
#[cfg(unix)]
#[test]
fn test_autocommit_writes_accumulate_across_separate_processes() {
    let home = tempfile::tempdir().unwrap();
    let db_path = home.path().join("accumulate.vbsql");
    let bin = vibesql_binary();

    run_script(bin, &db_path, home.path(), "CREATE TABLE t(x, y);\n");
    run_script(bin, &db_path, home.path(), "INSERT INTO t VALUES(1, 10);\n");
    run_script(bin, &db_path, home.path(), "INSERT INTO t VALUES(2, 20);\n");

    let count = run_script(bin, &db_path, home.path(), "SELECT count(*) AS n FROM t;\n");
    assert!(
        count.contains('2'),
        "auto-commit INSERTs from separate processes must accumulate (expected 2); got:\n{count}"
    );

    // An UPDATE from yet another process must persist too.
    run_script(bin, &db_path, home.path(), "UPDATE t SET y=99 WHERE x=1;\n");
    let updated = run_script(bin, &db_path, home.path(), "SELECT y FROM t WHERE x=1;\n");
    assert!(
        updated.contains("99"),
        "committed UPDATE must persist across a process re-open; got:\n{updated}"
    );
}

/// End-to-end regression for issue #5835: INTEGER PRIMARY KEY ⇄ rowid
/// aliasing must survive a cross-process reopen. Before the fix,
/// `rowid_alias_column` was never rebuilt on load, so `WHERE rowid=5`
/// returned zero rows and `DELETE ... WHERE rowid=N` removed the WRONG row
/// (intpkey-2.6) after a restart.
#[cfg(unix)]
#[test]
fn test_rowid_alias_survives_separate_process_reopen() {
    let home = tempfile::tempdir().unwrap();
    let db_path = home.path().join("rowid_alias.vbsql");
    let bin = vibesql_binary();

    run_script(
        bin,
        &db_path,
        home.path(),
        "CREATE TABLE p(a INTEGER PRIMARY KEY, b);\n\
         INSERT INTO p VALUES(5,'five'),(7,'seven'),(9,'nine');\n",
    );

    // Process 2: rowid lookups must resolve through the IPK alias.
    let out = run_script(bin, &db_path, home.path(), "SELECT b FROM p WHERE rowid=5;\n");
    assert!(
        out.contains("five"),
        "WHERE rowid=5 must find the a=5 row after a process reopen; got:\n{out}"
    );

    // Process 3: DELETE by rowid must remove exactly the a=7 row.
    run_script(bin, &db_path, home.path(), "DELETE FROM p WHERE rowid=7;\n");
    let remaining = run_script(bin, &db_path, home.path(), "SELECT b FROM p ORDER BY a;\n");
    assert!(
        remaining.contains("five") && remaining.contains("nine") && !remaining.contains("seven"),
        "DELETE WHERE rowid=7 must remove the a=7 row (and only it); got:\n{remaining}"
    );
}

/// Like `run_script`, but returns the full process `Output` (status + stderr)
/// for sessions that are expected to fail.
#[cfg(unix)]
fn run_script_output(binary: &str, db: &Path, home: &Path, script: &str) -> std::process::Output {
    use std::io::Write;

    let mut child = Command::new(binary)
        .arg(db)
        .env("HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn vibesql");
    {
        let mut stdin = child.stdin.take().expect("child stdin");
        stdin.write_all(script.as_bytes()).unwrap();
        stdin.flush().unwrap();
    }
    child.wait_with_output().expect("vibesql did not exit")
}

/// End-to-end regression for issue #5883: PK, FK (with ON DELETE CASCADE),
/// CHECK, and rowid-alias semantics must survive crash recovery when the
/// CREATE TABLE lives only in the WAL — i.e. it was logged AFTER the last
/// checkpoint. Checkpoint-based recovery was fixed by #5878; this covers the
/// log-replay path (`WalOp::CreateTable`).
///
/// The crash is injected deterministically: after a healthy session seeds
/// the checkpoint archive, the checkpoint directory is made read-only so
/// every subsequent checkpoint attempt fails while the WAL keeps absorbing
/// the ops (the CLI flushes the WAL before attempting the checkpoint and
/// never truncates it on failure — issue #5832). The resulting on-disk state
/// is byte-for-byte what a SIGKILL between WAL append and checkpoint leaves
/// behind, without the scheduling races of an actual kill.
#[cfg(unix)]
#[test]
fn test_constraints_survive_crash_replay_of_create_table() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    let db_path = home.path().join("constraints_crash.vbsql");
    let bin = vibesql_binary();
    let (wal_path, checkpoint_dir) = wal_paths(&db_path);

    // --- Session 1 (healthy): seed the checkpoint archive so we can chmod it.
    run_script(bin, &db_path, home.path(), "CREATE TABLE seed(a INTEGER);\n");
    assert!(checkpoint_dir.is_dir(), "checkpoint dir should exist after session 1");

    // Inject the "crash": checkpoint dir read-only.
    let orig_perms = fs::metadata(&checkpoint_dir).unwrap().permissions();
    fs::set_permissions(&checkpoint_dir, fs::Permissions::from_mode(0o555)).unwrap();

    // Skip when running as root (root bypasses permission checks).
    if fs::File::create(checkpoint_dir.join(".probe")).is_ok() {
        let _ = fs::remove_file(checkpoint_dir.join(".probe"));
        fs::set_permissions(&checkpoint_dir, orig_perms).unwrap();
        eprintln!("skipping: running as root, cannot inject a permission failure");
        return;
    }

    // --- Session 2: DDL with PK + FK + CHECK, plus committed rows. Every
    // checkpoint attempt fails, so all of this lands ONLY in the WAL. The
    // process exits non-zero (fail-closed persistence policy) — that is the
    // simulated crash.
    let output = run_script_output(
        bin,
        &db_path,
        home.path(),
        "CREATE TABLE crash_parent(px INTEGER PRIMARY KEY);\n\
         CREATE TABLE crash_child(id INTEGER PRIMARY KEY, \
         py INTEGER REFERENCES crash_parent(px) ON DELETE CASCADE, \
         amount INTEGER CHECK(amount > 0));\n\
         INSERT INTO crash_parent VALUES(1);\n\
         INSERT INTO crash_child VALUES(10, 1, 5);\n",
    );
    assert!(
        !output.status.success(),
        "session 2 must exit non-zero on checkpoint failure (WAL-only state)"
    );
    assert!(wal_path.exists(), "the WAL must hold the un-checkpointed CreateTable ops");

    // Clear the injected failure: from here on, reopening replays the
    // CreateTable + Insert ops from the WAL (RecoveryManager log replay).
    fs::set_permissions(&checkpoint_dir, orig_perms).unwrap();

    // --- Reopen A: FK metadata and rowid-alias reads on the crash-replayed
    // state. Before the fix, foreign_key_list was empty and the schema had
    // no PK.
    let out = run_script(
        bin,
        &db_path,
        home.path(),
        "PRAGMA foreign_key_list(crash_child);\n\
         SELECT amount FROM crash_child WHERE rowid = 10;\n",
    );
    assert!(
        out.contains("crash_parent") && out.contains("CASCADE"),
        "PRAGMA foreign_key_list must show the FK (with CASCADE) after crash replay; got:\n{out}"
    );
    assert!(
        out.contains('5'),
        "rowid must alias the INTEGER PRIMARY KEY after crash replay; got:\n{out}"
    );

    // --- Reopen B: an FK-violating insert must FAIL and change nothing.
    let output = run_script_output(
        bin,
        &db_path,
        home.path(),
        "PRAGMA foreign_keys=ON;\nINSERT INTO crash_child VALUES(11, 99, 5);\n",
    );
    assert!(
        !output.status.success(),
        "FK-violating insert must fail after crash replay; stdout: {} stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // --- Reopen C: a CHECK-violating insert must FAIL.
    let output = run_script_output(
        bin,
        &db_path,
        home.path(),
        "INSERT INTO crash_child VALUES(12, 1, -5);\n",
    );
    assert!(
        !output.status.success(),
        "CHECK-violating insert must fail after crash replay; stdout: {} stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // --- Reopen D: a duplicate-PK insert must FAIL.
    let output = run_script_output(
        bin,
        &db_path,
        home.path(),
        "INSERT INTO crash_child VALUES(10, 1, 7);\n",
    );
    assert!(
        !output.status.success(),
        "duplicate-PK insert must fail after crash replay; stdout: {} stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // None of the violating inserts may have landed.
    let out = run_script(bin, &db_path, home.path(), "SELECT count(*) AS n FROM crash_child;\n");
    assert!(out.contains('1'), "exactly the one committed row must remain; got:\n{out}");

    // --- Reopen E+F: ON DELETE CASCADE must actually fire.
    run_script(
        bin,
        &db_path,
        home.path(),
        "PRAGMA foreign_keys=ON;\nDELETE FROM crash_parent WHERE px = 1;\n",
    );
    let out = run_script(bin, &db_path, home.path(), "SELECT count(*) AS n FROM crash_child;\n");
    assert!(
        out.contains('0'),
        "ON DELETE CASCADE must remove the child row after crash replay; got:\n{out}"
    );
}

/// End-to-end regression for issues #5835 / #5871: a plain REPLACE INTO must
/// be durable across a cross-process reopen. Before the fix the REPLACE's
/// conflict-delete emitted no WAL op (and REPLACE never triggered the
/// exit-time checkpoint), so the next process resurrected the old row next to
/// the new one — two rows with the same INTEGER PRIMARY KEY.
#[cfg(unix)]
#[test]
fn test_replace_into_durable_across_separate_process_reopen() {
    let home = tempfile::tempdir().unwrap();
    let db_path = home.path().join("replace_durable.vbsql");
    let bin = vibesql_binary();

    run_script(
        bin,
        &db_path,
        home.path(),
        "CREATE TABLE t1(aa INTEGER PRIMARY KEY, bb INT);\n\
         INSERT INTO t1 VALUES(11,22);\nCREATE UNIQUE INDEX t1bb ON t1(bb);\n",
    );

    // Process 2: REPLACE the conflicting row (delete (11,22), insert (11,33)).
    run_script(bin, &db_path, home.path(), "REPLACE INTO t1 VALUES(11,33);\n");

    // Process 3: exactly one row, with the replaced value.
    let count = run_script(bin, &db_path, home.path(), "SELECT count(*) AS n FROM t1;\n");
    assert!(
        count.contains('1') && !count.contains('2'),
        "REPLACE must leave exactly one row after a process reopen; got:\n{count}"
    );
    let val = run_script(bin, &db_path, home.path(), "SELECT bb FROM t1 WHERE aa=11;\n");
    assert!(
        val.contains("33") && !val.contains("22"),
        "the surviving row must be the REPLACEd one (bb=33); got:\n{val}"
    );
}

// ----------------------------------------------------------------------------
// CREATE INDEX / DROP INDEX crash replay (issue #6741)
// ----------------------------------------------------------------------------

/// Make the checkpoint directory read-only so every checkpoint attempt fails
/// while the WAL keeps absorbing the ops — byte-for-byte the on-disk state a
/// crash between WAL append and checkpoint leaves behind (same injection as
/// `test_constraints_survive_crash_replay_of_create_table`). Returns the
/// original permissions to restore, or `None` when running as root (root
/// bypasses permission checks, so the failure cannot be injected).
#[cfg(unix)]
fn inject_checkpoint_failure(checkpoint_dir: &Path) -> Option<fs::Permissions> {
    use std::os::unix::fs::PermissionsExt;

    let orig_perms = fs::metadata(checkpoint_dir).unwrap().permissions();
    fs::set_permissions(checkpoint_dir, fs::Permissions::from_mode(0o555)).unwrap();
    if fs::File::create(checkpoint_dir.join(".probe")).is_ok() {
        let _ = fs::remove_file(checkpoint_dir.join(".probe"));
        fs::set_permissions(checkpoint_dir, orig_perms).unwrap();
        eprintln!("skipping: running as root, cannot inject a permission failure");
        return None;
    }
    Some(orig_perms)
}

/// Run a one-shot `-c` query in raw output mode (clean exit) and return stdout.
#[cfg(unix)]
fn query_raw(binary: &str, db: &Path, home: &Path, sql: &str) -> String {
    let out = Command::new(binary)
        .arg(db)
        .args(["--format", "raw", "-c", sql])
        .env("HOME", home)
        .output()
        .expect("failed to run vibesql");
    String::from_utf8_lossy(&out.stdout).to_string()
}

/// End-to-end regression for issue #6741: an index created AFTER the last
/// checkpoint and only logged to the WAL must be recreated by crash
/// recovery — with its exact `sqlite_master.sql` text — instead of being
/// silently lost. Covers a plain index with per-key-part collation and
/// direction, an expression index, a partial UNIQUE index, an index on a
/// table that was itself created within the same unreplayed WAL segment, and
/// an index created and dropped within that segment (net: absent).
#[cfg(unix)]
#[test]
fn test_create_index_survives_crash_replay() {
    let home = tempfile::tempdir().unwrap();
    let db_path = home.path().join("index_crash.vbsql");
    let bin = vibesql_binary();
    let (wal_path, checkpoint_dir) = wal_paths(&db_path);

    // --- Session 1 (healthy): table + rows, checkpointed.
    run_script(
        bin,
        &db_path,
        home.path(),
        "CREATE TABLE t(a INTEGER, b TEXT, c INTEGER);\n\
         INSERT INTO t VALUES(1, 'x', 10);\n\
         INSERT INTO t VALUES(2, 'Y', 20);\n\
         INSERT INTO t VALUES(3, 'z', 30);\n",
    );
    assert!(checkpoint_dir.is_dir(), "checkpoint dir should exist after session 1");

    let Some(orig_perms) = inject_checkpoint_failure(&checkpoint_dir) else { return };

    // --- Session 2: every index DDL below lands ONLY in the WAL.
    let plain_sql = "CREATE INDEX t_b ON t(b COLLATE NOCASE DESC)";
    let expr_sql = "CREATE INDEX t_expr ON t(lower(b), a + c)";
    let partial_sql = "CREATE UNIQUE INDEX t_part ON t(c) WHERE a > 1";
    let fresh_table_sql = "CREATE INDEX u_x ON u(x)";
    let output = run_script_output(
        bin,
        &db_path,
        home.path(),
        &format!(
            "{plain_sql};\n{expr_sql};\n{partial_sql};\n\
             CREATE TABLE u(x INTEGER);\nINSERT INTO u VALUES(5);\n{fresh_table_sql};\n\
             CREATE INDEX t_gone ON t(a);\nDROP INDEX t_gone;\n"
        ),
    );
    assert!(
        !output.status.success(),
        "session 2 must exit non-zero on checkpoint failure (WAL-only state)"
    );
    assert!(wal_path.exists(), "the WAL must hold the un-checkpointed CreateIndex ops");

    fs::set_permissions(&checkpoint_dir, orig_perms).unwrap();

    // --- Reopen: recovery replays the CreateIndex/DropIndex ops.
    let out = query_raw(
        bin,
        &db_path,
        home.path(),
        "SELECT name, sql FROM sqlite_master WHERE type = 'index' ORDER BY name",
    );
    for sql in [plain_sql, expr_sql, partial_sql, fresh_table_sql] {
        assert!(
            out.contains(sql),
            "sqlite_master.sql must hold the verbatim CREATE INDEX text `{sql}` after crash \
             replay; got:\n{out}"
        );
    }
    assert!(
        !out.contains("t_gone"),
        "an index created then dropped in the same WAL segment must stay dropped; got:\n{out}"
    );

    // The recovered indexes are functional, not just catalog entries: the
    // expression index answers lookups, and the partial UNIQUE index enforces
    // uniqueness only over rows matching its predicate.
    let out = query_raw(bin, &db_path, home.path(), "SELECT a FROM t WHERE lower(b) = 'y'");
    assert!(out.contains('2'), "expression-index lookup must find a=2; got:\n{out}");

    let dup = run_script_output(bin, &db_path, home.path(), "INSERT INTO t VALUES(4, 'w', 20);\n");
    assert!(
        !dup.status.success(),
        "partial UNIQUE index must reject c=20 for a row matching `a > 1`; stdout: {} stderr: {}",
        String::from_utf8_lossy(&dup.stdout),
        String::from_utf8_lossy(&dup.stderr)
    );
    let ok = run_script_output(bin, &db_path, home.path(), "INSERT INTO t VALUES(0, 'q', 20);\n");
    assert!(
        ok.status.success(),
        "a row outside the partial predicate must not conflict; stdout: {} stderr: {}",
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr)
    );

    // The replayed indexes are captured by the next checkpoint and survive a
    // further clean reopen.
    let out = query_raw(
        bin,
        &db_path,
        home.path(),
        "SELECT sql FROM sqlite_master WHERE type = 'index' ORDER BY name",
    );
    for sql in [plain_sql, expr_sql, partial_sql, fresh_table_sql] {
        assert!(
            out.contains(sql),
            "`{sql}` must survive the post-recovery checkpoint; got:\n{out}"
        );
    }
}

/// End-to-end regression for issue #6741: an index dropped AFTER the last
/// checkpoint and only logged to the WAL must stay dropped after crash
/// recovery instead of being silently resurrected from the checkpoint.
#[cfg(unix)]
#[test]
fn test_drop_index_survives_crash_replay() {
    let home = tempfile::tempdir().unwrap();
    let db_path = home.path().join("drop_index_crash.vbsql");
    let bin = vibesql_binary();
    let (wal_path, checkpoint_dir) = wal_paths(&db_path);

    // --- Session 1 (healthy): the index is captured by a checkpoint.
    run_script(
        bin,
        &db_path,
        home.path(),
        "CREATE TABLE t(a INTEGER, b TEXT);\nINSERT INTO t VALUES(1, 'x');\n\
         CREATE INDEX t_a ON t(a);\n",
    );
    let out = query_raw(bin, &db_path, home.path(), "SELECT name FROM sqlite_master");
    assert!(out.contains("t_a"), "precondition: index checkpointed; got:\n{out}");

    let Some(orig_perms) = inject_checkpoint_failure(&checkpoint_dir) else { return };

    // --- Session 2: the DROP INDEX lands ONLY in the WAL.
    let output = run_script_output(bin, &db_path, home.path(), "DROP INDEX t_a;\n");
    assert!(
        !output.status.success(),
        "session 2 must exit non-zero on checkpoint failure (WAL-only state)"
    );
    assert!(wal_path.exists(), "the WAL must hold the un-checkpointed DropIndex op");

    fs::set_permissions(&checkpoint_dir, orig_perms).unwrap();

    // --- Reopen: the index must be gone from sqlite_master ...
    let out = query_raw(bin, &db_path, home.path(), "SELECT name FROM sqlite_master");
    assert!(
        !out.contains("t_a"),
        "a dropped index must not be resurrected by crash recovery; got:\n{out}"
    );
    // ... and from the storage index manager too: re-creating it succeeds.
    let recreate = run_script_output(bin, &db_path, home.path(), "CREATE INDEX t_a ON t(a);\n");
    assert!(
        recreate.status.success(),
        "re-creating the dropped index must succeed; stdout: {} stderr: {}",
        String::from_utf8_lossy(&recreate.stdout),
        String::from_utf8_lossy(&recreate.stderr)
    );
}

/// Run `sql` as a script against `db` and report whether it exited cleanly.
#[cfg(unix)]
fn script_succeeds(binary: &str, db: &Path, home: &Path, sql: &str) -> bool {
    run_script_output(binary, db, home, sql).status.success()
}

/// End-to-end regression for issue #6758: spatial, IVFFlat and HNSW indexes
/// created AFTER the last checkpoint and only logged to the WAL must be
/// recreated by crash recovery (they used to be skipped because their
/// `CreateIndex` op carried no definition).
///
/// Existence is proven by re-issuing the same `CREATE ... INDEX`: recovery
/// must have rebuilt both the catalog entry and the storage body, so the
/// duplicate create is rejected (script exits non-zero). An index created
/// then dropped within the unreplayed segment must stay dropped (the
/// re-create succeeds).
///
/// Each probe below runs against a fresh crash state (the clean exit after a
/// probe checkpoints the database). Persisting these index kinds in the
/// checkpoint itself is covered by
/// `test_spatial_and_vector_indexes_survive_clean_checkpoint_reopen` (#6786).
#[cfg(unix)]
#[test]
fn test_spatial_and_vector_indexes_survive_crash_replay() {
    let bin = vibesql_binary();

    // Builds a crashed state: checkpointed tables, then `session2` lands only
    // in the WAL. Returns (tempdir guard, db path) with permissions restored.
    let crash_state = |session2: &str| -> Option<(tempfile::TempDir, std::path::PathBuf)> {
        let home = tempfile::tempdir().unwrap();
        let db_path = home.path().join("vec_crash.vbsql");
        let (wal_path, checkpoint_dir) = wal_paths(&db_path);
        run_script(
            bin,
            &db_path,
            home.path(),
            "CREATE TABLE v(id INTEGER, e VECTOR(3));\n\
             CREATE TABLE g(id INTEGER, geom TEXT);\n\
             INSERT INTO g VALUES(1, 'POINT(1 2)');\n\
             INSERT INTO g VALUES(2, 'POINT(3 4)');\n",
        );
        assert!(checkpoint_dir.is_dir(), "checkpoint dir should exist after session 1");
        let orig_perms = inject_checkpoint_failure(&checkpoint_dir)?;
        let output = run_script_output(bin, &db_path, home.path(), session2);
        assert!(
            !output.status.success(),
            "session 2 must exit non-zero on checkpoint failure (WAL-only state)"
        );
        assert!(wal_path.exists(), "the WAL must hold the un-checkpointed CreateIndex ops");
        fs::set_permissions(&checkpoint_dir, orig_perms).unwrap();
        Some((home, db_path))
    };

    // Probes: each re-creates one index after recovery; it must be rejected
    // because the recovered index already exists.
    let probes = [
        ("CREATE SPATIAL INDEX g_geo ON g(geom);\n", "CREATE SPATIAL INDEX g_geo ON g(geom);\n"),
        (
            "CREATE INDEX v_ivf ON v USING ivfflat (e vector_cosine_ops) WITH (lists = 2);\n",
            "CREATE INDEX v_ivf ON v USING ivfflat (e vector_cosine_ops) WITH (lists = 2);\n",
        ),
        (
            "CREATE INDEX v_hnsw ON v USING hnsw (e) WITH (m = 8, ef_construction = 32);\n",
            "CREATE INDEX v_hnsw ON v USING hnsw (e) WITH (m = 8, ef_construction = 32);\n",
        ),
    ];
    // `sqlite_master.sql` after replay keeps the kind and parameters (#6890);
    // omitted parameters come back as the parser defaults.
    let expected_sql = [
        "CREATE SPATIAL INDEX g_geo ON g(geom)",
        "CREATE INDEX v_ivf ON v USING ivfflat (e vector_cosine_ops) WITH (lists = 2)",
        "CREATE INDEX v_hnsw ON v USING hnsw (e vector_cosine_ops) \
         WITH (m = 8, ef_construction = 32)",
    ];
    for ((create, recreate), expected_sql) in probes.into_iter().zip(expected_sql) {
        let Some((home, db_path)) = crash_state(create) else { return };

        let sql = query_raw(
            bin,
            &db_path,
            home.path(),
            "SELECT sql FROM sqlite_master WHERE type = 'index'",
        );
        assert!(
            sql.contains(expected_sql),
            "sqlite_master.sql after crash replay of `{create}` must be `{expected_sql}`; \
             got:\n{sql:?}"
        );

        // Recovery rebuilt the index: a duplicate create is rejected with
        // "already exists" (not some unrelated open/recovery failure).
        let out = run_script_output(bin, &db_path, home.path(), recreate);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !out.status.success() && text.contains("already exists"),
            "index from `{create}` must exist after crash replay (duplicate create must be \
             rejected as already existing); got:\n{text}"
        );
    }

    // CREATE then DROP in the same WAL segment: net absent, re-create works.
    let Some((home, db_path)) = crash_state(
        "CREATE SPATIAL INDEX g_gone ON g(geom);\nDROP INDEX g_gone;\n\
         CREATE INDEX v_gone ON v USING hnsw (e);\nDROP INDEX v_gone;\n",
    ) else {
        return;
    };
    assert!(
        script_succeeds(
            bin,
            &db_path,
            home.path(),
            "CREATE SPATIAL INDEX g_gone ON g(geom);\nCREATE INDEX v_gone ON v USING hnsw (e);\n"
        ),
        "indexes dropped before the crash must not be resurrected by recovery"
    );
}

/// End-to-end regression for issue #6786 (completing #6758): spatial, IVFFlat
/// and HNSW indexes must survive a clean exit (checkpoint) + reopen with their
/// real index type and a working body. Before binary format v20 the spatial
/// index vanished and the vector indexes came back as plain B-tree indexes.
#[cfg(unix)]
#[test]
fn test_spatial_and_vector_indexes_survive_clean_checkpoint_reopen() {
    let home = tempfile::tempdir().unwrap();
    let db_path = home.path().join("vec_checkpoint.vbsql");
    let bin = vibesql_binary();
    let (wal_path, checkpoint_dir) = wal_paths(&db_path);

    // --- Session 1: create everything, then exit cleanly (checkpoint). (SQL
    // has no VECTOR literal syntax, so `v` stays empty here; populated vector
    // bodies are covered by the vibesql-storage persistence tests.)
    let out = run_script_output(
        bin,
        &db_path,
        home.path(),
        "CREATE TABLE v(id INTEGER, e VECTOR(3));\n\
         CREATE TABLE g(id INTEGER, geom TEXT);\n\
         INSERT INTO g VALUES(1, 'POINT(1 2)');\n\
         INSERT INTO g VALUES(2, 'POINT(30 40)');\n\
         CREATE INDEX g_id ON g(id);\n\
         CREATE SPATIAL INDEX g_geo ON g(geom);\n\
         CREATE INDEX v_ivf ON v USING ivfflat (e vector_cosine_ops) WITH (lists = 2);\n\
         CREATE INDEX v_hnsw ON v USING hnsw (e vector_ip_ops) \
         WITH (m = 8, ef_construction = 32);\n",
    );
    assert!(
        out.status.success(),
        "session 1 must succeed; stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(checkpoint_dir.is_dir(), "the clean exit must have written a checkpoint");

    // In-process view of the persisted state: recover exactly as the CLI open
    // does and inspect the catalog + bodies. (The CLI-visible kind is checked
    // through `SHOW INDEX` and `sqlite_master.sql` in the loop below.)
    let assert_persisted_indexes = |round: u32, spatial_rows: usize| {
        use vibesql_catalog::{IndexType, VectorDistanceMetric as M};
        let (db, _) = RecoveryManager::new(&checkpoint_dir).with_wal(&wal_path).recover().unwrap();
        let kind_of = |name: &str| {
            db.catalog
                .find_index_by_name(name)
                .unwrap_or_else(|| panic!("round {round}: {name} missing from the catalog"))
                .index_type
                .clone()
        };
        assert!(matches!(kind_of("g_id"), IndexType::BTree), "round {round}");
        assert!(matches!(kind_of("g_geo"), IndexType::RTree), "round {round}");
        assert!(
            matches!(kind_of("v_ivf"), IndexType::IVFFlat { metric: M::Cosine, lists: 2 }),
            "round {round}: v_ivf must keep its kind/params, got {:?}",
            kind_of("v_ivf")
        );
        assert!(
            matches!(
                kind_of("v_hnsw"),
                IndexType::Hnsw { metric: M::InnerProduct, m: 8, ef_construction: 32 }
            ),
            "round {round}: v_hnsw must keep its kind/params, got {:?}",
            kind_of("v_hnsw")
        );
        let spatial = db.get_spatial_index("g_geo").expect("spatial body rebuilt");
        assert_eq!(spatial.len(), spatial_rows, "round {round}: spatial body populated");
        assert_eq!(db.get_ivfflat_indexes_for_table("v").len(), 1, "round {round}");
        let hnsw = db.get_hnsw_indexes_for_table("v");
        assert_eq!(hnsw.len(), 1, "round {round}");
        assert_eq!((hnsw[0].1.m(), hnsw[0].1.ef_construction()), (8, 32), "round {round}");
    };

    // --- Reopen (twice: the first round's clean exits re-checkpoint, so the
    // second proves the round trip is stable). Round 1 also inserts a row
    // through live index maintenance on the rebuilt spatial body.
    for round in 1..=2u32 {
        let out = run_script_output(
            bin,
            &db_path,
            home.path(),
            "SELECT name FROM sqlite_master WHERE type = 'index' ORDER BY name;\n",
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "round {round}: reopen failed: {stderr}");
        assert!(!stderr.contains("could not rebuild"), "round {round}: {stderr}");
        for name in ["g_geo", "g_id", "v_hnsw", "v_ivf"] {
            assert!(
                stdout.contains(name),
                "round {round}: {name} must be in sqlite_master after reopen; got:\n{stdout}"
            );
        }

        // The spatial index body is used and correct: the indexed predicate
        // returns exactly the rows inside the polygon.
        let expected = if round == 1 { vec!["1"] } else { vec!["1", "3"] };
        let out = query_raw(
            bin,
            &db_path,
            home.path(),
            "SELECT id FROM g WHERE ST_Intersects(geom, \
             ST_GeomFromText('POLYGON((0 0, 5 0, 5 5, 0 5, 0 0))')) ORDER BY id",
        );
        // Raw format separates records with U+001E.
        let ids: Vec<&str> = out
            .split(|c: char| c == '\u{1e}' || c == '\n')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        assert_eq!(ids, expected, "round {round}: spatial predicate; got:\n{out:?}");

        assert_persisted_indexes(round, if round == 1 { 2 } else { 3 });

        // The CLI reports the real kind and parameters (#6889) and
        // `sqlite_master.sql` keeps the original DDL shape (#6890).
        let show = query_raw(bin, &db_path, home.path(), "SHOW INDEX FROM v");
        assert!(show.contains("IVFFLAT") && show.contains("metric=cosine, lists=2"), "{show:?}");
        assert!(
            show.contains("HNSW") && show.contains("metric=inner_product, m=8, ef_construction=32"),
            "{show:?}"
        );
        assert!(!show.contains("BTREE"), "no vector index is a B-tree: {show:?}");
        let show = query_raw(bin, &db_path, home.path(), "SHOW INDEX FROM g");
        assert!(show.contains("SPATIAL") && show.contains("g_geo"), "{show:?}");
        let sql = query_raw(
            bin,
            &db_path,
            home.path(),
            "SELECT sql FROM sqlite_master WHERE type = 'index' ORDER BY name",
        );
        for expected in [
            "CREATE SPATIAL INDEX g_geo ON g(geom)",
            "CREATE INDEX v_ivf ON v USING ivfflat (e vector_cosine_ops) WITH (lists = 2)",
            "CREATE INDEX v_hnsw ON v USING hnsw (e vector_ip_ops) \
             WITH (m = 8, ef_construction = 32)",
        ] {
            assert!(sql.contains(expected), "round {round}: missing `{expected}` in {sql:?}");
        }

        if round == 1 {
            assert!(script_succeeds(
                bin,
                &db_path,
                home.path(),
                "INSERT INTO g VALUES(3, 'POINT(2 2)');\n"
            ));
        }
    }

    // Re-creating any of them is rejected as a duplicate: the catalog entry
    // really is back (not an unrelated open failure).
    for create in [
        "CREATE SPATIAL INDEX g_geo ON g(geom);\n",
        "CREATE INDEX v_ivf ON v USING ivfflat (e vector_cosine_ops) WITH (lists = 2);\n",
        "CREATE INDEX v_hnsw ON v USING hnsw (e) WITH (m = 8, ef_construction = 32);\n",
    ] {
        let out = run_script_output(bin, &db_path, home.path(), create);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !out.status.success() && text.contains("already exists"),
            "`{create}` must be rejected as a duplicate after reopen; got:\n{text}"
        );
    }
}

/// Run `script` via stdin in raw output mode; returns (success, stdout+stderr).
#[cfg(unix)]
fn run_raw_script(binary: &str, db: &Path, home: &Path, script: &str) -> (bool, String) {
    use std::io::Write;

    let mut child = Command::new(binary)
        .arg(db)
        .args(["--format", "raw"])
        .env("HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn vibesql");
    {
        let mut stdin = child.stdin.take().expect("child stdin");
        stdin.write_all(script.as_bytes()).unwrap();
        stdin.flush().unwrap();
    }
    let out = child.wait_with_output().expect("vibesql did not exit");
    let text =
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    (out.status.success(), text)
}

/// Seed a checkpoint with `session1`, then run `session2` with checkpointing
/// forced to fail so its effects live only in the WAL (a crash between WAL
/// append and checkpoint). Returns `None` when the failure cannot be injected
/// (running as root).
#[cfg(unix)]
fn crash_after(
    bin: &str,
    db_path: &Path,
    home: &Path,
    session1: &str,
    session2: &str,
) -> Option<()> {
    let (wal_path, checkpoint_dir) = wal_paths(db_path);
    run_script(bin, db_path, home, session1);
    assert!(checkpoint_dir.is_dir(), "checkpoint dir should exist after session 1");
    let orig_perms = inject_checkpoint_failure(&checkpoint_dir)?;
    let output = run_script_output(bin, db_path, home, session2);
    assert!(
        !output.status.success(),
        "session 2 must exit non-zero on checkpoint failure (WAL-only state)"
    );
    assert!(wal_path.exists(), "the WAL must hold the un-checkpointed ops");
    fs::set_permissions(&checkpoint_dir, orig_perms).unwrap();
    Some(())
}

/// End-to-end regression for issue #6787 (case A): an index captured by the
/// checkpoint must see rows inserted / deleted in the replayed WAL tail.
/// Replay used to write rows straight into the table without index
/// maintenance, so `WHERE b = 'Y'` through the index returned nothing.
///
/// The probe runs in the first process after the crash (the recovery
/// session); a second probe checks the corrected bodies survive the
/// checkpoint that session writes on exit.
#[cfg(unix)]
#[test]
fn test_checkpointed_index_sees_replayed_dml() {
    let home = tempfile::tempdir().unwrap();
    let db_path = home.path().join("idx_case_a.vbsql");
    let bin = vibesql_binary();

    let Some(()) = crash_after(
        bin,
        &db_path,
        home.path(),
        "CREATE TABLE t(a INTEGER, b TEXT);\nCREATE INDEX t_b ON t(b);\n\
         CREATE INDEX t_lb ON t(lower(b));\n\
         INSERT INTO t VALUES(1, 'x');\nINSERT INTO t VALUES(2, 'w');\n\
         INSERT INTO t VALUES(3, 'v');\n",
        "INSERT INTO t VALUES(4, 'Y');\nDELETE FROM t WHERE a = 3;\n",
    ) else {
        return;
    };

    let probe = "SELECT '[y=' || a || ']' FROM t WHERE b = 'Y';\n\
                 SELECT '[ly=' || a || ']' FROM t WHERE lower(b) = 'y';\n\
                 SELECT '[v=' || a || ']' FROM t WHERE b = 'v';\n\
                 SELECT '[n=' || count(*) || ']' FROM t;\n";
    for when in ["recovery session", "after post-recovery checkpoint"] {
        let (ok, out) = run_raw_script(bin, &db_path, home.path(), probe);
        assert!(ok, "{when}: probe must succeed; got:\n{out}");
        assert!(out.contains("[y=4]"), "{when}: indexed lookup must find the replayed row:\n{out}");
        assert!(out.contains("[ly=4]"), "{when}: expression-index lookup must find it:\n{out}");
        assert!(!out.contains("[v="), "{when}: replayed DELETE must not be visible:\n{out}");
        assert!(out.contains("[n=3]"), "{when}: expected 3 live rows:\n{out}");
    }
}

/// End-to-end regression for issue #6787 (case B): an index created in the
/// replayed WAL segment must also see rows inserted after it in that segment.
#[cfg(unix)]
#[test]
fn test_wal_created_index_sees_later_replayed_insert() {
    let home = tempfile::tempdir().unwrap();
    let db_path = home.path().join("idx_case_b.vbsql");
    let bin = vibesql_binary();

    let Some(()) = crash_after(
        bin,
        &db_path,
        home.path(),
        "CREATE TABLE t(a INTEGER, b TEXT);\nINSERT INTO t VALUES(1, 'x');\n",
        "CREATE INDEX t_b ON t(b);\nINSERT INTO t VALUES(2, 'y');\n",
    ) else {
        return;
    };

    let probe = "SELECT '[y=' || a || ']' FROM t WHERE b = 'y';\n\
                 SELECT '[x=' || a || ']' FROM t WHERE b = 'x';\n";
    for when in ["recovery session", "after post-recovery checkpoint"] {
        let (ok, out) = run_raw_script(bin, &db_path, home.path(), probe);
        assert!(ok, "{when}: probe must succeed; got:\n{out}");
        assert!(out.contains("[y=2]"), "{when}: indexed lookup must find the replayed row:\n{out}");
        assert!(out.contains("[x=1]"), "{when}: checkpointed row must stay indexed:\n{out}");
    }
}

/// End-to-end regression for issue #6787: UNIQUE index enforcement after
/// crash recovery. A key inserted in the replayed tail must be rejected as a
/// duplicate, and a key freed by a replayed DELETE must be reusable.
#[cfg(unix)]
#[test]
fn test_unique_index_enforced_after_replayed_dml() {
    let home = tempfile::tempdir().unwrap();
    let db_path = home.path().join("idx_unique.vbsql");
    let bin = vibesql_binary();

    let Some(()) = crash_after(
        bin,
        &db_path,
        home.path(),
        "CREATE TABLE k(a INTEGER, b TEXT);\nCREATE UNIQUE INDEX k_b ON k(b);\n\
         INSERT INTO k VALUES(1, 'p');\n",
        "INSERT INTO k VALUES(2, 'q');\nDELETE FROM k WHERE a = 1;\n",
    ) else {
        return;
    };

    // Recovery session: 'p' (freed by the replayed DELETE) is reusable, and
    // 'q' (taken by the replayed INSERT) is rejected. Script mode stops at the
    // first failing statement, so the expected failure comes last.
    let (ok, out) = run_raw_script(
        bin,
        &db_path,
        home.path(),
        "INSERT INTO k VALUES(4, 'p');\nSELECT '[k=' || a || ']' FROM k ORDER BY a;\n\
         INSERT INTO k VALUES(3, 'q');\n",
    );
    assert!(
        out.contains("[k=2]") && out.contains("[k=4]"),
        "a key freed by a replayed DELETE must be reusable:\n{out}"
    );
    assert!(
        !ok && out.contains("UNIQUE constraint failed"),
        "duplicate of a replayed key must be rejected:\n{out}"
    );
    let (_, out) =
        run_raw_script(bin, &db_path, home.path(), "SELECT '[k=' || a || ']' FROM k ORDER BY a;\n");
    assert!(
        out.contains("[k=2]") && out.contains("[k=4]") && !out.contains("[k=3]"),
        "expected rows 2 and 4 only:\n{out}"
    );

    // Enforcement survives the checkpoint written by the recovery session.
    let (ok, out) = run_raw_script(bin, &db_path, home.path(), "INSERT INTO k VALUES(5, 'q');\n");
    assert!(
        !ok && out.contains("UNIQUE constraint failed"),
        "UNIQUE must still be enforced after the post-recovery checkpoint:\n{out}"
    );
}

// ----------------------------------------------------------------------------
// SQL UPDATE crash replay (issue #6892)
// ----------------------------------------------------------------------------
//
// Every SQL path that rewrites an existing row must emit `WalOp::Update` so
// the change survives a crash between the WAL append and the next checkpoint.
// Before #6892 only `Database::update_row_by_pk` / `update_row_matching`
// logged updates; the SQL UPDATE executor (and UPSERT, FK cascades, …) wrote
// straight into the table and the update was silently lost on recovery.

/// Crash after `session2`, then run `probe` in the recovery session and again
/// after the checkpoint that session writes, asserting every `want` marker is
/// present and every `reject` marker absent both times.
#[cfg(unix)]
fn assert_update_survives_crash(
    db_name: &str,
    session1: &str,
    session2: &str,
    probe: &str,
    want: &[&str],
    reject: &[&str],
) {
    let home = tempfile::tempdir().unwrap();
    let db_path = home.path().join(db_name);
    let bin = vibesql_binary();

    let Some(()) = crash_after(bin, &db_path, home.path(), session1, session2) else {
        return;
    };

    for when in ["recovery session", "after post-recovery checkpoint"] {
        let (ok, out) = run_raw_script(bin, &db_path, home.path(), probe);
        assert!(ok, "{db_name} / {when}: probe must succeed; got:\n{out}");
        for w in want {
            assert!(out.contains(w), "{db_name} / {when}: expected `{w}` in:\n{out}");
        }
        for r in reject {
            assert!(!out.contains(r), "{db_name} / {when}: unexpected `{r}` in:\n{out}");
        }
    }
}

/// The exact reproduction from #6892: PK point UPDATE (PK fast path).
#[cfg(unix)]
#[test]
fn test_update_by_pk_survives_crash_replay() {
    assert_update_survives_crash(
        "upd_pk.vbsql",
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT);\nINSERT INTO t VALUES(1,'x');\n\
         INSERT INTO t VALUES(2,'w');\n",
        "UPDATE t SET b='y' WHERE a=1;\n",
        "SELECT '[b' || a || '=' || b || ']' FROM t ORDER BY a;\n",
        &["[b1=y]", "[b2=w]"],
        &["[b1=x]"],
    );
}

/// Literal assignment to a non-indexed column through the PK: the executor's
/// "super-fast" in-place column path (`Table::update_column_inplace`), plus an
/// expression-driven PK update (`Table::update_row_unchecked`).
#[cfg(unix)]
#[test]
fn test_update_fast_paths_survive_crash_replay() {
    assert_update_survives_crash(
        "upd_fast.vbsql",
        "CREATE TABLE t(a INT PRIMARY KEY, b INT, c TEXT);\n\
         INSERT INTO t VALUES(1,10,'p');\nINSERT INTO t VALUES(2,20,'q');\n",
        "UPDATE t SET b=11, c='pp' WHERE a=1;\nUPDATE t SET b=b+1 WHERE a=2;\n",
        "SELECT '[r' || a || '=' || b || ',' || c || ']' FROM t ORDER BY a;\n",
        &["[r1=11,pp]", "[r2=21,q]"],
        &["[r1=10", "[r2=20"],
    );
}

/// Multi-row UPDATE on a table with no primary key (general scan path).
#[cfg(unix)]
#[test]
fn test_update_without_pk_survives_crash_replay() {
    assert_update_survives_crash(
        "upd_nopk.vbsql",
        "CREATE TABLE n(k TEXT, v INT);\nINSERT INTO n VALUES('a',1);\n\
         INSERT INTO n VALUES('b',2);\nINSERT INTO n VALUES('c',3);\n",
        "UPDATE n SET v=v*10 WHERE v>1;\n",
        "SELECT '[' || k || '=' || v || ']' FROM n ORDER BY k;\n",
        &["[a=1]", "[b=20]", "[c=30]"],
        &["[b=2]", "[c=3]"],
    );
}

/// UPDATE of an indexed column (plain + expression index): after replay the
/// index bodies must reflect the new value and drop the old one (#6891's
/// rebuild-after-replay).
#[cfg(unix)]
#[test]
fn test_indexed_column_update_survives_crash_replay() {
    assert_update_survives_crash(
        "upd_idx.vbsql",
        "CREATE TABLE t(a INTEGER, b TEXT);\nCREATE INDEX t_b ON t(b);\n\
         CREATE INDEX t_lb ON t(lower(b));\nCREATE UNIQUE INDEX t_a ON t(a);\n\
         INSERT INTO t VALUES(1,'x');\nINSERT INTO t VALUES(2,'w');\n",
        "UPDATE t SET b='Z' WHERE a=2;\nUPDATE t SET a=5 WHERE b='x';\n",
        "SELECT '[z=' || a || ']' FROM t WHERE b='Z';\n\
         SELECT '[lz=' || a || ']' FROM t WHERE lower(b)='z';\n\
         SELECT '[w=' || a || ']' FROM t WHERE b='w';\n\
         SELECT '[a5=' || b || ']' FROM t WHERE a=5;\n\
         SELECT '[a1=' || b || ']' FROM t WHERE a=1;\n\
         SELECT '[n=' || count(*) || ']' FROM t;\n",
        &["[z=2]", "[lz=2]", "[a5=x]", "[n=2]"],
        &["[w=", "[a1="],
    );
}

/// UPDATE inside an explicit transaction is replayed on COMMIT, while an
/// UPDATE that was rolled back (whole transaction, or to a savepoint) must not
/// reappear after recovery.
#[cfg(unix)]
#[test]
fn test_transactional_and_rolled_back_updates_crash_replay() {
    assert_update_survives_crash(
        "upd_txn.vbsql",
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT);\nCREATE INDEX t_b ON t(b);\n\
         INSERT INTO t VALUES(1,'x');\nINSERT INTO t VALUES(2,'w');\n\
         INSERT INTO t VALUES(3,'v');\n",
        "BEGIN;\nUPDATE t SET b='committed' WHERE a=1;\nCOMMIT;\n\
         BEGIN;\nUPDATE t SET b='rolledback' WHERE a=2;\nROLLBACK;\n\
         BEGIN;\nUPDATE t SET b='kept' WHERE a=3;\nSAVEPOINT s1;\n\
         UPDATE t SET b='undone' WHERE a=3;\nROLLBACK TO s1;\nCOMMIT;\n",
        "SELECT '[b' || a || '=' || b || ']' FROM t ORDER BY a;\n\
         SELECT '[rb=' || a || ']' FROM t WHERE b='rolledback';\n\
         SELECT '[w=' || a || ']' FROM t WHERE b='w';\n",
        &["[b1=committed]", "[b2=w]", "[b3=kept]", "[w=2]"],
        &["rolledback", "undone", "[rb="],
    );
}

/// UPDATE with a row trigger (per-row interleaved apply path) and with a
/// RETURNING subquery (per-row RETURNING path).
#[cfg(unix)]
#[test]
fn test_update_with_trigger_and_returning_survives_crash_replay() {
    assert_update_survives_crash(
        "upd_trig.vbsql",
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b INT);\nCREATE TABLE log(x INT);\n\
         CREATE TRIGGER tr AFTER UPDATE ON t BEGIN INSERT INTO log VALUES(new.b); END;\n\
         INSERT INTO t VALUES(1,1);\nINSERT INTO t VALUES(2,2);\n",
        "UPDATE t SET b=b+100;\n\
         UPDATE t SET b=b+1000 WHERE a=1 RETURNING (SELECT count(*) FROM log);\n",
        "SELECT '[b' || a || '=' || b || ']' FROM t ORDER BY a;\n\
         SELECT '[log=' || count(*) || ']' FROM log;\n",
        &["[b1=1101]", "[b2=102]", "[log=3]"],
        &["[b1=1]", "[b2=2]"],
    );
}

/// UPSERT (`INSERT ... ON CONFLICT DO UPDATE`) rewrites the conflicting row
/// in place.
#[cfg(unix)]
#[test]
fn test_upsert_do_update_survives_crash_replay() {
    assert_update_survives_crash(
        "upd_upsert.vbsql",
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c INT);\nCREATE INDEX t_b ON t(b);\n\
         INSERT INTO t VALUES(1,'x',0);\n",
        "INSERT INTO t VALUES(1,'y',0) ON CONFLICT(a) DO UPDATE SET b=excluded.b, c=c+1;\n\
         INSERT INTO t VALUES(2,'n',0) ON CONFLICT(a) DO UPDATE SET b='never';\n",
        "SELECT '[r' || a || '=' || b || ',' || c || ']' FROM t ORDER BY a;\n\
         SELECT '[y=' || a || ']' FROM t WHERE b='y';\n\
         SELECT '[x=' || a || ']' FROM t WHERE b='x';\n",
        &["[r1=y,1]", "[r2=n,0]", "[y=1]"],
        &["[x=", "never"],
    );
}

/// REPLACE / INSERT OR REPLACE is logged as Delete + Insert (not Update); the
/// net effect must survive a crash with exactly one row per key.
#[cfg(unix)]
#[test]
fn test_replace_survives_crash_replay() {
    assert_update_survives_crash(
        "upd_replace.vbsql",
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT);\nCREATE UNIQUE INDEX t_b ON t(b);\n\
         INSERT INTO t VALUES(1,'x');\nINSERT INTO t VALUES(2,'w');\n",
        "REPLACE INTO t VALUES(1,'y');\nINSERT OR REPLACE INTO t VALUES(3,'w');\n",
        "SELECT '[r' || a || '=' || b || ']' FROM t ORDER BY a;\n\
         SELECT '[n=' || count(*) || ']' FROM t;\n\
         SELECT '[w=' || a || ']' FROM t WHERE b='w';\n",
        &["[r1=y]", "[r3=w]", "[n=2]", "[w=3]"],
        &["[r1=x]", "[r2="],
    );
}

/// Foreign-key ON UPDATE CASCADE / SET NULL / SET DEFAULT rewrite child rows,
/// and ON DELETE SET NULL rewrites them on a parent delete.
#[cfg(unix)]
#[test]
fn test_fk_update_actions_survive_crash_replay() {
    assert_update_survives_crash(
        "upd_fk.vbsql",
        "PRAGMA foreign_keys=ON;\n\
         CREATE TABLE p(id INTEGER PRIMARY KEY);\n\
         CREATE TABLE cc(id INT, pid INT REFERENCES p(id) ON UPDATE CASCADE);\n\
         CREATE TABLE cn(id INT, pid INT REFERENCES p(id) ON UPDATE SET NULL);\n\
         CREATE TABLE cd(id INT, pid INT DEFAULT 9 REFERENCES p(id) ON UPDATE SET DEFAULT);\n\
         CREATE TABLE cx(id INT, pid INT REFERENCES p(id) ON DELETE SET NULL);\n\
         INSERT INTO p VALUES(1);\nINSERT INTO p VALUES(2);\nINSERT INTO p VALUES(3);\n\
         INSERT INTO p VALUES(4);\nINSERT INTO p VALUES(9);\n\
         INSERT INTO cc VALUES(1,1);\nINSERT INTO cn VALUES(1,2);\n\
         INSERT INTO cd VALUES(1,3);\nINSERT INTO cx VALUES(1,4);\n",
        "PRAGMA foreign_keys=ON;\n\
         UPDATE p SET id=11 WHERE id=1;\nUPDATE p SET id=12 WHERE id=2;\n\
         UPDATE p SET id=13 WHERE id=3;\nDELETE FROM p WHERE id=4;\n",
        "SELECT '[cc=' || pid || ']' FROM cc;\n\
         SELECT '[cn=' || coalesce(pid,'null') || ']' FROM cn;\n\
         SELECT '[cd=' || pid || ']' FROM cd;\n\
         SELECT '[cx=' || coalesce(pid,'null') || ']' FROM cx;\n\
         SELECT '[p=' || group_concat(id) || ']' FROM (SELECT id FROM p ORDER BY id);\n",
        &["[cc=11]", "[cn=null]", "[cd=9]", "[cx=null]", "[p=9,11,12,13]"],
        &["[cc=1]", "[cn=2]", "[cd=3]", "[cx=4]"],
    );
}

// ----------------------------------------------------------------------------
// Row identity across compaction (issue #6893)
// ----------------------------------------------------------------------------
//
// A table compacts once more than half its rows are deleted, renumbering the
// physical positions of the survivors. Replay never compacts, so WAL row ops
// logged after a compaction used to carry positions that pointed at a
// different (or a deleted) row during recovery. WAL format v8 keys
// `Update`/`Delete` on the row's rowid instead.

/// Compaction inside an explicit transaction: nothing checkpoints until
/// COMMIT, so the compacting DELETE and the later UPDATE / DELETE all live in
/// one WAL segment. Before the fix recovery printed `[5=e][6=f]`: the UPDATE
/// hit a tombstone and the DELETE re-deleted an already-deleted slot.
#[cfg(unix)]
#[test]
fn test_row_ops_after_compaction_in_transaction_survive_crash() {
    assert_update_survives_crash(
        "compact_txn.vbsql",
        "CREATE TABLE t(a INT, b TEXT);\nINSERT INTO t VALUES(1,'a');\n\
         INSERT INTO t VALUES(2,'b');\nINSERT INTO t VALUES(3,'c');\n\
         INSERT INTO t VALUES(4,'d');\nINSERT INTO t VALUES(5,'e');\n\
         INSERT INTO t VALUES(6,'f');\n",
        "BEGIN;\nDELETE FROM t WHERE a<=4;\nUPDATE t SET b='X' WHERE a=6;\n\
         DELETE FROM t WHERE a=5;\nCOMMIT;\n",
        "SELECT '[' || a || '=' || b || ']' FROM t ORDER BY a;\n\
         SELECT '[n=' || count(*) || ']' FROM t;\n",
        &["[6=X]", "[n=1]"],
        &["[5=", "[6=f]"],
    );
}

/// Autocommit statements after a compacting DELETE (the CLI checkpoint after
/// each statement fails, so they all stay in the WAL), on a table with an
/// index and with an INTEGER PRIMARY KEY whose value — the rowid — is itself
/// changed by an UPDATE.
#[cfg(unix)]
#[test]
fn test_row_ops_after_autocommit_compaction_survive_crash() {
    assert_update_survives_crash(
        "compact_auto.vbsql",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, b TEXT);\nCREATE INDEX t_b ON t(b);\n\
         INSERT INTO t VALUES(1,'a');\nINSERT INTO t VALUES(2,'b');\n\
         INSERT INTO t VALUES(3,'c');\nINSERT INTO t VALUES(4,'d');\n",
        "DELETE FROM t WHERE id<=3;\nINSERT INTO t VALUES(5,'e');\n\
         UPDATE t SET id=40 WHERE id=4;\nUPDATE t SET b='E' WHERE id=5;\n\
         DELETE FROM t WHERE id=40;\nINSERT INTO t VALUES(6,'f');\n",
        "SELECT '[' || id || '=' || b || ']' FROM t ORDER BY id;\n\
         SELECT '[E=' || id || ']' FROM t WHERE b='E';\n\
         SELECT '[n=' || count(*) || ']' FROM t;\n",
        &["[5=E]", "[6=f]", "[E=5]", "[n=2]"],
        &["[4=", "[40=", "[5=e]"],
    );
}

// ----------------------------------------------------------------------------
// UPDATE ... SET rowid and ALTER TABLE rewrites (issue #6900)
// ----------------------------------------------------------------------------

/// `UPDATE t SET rowid = N` on a table without an INTEGER PRIMARY KEY: the
/// new rowid lives only in `Row::row_id`, which WAL v7's `Update` did not
/// carry, so recovery restored the old rowid.
#[cfg(unix)]
#[test]
fn test_update_set_rowid_survives_crash() {
    assert_update_survives_crash(
        "set_rowid.vbsql",
        "CREATE TABLE t(a TEXT);\nINSERT INTO t VALUES('x');\nINSERT INTO t VALUES('y');\n",
        "UPDATE t SET rowid=10 WHERE a='x';\nUPDATE t SET a='z' WHERE rowid=10;\n",
        "SELECT '[' || rowid || '=' || a || ']' FROM t ORDER BY rowid;\n\
         SELECT '[r10=' || a || ']' FROM t WHERE rowid=10;\n",
        &["[2=y]", "[10=z]", "[r10=z]"],
        &["[1=", "=x]"],
    );
}

/// ALTER TABLE ADD COLUMN with a default rewrites every row and changes the
/// schema outside the logged row paths. Before the fix the whole ALTER was
/// lost on a crash (the column did not exist after recovery) and the INSERT
/// after it failed to replay against the old column count.
#[cfg(unix)]
#[test]
fn test_alter_add_column_with_default_survives_crash() {
    assert_update_survives_crash(
        "alter_add.vbsql",
        "CREATE TABLE t(a INT);\nCREATE INDEX t_a ON t(a);\nINSERT INTO t VALUES(1);\n\
         INSERT INTO t VALUES(2);\n",
        "ALTER TABLE t ADD COLUMN b TEXT DEFAULT 'dflt';\nINSERT INTO t(a) VALUES(3);\n\
         UPDATE t SET b='u' WHERE a=2;\n",
        // The probe's INSERT also checks the default itself survived.
        "INSERT INTO t(a) SELECT 4 WHERE NOT EXISTS (SELECT 1 FROM t WHERE a=4);\n\
         SELECT '[' || a || '=' || coalesce(b,'NULL') || ']' FROM t ORDER BY a;\n\
         SELECT '[i3=' || b || ']' FROM t WHERE a=3;\n",
        &["[1=dflt]", "[2=u]", "[3=dflt]", "[4=dflt]", "[i3=dflt]"],
        &["NULL"],
    );
}

/// ALTER TABLE DROP COLUMN removes a value from every row; RENAME COLUMN only
/// edits the schema. Both must come back from a crash, along with the rows
/// written against the new shape.
#[cfg(unix)]
#[test]
fn test_alter_drop_and_rename_column_survive_crash() {
    assert_update_survives_crash(
        "alter_drop.vbsql",
        "CREATE TABLE t(a INT, b TEXT, c INT);\nINSERT INTO t VALUES(1,'p',10);\n",
        "ALTER TABLE t DROP COLUMN b;\nINSERT INTO t VALUES(2,20);\n\
         ALTER TABLE t RENAME COLUMN c TO cc;\nUPDATE t SET cc=11 WHERE a=1;\n",
        "SELECT '[' || a || ',' || cc || ']' FROM t ORDER BY a;\n\
         SELECT '[sql=' || sql || ']' FROM sqlite_master WHERE name='t';\n",
        &["[1,11]", "[2,20]", "[sql=CREATE TABLE t(a INT, cc INT)]"],
        &["'p'", "[1,10]"],
    );
}

/// ALTER TABLE RENAME TO is logged as DropTable + CreateTable, but the rows
/// are re-inserted below the logged paths: before the fix the renamed table
/// came back from a crash empty except for rows written after the rename.
#[cfg(unix)]
#[test]
fn test_alter_rename_table_keeps_rows_across_crash() {
    assert_update_survives_crash(
        "alter_rename.vbsql",
        "CREATE TABLE t(a INT);\nINSERT INTO t VALUES(1);\nINSERT INTO t VALUES(2);\n",
        "DELETE FROM t WHERE a=2;\nALTER TABLE t RENAME TO u;\nINSERT INTO u VALUES(3);\n\
         UPDATE u SET a=10 WHERE a=1;\n",
        "SELECT '[u' || a || ']' FROM u ORDER BY a;\n\
         SELECT '[n=' || count(*) || ']' FROM u;\n",
        &["[u3]", "[u10]", "[n=2]"],
        &["[u1]", "[u2]"],
    );
}

/// An ALTER rolled back with its transaction must not reappear after a crash
/// (the `ReplaceTable` image is buffered with the transaction and discarded).
#[cfg(unix)]
#[test]
fn test_rolled_back_alter_not_replayed() {
    assert_update_survives_crash(
        "alter_rollback.vbsql",
        "CREATE TABLE t(a INT);\nINSERT INTO t VALUES(1);\n",
        "BEGIN;\nALTER TABLE t ADD COLUMN z INT DEFAULT 5;\nROLLBACK;\nINSERT INTO t VALUES(2);\n",
        "SELECT '[sql=' || sql || ']' FROM sqlite_master WHERE name='t';\n\
         SELECT '[' || a || ']' FROM t ORDER BY a;\n",
        &["[sql=CREATE TABLE t(a INT)]", "[1]", "[2]"],
        &["z INT"],
    );
}

/// Issue #6900 review (1): RENAME COLUMN on an indexed column. Replay used to
/// keep the index definitions naming the old column, and the post-replay
/// index rebuild panicked ("Index column should exist"), so the database
/// could not be opened at all. The image now carries the retargeted index
/// definitions (single- and multi-column).
#[cfg(unix)]
#[test]
fn test_alter_rename_indexed_column_survives_crash() {
    assert_update_survives_crash(
        "alter_rename_indexed.vbsql",
        "CREATE TABLE t(a INT, b INT, c INT);\nCREATE INDEX iab ON t(a, b);\n\
         CREATE INDEX ia ON t(a);\nINSERT INTO t VALUES(1,2,3),(4,5,6);\n",
        "ALTER TABLE t RENAME COLUMN a TO z;\nINSERT INTO t VALUES(7,8,9);\n",
        "SELECT '[' || z || ',' || b || ',' || c || ']' FROM t WHERE z=4;\n\
         SELECT '[' || z || ']' FROM t WHERE z=7 AND b=8;\n\
         SELECT '[idx=' || sql || ']' FROM sqlite_master WHERE type='index' ORDER BY name;\n",
        &["[4,5,6]", "[7]", "[idx=CREATE INDEX ia ON t(z)]", "[idx=CREATE INDEX iab ON t(z, b)]"],
        &["panicked", "[1,"],
    );
}

/// Issue #6900 review (2): an ALTER that clears the verbatim CREATE TABLE
/// text (ALTER COLUMN ... SET DEFAULT) used to lose every constraint
/// rebuilt from that text — CHECK, UNIQUE, FOREIGN KEY and the INTEGER
/// PRIMARY KEY rowid alias — both on WAL replay and on every later
/// checkpoint reload.
#[cfg(unix)]
#[test]
fn test_alter_clearing_sql_source_keeps_constraints_across_crash() {
    let home = tempfile::tempdir().unwrap();
    let db_path = home.path().join("alter_constraints.vbsql");
    let bin = vibesql_binary();
    let Some(()) = crash_after(
        bin,
        &db_path,
        home.path(),
        "PRAGMA foreign_keys=ON;\nCREATE TABLE p(id INTEGER PRIMARY KEY);\nINSERT INTO p VALUES(1);\n\
         CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, b INT CHECK(b>0), u INT UNIQUE, \
         f INT REFERENCES p(id));\nINSERT INTO t VALUES(5,1,1,1,1);\n",
        "ALTER TABLE t ALTER COLUMN a SET DEFAULT 7;\n",
    ) else {
        return;
    };
    for when in ["recovery session", "after post-recovery checkpoint"] {
        // CHECK and UNIQUE violations are skipped by OR IGNORE; the rowid
        // alias makes the auto-assigned id equal the rowid.
        let probe = "PRAGMA foreign_keys=ON;\nDELETE FROM t WHERE id<>5;\n\
                     INSERT OR IGNORE INTO t(b,u) VALUES(-1,50);\n\
                     INSERT OR IGNORE INTO t(b,u) VALUES(2,1);\n\
                     INSERT INTO t(b,u) VALUES(3,70);\n\
                     SELECT '[' || (rowid = id) || ',' || a || ',' || b || ',' || u || ']' \
                     FROM t ORDER BY id;\n";
        let (ok, out) = run_raw_script(bin, &db_path, home.path(), probe);
        assert!(ok, "{when}: probe must succeed; got:\n{out}");
        // `rowid = id` is 1 only while id is still the rowid alias.
        assert!(out.contains("[1,1,1,1]") && out.contains("[1,7,3,70]"), "{when}:\n{out}");
        assert!(
            !out.contains(",-1,") && !out.contains(",2,1]"),
            "{when}: CHECK/UNIQUE lost:\n{out}"
        );

        let (ok, out) = run_raw_script(
            bin,
            &db_path,
            home.path(),
            "PRAGMA foreign_keys=ON;\nINSERT INTO t(b,u,f) VALUES(2,60,99);\n",
        );
        assert!(!ok && out.contains("FOREIGN KEY"), "{when}: FK must be enforced; got:\n{out}");
    }
}

/// Issue #6900 review (3): RENAME TO re-inserts only the live rows, which
/// renumbers their positions, so the reattached index bodies (plain,
/// expression and partial) must be rebuilt — before the fix `WHERE a=3`
/// returned the row that used to sit at a=3's old position. Checked live (the
/// same session) and after a crash.
#[cfg(unix)]
#[test]
fn test_alter_rename_table_after_delete_keeps_indexes_correct() {
    let setup = "CREATE TABLE t(a INT, b TEXT);\nCREATE INDEX ia ON t(a);\n\
                 CREATE INDEX ie ON t(a+0);\nCREATE INDEX ip ON t(a) WHERE a>2;\n\
                 INSERT INTO t VALUES(1,'one'),(2,'two'),(3,'three'),(4,'four'),(5,'five');\n";
    let change = "DELETE FROM t WHERE a=1;\nALTER TABLE t RENAME TO u;\n";
    let probe = "SELECT '[' || b || ']' FROM u WHERE a=3;\n\
                 SELECT '[e' || b || ']' FROM u WHERE a+0=4;\n\
                 SELECT '[p' || b || ']' FROM u WHERE a>2 AND a=5;\n";
    let want = ["[three]", "[efour]", "[pfive]"];
    let reject = ["[two]", "[four]", "[efive]", "[one]"];

    let home = tempfile::tempdir().unwrap();
    let (ok, out) = run_raw_script(
        vibesql_binary(),
        &home.path().join("live.vbsql"),
        home.path(),
        &format!("{setup}{change}{probe}"),
    );
    assert!(ok, "live: {out}");
    for w in want {
        assert!(out.contains(w), "live: expected `{w}` in:\n{out}");
    }
    for r in reject {
        assert!(!out.contains(r), "live: unexpected `{r}` in:\n{out}");
    }

    assert_update_survives_crash("alter_rename_idx.vbsql", setup, change, probe, &want, &reject);
}

/// Issue #6900 review (4): renaming an FK parent (RENAME COLUMN, RENAME TO)
/// rewrites the child's REFERENCES clause. Only the parent used to be logged,
/// so after a crash the child still referenced the old names and every
/// insert into it failed with "foreign key mismatch".
#[cfg(unix)]
#[test]
fn test_fk_parent_renames_survive_crash() {
    assert_update_survives_crash(
        "alter_fk_parent.vbsql",
        "PRAGMA foreign_keys=ON;\nCREATE TABLE p(id INTEGER PRIMARY KEY, k INT UNIQUE);\n\
         CREATE TABLE c(x INT REFERENCES p(k));\nINSERT INTO p VALUES(1,10);\n",
        "PRAGMA foreign_keys=ON;\nALTER TABLE p RENAME COLUMN k TO kk;\nALTER TABLE p RENAME TO pp;\n",
        "PRAGMA foreign_keys=ON;\nDELETE FROM c;\nINSERT INTO c VALUES(10);\n\
         SELECT '[c' || x || ']' FROM c;\n\
         SELECT '[sql=' || sql || ']' FROM sqlite_master WHERE name='c';\n",
        &["[c10]", "[sql=CREATE TABLE c(x INT REFERENCES \"pp\"(kk))]"],
        &["mismatch", "REFERENCES p(k)"],
    );
}

/// Issue #6909: `ALTER TABLE ... RENAME TO` followed by a crash. Replay
/// restored the rows under the new name but left every index attached to the
/// old table: UNIQUE was no longer enforced, `sqlite_master` listed the
/// indexes on the old name, the planner scanned, and spatial/vector indexes
/// warned "table main.g not found" on every open. The image's copy of each
/// index was skipped as a duplicate of the stale old-name index; replay now
/// drops any same-named index before re-creating it from the image.
#[cfg(unix)]
#[test]
fn test_alter_rename_table_moves_indexes_across_crash() {
    let home = tempfile::tempdir().unwrap();
    let db_path = home.path().join("rename_indexes.vbsql");
    let bin = vibesql_binary();
    let Some(()) = crash_after(
        bin,
        &db_path,
        home.path(),
        "CREATE TABLE g(id INTEGER, v TEXT, geom TEXT, e VECTOR(3));\n\
         CREATE UNIQUE INDEX ux ON g(id);\nCREATE SPATIAL INDEX gs ON g(geom);\n\
         CREATE INDEX gv ON g USING hnsw (e) WITH (m = 8, ef_construction = 32);\n\
         INSERT INTO g VALUES(1,'a','POINT(1 2)',NULL);\n\
         INSERT INTO g VALUES(2,'b','POINT(3 4)',NULL);\n",
        "ALTER TABLE g RENAME TO g2;\n",
    ) else {
        return;
    };
    for when in ["recovery session", "after post-recovery checkpoint"] {
        let (ok, out) = run_raw_script(
            bin,
            &db_path,
            home.path(),
            "SELECT '[' || name || ',' || tbl_name || ']' FROM sqlite_master \
             WHERE type='index' ORDER BY name;\n\
             EXPLAIN QUERY PLAN SELECT v FROM g2 WHERE id=2;\n\
             SHOW INDEX FROM g2;\n\
             SELECT '[n=' || count(*) || ']' FROM g2;\n",
        );
        assert!(ok, "{when}: probe must succeed; got:\n{out}");
        for want in ["[gs,g2]", "[gv,g2]", "[ux,g2]", "USING INDEX ux", "SPATIAL", "HNSW", "[n=2]"]
        {
            assert!(out.contains(want), "{when}: expected `{want}` in:\n{out}");
        }
        assert!(!out.contains("could not rebuild"), "{when}: index warning on open:\n{out}");

        let (ok, out) =
            run_raw_script(bin, &db_path, home.path(), "INSERT INTO g2(id,v) VALUES(1,'dup');\n");
        assert!(
            !ok && out.contains("UNIQUE constraint failed"),
            "{when}: UNIQUE index must be enforced on the renamed table; got:\n{out}"
        );
        // The spatial and vector indexes exist on g2 (re-creating them fails).
        for create in
            ["CREATE SPATIAL INDEX gs ON g2(geom);\n", "CREATE INDEX gv ON g2 USING hnsw (e);\n"]
        {
            let (ok, out) = run_raw_script(bin, &db_path, home.path(), create);
            assert!(!ok && out.contains("already exists"), "{when}: `{create}` got:\n{out}");
        }
    }
}

/// True once the WAL at `wal_path` holds a `TxnBegin` entry.
#[cfg(unix)]
fn wal_has_txn_begin(wal_path: &Path) -> bool {
    use vibesql_storage::wal::{ReadResult, WalOp, WalReader};

    let Ok(file) = fs::File::open(wal_path) else { return false };
    let Ok(mut reader) = WalReader::open(std::io::BufReader::new(file)) else { return false };
    while let Ok(ReadResult::Entry(entry)) = reader.read_entry() {
        if matches!(entry.op, WalOp::TxnBegin { .. }) {
            return true;
        }
    }
    false
}

/// End-to-end regression for #6921: a process SIGKILLed inside an explicit
/// transaction leaves a dangling `TxnBegin` in the WAL. The next process's
/// acknowledged autocommit INSERT is appended to that same WAL; if that
/// process also crashes before its post-statement checkpoint (injected here
/// as a checkpoint failure, which leaves the fsynced WAL behind exactly like
/// a crash between WAL append and checkpoint), recovery used to attribute the
/// INSERT to the dead transaction and discard it.
#[cfg(unix)]
#[test]
fn test_autocommit_write_after_crash_inside_transaction_survives_second_crash() {
    use std::{
        io::{BufRead, BufReader, Write},
        sync::mpsc,
        time::{Duration, Instant},
    };

    const READY: &str = "orphan_txn_ready_marker";
    let home = tempfile::tempdir().unwrap();
    let db_path = home.path().join("orphan.vbsql");
    let (wal_path, checkpoint_dir) = wal_paths(&db_path);
    let bin = vibesql_binary();

    // Process 1: committed row 1, then BEGIN; INSERT 100; SIGKILL.
    let mut child: Child = Command::new(bin)
        .arg(&db_path)
        .env("HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn vibesql");
    {
        let mut stdin = child.stdin.take().expect("child stdin");
        write!(
            stdin,
            "CREATE TABLE t(x INTEGER);\nINSERT INTO t VALUES(1);\nBEGIN;\n\
             INSERT INTO t VALUES(100);\nSELECT '{READY}' AS ready;\n"
        )
        .unwrap();
    }
    let stdout = child.stdout.take().expect("child stdout");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line.contains(READY) {
                let _ = tx.send(());
                return;
            }
        }
    });
    let ready = rx.recv_timeout(Duration::from_secs(60)).is_ok();
    // The writer thread flushes on a short timer: wait until the open
    // transaction's `TxnBegin` is in the file before killing.
    let deadline = Instant::now() + Duration::from_secs(30);
    while ready && !wal_has_txn_begin(&wal_path) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
    assert!(ready, "vibesql never reached the open transaction");
    assert!(wal_has_txn_begin(&wal_path), "the dangling TxnBegin must be in the WAL");

    // Process 2: recovery discards 100; the autocommit INSERT 2 reaches the
    // WAL but the process "crashes" before its checkpoint.
    assert!(checkpoint_dir.is_dir(), "process 1 checkpointed after INSERT 1");
    let Some(orig_perms) = inject_checkpoint_failure(&checkpoint_dir) else {
        return;
    };
    let output = run_script_output(bin, &db_path, home.path(), "INSERT INTO t VALUES(2);\n");
    fs::set_permissions(&checkpoint_dir, orig_perms).unwrap();
    assert!(
        !output.status.success(),
        "process 2 must fail its checkpoint so INSERT 2 lives only in the WAL"
    );

    // Process 3: both acknowledged rows are back; the uncommitted 100 is not.
    let out = query_raw(bin, &db_path, home.path(), "SELECT x FROM t ORDER BY x");
    // Raw mode separates records with an ASCII record separator.
    let rows: Vec<&str> =
        out.split(['\u{1e}', '\n']).map(str::trim).filter(|l| !l.is_empty()).collect();
    assert_eq!(rows, vec!["1", "2"], "acknowledged autocommit write lost; got:\n{out}");
}

// ----------------------------------------------------------------------------
// Trigger DDL in the WAL tail (issue #6914)
// ----------------------------------------------------------------------------

/// Tables + logging trigger shared by the trigger recovery tests.
#[cfg(unix)]
const TRIGGER_TABLES: &str = "CREATE TABLE t(a INTEGER PRIMARY KEY);\nCREATE TABLE lg(x INT);\n";
#[cfg(unix)]
const CREATE_TR: &str =
    "CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO lg VALUES(new.a); END;\n";

/// Values of the single-column query `sql`, one string per row.
#[cfg(unix)]
fn query_column(binary: &str, db: &Path, home: &Path, sql: &str) -> Vec<String> {
    // Raw mode separates records with an ASCII record separator.
    query_raw(binary, db, home, sql)
        .split(['\u{1e}', '\n'])
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

/// `name|tbl_name|sql` of every trigger in `sqlite_master`, by name.
#[cfg(unix)]
const TRIGGER_ROWS: &str = "SELECT name || '|' || tbl_name || '|' || sql FROM sqlite_master \
                            WHERE type = 'trigger' ORDER BY name";

#[cfg(unix)]
fn run_statement(binary: &str, db: &Path, home: &Path, sql: &str) {
    let (ok, out) = run_raw_script(binary, db, home, sql);
    assert!(ok, "`{sql}` failed:\n{out}");
}

/// `CREATE TRIGGER` that exists only in the WAL tail is recovered, including a
/// `WHEN` subquery, `UPDATE OF` columns and an `INSTEAD OF` view trigger.
#[cfg(unix)]
#[test]
fn test_create_trigger_survives_crash_replay() {
    let home = tempfile::tempdir().unwrap();
    let db_path = home.path().join("trg_create.vbsql");
    let bin = vibesql_binary();

    let session1 = format!("{TRIGGER_TABLES}CREATE VIEW v AS SELECT a FROM t;\n");
    let session2 = format!(
        "{CREATE_TR}\
         CREATE TRIGGER tru AFTER UPDATE OF a ON t WHEN (SELECT count(*) FROM lg) > 0 \
         BEGIN INSERT INTO lg VALUES(new.a); END;\n\
         CREATE TRIGGER trv INSTEAD OF INSERT ON v BEGIN INSERT INTO t VALUES(new.a + 100); END;\n"
    );
    let Some(()) = crash_after(bin, &db_path, home.path(), &session1, &session2) else {
        return;
    };

    let triggers = query_column(bin, &db_path, home.path(), TRIGGER_ROWS);
    assert_eq!(triggers.len(), 3, "got: {triggers:?}");
    assert!(triggers[0].starts_with("tr|t|CREATE TRIGGER tr AFTER INSERT ON t"), "{triggers:?}");

    let lg = "SELECT x FROM lg ORDER BY rowid";
    run_statement(bin, &db_path, home.path(), "INSERT INTO t VALUES(7);\n");
    assert_eq!(query_column(bin, &db_path, home.path(), lg), ["7"], "fires exactly once");
    run_statement(bin, &db_path, home.path(), "UPDATE t SET a = 8 WHERE a = 7;\n");
    assert_eq!(query_column(bin, &db_path, home.path(), lg), ["7", "8"]);
    run_statement(bin, &db_path, home.path(), "INSERT INTO v VALUES(1);\n");
    assert_eq!(query_column(bin, &db_path, home.path(), lg), ["7", "8", "101"]);
}

/// `DROP TRIGGER` that exists only in the WAL tail stays dropped.
#[cfg(unix)]
#[test]
fn test_drop_trigger_survives_crash_replay() {
    let home = tempfile::tempdir().unwrap();
    let db_path = home.path().join("trg_drop.vbsql");
    let bin = vibesql_binary();

    let session1 = format!("{TRIGGER_TABLES}{CREATE_TR}INSERT INTO t VALUES(1);\n");
    let Some(()) = crash_after(bin, &db_path, home.path(), &session1, "DROP TRIGGER tr;\n") else {
        return;
    };

    assert!(query_column(bin, &db_path, home.path(), TRIGGER_ROWS).is_empty());
    run_statement(bin, &db_path, home.path(), "INSERT INTO t VALUES(2);\n");
    assert_eq!(query_column(bin, &db_path, home.path(), "SELECT x FROM lg"), ["1"]);
}

/// A committed `ALTER TABLE ... RENAME TO` in the WAL tail keeps the renamed
/// table's triggers (in firing order) and the rewritten bodies of triggers on
/// other tables. Row writes made by triggers before the crash appear once.
#[cfg(unix)]
#[test]
fn test_rename_table_keeps_triggers_across_crash_replay() {
    let home = tempfile::tempdir().unwrap();
    let bin = vibesql_binary();
    let session1 = format!(
        "{TRIGGER_TABLES}CREATE TABLE src(x INT);\n{CREATE_TR}\
         CREATE TRIGGER tr2 AFTER INSERT ON t BEGIN INSERT INTO lg VALUES(-new.a); END;\n\
         CREATE TRIGGER fwd AFTER INSERT ON src BEGIN INSERT INTO t VALUES(new.x); END;\n\
         INSERT INTO t VALUES(1);\nINSERT INTO src VALUES(2);\n"
    );
    let rename = "ALTER TABLE t RENAME TO u;\nINSERT INTO u VALUES(3);\n";

    for (name, session2) in
        [("auto", rename.to_string()), ("txn", format!("BEGIN;\n{rename}COMMIT;\n"))]
    {
        let db_path = home.path().join(format!("trg_rename_{name}.vbsql"));
        // The live definitions, as printed by the crashing session itself.
        let (wal_path, checkpoint_dir) = wal_paths(&db_path);
        run_script(bin, &db_path, home.path(), &session1);
        let Some(orig_perms) = inject_checkpoint_failure(&checkpoint_dir) else {
            return;
        };
        let live =
            run_script_output(bin, &db_path, home.path(), &format!("{session2}{TRIGGER_ROWS};\n"));
        fs::set_permissions(&checkpoint_dir, orig_perms).unwrap();
        assert!(!live.status.success(), "session 2 must fail its checkpoint");
        assert!(wal_path.exists());
        let live = String::from_utf8_lossy(&live.stdout).to_string();

        let triggers = query_column(bin, &db_path, home.path(), TRIGGER_ROWS);
        assert_eq!(triggers.len(), 3, "{name}: {triggers:?}");
        assert!(triggers[0].starts_with("fwd|src|") && triggers[0].contains("INTO \"u\""));
        assert!(triggers[1].starts_with("tr|u|"), "{name}: {triggers:?}");
        assert!(triggers[2].starts_with("tr2|u|"), "{name}: {triggers:?}");
        for row in &triggers {
            let sql = row.splitn(3, '|').nth(2).unwrap();
            assert!(live.contains(sql), "{name}: live definition differs from `{sql}`:\n{live}");
        }

        let lg = "SELECT x FROM lg ORDER BY rowid";
        let mut before = query_column(bin, &db_path, home.path(), lg);
        assert_eq!(before.len(), 6, "{name}: committed side effects appear once: {before:?}");
        // Same firing order as before the crash.
        let pair = before[4..].to_vec();
        run_statement(bin, &db_path, home.path(), "INSERT INTO src VALUES(4);\n");
        before.extend(pair.iter().map(|v| v.replace('3', "4")));
        assert_eq!(query_column(bin, &db_path, home.path(), lg), before, "{name}");
        let ids = query_column(bin, &db_path, home.path(), "SELECT a FROM u ORDER BY a");
        assert_eq!(ids, ["1", "2", "3", "4"], "{name}");
    }
}

/// The table image and its triggers must both refer to main.u when a TEMP u
/// shadows the destination during a schema-qualified rename.
#[cfg(unix)]
#[test]
fn test_rename_with_temp_shadow_recovers_main_rows_and_trigger() {
    let home = tempfile::tempdir().unwrap();
    let db = home.path().join("trg_rename_shadowed.vbsql");
    let bin = vibesql_binary();
    let setup = format!("{TRIGGER_TABLES}{CREATE_TR}INSERT INTO t VALUES(1);\n");
    let rename = "CREATE TEMP TABLE u(x INT);\nINSERT INTO u VALUES(99);\n\
                  ALTER TABLE main.t RENAME TO u;\n";
    let Some(()) = crash_after(bin, &db, home.path(), &setup, rename) else {
        return;
    };

    assert_eq!(query_column(bin, &db, home.path(), "SELECT a FROM main.u"), ["1"]);
    run_statement(bin, &db, home.path(), "INSERT INTO main.u VALUES(2);\n");
    assert_eq!(query_column(bin, &db, home.path(), "SELECT x FROM lg ORDER BY x"), ["1", "2"]);
}

/// `ALTER TABLE ... RENAME COLUMN` rewrites trigger bodies; that rewrite must
/// survive too.
#[cfg(unix)]
#[test]
fn test_rename_column_rewrites_triggers_across_crash_replay() {
    let home = tempfile::tempdir().unwrap();
    let db_path = home.path().join("trg_rename_column.vbsql");
    let bin = vibesql_binary();

    let session1 = format!("{TRIGGER_TABLES}{CREATE_TR}");
    let session2 = "ALTER TABLE t RENAME COLUMN a TO b;\n";
    let Some(()) = crash_after(bin, &db_path, home.path(), &session1, session2) else {
        return;
    };

    run_statement(bin, &db_path, home.path(), "INSERT INTO t VALUES(5);\n");
    assert_eq!(query_column(bin, &db_path, home.path(), "SELECT x FROM lg"), ["5"]);
}

#[cfg(unix)]
#[test]
fn renamed_quoted_column_in_trigger_subquery_survives_reopen() {
    let home = tempfile::tempdir().unwrap();
    let bin = vibesql_binary();
    let setup = "CREATE TABLE t(a INT);\nCREATE TABLE lg(x INT);\n\
        CREATE TRIGGER tr AFTER INSERT ON t WHEN (SELECT new.a)=7 \
        BEGIN INSERT INTO lg VALUES(new.a); END;\n";
    let rename = "ALTER TABLE t RENAME COLUMN a TO \"rate(%)\";\nINSERT INTO t VALUES(7);\n";
    for name in ["checkpoint", "wal"] {
        let db = home.path().join(format!("{name}.vbsql"));
        if name == "wal" {
            if crash_after(bin, &db, home.path(), setup, rename).is_none() {
                return;
            }
        } else {
            run_statement(bin, &db, home.path(), &format!("{setup}{rename}"));
        }
        run_statement(bin, &db, home.path(), "INSERT INTO t VALUES(0),(7);\n");
        assert_eq!(query_column(bin, &db, home.path(), "SELECT x FROM lg"), ["7", "7"], "{name}");
    }
}

/// Trigger DDL undone by ROLLBACK / ROLLBACK TO stays undone after recovery,
/// and TEMP triggers stay session-local.
#[cfg(unix)]
#[test]
fn test_rolled_back_and_temp_trigger_changes_are_not_replayed() {
    let home = tempfile::tempdir().unwrap();
    let db_path = home.path().join("trg_rollback.vbsql");
    let bin = vibesql_binary();

    let session1 = format!("{TRIGGER_TABLES}{CREATE_TR}");
    let session2 = "BEGIN;\nDROP TRIGGER tr;\n\
                    CREATE TRIGGER gone AFTER INSERT ON t BEGIN SELECT 1; END;\nROLLBACK;\n\
                    BEGIN;\nSAVEPOINT s;\nDROP TRIGGER tr;\n\
                    CREATE TRIGGER gone2 AFTER INSERT ON t BEGIN SELECT 1; END;\n\
                    ALTER TABLE t RENAME TO u;\nROLLBACK TO s;\nCOMMIT;\n\
                    CREATE TEMP TRIGGER tmp AFTER INSERT ON t BEGIN INSERT INTO lg VALUES(0); END;\n\
                    INSERT INTO t VALUES(1);\n";
    let Some(()) = crash_after(bin, &db_path, home.path(), &session1, session2) else {
        return;
    };

    let triggers = query_column(bin, &db_path, home.path(), TRIGGER_ROWS);
    assert_eq!(triggers.len(), 1, "got: {triggers:?}");
    assert!(triggers[0].starts_with("tr|t|"), "got: {triggers:?}");
    let temp = "SELECT name FROM sqlite_temp_master WHERE type = 'trigger'";
    assert!(query_column(bin, &db_path, home.path(), temp).is_empty());

    run_statement(bin, &db_path, home.path(), "INSERT INTO t VALUES(2);\n");
    let lg = query_column(bin, &db_path, home.path(), "SELECT x FROM lg ORDER BY x");
    // 0 and 1 are the crashed session's writes; the temp trigger fires no more.
    assert_eq!(lg, ["0", "1", "2"]);
}

#[cfg(unix)]
#[test]
fn test_temp_rename_does_not_upgrade_main_trigger_wal() {
    let home = tempfile::tempdir().unwrap();
    let db = home.path().join("temp_rename.vbsql");
    let bin = vibesql_binary();
    // Checkpoint the trigger, then start a fresh v8 WAL as an older binary would.
    run_statement(bin, &db, home.path(), &format!("{TRIGGER_TABLES}{CREATE_TR}"));
    let (wal, _) = wal_paths(&db);
    fs::remove_file(&wal).unwrap();
    run_statement(
        bin,
        &db,
        home.path(),
        "CREATE TEMP TABLE tmp(a INTEGER);\nALTER TABLE temp.tmp RENAME TO t;\n",
    );
    assert_eq!(fs::read(wal).unwrap()[4..8], 8u32.to_le_bytes());
    assert_eq!(query_column(bin, &db, home.path(), TRIGGER_ROWS).len(), 1);
}

#[cfg(unix)]
#[test]
fn test_session_target_triggers_stay_out_of_main_wal() {
    let home = tempfile::tempdir().unwrap();
    let db = home.path().join("session_targets.vbsql");
    let bin = vibesql_binary();
    let setup = format!("{TRIGGER_TABLES}CREATE VIEW v AS SELECT a FROM t;\n");
    let tail = "CREATE TEMP VIEW v AS SELECT a FROM t;\n\
                CREATE TRIGGER tv INSTEAD OF INSERT ON v BEGIN INSERT INTO lg VALUES(42); END;\n\
                ATTACH ':memory:' AS aux;\nCREATE TABLE aux.q(a INT);\n\
                CREATE TRIGGER tq AFTER INSERT ON aux.q BEGIN SELECT 1; END;\n\
                INSERT INTO lg SELECT count(*) FROM aux.sqlite_master \
                WHERE type = 'trigger' AND name = 'tq';\n\
                INSERT INTO v VALUES(7);\n\
                INSERT INTO t VALUES(7);\n";
    let Some(()) = crash_after(bin, &db, home.path(), &setup, tail) else {
        return;
    };
    assert_eq!(fs::read(wal_paths(&db).0).unwrap()[4..8], 8u32.to_le_bytes());
    assert_eq!(query_column(bin, &db, home.path(), "SELECT a FROM t"), ["7"]);
    // Verify the attached trigger existed in its own schema and the TEMP
    // trigger actually fired before the crash. Neither should become main.
    assert_eq!(query_column(bin, &db, home.path(), "SELECT x FROM lg ORDER BY x"), ["1", "42"]);
    assert!(query_column(bin, &db, home.path(), TRIGGER_ROWS).is_empty());
}

#[cfg(unix)]
#[test]
fn test_alter_trigger_state_survives_replay_and_checkpoint() {
    let home = tempfile::tempdir().unwrap();
    let bin = vibesql_binary();
    for (name, change, table) in [
        ("disable", "ALTER TRIGGER tr DISABLE;", "t"),
        ("rename", "ALTER TRIGGER tr DISABLE;\nALTER TABLE t RENAME TO u;", "u"),
    ] {
        let db = home.path().join(format!("{name}.vbsql"));
        let setup = format!("{TRIGGER_TABLES}{CREATE_TR}");
        let Some(()) = crash_after(bin, &db, home.path(), &setup, &format!("{change}\n")) else {
            return;
        };
        let lg = "SELECT x FROM lg ORDER BY x";
        // First reopen replays the WAL, second reads the resulting checkpoint.
        for value in [1, 2] {
            run_statement(
                bin,
                &db,
                home.path(),
                &format!("INSERT INTO {table} VALUES({value});\n"),
            );
        }
        assert!(query_column(bin, &db, home.path(), lg).is_empty(), "{name}");
        let Some(()) =
            crash_after(bin, &db, home.path(), "SELECT 1;\n", "ALTER TRIGGER tr ENABLE;\n")
        else {
            return;
        };
        run_statement(bin, &db, home.path(), &format!("INSERT INTO {table} VALUES(3);\n"));
        assert_eq!(query_column(bin, &db, home.path(), lg), ["3"]);
    }
}

/// A `WHEN` subquery whose meaning depends on text the SQL formatter drops
/// (`NULLS LAST`, parentheses) still fires after WAL replay and checkpoint.
#[cfg(unix)]
#[test]
fn test_trigger_when_subquery_fires_identically_after_recovery() {
    let home = tempfile::tempdir().unwrap();
    let db = home.path().join("when.vbsql");
    let bin = vibesql_binary();
    let setup = format!("{TRIGGER_TABLES}CREATE TABLE r(x);\nINSERT INTO r VALUES(NULL),(7);\n");
    let tail = "CREATE TRIGGER nl AFTER INSERT ON t \
                WHEN (SELECT x FROM r ORDER BY x NULLS LAST LIMIT 1)=7 \
                BEGIN INSERT INTO lg VALUES(new.a); END;\n\
                CREATE TRIGGER pa AFTER INSERT ON t WHEN (SELECT 1 | (2 & 0))=1 \
                BEGIN INSERT INTO lg VALUES(new.a + 100); END;\n\
                INSERT INTO t VALUES(1);\n";
    let Some(()) = crash_after(bin, &db, home.path(), &setup, tail) else {
        return;
    };
    // The first reopen replays the WAL, the second reads its checkpoint.
    for value in [2, 3] {
        run_statement(bin, &db, home.path(), &format!("INSERT INTO t VALUES({value});\n"));
    }
    assert_eq!(
        query_column(bin, &db, home.path(), "SELECT x FROM lg ORDER BY x"),
        ["1", "2", "3", "101", "102", "103"]
    );
}

/// A TEMP table shadows a main view for an unqualified `ON`: the DDL is
/// refused and nothing reaches the main catalog or the WAL.
#[cfg(unix)]
#[test]
fn test_temp_table_shadowing_main_view_rejects_instead_of_trigger() {
    let home = tempfile::tempdir().unwrap();
    let db = home.path().join("shadow.vbsql");
    let bin = vibesql_binary();
    let setup = format!("{TRIGGER_TABLES}CREATE VIEW v AS SELECT a FROM t;\n");
    let tail = "CREATE TEMP TABLE v(a INTEGER);\n\
                CREATE TRIGGER tv INSTEAD OF INSERT ON v BEGIN INSERT INTO lg VALUES(42); END;\n\
                INSERT INTO t VALUES(7);\n";
    let Some(()) = crash_after(bin, &db, home.path(), &setup, tail) else {
        return;
    };
    assert_eq!(fs::read(wal_paths(&db).0).unwrap()[4..8], 8u32.to_le_bytes());
    assert!(query_column(bin, &db, home.path(), TRIGGER_ROWS).is_empty());
}

/// Only a database holding a disabled trigger is stamped with the newer binary
/// format, so older binaries report a forward version rather than corruption.
#[test]
fn test_binary_format_version_depends_on_disabled_triggers() {
    use vibesql_storage::persistence::binary::format::{BASE_VERSION, VERSION};

    let mut db = Database::new();
    db.create_table(simple_schema("t")).unwrap();
    let mut trigger = vibesql_catalog::TriggerDefinition::new(
        "tr".to_string(),
        vibesql_ast::TriggerTiming::After,
        vibesql_ast::TriggerEvent::Insert,
        "t".to_string(),
        vibesql_ast::TriggerGranularity::Row,
        None,
        vibesql_ast::TriggerAction::RawSql("BEGIN SELECT 1; END".to_string()),
    );
    db.catalog.create_trigger(trigger.clone()).unwrap();
    assert_eq!(db.to_uncompressed_bytes().unwrap()[5], BASE_VERSION);
    trigger.disable();
    db.catalog.update_trigger(trigger).unwrap();
    assert_eq!(db.to_uncompressed_bytes().unwrap()[5], VERSION);

    use vibesql_storage::persistence::binary::{
        read_catalog_v, read_header, write_catalog, write_data, write_header,
    };
    let mut bytes = Vec::new();
    write_header(&mut bytes).unwrap();
    write_catalog(&mut bytes, &db).unwrap();
    write_data(&mut bytes, &db).unwrap();
    let mut reader = &bytes[..];
    let version = read_header(&mut reader).unwrap();
    assert_eq!(version, VERSION);
    assert!(
        !read_catalog_v(&mut reader, version).unwrap().catalog.get_trigger("tr").unwrap().enabled
    );
}

#[cfg(unix)]
#[test]
fn downgrade_refuses_an_active_predicate_the_old_writer_would_break() {
    let home = tempfile::tempdir().unwrap();
    let db = home.path().join("source.vbsql");
    let bin = vibesql_binary();
    run_statement(
        bin,
        &db,
        home.path(),
        "CREATE TABLE t(\"rate(%)\" INT);\n\
        CREATE TRIGGER tr AFTER INSERT ON t WHEN (SELECT new.\"rate(%)\")=7 BEGIN SELECT 1; END;\n",
    );
    let destination = home.path().join("copies");
    fs::create_dir(&destination).unwrap();
    let result =
        Command::new(bin).arg("downgrade-wal").arg(&db).arg(&destination).output().unwrap();
    assert!(!result.status.success());
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("v21 checkpoint writer cannot preserve")
    );
    assert_eq!(fs::read_dir(destination).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
#[ignore = "requires VIBESQL_V8_BINARY built before #6914 (run by the wal-downgrade CI job)"]
fn downgrade_compacts_a_v9_tail_and_disabled_checkpoint_for_v8() {
    let old = std::env::var("VIBESQL_V8_BINARY").expect("set VIBESQL_V8_BINARY to the v8 CLI");
    let home = tempfile::tempdir().unwrap();
    let db = home.path().join("source.vbsql");
    let bin = vibesql_binary();
    let setup =
        format!("{TRIGGER_TABLES}{CREATE_TR}INSERT INTO t VALUES(1);\nALTER TRIGGER tr DISABLE;\n");
    let tail =
        "CREATE TRIGGER live AFTER INSERT ON t BEGIN INSERT INTO lg VALUES(new.a+100); END;\n\
                INSERT INTO t VALUES(2);\nBEGIN;\nINSERT INTO t VALUES(99);\n";
    crash_after(bin, &db, home.path(), &setup, tail)
        .expect("run as an unprivileged user so the checkpoint failure can be injected");
    let wal = wal_paths(&db).0;
    let v9 = fs::read(&wal).unwrap();
    assert_eq!(v9[4..8], 9u32.to_le_bytes());
    assert!(v9.len() > 32);

    // Establish that the supplied reader really needs the downgrade.
    let before = run_script_output(&old, &db, home.path(), "");
    let stderr = String::from_utf8_lossy(&before.stderr);
    assert!(!before.status.success(), "the v8 CLI unexpectedly opened the source");
    assert!(stderr.contains("format v22; this binary supports up to v21"), "{stderr}");

    let destination = home.path().join("copies");
    fs::create_dir(&destination).unwrap();
    let mut cmd = Command::new(bin);
    cmd.arg("downgrade-wal").arg(&db).arg(&destination).env("HOME", home.path());
    let refusal = cmd.output().unwrap();
    assert!(!refusal.status.success());
    assert!(String::from_utf8_lossy(&refusal.stderr).contains("cannot persist disabled triggers"));
    assert_eq!(fs::read_dir(&destination).unwrap().count(), 0);

    let success = cmd.arg("--archive-disabled-triggers").output().unwrap();
    assert!(success.status.success(), "{}", String::from_utf8_lossy(&success.stderr));
    let path = String::from_utf8(success.stdout).unwrap();
    let copy = Path::new(path.trim());
    assert_eq!(fs::read(copy).unwrap()[5], 21);
    assert_eq!(fs::read(wal_paths(copy).0).unwrap()[4..8], 8u32.to_le_bytes());
    assert_eq!(fs::read(&wal).unwrap(), v9);
    assert_eq!(query_column(&old, copy, home.path(), "SELECT a FROM t ORDER BY a"), ["1", "2"]);
    run_statement(&old, copy, home.path(), "INSERT INTO t VALUES(3);\n");
    assert_eq!(
        query_column(bin, copy, home.path(), "SELECT x FROM lg ORDER BY x"),
        ["1", "102", "103"]
    );
    let archive = fs::read_to_string(copy.with_file_name("disabled-triggers.sql")).unwrap();
    run_statement(bin, copy, home.path(), &archive);
    run_statement(bin, copy, home.path(), "INSERT INTO t VALUES(4);\n");
    run_statement(bin, copy, home.path(), "ALTER TRIGGER tr ENABLE;\nINSERT INTO t VALUES(5);\n");
    assert_eq!(
        query_column(bin, copy, home.path(), "SELECT x FROM lg ORDER BY x"),
        ["1", "5", "102", "103", "104", "105"]
    );
}

/// Opening an existing v8 WAL and appending ordinary writes keeps it readable
/// by the v8 binary. The first trigger batch promotes it to v9 without losing
/// the old tail, and later appends reach the replacement WAL.
#[test]
fn test_v8_wal_replays_and_accepts_trigger_ops() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("v8.vbsql");
    let (wal_path, checkpoint_dir) = wal_paths(&db_path);
    {
        let mut db = Database::new();
        let engine = PersistenceEngine::new(&wal_path, PersistenceConfig::default()).unwrap();
        db.enable_persistence(engine);
        db.create_table(simple_schema("old")).unwrap();
        db.insert_row("old", Row::from_vec(vec![SqlValue::Integer(1)])).unwrap();
        db.sync_persistence().unwrap();
    }
    let original = fs::read(&wal_path).unwrap();
    assert_eq!(original[4..8], 8u32.to_le_bytes(), "new WALs start at v8");

    let manager = RecoveryManager::new(&checkpoint_dir).with_wal(&wal_path);
    let (mut db, _) = manager.recover().unwrap();
    assert_eq!(recovered_ids(&db, "old"), [1]);

    let engine = PersistenceEngine::new(&wal_path, PersistenceConfig::default()).unwrap();
    db.enable_persistence(engine);
    db.sync_persistence().unwrap();
    assert_eq!(fs::read(&wal_path).unwrap(), original, "opening a v8 WAL leaves it untouched");

    db.insert_row("old", Row::from_vec(vec![SqlValue::Integer(2)])).unwrap();
    db.sync_persistence().unwrap();
    let v8_tail = fs::read(&wal_path).unwrap();
    assert!(v8_tail.starts_with(&original), "ordinary appends leave the v8 header intact");
    let (ordinary_recovery, _) = manager.recover().unwrap();
    assert_eq!(recovered_ids(&ordinary_recovery, "old"), [1, 2]);

    let trigger = vibesql_catalog::TriggerDefinition::new(
        "tr".to_string(),
        vibesql_ast::TriggerTiming::After,
        vibesql_ast::TriggerEvent::Insert,
        "old".to_string(),
        vibesql_ast::TriggerGranularity::Row,
        None,
        vibesql_ast::TriggerAction::RawSql("BEGIN SELECT 1; END".to_string()),
    );
    db.put_trigger(trigger.clone()).unwrap();
    db.sync_persistence().unwrap();
    assert_eq!(fs::read(&wal_path).unwrap()[4..8], 9u32.to_le_bytes());

    db.insert_row("old", Row::from_vec(vec![SqlValue::Integer(3)])).unwrap();
    db.sync_persistence().unwrap();
    drop(db);

    let (recovered, _) = manager.recover().unwrap();
    assert_eq!(recovered_ids(&recovered, "old"), [1, 2, 3]);
    assert_eq!(recovered.catalog.get_trigger("tr"), Some(&trigger));
}

// ----------------------------------------------------------------------------
// Partial indexes on plain columns across a clean checkpoint reopen (#6915)
// ----------------------------------------------------------------------------

/// A partial index on a plain key, with true, false and NULL predicate rows,
/// plus a partial UNIQUE index over the same predicate.
#[cfg(unix)]
const PARTIAL_INDEX_SETUP: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, a INTEGER, b INTEGER);\n\
     INSERT INTO t VALUES (1,10,1),(2,10,0),(3,20,1),(4,10,NULL);\n\
     CREATE INDEX p ON t(a) WHERE b=1;\n\
     CREATE UNIQUE INDEX u ON t(a) WHERE b=1;\n";

/// The query forced through `p`, filtering on the predicate column `col`,
/// must return exactly IDs 1 and 3, matching the table scan.
#[cfg(unix)]
fn forced_partial_scan_script(col: &str) -> String {
    format!("SELECT id FROM t INDEXED BY p WHERE {col}=1 ORDER BY id;\n")
}

#[cfg(unix)]
const IDS_1_AND_3: &str = "1\u{1e}3\u{1e}";

/// Assert, each check in a fresh process, that `p` is used and complete, that
/// the table scan agrees, that the stored SQL names `col`, and that `u` still
/// rejects a duplicate key.
#[cfg(unix)]
fn assert_partial_indexes_after_reopen(bin: &str, db_path: &Path, home: &Path, col: &str) {
    let forced = query_raw(bin, db_path, home, &forced_partial_scan_script(col));
    assert_eq!(forced, IDS_1_AND_3, "forced scan through p ({col}=1)");

    let table_scan =
        query_raw(bin, db_path, home, &format!("SELECT id FROM t WHERE {col}=1 ORDER BY id"));
    assert_eq!(table_scan, IDS_1_AND_3, "table scan ({col}=1)");

    let plan = query_raw(
        bin,
        db_path,
        home,
        &format!("EXPLAIN QUERY PLAN {}", forced_partial_scan_script(col)),
    );
    assert!(plan.contains("USING INDEX p"), "EXPLAIN must name p; got:\n{plan}");

    let sql = query_raw(bin, db_path, home, "SELECT sql FROM sqlite_master WHERE name='p'");
    assert!(sql.contains(&format!("WHERE {col}=1")), "stored SQL must name {col}; got:\n{sql}");

    let (ok, text) = run_raw_script(bin, db_path, home, "INSERT INTO t VALUES (5,10,1);\n");
    assert!(
        !ok && text.contains("UNIQUE constraint failed"),
        "u must reject a duplicate after reopen; got:\n{text}"
    );
}

/// Issue #6915: the checkpoint loader left the body of a plain-column partial
/// index empty, so a clean reopen silently lost rows. Also renames the
/// predicate column after opening the checkpoint.
#[cfg(unix)]
#[test]
fn test_partial_index_survives_checkpoint_reopen_and_later_rename_column() {
    let home = tempfile::tempdir().unwrap();
    let db_path = home.path().join("partial_checkpoint.vbsql");
    let bin = vibesql_binary();

    // Creation session.
    let script = format!("{PARTIAL_INDEX_SETUP}{}", forced_partial_scan_script("b"));
    let (ok, out) = run_raw_script(bin, &db_path, home.path(), &script);
    assert!(ok, "session 1 failed:\n{out}");
    assert_eq!(out, IDS_1_AND_3, "creation session");

    // Clean checkpoint reopen, before any rename.
    assert_partial_indexes_after_reopen(bin, &db_path, home.path(), "b");

    // Rename in a session that opened the checkpoint.
    let script = format!(
        "ALTER TABLE t RENAME COLUMN b TO c;\n\
         SELECT sql FROM sqlite_master WHERE name='p';\n{}",
        forced_partial_scan_script("c")
    );
    let (ok, out) = run_raw_script(bin, &db_path, home.path(), &script);
    assert!(ok, "rename session failed:\n{out}");
    assert_eq!(out, format!("CREATE INDEX p ON t(a) WHERE c=1\u{1e}{IDS_1_AND_3}"));

    assert_partial_indexes_after_reopen(bin, &db_path, home.path(), "c");
}

/// Issue #6915: the predicate column is renamed before the first close.
#[cfg(unix)]
#[test]
fn test_partial_index_renamed_before_first_close_survives_reopen() {
    let home = tempfile::tempdir().unwrap();
    let db_path = home.path().join("partial_rename.vbsql");
    let bin = vibesql_binary();

    let script = format!(
        "{PARTIAL_INDEX_SETUP}ALTER TABLE t RENAME COLUMN b TO c;\n\
         SELECT sql FROM sqlite_master WHERE name='p';\n{}",
        forced_partial_scan_script("c")
    );
    let (ok, out) = run_raw_script(bin, &db_path, home.path(), &script);
    assert!(ok, "session 1 failed:\n{out}");
    assert_eq!(out, format!("CREATE INDEX p ON t(a) WHERE c=1\u{1e}{IDS_1_AND_3}"));

    assert_partial_indexes_after_reopen(bin, &db_path, home.path(), "c");
}
