// ============================================================================
// WAL Lifecycle: open/recover, checkpoint, truncate, prune
// ============================================================================
//
// The one implementation of the file-backed WAL lifecycle shared by the CLI
// (`vibesql-cli/src/executor/wal.rs`) and the durable standalone server
// (`vibesql-server/src/persistence.rs`, #6773).
//
// ## File layout
//
// For a database file `mydata.vbsql` the lifecycle derives two sibling paths
// from the file stem (see [`WalPaths::derive`]):
//
// ```text
// mydata.vbsql          — binary snapshot (legacy recovery base, #5807)
// mydata.wal            — active write-ahead log
// mydata-checkpoints/   — checkpoint archive directory (checkpoint_*.vchk)
// ```
//
// ## Lifecycle
//
// 1. [`WalLifecycle::open`] recovers the newest checkpoint, replays the WAL written after it, and
//    attaches a live [`PersistenceEngine`] whose LSNs resume past everything recovery saw (#5766).
//    The engine repairs a torn WAL tail before appending (#6896). Before the engine is handed out,
//    every transaction the WAL left open (a crash or exit mid-transaction) is closed with an
//    fsynced `TxnRollback`, so it cannot capture the entries appended after it (#6921).
// 2. Writes emit WAL entries through the engine; callers choose their own durability barriers
//    (`Database::sync_persistence` / `flush_persistence`).
// 3. [`WalLifecycle::checkpoint`] publishes an fsynced checkpoint at the engine's current LSN,
//    truncates the WAL through the live engine (which redirects its writer to the replacement file,
//    #6801), then prunes old checkpoints.
//
// Reporting is left to callers: the CLI prints to stderr (it installs no `log`
// backend), the server logs through `tracing`. This module therefore returns
// what it found ([`WalOpenReport`], [`CheckpointOutcome`]) instead of printing.
//
// ## Concurrency contract
//
// [`WalLifecycle::checkpoint`] assumes **no WAL entry is emitted while it
// runs**: the checkpoint LSN is read from the engine and the snapshot is
// serialized from `&Database`, and the two only describe the same state if no
// mutation lands in between. A single-threaded caller (the CLI) satisfies this
// trivially; a multi-threaded caller must hold its exclusive database lock
// across the call and must not checkpoint while an explicit transaction is
// open (the snapshot would capture uncommitted rows).

use std::path::{Path, PathBuf};

use super::{
    entry::Lsn, list_torn_wal_tails, prune_torn_wal_tails, recovery::RecoveryStats,
    truncate::WalTailRepair, truncate_wal, CheckpointWriter, PersistenceConfig, PersistenceEngine,
    RecoveryConfig, RecoveryManager, TornTailFile, WalOp, DEFAULT_KEEP_CHECKPOINTS,
};
use crate::{Database, StorageError};

/// The canonical VibeSQL database-file extension.
///
/// Paths carrying it keep the historical *stem*-based sibling layout so every
/// database written by an earlier VibeSQL still finds its WAL and checkpoint
/// archive after the #6531 collision fix.
pub const CANONICAL_DB_EXTENSION: &str = "vbsql";

/// Sibling paths derived from a database file path for WAL-active mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalPaths {
    /// Active write-ahead log file (`<base>.wal`, see [`WalPaths::derive`]
    /// for how `<base>` is derived).
    pub wal_path: PathBuf,
    /// Checkpoint archive directory (`<base>-checkpoints/`).
    pub checkpoint_dir: PathBuf,
}

impl WalPaths {
    /// Derive WAL sibling paths from a database file path.
    ///
    /// `mydata.vbsql` -> `{ wal: mydata.wal, checkpoints: mydata-checkpoints/ }`
    ///
    /// **Collision safety (#6531).** Only the canonical
    /// [`CANONICAL_DB_EXTENSION`] is stripped; every other path keeps its
    /// **full file name** as the sibling base, so two databases differing
    /// only by extension never share one WAL or checkpoint archive:
    ///
    /// ```text
    /// mydata.vbsql -> mydata.wal        mydata-checkpoints/
    /// mydata       -> mydata.wal        mydata-checkpoints/
    /// test.db2     -> test.db2.wal      test.db2-checkpoints/
    /// test.db3     -> test.db3.wal      test.db3-checkpoints/
    /// ```
    pub fn derive(db_path: impl AsRef<Path>) -> Self {
        let path = db_path.as_ref();

        // Sibling base name: the stem for the canonical `.vbsql` extension
        // (backward compatibility), the full file name otherwise.
        let is_canonical =
            path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case(CANONICAL_DB_EXTENSION));
        let base = if is_canonical { path.file_stem() } else { path.file_name() }
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();

        let wal_name = format!("{base}.wal");
        let checkpoint_name = format!("{base}-checkpoints");
        match path.parent().filter(|p| !p.as_os_str().is_empty()) {
            Some(parent) => WalPaths {
                wal_path: parent.join(wal_name),
                checkpoint_dir: parent.join(checkpoint_name),
            },
            None => WalPaths {
                wal_path: PathBuf::from(wal_name),
                checkpoint_dir: PathBuf::from(checkpoint_name),
            },
        }
    }

    /// True when the checkpoint archive directory contains at least one
    /// `.vchk` file.
    ///
    /// Used to detect a legacy snapshot-only database (issue #5807): a
    /// `.vbsql` file written before WAL mode has no checkpoint archive, and
    /// its snapshot must be loaded as the recovery base instead of being
    /// silently ignored.
    pub fn has_checkpoint_files(&self) -> bool {
        self.try_has_checkpoint_files().unwrap_or(false)
    }

    /// Probe for an archive without treating an unreadable directory as empty.
    pub fn try_has_checkpoint_files(&self) -> std::io::Result<bool> {
        let entries = match std::fs::read_dir(&self.checkpoint_dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        for entry in entries {
            if entry?.path().extension().is_some_and(|ext| ext == "vchk") {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Options for [`WalLifecycle::open`].
#[derive(Debug)]
pub struct WalOpenOptions {
    /// Pre-loaded snapshot used as the recovery base **only when no checkpoint
    /// files exist** (legacy snapshot-only databases, #5807).
    pub base: Option<Database>,
    /// Explicit opt-in to recover from an older checkpoint when the newest
    /// one is unreadable. Off (the default), an unreadable checkpoint is a
    /// hard open error; skipped checkpoints are listed in
    /// [`WalOpenReport::recovery`].
    pub recover_fallback: bool,
    /// Number of checkpoint files to retain after each successful
    /// checkpoint (#6023). Clamped to a minimum of 1 so the newest
    /// checkpoint always survives pruning.
    pub keep_checkpoints: usize,
    /// Configuration of the live persistence engine (durability mode and
    /// batching thresholds).
    pub persistence: PersistenceConfig,
}

impl Default for WalOpenOptions {
    fn default() -> Self {
        Self {
            base: None,
            recover_fallback: false,
            keep_checkpoints: DEFAULT_KEEP_CHECKPOINTS,
            persistence: PersistenceConfig::default(),
        }
    }
}

/// What [`WalLifecycle::open`] found while recovering, for the caller to
/// report through its own channel.
#[derive(Debug, Clone)]
pub struct WalOpenReport {
    /// Recovery statistics. `recovery.skipped_checkpoints` is non-empty only
    /// under [`WalOpenOptions::recover_fallback`]; a caller must surface it
    /// loudly, since the database was then opened from an older checkpoint.
    pub recovery: RecoveryStats,
    /// The torn / corrupt WAL tail the engine cut before appending (#6896),
    /// if any. Those bytes were already ignored by recovery.
    pub tail_repair: Option<WalTailRepair>,
    /// Torn-tail forensic files (`<wal>.torn-<lsn>[.N]`, #6901) present at
    /// open. Recovery never replays them; each checkpoint prunes them to
    /// `keep_checkpoints`. A caller should surface them so they are seen.
    pub torn_tails: Vec<TornTailFile>,
}

/// Result of a successful checkpoint.
#[derive(Debug)]
pub struct CheckpointOutcome {
    /// LSN the checkpoint covers (every WAL entry `<=` this is captured).
    pub lsn: Lsn,
    /// Number of old checkpoints pruned, or the pruning error. Pruning is
    /// best-effort and runs only after the checkpoint and WAL truncation
    /// succeeded, so an error here never means the checkpoint failed —
    /// but the caller should surface it, since the archive is then growing.
    pub pruned: Result<usize, StorageError>,
    /// Number of torn-tail forensic files pruned (#6901), or the pruning
    /// error. Same best-effort policy and retention count as `pruned`.
    pub pruned_torn_tails: Result<usize, StorageError>,
}

/// The live WAL lifecycle of one file-backed database: its sibling paths and
/// checkpoint writer. The [`PersistenceEngine`] itself lives on the
/// [`Database`] (installed via [`Database::enable_persistence`]).
pub struct WalLifecycle {
    paths: WalPaths,
    checkpoint_writer: CheckpointWriter,
    keep_checkpoints: usize,
}

impl std::fmt::Debug for WalLifecycle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WalLifecycle")
            .field("paths", &self.paths)
            .field("keep_checkpoints", &self.keep_checkpoints)
            .finish_non_exhaustive()
    }
}

impl WalLifecycle {
    /// Recover a database from `paths.checkpoint_dir` + `paths.wal_path`, then
    /// attach a live [`PersistenceEngine`] so subsequent writes are logged.
    ///
    /// Returns the recovered, persistence-enabled database, the lifecycle the
    /// caller keeps for checkpoints, and a report of what recovery found.
    /// Any failure (unreadable newest checkpoint without the fallback opt-in,
    /// forward format version, I/O error) is returned; no database is opened.
    pub fn open(
        paths: WalPaths,
        options: WalOpenOptions,
    ) -> Result<(Database, WalLifecycle, WalOpenReport), StorageError> {
        // Step 1: recover from the last checkpoint + replay post-checkpoint WAL.
        let config = RecoveryConfig {
            allow_checkpoint_fallback: options.recover_fallback,
            ..RecoveryConfig::default()
        };
        let manager =
            RecoveryManager::with_config(&paths.checkpoint_dir, config).with_wal(&paths.wal_path);
        let (mut db, stats) = manager.recover_with_base(options.base)?;

        // Step 2: attach the live persistence engine so new ops hit the WAL.
        //
        // Resume LSN numbering *past* everything recovery saw (`last_lsn`
        // covers the loaded checkpoint and every WAL entry). Each checkpoint
        // is stamped from `persistence_next_lsn` and recovery selects the
        // checkpoint with the highest LSN, so restarting LSNs at 1 on every
        // open would let a later checkpoint carry a *lower* LSN than an
        // earlier one and resurrect stale state (#5766).
        let resume_lsn = stats.last_lsn.saturating_add(1);
        let engine = PersistenceEngine::open_with_start_lsn(
            &paths.wal_path,
            options.persistence,
            resume_lsn,
        )?;
        let tail_repair = engine.tail_repair().cloned();

        // Step 3: close every transaction the WAL left open (#6921) before
        // anything else can be appended. See `close_unterminated_txns`.
        close_unterminated_txns(&engine, &stats.unterminated_txns)?;
        db.enable_persistence(engine);

        let checkpoint_writer = CheckpointWriter::new(&paths.checkpoint_dir)?;

        // Clamp to a minimum of 1: `keep_checkpoints = 0` would otherwise
        // prune every checkpoint (including the newest) after a save, leaving
        // nothing for recovery to load (#5807/#5850).
        let keep_checkpoints = options.keep_checkpoints.max(1);

        let torn_tails = list_torn_wal_tails(&paths.wal_path).unwrap_or_default();

        Ok((
            db,
            WalLifecycle { paths, checkpoint_writer, keep_checkpoints },
            WalOpenReport { recovery: stats, tail_repair, torn_tails },
        ))
    }

    /// The derived sibling paths of this database.
    pub fn paths(&self) -> &WalPaths {
        &self.paths
    }

    /// Number of checkpoints retained after each successful checkpoint.
    pub fn keep_checkpoints(&self) -> usize {
        self.keep_checkpoints
    }

    /// Create a checkpoint of the current database state and truncate the WAL
    /// up to the checkpoint LSN. See the module-level concurrency contract.
    ///
    ///   1. Writes and flushes any pending WAL entries to the OS (no fsync — the fsynced checkpoint
    ///      covers them, and the WAL is fsynced only if the checkpoint fails).
    ///   2. Serializes the in-memory database.
    ///   3. Writes an fsynced checkpoint at the engine's current LSN.
    ///   4. Truncates the WAL up to that LSN through the live engine, which redirects its writer to
    ///      the replacement WAL (#6801).
    ///   5. Prunes old checkpoints, keeping the `keep_checkpoints` most recent (#6023). A pruning
    ///      failure is reported in [`CheckpointOutcome::pruned`], never as a checkpoint failure.
    ///      Torn-tail forensic files (#6901) are pruned to the same count, same policy.
    ///
    /// **Fail-safe invariant (#5832):** the WAL is truncated in step 4 only
    /// after steps 1–3 all succeed. Any earlier failure propagates and leaves
    /// the WAL untouched (and fsynced), so committed changes stay recoverable.
    pub fn checkpoint(&mut self, db: &Database) -> Result<CheckpointOutcome, StorageError> {
        // 1. Push everything already emitted into the WAL file (flush, no fsync). Skipping the WAL
        //    fsync saves one fsync per checkpoint (#6774 review).
        db.flush_persistence()?;

        // 2. Every entry with LSN < next_lsn is captured by this snapshot.
        let checkpoint_lsn = db.persistence_next_lsn().unwrap_or(1).saturating_sub(1);

        // 3. Serialize and publish the checkpoint. If that fails, the WAL is the only durable copy
        //    of those entries, so fsync it before reporting the error.
        let published = db.to_uncompressed_bytes().and_then(|data| {
            let num_tables = db.list_tables().len() as u32;
            self.checkpoint_writer.create_checkpoint(checkpoint_lsn, &data, num_tables)
        });
        if let Err(e) = published {
            if let Err(sync_err) = db.sync_persistence() {
                return Err(StorageError::IoError(format!(
                    "{e}; additionally, syncing the WAL after the failed checkpoint failed: \
                     {sync_err}"
                )));
            }
            return Err(e);
        }

        // 4. Truncate the WAL up to (and including) the checkpoint LSN, with a zero safety buffer:
        //    the checkpoint fully captures state at this LSN. The live engine owns the WAL, so the
        //    truncation runs on its writer thread, which reopens the replacement file (#6801).
        if db.persistence_enabled() {
            db.truncate_persistence_wal(checkpoint_lsn, Some(0))?;
        } else if self.paths.wal_path.exists() {
            truncate_wal(&self.paths.wal_path, checkpoint_lsn, Some(0))?;
        }

        // 5. Prune old checkpoints (#6023), only after the new checkpoint is durable AND the WAL is
        //    truncated, so pruning never removes a checkpoint the WAL still depends on. Torn-tail
        //    forensic files (#6901) share the same retention count.
        let pruned = self.checkpoint_writer.cleanup_old_checkpoints(self.keep_checkpoints);
        let pruned_torn_tails = prune_torn_wal_tails(&self.paths.wal_path, self.keep_checkpoints);

        Ok(CheckpointOutcome { lsn: checkpoint_lsn, pruned, pruned_torn_tails })
    }

    /// Publish an **attached** database's current state into that file's own
    /// checkpoint archive (#6531).
    ///
    /// `attached_db` is the standalone database the attached file represents;
    /// `recovered_lsn` is the highest LSN observed when it was loaded (0 when
    /// nothing was recovered). The checkpoint is stamped one past the highest
    /// of `recovered_lsn` and the newest checkpoint in the archive, so it
    /// always wins recovery's newest-checkpoint selection (#5766).
    ///
    /// The attachment's WAL is truncated only after the checkpoint is durably
    /// written (#5832), and never when it is this lifecycle's own live WAL
    /// (renaming it would strand the live writer, #6801).
    pub fn checkpoint_attached(
        &self,
        attached_db: &Database,
        path: impl AsRef<Path>,
        recovered_lsn: u64,
    ) -> Result<CheckpointOutcome, StorageError> {
        let paths = WalPaths::derive(path);
        let mut writer = CheckpointWriter::new(&paths.checkpoint_dir)?;

        let latest_lsn = writer.latest_checkpoint()?.map(|info| info.lsn).unwrap_or(0);
        let checkpoint_lsn = recovered_lsn.max(latest_lsn).saturating_add(1);

        let data = attached_db.to_uncompressed_bytes()?;
        let num_tables = attached_db.list_tables().len() as u32;
        writer.create_checkpoint(checkpoint_lsn, &data, num_tables)?;

        // Truncate only a WAL that actually has a header to read: a 0-byte
        // WAL would fail the header read (#5785). Skipping truncation is
        // always safe — it only reclaims space.
        let owned_by_live_engine = same_file(&paths.wal_path, &self.paths.wal_path);
        if !owned_by_live_engine
            && std::fs::metadata(&paths.wal_path).map(|m| m.len() > 0).unwrap_or(false)
        {
            truncate_wal(&paths.wal_path, checkpoint_lsn, Some(0))?;
        }

        let pruned = writer.cleanup_old_checkpoints(self.keep_checkpoints);
        Ok(CheckpointOutcome { lsn: checkpoint_lsn, pruned, pruned_torn_tails: Ok(0) })
    }
}

/// Append a `TxnRollback` for each transaction recovery found open (a
/// `TxnBegin` with no `TxnCommit` / `TxnRollback` after it, left by a process
/// that crashed or exited mid-transaction), then fsync, before the engine is
/// handed out (#6921).
///
/// Recovery scopes a transaction by its position in the WAL, and DML/DDL
/// entries carry no transaction id, so a dangling `TxnBegin` would otherwise
/// stay "current" for the rest of the file: every autocommit entry this
/// process appends would be buffered into the dead transaction and discarded
/// by the next recovery, losing acknowledged writes after a second crash.
/// The marker records what recovery already decided (those ops were
/// discarded), so replaying the WAL later yields the same state, and every
/// entry after it is attributed correctly. Each id gets its own marker, so
/// several orphans (one per crashed process) are all closed; savepoint and
/// statement-savepoint marks die with their transaction.
///
/// The markers are fsynced before the engine is handed out. Any later sync
/// would cover them too (the WAL is one append-only file), but syncing here
/// means they never depend on the caller's durability mode or on page-cache
/// write ordering. Any failure fails the open. When nothing was left open
/// this does nothing, so opening a clean WAL never writes to it.
fn close_unterminated_txns(
    engine: &PersistenceEngine,
    unterminated: &[u64],
) -> Result<(), StorageError> {
    if unterminated.is_empty() {
        return Ok(());
    }
    for &txn_id in unterminated {
        engine.send(WalOp::TxnRollback { txn_id })?;
    }
    engine.sync()
}

/// True when `a` and `b` name the same file (comparing canonical paths when
/// both exist, the literal paths otherwise).
pub fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use vibesql_catalog::{ColumnSchema, TableSchema};
    use vibesql_types::{DataType, SqlValue};

    use super::*;
    use crate::{
        wal::{ReadResult, WalReader},
        Row,
    };

    fn open(path: &Path) -> (Database, WalLifecycle, WalOpenReport) {
        WalLifecycle::open(WalPaths::derive(path), WalOpenOptions::default()).unwrap()
    }

    fn ids(db: &Database) -> Vec<i64> {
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
    }

    #[test]
    fn derive_paths_layout() {
        let p = WalPaths::derive("/tmp/mydata.vbsql");
        assert_eq!(p.wal_path, PathBuf::from("/tmp/mydata.wal"));
        assert_eq!(p.checkpoint_dir, PathBuf::from("/tmp/mydata-checkpoints"));
        let p = WalPaths::derive("test.db2");
        assert_eq!(p.wal_path, PathBuf::from("test.db2.wal"));
        assert_eq!(p.checkpoint_dir, PathBuf::from("test.db2-checkpoints"));
    }

    /// #6901: torn-tail forensic files are reported at open and pruned to
    /// `keep_checkpoints` (newest kept) at each checkpoint, for every caller
    /// of the shared lifecycle (CLI and durable server alike).
    #[test]
    fn torn_tail_files_reported_on_open_and_pruned_on_checkpoint() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("prune.vbsql");
        for name in ["prune.wal.torn-1", "prune.wal.torn-1.1", "prune.wal.torn-5"] {
            std::fs::write(dir.path().join(name), b"junk").unwrap();
        }
        let options = WalOpenOptions { keep_checkpoints: 2, ..WalOpenOptions::default() };
        let (db, mut lifecycle, report) =
            WalLifecycle::open(WalPaths::derive(&path), options).unwrap();
        assert_eq!(report.torn_tails.len(), 3, "open only reports");
        let outcome = lifecycle.checkpoint(&db).unwrap();
        assert_eq!(outcome.pruned_torn_tails.unwrap(), 1);
        let left: Vec<_> = list_torn_wal_tails(&lifecycle.paths().wal_path)
            .unwrap()
            .into_iter()
            .map(|f| (f.lsn, f.seq))
            .collect();
        assert_eq!(left, vec![(1, 1), (5, 0)]);
    }

    fn create_t(db: &mut Database) {
        db.create_table(TableSchema::new(
            "t".to_string(),
            vec![ColumnSchema::new("id".to_string(), DataType::Integer, true)],
        ))
        .unwrap();
    }

    fn insert(db: &mut Database, id: i64) {
        db.insert_row("t", Row::from_vec(vec![SqlValue::Integer(id)])).unwrap();
    }

    /// Every WAL entry still in the file, in order.
    fn wal_ops(path: &Path) -> Vec<WalOp> {
        let file = std::fs::File::open(&WalPaths::derive(path).wal_path).unwrap();
        let mut reader = WalReader::open(std::io::BufReader::new(file)).unwrap();
        let mut ops = Vec::new();
        while let ReadResult::Entry(entry) = reader.read_entry().unwrap() {
            ops.push(entry.op);
        }
        ops
    }

    /// Regression for #6921: a transaction left open by a crash must not
    /// swallow the autocommit writes a later process appends to the same WAL.
    /// Before the fix recovery kept the dangling `TxnBegin` "current" to the
    /// end of the file, so the acknowledged insert of 2 was discarded.
    #[test]
    fn orphaned_transaction_does_not_capture_later_autocommit_writes() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("orphan.vbsql");

        // Process 1: committed row 1, then BEGIN; INSERT 100; crash.
        {
            let (mut db, _lifecycle, _) = open(&path);
            create_t(&mut db);
            insert(&mut db, 1);
            db.begin_transaction().unwrap();
            insert(&mut db, 100);
            db.sync_persistence().unwrap();
        }

        // Process 2: recovery discards 100; an acknowledged autocommit write
        // of 2 is synced; crash again before any checkpoint.
        {
            let (mut db, _lifecycle, report) = open(&path);
            assert_eq!(ids(&db), vec![1]);
            assert_eq!(report.recovery.unterminated_txns.len(), 1);
            insert(&mut db, 2);
            db.sync_persistence().unwrap();
        }

        // Process 3: the acknowledged write survives.
        let (db, _lifecycle, report) = open(&path);
        assert_eq!(ids(&db), vec![1, 2], "acknowledged autocommit write lost");
        assert!(report.recovery.unterminated_txns.is_empty(), "the orphan was closed in the WAL");
        drop(db);

        // The orphan was closed exactly once, right after the second open.
        let ops = wal_ops(&path);
        let rollbacks: Vec<_> =
            ops.iter().filter(|op| matches!(op, WalOp::TxnRollback { .. })).collect();
        assert_eq!(rollbacks.len(), 1, "{ops:?}");
    }

    /// Several orphaned transactions, each opened by a different crashed
    /// process (one with a named savepoint and a statement savepoint still
    /// armed), are all closed; writes after each reopen survive.
    #[test]
    fn multiple_orphaned_transactions_with_savepoints_are_all_closed() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("orphans.vbsql");
        {
            let (mut db, _lifecycle, _) = open(&path);
            create_t(&mut db);
            insert(&mut db, 1);
            db.begin_transaction().unwrap();
            db.create_savepoint("s1".to_string()).unwrap();
            assert!(db.arm_statement_savepoint());
            insert(&mut db, 100);
            db.sync_persistence().unwrap();
        }
        {
            let (mut db, _lifecycle, _) = open(&path);
            insert(&mut db, 2);
            db.begin_transaction().unwrap();
            insert(&mut db, 200);
            db.sync_persistence().unwrap();
        }
        {
            let (mut db, _lifecycle, report) = open(&path);
            assert_eq!(ids(&db), vec![1, 2]);
            assert_eq!(report.recovery.unterminated_txns.len(), 1);
            insert(&mut db, 3);
            // A committed transaction after the orphans still replays.
            db.begin_transaction().unwrap();
            insert(&mut db, 4);
            db.commit_transaction().unwrap();
            insert(&mut db, 5);
            db.sync_persistence().unwrap();
        }
        let (db, _lifecycle, report) = open(&path);
        assert_eq!(ids(&db), vec![1, 2, 3, 4, 5]);
        assert!(report.recovery.unterminated_txns.is_empty());
    }

    /// A WAL already in the bad state on disk — written by a binary without
    /// the #6921 fix, which appended autocommit ops after a dangling
    /// `TxnBegin` — cannot be repaired: those ops carry no transaction id, so
    /// they are indistinguishable from the dead transaction's own
    /// uncommitted ops and are discarded with it. Opening it closes the
    /// orphan, so everything written from then on is safe.
    #[test]
    fn legacy_wal_with_ops_after_dangling_begin_is_closed_on_open() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("legacy.vbsql");
        let paths = WalPaths::derive(&path);
        {
            let (mut db, _lifecycle, _) = open(&path);
            create_t(&mut db);
            insert(&mut db, 1);
            db.begin_transaction().unwrap();
            insert(&mut db, 100);
            db.sync_persistence().unwrap();
        }
        // The pre-fix open: recover, then append without closing the orphan.
        {
            let (mut db, stats) = RecoveryManager::new(&paths.checkpoint_dir)
                .with_wal(&paths.wal_path)
                .recover()
                .unwrap();
            let engine = PersistenceEngine::open_with_start_lsn(
                &paths.wal_path,
                PersistenceConfig::default(),
                stats.last_lsn + 1,
            )
            .unwrap();
            db.enable_persistence(engine);
            insert(&mut db, 2);
            db.sync_persistence().unwrap();
        }
        {
            let (mut db, _lifecycle, report) = open(&path);
            assert_eq!(ids(&db), vec![1], "documented limitation: 2 is unrecoverable");
            assert_eq!(report.recovery.unterminated_txns.len(), 1);
            insert(&mut db, 3);
            db.sync_persistence().unwrap();
        }
        let (db, _lifecycle, _) = open(&path);
        assert_eq!(ids(&db), vec![1, 3]);
    }

    /// Checkpoint, more writes, crash (no final checkpoint), reopen: every
    /// synced write is recovered and the LSNs keep advancing across opens.
    #[test]
    fn checkpoint_then_writes_then_crash_recovers_everything() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("db.vbsql");

        let first_lsn = {
            let (mut db, mut lifecycle, report) = open(&path);
            assert_eq!(report.recovery.last_lsn, 0);
            db.create_table(TableSchema::new(
                "t".to_string(),
                vec![ColumnSchema::new("id".to_string(), DataType::Integer, true)],
            ))
            .unwrap();
            db.insert_row("t", Row::from_vec(vec![SqlValue::Integer(1)])).unwrap();
            let outcome = lifecycle.checkpoint(&db).unwrap();
            assert!(outcome.lsn > 0);
            assert!(outcome.pruned.is_ok());
            db.insert_row("t", Row::from_vec(vec![SqlValue::Integer(2)])).unwrap();
            db.sync_persistence().unwrap();
            outcome.lsn
        };

        let (mut db, mut lifecycle, report) = open(&path);
        assert_eq!(ids(&db), vec![1, 2]);
        assert!(report.recovery.last_lsn > first_lsn, "LSNs must not reset across opens");
        db.insert_row("t", Row::from_vec(vec![SqlValue::Integer(3)])).unwrap();
        let second = lifecycle.checkpoint(&db).unwrap();
        assert!(second.lsn > report.recovery.last_lsn);
        drop(db);

        let (db, _lifecycle, _) = open(&path);
        assert_eq!(ids(&db), vec![1, 2, 3]);
    }
}
