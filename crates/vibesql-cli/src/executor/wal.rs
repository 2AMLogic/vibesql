// ============================================================================
// CLI WAL (Write-Ahead Log) Persistence Wiring
// ============================================================================
//
// This module wires VibeSQL's WAL + crash-recovery engine
// (`crates/vibesql-storage/src/wal/`) into the CLI. WAL is on by default
// (`[database] wal = true`) for file-backed databases; set `wal = false` to opt
// out and use the snapshot-only path.
//
// ## File layout
//
// For a database file `mydata.vbsql`, WAL-active mode derives two sibling
// paths from the file stem:
//
// ```text
// mydata.vbsql          — binary snapshot (legacy; loaded as the recovery base
//                         when no checkpoint archive exists yet — see #5807)
// mydata.wal            — active write-ahead log
// mydata-checkpoints/   — checkpoint archive directory (checkpoint_*.vchk)
// ```
//
// Only the canonical `.vbsql` extension is stripped when deriving those
// siblings; a file with any other extension keeps its full name as the base
// (`test.db2` -> `test.db2.wal` / `test.db2-checkpoints/`) so two databases
// differing only by extension can never share one WAL or checkpoint archive
// (#6531). See [`WalPaths::derive`].
//
// ## ATTACH
//
// `ATTACH` reaches the same file through the same derivation and the same
// `RecoveryManager`, so an attached view of a database and a direct `main`
// open of it never diverge (#6531). See `load_attached_database_file` and
// [`WalState::checkpoint_attached`] in `super`.
//
// ## Durability model
//
// On open (when WAL is active), `RecoveryManager::recover()` loads the latest
// checkpoint and replays WAL entries written after it. On `\save` / clean exit,
// the CLI writes a fresh checkpoint at the engine's current LSN and truncates
// the WAL up to that LSN.
//
// Both DDL and committed DML survive an unclean shutdown (SIGKILL, power loss):
// `RecoveryManager::apply_op` replays CreateTable/DropTable *and*
// Insert/Update/Delete, routing each row mutation by the inline `table_name`
// carried in WAL format v2 DML ops. Uncommitted transactions at crash time are
// discarded (their ops are buffered but never applied), and the open closes
// each of them with an fsynced `TxnRollback` before appending, so a later
// autocommit write is never attributed to a dead transaction (#6921). A truncated WAL tail
// (partial final write) recovers up to the last complete, checksum-valid entry.

use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;

pub use vibesql_storage::wal::WalPaths;
#[cfg(test)]
use vibesql_storage::wal::{
    lifecycle::same_file, list_torn_wal_tails, RecoveryManager, DEFAULT_KEEP_CHECKPOINTS,
};
use vibesql_storage::{
    wal::{CheckpointOutcome, PersistenceConfig, WalLifecycle, WalOpenOptions},
    Database, StorageError,
};

/// Active WAL state held by `SqlExecutor` when `[database] wal = true`.
///
/// A thin CLI wrapper around the storage crate's shared
/// [`WalLifecycle`] (the same implementation the durable standalone server
/// uses, #6773). This layer only adds the CLI's reporting: the CLI installs
/// no `log` backend, so recovery fallbacks, torn-tail repairs and pruning
/// failures are printed to stderr here.
pub struct WalState {
    inner: WalLifecycle,
}

impl WalState {
    /// Recover a database from `<stem>-checkpoints/` + `<stem>.wal`, then attach
    /// a live `PersistenceEngine` so subsequent writes are logged to the WAL.
    ///
    /// (The binary itself goes through [`WalState::open_with_base`]; this
    /// wrapper is used by the in-crate tests.)
    #[cfg(test)]
    pub fn open(db_path: &str) -> Result<(Database, WalState), StorageError> {
        Self::open_with_base(db_path, None, false, DEFAULT_KEEP_CHECKPOINTS)
    }

    /// Like [`WalState::open`], with two additions for issue #5807:
    ///
    /// * `base` — pre-loaded snapshot used **only when no checkpoint files exist** (legacy
    ///   snapshot-only `.vbsql` databases), so their data is never silently ignored under
    ///   WAL-default.
    /// * `recover_fallback` — explicit opt-in (`--recover-fallback`) to recover from an older
    ///   checkpoint when the newest is unreadable. Off (the default), an unreadable checkpoint is a
    ///   hard open error. Every checkpoint skipped under the opt-in is reported loudly on stderr.
    pub fn open_with_base(
        db_path: &str,
        base: Option<Database>,
        recover_fallback: bool,
        keep_checkpoints: usize,
    ) -> Result<(Database, WalState), StorageError> {
        let options = WalOpenOptions {
            base,
            recover_fallback,
            keep_checkpoints,
            persistence: PersistenceConfig::default(),
        };
        let (db, inner, report) = WalLifecycle::open(WalPaths::derive(db_path), options)?;
        let paths = inner.paths();

        // Surface skipped checkpoints prominently (issue #5807). This can only
        // be non-empty under the explicit --recover-fallback opt-in, but the
        // consequence (opening state older than the newest checkpoint) must
        // still be impossible to miss.
        let stats = &report.recovery;
        if !stats.skipped_checkpoints.is_empty() {
            eprintln!(
                "WARNING: recovery skipped {} unreadable checkpoint file(s) in {}:",
                stats.skipped_checkpoints.len(),
                paths.checkpoint_dir.display()
            );
            for skipped in &stats.skipped_checkpoints {
                eprintln!("  {}: {}", skipped.path.display(), skipped.error);
            }
            eprintln!(
                "WARNING: the database was opened from an OLDER checkpoint (LSN {}); \
                 changes committed after it may be missing. The skipped files were \
                 left on disk untouched.",
                stats.checkpoint_lsn
            );
        }

        // The engine cut a torn / corrupt WAL tail before appending (#6896).
        // Those bytes were already ignored by the recovery above, so no state
        // changes, but say so loudly.
        if let Some(repair) = &report.tail_repair {
            eprintln!(
                "WARNING: {} ended in {} invalid byte(s) (torn or corrupt entry after LSN {}); \
                 truncated to the last valid entry before appending. The discarded bytes were \
                 saved to {}.",
                paths.wal_path.display(),
                repair.discarded_bytes,
                repair.last_lsn.unwrap_or(0),
                repair
                    .forensic_path
                    .as_deref()
                    .map_or("<none>".into(), |p| p.display().to_string())
            );
        }

        // Surface torn-tail forensic files (#6901) so they are not left to
        // pile up unseen. Each checkpoint prunes them to the newest
        // `keep_checkpoints` (see `checkpoint`), so this stays bounded.
        if !report.torn_tails.is_empty() {
            eprintln!(
                "NOTE: {} torn WAL tail file(s) ({} bytes) next to {} ({}.torn-*), kept for \
                 forensics; recovery never replays them. The newest {} are kept across \
                 checkpoints; delete them once inspected.",
                report.torn_tails.len(),
                report.torn_tails.iter().map(|f| f.size).sum::<u64>(),
                paths.wal_path.display(),
                paths.wal_path.file_name().unwrap_or_default().to_string_lossy(),
                inner.keep_checkpoints()
            );
        }

        Ok((db, WalState { inner }))
    }

    /// The derived sibling paths of the `main` database.
    #[cfg(test)]
    pub fn paths(&self) -> &WalPaths {
        self.inner.paths()
    }

    /// Create a checkpoint of the current database state and truncate the WAL
    /// up to the checkpoint LSN (see [`WalLifecycle::checkpoint`]).
    ///
    /// **Fail-safe invariant (issue #5832):** the WAL is truncated only after
    /// the checkpoint is durably written. Any failure propagates and leaves
    /// the WAL untouched, so committed changes are always recoverable on the
    /// next open. Callers must surface the error loudly and exit non-zero (see
    /// `crate::util::report_save_failure`).
    pub fn checkpoint(&mut self, db: &Database) -> Result<(), StorageError> {
        let outcome = self.inner.checkpoint(db)?;
        self.report_pruning(outcome, &self.inner.paths().checkpoint_dir);
        Ok(())
    }

    /// Publish an **attached** database's current state into that file's own
    /// checkpoint archive (#6531); see [`WalLifecycle::checkpoint_attached`].
    ///
    /// Note that an attached schema's individual statements are still not
    /// WAL-logged as they execute (the `Database` carries one persistence
    /// engine, which belongs to `main`); durability for an attachment is
    /// established at each save/detach/exit checkpoint boundary.
    pub fn checkpoint_attached(
        &self,
        attached_db: &Database,
        path: &str,
        recovered_lsn: u64,
    ) -> Result<(), StorageError> {
        let outcome = self.inner.checkpoint_attached(attached_db, path, recovered_lsn)?;
        self.report_pruning(outcome, &WalPaths::derive(path).checkpoint_dir);
        Ok(())
    }

    /// Report the best-effort checkpoint and torn-tail pruning (#6023, #6901).
    ///
    /// A cleanup failure is a warning, NOT a checkpoint failure: the durable
    /// checkpoint + truncated WAL already succeeded. Success is logged via
    /// `log::debug!` (not stderr): a routine save must stay silent on stderr —
    /// an existing contract other tests rely on. A *failure* is surfaced
    /// loudly on stderr, since the CLI would otherwise discard a `log::warn!`.
    fn report_pruning(&self, outcome: CheckpointOutcome, checkpoint_dir: &Path) {
        match outcome.pruned {
            Ok(removed) if removed > 0 => {
                log::debug!(
                    "Pruned {removed} old checkpoint(s), keeping the {} most recent in {}",
                    self.inner.keep_checkpoints(),
                    checkpoint_dir.display()
                );
            }
            Ok(_) => {}
            Err(e) => {
                eprintln!(
                    "WARNING: failed to prune old checkpoints in {} (checkpoint itself succeeded): {}",
                    checkpoint_dir.display(),
                    e
                );
            }
        }
        // Torn-tail forensic files (#6901) share the same retention count and
        // best-effort policy.
        if let Err(e) = outcome.pruned_torn_tails {
            eprintln!("WARNING: failed to prune torn WAL tail files: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_derive_paths() {
        let p = WalPaths::derive("/tmp/mydata.vbsql");
        assert_eq!(p.wal_path, PathBuf::from("/tmp/mydata.wal"));
        assert_eq!(p.checkpoint_dir, PathBuf::from("/tmp/mydata-checkpoints"));
    }

    #[test]
    fn test_derive_paths_no_parent() {
        let p = WalPaths::derive("mydata.vbsql");
        assert_eq!(p.wal_path, PathBuf::from("mydata.wal"));
        assert_eq!(p.checkpoint_dir, PathBuf::from("mydata-checkpoints"));
    }

    #[test]
    fn test_derive_paths_no_extension() {
        let p = WalPaths::derive("/tmp/mydata");
        assert_eq!(p.wal_path, PathBuf::from("/tmp/mydata.wal"));
        assert_eq!(p.checkpoint_dir, PathBuf::from("/tmp/mydata-checkpoints"));
    }

    /// Regression for #6531: two database files in the same directory that
    /// differ only by extension must NOT share one WAL / checkpoint archive.
    ///
    /// Before the fix both `test.db2` and `test.db3` derived `test.wal` +
    /// `test-checkpoints/` (the WAL name came from `with_extension`, the
    /// checkpoint dir from `file_stem`), so opening both WAL-actively would
    /// have each clobbering the other's durability files. `test.db2` /
    /// `test.db3` is exactly the naming convention SQLite's own TCL corpus
    /// uses for auxiliary databases, and routing ATTACH through this
    /// derivation makes the collision directly reachable.
    #[test]
    fn test_derive_paths_distinct_extensions_do_not_collide() {
        let db2 = WalPaths::derive("/tmp/test.db2");
        let db3 = WalPaths::derive("/tmp/test.db3");

        assert_ne!(db2.wal_path, db3.wal_path, "test.db2 and test.db3 must not share a WAL file");
        assert_ne!(
            db2.checkpoint_dir, db3.checkpoint_dir,
            "test.db2 and test.db3 must not share a checkpoint archive"
        );

        // The non-canonical-extension layout keeps the FULL file name.
        assert_eq!(db2.wal_path, PathBuf::from("/tmp/test.db2.wal"));
        assert_eq!(db2.checkpoint_dir, PathBuf::from("/tmp/test.db2-checkpoints"));
        assert_eq!(db3.wal_path, PathBuf::from("/tmp/test.db3.wal"));
        assert_eq!(db3.checkpoint_dir, PathBuf::from("/tmp/test.db3-checkpoints"));
    }

    /// The canonical `.vbsql` extension keeps its historical stem-based
    /// layout (`mydata.vbsql` -> `mydata.wal` / `mydata-checkpoints/`) so
    /// databases written by earlier VibeSQL versions still find their WAL and
    /// checkpoint archive after the #6531 collision fix. Distinct `.vbsql`
    /// files never collide with each other, since their stems differ.
    #[test]
    fn test_derive_paths_canonical_extension_layout_is_unchanged() {
        let a = WalPaths::derive("/tmp/one.vbsql");
        let b = WalPaths::derive("/tmp/two.vbsql");
        assert_eq!(a.wal_path, PathBuf::from("/tmp/one.wal"));
        assert_eq!(a.checkpoint_dir, PathBuf::from("/tmp/one-checkpoints"));
        assert_ne!(a.wal_path, b.wal_path);
        assert_ne!(a.checkpoint_dir, b.checkpoint_dir);
    }

    /// Regression for #5785: the very first checkpoint on a freshly-opened
    /// WAL-backed database must succeed even when no WAL entries have been
    /// written yet (e.g. the opening statement is a no-op `DROP TABLE IF EXISTS`
    /// that produces zero WAL ops). Before the fix, the WAL header was buffered
    /// but never flushed, so the on-disk WAL was 0 bytes and `truncate_wal`
    /// failed its header read with "failed to fill whole buffer", surfacing as a
    /// leaked auto-save warning.
    #[test]
    fn test_checkpoint_on_fresh_wal_with_no_entries_succeeds() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let db_path = temp_dir.path().join("fresh.vbsql");
        let db_path_str = db_path.to_string_lossy().to_string();

        let (db, mut wal_state) = WalState::open(&db_path_str).unwrap();

        // No writes performed — this mirrors an opening no-op DDL. The checkpoint
        // must not error.
        wal_state.checkpoint(&db).expect("checkpoint on empty fresh WAL must succeed");

        // A second checkpoint (already-checkpointed / still empty) must also be a
        // clean no-op.
        wal_state.checkpoint(&db).expect("repeat checkpoint must succeed");

        // The WAL on disk must now be a valid header-bearing (or empty) file that
        // recovery can reopen without error.
        let (_db2, _stats) = WalState::open(&db_path_str).expect("reopen after checkpoint");
    }

    /// Regression for issue #5832: a checkpoint-write failure must NEVER
    /// truncate the WAL. We force `create_checkpoint` to fail by making the
    /// checkpoint directory read-only, then assert (a) `checkpoint()` returns
    /// an error and (b) the on-disk WAL bytes are unchanged, so every
    /// committed change is still recoverable on the next open.
    #[cfg(unix)]
    #[test]
    fn test_failed_checkpoint_leaves_wal_intact() {
        use std::os::unix::fs::PermissionsExt;

        use vibesql_catalog::{ColumnSchema, TableSchema};
        use vibesql_types::DataType;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let db_path = temp_dir.path().join("failsafe.vbsql");
        let db_path_str = db_path.to_string_lossy().to_string();

        let (mut db, mut wal_state) = WalState::open(&db_path_str).unwrap();

        // Write some committed DDL so the WAL has real content.
        db.create_table(TableSchema::new(
            "survivors".to_string(),
            vec![ColumnSchema::new("id".to_string(), DataType::Integer, true)],
        ))
        .unwrap();
        db.sync_persistence().unwrap();

        let paths = wal_state.paths().clone();
        let wal_before = std::fs::read(&paths.wal_path).unwrap();
        assert!(!wal_before.is_empty(), "WAL must contain the CreateTable op");

        // Inject the failure: make the checkpoint directory unwritable.
        let dir = &paths.checkpoint_dir;
        let orig_perms = std::fs::metadata(dir).unwrap().permissions();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555)).unwrap();

        // Skip when running as root (root bypasses permission checks).
        if std::fs::File::create(dir.join(".probe")).is_ok() {
            let _ = std::fs::remove_file(dir.join(".probe"));
            std::fs::set_permissions(dir, orig_perms).unwrap();
            eprintln!("skipping test_failed_checkpoint_leaves_wal_intact: running as root");
            return;
        }

        let result = wal_state.checkpoint(&db);
        assert!(result.is_err(), "checkpoint into a read-only directory must fail");

        // THE invariant: the WAL was not truncated (bytes are unchanged).
        let wal_after = std::fs::read(&paths.wal_path).unwrap();
        assert_eq!(wal_before, wal_after, "a failed checkpoint must leave the WAL byte-identical");

        // Restore permissions and prove the data is still recoverable.
        std::fs::set_permissions(dir, orig_perms).unwrap();
        drop(db);
        drop(wal_state);
        let (db2, _state2) = WalState::open(&db_path_str).expect("reopen after failed checkpoint");
        assert!(
            db2.list_tables().iter().any(|t| t == "survivors"),
            "committed DDL must be recovered from the intact WAL"
        );
    }

    /// Regression for #6801 at the CLI layer: after `WalState::checkpoint`
    /// truncates the WAL, the live engine must keep writing to the current
    /// WAL pathname. A, checkpoint, B (synced, no further checkpoint):
    /// recovering through the WAL path — while the session is still open, so
    /// no exit-time checkpoint can mask the loss — returns both.
    #[test]
    fn test_writes_after_checkpoint_reach_current_wal() {
        use vibesql_catalog::{ColumnSchema, TableSchema};
        use vibesql_storage::Row;
        use vibesql_types::{DataType, SqlValue};

        let temp_dir = tempfile::TempDir::new().unwrap();
        let db_path = temp_dir.path().join("post_checkpoint.vbsql");
        let db_path_str = db_path.to_string_lossy().to_string();

        let (mut db, mut wal_state) = WalState::open(&db_path_str).unwrap();
        db.create_table(TableSchema::new(
            "t".to_string(),
            vec![ColumnSchema::new("id".to_string(), DataType::Integer, true)],
        ))
        .unwrap();

        for i in 1..=3i64 {
            db.insert_row("t", Row::from_vec(vec![SqlValue::Integer(i)])).unwrap();
            wal_state.checkpoint(&db).unwrap();
            db.insert_row("t", Row::from_vec(vec![SqlValue::Integer(100 + i)])).unwrap();
            db.sync_persistence().unwrap();

            let paths = wal_state.paths().clone();
            let (recovered, _) = RecoveryManager::new(&paths.checkpoint_dir)
                .with_wal(&paths.wal_path)
                .recover()
                .unwrap();
            let name = recovered.list_tables().into_iter().find(|t| t.ends_with('t')).unwrap();
            let count = recovered.get_table(&name).unwrap().scan_live().count();
            assert_eq!(count as i64, 2 * i, "round {i}: every synced row must be recovered");
        }
    }

    /// Regression for #6896 at the CLI layer: a session crashes mid-append
    /// (torn WAL tail), the next session opens, writes a row and syncs it, and
    /// crashes again before any checkpoint. The third open must recover that
    /// row — before the fix it was appended behind the torn entry, where
    /// recovery stops.
    #[test]
    fn test_writes_after_torn_wal_tail_are_recovered() {
        use vibesql_catalog::{ColumnSchema, TableSchema};
        use vibesql_storage::Row;
        use vibesql_types::{DataType, SqlValue};

        let temp_dir = tempfile::TempDir::new().unwrap();
        let db_path = temp_dir.path().join("torn.vbsql");
        let db_path_str = db_path.to_string_lossy().to_string();
        let ids = |db: &Database| -> Vec<i64> {
            let name = db.list_tables().into_iter().find(|t| t.ends_with('t')).unwrap();
            let mut v: Vec<i64> = db
                .get_table(&name)
                .unwrap()
                .scan_live()
                .map(|(_, r)| match &r.values[0] {
                    SqlValue::Integer(i) => *i,
                    other => panic!("unexpected value {other:?}"),
                })
                .collect();
            v.sort();
            v
        };

        // Session 1: rows 1 and 2 synced, no checkpoint; then a torn tail.
        let wal_path = {
            let (mut db, wal_state) = WalState::open(&db_path_str).unwrap();
            db.create_table(TableSchema::new(
                "t".to_string(),
                vec![ColumnSchema::new("id".to_string(), DataType::Integer, true)],
            ))
            .unwrap();
            db.insert_row("t", Row::from_vec(vec![SqlValue::Integer(1)])).unwrap();
            db.insert_row("t", Row::from_vec(vec![SqlValue::Integer(2)])).unwrap();
            db.sync_persistence().unwrap();
            wal_state.paths().wal_path.clone()
        };
        let len = std::fs::metadata(&wal_path).unwrap().len();
        std::fs::OpenOptions::new().write(true).open(&wal_path).unwrap().set_len(len - 1).unwrap();

        // Session 2: recovery sees row 1 only; row 3 is synced, no checkpoint.
        {
            let (mut db, _wal_state) = WalState::open(&db_path_str).unwrap();
            assert_eq!(ids(&db), vec![1]);
            db.insert_row("t", Row::from_vec(vec![SqlValue::Integer(3)])).unwrap();
            db.sync_persistence().unwrap();
        }

        // Session 3: the row acknowledged in session 2 is recovered.
        let (db, _wal_state) = WalState::open(&db_path_str).unwrap();
        assert_eq!(ids(&db), vec![1, 3]);
        let torn: Vec<_> = std::fs::read_dir(temp_dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("torn.wal.torn-"))
            .collect();
        assert_eq!(torn.len(), 1, "the discarded tail is preserved for forensics");
    }

    /// #6901: torn-tail forensic files are pruned to `keep_checkpoints` at each
    /// checkpoint, newest kept.
    #[test]
    fn test_checkpoint_prunes_torn_wal_tail_files() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let db_path = temp_dir.path().join("prune.vbsql");
        let db_path_str = db_path.to_string_lossy().to_string();
        let wal_path = WalPaths::derive(&db_path_str).wal_path;
        for name in ["prune.wal.torn-1", "prune.wal.torn-1.1", "prune.wal.torn-5"] {
            std::fs::write(temp_dir.path().join(name), b"junk").unwrap();
        }

        let (db, mut wal_state) = WalState::open_with_base(&db_path_str, None, false, 2).unwrap();
        assert_eq!(list_torn_wal_tails(&wal_path).unwrap().len(), 3, "open only reports");
        wal_state.checkpoint(&db).unwrap();
        let left: Vec<_> =
            list_torn_wal_tails(&wal_path).unwrap().into_iter().map(|f| (f.lsn, f.seq)).collect();
        assert_eq!(left, vec![(1, 1), (5, 0)]);
    }

    /// Attaching the very file `main` uses must not rename `main`'s live WAL
    /// out from under its engine (#6801 writer-ownership audit).
    #[test]
    fn test_checkpoint_attached_never_replaces_live_main_wal() {
        use vibesql_catalog::{ColumnSchema, TableSchema};
        use vibesql_types::DataType;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let db_path = temp_dir.path().join("self_attach.vbsql");
        let db_path_str = db_path.to_string_lossy().to_string();

        let (mut db, wal_state) = WalState::open(&db_path_str).unwrap();
        db.create_table(TableSchema::new(
            "t".to_string(),
            vec![ColumnSchema::new("id".to_string(), DataType::Integer, true)],
        ))
        .unwrap();
        db.sync_persistence().unwrap();
        let wal_before = std::fs::read(&wal_state.paths().wal_path).unwrap();

        wal_state.checkpoint_attached(&Database::new(), &db_path_str, 0).unwrap();
        assert_eq!(
            std::fs::read(&wal_state.paths().wal_path).unwrap(),
            wal_before,
            "main's live WAL must not be truncated through the attachment path"
        );
        assert!(same_file(&wal_state.paths().wal_path, &WalPaths::derive(&db_path_str).wal_path));
    }

    /// The per-statement checkpoint must not fsync the WAL: the fsynced
    /// checkpoint covers every flushed entry (#6774 review). Two fsyncs per
    /// statement remain (checkpoint temp file + checkpoint directory); those
    /// are counted by the storage crate's
    /// `test_checkpoint_fsync_count_per_statement`.
    #[test]
    fn test_checkpoint_does_not_fsync_the_wal() {
        use vibesql_catalog::{ColumnSchema, TableSchema};
        use vibesql_storage::Row;
        use vibesql_types::{DataType, SqlValue};

        let temp_dir = tempfile::TempDir::new().unwrap();
        let db_path = temp_dir.path().join("fsync_count.vbsql");
        let db_path_str = db_path.to_string_lossy().to_string();
        let (mut db, mut wal_state) = WalState::open(&db_path_str).unwrap();
        db.create_table(TableSchema::new(
            "t".to_string(),
            vec![ColumnSchema::new("id".to_string(), DataType::Integer, true)],
        ))
        .unwrap();

        let wal_syncs = db.persistence_stats().unwrap().durable_syncs;
        for i in 1..=3 {
            db.insert_row("t", Row::from_vec(vec![SqlValue::Integer(i)])).unwrap();
            wal_state.checkpoint(&db).unwrap();
        }
        assert_eq!(db.persistence_stats().unwrap().durable_syncs, wal_syncs);

        drop(db);
        drop(wal_state);
        let (db2, _) = WalState::open(&db_path_str).unwrap();
        let name = db2.list_tables().into_iter().find(|t| t.ends_with('t')).unwrap();
        assert_eq!(db2.get_table(&name).unwrap().scan_live().count(), 3);
    }
}
