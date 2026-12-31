// ============================================================================
// Persistence Engine
// ============================================================================
//
// Async persistence engine that receives WAL entries from the main thread
// and writes them to disk in batches using a dedicated background thread.
//
// ## Architecture
//
// ```text
// ┌─────────────────┐     bounded channel      ┌──────────────────┐
// │  Main Thread    │ ──────────────────────▶  │  WAL Writer      │
// │  (DB ops)       │   WalEntry messages      │  Thread          │
// └─────────────────┘                          └────────┬─────────┘
//                                                       │
//                                                       ▼
//                                              ┌──────────────────┐
//                                              │  WAL File        │
//                                              └──────────────────┘
// ```
//
// ## Batching Strategy
//
// Entries are batched before writing to reduce write-syscall overhead:
// - Time-based: flush every N ms (default 50ms)
// - Count-based: flush every M entries (default 1000)
// - Whichever threshold is reached first triggers a flush
//
// An ordinary batch flush hands bytes to the OS only (no fsync): it survives
// a process crash but not a power loss / kernel crash. Storage-level sync
// (`File::sync_data`) normally happens at durability barriers — an explicit
// `PersistenceEngine::sync` (used by checkpoints and by sync-on-commit
// transactions) and shutdown. The first v9 batch is synced along with its
// replacement WAL header before publication.
//
// ## WASM Compatibility
//
// WASM builds don't have threads, so the engine uses a buffered
// no-op implementation that stores entries in memory.

use super::{
    durability::{DurabilityConfig, DurabilityMode},
    entry::{Lsn, WalEntry, WalOp},
};
use crate::StorageError;

/// Default channel capacity (number of entries)
pub const DEFAULT_CHANNEL_CAPACITY: usize = 10_000;

/// Default time-based flush threshold in milliseconds
pub const DEFAULT_FLUSH_INTERVAL_MS: u64 = 50;

/// Default count-based flush threshold
pub const DEFAULT_FLUSH_COUNT: usize = 1000;

/// Configuration for the persistence engine
#[derive(Debug, Clone)]
pub struct PersistenceConfig {
    /// Maximum number of entries in the channel before backpressure
    pub channel_capacity: usize,
    /// Time-based flush interval in milliseconds
    pub flush_interval_ms: u64,
    /// Count-based flush threshold
    pub flush_count: usize,
    /// Durability mode controlling WAL behavior
    pub durability_mode: DurabilityMode,
}

impl Default for PersistenceConfig {
    fn default() -> Self {
        Self {
            channel_capacity: DEFAULT_CHANNEL_CAPACITY,
            flush_interval_ms: DEFAULT_FLUSH_INTERVAL_MS,
            flush_count: DEFAULT_FLUSH_COUNT,
            durability_mode: DurabilityMode::Lazy,
        }
    }
}

impl PersistenceConfig {
    /// Create configuration from a DurabilityConfig
    pub fn from_durability_config(config: &DurabilityConfig) -> Self {
        Self {
            channel_capacity: DEFAULT_CHANNEL_CAPACITY,
            flush_interval_ms: config.wal_flush_interval_ms,
            flush_count: config.wal_flush_batch_size,
            durability_mode: config.mode,
        }
    }

    /// Create configuration for volatile mode (no persistence)
    pub fn volatile() -> Self {
        Self {
            channel_capacity: DEFAULT_CHANNEL_CAPACITY,
            flush_interval_ms: 0,
            flush_count: usize::MAX,
            durability_mode: DurabilityMode::Volatile,
        }
    }

    /// Create configuration for lazy mode (batched writes)
    pub fn lazy() -> Self {
        Self {
            channel_capacity: DEFAULT_CHANNEL_CAPACITY,
            flush_interval_ms: DEFAULT_FLUSH_INTERVAL_MS,
            flush_count: DEFAULT_FLUSH_COUNT,
            durability_mode: DurabilityMode::Lazy,
        }
    }

    /// Create configuration for durable mode (sync on commit)
    pub fn durable() -> Self {
        Self {
            channel_capacity: DEFAULT_CHANNEL_CAPACITY,
            flush_interval_ms: 0,
            flush_count: 1,
            durability_mode: DurabilityMode::Durable,
        }
    }

    /// Create configuration for paranoid mode (sync on every op)
    pub fn paranoid() -> Self {
        Self {
            channel_capacity: DEFAULT_CHANNEL_CAPACITY,
            flush_interval_ms: 0,
            flush_count: 1,
            durability_mode: DurabilityMode::Paranoid,
        }
    }

    /// Returns true if this configuration writes to WAL
    pub fn writes_wal(&self) -> bool {
        self.durability_mode.writes_wal()
    }

    /// Returns true if this configuration syncs on commit
    pub fn sync_on_commit(&self) -> bool {
        self.durability_mode.sync_on_commit()
    }

    /// Returns true if this configuration syncs on every operation
    pub fn sync_on_every_op(&self) -> bool {
        self.durability_mode.sync_on_every_op()
    }
}

/// Message types sent to the WAL writer thread
#[derive(Debug)]
pub enum WalMessage {
    /// A WAL entry to persist
    Entry(WalEntry),
    /// Force an immediate flush (hand buffered bytes to the OS; no fsync)
    Flush,
    /// Durability barrier: write and flush every queued entry, sync the WAL
    /// to stable storage, then report the result through the notifier.
    FlushAndNotify(FlushNotifier),
    /// Write and flush every queued entry to the OS (no storage sync), then
    /// report the result through the notifier.
    WriteAndNotify(FlushNotifier),
    /// Truncate the live WAL after a checkpoint and redirect the writer to the
    /// replacement file (#6801).
    #[cfg(not(target_arch = "wasm32"))]
    TruncateWal(TruncateRequest),
    /// Durability barrier, then shut down the writer thread
    Shutdown(FlushNotifier),
}

// ============================================================================
// Native (non-WASM) Implementation
// ============================================================================

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::{
        fs::{File, OpenOptions},
        io::{self, BufWriter},
        path::{Path, PathBuf},
        sync::{
            mpsc::{self, RecvTimeoutError, SyncSender},
            Arc,
        },
        thread::{self, JoinHandle},
        time::{Duration, Instant},
    };

    use parking_lot::Mutex;

    use super::*;
    use crate::wal::{
        durable_fs::{self, FailPoint},
        format::{WAL_BASE_WRITE_VERSION, WAL_TRIGGER_VERSION, WAL_VERSION},
        truncate::{self, TruncateResult, WalReplacement},
        writer::{WalSink, WalWriter},
    };

    /// Error reported when the writer thread is gone without a recorded cause.
    fn terminated() -> StorageError {
        StorageError::IoError("WAL writer thread terminated".to_string())
    }

    /// Writer-thread side of a durability barrier: carries the barrier's
    /// result back to the waiting caller (#6774).
    ///
    /// If the notifier is dropped without completing (writer thread exited,
    /// panicked, or the message was discarded), the waiting side observes a
    /// "writer terminated" error instead of hanging.
    #[derive(Debug)]
    pub struct FlushNotifier {
        tx: SyncSender<Result<(), StorageError>>,
    }

    /// Caller side of a durability barrier created by [`FlushNotifier::channel`].
    #[derive(Debug)]
    pub struct FlushWaiter {
        rx: mpsc::Receiver<Result<(), StorageError>>,
    }

    impl FlushNotifier {
        /// Create a connected notifier/waiter pair.
        pub fn channel() -> (FlushNotifier, FlushWaiter) {
            let (tx, rx) = mpsc::sync_channel(1);
            (FlushNotifier { tx }, FlushWaiter { rx })
        }

        /// Report the barrier's result to the waiter.
        pub fn complete(self, result: Result<(), StorageError>) {
            // The waiter may have timed out and gone away; that is fine.
            let _ = self.tx.try_send(result);
        }
    }

    impl FlushWaiter {
        /// Block until the barrier completes and return its result.
        pub fn wait(self) -> Result<(), StorageError> {
            self.rx.recv().unwrap_or_else(|_| Err(terminated()))
        }

        /// Wait up to `timeout`.
        ///
        /// * `Ok(true)` — the barrier completed successfully (durability acknowledged).
        /// * `Ok(false)` — the timeout elapsed first. This is **not** a durability acknowledgement
        ///   and not an I/O failure; the barrier may still complete later.
        /// * `Err(_)` — the barrier failed or the writer terminated.
        pub fn wait_timeout(&self, timeout: Duration) -> Result<bool, StorageError> {
            match self.rx.recv_timeout(timeout) {
                Ok(Ok(())) => Ok(true),
                Ok(Err(e)) => Err(e),
                Err(RecvTimeoutError::Timeout) => Ok(false),
                Err(RecvTimeoutError::Disconnected) => Err(terminated()),
            }
        }
    }

    /// Request to truncate the live WAL on the writer thread (#6801).
    #[derive(Debug)]
    pub struct TruncateRequest {
        checkpoint_lsn: Lsn,
        safety_buffer: Option<u64>,
        reply: SyncSender<Result<TruncateResult, StorageError>>,
    }

    /// Statistics about the persistence engine
    #[derive(Debug, Clone, Default)]
    pub struct PersistenceStats {
        /// Total entries sent to the engine
        pub entries_sent: u64,
        /// Total entries written to disk
        pub entries_written: u64,
        /// Total batches written
        pub batches_written: u64,
        /// Total bytes written
        pub bytes_written: u64,
        /// Number of time-based flushes
        pub time_flushes: u64,
        /// Number of count-based flushes
        pub count_flushes: u64,
        /// Number of explicit flushes
        pub explicit_flushes: u64,
        /// Number of storage-level syncs (`fsync`/`sync_data`) performed by
        /// durability barriers (#6774)
        pub durable_syncs: u64,
        /// Number of entries discarded in volatile mode
        pub volatile_discards: u64,
        /// Number of sync-on-commit flushes (Durable/Paranoid mode)
        pub commit_syncs: u64,
        /// Number of sync-on-op flushes (Paranoid mode only)
        pub op_syncs: u64,
        /// Average flush latency in microseconds
        pub avg_flush_latency_us: u64,
        /// Maximum flush latency in microseconds
        pub max_flush_latency_us: u64,
        /// Number of pending entries in channel (snapshot)
        pub pending_entries: u64,
        /// Total flush latency in microseconds (used for avg calculation)
        total_flush_latency_us: u64,
        /// Number of flush latency samples (used for avg calculation)
        flush_latency_samples: u64,
    }

    impl PersistenceStats {
        /// Record a flush latency measurement
        pub fn record_flush_latency(&mut self, duration: Duration) {
            let latency_us = duration.as_micros() as u64;

            // Update max
            if latency_us > self.max_flush_latency_us {
                self.max_flush_latency_us = latency_us;
            }

            // Update running average
            self.total_flush_latency_us += latency_us;
            self.flush_latency_samples += 1;
            self.avg_flush_latency_us = self.total_flush_latency_us / self.flush_latency_samples;
        }
    }

    /// Reopens the WAL pathname for appending after it was replaced.
    type ReopenFn<W> = Box<dyn Fn(&Path) -> io::Result<W> + Send>;

    /// The pathname a file-backed engine writes to, plus how to reopen it.
    struct FileTarget<W> {
        path: PathBuf,
        reopen: ReopenFn<W>,
    }

    /// Persistence engine that manages async WAL writing
    ///
    /// ## Durability contract (#6774)
    ///
    /// * Entries are appended and periodically flushed to the OS in batches (time/count
    ///   thresholds). A flush alone survives a process crash but **not** a power loss or kernel
    ///   crash.
    /// * [`PersistenceEngine::sync`] is a durability barrier: when it returns `Ok`, every entry
    ///   sent before the call has been written, flushed, and synced to stable storage
    ///   (`File::sync_data`) — provided the sink supports it, see
    ///   [`PersistenceEngine::provides_durable_sync`].
    /// * Any append/flush/sync failure is terminal for the writer: it is reported by every later
    ///   barrier, and further `send`s are rejected, so a later success can never hide a lost entry.
    pub struct PersistenceEngine {
        /// Sender for WAL messages
        sender: SyncSender<WalMessage>,
        /// Handle to the writer thread
        handle: Option<JoinHandle<()>>,
        /// Shared statistics
        stats: Arc<Mutex<PersistenceStats>>,
        /// Next LSN to assign
        next_lsn: Arc<Mutex<Lsn>>,
        /// Whether the engine has been shut down
        shutdown: Arc<Mutex<bool>>,
        /// Terminal writer error, if the writer thread has failed
        failure: Arc<Mutex<Option<StorageError>>>,
        /// Whether `sync` reaches stable storage for this engine's sink
        durable_sync: bool,
        /// WAL pathname for file-backed engines
        wal_path: Option<PathBuf>,
        /// Torn tail cut off the existing WAL when this engine opened it
        tail_repair: Option<truncate::WalTailRepair>,
        /// Configuration (stored for durability mode checks)
        config: PersistenceConfig,
    }

    impl std::fmt::Debug for PersistenceEngine {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("PersistenceEngine")
                .field("next_lsn", &*self.next_lsn.lock())
                .field("shutdown", &*self.shutdown.lock())
                .field("stats", &*self.stats.lock())
                .field("wal_path", &self.wal_path)
                .finish_non_exhaustive()
        }
    }

    impl PersistenceEngine {
        /// Create a new persistence engine writing to a file.
        ///
        /// LSN numbering starts at 1. For an existing WAL that is being reopened
        /// after recovery, use [`PersistenceEngine::open_with_start_lsn`] so that
        /// LSNs (and the checkpoints stamped from them) continue to advance
        /// monotonically across process restarts.
        pub fn new<P: AsRef<Path>>(
            path: P,
            config: PersistenceConfig,
        ) -> Result<Self, StorageError> {
            Self::open_with_start_lsn(path, config, 1)
        }

        /// Open (or create) a file-backed persistence engine, resuming LSN
        /// numbering at `start_lsn`.
        ///
        /// This is the constructor the CLI uses after recovery: it passes
        /// `recovered_lsn + 1` so that the first WAL entry — and therefore the
        /// next checkpoint stamped from `next_lsn` — has a strictly higher LSN
        /// than anything already persisted. Without this, every process restart
        /// reset the LSN to 1, successive checkpoints collided on (or regressed
        /// below) earlier LSNs, and recovery's "highest LSN wins" selection
        /// resurrected stale pre-mutation state (issue #5766).
        ///
        /// If the WAL file already contains a header, this appends to it rather
        /// than writing a second header (which would corrupt the log and break
        /// post-restart WAL replay).
        ///
        /// When the WAL file has no header yet (newly created, or a 0-byte file
        /// left by an earlier open that crashed), its parent directory is
        /// fsynced before this returns so the directory entry is durable
        /// (#6774).
        ///
        /// ## Torn tails (#6896)
        ///
        /// Before appending, an existing WAL is cut back to the end of its last
        /// valid entry with [`truncate::repair_wal_tail`] (same framing and
        /// checksum rules as recovery), and the cut is fsynced. Otherwise a WAL
        /// ending in a partial / checksum-corrupt entry from a crash mid-write
        /// would have every new entry appended *behind* the garbage, where
        /// recovery — which stops at the first invalid entry — can never reach
        /// it, silently losing commits acknowledged after the reopen. Only
        /// bytes recovery already ignores are removed, and they are preserved
        /// in a `<wal>.torn-<lsn>` file first; see
        /// [`PersistenceEngine::tail_repair`]. Any failure is returned and the
        /// engine is not opened.
        ///
        /// The first LSN assigned is `max(start_lsn, last valid LSN + 1)`, so
        /// new entries never reuse an LSN already in the log even if the
        /// caller passes a stale `start_lsn`.
        pub fn open_with_start_lsn<P: AsRef<Path>>(
            path: P,
            config: PersistenceConfig,
            start_lsn: Lsn,
        ) -> Result<Self, StorageError> {
            let path = path.as_ref().to_path_buf();

            // Cut any torn / corrupt tail before deciding how to open the
            // file, so nothing is ever appended behind bytes recovery cannot
            // get past (#6896). Durable (fsynced) before we go on.
            let tail_repair = truncate::repair_wal_tail(&path)?;
            let start_lsn =
                start_lsn.max(tail_repair.last_lsn.map_or(1, |lsn| lsn.saturating_add(1)));

            // Upgrade pre-v8 layouts before appending current DML and index
            // entries: readers use the header version to decode their fields.
            // v8 and v9 encode those entries identically, so the first trigger
            // batch is the only one that needs to promote a v8 WAL.
            let existing_version = truncate::upgrade_wal_to_version(&path, WAL_BASE_WRITE_VERSION)?
                .map(|(_, version)| version);

            let file = OpenOptions::new()
                .create(true)
                .read(true)
                .append(true)
                .open(&path)
                .map_err(|e| StorageError::IoError(e.to_string()))?;

            // Make the directory entry durable whenever we are about to write
            // a fresh header — not only when we created the file just now. A
            // 0-byte (or header-less) WAL left behind by an earlier open that
            // crashed before its first barrier may never have had its
            // directory entry synced.
            if existing_version.is_none() {
                durable_fs::sync_dir(&durable_fs::parent_dir(&path))?;
            }

            let reopen: ReopenFn<BufWriter<File>> = Box::new(|p: &Path| {
                durable_fs::fail_point(FailPoint::Reopen, p)?;
                let file = OpenOptions::new().read(true).append(true).open(p)?;
                Ok(BufWriter::new(file))
            });

            let mut engine = Self::spawn(
                BufWriter::new(file),
                config,
                start_lsn,
                existing_version,
                Some(FileTarget { path, reopen }),
            )?;
            if tail_repair.repaired() {
                engine.tail_repair = Some(tail_repair);
            }
            Ok(engine)
        }

        /// Create a new persistence engine with a custom writer.
        ///
        /// Writes a fresh WAL header at the latest version and starts LSN
        /// numbering at 1. The sink's [`WalSink`] implementation defines what
        /// [`PersistenceEngine::sync`] guarantees. In-memory sinks report
        /// [`PersistenceEngine::provides_durable_sync`] as `false`. A custom
        /// writer has no pathname, so [`PersistenceEngine::truncate_wal`] is
        /// unsupported.
        pub fn with_writer<W: WalSink + Send + 'static>(
            writer: W,
            config: PersistenceConfig,
        ) -> Result<Self, StorageError> {
            Self::spawn(writer, config, 1, None, None)
        }

        /// Initialize the WAL writer (synchronously, so a failure reaches the
        /// caller) and start the background writer thread.
        ///
        /// * `start_lsn` — the first LSN this engine will assign.
        /// * `existing_version` — the format of an existing WAL, or `None` for a fresh WAL.
        fn spawn<W: WalSink + Send + 'static>(
            writer: W,
            config: PersistenceConfig,
            start_lsn: Lsn,
            existing_version: Option<u32>,
            target: Option<FileTarget<W>>,
        ) -> Result<Self, StorageError> {
            let resume_lsn = start_lsn.max(1);

            // Custom sinks have no path to atomically replace, so they start
            // at the latest version. File-backed WALs can start at v8.
            let fresh_version = if target.is_some() { WAL_BASE_WRITE_VERSION } else { WAL_VERSION };
            let wal_version = existing_version.unwrap_or(fresh_version);
            let wal_writer = if existing_version.is_some() {
                WalWriter::open(writer, resume_lsn)?
            } else {
                WalWriter::create_with_version(writer, wal_version)?
            };
            let durable_sync = wal_writer.provides_durable_sync();

            let (sender, receiver) = mpsc::sync_channel(config.channel_capacity);
            let stats = Arc::new(Mutex::new(PersistenceStats::default()));
            let failure = Arc::new(Mutex::new(None));
            let wal_path = target.as_ref().map(|t| t.path.clone());

            // Cap batch capacity at a reasonable size to prevent allocation overflow
            let batch_capacity = config.flush_count.min(DEFAULT_FLUSH_COUNT);
            let worker = Worker {
                wal_writer,
                wal_version,
                // A fresh header (or bytes left unsynced by a previous process)
                // must be covered by the first barrier.
                dirty: true,
                pending_dir_sync: false,
                failed: None,
                failure: failure.clone(),
                stats: stats.clone(),
                target,
                batch: Vec::with_capacity(batch_capacity),
                flush_count: config.flush_count.max(1),
            };
            let flush_interval = Duration::from_millis(config.flush_interval_ms);

            let handle = thread::Builder::new()
                .name("vibesql-wal-writer".to_string())
                .spawn(move || worker.run(receiver, flush_interval))
                .map_err(|e| {
                    StorageError::IoError(format!("Failed to spawn WAL writer thread: {}", e))
                })?;

            Ok(Self {
                sender,
                handle: Some(handle),
                stats,
                next_lsn: Arc::new(Mutex::new(resume_lsn)),
                shutdown: Arc::new(Mutex::new(false)),
                failure,
                durable_sync,
                wal_path,
                tail_repair: None,
                config,
            })
        }

        /// The error to report when the writer cannot accept a message: the
        /// recorded terminal failure if there is one, else "terminated".
        fn unavailable(&self) -> StorageError {
            self.failure.lock().clone().unwrap_or_else(terminated)
        }

        /// Reject new work once the writer has failed.
        fn check_writer(&self) -> Result<(), StorageError> {
            match &*self.failure.lock() {
                Some(e) => Err(e.clone()),
                None => Ok(()),
            }
        }

        /// Send a WAL operation to be persisted
        ///
        /// This method is non-blocking unless the channel is full (backpressure).
        /// Returns the LSN assigned to the entry.
        ///
        /// In volatile mode, entries are not sent to the WAL - just an LSN is returned.
        /// Once the writer has failed, this returns that failure.
        pub fn send(&self, op: WalOp) -> Result<Lsn, StorageError> {
            // In volatile mode, skip WAL entirely
            if !self.config.writes_wal() {
                let lsn = self.allocate_lsn();
                self.stats.lock().volatile_discards += 1;
                return Ok(lsn);
            }

            self.check_writer()?;
            let lsn = self.allocate_lsn();
            let timestamp_ms = current_timestamp_ms();
            let entry = WalEntry::new(lsn, timestamp_ms, op);

            self.sender.send(WalMessage::Entry(entry)).map_err(|_| self.unavailable())?;

            self.stats.lock().entries_sent += 1;

            Ok(lsn)
        }

        fn allocate_lsn(&self) -> Lsn {
            let mut next_lsn = self.next_lsn.lock();
            let lsn = *next_lsn;
            *next_lsn += 1;
            lsn
        }

        /// Send a pre-built WAL entry to be persisted
        ///
        /// In volatile mode, entries are not sent to the WAL.
        pub fn send_entry(&self, entry: WalEntry) -> Result<Lsn, StorageError> {
            let lsn = entry.lsn;

            // Update next_lsn if needed
            {
                let mut next_lsn = self.next_lsn.lock();
                if entry.lsn >= *next_lsn {
                    *next_lsn = entry.lsn + 1;
                }
            }

            // In volatile mode, skip WAL entirely
            if !self.config.writes_wal() {
                self.stats.lock().volatile_discards += 1;
                return Ok(lsn);
            }

            self.check_writer()?;
            self.sender.send(WalMessage::Entry(entry)).map_err(|_| self.unavailable())?;

            self.stats.lock().entries_sent += 1;

            Ok(lsn)
        }

        /// Trigger an immediate flush of pending entries
        ///
        /// This is non-blocking - it signals the writer thread to flush
        /// but doesn't wait for completion. A flush hands bytes to the OS; it
        /// is not a durability barrier (use [`PersistenceEngine::sync`]).
        pub fn flush(&self) -> Result<(), StorageError> {
            self.sender.send(WalMessage::Flush).map_err(|_| self.unavailable())
        }

        /// Durability barrier: write, flush, and sync every entry sent before
        /// this call, then return.
        ///
        /// Returns `Ok(())` only after the storage sync (`File::sync_data` for a
        /// file-backed engine) covering those entries has succeeded. Returns an
        /// error if that barrier fails, if any earlier batch failed (errors are
        /// sticky), or if the writer thread has terminated.
        pub fn sync(&self) -> Result<(), StorageError> {
            let (notifier, waiter) = FlushNotifier::channel();
            self.sender
                .send(WalMessage::FlushAndNotify(notifier))
                .map_err(|_| self.unavailable())?;
            waiter.wait()
        }

        /// Write and flush every entry sent before this call to the OS and wait
        /// for it. An ordinary flush skips the storage sync. A format upgrade
        /// syncs the replacement WAL before publishing it.
        ///
        /// After `Ok(())` the entries are readable from the WAL file and survive
        /// a process crash. Checkpoints use this call because their own fsynced
        /// checkpoint file makes the WAL sync redundant (see
        /// [`PersistenceEngine::truncate_wal`]). Errors are reported like
        /// [`PersistenceEngine::sync`], including sticky earlier failures.
        pub fn flush_wait(&self) -> Result<(), StorageError> {
            let (notifier, waiter) = FlushNotifier::channel();
            self.sender
                .send(WalMessage::WriteAndNotify(notifier))
                .map_err(|_| self.unavailable())?;
            waiter.wait()
        }

        /// [`PersistenceEngine::sync`] with a timeout.
        ///
        /// Returns `Ok(true)` if the barrier succeeded within the timeout,
        /// `Ok(false)` if the timeout elapsed first (this is *not* a durability
        /// acknowledgement), and `Err` if the barrier failed or the writer
        /// terminated.
        pub fn sync_timeout(&self, timeout: Duration) -> Result<bool, StorageError> {
            let (notifier, waiter) = FlushNotifier::channel();
            self.sender
                .send(WalMessage::FlushAndNotify(notifier))
                .map_err(|_| self.unavailable())?;
            waiter.wait_timeout(timeout)
        }

        /// Truncate this engine's WAL after a checkpoint and keep writing to
        /// the replacement file (#6801).
        ///
        /// **Caller contract:** a checkpoint covering every entry
        /// `<= checkpoint_lsn` must already be durably published. The WAL
        /// itself is only flushed (not fsynced) before truncation; entries
        /// at or below the checkpoint LSN rely on that checkpoint, and every
        /// entry the truncation retains is fsynced before this returns `Ok`.
        ///
        /// Runs on the writer thread, so it is ordered after every entry
        /// already sent: those entries are written and flushed first. Then:
        ///
        /// * if entries newer than `checkpoint_lsn - safety_buffer` remain, the WAL is rewritten
        ///   without the covered entries and durably published (temp file fsync → rename →
        ///   directory fsync, see [`truncate_wal`](crate::wal::truncate_wal)), and the writer is
        ///   reopened on the new file so later appends reach the current WAL pathname;
        /// * if every entry is covered, the file is cut back to its header in place (same inode, so
        ///   the writer keeps appending to the current pathname); the cut is made durable by the
        ///   next barrier, and losing it in a crash is harmless because the removed entries are all
        ///   covered by the caller's (already durable) checkpoint.
        ///
        /// LSN assignment is unaffected.
        ///
        /// Errors are propagated. A failure before the replacement leaves the
        /// old WAL and writer in place. If the writer cannot be reopened after
        /// the replacement, the engine is marked failed and rejects further
        /// writes; every entry acknowledged so far is in the replacement WAL.
        ///
        /// Only file-backed engines (constructed from a path) support this.
        pub fn truncate_wal(
            &self,
            checkpoint_lsn: Lsn,
            safety_buffer: Option<u64>,
        ) -> Result<TruncateResult, StorageError> {
            if self.wal_path.is_none() {
                return Err(StorageError::NotImplemented(
                    "WAL truncation requires a file-backed persistence engine".to_string(),
                ));
            }
            let (reply, rx) = mpsc::sync_channel(1);
            self.sender
                .send(WalMessage::TruncateWal(TruncateRequest {
                    checkpoint_lsn,
                    safety_buffer,
                    reply,
                }))
                .map_err(|_| self.unavailable())?;
            rx.recv().unwrap_or_else(|_| Err(self.unavailable()))
        }

        /// Whether [`PersistenceEngine::sync`] reaches stable storage (true for
        /// file-backed engines, false for in-memory sinks).
        pub fn provides_durable_sync(&self) -> bool {
            self.durable_sync
        }

        /// The torn / corrupt tail that was cut off the existing WAL when this
        /// engine opened it (#6896), or `None` if the WAL ended cleanly. The
        /// discarded bytes were preserved at
        /// [`WalTailRepair::forensic_path`](truncate::WalTailRepair::forensic_path).
        pub fn tail_repair(&self) -> Option<&truncate::WalTailRepair> {
            self.tail_repair.as_ref()
        }

        /// The WAL pathname for a file-backed engine.
        pub fn wal_path(&self) -> Option<&Path> {
            self.wal_path.as_deref()
        }

        /// The terminal writer error, if the writer has failed.
        pub fn writer_error(&self) -> Option<StorageError> {
            self.failure.lock().clone()
        }

        /// Get the next LSN that will be assigned
        pub fn next_lsn(&self) -> Lsn {
            *self.next_lsn.lock()
        }

        /// Get current statistics
        pub fn stats(&self) -> PersistenceStats {
            self.stats.lock().clone()
        }

        /// Get the current durability mode
        pub fn durability_mode(&self) -> DurabilityMode {
            self.config.durability_mode
        }

        /// Get the current configuration
        pub fn config(&self) -> &PersistenceConfig {
            &self.config
        }

        /// Shutdown the persistence engine gracefully
        ///
        /// This writes and syncs all pending entries (a final durability
        /// barrier), waits for the writer thread to terminate, and returns the
        /// barrier's result.
        pub fn shutdown(&mut self) -> Result<(), StorageError> {
            {
                let mut shutdown = self.shutdown.lock();
                if *shutdown {
                    return Ok(());
                }
                *shutdown = true;
            }

            // Signal shutdown
            let (notifier, waiter) = FlushNotifier::channel();
            let sent = self.sender.send(WalMessage::Shutdown(notifier)).is_ok();

            // Wait for thread to finish
            if let Some(handle) = self.handle.take() {
                handle
                    .join()
                    .map_err(|_| StorageError::IoError("WAL writer thread panicked".to_string()))?;
            }

            if sent {
                waiter.wait()
            } else {
                self.check_writer()
            }
        }

        /// Check if the engine has been shut down
        pub fn is_shutdown(&self) -> bool {
            *self.shutdown.lock()
        }
    }

    impl Drop for PersistenceEngine {
        fn drop(&mut self) {
            if let Err(e) = self.shutdown() {
                log::error!("Error during PersistenceEngine shutdown: {}", e);
            }
        }
    }

    /// State owned by the background writer thread.
    struct Worker<W: WalSink> {
        wal_writer: WalWriter<W>,
        wal_version: u32,
        /// Bytes have been written since the last successful storage sync.
        dirty: bool,
        /// A WAL replacement was renamed into place but its directory fsync
        /// failed; retried by the next barrier.
        pending_dir_sync: bool,
        /// Terminal error: once set, entries are dropped and every barrier
        /// fails with it.
        failed: Option<StorageError>,
        /// Shared copy of `failed`, read by the engine to reject new sends.
        failure: Arc<Mutex<Option<StorageError>>>,
        stats: Arc<Mutex<PersistenceStats>>,
        target: Option<FileTarget<W>>,
        batch: Vec<WalEntry>,
        flush_count: usize,
    }

    /// Why a batch is being written (for statistics).
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum FlushKind {
        Count,
        Time,
        Explicit,
        Background,
    }

    impl<W: WalSink> Worker<W> {
        fn run(mut self, receiver: mpsc::Receiver<WalMessage>, flush_interval: Duration) {
            let mut last_flush = Instant::now();
            // A zero interval means "flush immediately": block for the next
            // message instead of spinning on a zero timeout.
            let immediate = flush_interval.is_zero();

            loop {
                let message = if immediate {
                    receiver.recv().map_err(|_| RecvTimeoutError::Disconnected)
                } else {
                    receiver.recv_timeout(flush_interval.saturating_sub(last_flush.elapsed()))
                };

                match message {
                    Ok(WalMessage::Entry(entry)) => {
                        if self.failed.is_some() {
                            // The writer is unusable; the failure is reported
                            // by every barrier and by `send`.
                            continue;
                        }
                        self.batch.push(entry);
                        if self.batch.len() >= self.flush_count {
                            let _ = self.write_batch(FlushKind::Count);
                            last_flush = Instant::now();
                        } else if immediate {
                            let _ = self.write_batch(FlushKind::Time);
                            last_flush = Instant::now();
                        }
                    }
                    Ok(WalMessage::Flush) => {
                        let _ = self.write_batch(FlushKind::Explicit);
                        self.stats.lock().explicit_flushes += 1;
                        last_flush = Instant::now();
                    }
                    Ok(WalMessage::FlushAndNotify(notifier)) => {
                        let result = self.barrier();
                        notifier.complete(result);
                        last_flush = Instant::now();
                    }
                    Ok(WalMessage::WriteAndNotify(notifier)) => {
                        let result = self.write_batch(FlushKind::Explicit);
                        self.stats.lock().explicit_flushes += 1;
                        notifier.complete(result);
                        last_flush = Instant::now();
                    }
                    Ok(WalMessage::TruncateWal(request)) => {
                        let result = self.truncate(request.checkpoint_lsn, request.safety_buffer);
                        let _ = request.reply.try_send(result);
                        last_flush = Instant::now();
                    }
                    Ok(WalMessage::Shutdown(notifier)) => {
                        let result = self.barrier();
                        notifier.complete(result);
                        break;
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        // Time-based flush (no storage sync: Lazy batching)
                        if !self.batch.is_empty() {
                            let _ = self.write_batch(FlushKind::Time);
                            self.stats.lock().time_flushes += 1;
                        }
                        last_flush = Instant::now();
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        // Engine dropped without shutdown: best-effort barrier.
                        if let Err(e) = self.barrier() {
                            log::error!("Final WAL sync failed: {}", e);
                        }
                        break;
                    }
                }
            }

            log::debug!("WAL writer thread shutting down");
        }

        /// Record a terminal failure. Returns the (wrapped) error.
        fn poison(&mut self, error: StorageError) -> StorageError {
            let error = match self.failed.take() {
                Some(existing) => existing,
                None => StorageError::IoError(format!(
                    "WAL writer failed; entries may be lost and further writes are rejected: {}",
                    error
                )),
            };
            log::error!("{}", error);
            self.failed = Some(error.clone());
            *self.failure.lock() = Some(error.clone());
            self.batch.clear();
            error
        }

        /// Append and flush the queued batch. The first v9 batch is synced
        /// as part of publishing the replacement WAL.
        fn write_batch(&mut self, kind: FlushKind) -> Result<(), StorageError> {
            if let Some(e) = &self.failed {
                return Err(e.clone());
            }
            if self.batch.is_empty() {
                return Ok(());
            }

            let entries_count = self.batch.len() as u64;
            let flush_start = Instant::now();

            let mut batch = std::mem::take(&mut self.batch);
            if let Err(e) = self.append_batch(&batch) {
                return Err(self.poison(e));
            }
            batch.clear();
            self.batch = batch;

            let flush_duration = flush_start.elapsed();
            let mut stats = self.stats.lock();
            stats.entries_written += entries_count;
            stats.batches_written += 1;
            // Approximate overhead per entry (actual size varies with content)
            stats.bytes_written += 32 * entries_count;
            if kind == FlushKind::Count {
                stats.count_flushes += 1;
            }
            stats.record_flush_latency(flush_duration);
            Ok(())
        }

        fn append_batch(&mut self, batch: &[WalEntry]) -> Result<(), StorageError> {
            if self.wal_version < WAL_TRIGGER_VERSION
                && batch.iter().any(|entry| {
                    matches!(entry.op, WalOp::PutTrigger { .. } | WalOp::DropTrigger { .. })
                })
            {
                let target = self.target.as_ref().expect("only file-backed WALs start below v9");
                let path = target.path.clone();
                self.wal_writer.flush()?;
                truncate::append_first_trigger_batch(&path, batch)?;
                let next_lsn = batch.last().expect("trigger batch is nonempty").lsn + 1;
                self.reopen(&path, next_lsn)?;
                self.wal_version = WAL_TRIGGER_VERSION;
                self.pending_dir_sync = false;
                return Ok(());
            }

            for entry in batch {
                self.wal_writer.append(entry)?;
            }
            self.dirty = true;
            self.wal_writer.flush()
        }

        /// Durability barrier: write and flush the queued batch, then sync the
        /// sink if anything was written since the last sync (#6774).
        ///
        /// Covers the empty-batch case: entries flushed earlier by a count or
        /// time threshold (or a freshly written header) are still `dirty` and
        /// get synced here.
        fn barrier(&mut self) -> Result<(), StorageError> {
            self.stats.lock().explicit_flushes += 1;
            self.write_batch(FlushKind::Background)?;

            if self.pending_dir_sync {
                if let Some(target) = &self.target {
                    durable_fs::sync_dir(&durable_fs::parent_dir(&target.path))?;
                }
                self.pending_dir_sync = false;
            }

            if self.dirty {
                if let Err(e) = self.wal_writer.sync() {
                    return Err(self.poison(e));
                }
                self.dirty = false;
                self.stats.lock().durable_syncs += 1;
            }
            Ok(())
        }

        /// Truncate the live WAL and redirect the writer to the replacement.
        fn truncate(
            &mut self,
            checkpoint_lsn: Lsn,
            safety_buffer: Option<u64>,
        ) -> Result<TruncateResult, StorageError> {
            let path = match &self.target {
                Some(target) => target.path.clone(),
                None => {
                    return Err(StorageError::NotImplemented(
                        "WAL truncation requires a file-backed persistence engine".to_string(),
                    ))
                }
            };

            // Everything already sent must reach the file before it is read
            // back and rewritten. A flush is enough — no WAL fsync here: the
            // caller's checkpoint (fsynced and published before this call)
            // covers every entry `<= checkpoint_lsn`, and every entry this
            // truncation *keeps* is made durable below before success is
            // acknowledged:
            //   * Renamed: retained entries are copied into a temp file that is fsynced before the
            //     rename (plus a directory fsync).
            //   * TruncatedInPlace: nothing is retained.
            //   * Unchanged with retained entries: explicit barrier below.
            // This removes one fsync from the CLI's per-statement checkpoint.
            self.write_batch(FlushKind::Explicit)?;
            if self.pending_dir_sync {
                durable_fs::sync_dir(&durable_fs::parent_dir(&path))?;
                self.pending_dir_sync = false;
            }

            match truncate::truncate_wal_tracked(&path, checkpoint_lsn, safety_buffer, true) {
                Ok((result, WalReplacement::Renamed)) => {
                    // `path` now names a new inode: stop writing to the old,
                    // unlinked one (#6801). The retained tail was fsynced in
                    // the replacement before the rename.
                    self.reopen(&path, self.wal_writer.next_lsn()).map_err(|e| self.poison(e))?;
                    Ok(result)
                }
                Ok((result, WalReplacement::TruncatedInPlace)) => {
                    // Same inode, cut back to its header; our O_APPEND handle
                    // keeps appending at the new end. The size change is
                    // covered by the next barrier's sync.
                    self.dirty = true;
                    Ok(result)
                }
                Ok((result, WalReplacement::Unchanged)) => {
                    // Nothing removed, so entries above the cutoff remain in
                    // the old file, possibly only flushed: sync them before
                    // acknowledging.
                    if result.entries_kept > 0 {
                        self.barrier()?;
                    }
                    Ok(result)
                }
                Err(e) if e.replaced => {
                    // The rename happened but its directory fsync failed. The
                    // writer must still follow the new file; the directory
                    // sync is retried by the next barrier.
                    self.reopen(&path, self.wal_writer.next_lsn()).map_err(|e| self.poison(e))?;
                    self.pending_dir_sync = true;
                    Err(e.error)
                }
                Err(e) => Err(e.error),
            }
        }

        /// Point the writer at the replaced WAL pathname and restore its LSN.
        fn reopen(&mut self, path: &Path, next_lsn: Lsn) -> Result<(), StorageError> {
            let reopened = match &self.target {
                Some(target) => (target.reopen)(path).map_err(|e| {
                    StorageError::IoError(format!(
                        "Failed to reopen WAL {} after replacement: {}",
                        path.display(),
                        e
                    ))
                }),
                None => Err(StorageError::NotImplemented(
                    "WAL reopen requires a file-backed persistence engine".to_string(),
                )),
            };
            self.wal_writer = WalWriter::open(reopened?, next_lsn)?;
            // The replacement file was fsynced before it was renamed.
            self.dirty = false;
            Ok(())
        }
    }

    /// Get current timestamp in milliseconds since epoch
    fn current_timestamp_ms() -> u64 {
        use instant::SystemTime;
        SystemTime::now()
            .duration_since(instant::SystemTime::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
}

// ============================================================================
// WASM (no-op/buffered) Implementation
// ============================================================================

#[cfg(target_arch = "wasm32")]
mod wasm {
    use std::sync::{Arc, Mutex};

    use super::*;

    /// Flush completion notifier (no-op for WASM: there is no writer thread)
    #[derive(Debug, Clone, Default)]
    pub struct FlushNotifier;

    /// Caller side of a (no-op) WASM barrier
    #[derive(Debug, Clone, Default)]
    pub struct FlushWaiter;

    impl FlushNotifier {
        /// Create a connected notifier/waiter pair.
        pub fn channel() -> (FlushNotifier, FlushWaiter) {
            (FlushNotifier, FlushWaiter)
        }

        /// Report the barrier's result (no-op).
        pub fn complete(self, _result: Result<(), StorageError>) {}
    }

    impl FlushWaiter {
        /// Wait for the barrier (completes immediately).
        pub fn wait(self) -> Result<(), StorageError> {
            Ok(())
        }
    }

    /// Statistics about the persistence engine (WASM version)
    #[derive(Debug, Clone, Default)]
    pub struct PersistenceStats {
        /// Total entries sent to the engine
        pub entries_sent: u64,
        /// Total entries written to disk
        pub entries_written: u64,
        /// Total batches written
        pub batches_written: u64,
        /// Total bytes written
        pub bytes_written: u64,
        /// Number of time-based flushes
        pub time_flushes: u64,
        /// Number of count-based flushes
        pub count_flushes: u64,
        /// Number of explicit flushes
        pub explicit_flushes: u64,
        /// Number of storage-level syncs (always 0 for WASM)
        pub durable_syncs: u64,
        /// Number of entries discarded in volatile mode
        pub volatile_discards: u64,
        /// Number of sync-on-commit flushes (Durable/Paranoid mode)
        pub commit_syncs: u64,
        /// Number of sync-on-op flushes (Paranoid mode only)
        pub op_syncs: u64,
        /// Average flush latency in microseconds (always 0 for WASM)
        pub avg_flush_latency_us: u64,
        /// Maximum flush latency in microseconds (always 0 for WASM)
        pub max_flush_latency_us: u64,
        /// Number of pending entries in channel (snapshot)
        pub pending_entries: u64,
    }

    /// Persistence engine for WASM (buffered, no background thread)
    ///
    /// In WASM, we can't spawn threads, so this implementation buffers
    /// entries in memory. In a real browser environment, you would
    /// periodically flush to IndexedDB or the Origin Private File System.
    pub struct PersistenceEngine {
        /// Buffered entries
        buffer: Arc<Mutex<Vec<WalEntry>>>,
        /// Statistics
        stats: Arc<Mutex<PersistenceStats>>,
        /// Next LSN to assign
        next_lsn: Arc<Mutex<Lsn>>,
        /// Configuration
        config: PersistenceConfig,
    }

    impl std::fmt::Debug for PersistenceEngine {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("PersistenceEngine")
                .field("next_lsn", &*self.next_lsn.lock().unwrap())
                .field("buffer_len", &self.buffer.lock().unwrap().len())
                .field("config", &self.config)
                .finish_non_exhaustive()
        }
    }

    impl PersistenceEngine {
        /// Create a new WASM persistence engine
        pub fn new(config: PersistenceConfig) -> Result<Self, StorageError> {
            Ok(Self {
                buffer: Arc::new(Mutex::new(Vec::with_capacity(config.flush_count))),
                stats: Arc::new(Mutex::new(PersistenceStats::default())),
                next_lsn: Arc::new(Mutex::new(1u64)),
                config,
            })
        }

        /// Send a WAL operation to be persisted
        ///
        /// In volatile mode, entries are not buffered.
        pub fn send(&self, op: WalOp) -> Result<Lsn, StorageError> {
            let lsn = {
                let mut next_lsn = self.next_lsn.lock().unwrap();
                let lsn = *next_lsn;
                *next_lsn += 1;
                lsn
            };

            // In volatile mode, skip buffering
            if !self.config.writes_wal() {
                self.stats.lock().unwrap().volatile_discards += 1;
                return Ok(lsn);
            }

            let timestamp_ms = current_timestamp_ms();
            let entry = WalEntry::new(lsn, timestamp_ms, op);

            {
                let mut buffer = self.buffer.lock().unwrap();
                buffer.push(entry);
            }

            self.stats.lock().unwrap().entries_sent += 1;

            Ok(lsn)
        }

        /// Send a pre-built WAL entry to be persisted
        ///
        /// In volatile mode, entries are not buffered.
        pub fn send_entry(&self, entry: WalEntry) -> Result<Lsn, StorageError> {
            let lsn = entry.lsn;

            {
                let mut next_lsn = self.next_lsn.lock().unwrap();
                if entry.lsn >= *next_lsn {
                    *next_lsn = entry.lsn + 1;
                }
            }

            // In volatile mode, skip buffering
            if !self.config.writes_wal() {
                self.stats.lock().unwrap().volatile_discards += 1;
                return Ok(lsn);
            }

            {
                let mut buffer = self.buffer.lock().unwrap();
                buffer.push(entry);
            }

            self.stats.lock().unwrap().entries_sent += 1;

            Ok(lsn)
        }

        /// Trigger a flush (no-op in WASM - would need async to IndexedDB)
        pub fn flush(&self) -> Result<(), StorageError> {
            // In a real implementation, this would schedule an async write
            // to IndexedDB or OPFS
            log::debug!("WASM flush requested (buffered only)");
            Ok(())
        }

        /// Sync (no-op in WASM). Entries stay in memory: this is never a
        /// durability acknowledgement, see `provides_durable_sync`.
        pub fn sync(&self) -> Result<(), StorageError> {
            self.flush()
        }

        /// Always `false`: the WASM engine buffers entries in memory only.
        pub fn provides_durable_sync(&self) -> bool {
            false
        }

        /// Get the next LSN that will be assigned
        pub fn next_lsn(&self) -> Lsn {
            *self.next_lsn.lock().unwrap()
        }

        /// Get current statistics
        pub fn stats(&self) -> PersistenceStats {
            self.stats.lock().unwrap().clone()
        }

        /// Get the current durability mode
        pub fn durability_mode(&self) -> DurabilityMode {
            self.config.durability_mode
        }

        /// Get the current configuration
        pub fn config(&self) -> &PersistenceConfig {
            &self.config
        }

        /// Get buffered entries (WASM-specific)
        pub fn buffered_entries(&self) -> Vec<WalEntry> {
            self.buffer.lock().unwrap().clone()
        }

        /// Clear buffered entries (WASM-specific)
        pub fn clear_buffer(&self) -> Vec<WalEntry> {
            let mut buffer = self.buffer.lock().unwrap();
            std::mem::take(&mut *buffer)
        }

        /// Shutdown (no-op in WASM)
        pub fn shutdown(&mut self) -> Result<(), StorageError> {
            Ok(())
        }

        /// Check if the engine has been shut down (always false for WASM)
        pub fn is_shutdown(&self) -> bool {
            false
        }
    }

    /// Get current timestamp in milliseconds since epoch
    fn current_timestamp_ms() -> u64 {
        use instant::SystemTime;
        SystemTime::now()
            .duration_since(instant::SystemTime::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
}

// ============================================================================
// Public API (platform-agnostic)
// ============================================================================

#[cfg(not(target_arch = "wasm32"))]
pub use native::{
    FlushNotifier, FlushWaiter, PersistenceEngine, PersistenceStats, TruncateRequest,
};
#[cfg(target_arch = "wasm32")]
pub use wasm::{FlushNotifier, FlushWaiter, PersistenceEngine, PersistenceStats};

#[cfg(test)]
mod tests {
    use std::{io::Cursor, time::Duration};

    use vibesql_types::SqlValue;

    use super::*;

    #[test]
    fn test_persistence_engine_create() {
        let buf = Vec::new();
        let cursor = Cursor::new(buf);

        let engine = PersistenceEngine::with_writer(cursor, PersistenceConfig::default()).unwrap();

        assert_eq!(engine.next_lsn(), 1);
        assert!(!engine.is_shutdown());
    }

    #[test]
    fn test_send_entry() {
        let buf = Vec::new();
        let cursor = Cursor::new(buf);

        let engine = PersistenceEngine::with_writer(cursor, PersistenceConfig::default()).unwrap();

        let lsn = engine
            .send(WalOp::Insert {
                table_id: 1,
                table_name: "main.t".to_string(),
                row_id: 100,
                values: vec![SqlValue::Integer(42)],
                rowid: None,
            })
            .unwrap();

        assert_eq!(lsn, 1);
        assert_eq!(engine.next_lsn(), 2);

        let stats = engine.stats();
        assert_eq!(stats.entries_sent, 1);
    }

    #[test]
    fn test_send_multiple_entries() {
        let buf = Vec::new();
        let cursor = Cursor::new(buf);

        let engine = PersistenceEngine::with_writer(cursor, PersistenceConfig::default()).unwrap();

        for i in 1..=10 {
            let lsn = engine
                .send(WalOp::Insert {
                    table_id: 1,
                    table_name: "main.t".to_string(),
                    row_id: i as u64,
                    values: vec![SqlValue::Integer(i)],
                    rowid: None,
                })
                .unwrap();
            assert_eq!(lsn, i as u64);
        }

        assert_eq!(engine.next_lsn(), 11);
        assert_eq!(engine.stats().entries_sent, 10);
    }

    #[test]
    fn test_sync_flushes_entries() {
        let buf = Vec::new();
        let cursor = Cursor::new(buf);

        let mut engine =
            PersistenceEngine::with_writer(cursor, PersistenceConfig::default()).unwrap();

        // Send some entries
        for i in 1..=5 {
            engine
                .send(WalOp::Insert {
                    table_id: 1,
                    table_name: "main.t".to_string(),
                    row_id: i as u64,
                    values: vec![SqlValue::Integer(i)],
                    rowid: None,
                })
                .unwrap();
        }

        // Sync should flush all entries
        engine.sync().unwrap();

        let stats = engine.stats();
        assert_eq!(stats.entries_sent, 5);
        assert!(stats.entries_written >= 5);

        engine.shutdown().unwrap();
    }

    #[test]
    fn test_shutdown_flushes_pending() {
        let buf = Vec::new();
        let cursor = Cursor::new(buf);

        let mut engine =
            PersistenceEngine::with_writer(cursor, PersistenceConfig::default()).unwrap();

        // Send entries without explicit sync
        for i in 1..=3 {
            engine
                .send(WalOp::Insert {
                    table_id: 1,
                    table_name: "main.t".to_string(),
                    row_id: i as u64,
                    values: vec![SqlValue::Integer(i)],
                    rowid: None,
                })
                .unwrap();
        }

        // Shutdown should flush pending entries
        engine.shutdown().unwrap();

        assert!(engine.is_shutdown());
    }

    #[test]
    fn test_config_defaults() {
        let config = PersistenceConfig::default();
        assert_eq!(config.channel_capacity, DEFAULT_CHANNEL_CAPACITY);
        assert_eq!(config.flush_interval_ms, DEFAULT_FLUSH_INTERVAL_MS);
        assert_eq!(config.flush_count, DEFAULT_FLUSH_COUNT);
    }

    #[test]
    fn test_flush_non_blocking() {
        let buf = Vec::new();
        let cursor = Cursor::new(buf);

        let engine = PersistenceEngine::with_writer(cursor, PersistenceConfig::default()).unwrap();

        engine
            .send(WalOp::Insert {
                table_id: 1,
                table_name: "main.t".to_string(),
                row_id: 1,
                values: vec![SqlValue::Integer(1)],
                rowid: None,
            })
            .unwrap();

        // Flush should return immediately
        engine.flush().unwrap();
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn test_sync_with_timeout() {
        let buf = Vec::new();
        let cursor = Cursor::new(buf);

        let mut engine =
            PersistenceEngine::with_writer(cursor, PersistenceConfig::default()).unwrap();

        engine
            .send(WalOp::Insert {
                table_id: 1,
                table_name: "main.t".to_string(),
                row_id: 1,
                values: vec![SqlValue::Integer(1)],
                rowid: None,
            })
            .unwrap();

        // Should complete within timeout
        let completed = engine.sync_timeout(Duration::from_secs(5)).unwrap();
        assert!(completed);

        engine.shutdown().unwrap();
    }

    #[test]
    fn test_count_based_flush() {
        let buf = Vec::new();
        let cursor = Cursor::new(buf);

        // Set a low flush count to trigger count-based flush
        let config = PersistenceConfig { flush_count: 5, ..Default::default() };

        let mut engine = PersistenceEngine::with_writer(cursor, config).unwrap();

        // Send more than flush_count entries
        for i in 1..=10 {
            engine
                .send(WalOp::Insert {
                    table_id: 1,
                    table_name: "main.t".to_string(),
                    row_id: i as u64,
                    values: vec![SqlValue::Integer(i)],
                    rowid: None,
                })
                .unwrap();
        }

        // Give the writer thread time to process
        std::thread::sleep(Duration::from_millis(100));

        let stats = engine.stats();
        // Should have triggered at least one count-based flush
        assert!(stats.count_flushes >= 1);

        engine.shutdown().unwrap();
    }

    #[test]
    fn test_flush_latency_tracking() {
        let buf = Vec::new();
        let cursor = Cursor::new(buf);

        let mut engine =
            PersistenceEngine::with_writer(cursor, PersistenceConfig::default()).unwrap();

        // Send some entries
        for i in 1..=5 {
            engine
                .send(WalOp::Insert {
                    table_id: 1,
                    table_name: "main.t".to_string(),
                    row_id: i as u64,
                    values: vec![SqlValue::Integer(i)],
                    rowid: None,
                })
                .unwrap();
        }

        // Sync to trigger a flush
        engine.sync().unwrap();

        let stats = engine.stats();

        // Latency should be recorded (at least one sample)
        // avg and max should be > 0 since we did at least one flush
        assert!(
            stats.avg_flush_latency_us > 0 || stats.max_flush_latency_us > 0,
            "Flush latency should be recorded after sync"
        );

        // Max should be >= avg
        assert!(
            stats.max_flush_latency_us >= stats.avg_flush_latency_us,
            "Max latency should be >= avg latency"
        );

        engine.shutdown().unwrap();
    }

    #[test]
    fn test_flush_latency_max_tracking() {
        let buf = Vec::new();
        let cursor = Cursor::new(buf);

        // Use low flush count to trigger multiple flushes
        let config = PersistenceConfig { flush_count: 2, ..Default::default() };

        let mut engine = PersistenceEngine::with_writer(cursor, config).unwrap();

        // Send enough entries to trigger multiple flushes
        for i in 1..=10 {
            engine
                .send(WalOp::Insert {
                    table_id: 1,
                    table_name: "main.t".to_string(),
                    row_id: i as u64,
                    values: vec![SqlValue::Integer(i)],
                    rowid: None,
                })
                .unwrap();
        }

        // Give writer thread time to process
        std::thread::sleep(Duration::from_millis(100));

        // Final sync to ensure all entries flushed
        engine.sync().unwrap();

        let stats = engine.stats();

        // Multiple flushes should have occurred
        assert!(stats.batches_written >= 1, "At least one batch should have been written");

        // Latency metrics should be populated
        // Note: On very fast systems, latency could be 0 microseconds
        // so we just verify the tracking doesn't break
        assert!(
            stats.max_flush_latency_us >= stats.avg_flush_latency_us,
            "Max latency ({}) should be >= avg latency ({})",
            stats.max_flush_latency_us,
            stats.avg_flush_latency_us
        );

        engine.shutdown().unwrap();
    }

    #[test]
    fn test_volatile_mode_discards_entries() {
        let buf = Vec::new();
        let cursor = Cursor::new(buf);

        // Create engine in volatile mode
        let config = PersistenceConfig::volatile();
        let mut engine = PersistenceEngine::with_writer(cursor, config).unwrap();

        // Send some entries
        for i in 1..=5 {
            let lsn = engine
                .send(WalOp::Insert {
                    table_id: 1,
                    table_name: "main.t".to_string(),
                    row_id: i as u64,
                    values: vec![SqlValue::Integer(i)],
                    rowid: None,
                })
                .unwrap();
            // LSNs should still be assigned
            assert_eq!(lsn, i as u64);
        }

        // Check stats - entries should be discarded, not sent
        let stats = engine.stats();
        assert_eq!(stats.volatile_discards, 5);
        assert_eq!(stats.entries_sent, 0);

        // Verify mode
        assert_eq!(engine.durability_mode(), DurabilityMode::Volatile);
        assert!(!engine.config().writes_wal());

        engine.shutdown().unwrap();
    }

    #[test]
    fn test_lazy_mode_sends_entries() {
        let buf = Vec::new();
        let cursor = Cursor::new(buf);

        // Create engine in lazy mode (default)
        let config = PersistenceConfig::lazy();
        let mut engine = PersistenceEngine::with_writer(cursor, config).unwrap();

        // Send some entries
        for i in 1..=3 {
            engine
                .send(WalOp::Insert {
                    table_id: 1,
                    table_name: "main.t".to_string(),
                    row_id: i as u64,
                    values: vec![SqlValue::Integer(i)],
                    rowid: None,
                })
                .unwrap();
        }

        // Check stats - entries should be sent
        let stats = engine.stats();
        assert_eq!(stats.entries_sent, 3);
        assert_eq!(stats.volatile_discards, 0);

        // Verify mode
        assert_eq!(engine.durability_mode(), DurabilityMode::Lazy);
        assert!(engine.config().writes_wal());
        assert!(!engine.config().sync_on_commit());

        engine.shutdown().unwrap();
    }

    #[test]
    fn test_config_presets() {
        // Volatile mode
        let volatile = PersistenceConfig::volatile();
        assert_eq!(volatile.durability_mode, DurabilityMode::Volatile);
        assert!(!volatile.writes_wal());

        // Lazy mode
        let lazy = PersistenceConfig::lazy();
        assert_eq!(lazy.durability_mode, DurabilityMode::Lazy);
        assert!(lazy.writes_wal());
        assert!(!lazy.sync_on_commit());

        // Durable mode
        let durable = PersistenceConfig::durable();
        assert_eq!(durable.durability_mode, DurabilityMode::Durable);
        assert!(durable.writes_wal());
        assert!(durable.sync_on_commit());
        assert!(!durable.sync_on_every_op());

        // Paranoid mode
        let paranoid = PersistenceConfig::paranoid();
        assert_eq!(paranoid.durability_mode, DurabilityMode::Paranoid);
        assert!(paranoid.writes_wal());
        assert!(paranoid.sync_on_commit());
        assert!(paranoid.sync_on_every_op());
    }

    #[test]
    fn test_config_from_durability_config() {
        use crate::wal::durability::DurabilityConfig;

        let dur_config = DurabilityConfig::durable();
        let config = PersistenceConfig::from_durability_config(&dur_config);

        assert_eq!(config.durability_mode, DurabilityMode::Durable);
        assert_eq!(config.flush_interval_ms, dur_config.wal_flush_interval_ms);
        assert_eq!(config.flush_count, dur_config.wal_flush_batch_size);
    }

    #[test]
    fn test_durability_mode_getter() {
        // Test each mode
        for (mode, config) in [
            (DurabilityMode::Volatile, PersistenceConfig::volatile()),
            (DurabilityMode::Lazy, PersistenceConfig::lazy()),
            (DurabilityMode::Durable, PersistenceConfig::durable()),
            (DurabilityMode::Paranoid, PersistenceConfig::paranoid()),
        ] {
            let buf: Vec<u8> = Vec::new();
            let cursor = Cursor::new(buf);
            let mut engine = PersistenceEngine::with_writer(cursor, config).unwrap();
            assert_eq!(engine.durability_mode(), mode);
            engine.shutdown().unwrap();
        }
    }
}

// ============================================================================
// Durability barrier tests (#6774) and live-WAL truncation tests (#6801)
// ============================================================================

#[cfg(all(test, not(target_arch = "wasm32")))]
mod durability_tests {
    use std::{
        io::{self, Seek, SeekFrom, Write},
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc, Condvar, Mutex,
        },
        thread,
        time::{Duration, Instant},
    };

    use vibesql_types::SqlValue;

    use super::*;
    use crate::wal::writer::WalSink;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Event {
        Write,
        Flush,
        Sync,
    }

    /// Shared control/recording state for [`RecordingSink`].
    #[derive(Default)]
    struct Probe {
        events: Mutex<Vec<Event>>,
        fail_write: AtomicBool,
        fail_flush: AtomicBool,
        fail_sync: AtomicBool,
        /// When true, `sync_durable` blocks until the gate is opened.
        gate_closed: Mutex<bool>,
        gate: Condvar,
        sync_entered: AtomicBool,
    }

    impl Probe {
        fn events(&self) -> Vec<Event> {
            self.events.lock().unwrap().clone()
        }

        fn count(&self, ev: Event) -> usize {
            self.events().iter().filter(|e| **e == ev).count()
        }

        fn close_gate(&self) {
            *self.gate_closed.lock().unwrap() = true;
        }

        fn open_gate(&self) {
            *self.gate_closed.lock().unwrap() = false;
            self.gate.notify_all();
        }
    }

    /// Deterministic sink that records write/flush/sync ordering and can
    /// inject failures or block inside the storage sync.
    struct RecordingSink {
        probe: Arc<Probe>,
        len: u64,
    }

    impl RecordingSink {
        fn new() -> (Self, Arc<Probe>) {
            let probe = Arc::new(Probe::default());
            (Self { probe: probe.clone(), len: 0 }, probe)
        }
    }

    impl Write for RecordingSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.probe.fail_write.load(Ordering::SeqCst) {
                return Err(io::Error::other("injected write failure"));
            }
            self.probe.events.lock().unwrap().push(Event::Write);
            self.len += buf.len() as u64;
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.probe.fail_flush.load(Ordering::SeqCst) {
                return Err(io::Error::other("injected flush failure"));
            }
            self.probe.events.lock().unwrap().push(Event::Flush);
            Ok(())
        }
    }

    impl Seek for RecordingSink {
        fn seek(&mut self, _pos: SeekFrom) -> io::Result<u64> {
            Ok(self.len)
        }
    }

    impl WalSink for RecordingSink {
        fn sync_durable(&mut self) -> io::Result<()> {
            self.flush()?;
            self.probe.sync_entered.store(true, Ordering::SeqCst);
            {
                let mut closed = self.probe.gate_closed.lock().unwrap();
                while *closed {
                    closed = self.probe.gate.wait(closed).unwrap();
                }
            }
            if self.probe.fail_sync.load(Ordering::SeqCst) {
                return Err(io::Error::other("injected sync failure"));
            }
            self.probe.events.lock().unwrap().push(Event::Sync);
            Ok(())
        }

        fn provides_durable_sync(&self) -> bool {
            true
        }
    }

    fn insert_op(i: i64) -> WalOp {
        WalOp::Insert {
            table_id: 1,
            table_name: "main.t".to_string(),
            row_id: i as u64,
            values: vec![SqlValue::Integer(i)],
            rowid: None,
        }
    }

    /// Config with no automatic flushing, so only explicit barriers write.
    fn manual_config() -> PersistenceConfig {
        PersistenceConfig {
            flush_interval_ms: 60_000,
            flush_count: 1_000_000,
            ..Default::default()
        }
    }

    fn wait_until(mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !cond() {
            assert!(Instant::now() < deadline, "condition not reached within 10s");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn test_sync_orders_write_then_flush_then_storage_sync() {
        let (sink, probe) = RecordingSink::new();
        let engine = PersistenceEngine::with_writer(sink, manual_config()).unwrap();
        engine.send(insert_op(1)).unwrap();
        engine.sync().unwrap();

        let events = probe.events();
        let last_write = events.iter().rposition(|e| *e == Event::Write).unwrap();
        let last_flush = events.iter().rposition(|e| *e == Event::Flush).unwrap();
        let sync = events.iter().position(|e| *e == Event::Sync).unwrap();
        assert!(last_write < last_flush, "flush must follow the entry write: {events:?}");
        assert!(last_flush < sync, "storage sync must follow the flush: {events:?}");
        assert_eq!(*events.last().unwrap(), Event::Sync, "ack only after sync: {events:?}");
        assert!(engine.provides_durable_sync());
    }

    #[test]
    fn test_sync_does_not_return_before_storage_sync_completes() {
        let (sink, probe) = RecordingSink::new();
        let engine = Arc::new(PersistenceEngine::with_writer(sink, manual_config()).unwrap());
        engine.send(insert_op(1)).unwrap();
        probe.close_gate();

        let done = Arc::new(AtomicBool::new(false));
        let handle = {
            let engine = engine.clone();
            let done = done.clone();
            thread::spawn(move || {
                let r = engine.sync();
                done.store(true, Ordering::SeqCst);
                r
            })
        };

        wait_until(|| probe.sync_entered.load(Ordering::SeqCst));
        thread::sleep(Duration::from_millis(50));
        assert!(!done.load(Ordering::SeqCst), "sync() returned while the fsync was blocked");

        // A timed barrier queued behind the blocked one times out: that is
        // neither an acknowledgement nor an I/O error.
        assert!(!engine.sync_timeout(Duration::from_millis(20)).unwrap());

        probe.open_gate();
        handle.join().unwrap().unwrap();
        assert!(done.load(Ordering::SeqCst));
    }

    #[test]
    fn test_header_only_wal_barrier_syncs() {
        let (sink, probe) = RecordingSink::new();
        let engine = PersistenceEngine::with_writer(sink, manual_config()).unwrap();
        // No entries at all: the freshly written header still needs a sync.
        engine.sync().unwrap();
        assert_eq!(probe.count(Event::Sync), 1);
        assert_eq!(engine.stats().durable_syncs, 1);

        // Nothing new since the last sync: no redundant fsync.
        engine.sync().unwrap();
        assert_eq!(probe.count(Event::Sync), 1);
    }

    #[test]
    fn test_empty_batch_barrier_after_count_flush_still_syncs() {
        let (sink, probe) = RecordingSink::new();
        let config =
            PersistenceConfig { flush_interval_ms: 60_000, flush_count: 1, ..Default::default() };
        let engine = PersistenceEngine::with_writer(sink, config).unwrap();
        engine.sync().unwrap(); // header
        let syncs_before = probe.count(Event::Sync);

        engine.send(insert_op(1)).unwrap();
        // The count threshold flushes the entry, emptying the batch, before
        // the explicit barrier arrives.
        wait_until(|| engine.stats().entries_written == 1);
        assert_eq!(probe.count(Event::Sync), syncs_before, "count flush must not fsync");

        engine.sync().unwrap();
        assert_eq!(
            probe.count(Event::Sync),
            syncs_before + 1,
            "an explicit barrier over an already-flushed (empty) batch must still sync"
        );
    }

    #[test]
    fn test_lazy_time_flush_does_not_fsync() {
        let (sink, probe) = RecordingSink::new();
        let config = PersistenceConfig { flush_interval_ms: 5, ..PersistenceConfig::lazy() };
        let mut engine = PersistenceEngine::with_writer(sink, config).unwrap();
        for i in 1..=10 {
            engine.send(insert_op(i)).unwrap();
        }
        wait_until(|| engine.stats().entries_written == 10);
        assert_eq!(probe.count(Event::Sync), 0, "Lazy batching must not pay for fsync");
        assert_eq!(engine.stats().durable_syncs, 0);
        engine.shutdown().unwrap();
        assert_eq!(probe.count(Event::Sync), 1, "shutdown performs a final barrier");
    }

    #[test]
    fn test_sync_failure_is_reported_and_sticky() {
        let (sink, probe) = RecordingSink::new();
        let engine = PersistenceEngine::with_writer(sink, manual_config()).unwrap();
        engine.send(insert_op(1)).unwrap();
        probe.fail_sync.store(true, Ordering::SeqCst);
        assert!(engine.sync().is_err(), "a failed fsync must not be acknowledged");

        // The device "recovers", but the lost barrier must stay visible.
        probe.fail_sync.store(false, Ordering::SeqCst);
        assert!(engine.sync().is_err(), "a later barrier must not hide the earlier failure");
        assert!(engine.sync_timeout(Duration::from_secs(5)).is_err());
        assert!(engine.send(insert_op(2)).is_err(), "a failed writer rejects further writes");
        assert!(engine.writer_error().is_some());
    }

    #[test]
    fn test_append_failure_in_automatic_batch_fails_later_barriers() {
        let (sink, probe) = RecordingSink::new();
        let config =
            PersistenceConfig { flush_interval_ms: 60_000, flush_count: 1, ..Default::default() };
        let engine = PersistenceEngine::with_writer(sink, config).unwrap();
        engine.sync().unwrap();

        probe.fail_write.store(true, Ordering::SeqCst);
        // BufWriter-less sink: the append itself fails inside the count flush.
        engine.send(insert_op(1)).unwrap();
        wait_until(|| engine.writer_error().is_some());
        probe.fail_write.store(false, Ordering::SeqCst);

        assert!(engine.sync().is_err());
        assert!(engine.sync_timeout(Duration::from_secs(5)).is_err());
        assert!(engine.send(insert_op(2)).is_err());
    }

    #[test]
    fn test_flush_failure_fails_barrier() {
        let (sink, probe) = RecordingSink::new();
        let engine = PersistenceEngine::with_writer(sink, manual_config()).unwrap();
        engine.send(insert_op(1)).unwrap();
        probe.fail_flush.store(true, Ordering::SeqCst);
        assert!(engine.sync().is_err());
        probe.fail_flush.store(false, Ordering::SeqCst);
        assert!(engine.sync().is_err(), "flush failure is sticky");
    }

    #[test]
    fn test_writer_initialization_failure_is_returned_by_constructor() {
        let (sink, probe) = RecordingSink::new();
        probe.fail_write.store(true, Ordering::SeqCst);
        // Header write fails: the constructor reports it instead of spawning a
        // writer whose barriers could hang or silently succeed.
        assert!(PersistenceEngine::with_writer(sink, manual_config()).is_err());
    }

    #[test]
    fn test_shutdown_reports_barrier_failure() {
        let (sink, probe) = RecordingSink::new();
        let mut engine = PersistenceEngine::with_writer(sink, manual_config()).unwrap();
        engine.send(insert_op(1)).unwrap();
        probe.fail_sync.store(true, Ordering::SeqCst);
        assert!(engine.shutdown().is_err());
    }

    #[test]
    fn test_in_memory_sink_does_not_claim_durability() {
        let engine =
            PersistenceEngine::with_writer(std::io::Cursor::new(Vec::new()), manual_config())
                .unwrap();
        assert!(!engine.provides_durable_sync());
        assert!(engine.wal_path().is_none());
        assert!(matches!(engine.truncate_wal(1, Some(0)), Err(StorageError::NotImplemented(_))));
    }

    #[test]
    fn test_file_engine_claims_durability_and_syncs_new_wal() {
        let dir = tempfile::TempDir::new().unwrap();
        let wal_path = dir.path().join("fresh.wal");
        let engine = PersistenceEngine::new(&wal_path, manual_config()).unwrap();
        assert!(engine.provides_durable_sync());
        assert_eq!(engine.wal_path(), Some(wal_path.as_path()));
        engine.sync().unwrap();
        assert_eq!(engine.stats().durable_syncs, 1);
        assert_eq!(
            std::fs::metadata(&wal_path).unwrap().len(),
            crate::wal::format::WAL_HEADER_SIZE as u64
        );
    }

    #[test]
    fn test_durable_transaction_commit_syncs_before_returning() {
        use vibesql_catalog::{ColumnSchema, TableSchema};
        use vibesql_types::DataType;

        use crate::{wal::TransactionDurability, Database};

        let (sink, probe) = RecordingSink::new();
        let mut db = Database::new();
        db.enable_persistence(PersistenceEngine::with_writer(sink, manual_config()).unwrap());
        db.create_table(TableSchema::new(
            "t".to_string(),
            vec![ColumnSchema::new("id".to_string(), DataType::Integer, false)],
        ))
        .unwrap();

        db.begin_transaction_with_durability(TransactionDurability::ForceDurable).unwrap();
        db.insert_row("t", crate::Row::new(vec![SqlValue::Integer(1)])).unwrap();
        let syncs_before = probe.count(Event::Sync);
        db.commit_transaction().unwrap();
        assert_eq!(probe.count(Event::Sync), syncs_before + 1, "durable commit must fsync");
        assert_eq!(*probe.events().last().unwrap(), Event::Sync);

        // A failing fsync surfaces as a commit error (it is not acknowledged).
        db.begin_transaction_with_durability(TransactionDurability::ForceDurable).unwrap();
        db.insert_row("t", crate::Row::new(vec![SqlValue::Integer(2)])).unwrap();
        probe.fail_sync.store(true, Ordering::SeqCst);
        assert!(db.commit_transaction().is_err());
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod live_truncation_tests {
    use std::{
        fs::File,
        io::BufReader,
        path::{Path, PathBuf},
    };

    use tempfile::TempDir;
    use vibesql_catalog::{ColumnSchema, TableSchema};
    use vibesql_types::{DataType, SqlValue};

    use super::*;
    use crate::{
        wal::{
            durable_fs::{arm_fail_point, syncs_under, FailPoint},
            entry::WalOp,
            reader::WalReader,
            CheckpointWriter, RecoveryManager,
        },
        Database,
    };

    struct Fixture {
        _dir: TempDir,
        dir: PathBuf,
        wal_path: PathBuf,
        checkpoint_dir: PathBuf,
        checkpoints: CheckpointWriter,
        db: Database,
    }

    fn fixture(config: PersistenceConfig) -> Fixture {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        let wal_path = dir.join("live.wal");
        let checkpoint_dir = dir.join("checkpoints");
        let checkpoints = CheckpointWriter::new(&checkpoint_dir).unwrap();
        let mut db = Database::new();
        db.enable_persistence(PersistenceEngine::new(&wal_path, config).unwrap());
        db.create_table(TableSchema::new(
            "t".to_string(),
            vec![ColumnSchema::new("id".to_string(), DataType::Integer, false)],
        ))
        .unwrap();
        Fixture { _dir: tmp, dir, wal_path, checkpoint_dir, checkpoints, db }
    }

    fn insert_op(i: i64) -> WalOp {
        WalOp::Insert {
            table_id: 1,
            table_name: "main.t".to_string(),
            row_id: i as u64,
            values: vec![SqlValue::Integer(i)],
            rowid: None,
        }
    }

    fn insert(db: &mut Database, v: i64) {
        db.insert_row("t", crate::Row::new(vec![SqlValue::Integer(v)])).unwrap();
    }

    /// Mirror of the CLI's `WalState::checkpoint`: flush (no WAL fsync),
    /// publish a checkpoint at the engine's current LSN — fsyncing the WAL
    /// only if that fails — then truncate the live WAL through the engine.
    fn checkpoint(f: &mut Fixture) -> Result<Lsn, StorageError> {
        f.db.flush_persistence()?;
        let lsn = f.db.persistence_next_lsn().unwrap().saturating_sub(1);
        let published = f.db.to_uncompressed_bytes().and_then(|data| {
            f.checkpoints.create_checkpoint(lsn, &data, f.db.list_tables().len() as u32)
        });
        if let Err(e) = published {
            f.db.sync_persistence()?;
            return Err(e);
        }
        f.db.truncate_persistence_wal(lsn, Some(0))?;
        Ok(lsn)
    }

    /// The pre-change CLI sequence (WAL fsync before the checkpoint), kept
    /// only to measure the fsync count it costs.
    fn checkpoint_with_wal_sync(f: &mut Fixture) -> Lsn {
        f.db.sync_persistence().unwrap();
        let lsn = f.db.persistence_next_lsn().unwrap().saturating_sub(1);
        let data = f.db.to_uncompressed_bytes().unwrap();
        f.checkpoints.create_checkpoint(lsn, &data, 1).unwrap();
        f.db.truncate_persistence_wal(lsn, Some(0)).unwrap();
        lsn
    }

    /// Total fsyncs so far: WAL-file syncs by the engine plus temp-file and
    /// directory syncs issued under the fixture directory.
    fn fsyncs(f: &Fixture) -> usize {
        f.db.persistence_stats().unwrap().durable_syncs as usize + syncs_under(&f.dir)
    }

    /// Per-modifying-statement fsync budget of the CLI checkpoint path:
    /// 3 with a WAL fsync before the checkpoint, 2 with the flush-only
    /// pre-step (checkpoint temp file + checkpoint directory).
    #[test]
    fn test_checkpoint_fsync_count_per_statement() {
        let mut f = fixture(PersistenceConfig::default());
        insert(&mut f.db, 0);
        checkpoint(&mut f).unwrap(); // warm-up: header, first checkpoint

        insert(&mut f.db, 1);
        let before = fsyncs(&f);
        checkpoint_with_wal_sync(&mut f);
        let old_cost = fsyncs(&f) - before;

        insert(&mut f.db, 2);
        let before = fsyncs(&f);
        checkpoint(&mut f).unwrap();
        let new_cost = fsyncs(&f) - before;

        assert_eq!(old_cost, 3, "WAL sync + checkpoint temp file + checkpoint dir");
        assert_eq!(new_cost, 2, "checkpoint temp file + checkpoint dir only");

        // Repeated statements stay at 2 and everything remains recoverable.
        for i in 3..=5 {
            insert(&mut f.db, i);
            let before = fsyncs(&f);
            checkpoint(&mut f).unwrap();
            assert_eq!(fsyncs(&f) - before, 2);
        }
        assert_eq!(recovered_ids(&f), vec![0, 1, 2, 3, 4, 5]);
    }

    /// When the checkpoint cannot be published, the flushed-but-unsynced WAL
    /// is fsynced before the error is returned, so nothing that was only in
    /// the WAL loses durability.
    #[test]
    fn test_failed_checkpoint_fsyncs_wal_before_returning() {
        let mut f = fixture(PersistenceConfig::default());
        insert(&mut f.db, 1);
        let wal_syncs = f.db.persistence_stats().unwrap().durable_syncs;
        arm_fail_point(FailPoint::Rename, &f.checkpoint_dir.join("checkpoint_1.vchk"));
        assert!(checkpoint(&mut f).is_err());
        assert_eq!(
            f.db.persistence_stats().unwrap().durable_syncs,
            wal_syncs + 1,
            "a failed checkpoint must fall back to fsyncing the WAL"
        );
        assert_eq!(recovered_ids(&f), vec![1]);
    }

    /// Rename path with a flush-only pre-step: the retained tail (entries
    /// above the checkpoint LSN that were only flushed) is fsynced inside the
    /// replacement file before truncation reports success.
    #[test]
    fn test_retained_tail_is_fsynced_before_truncation_succeeds() {
        let dir = TempDir::new().unwrap();
        let wal_path = dir.path().join("tail.wal");
        let engine = PersistenceEngine::new(&wal_path, PersistenceConfig::default()).unwrap();
        engine.sync().unwrap();
        for i in 1..=4 {
            engine.send(insert_op(i)).unwrap();
        }
        engine.flush_wait().unwrap(); // in the file, not fsynced
        let wal_syncs = engine.stats().durable_syncs;
        let temp = wal_path.with_extension("wal.tmp");
        let temp_syncs_before = syncs_under(dir.path());

        let result = engine.truncate_wal(2, Some(0)).unwrap();
        assert_eq!((result.entries_removed, result.entries_kept), (2, 2));
        assert_eq!(engine.stats().durable_syncs, wal_syncs, "no WAL fsync on the rename path");
        // Temp-file fsync + directory fsync covered the retained entries 3, 4.
        assert_eq!(syncs_under(dir.path()) - temp_syncs_before, 2);
        assert!(syncs_under(&temp) >= 1, "the replacement (temp) file was fsynced");
        assert_eq!(wal_lsns(&wal_path), vec![3, 4]);
    }

    /// Unchanged path with retained, flushed-only entries: truncation syncs
    /// them before acknowledging.
    #[test]
    fn test_unchanged_truncation_with_retained_entries_syncs_wal() {
        let dir = TempDir::new().unwrap();
        let wal_path = dir.path().join("unchanged.wal");
        let engine = PersistenceEngine::new(&wal_path, PersistenceConfig::default()).unwrap();
        engine.send(insert_op(1)).unwrap();
        engine.flush_wait().unwrap();
        let wal_syncs = engine.stats().durable_syncs;
        let result = engine.truncate_wal(0, Some(0)).unwrap();
        assert_eq!((result.entries_removed, result.entries_kept), (0, 1));
        assert_eq!(engine.stats().durable_syncs, wal_syncs + 1);
    }

    /// A header-less WAL that already exists (0 bytes, left by an earlier open
    /// that crashed before its first barrier) gets its directory entry fsynced
    /// when the engine writes the fresh header.
    #[test]
    fn test_zero_byte_existing_wal_gets_directory_fsync() {
        let dir = TempDir::new().unwrap();
        let wal_path = dir.path().join("crashed.wal");
        File::create(&wal_path).unwrap();
        arm_fail_point(FailPoint::DirSync, dir.path());
        assert!(
            PersistenceEngine::new(&wal_path, PersistenceConfig::default()).is_err(),
            "the parent directory must be fsynced for a header-less existing WAL"
        );
        // Without the injected failure it opens fine and is usable.
        let engine = PersistenceEngine::new(&wal_path, PersistenceConfig::default()).unwrap();
        engine.send(insert_op(1)).unwrap();
        engine.sync().unwrap();
        assert_eq!(wal_lsns(&wal_path), vec![1]);
    }

    fn wal_lsns(path: &Path) -> Vec<Lsn> {
        let mut reader = WalReader::open(BufReader::new(File::open(path).unwrap())).unwrap();
        reader.read_all().unwrap().into_iter().map(|e| e.lsn).collect()
    }

    /// Recover through the current WAL pathname while the engine is still
    /// running (so no shutdown flush or final checkpoint can mask a lost
    /// entry), returning the sorted `id`s.
    fn recovered_ids(f: &Fixture) -> Vec<i64> {
        let (db, _) =
            RecoveryManager::new(&f.checkpoint_dir).with_wal(&f.wal_path).recover().unwrap();
        let table = db.get_table("main.t").or_else(|| db.get_table("t")).expect("table t");
        let mut ids: Vec<i64> = table
            .scan_live()
            .map(|(_, r)| match &r.values[0] {
                SqlValue::Integer(i) => *i,
                other => panic!("unexpected value {other:?}"),
            })
            .collect();
        ids.sort();
        ids
    }

    /// #6801 regression: A, checkpoint + truncate, B — recovery through the
    /// current WAL pathname must return both without another checkpoint.
    #[test]
    fn test_writes_after_wal_truncation_reach_current_wal() {
        let mut f = fixture(PersistenceConfig::default());
        insert(&mut f.db, 1);
        checkpoint(&mut f).unwrap();
        insert(&mut f.db, 2);
        f.db.sync_persistence().unwrap();

        assert!(!wal_lsns(&f.wal_path).is_empty(), "B must be in the WAL at the current path");
        assert_eq!(recovered_ids(&f), vec![1, 2]);
    }

    /// Same as above, but the truncation retains entries above the cutoff,
    /// forcing the rename + writer-reopen path rather than the in-place cut.
    #[test]
    fn test_writes_after_renamed_wal_reach_current_wal() {
        let mut f = fixture(PersistenceConfig::default());
        insert(&mut f.db, 1);
        insert(&mut f.db, 2);
        f.db.sync_persistence().unwrap();
        let before = wal_lsns(&f.wal_path);
        assert_eq!(before.len(), 3, "CreateTable + 2 inserts");

        // Keep the newest entry: rename-based replacement.
        let cut = before[1];
        let result = f.db.truncate_persistence_wal(cut, Some(0)).unwrap().unwrap();
        assert_eq!(result.entries_removed, 2);
        assert_eq!(result.entries_kept, 1);
        let wal = WalReader::open(BufReader::new(File::open(&f.wal_path).unwrap())).unwrap();
        assert_eq!(wal.header().version, 8, "ordinary truncation must keep v8 compatibility");

        insert(&mut f.db, 3);
        f.db.sync_persistence().unwrap();
        let after = wal_lsns(&f.wal_path);
        assert_eq!(after.len(), 2, "retained entry + new entry at the current path: {after:?}");
        assert_eq!(after[0], before[2], "retained entry is not overwritten");
        assert!(after[1] > after[0], "appends continue with increasing LSNs");
    }

    #[test]
    fn test_repeated_checkpoints_preserve_monotonic_lsns() {
        let mut f = fixture(PersistenceConfig::default());
        let mut last_checkpoint = 0;
        for i in 1..=4 {
            insert(&mut f.db, i);
            let lsn = checkpoint(&mut f).unwrap();
            assert!(lsn > last_checkpoint, "checkpoint LSNs must increase");
            last_checkpoint = lsn;
            // Header-only WAL after a full truncation, still readable.
            assert!(wal_lsns(&f.wal_path).is_empty());
            insert(&mut f.db, 100 + i);
            f.db.sync_persistence().unwrap();
            let lsns = wal_lsns(&f.wal_path);
            assert_eq!(lsns.len(), 1);
            assert!(lsns[0] > lsn, "post-checkpoint entry has an LSN above the checkpoint");
        }
        assert_eq!(recovered_ids(&f), vec![1, 2, 3, 4, 101, 102, 103, 104]);
    }

    #[test]
    fn test_noop_and_header_only_truncation() {
        let mut f = fixture(PersistenceConfig::default());
        f.db.sync_persistence().unwrap();
        // Checkpoint LSN 0 covers nothing.
        let r = f.db.truncate_persistence_wal(0, Some(0)).unwrap().unwrap();
        assert_eq!(r.entries_removed, 0);
        insert(&mut f.db, 1);
        f.db.sync_persistence().unwrap();
        assert_eq!(wal_lsns(&f.wal_path).len(), 2);

        // Remove everything, then truncate the now header-only WAL again.
        checkpoint(&mut f).unwrap();
        let r = f.db.truncate_persistence_wal(f.db.persistence_next_lsn().unwrap(), Some(0));
        assert_eq!(r.unwrap().unwrap().entries_removed, 0);
        insert(&mut f.db, 2);
        f.db.sync_persistence().unwrap();
        assert_eq!(recovered_ids(&f), vec![1, 2]);
    }

    /// Entries queued (not yet written) when the truncation request arrives
    /// are written first, so the truncation is ordered after them.
    #[test]
    fn test_queued_writes_around_truncation_are_ordered() {
        let config = PersistenceConfig {
            flush_interval_ms: 60_000,
            flush_count: 1_000_000,
            ..Default::default()
        };
        let mut f = fixture(config);
        for i in 1..=50 {
            insert(&mut f.db, i);
        }
        // No sync: all 50 inserts are still queued in the writer's batch.
        let mid = f.db.persistence_next_lsn().unwrap() - 10;
        f.db.truncate_persistence_wal(mid, Some(0)).unwrap();
        for i in 51..=60 {
            insert(&mut f.db, i);
        }
        f.db.sync_persistence().unwrap();
        let lsns = wal_lsns(&f.wal_path);
        assert_eq!(lsns.len(), 9 + 10, "entries above the cutoff plus later writes: {lsns:?}");
        assert!(lsns.windows(2).all(|w| w[0] < w[1]), "LSNs strictly increase: {lsns:?}");
        assert!(lsns[0] > mid);
    }

    /// Pre-rename failures leave the old WAL and writer in place.
    #[test]
    fn test_truncation_failure_before_rename_keeps_writer_usable() {
        for point in [FailPoint::TempSync, FailPoint::Rename] {
            let mut f = fixture(PersistenceConfig::default());
            insert(&mut f.db, 1);
            insert(&mut f.db, 2);
            f.db.sync_persistence().unwrap();
            let lsns = wal_lsns(&f.wal_path);
            let key = match point {
                FailPoint::TempSync => f.wal_path.with_extension("wal.tmp"),
                _ => f.wal_path.clone(),
            };
            arm_fail_point(point, &key);
            // Retain one entry so the rename path is taken.
            assert!(f.db.truncate_persistence_wal(lsns[1], Some(0)).is_err(), "{point:?}");
            assert_eq!(wal_lsns(&f.wal_path), lsns, "old WAL untouched after {point:?}");
            assert!(!f.wal_path.with_extension("wal.tmp").exists());

            insert(&mut f.db, 3);
            f.db.sync_persistence().unwrap();
            assert_eq!(recovered_ids(&f), vec![1, 2, 3], "{point:?}");
        }
    }

    /// A post-rename directory-fsync failure is reported, the writer still
    /// follows the new file, and the next barrier retries the directory sync.
    #[test]
    fn test_truncation_dir_sync_failure_is_reported_and_retried() {
        let mut f = fixture(PersistenceConfig::default());
        insert(&mut f.db, 1);
        insert(&mut f.db, 2);
        f.db.sync_persistence().unwrap();
        let lsns = wal_lsns(&f.wal_path);

        arm_fail_point(FailPoint::DirSync, &f.dir);
        assert!(f.db.truncate_persistence_wal(lsns[1], Some(0)).is_err());
        assert_eq!(wal_lsns(&f.wal_path), vec![lsns[2]], "rename already happened");

        insert(&mut f.db, 3);
        // Second failure of the retried directory sync fails the barrier...
        arm_fail_point(FailPoint::DirSync, &f.dir);
        assert!(f.db.sync_persistence().is_err());
        // ...and a later successful retry acknowledges it.
        f.db.sync_persistence().unwrap();
        assert_eq!(wal_lsns(&f.wal_path).len(), 2, "B reached the current WAL path");
    }

    /// If the writer cannot be reopened after replacement, the engine rejects
    /// further writes explicitly and every acknowledged entry above the cutoff
    /// is in the replacement WAL at the current path.
    #[test]
    fn test_reopen_failure_rejects_writes_and_keeps_acknowledged_entries() {
        let dir = TempDir::new().unwrap();
        let wal_path = dir.path().join("reopen.wal");
        let engine = PersistenceEngine::new(&wal_path, PersistenceConfig::default()).unwrap();
        for i in 1..=4 {
            engine.send(insert_op(i)).unwrap();
        }
        engine.sync().unwrap();

        arm_fail_point(FailPoint::Reopen, &wal_path);
        assert!(engine.truncate_wal(2, Some(0)).is_err());
        assert_eq!(wal_lsns(&wal_path), vec![3, 4], "acknowledged entries above the cutoff");

        assert!(engine.sync().is_err(), "unusable writer fails barriers");
        assert!(engine.send(insert_op(5)).is_err(), "unusable writer rejects new entries");
        assert!(engine.writer_error().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn test_trigger_upgrade_preserves_private_wal_mode() {
        use std::os::unix::fs::PermissionsExt;

        let mut f = fixture(PersistenceConfig::default());
        insert(&mut f.db, 1);
        f.db.sync_persistence().unwrap();
        std::fs::set_permissions(&f.wal_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        // A stale file from an interrupted rewrite must not dictate the new mode.
        let stale = f.wal_path.with_extension("wal.tmp");
        std::fs::write(&stale, []).unwrap();
        std::fs::set_permissions(stale, std::fs::Permissions::from_mode(0o644)).unwrap();
        f.db.emit_wal_drop_trigger(None, "first_v9_op");
        f.db.sync_persistence().unwrap();
        let mode = std::fs::metadata(&f.wal_path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(recovered_ids(&f), [1]);
    }

    #[test]
    fn test_failed_trigger_upgrade_keeps_v8_wal_intact() {
        let mut f = fixture(PersistenceConfig::default());
        insert(&mut f.db, 1);
        f.db.sync_persistence().unwrap();
        let before = std::fs::read(&f.wal_path).unwrap();
        assert_eq!(before[4..8], 8u32.to_le_bytes());

        arm_fail_point(FailPoint::Rename, &f.wal_path);
        f.db.emit_wal_drop_trigger(None, "first_v9_op");
        let err = f.db.sync_persistence().unwrap_err();
        assert!(err.to_string().contains("injected Rename failure"), "{err}");
        assert_eq!(std::fs::read(&f.wal_path).unwrap(), before);
        assert_eq!(recovered_ids(&f), [1]);
    }

    /// A checkpoint-publication failure must not truncate the WAL.
    #[test]
    fn test_checkpoint_publication_failure_preserves_wal() {
        let mut f = fixture(PersistenceConfig::default());
        insert(&mut f.db, 1);
        f.db.sync_persistence().unwrap();
        let before = std::fs::read(&f.wal_path).unwrap();
        arm_fail_point(FailPoint::DirSync, &f.checkpoint_dir);
        assert!(checkpoint(&mut f).is_err());
        assert_eq!(std::fs::read(&f.wal_path).unwrap(), before, "WAL untouched");
        insert(&mut f.db, 2);
        f.db.sync_persistence().unwrap();
        assert!(recovered_ids(&f).contains(&2));
    }
}

/// Reopening a WAL that ends in a torn / corrupt entry (#6896).
#[cfg(all(test, not(target_arch = "wasm32")))]
mod torn_tail_tests {
    use std::{
        fs::{self, File, OpenOptions},
        io::BufReader,
        path::{Path, PathBuf},
    };

    use tempfile::TempDir;
    use vibesql_catalog::{ColumnSchema, TableSchema};
    use vibesql_types::{DataType, SqlValue};

    use super::*;
    use crate::{
        wal::{
            durable_fs::{arm_fail_point, FailPoint},
            entry::WalOp,
            format::WAL_HEADER_SIZE,
            reader::{ReadResult, WalReader},
            RecoveryManager,
        },
        Database,
    };

    fn insert_op(i: i64) -> WalOp {
        WalOp::Insert {
            table_id: 1,
            table_name: "main.t".to_string(),
            row_id: i as u64,
            values: vec![SqlValue::Integer(i)],
            rowid: None,
        }
    }

    /// LSNs recovery would see (the reader stops at the first invalid entry).
    fn wal_lsns(path: &Path) -> Vec<Lsn> {
        let mut reader = WalReader::open(BufReader::new(File::open(path).unwrap())).unwrap();
        reader.read_all().unwrap().into_iter().map(|e| e.lsn).collect()
    }

    /// Byte offset where each valid entry starts, plus the end of the last.
    fn entry_bounds(path: &Path) -> Vec<u64> {
        let mut reader = WalReader::open(BufReader::new(File::open(path).unwrap())).unwrap();
        let mut bounds = vec![reader.position()];
        while let ReadResult::Entry(_) = reader.read_entry().unwrap() {
            bounds.push(reader.position());
        }
        bounds
    }

    fn set_len(path: &Path, len: u64) {
        OpenOptions::new().write(true).open(path).unwrap().set_len(len).unwrap();
    }

    fn flip_byte(path: &Path, at: u64) {
        let mut bytes = fs::read(path).unwrap();
        bytes[at as usize] ^= 0xFF;
        fs::write(path, bytes).unwrap();
    }

    /// Engine-level WAL with entries LSN 1..=n, synced and shut down.
    fn wal_with_entries(dir: &Path, n: i64) -> PathBuf {
        let wal_path = dir.join("db.wal");
        let mut engine = PersistenceEngine::new(&wal_path, PersistenceConfig::default()).unwrap();
        for i in 1..=n {
            engine.send(insert_op(i)).unwrap();
        }
        engine.sync().unwrap();
        engine.shutdown().unwrap();
        wal_path
    }

    fn torn_files(dir: &Path) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.file_name().unwrap().to_string_lossy().contains(".torn-"))
            .collect();
        v.sort();
        v
    }

    /// Reopen `wal_path` (as the CLI does: resume past what the reader sees),
    /// append one entry with a durability barrier, and return the engine.
    fn reopen_and_append(wal_path: &Path, v: i64) -> (PersistenceEngine, Lsn) {
        let resume = wal_lsns(wal_path).last().map_or(1, |l| l + 1);
        let engine =
            PersistenceEngine::open_with_start_lsn(wal_path, PersistenceConfig::default(), resume)
                .unwrap();
        let lsn = engine.send(insert_op(v)).unwrap();
        engine.sync().unwrap();
        (engine, lsn)
    }

    fn recovered_ids(checkpoint_dir: &Path, wal_path: &Path) -> Vec<i64> {
        let (db, _) = RecoveryManager::new(checkpoint_dir).with_wal(wal_path).recover().unwrap();
        let table = db.get_table("main.t").or_else(|| db.get_table("t")).expect("table t");
        let mut ids: Vec<i64> = table
            .scan_live()
            .map(|(_, r)| match &r.values[0] {
                SqlValue::Integer(i) => *i,
                other => panic!("unexpected value {other:?}"),
            })
            .collect();
        ids.sort();
        ids
    }

    /// #6896 repro: rows 1, 2, sync; chop one byte; reopen; insert row 3;
    /// `sync_persistence` returns Ok — row 3 must be recoverable.
    #[test]
    fn test_append_after_torn_tail_is_recoverable() {
        let tmp = TempDir::new().unwrap();
        let wal_path = tmp.path().join("db.wal");
        let checkpoint_dir = tmp.path().join("checkpoints");
        let row = |v: i64| crate::Row::new(vec![SqlValue::Integer(v)]);

        {
            let mut db = Database::new();
            db.enable_persistence(
                PersistenceEngine::new(&wal_path, PersistenceConfig::default()).unwrap(),
            );
            db.create_table(TableSchema::new(
                "t".to_string(),
                vec![ColumnSchema::new("id".to_string(), DataType::Integer, false)],
            ))
            .unwrap();
            db.insert_row("t", row(1)).unwrap();
            db.insert_row("t", row(2)).unwrap();
            db.sync_persistence().unwrap();
        }

        let len = fs::metadata(&wal_path).unwrap().len();
        set_len(&wal_path, len - 1);

        // Reopen exactly like the CLI: recover, then resume past last_lsn.
        let (mut db, stats) =
            RecoveryManager::new(&checkpoint_dir).with_wal(&wal_path).recover().unwrap();
        assert!(stats.corruption_detected);
        let engine = PersistenceEngine::open_with_start_lsn(
            &wal_path,
            PersistenceConfig::default(),
            stats.last_lsn + 1,
        )
        .unwrap();
        let repair = engine.tail_repair().cloned();
        db.enable_persistence(engine);
        db.insert_row("t", row(3)).unwrap();
        db.sync_persistence().unwrap();

        // Recover while the engine is still live (no shutdown/checkpoint can
        // mask a lost entry).
        assert_eq!(recovered_ids(&checkpoint_dir, &wal_path), vec![1, 3]);

        // The discarded bytes are preserved, named after the last valid LSN.
        let repair = repair.expect("torn tail must be reported");
        assert!(repair.discarded_bytes > 0);
        let forensic = repair.forensic_path.unwrap();
        assert_eq!(forensic, PathBuf::from(format!("{}.torn-2", wal_path.display())));
        assert_eq!(fs::metadata(&forensic).unwrap().len(), repair.discarded_bytes);
    }

    /// The last entry's 8-byte frame header (len + crc) is partially written.
    #[test]
    fn test_partial_entry_header_tail_is_truncated() {
        for keep in [1u64, 2, 4, 6] {
            let tmp = TempDir::new().unwrap();
            let wal_path = wal_with_entries(tmp.path(), 3);
            let bounds = entry_bounds(&wal_path);
            let last_start = bounds[bounds.len() - 2];
            set_len(&wal_path, last_start + keep);

            let (_engine, lsn) = reopen_and_append(&wal_path, 99);
            assert_eq!(lsn, 3, "next LSN follows the last valid one (keep={keep})");
            assert_eq!(wal_lsns(&wal_path), vec![1, 2, 3], "keep={keep}");
        }
    }

    /// The last entry is complete but fails its checksum.
    #[test]
    fn test_checksum_corrupt_last_entry_is_truncated() {
        let tmp = TempDir::new().unwrap();
        let wal_path = wal_with_entries(tmp.path(), 3);
        let bounds = entry_bounds(&wal_path);
        let original = fs::read(&wal_path).unwrap();
        let last_start = bounds[2];
        flip_byte(&wal_path, last_start + 8 + 2); // inside the payload

        let (engine, lsn) = reopen_and_append(&wal_path, 99);
        assert_eq!(lsn, 3);
        assert_eq!(wal_lsns(&wal_path), vec![1, 2, 3]);
        let repair = engine.tail_repair().unwrap();
        assert_eq!(repair.valid_len, last_start);
        assert_eq!(repair.last_lsn, Some(2));
        let mut expected_tail = original[last_start as usize..].to_vec();
        expected_tail[10] ^= 0xFF;
        assert_eq!(fs::read(repair.forensic_path.as_ref().unwrap()).unwrap(), expected_tail);
    }

    /// Recovery stops at the first bad entry, so a corrupt entry in the middle
    /// hides every entry after it. The open truncates at the same point (only
    /// bytes recovery already ignores), preserves them, and new entries become
    /// reachable.
    #[test]
    fn test_mid_file_corruption_truncates_at_first_bad_entry() {
        let tmp = TempDir::new().unwrap();
        let wal_path = wal_with_entries(tmp.path(), 4);
        let bounds = entry_bounds(&wal_path);
        let original = fs::read(&wal_path).unwrap();
        flip_byte(&wal_path, bounds[1] + 8 + 2); // corrupt entry LSN 2's payload
        assert_eq!(wal_lsns(&wal_path), vec![1], "recovery stops at the corrupt entry");

        let (engine, lsn) = reopen_and_append(&wal_path, 99);
        assert_eq!(lsn, 2);
        assert_eq!(wal_lsns(&wal_path), vec![1, 2]);
        assert_eq!(fs::metadata(&wal_path).unwrap().len(), entry_bounds(&wal_path)[2]);

        // Entries 2..=4 (with the corruption) are preserved byte-for-byte.
        let repair = engine.tail_repair().unwrap();
        let mut expected_tail = original[bounds[1] as usize..].to_vec();
        expected_tail[10] ^= 0xFF;
        assert_eq!(fs::read(repair.forensic_path.as_ref().unwrap()).unwrap(), expected_tail);
    }

    /// A clean header-only WAL is left alone; a header followed by garbage is
    /// cut back to the header.
    #[test]
    fn test_header_only_wal() {
        let tmp = TempDir::new().unwrap();
        let wal_path = wal_with_entries(tmp.path(), 0);
        assert_eq!(fs::metadata(&wal_path).unwrap().len(), WAL_HEADER_SIZE as u64);
        let (engine, lsn) = reopen_and_append(&wal_path, 1);
        assert!(engine.tail_repair().is_none(), "a clean header-only WAL is not repaired");
        assert_eq!(lsn, 1);
        drop(engine);
        assert_eq!(wal_lsns(&wal_path), vec![1]);
        assert!(torn_files(tmp.path()).is_empty());

        let tmp = TempDir::new().unwrap();
        let wal_path = wal_with_entries(tmp.path(), 0);
        let mut bytes = fs::read(&wal_path).unwrap();
        bytes.extend_from_slice(&[7, 0, 0]);
        fs::write(&wal_path, bytes).unwrap();
        let (engine, lsn) = reopen_and_append(&wal_path, 1);
        assert_eq!(engine.tail_repair().unwrap().discarded_bytes, 3);
        assert_eq!(lsn, 1);
        assert_eq!(wal_lsns(&wal_path), vec![1]);
    }

    /// A crash while writing the header leaves fewer bytes than a header; no
    /// entry can exist, so the file is reset and gets a fresh header.
    #[test]
    fn test_torn_header_is_reset() {
        let tmp = TempDir::new().unwrap();
        let wal_path = wal_with_entries(tmp.path(), 0);
        set_len(&wal_path, 10);
        // The reader (and so recovery) rejects a torn header outright.
        assert!(WalReader::open(BufReader::new(File::open(&wal_path).unwrap())).is_err());
        let engine = PersistenceEngine::new(&wal_path, PersistenceConfig::default()).unwrap();
        assert_eq!(engine.tail_repair().unwrap().discarded_bytes, 10);
        assert_eq!(engine.send(insert_op(1)).unwrap(), 1);
        engine.sync().unwrap();
        assert_eq!(wal_lsns(&wal_path), vec![1]);
    }

    /// A clean WAL is never rewritten and no forensic file appears.
    #[test]
    fn test_clean_wal_is_untouched() {
        let tmp = TempDir::new().unwrap();
        let wal_path = wal_with_entries(tmp.path(), 3);
        let before = fs::read(&wal_path).unwrap();
        let engine = PersistenceEngine::new(&wal_path, PersistenceConfig::default()).unwrap();
        assert!(engine.tail_repair().is_none());
        drop(engine);
        assert_eq!(fs::read(&wal_path).unwrap(), before);
        assert!(torn_files(tmp.path()).is_empty());
    }

    /// LSN continuity: even if the caller passes a stale `start_lsn` (here
    /// `new`, i.e. 1), new entries follow the last valid LSN in the log.
    #[test]
    fn test_stale_start_lsn_does_not_reuse_logged_lsns() {
        let tmp = TempDir::new().unwrap();
        let wal_path = wal_with_entries(tmp.path(), 3);
        let engine = PersistenceEngine::new(&wal_path, PersistenceConfig::default()).unwrap();
        assert_eq!(engine.send(insert_op(4)).unwrap(), 4);
        engine.sync().unwrap();
        assert_eq!(wal_lsns(&wal_path), vec![1, 2, 3, 4]);

        // A larger caller-provided start LSN (e.g. a checkpoint above the
        // WAL) still wins.
        drop(engine);
        let engine =
            PersistenceEngine::open_with_start_lsn(&wal_path, PersistenceConfig::default(), 50)
                .unwrap();
        assert_eq!(engine.next_lsn(), 50);
    }

    /// Repeated repairs at the same LSN never overwrite an earlier forensic file.
    #[test]
    fn test_forensic_files_are_not_overwritten() {
        let tmp = TempDir::new().unwrap();
        let wal_path = wal_with_entries(tmp.path(), 2);
        for _ in 0..2 {
            let len = fs::metadata(&wal_path).unwrap().len();
            fs::OpenOptions::new()
                .append(true)
                .open(&wal_path)
                .and_then(|mut f| std::io::Write::write_all(&mut f, &[1, 2, 3]))
                .unwrap();
            let engine = PersistenceEngine::new(&wal_path, PersistenceConfig::default()).unwrap();
            assert_eq!(engine.tail_repair().unwrap().valid_len, len);
        }
        let names: Vec<String> = torn_files(tmp.path())
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["db.wal.torn-2".to_string(), "db.wal.torn-2.1".to_string()]);
    }

    /// If the discarded bytes cannot be preserved durably, the open fails and
    /// the WAL is left untouched.
    #[test]
    fn test_forensic_copy_failure_fails_open_and_keeps_wal() {
        let tmp = TempDir::new().unwrap();
        let wal_path = wal_with_entries(tmp.path(), 2);
        let len = fs::metadata(&wal_path).unwrap().len();
        set_len(&wal_path, len - 1);
        let before = fs::read(&wal_path).unwrap();

        arm_fail_point(FailPoint::DirSync, tmp.path());
        assert!(PersistenceEngine::new(&wal_path, PersistenceConfig::default()).is_err());
        assert_eq!(fs::read(&wal_path).unwrap(), before, "WAL untouched");
        assert!(torn_files(tmp.path()).is_empty(), "partial forensic file removed");
    }

    /// A failure cutting / fsyncing the WAL is returned; no engine is opened.
    #[test]
    fn test_truncation_failure_fails_open() {
        let tmp = TempDir::new().unwrap();
        let wal_path = wal_with_entries(tmp.path(), 2);
        let len = fs::metadata(&wal_path).unwrap().len();
        set_len(&wal_path, len - 1);

        arm_fail_point(FailPoint::TailTruncate, &wal_path);
        let err = PersistenceEngine::new(&wal_path, PersistenceConfig::default()).unwrap_err();
        assert!(err.to_string().contains("torn WAL tail"), "{err}");
        assert_eq!(fs::metadata(&wal_path).unwrap().len(), len - 1);

        // A retry succeeds and appends where recovery can reach.
        let (_engine, lsn) = reopen_and_append(&wal_path, 9);
        assert_eq!(lsn, 2);
        assert_eq!(wal_lsns(&wal_path), vec![1, 2]);
    }

    /// A full-size header that is not a WAL header is not a torn tail: refuse
    /// to open rather than cut someone else's file.
    #[test]
    fn test_invalid_header_is_an_error_not_a_repair() {
        let tmp = TempDir::new().unwrap();
        let wal_path = tmp.path().join("db.wal");
        fs::write(&wal_path, [b'X'; 64]).unwrap();
        assert!(PersistenceEngine::new(&wal_path, PersistenceConfig::default()).is_err());
        assert_eq!(fs::read(&wal_path).unwrap(), vec![b'X'; 64]);
        assert!(torn_files(tmp.path()).is_empty());
    }
}
