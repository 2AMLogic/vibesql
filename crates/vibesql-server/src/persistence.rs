//! Durable single-node (standalone) storage for `vibesql-server` (#6773).
//!
//! With `[storage] data_dir` set, every database the server serves is
//! file-backed with a write-ahead log. The on-disk layout and the
//! open/recover/checkpoint/truncate lifecycle are the storage crate's shared
//! [`WalLifecycle`] — the exact implementation the `vibesql` CLI uses — so a
//! stopped server's `<data_dir>/<name>.vbsql` opens in the CLI and vice versa:
//!
//! ```text
//! <data_dir>/<name>.lock          exclusive owner lock (one process per database)
//! <data_dir>/<name>.wal           active write-ahead log
//! <data_dir>/<name>-checkpoints/  checkpoint archive (checkpoint_*.vchk)
//! ```
//!
//! # Durability contract
//!
//! A write is acknowledged only after a **durability barrier** covering its
//! WAL entries has succeeded ([`durability_barrier`]): an `fsync`
//! (`sync_data`) in `durable` mode, a write to the OS (no fsync) in `lazy`
//! mode. The barrier runs after every statement that may write and is not
//! inside an explicit transaction (autocommit statements, `COMMIT`, the
//! outermost `RELEASE`). If the barrier fails, the client gets an error
//! instead of a success — the change is applied in memory but its durability
//! is unknown. Because every acknowledged write already passed its barrier,
//! checkpoints only bound recovery time and WAL size; they are not what makes
//! a write durable.
//!
//! # Concurrency
//!
//! Each database is a [`SharedDatabase`] (`tokio::sync::RwLock<Database>`).
//! Every mutation holds the write lock while it applies its change and emits
//! its WAL entries, so WAL order equals apply order. The barrier runs *after*
//! the lock is released: it is enqueued on the WAL writer thread behind the
//! entries it must cover, so it is still ordered after them, and concurrent
//! writers share fsyncs instead of serializing on them.
//!
//! A checkpoint takes the **write lock** for its whole duration, so no
//! statement can apply (or emit WAL) between reading the checkpoint LSN and
//! serializing the snapshot, and it is deferred while an explicit
//! transaction is open (the snapshot would otherwise capture uncommitted
//! rows). A failed checkpoint leaves the WAL intact (and fsynced).
//!
//! # Shutdown
//!
//! On SIGTERM/SIGINT the server stops accepting connections, gives in-flight
//! HTTP requests a grace period, then [`PersistentStore::shutdown`] takes each
//! database's write lock (waiting for in-flight statements), rolls back a
//! transaction still open (never committed, so never acknowledged), writes a
//! final checkpoint, and keeps the lock until the process exits.
//!
//! # One transaction per database
//!
//! The storage layer has a single transaction context per database (#6910).
//! In durable mode an autocommit write never joins another session's open
//! transaction: it waits for it, then is refused
//! ([`write_outside_foreign_transaction`]). HTTP sessions reject transaction
//! control, and a session dropped with its transaction open rolls it back.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use anyhow::{anyhow, Context, Result};
use tracing::{error, info, warn};
use vibesql_executor::SharedDatabase;
use vibesql_storage::{
    wal::{
        DurabilityMode, PersistenceConfig, PersistenceEngine, WalLifecycle, WalOpenOptions,
        WalPaths, DEFAULT_FLUSH_COUNT, DEFAULT_FLUSH_INTERVAL_MS,
    },
    Database, DatabaseLock, StorageError,
};

use crate::config::StorageConfig;

/// SQLSTATE `58030` (`io_error`): a write was applied but its WAL
/// durability barrier failed.
pub const SQLSTATE_IO_ERROR: &str = "58030";

/// SQLSTATE `55006` (`object_in_use`): an autocommit write was refused
/// because another session's explicit transaction stayed open.
pub const SQLSTATE_OBJECT_IN_USE: &str = "55006";

/// How long an autocommit write waits for another session's open
/// transaction to end before it is refused (durable mode only).
pub const FOREIGN_TRANSACTION_WAIT: Duration = Duration::from_secs(5);

/// Maximum length of a durable database name.
const MAX_NAME_LEN: usize = 63;

/// Validate a database name for durable mode.
///
/// Names become file names (`<data_dir>/<name>.wal`), so they are restricted
/// to `[a-z0-9_][a-z0-9_-]{0,62}`: no path separators or dots (no `..`, no
/// extension games), and no upper case, because `App` and `app` would share
/// files on a case-insensitive filesystem (macOS, Windows) while the registry
/// treated them as two databases.
pub fn validate_database_name(name: &str) -> Result<()> {
    let reason = if name.is_empty() {
        Some("must not be empty".to_string())
    } else if name.len() > MAX_NAME_LEN {
        Some(format!("must be at most {MAX_NAME_LEN} characters"))
    } else if name.starts_with('-') {
        Some("must not start with '-'".to_string())
    } else if !name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    {
        Some("may only contain lower-case letters, digits, '_' and '-'".to_string())
    } else {
        None
    };
    match reason {
        Some(reason) => Err(anyhow!(
            "invalid database name {name:?} for durable storage: {reason} \
             (names map to files in [storage] data_dir)"
        )),
        None => Ok(()),
    }
}

/// Run the durability barrier of `engine`'s mode for every WAL entry sent
/// before this call: `sync` (fsync) in `durable` mode, `flush_wait` (write to
/// the OS) in `lazy` mode. Blocks a blocking-pool thread, not the runtime.
pub async fn durability_barrier(engine: Arc<PersistenceEngine>) -> Result<(), StorageError> {
    tokio::task::spawn_blocking(move || {
        if engine.durability_mode().sync_on_commit() {
            engine.sync()
        } else {
            engine.flush_wait()
        }
    })
    .await
    .unwrap_or_else(|e| Err(StorageError::IoError(format!("WAL barrier task failed: {e}"))))
}

/// Take `db`'s write lock for an **autocommit** write.
///
/// The storage layer keeps one transaction context per database (#6910). In
/// durable mode, an autocommit write applied while another session's explicit
/// transaction is open would join that transaction: it would be acknowledged
/// after its WAL barrier and then discarded by that transaction's ROLLBACK, or
/// by crash recovery if it never commits. Such a write therefore waits up to
/// [`FOREIGN_TRANSACTION_WAIT`] for the transaction to end and is otherwise
/// refused with SQLSTATE `55006`, never silently folded in. The check and the
/// write happen under one lock acquisition, so no transaction can begin in
/// between. In-memory databases keep the historical shared-transaction
/// behavior.
pub async fn write_outside_foreign_transaction(
    db: &SharedDatabase,
) -> Result<tokio::sync::RwLockWriteGuard<'_, Database>, crate::replication::SqlError> {
    let deadline = tokio::time::Instant::now() + FOREIGN_TRANSACTION_WAIT;
    loop {
        let guard = db.write().await;
        if !guard.in_transaction() || !guard.persistence_enabled() {
            return Ok(guard);
        }
        drop(guard);
        if tokio::time::Instant::now() >= deadline {
            return Err(crate::replication::SqlError::new(
                SQLSTATE_OBJECT_IN_USE,
                format!(
                    "another session holds an explicit transaction open on this database; an \
                     autocommit write cannot run until it commits or rolls back (waited {:?}). \
                     Retry later",
                    FOREIGN_TRANSACTION_WAIT
                ),
            ));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// [`durability_barrier`] for a shared database (a no-op for an in-memory
/// database). For write paths that bypass [`crate::session::Session`].
pub async fn sync_shared_database(db: &SharedDatabase) -> Result<(), StorageError> {
    let engine = db.read().await.persistence_engine_handle();
    match engine {
        Some(engine) => durability_barrier(engine).await,
        None => Ok(()),
    }
}

/// The on-disk side of a database opened by
/// [`PersistentStore::open_database`]: its WAL lifecycle and owner lock. The
/// caller wraps the returned [`Database`] in a [`SharedDatabase`] and hands
/// both back through [`PersistentStore::track`].
pub struct DatabaseFiles {
    lifecycle: WalLifecycle,
    lock: DatabaseLock,
    replayed_entries: u64,
}

/// One durable database: its shared handle plus the lifecycle and owner lock
/// that live as long as the server.
struct PersistentDatabase {
    name: String,
    shared: SharedDatabase,
    lifecycle: Arc<Mutex<WalLifecycle>>,
    /// `persistence_next_lsn` when the last checkpoint was taken (0 forces
    /// the next periodic tick to checkpoint, e.g. after WAL replay).
    checkpointed_next_lsn: AtomicU64,
    _lock: DatabaseLock,
}

/// Result of one checkpoint attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointStatus {
    /// A checkpoint was published covering every entry up to this LSN.
    Written(u64),
    /// Nothing was written since the last checkpoint.
    Clean,
    /// An explicit transaction is open; retried on the next tick.
    DeferredOpenTransaction,
}

/// Owner of every durable database of one server process.
pub struct PersistentStore {
    data_dir: PathBuf,
    durability: DurabilityMode,
    keep_checkpoints: usize,
    recover_fallback: bool,
    /// `Some` when `[storage] databases` restricts the served names.
    allowed: Option<HashSet<String>>,
    checkpoint_interval: Option<Duration>,
    databases: Mutex<Vec<Arc<PersistentDatabase>>>,
}

impl std::fmt::Debug for PersistentStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PersistentStore")
            .field("data_dir", &self.data_dir)
            .field("durability", &self.durability)
            .finish_non_exhaustive()
    }
}

impl PersistentStore {
    /// Prepare the data directory (created if missing; it must be a
    /// writable directory). Databases are opened separately.
    pub fn new(config: &StorageConfig) -> Result<Arc<Self>> {
        let data_dir = config
            .data_dir
            .clone()
            .ok_or_else(|| anyhow!("durable storage requires [storage] data_dir"))?;
        let durability = config.durability_mode()?;
        std::fs::create_dir_all(&data_dir)
            .with_context(|| format!("cannot create [storage] data_dir {}", data_dir.display()))?;
        if !data_dir.is_dir() {
            return Err(anyhow!("[storage] data_dir {} is not a directory", data_dir.display()));
        }
        // Fail fast on an unwritable directory, before any listener binds.
        let probe = data_dir.join(format!(".vibesql-write-probe-{}", std::process::id()));
        std::fs::write(&probe, b"").and_then(|()| std::fs::remove_file(&probe)).with_context(
            || format!("[storage] data_dir {} is not writable", data_dir.display()),
        )?;

        let allowed = (!config.databases.is_empty()).then(|| {
            config
                .databases
                .iter()
                .cloned()
                .chain(std::iter::once(crate::http::DEFAULT_DATABASE_NAME.to_string()))
                .collect()
        });
        for name in &config.databases {
            validate_database_name(name)?;
        }

        Ok(Arc::new(Self {
            data_dir,
            durability,
            keep_checkpoints: config.keep_checkpoints,
            recover_fallback: config.recover_fallback,
            allowed,
            checkpoint_interval: (config.checkpoint_interval_secs > 0)
                .then(|| Duration::from_secs(config.checkpoint_interval_secs)),
            databases: Mutex::new(Vec::new()),
        }))
    }

    /// The data directory.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// The configured durability mode.
    pub fn durability(&self) -> DurabilityMode {
        self.durability
    }

    /// Database names recovered at startup: `default` plus the allow-list.
    pub fn startup_databases(&self) -> Vec<String> {
        let mut names: Vec<String> = self.allowed.iter().flatten().cloned().collect();
        names.sort();
        names.retain(|n| n != crate::http::DEFAULT_DATABASE_NAME);
        names.insert(0, crate::http::DEFAULT_DATABASE_NAME.to_string());
        names
    }

    /// Whether `name` may be served: a valid durable name, and on the
    /// allow-list when one is configured.
    pub fn check_name(&self, name: &str) -> Result<()> {
        validate_database_name(name)?;
        if let Some(allowed) = &self.allowed {
            if !allowed.contains(name) {
                return Err(anyhow!(
                    "database {name:?} is not served by this server (not listed in \
                     [storage] databases)"
                ));
            }
        }
        Ok(())
    }

    fn db_path(&self, name: &str) -> PathBuf {
        self.data_dir.join(format!("{name}.{}", vibesql_storage::wal::CANONICAL_DB_EXTENSION))
    }

    /// Lock, recover and attach the WAL of database `name`. Blocking I/O:
    /// call from a blocking context.
    pub fn open_database(&self, name: &str) -> Result<(Database, DatabaseFiles)> {
        self.check_name(name)?;
        let db_path = self.db_path(name);

        // One owner per database: a second server (or a CLI session) on the
        // same files fails here instead of interleaving WAL appends. The
        // kernel drops the lock when the process dies, including SIGKILL.
        let lock =
            vibesql_storage::acquire_exclusive(&db_path, Duration::ZERO).map_err(|e| match e {
                StorageError::DatabaseLocked => anyhow!(
                    "database {name:?} in {} is locked by another process (another \
                     vibesql-server or CLI session owns {})",
                    self.data_dir.display(),
                    db_path.with_extension("lock").display()
                ),
                other => anyhow!("cannot lock database {name:?}: {other}"),
            })?;

        let paths = WalPaths::derive(&db_path);
        // Safe only under the exclusive lock (no one else can be mid-checkpoint).
        vibesql_storage::cleanup_stale_temp_files(&paths.wal_path, &paths.checkpoint_dir);

        let options = WalOpenOptions {
            base: None,
            recover_fallback: self.recover_fallback,
            keep_checkpoints: self.keep_checkpoints,
            persistence: PersistenceConfig {
                // Batch the background writer like `lazy`; acknowledgement
                // waits on an explicit barrier per statement instead (see
                // `durability_barrier`), so concurrent writers share fsyncs.
                flush_interval_ms: DEFAULT_FLUSH_INTERVAL_MS,
                flush_count: DEFAULT_FLUSH_COUNT,
                durability_mode: self.durability,
                ..PersistenceConfig::default()
            },
        };
        let (mut database, lifecycle, report) = WalLifecycle::open(paths.clone(), options)
            .with_context(|| {
                format!("cannot recover database {name:?} from {}", paths.wal_path.display())
            })?;

        let stats = &report.recovery;
        for skipped in &stats.skipped_checkpoints {
            warn!(
                database = name,
                "recovery skipped unreadable checkpoint {}: {}",
                skipped.path.display(),
                skipped.error
            );
        }
        if !stats.skipped_checkpoints.is_empty() {
            warn!(
                database = name,
                "database was opened from an OLDER checkpoint (LSN {}) under \
                 [storage] recover_fallback; changes committed after it may be missing",
                stats.checkpoint_lsn
            );
        }
        if let Some(repair) = &report.tail_repair {
            warn!(
                database = name,
                "{} ended in {} invalid byte(s) (torn entry after LSN {}); truncated before \
                 appending, discarded bytes saved to {}",
                paths.wal_path.display(),
                repair.discarded_bytes,
                repair.last_lsn.unwrap_or(0),
                repair
                    .forensic_path
                    .as_deref()
                    .map_or("<none>".into(), |p| p.display().to_string())
            );
        }

        // Same post-load repair the CLI performs: the checkpoint loader cannot
        // evaluate index expressions, so expression-index bodies must be
        // rebuilt or they silently return no rows (#5784).
        let warnings = vibesql_executor::rebuild_pending_expression_indexes(&mut database)
            .map_err(|e| anyhow!("cannot rebuild expression indexes of {name:?}: {e}"))?;
        for warning in warnings {
            warn!(database = name, "{warning}");
        }

        info!(
            database = name,
            checkpoint_lsn = stats.checkpoint_lsn,
            last_lsn = stats.last_lsn,
            replayed = stats.entries_replayed,
            tables = database.list_tables().len(),
            "recovered durable database from {}",
            self.data_dir.display()
        );

        let replayed_entries = stats.entries_replayed;
        Ok((database, DatabaseFiles { lifecycle, lock, replayed_entries }))
    }

    /// Register an opened database so periodic and shutdown checkpoints
    /// cover it. `shared` must wrap the database returned together with
    /// `files` by [`PersistentStore::open_database`] for the same `name`.
    pub async fn track(&self, name: &str, shared: SharedDatabase, files: DatabaseFiles) {
        let DatabaseFiles { lifecycle, lock, replayed_entries } = files;
        let next_lsn = shared.read().await.persistence_next_lsn().unwrap_or(1);
        let pdb = Arc::new(PersistentDatabase {
            name: name.to_string(),
            shared,
            lifecycle: Arc::new(Mutex::new(lifecycle)),
            checkpointed_next_lsn: AtomicU64::new(if replayed_entries > 0 { 0 } else { next_lsn }),
            _lock: lock,
        });
        self.databases.lock().expect("persistent store poisoned").push(pdb);
    }

    fn tracked(&self) -> Vec<Arc<PersistentDatabase>> {
        self.databases.lock().expect("persistent store poisoned").clone()
    }

    /// Checkpoint every database with unpersisted changes. Errors are logged
    /// and returned per database; a failed checkpoint leaves its WAL intact.
    pub async fn checkpoint_all(&self) -> Vec<(String, Result<CheckpointStatus>)> {
        let mut results = Vec::new();
        for pdb in self.tracked() {
            let (status, _guard) = checkpoint_database(&pdb, false).await;
            match &status {
                Ok(CheckpointStatus::Written(lsn)) => {
                    info!(database = %pdb.name, lsn, "checkpoint written")
                }
                Ok(CheckpointStatus::DeferredOpenTransaction) => warn!(
                    database = %pdb.name,
                    "checkpoint deferred: an explicit transaction is open (the WAL keeps growing \
                     until it ends)"
                ),
                Ok(CheckpointStatus::Clean) => {}
                Err(e) => error!(
                    database = %pdb.name,
                    "checkpoint failed (the WAL was left intact and is still recoverable): {e:#}"
                ),
            }
            results.push((pdb.name.clone(), status));
        }
        results
    }

    /// Spawn the periodic checkpoint task (`None` when disabled).
    pub fn spawn_periodic_checkpoints(self: &Arc<Self>) -> Option<tokio::task::JoinHandle<()>> {
        let interval = self.checkpoint_interval?;
        let store = Arc::clone(self);
        Some(tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await; // the first tick fires immediately
            loop {
                ticker.tick().await;
                store.checkpoint_all().await;
            }
        }))
    }

    /// Final checkpoint of every database at graceful shutdown.
    ///
    /// Each database's write lock is taken (waiting for in-flight statements)
    /// and **kept** — the returned guards must live until the process exits,
    /// so no statement can apply after the final checkpoint. A transaction
    /// still open at shutdown is rolled back first (its changes were never
    /// committed, so never acknowledged as durable; autocommit writes from
    /// other sessions are never folded into it, see
    /// [`write_outside_foreign_transaction`]), then the committed state is
    /// checkpointed.
    pub async fn shutdown(
        &self,
    ) -> (Result<()>, Vec<tokio::sync::OwnedRwLockWriteGuard<Database>>) {
        let mut guards = Vec::new();
        let mut failures = Vec::new();
        for pdb in self.tracked() {
            let (status, guard) = checkpoint_database(&pdb, true).await;
            match status {
                Ok(CheckpointStatus::Written(lsn)) => {
                    info!(database = %pdb.name, lsn, "final checkpoint written")
                }
                Ok(CheckpointStatus::Clean) => {
                    info!(database = %pdb.name, "no changes since the last checkpoint")
                }
                Ok(CheckpointStatus::DeferredOpenTransaction) => {
                    unreachable!("shutdown rolls back open transactions before checkpointing")
                }
                Err(e) => {
                    // Not fatal for the data: every acknowledged write already
                    // passed its WAL barrier, and the WAL was left intact.
                    error!(database = %pdb.name, "final checkpoint failed: {e:#}");
                    failures.push(pdb.name.clone());
                }
            }
            guards.push(guard);
        }
        let result = if failures.is_empty() {
            Ok(())
        } else {
            Err(anyhow!(
                "final checkpoint failed for {}; their WAL is intact and will be replayed on \
                 the next start",
                failures.join(", ")
            ))
        };
        (result, guards)
    }
}

/// Checkpoint one database under its exclusive write lock. Returns the
/// status and the (still held) lock guard.
///
/// With `rollback_open` (shutdown), an open explicit transaction is rolled
/// back first; otherwise the checkpoint is deferred while one is open.
async fn checkpoint_database(
    pdb: &PersistentDatabase,
    rollback_open: bool,
) -> (Result<CheckpointStatus>, tokio::sync::OwnedRwLockWriteGuard<Database>) {
    // The write lock excludes every statement for the whole checkpoint: no
    // WAL entry can be emitted between reading the checkpoint LSN and
    // serializing the snapshot (the `WalLifecycle::checkpoint` contract).
    let mut guard = Arc::clone(pdb.shared.as_arc()).write_owned().await;
    if guard.in_transaction() {
        if !rollback_open {
            return (Ok(CheckpointStatus::DeferredOpenTransaction), guard);
        }
        warn!(
            database = %pdb.name,
            "an explicit transaction was still open at shutdown: rolling back its uncommitted \
             changes (no acknowledged write is affected)"
        );
        if let Err(e) = guard.rollback_transaction() {
            return (Err(anyhow!("cannot roll back the open transaction: {e}")), guard);
        }
    }
    let next_lsn = guard.persistence_next_lsn().unwrap_or(1);
    if next_lsn == pdb.checkpointed_next_lsn.load(Ordering::Acquire) {
        return (Ok(CheckpointStatus::Clean), guard);
    }

    let lifecycle = Arc::clone(&pdb.lifecycle);
    let joined = tokio::task::spawn_blocking(move || {
        let outcome = lifecycle.lock().expect("WAL lifecycle poisoned").checkpoint(&guard);
        (outcome, guard)
    })
    .await;
    let (outcome, guard) = match joined {
        Ok(pair) => pair,
        // The closure only panics on a poisoned lifecycle mutex; the guard is
        // gone with it, so re-acquire one to keep the return contract.
        Err(e) => {
            let guard = Arc::clone(pdb.shared.as_arc()).write_owned().await;
            return (Err(anyhow!("checkpoint task failed: {e}")), guard);
        }
    };
    let status = match outcome {
        Ok(outcome) => {
            pdb.checkpointed_next_lsn.store(next_lsn, Ordering::Release);
            if let Err(e) = outcome.pruned {
                warn!(
                    database = %pdb.name,
                    "failed to prune old checkpoints (the checkpoint itself succeeded): {e}"
                );
            }
            Ok(CheckpointStatus::Written(outcome.lsn))
        }
        Err(e) => Err(anyhow!(e)),
    };
    (status, guard)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(dir: &Path) -> Arc<PersistentStore> {
        let config = StorageConfig { data_dir: Some(dir.to_path_buf()), ..Default::default() };
        PersistentStore::new(&config).unwrap()
    }

    async fn open_shared(store: &PersistentStore, name: &str) -> SharedDatabase {
        let (database, files) = store.open_database(name).unwrap();
        let shared = SharedDatabase::new(database);
        store.track(name, shared.clone(), files).await;
        shared
    }

    async fn exec(db: &SharedDatabase, sql: &str) {
        let mut session = crate::session::Session::new("t".into(), "u".into(), db.clone());
        session.execute(sql).await.unwrap();
    }

    async fn count(db: &SharedDatabase) -> usize {
        match db.query("SELECT * FROM t").await {
            Ok(r) => r.rows.len(),
            Err(_) => 0,
        }
    }

    #[test]
    fn database_names_are_validated() {
        for ok in ["default", "app", "a_b-c", "_x", "0db"] {
            validate_database_name(ok).unwrap();
        }
        for bad in ["", "App", "a.b", "../x", "a/b", "-a", "a b", &"x".repeat(64)] {
            assert!(validate_database_name(bad).is_err(), "{bad:?} must be rejected");
        }
    }

    #[tokio::test]
    async fn allow_list_restricts_names() {
        let dir = tempfile::TempDir::new().unwrap();
        let config = StorageConfig {
            data_dir: Some(dir.path().to_path_buf()),
            databases: vec!["app".into()],
            ..Default::default()
        };
        let store = PersistentStore::new(&config).unwrap();
        assert_eq!(store.startup_databases(), vec!["default", "app"]);
        store.check_name("app").unwrap();
        store.check_name("default").unwrap();
        assert!(store.check_name("other").is_err());
    }

    #[tokio::test]
    async fn second_owner_is_rejected() {
        let dir = tempfile::TempDir::new().unwrap();
        let first = store(dir.path());
        let _db = open_shared(&first, "default").await;
        let second = store(dir.path());
        let err = second.open_database("default").err().expect("second owner must fail");
        assert!(err.to_string().contains("locked"), "{err:#}");
    }

    #[cfg(unix)]
    #[test]
    fn unwritable_data_dir_fails_startup() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let writable = std::fs::write(dir.path().join("probe"), b"").is_ok();
        let config =
            StorageConfig { data_dir: Some(dir.path().to_path_buf()), ..Default::default() };
        let result = PersistentStore::new(&config);
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        if writable {
            eprintln!("skipping: running as root");
            return;
        }
        assert!(result.is_err());
    }

    /// Checkpoints are skipped when clean, deferred during an explicit
    /// transaction, and a checkpoint followed by more writes and a crash
    /// recovers everything.
    #[tokio::test(flavor = "multi_thread")]
    async fn checkpoint_policy_and_crash_after_checkpoint() {
        let dir = tempfile::TempDir::new().unwrap();
        {
            let store = store(dir.path());
            let db = open_shared(&store, "default").await;
            exec(&db, "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)").await;
            exec(&db, "INSERT INTO t VALUES (1, 'a')").await;

            let results = store.checkpoint_all().await;
            assert!(matches!(results[0].1, Ok(CheckpointStatus::Written(_))));
            let results = store.checkpoint_all().await;
            assert!(matches!(results[0].1, Ok(CheckpointStatus::Clean)));

            let mut session = crate::session::Session::new("t".into(), "u".into(), db.clone());
            session.execute("BEGIN").await.unwrap();
            session.execute("INSERT INTO t VALUES (99, 'uncommitted')").await.unwrap();
            let results = store.checkpoint_all().await;
            assert!(matches!(results[0].1, Ok(CheckpointStatus::DeferredOpenTransaction)));
            session.execute("ROLLBACK").await.unwrap();

            exec(&db, "INSERT INTO t VALUES (2, 'b')").await;
            exec(&db, "UPDATE t SET v = 'A' WHERE id = 1").await;
            // "Crash": drop everything without a final checkpoint.
        }
        let store = store(dir.path());
        let db = open_shared(&store, "default").await;
        assert_eq!(count(&db).await, 2);
        let r = db.query("SELECT id FROM t WHERE v = 'A'").await.unwrap();
        assert_eq!(r.rows.len(), 1, "the UPDATE after the checkpoint must be recovered");
    }

    /// Many sessions write concurrently while checkpoints run back to back:
    /// every acknowledged row must survive a crash, whichever side of a
    /// checkpoint it landed on (the checkpoint holds the write lock, so no
    /// write can fall between its LSN and its snapshot).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_writes_race_checkpoints() {
        const WRITERS: i64 = 8;
        const ROWS: i64 = 40;
        let dir = tempfile::TempDir::new().unwrap();
        {
            let store = store(dir.path());
            let db = open_shared(&store, "default").await;
            exec(&db, "CREATE TABLE t (id INTEGER PRIMARY KEY, w INTEGER)").await;

            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let checkpointer = {
                let store = Arc::clone(&store);
                let stop = Arc::clone(&stop);
                tokio::spawn(async move {
                    let mut written = 0;
                    while !stop.load(Ordering::Relaxed) {
                        for (_, status) in store.checkpoint_all().await {
                            if let Ok(CheckpointStatus::Written(_)) = status {
                                written += 1;
                            }
                        }
                        tokio::task::yield_now().await;
                    }
                    written
                })
            };
            let writers: Vec<_> = (0..WRITERS)
                .map(|w| {
                    let db = db.clone();
                    tokio::spawn(async move {
                        let mut session = crate::session::Session::new("t".into(), "u".into(), db);
                        for i in 0..ROWS {
                            let id = w * 1000 + i;
                            session
                                .execute(&format!("INSERT INTO t VALUES ({id}, {w})"))
                                .await
                                .unwrap();
                        }
                    })
                })
                .collect();
            for writer in writers {
                writer.await.unwrap();
            }
            stop.store(true, Ordering::Relaxed);
            assert!(checkpointer.await.unwrap() > 1, "checkpoints must interleave with writes");
            // "Crash": no final checkpoint.
        }
        let store = store(dir.path());
        let db = open_shared(&store, "default").await;
        assert_eq!(count(&db).await as i64, WRITERS * ROWS);
    }

    /// #6773 review: an autocommit write issued while another session's
    /// transaction is open waits for it to end instead of joining it, so that
    /// transaction's ROLLBACK cannot discard an acknowledged write.
    #[tokio::test(flavor = "multi_thread")]
    async fn autocommit_write_waits_for_foreign_transaction() {
        let dir = tempfile::TempDir::new().unwrap();
        {
            let store = store(dir.path());
            let db = open_shared(&store, "default").await;
            exec(&db, "CREATE TABLE t (id INTEGER PRIMARY KEY)").await;

            let mut owner = crate::session::Session::new("t".into(), "u".into(), db.clone());
            owner.execute("BEGIN").await.unwrap();
            owner.execute("INSERT INTO t VALUES (99)").await.unwrap();

            let writer_db = db.clone();
            let writer =
                tokio::spawn(async move { exec(&writer_db, "INSERT INTO t VALUES (1)").await });
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert!(
                !writer.is_finished(),
                "the autocommit write must wait, not join the transaction"
            );

            owner.execute("ROLLBACK").await.unwrap();
            writer.await.unwrap();
            assert_eq!(count(&db).await, 1, "ROLLBACK must not discard the other session's write");
        }
        let store = store(dir.path());
        let db = open_shared(&store, "default").await;
        let r = db.query("SELECT id FROM t").await.unwrap();
        assert_eq!(r.rows.len(), 1);
        assert_eq!(r.rows[0].values[0], vibesql_types::SqlValue::Integer(1));
    }

    /// Shutdown with an open transaction rolls it back and still writes the
    /// final checkpoint of the committed state.
    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_rolls_back_open_transaction_and_checkpoints() {
        let dir = tempfile::TempDir::new().unwrap();
        {
            let store = store(dir.path());
            let db = open_shared(&store, "default").await;
            exec(&db, "CREATE TABLE t (id INTEGER PRIMARY KEY)").await;
            exec(&db, "INSERT INTO t VALUES (1)").await;
            let mut owner = crate::session::Session::new("t".into(), "u".into(), db.clone());
            owner.execute("BEGIN").await.unwrap();
            owner.execute("INSERT INTO t VALUES (2)").await.unwrap();
            let (result, guards) = store.shutdown().await;
            result.unwrap();
            assert!(!guards[0].in_transaction());
            assert!(!checkpoint_files_empty(dir.path()));
            drop(guards);
            std::mem::forget(owner); // the process exits here; no session cleanup
        }
        let store = store(dir.path());
        let db = open_shared(&store, "default").await;
        assert_eq!(count(&db).await, 1);
    }

    fn checkpoint_files_empty(dir: &Path) -> bool {
        std::fs::read_dir(dir.join("default-checkpoints"))
            .map(|d| !d.flatten().any(|e| e.path().extension().is_some_and(|x| x == "vchk")))
            .unwrap_or(true)
    }

    /// A failed checkpoint must leave the WAL intact: every acknowledged
    /// write is recovered on the next open.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn failed_checkpoint_leaves_wal_recoverable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().unwrap();
        let checkpoint_dir = dir.path().join("default-checkpoints");
        {
            let store = store(dir.path());
            let db = open_shared(&store, "default").await;
            exec(&db, "CREATE TABLE t (id INTEGER PRIMARY KEY)").await;
            exec(&db, "INSERT INTO t VALUES (1)").await;

            std::fs::set_permissions(&checkpoint_dir, std::fs::Permissions::from_mode(0o555))
                .unwrap();
            if std::fs::write(checkpoint_dir.join("probe"), b"").is_ok() {
                eprintln!("skipping: running as root");
                return;
            }
            let results = store.checkpoint_all().await;
            std::fs::set_permissions(&checkpoint_dir, std::fs::Permissions::from_mode(0o755))
                .unwrap();
            assert!(results[0].1.is_err(), "checkpoint into a read-only archive must fail");
            exec(&db, "INSERT INTO t VALUES (2)").await;
        }
        let store = store(dir.path());
        let db = open_shared(&store, "default").await;
        assert_eq!(count(&db).await, 2);
    }
}
