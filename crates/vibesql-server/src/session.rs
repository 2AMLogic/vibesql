use std::{collections::HashMap, sync::Arc, time::Duration};

use anyhow::Result;
use vibesql_consensus::{QueryResult, TxnEntry};
use vibesql_executor::{
    CursorExecutor, CursorStore, FetchResult as CursorFetchResult, PreparedStatement,
    PreparedStatementCache, PreparedStatementCacheStats, WriterPermit,
};
use vibesql_types::SqlValue;

use crate::{
    registry::SharedDatabase,
    replication::{ReplicationHandle, SqlError, SQLSTATE_INVALID_PARAMETER},
    transaction::SessionTransactionManager,
};

/// Read-consistency mode of a replicated session (#5383), selected with
/// `SET vibesql_read_consistency = '...'`. Maps onto the `MvccRaftNode`
/// read paths (Raft Phase B2, #5200).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadConsistency {
    /// Local, stale-allowed (the default): read whatever this node has
    /// applied, no leadership check, no network round.
    Local,
    /// Linearizable: quorum-confirmed leadership (ReadIndex). On a
    /// follower this fails with SQLSTATE 25006 and a leader hint.
    Linearizable,
    /// Bounded staleness: served locally iff this node can prove its
    /// state is no staler than `vibesql_max_staleness_ms`. A bound of 0
    /// delegates to linearizable (the "staleness 0 redirects to the
    /// leader" contract).
    BoundedStaleness,
    /// Read-your-writes: waits (up to `vibesql_ryw_wait_ms`) until this
    /// node has applied the session's last write token.
    ReadYourWrites,
}

/// Default wait bound for read-your-writes reads (overridable with
/// `SET vibesql_ryw_wait_ms = N`).
const DEFAULT_RYW_WAIT_MS: u64 = 5_000;

/// Per-session replicated-mode state: the shared consensus handle plus
/// the session's read-consistency settings and write token.
struct ReplicatedSessionState {
    handle: Arc<ReplicationHandle>,
    read_consistency: ReadConsistency,
    /// Staleness bound for [`ReadConsistency::BoundedStaleness`], in ms.
    max_staleness_ms: u64,
    /// Wait bound for [`ReadConsistency::ReadYourWrites`], in ms.
    ryw_wait_ms: u64,
    /// Dense log index of this session's last replicated write (`0` =
    /// none) — the read-your-writes token `execute_replicated` returned.
    last_write_token: vibesql_consensus::LogIndex,
    /// Open interactive transaction (#5391, #5401): `Some` between `BEGIN`
    /// and `COMMIT`/`ROLLBACK`. Holds the buffered, already-frozen write
    /// statements (in execution order) that are merged and proposed as
    /// **one** `TxnEntry` at `COMMIT` — the one-entry-per-committed-
    /// transaction design — plus the savepoint stack.
    ///
    /// During the open transaction the buffer is *not yet* proposed, so:
    /// - write statements return an optimistic ack (`rows_affected = 0`); the authoritative row
    ///   counts are knowable only after the atomic apply at `COMMIT`;
    /// - reads see the session's own buffered writes via leader-local speculative replay (#5401):
    ///   the buffer is merged into a `TxnEntry` and replayed into a discardable scratch
    ///   transaction, then the read runs against it. Nothing commits until `COMMIT`.
    open_txn: Option<OpenTxn>,
}

/// State of an open interactive replicated transaction (#5401): the
/// frozen write buffer plus the savepoint stack.
///
/// Each buffered write is frozen **once**, at buffer time
/// ([`ReplicationHandle::freeze_buffered_write`]), into a single-statement
/// `TxnEntry`. The same frozen values feed both the speculative mid-txn
/// reads ([`ReplicationHandle::speculative_query`]) and the authoritative
/// propose at `COMMIT` ([`ReplicationHandle::propose_txn_entry`]) — so a
/// `random()` / `now()` write sees one frozen value mid-transaction and
/// commits that same value (freeze-consistency).
#[derive(Default)]
struct OpenTxn {
    /// Buffered writes, in execution order; each is a single-statement
    /// frozen `TxnEntry`.
    writes: Vec<TxnEntry>,
    /// Savepoint stack (newest last): `(name, writes.len() at creation)`.
    /// `ROLLBACK TO` truncates `writes` back to the recorded length and
    /// pops every later savepoint; `RELEASE` pops the savepoint (and any
    /// nested ones) without touching `writes`.
    savepoints: Vec<(String, usize)>,
}

impl OpenTxn {
    /// Merge the buffered single-statement entries into one `TxnEntry`
    /// (statements + frozen values + frozen defaults concatenated in
    /// execution order) for speculative replay or the COMMIT propose.
    fn merged_entry(&self) -> TxnEntry {
        let mut statements = Vec::with_capacity(self.writes.len());
        let mut frozen = Vec::with_capacity(self.writes.len());
        let mut frozen_defaults = Vec::with_capacity(self.writes.len());
        for entry in &self.writes {
            // Each buffered entry is single-statement, but iterate to be
            // robust to that representation.
            for (i, sql) in entry.statements.iter().enumerate() {
                statements.push(sql.clone());
                frozen.push(entry.frozen.get(i).cloned().unwrap_or_default());
                frozen_defaults.push(entry.frozen_defaults.get(i).cloned().unwrap_or_default());
            }
        }
        TxnEntry::frozen_batch(statements, frozen).with_frozen_defaults(frozen_defaults)
    }
}

/// Session state for a database connection
pub struct Session {
    /// Database name
    #[allow(dead_code)]
    pub database: String,
    /// User name
    #[allow(dead_code)]
    pub user: String,
    /// Shared database instance (shared across all connections to the same database)
    db: SharedDatabase,
    /// Prepared statement cache for reduced parsing overhead
    stmt_cache: Arc<PreparedStatementCache>,
    /// Named prepared statements (from PREPARE SQL syntax)
    named_statements: HashMap<String, Arc<PreparedStatement>>,
    /// Cursor storage for DECLARE/OPEN/FETCH/CLOSE operations
    cursors: CursorStore,
    /// Whether this session is inside a transaction (explicit `BEGIN`, or an
    /// implicit savepoint transaction). Per session (#6910): a deferred
    /// transaction that has not written yet has no storage transaction.
    txn_manager: SessionTransactionManager,
    /// Replicated-mode state (#5383): `Some` when this session routes
    /// statements through consensus instead of the local executor.
    replication: Option<ReplicatedSessionState>,
    /// Cached WAL engine of `db` for the per-statement durability barrier
    /// (#6773): `None` until first looked up, then `Some(None)` for an
    /// in-memory database. A database's engine never changes once shared.
    wal_engine: Option<Option<Arc<vibesql_storage::wal::PersistenceEngine>>>,
    /// Stateless sessions (one per HTTP request, #6773 review) reject
    /// transaction control: the session ends with the request, so a `BEGIN`
    /// would leave a transaction (and the writer lock) open forever.
    stateless: bool,
    /// The database's writer lock, while this session is the writer
    /// (#6910, see [`crate::writer`]). Held for the duration of one
    /// autocommit write, or from a transaction's first write until its
    /// `COMMIT`/`ROLLBACK`. Invariant: the storage-layer transaction of the
    /// database can only be open while some session holds this lock, and
    /// only that session's statements are in it.
    writer: Option<vibesql_executor::WriterPermit>,
    /// Writer-gate generation observed before the first read of the
    /// current deferred transaction, while it is not yet the writer. Its
    /// first write upgrades to writer only if no other writer was active
    /// since (see [`crate::writer::upgrade`]).
    txn_read_generation: Option<u64>,
    /// Per-session busy timeout (`PRAGMA busy_timeout = <ms>`); `None` uses
    /// the database default (`[server] busy_timeout_ms`).
    busy_timeout: Option<Duration>,
}

/// Simplified execution result for wire protocol
#[derive(Debug)]
pub enum ExecutionResult {
    Select {
        rows: Vec<Row>,
        columns: Vec<Column>,
    },
    Insert {
        rows_affected: usize,
    },
    Update {
        rows_affected: usize,
    },
    Delete {
        rows_affected: usize,
    },
    CreateTable,
    CreateIndex,
    CreateView,
    DropTable,
    DropIndex,
    DropView,
    Analyze {
        tables_analyzed: usize,
    },
    /// Statement prepared successfully
    Prepare {
        statement_name: String,
    },
    /// Prepared statement deallocated
    Deallocate {
        statement_name: String,
    },
    /// Cursor declared successfully
    DeclareCursor {
        cursor_name: String,
    },
    /// Cursor opened successfully
    OpenCursor {
        cursor_name: String,
    },
    /// Cursor fetched rows
    Fetch {
        rows: Vec<Row>,
        columns: Vec<Column>,
    },
    /// Cursor closed successfully
    CloseCursor {
        cursor_name: String,
    },
    /// Transaction started
    Begin,
    /// Transaction committed
    Commit,
    /// Transaction rolled back
    Rollback,
    /// EXPLAIN query plan output
    Explain {
        plan_text: String,
        /// Column headers for the result
        columns: Vec<Column>,
    },
    Other {
        message: String,
    },
}

impl ExecutionResult {
    /// Get the statement type as a string for metrics
    pub fn statement_type(&self) -> &str {
        match self {
            ExecutionResult::Select { .. } => "SELECT",
            ExecutionResult::Insert { .. } => "INSERT",
            ExecutionResult::Update { .. } => "UPDATE",
            ExecutionResult::Delete { .. } => "DELETE",
            ExecutionResult::CreateTable => "CREATE_TABLE",
            ExecutionResult::CreateIndex => "CREATE_INDEX",
            ExecutionResult::CreateView => "CREATE_VIEW",
            ExecutionResult::DropTable => "DROP_TABLE",
            ExecutionResult::DropIndex => "DROP_INDEX",
            ExecutionResult::DropView => "DROP_VIEW",
            ExecutionResult::Analyze { .. } => "ANALYZE",
            ExecutionResult::Prepare { .. } => "PREPARE",
            ExecutionResult::Deallocate { .. } => "DEALLOCATE",
            ExecutionResult::DeclareCursor { .. } => "DECLARE_CURSOR",
            ExecutionResult::OpenCursor { .. } => "OPEN_CURSOR",
            ExecutionResult::Fetch { .. } => "FETCH",
            ExecutionResult::CloseCursor { .. } => "CLOSE_CURSOR",
            ExecutionResult::Begin => "BEGIN",
            ExecutionResult::Commit => "COMMIT",
            ExecutionResult::Rollback => "ROLLBACK",
            ExecutionResult::Explain { .. } => "EXPLAIN",
            ExecutionResult::Other { .. } => "OTHER",
        }
    }

    /// Get the number of rows affected
    pub fn rows_affected(&self) -> u64 {
        match self {
            ExecutionResult::Select { rows, .. } => rows.len() as u64,
            ExecutionResult::Insert { rows_affected } => *rows_affected as u64,
            ExecutionResult::Update { rows_affected } => *rows_affected as u64,
            ExecutionResult::Delete { rows_affected } => *rows_affected as u64,
            ExecutionResult::Fetch { rows, .. } => rows.len() as u64,
            _ => 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Column {
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct Row {
    pub values: Vec<vibesql_types::SqlValue>,
}

/// Map a replicated-read [`QueryResult`] onto an [`ExecutionResult::Select`],
/// carrying the executor-resolved column names through to the wire
/// `RowDescription` and HTTP JSON keys (#5427). The consensus query path
/// resolves names exactly as standalone does, so a replicated SELECT
/// labels its columns identically — real names, aliases, derived
/// expression names, `*`-expansion — instead of `col0`/`col1` placeholders.
fn select_result(result: QueryResult) -> ExecutionResult {
    let columns = result.columns.into_iter().map(|name| Column { name }).collect();
    let rows = result.rows.into_iter().map(|values| Row { values }).collect();
    ExecutionResult::Select { rows, columns }
}

impl Session {
    /// Create a new session with a shared database
    ///
    /// This constructor is used for wire protocol connections where multiple
    /// connections to the same database should share data.
    pub fn new(database: String, user: String, db: SharedDatabase) -> Self {
        Self {
            database,
            user,
            db,
            stmt_cache: Arc::new(PreparedStatementCache::default_cache()),
            named_statements: HashMap::new(),
            cursors: CursorStore::new(),
            txn_manager: SessionTransactionManager::new(),
            replication: None,
            wal_engine: None,
            stateless: false,
            writer: None,
            txn_read_generation: None,
            busy_timeout: None,
        }
    }

    /// Create a session that routes statements through consensus (#5383):
    /// writes go through `MvccRaftNode::execute_replicated` (leader-only,
    /// `NotLeader` surfaces as SQLSTATE 25006 with a leader hint), reads
    /// run against the replicated state machine per the session's
    /// `vibesql_read_consistency` setting (local by default).
    ///
    /// The `db` handle is retained for API compatibility but replicated
    /// sessions do not execute against it — the replicated database lives
    /// inside the consensus state machine.
    pub fn new_replicated(
        database: String,
        user: String,
        db: SharedDatabase,
        handle: Arc<ReplicationHandle>,
    ) -> Self {
        let mut session = Self::new(database, user, db);
        session.replication = Some(ReplicatedSessionState {
            handle,
            read_consistency: ReadConsistency::Local,
            max_staleness_ms: 0,
            ryw_wait_ms: DEFAULT_RYW_WAIT_MS,
            last_write_token: 0,
            open_txn: None,
        });
        session
    }

    /// Mark this session as stateless (one HTTP request): transaction control
    /// statements are rejected instead of leaving a transaction open after
    /// the request ends. Replicated sessions are unaffected (they buffer
    /// transactions in session state, never in the shared database).
    pub fn stateless(mut self) -> Self {
        self.stateless = true;
        self
    }

    /// End the session: roll back a transaction it left open, then release
    /// the writer lock it held.
    ///
    /// A transaction abandoned by a disconnected client would otherwise keep
    /// the database's writer lock (blocking every other writer until their
    /// busy timeout) and block checkpoints. Called by the pgwire handler when
    /// a connection ends (cleanly or not); `Drop` covers any other path.
    pub async fn close(&mut self) {
        if self.replication.is_some() {
            return;
        }
        self.txn_read_generation = None;
        if self.txn_manager.in_transaction() {
            let _ = self.txn_manager.rollback();
        }
        if let Some(permit) = self.writer.take() {
            // Roll back *before* releasing the lock: the next writer must
            // never find this session's transaction open (if the rollback
            // fails, the lock is never released and writes are disabled).
            rollback_abandoned_transaction(&self.db, permit).await;
        }
    }

    /// The busy timeout this session's writes wait under.
    fn busy_timeout(&self) -> Duration {
        self.busy_timeout
            .unwrap_or_else(|| Duration::from_millis(self.db.writer_gate().busy_timeout_ms()))
    }

    /// Whether this session currently holds its database's writer lock.
    pub fn holds_writer_lock(&self) -> bool {
        self.writer.is_some()
    }

    /// Become the database's writer before applying a statement that may
    /// write (#6910), and open this session's storage transaction if it is
    /// inside an explicit transaction whose first write this is.
    ///
    /// - Already the writer: nothing to do.
    /// - A deferred transaction that has read: upgrade without waiting, refused with a busy error
    ///   if another writer was active since its first read ([`crate::writer::upgrade`]).
    /// - Otherwise: wait for the lock under the busy timeout.
    ///
    /// The storage transaction begins only now, under the lock, so its
    /// rollback snapshot contains every write acknowledged so far — a later
    /// `ROLLBACK` undoes this session's changes and nothing else.
    async fn prepare_write(&mut self) -> Result<()> {
        // A poisoned gate (a transaction that could not be rolled back) refuses
        // every write, including from the session that still holds the gate.
        crate::writer::check_writable(&self.db)?;
        if self.writer.is_none() {
            let permit = match self.txn_read_generation {
                Some(read_generation) => crate::writer::upgrade(&self.db, read_generation)?,
                None => crate::writer::acquire(&self.db, self.busy_timeout()).await?,
            };
            self.writer = Some(permit);
            self.txn_read_generation = None;
        }
        if self.txn_manager.in_transaction() {
            let mut db = self.db.write().await;
            if !db.in_transaction() {
                db.begin_transaction()
                    .map_err(|e| anyhow::anyhow!("Failed to begin transaction: {}", e))?;
            }
        }
        Ok(())
    }

    /// Record, before a read inside a deferred transaction that is not yet
    /// the writer, the writer-gate generation its reads are based on.
    fn note_transaction_read(&mut self) {
        if self.txn_manager.in_transaction()
            && self.writer.is_none()
            && self.txn_read_generation.is_none()
        {
            self.txn_read_generation = Some(self.db.writer_gate().generation());
        }
    }

    /// Release the writer lock after a statement that leaves the session
    /// outside any transaction (an autocommit write, or the statement that
    /// ended an implicit savepoint transaction).
    async fn release_writer_if_autocommit(&mut self) {
        if self.writer.is_none() || self.txn_manager.in_transaction() {
            return;
        }
        // Never hand the lock on with a storage transaction open. Nothing
        // should leave one open outside a session transaction; if something
        // did, undo it rather than let the next writer's statements join it.
        // `try_read`: while we are the writer, only a checkpoint or shutdown
        // can hold the database lock (and neither opens a transaction); do
        // not wait on them — shutdown keeps its lock until the process exits.
        let stray = self.db.as_arc().try_read().map(|db| db.in_transaction()).unwrap_or(false);
        let Some(permit) = self.writer.take() else { return };
        if stray {
            let mut db = self.db.write().await;
            if db.in_transaction() {
                tracing::error!(
                    "a storage transaction was left open by an autocommit statement; rolling it \
                     back before releasing the writer lock"
                );
            }
            // On failure the permit is kept forever and writes are disabled
            // for every session, this one included: no later autocommit
            // write can join the stray transaction.
            crate::writer::rollback_then_release(
                &mut *db,
                permit,
                "a storage transaction left open by an autocommit statement",
            );
            return;
        }
        drop(permit);
    }

    /// Whether this session routes statements through consensus.
    pub fn is_replicated(&self) -> bool {
        self.replication.is_some()
    }

    /// Create a new standalone session with its own isolated database
    ///
    /// This constructor is used for HTTP API requests and other stateless
    /// operations where data isolation between requests is acceptable.
    pub fn new_standalone(database: String, user: String) -> Self {
        let db = SharedDatabase::new(vibesql_storage::Database::new());
        Self::new(database, user, db)
    }

    /// Check if this session is currently in a transaction
    pub fn in_transaction(&self) -> bool {
        self.txn_manager.in_transaction()
    }

    /// Get the shared database handle
    pub fn shared_database(&self) -> &SharedDatabase {
        &self.db
    }

    /// Create a new session with a shared statement cache
    #[allow(dead_code)]
    pub fn with_cache(
        database: String,
        user: String,
        db: SharedDatabase,
        cache: Arc<PreparedStatementCache>,
    ) -> Self {
        Self {
            database,
            user,
            db,
            stmt_cache: cache,
            named_statements: HashMap::new(),
            cursors: CursorStore::new(),
            txn_manager: SessionTransactionManager::new(),
            replication: None,
            wal_engine: None,
            stateless: false,
            writer: None,
            txn_read_generation: None,
            busy_timeout: None,
        }
    }

    /// Prepare a SQL statement for repeated execution
    ///
    /// The statement is parsed once and cached. Subsequent calls with the same
    /// SQL will return the cached prepared statement without re-parsing.
    ///
    /// # Example
    /// ```text
    /// let stmt = session.prepare("SELECT * FROM users WHERE id = ?")?;
    /// let result = session.execute_prepared(&stmt, &[SqlValue::Integer(1)]).await?;
    /// ```
    #[allow(dead_code)]
    pub fn prepare(&self, sql: &str) -> Result<Arc<PreparedStatement>> {
        self.stmt_cache.get_or_prepare(sql).map_err(|e| anyhow::anyhow!("{}", e))
    }

    /// Execute a prepared statement with parameters
    ///
    /// Binds the provided parameters to the prepared statement and executes it.
    /// This avoids the parsing overhead of the original SQL.
    #[allow(dead_code)]
    pub async fn execute_prepared(
        &mut self,
        stmt: &PreparedStatement,
        params: &[SqlValue],
    ) -> Result<ExecutionResult> {
        // Bind parameters to get executable statement
        let bound_stmt = stmt.bind(params).map_err(|e| anyhow::anyhow!("{}", e))?;

        // Execute the bound statement
        self.execute_statement(&bound_stmt).await
    }

    /// Execute a SQL query with auto-caching
    ///
    /// This method automatically caches parsed statements for performance.
    /// For repeated queries, use `prepare()` + `execute_prepared()` for best performance.
    pub async fn execute(&mut self, sql: &str) -> Result<ExecutionResult> {
        // Try to get from cache or prepare
        let prepared = self.stmt_cache.get_or_prepare(sql).map_err(|e| anyhow::anyhow!("{}", e))?;

        // Replicated sessions route by statement kind, with the original
        // SQL text in hand (the consensus propose path replicates SQL).
        if self.replication.is_some() {
            return self.execute_replicated(sql, prepared.statement()).await;
        }

        if self.stateless && is_transaction_control(prepared.statement()) {
            return Err(anyhow::anyhow!(
                "transaction control (BEGIN/COMMIT/ROLLBACK/SAVEPOINT/RELEASE) is not supported \
                 over the stateless HTTP API: each request is its own autocommit statement. \
                 Use a PostgreSQL wire-protocol connection for multi-statement transactions"
            ));
        }

        // For non-parameterized queries, execute directly from cached AST
        self.execute_statement(prepared.statement()).await
    }

    /// Execute a subscription's query (initial result or refresh) on behalf
    /// of the server, not as part of the client's transaction.
    ///
    /// A `SELECT` run this way is not recorded as the session's transaction
    /// read (#6910 review): a subscription refresh fires whenever *anyone*
    /// writes, so counting it would make a deferred transaction that never
    /// read anything fail its first write with a spurious busy error. Any
    /// other statement runs exactly like [`Self::execute`].
    pub async fn execute_subscription_query(&mut self, sql: &str) -> Result<ExecutionResult> {
        let is_select = self
            .stmt_cache
            .get_or_prepare(sql)
            .is_ok_and(|p| matches!(p.statement(), vibesql_ast::Statement::Select(_)));
        let read_generation = self.txn_read_generation;
        let result = self.execute(sql).await;
        if is_select {
            self.txn_read_generation = read_generation;
        }
        result
    }

    /// Execute a SQL query with parameters (convenience method)
    ///
    /// Combines prepare + execute_prepared in one call.
    #[allow(dead_code)]
    pub async fn execute_with_params(
        &mut self,
        sql: &str,
        params: &[SqlValue],
    ) -> Result<ExecutionResult> {
        let prepared = self.prepare(sql)?;
        self.execute_prepared(&prepared, params).await
    }

    /// Resolve the output column names of a query for the extended-protocol
    /// `Describe` message (#5429), WITHOUT executing it.
    ///
    /// `Describe` must report the `RowDescription` before any `Execute`, so for
    /// a SELECT we resolve the result column names (explicit columns, aliases,
    /// derived expression names, and `SELECT *` / `table.*` expanded against the
    /// catalog schema). Returns:
    /// - `Ok(Some(names))` for a SELECT — these match the simple-query path label-for-label
    ///   (`SelectExecutor::resolve_column_names`, the same `derive_column_names` used by
    ///   `execute_with_columns`).
    /// - `Ok(None)` for a non-SELECT (the protocol sends `NoData`).
    ///
    /// Both modes resolve names via the same
    /// `SelectExecutor::resolve_column_names` without executing the query:
    /// standalone against the local database, replicated against the applied
    /// consensus catalog (#5484). Neither materializes rows, and both agree
    /// label-for-label.
    pub async fn describe_columns(&self, sql: &str) -> Result<Option<Vec<String>>> {
        let prepared = self.stmt_cache.get_or_prepare(sql).map_err(|e| anyhow::anyhow!("{}", e))?;
        let statement = prepared.statement();

        let select_stmt = match statement {
            vibesql_ast::Statement::Select(select_stmt) => select_stmt,
            _ => return Ok(None),
        };

        if let Some(state) = self.replication.as_ref() {
            // Replicated: the database lives in the consensus state machine.
            // Resolve names against the applied catalog via the SAME
            // `SelectExecutor::resolve_column_names` standalone uses (#5484),
            // so the labels match the standalone path label-for-label — but
            // WITHOUT executing the query. Previously this ran a full
            // `query_local` read and kept only `.columns`, materializing rows
            // a metadata-only Describe immediately discarded.
            let columns = state.handle.resolve_column_names(sql)?;
            return Ok(Some(columns));
        }

        let db = self.db.read().await;
        let executor = vibesql_executor::SelectExecutor::new(&db);
        let columns = executor.resolve_column_names(select_stmt)?;
        Ok(Some(columns))
    }

    /// Execute one statement of a **replicated** session (#5383): writes
    /// are proposed through consensus (`MvccRaftNode::execute_replicated`,
    /// leader-only, freeze-at-propose), reads run against the replicated
    /// state machine per the session's read-consistency setting, and
    /// features without a sound replicated semantic yet fail with
    /// SQLSTATE `0A000` and a follow-on pointer instead of silently
    /// executing against the (empty) local database.
    async fn execute_replicated(
        &mut self,
        sql: &str,
        statement: &vibesql_ast::Statement,
    ) -> Result<ExecutionResult> {
        use vibesql_ast::Statement;

        {
            let state = self.replication.as_ref().expect("execute_replicated without state");
            // A halted node serves nothing further (fatal apply, see
            // ConsensusError::FatalApply): every statement gets the
            // retained reason instead of a stale read or a hung write.
            if let Some(reason) = state.handle.fatal_reason() {
                return Err(state.handle.halted_error(reason).into());
            }
        }

        // Interactive transaction control (#5391): BEGIN opens a write
        // buffer, COMMIT proposes it as one TxnEntry, ROLLBACK discards
        // it. Handled before the per-statement dispatch so an open
        // transaction can intercept buffered writes and gated reads.
        match statement {
            Statement::BeginTransaction(_) => return self.replicated_begin(),
            Statement::Commit(_) => return self.replicated_commit().await,
            Statement::Rollback(_) => return self.replicated_rollback(),
            // Savepoints (#5401): sub-transaction markers over the buffered
            // batch. Handled here so they apply to the open transaction's
            // write buffer (each errors if no transaction is open).
            Statement::Savepoint(stmt) => return self.replicated_savepoint(stmt),
            Statement::RollbackToSavepoint(stmt) => {
                return self.replicated_rollback_to_savepoint(stmt)
            }
            Statement::ReleaseSavepoint(stmt) => return self.replicated_release_savepoint(stmt),
            _ => {}
        }

        // Inside an open transaction, writes are frozen and buffered
        // (proposed as one entry at COMMIT) and reads observe the session's
        // own buffered writes via leader-local speculative replay (#5401).
        // Re-borrow `state` after this returns where needed.
        if self.replication.as_ref().is_some_and(|s| s.open_txn.is_some()) {
            return self.execute_in_open_txn(sql, statement);
        }

        let state = self.replication.as_ref().expect("execute_replicated without state");

        match statement {
            // Reads: dispatch on the session's read-consistency mode.
            Statement::Select(_) => {
                let handle = Arc::clone(&state.handle);
                let result = match state.read_consistency {
                    ReadConsistency::Local => handle.query_local(sql)?,
                    ReadConsistency::Linearizable => handle.query_linearizable(sql).await?,
                    ReadConsistency::BoundedStaleness => {
                        handle
                            .query_bounded_staleness(
                                Duration::from_millis(state.max_staleness_ms),
                                sql,
                            )
                            .await?
                    }
                    ReadConsistency::ReadYourWrites => {
                        handle
                            .query_at_least(
                                state.last_write_token,
                                sql,
                                Duration::from_millis(state.ryw_wait_ms),
                            )
                            .await?
                    }
                };
                Ok(select_result(result))
            }

            // Writes: one autocommit statement = one replicated entry.
            Statement::Insert(stmt) => {
                let affected = self.replicated_write(sql).await?;
                self.stmt_cache.invalidate_table(&stmt.table_name);
                Ok(ExecutionResult::Insert { rows_affected: affected })
            }
            Statement::Update(stmt) => {
                let affected = self.replicated_write(sql).await?;
                self.stmt_cache.invalidate_table(&stmt.table_name);
                Ok(ExecutionResult::Update { rows_affected: affected })
            }
            Statement::Delete(stmt) => {
                let affected = self.replicated_write(sql).await?;
                self.stmt_cache.invalidate_table(&stmt.table_name);
                Ok(ExecutionResult::Delete { rows_affected: affected })
            }

            // DDL: replicated like any write (schema changes must apply
            // on every voter in log order).
            Statement::CreateTable(_) => {
                self.replicated_write(sql).await?;
                Ok(ExecutionResult::CreateTable)
            }
            Statement::CreateIndex(_) => {
                self.replicated_write(sql).await?;
                Ok(ExecutionResult::CreateIndex)
            }
            Statement::CreateView(_) => {
                self.replicated_write(sql).await?;
                Ok(ExecutionResult::CreateView)
            }
            Statement::DropTable(stmt) => {
                self.replicated_write(sql).await?;
                self.stmt_cache.invalidate_table(&stmt.table_name);
                Ok(ExecutionResult::DropTable)
            }
            Statement::DropIndex(_) => {
                self.replicated_write(sql).await?;
                Ok(ExecutionResult::DropIndex)
            }
            Statement::DropView(_) => {
                self.replicated_write(sql).await?;
                Ok(ExecutionResult::DropView)
            }

            // Session-local settings for the replicated read modes.
            Statement::SetVariable(stmt) => self.execute_replicated_set(stmt),

            // PRAGMA stays the no-op it is in standalone mode. SESSION-CONTEXT
            // AUDIT (#5392): a write-semantics PRAGMA (`foreign_keys`,
            // `case_sensitive_like`, `defer_foreign_keys`, …) must not become
            // a meaningful-but-ignored setting here — the replicated executor
            // ignores session PRAGMAs (they are never proposed, and the state
            // machine rejects PRAGMA inside an entry). If a PRAGMA must affect
            // replicated writes, capture it into the `TxnEntry`; do not honor
            // it only in this session.
            Statement::Pragma(_) => Ok(ExecutionResult::Other { message: "PRAGMA".to_string() }),

            // Transaction control (BEGIN/COMMIT/ROLLBACK/SAVEPOINT) is
            // intercepted above, before this autocommit dispatch.

            // Named prepared-statement syntax (#5393): PREPARE captures the
            // SQL *text* (not a bound AST), EXECUTE substitutes its literal
            // parameters back into that text and re-routes through this same
            // replicated dispatch — so a PREPARE'd INSERT proposes through
            // consensus with freeze-at-propose exactly like the simple path,
            // and a PREPARE'd SELECT honors the session read-consistency mode.
            // DEALLOCATE drops the named statement. None of these execute
            // against the local (empty) database.
            Statement::Prepare(stmt) => self.replicated_prepare(stmt),
            Statement::Execute(stmt) => self.replicated_execute(stmt).await,
            Statement::Deallocate(stmt) => self.execute_deallocate(stmt),

            // Cursors, EXPLAIN, ANALYZE, and VACUUM would all run against the
            // local (empty) database. Refuse clearly rather than mislead.
            Statement::DeclareCursor(_)
            | Statement::OpenCursor(_)
            | Statement::Fetch(_)
            | Statement::CloseCursor(_) => Err(SqlError::not_supported("cursors", "#5393").into()),
            Statement::Explain(_) => Err(SqlError::not_supported("EXPLAIN", "#5393").into()),
            Statement::Analyze(_) => Err(SqlError::not_supported("ANALYZE", "#5393").into()),
            Statement::Vacuum(_) => Err(SqlError::not_supported("VACUUM", "#5393").into()),

            _ => Err(SqlError::not_supported("this statement", "#5393").into()),
        }
    }

    /// Propose one autocommit write through consensus and update the
    /// session's read-your-writes token. Returns the rows affected.
    async fn replicated_write(&mut self, sql: &str) -> Result<usize> {
        let state = self.replication.as_ref().expect("replicated_write without state");
        let handle = Arc::clone(&state.handle);
        let (index, outcome) = handle.execute_write(sql).await?;
        // The entry consumed its index whether it applied or rolled
        // back; either way this session's reads may rely on it.
        let state = self.replication.as_mut().expect("replicated_write without state");
        state.last_write_token = index;
        match outcome {
            vibesql_consensus::ApplyOutcome::Applied { rows_affected } => Ok(rows_affected),
            // A deterministic statement failure, rejected identically on
            // every replica: surface the original executor error.
            vibesql_consensus::ApplyOutcome::Rejected { reason } => {
                Err(anyhow::anyhow!("{}", reason))
            }
            // Unreachable from a fresh propose (idempotence replays only
            // overlap snapshot-install with log replay), but harmless.
            vibesql_consensus::ApplyOutcome::AlreadyApplied => Ok(0),
        }
    }

    /// Open an interactive transaction in a replicated session (#5391):
    /// installs an empty write buffer that subsequent DML/DDL append to
    /// and that `COMMIT` proposes as one `TxnEntry`. `BEGIN` inside an
    /// open transaction errors, matching the standalone behavior.
    fn replicated_begin(&mut self) -> Result<ExecutionResult> {
        let state = self.replication.as_mut().expect("replicated_begin without state");
        if state.open_txn.is_some() {
            return Err(anyhow::anyhow!("a transaction is already in progress"));
        }
        state.open_txn = Some(OpenTxn::default());
        Ok(ExecutionResult::Begin)
    }

    /// Commit an open replicated transaction (#5391): propose the whole
    /// buffered write batch as **one** `TxnEntry` via
    /// `execute_replicated_txn` (freeze-at-propose runs once, on the
    /// leader, at COMMIT) and map the outcome:
    ///
    /// - `Applied` → the transaction committed atomically (`COMMIT`);
    /// - `Rejected` → a deterministic statement failure rolled the whole batch back identically on
    ///   every replica; the buffer is discarded and the executor error surfaced (no partial state);
    /// - `NotLeader` / `FatalApply` → surfaced as the usual SQLSTATE; the buffer is discarded so a
    ///   retry against the leader starts clean.
    ///
    /// An empty transaction (`BEGIN; COMMIT;` with no writes) consumes no
    /// log index — there is nothing to replicate.
    async fn replicated_commit(&mut self) -> Result<ExecutionResult> {
        let open = {
            let state = self.replication.as_mut().expect("replicated_commit without state");
            match state.open_txn.take() {
                Some(open) => open,
                None => return Err(anyhow::anyhow!("no transaction is in progress")),
            }
        };

        // Empty transaction: nothing to propose.
        if open.writes.is_empty() {
            return Ok(ExecutionResult::Commit);
        }

        let state = self.replication.as_ref().expect("replicated_commit without state");
        let handle = Arc::clone(&state.handle);

        // Propose the already-frozen buffer as one entry — no re-freeze, so
        // the committed rows match exactly what the session saw via the
        // mid-transaction speculative reads (#5401). `NotLeader`/
        // `FatalApply`/etc. surface as a structured SqlError; the buffer is
        // already cleared above so the session is back in autocommit on any
        // error.
        let (index, outcome) = handle.propose_txn_entry(open.merged_entry()).await?;

        let state = self.replication.as_mut().expect("replicated_commit without state");
        state.last_write_token = index;

        match outcome {
            vibesql_consensus::ApplyOutcome::Applied { .. } => Ok(ExecutionResult::Commit),
            // Deterministic failure inside the batch: rolled back
            // identically on every replica, no partial state committed.
            vibesql_consensus::ApplyOutcome::Rejected { reason } => {
                Err(anyhow::anyhow!("{}", reason))
            }
            // Not reachable from a fresh propose (see `replicated_write`).
            vibesql_consensus::ApplyOutcome::AlreadyApplied => Ok(ExecutionResult::Commit),
        }
    }

    /// PREPARE in a replicated session (#5393): store the statement's SQL
    /// *text* under its name. EXECUTE substitutes literal parameters back
    /// into that text and routes it through the normal replicated dispatch,
    /// so a PREPARE'd write proposes through consensus (freeze-at-propose)
    /// exactly like the simple-query path. Shares the `named_statements`
    /// registry with standalone mode; only the EXECUTE path differs.
    fn replicated_prepare(
        &mut self,
        prepare_stmt: &vibesql_ast::PrepareStmt,
    ) -> Result<ExecutionResult> {
        // Reuse the standalone PREPARE machinery: it parses + caches the
        // SQL and retains the original text (PreparedStatement::sql()),
        // which is exactly what the consensus propose path needs.
        self.execute_prepare(prepare_stmt)
    }

    /// EXECUTE in a replicated session (#5393): bind the statement's literal
    /// parameters into the prepared SQL *text* and re-route the result
    /// through `execute` (→ `execute_replicated`). Writes therefore propose
    /// through consensus and reads honor the session read-consistency mode,
    /// identically to issuing the substituted SQL directly.
    async fn replicated_execute(
        &mut self,
        execute_stmt: &vibesql_ast::ExecuteStmt,
    ) -> Result<ExecutionResult> {
        let sql = self.substitute_execute_sql(execute_stmt)?;
        // Box the recursive dispatch: `execute` → `execute_replicated` →
        // here → `execute` would otherwise be an infinitely sized future.
        Box::pin(self.execute(&sql)).await
    }

    /// Resolve an `EXECUTE <name>(args...)` to the substituted SQL *text*.
    ///
    /// Looks up the named prepared statement, evaluates the EXECUTE arguments
    /// to literal values, validates the count, and renders them back into the
    /// prepared statement's SQL text by replacing the `?` / `$N` placeholders
    /// in order — the same text-substitution contract the extended wire
    /// protocol's Bind path uses to route parameterized writes through
    /// consensus. Shared by the autocommit EXECUTE path (`replicated_execute`)
    /// and the open-transaction EXECUTE path (`execute_in_open_txn`), so a
    /// prepared write buffers into the open transaction exactly as if the
    /// substituted SQL had been issued directly.
    fn substitute_execute_sql(&self, execute_stmt: &vibesql_ast::ExecuteStmt) -> Result<String> {
        let name = &execute_stmt.name;
        let prepared = self
            .named_statements
            .get(name)
            .ok_or_else(|| anyhow::anyhow!("Prepared statement '{}' not found", name))?;

        let params: Vec<SqlValue> =
            execute_stmt.params.iter().map(evaluate_expression).collect::<Result<Vec<_>>>()?;

        if params.len() != prepared.param_count() {
            return Err(anyhow::anyhow!(
                "EXECUTE for '{}' expected {} parameter(s), got {}",
                name,
                prepared.param_count(),
                params.len()
            ));
        }

        Ok(substitute_named_params(prepared.sql(), &params))
    }

    /// Roll back an open replicated transaction (#5391): discard the
    /// buffered writes without proposing anything — the batch never
    /// reached consensus, so no log index is consumed.
    fn replicated_rollback(&mut self) -> Result<ExecutionResult> {
        let state = self.replication.as_mut().expect("replicated_rollback without state");
        if state.open_txn.take().is_none() {
            return Err(anyhow::anyhow!("no transaction is in progress"));
        }
        Ok(ExecutionResult::Rollback)
    }

    /// `SAVEPOINT name` in an open replicated transaction (#5401): record a
    /// sub-transaction marker at the current buffer length. Re-declaring an
    /// existing name shadows it (matching PostgreSQL, where the newer
    /// savepoint is the one a later `ROLLBACK TO`/`RELEASE` of that name
    /// targets). Errors if no transaction is open.
    fn replicated_savepoint(
        &mut self,
        stmt: &vibesql_ast::SavepointStmt,
    ) -> Result<ExecutionResult> {
        let open =
            self.replication.as_mut().and_then(|s| s.open_txn.as_mut()).ok_or_else(|| {
                anyhow::anyhow!("SAVEPOINT can only be used inside a transaction")
            })?;
        let depth = open.writes.len();
        open.savepoints.push((stmt.name.clone(), depth));
        Ok(ExecutionResult::Other { message: "SAVEPOINT".to_string() })
    }

    /// `ROLLBACK TO SAVEPOINT name` (#5401): truncate the buffered write
    /// batch back to the savepoint's marker — discarding every write
    /// issued after it — and pop the savepoints created after it. The
    /// savepoint itself remains active (PostgreSQL semantics: you can
    /// `ROLLBACK TO` the same savepoint repeatedly). Subsequent
    /// speculative reads and the eventual COMMIT propose see only the
    /// surviving writes.
    fn replicated_rollback_to_savepoint(
        &mut self,
        stmt: &vibesql_ast::RollbackToSavepointStmt,
    ) -> Result<ExecutionResult> {
        let open =
            self.replication.as_mut().and_then(|s| s.open_txn.as_mut()).ok_or_else(|| {
                anyhow::anyhow!("ROLLBACK TO SAVEPOINT can only be used inside a transaction")
            })?;
        // Find the most recent savepoint with this name.
        let pos = open
            .savepoints
            .iter()
            .rposition(|(name, _)| name == &stmt.name)
            .ok_or_else(|| anyhow::anyhow!("no such savepoint: {}", stmt.name))?;
        let depth = open.savepoints[pos].1;
        // Discard writes buffered after the savepoint.
        open.writes.truncate(depth);
        // Pop savepoints created strictly after this one; keep this one
        // active for repeated ROLLBACK TO.
        open.savepoints.truncate(pos + 1);
        Ok(ExecutionResult::Other { message: "ROLLBACK".to_string() })
    }

    /// `RELEASE SAVEPOINT name` (#5401): destroy the named savepoint (and
    /// any nested savepoints created after it) without touching the
    /// buffered writes — those writes stay in the batch and commit with the
    /// transaction. Errors if no transaction is open or the name is unknown.
    fn replicated_release_savepoint(
        &mut self,
        stmt: &vibesql_ast::ReleaseSavepointStmt,
    ) -> Result<ExecutionResult> {
        let open =
            self.replication.as_mut().and_then(|s| s.open_txn.as_mut()).ok_or_else(|| {
                anyhow::anyhow!("RELEASE SAVEPOINT can only be used inside a transaction")
            })?;
        let pos = open
            .savepoints
            .iter()
            .rposition(|(name, _)| name == &stmt.name)
            .ok_or_else(|| anyhow::anyhow!("no such savepoint: {}", stmt.name))?;
        // Releasing a savepoint also releases all savepoints nested within
        // it; the writes themselves remain buffered.
        open.savepoints.truncate(pos);
        Ok(ExecutionResult::Other { message: "RELEASE".to_string() })
    }

    /// Execute one statement inside an open replicated transaction
    /// (#5391, #5401). Writes are frozen and appended to the buffer and
    /// acknowledged optimistically; reads see the session's own buffered
    /// writes via leader-local speculative replay; unsupported features
    /// keep their `0A000` refusal.
    ///
    /// Mid-transaction result semantics (documented contract):
    /// - **Writes** are frozen at buffer time and return their command tag with `rows_affected =
    ///   0`. The buffer is not proposed until `COMMIT`, so the authoritative row count is not yet
    ///   known; clients learn the outcome (success or a deterministic rejection) at `COMMIT`.
    /// - **Reads** observe the session's own buffered writes (full read-your-own-writes, #5401):
    ///   the frozen buffer is replayed into a discardable leader-local scratch transaction and the
    ///   read runs against it. Because the replay reuses the buffer's already-frozen values, a read
    ///   of a `random()` / `now()` write sees exactly the value the committed row will carry. Reads
    ///   with no buffered writes yet serve committed state through the normal local read path.
    ///   Nothing is committed until `COMMIT`.
    fn execute_in_open_txn(
        &mut self,
        sql: &str,
        statement: &vibesql_ast::Statement,
    ) -> Result<ExecutionResult> {
        use vibesql_ast::Statement;

        // Whether the buffer already holds writes (selects the read path).
        let buffer_has_writes = self
            .replication
            .as_ref()
            .and_then(|s| s.open_txn.as_ref())
            .is_some_and(|open| !open.writes.is_empty());

        // Freeze `sql` at buffer time and append it to the open transaction
        // buffer. Freezing here (once) — and reusing the frozen values for
        // both speculative reads and the COMMIT propose — is what keeps
        // mid-txn reads of volatile writes consistent with the committed
        // rows. A statement whose nondeterminism cannot be frozen fails
        // here (mid-transaction) rather than silently at COMMIT.
        let buffer = |this: &mut Self| -> Result<()> {
            let handle = Arc::clone(
                &this.replication.as_ref().expect("execute_in_open_txn without state").handle,
            );
            let entry = handle.freeze_buffered_write(sql)?;
            this.replication
                .as_mut()
                .and_then(|s| s.open_txn.as_mut())
                .expect("execute_in_open_txn without open transaction")
                .writes
                .push(entry);
            Ok(())
        };

        match statement {
            Statement::Select(_) => {
                let handle = Arc::clone(
                    &self.replication.as_ref().expect("execute_in_open_txn without state").handle,
                );
                let result = if buffer_has_writes {
                    // Read-your-own-writes: replay the frozen buffer into a
                    // discardable leader-local scratch transaction, then read.
                    let entry = self
                        .replication
                        .as_ref()
                        .and_then(|s| s.open_txn.as_ref())
                        .expect("execute_in_open_txn without open transaction")
                        .merged_entry();
                    handle.speculative_query(&entry, sql)?
                } else {
                    // No buffered writes yet: serve against committed state.
                    handle.query_local(sql)?
                };
                Ok(select_result(result))
            }

            // Writes: freeze + buffer for the COMMIT batch, ack optimistically.
            Statement::Insert(stmt) => {
                buffer(self)?;
                self.stmt_cache.invalidate_table(&stmt.table_name);
                Ok(ExecutionResult::Insert { rows_affected: 0 })
            }
            Statement::Update(stmt) => {
                buffer(self)?;
                self.stmt_cache.invalidate_table(&stmt.table_name);
                Ok(ExecutionResult::Update { rows_affected: 0 })
            }
            Statement::Delete(stmt) => {
                buffer(self)?;
                self.stmt_cache.invalidate_table(&stmt.table_name);
                Ok(ExecutionResult::Delete { rows_affected: 0 })
            }
            Statement::CreateTable(_) => {
                buffer(self)?;
                Ok(ExecutionResult::CreateTable)
            }
            Statement::CreateIndex(_) => {
                buffer(self)?;
                Ok(ExecutionResult::CreateIndex)
            }
            Statement::CreateView(_) => {
                buffer(self)?;
                Ok(ExecutionResult::CreateView)
            }
            Statement::DropTable(stmt) => {
                buffer(self)?;
                self.stmt_cache.invalidate_table(&stmt.table_name);
                Ok(ExecutionResult::DropTable)
            }
            Statement::DropIndex(_) => {
                buffer(self)?;
                Ok(ExecutionResult::DropIndex)
            }
            Statement::DropView(_) => {
                buffer(self)?;
                Ok(ExecutionResult::DropView)
            }

            // SET adjusts session-local read settings; harmless inside a
            // transaction and not part of the replicated batch.
            Statement::SetVariable(stmt) => self.execute_replicated_set(stmt),

            // PRAGMA stays the no-op it is in standalone mode.
            Statement::Pragma(_) => Ok(ExecutionResult::Other { message: "PRAGMA".to_string() }),

            // PREPARE/DEALLOCATE are session-local and harmless inside a
            // transaction.
            Statement::Prepare(stmt) => self.replicated_prepare(stmt),
            Statement::Deallocate(stmt) => self.execute_deallocate(stmt),

            // EXECUTE inside an open replicated transaction (#5414):
            // substitute the prepared statement's literal parameters back into
            // its SQL *text* (the same contract the autocommit EXECUTE path
            // uses), re-parse the result, and dispatch it through this same
            // open-transaction path. A prepared INSERT therefore freezes and
            // buffers into the open transaction exactly as if its substituted
            // SQL had been issued directly — it joins the atomic COMMIT batch,
            // a mid-transaction read sees it via the speculative replay (full
            // read-your-own-writes), and ROLLBACK discards it. Substitution +
            // re-parse are synchronous, so no async re-entry is needed.
            Statement::Execute(execute_stmt) => {
                let substituted = self.substitute_execute_sql(execute_stmt)?;
                // Parse + cache the substituted text, cloning the AST out so
                // we can re-dispatch against `&mut self` without holding the
                // cache borrow.
                let prepared = self
                    .stmt_cache
                    .get_or_prepare(&substituted)
                    .map_err(|e| anyhow::anyhow!("{}", e))?;
                let statement = prepared.statement().clone();
                self.execute_in_open_txn(&substituted, &statement)
            }
            Statement::DeclareCursor(_)
            | Statement::OpenCursor(_)
            | Statement::Fetch(_)
            | Statement::CloseCursor(_) => Err(SqlError::not_supported("cursors", "#5393").into()),
            Statement::Explain(_) => Err(SqlError::not_supported("EXPLAIN", "#5393").into()),
            Statement::Analyze(_) => Err(SqlError::not_supported("ANALYZE", "#5393").into()),
            Statement::Vacuum(_) => Err(SqlError::not_supported("VACUUM", "#5393").into()),

            _ => Err(SqlError::not_supported("this statement", "#5393").into()),
        }
    }

    /// Handle `SET vibesql_*` in a replicated session. Unknown variables
    /// keep the standalone behavior (accepted as a no-op).
    fn execute_replicated_set(
        &mut self,
        stmt: &vibesql_ast::SetVariableStmt,
    ) -> Result<ExecutionResult> {
        let state = self.replication.as_mut().expect("replicated SET without state");
        let name = stmt.variable.to_ascii_lowercase();
        match name.as_str() {
            "vibesql_read_consistency" => {
                let value = set_value_string(&stmt.value)?;
                state.read_consistency = match value.to_ascii_lowercase().as_str() {
                    "local" => ReadConsistency::Local,
                    "linearizable" => ReadConsistency::Linearizable,
                    "bounded_staleness" => ReadConsistency::BoundedStaleness,
                    "read_your_writes" => ReadConsistency::ReadYourWrites,
                    other => {
                        return Err(SqlError::new(
                            SQLSTATE_INVALID_PARAMETER,
                            format!(
                                "invalid value for vibesql_read_consistency: '{other}' (expected \
                                 'local', 'linearizable', 'bounded_staleness', or \
                                 'read_your_writes')"
                            ),
                        )
                        .into())
                    }
                };
                Ok(ExecutionResult::Other { message: "SET".to_string() })
            }
            "vibesql_max_staleness_ms" => {
                state.max_staleness_ms = set_value_ms(&stmt.value, "vibesql_max_staleness_ms")?;
                Ok(ExecutionResult::Other { message: "SET".to_string() })
            }
            "vibesql_ryw_wait_ms" => {
                state.ryw_wait_ms = set_value_ms(&stmt.value, "vibesql_ryw_wait_ms")?;
                Ok(ExecutionResult::Other { message: "SET".to_string() })
            }
            // Anything else: same lenient no-op as the standalone
            // catch-all (PG clients SET all sorts of things at startup).
            //
            // SESSION-CONTEXT AUDIT (#5392): this no-op is only sound for
            // settings that do not change *write* semantics. The replicated
            // executor runs against a bare state-machine `Database` at fixed
            // defaults (see `vibesql-consensus::state_machine` module docs),
            // so a write-semantics-affecting SET accepted-and-ignored here
            // (e.g. `SET foreign_keys`, `SET sql_mode`, a session var a
            // function reads) would make this session *believe* a setting is
            // in effect while replicated writes ignore it. Do NOT add such a
            // setting to this no-op: either reject it, or capture it into the
            // proposed `TxnEntry` and materialize it deterministically. The
            // settings handled above are read-routing only and never enter a
            // replicated entry.
            _ => Ok(ExecutionResult::Other { message: "SET".to_string() }),
        }
    }

    /// Execute a parsed statement, then make it durable before it is
    /// acknowledged.
    ///
    /// For a durable (WAL-backed) database (#6773), a statement that may have
    /// written and leaves the session outside an explicit transaction
    /// (autocommit statements, `COMMIT`, the outermost `RELEASE`) is not
    /// reported as successful until a WAL durability barrier covering it has
    /// succeeded. The barrier runs after the database lock is released — it
    /// is queued behind this statement's WAL entries, so it still covers them
    /// — letting concurrent writers share one fsync. For an in-memory
    /// database the barrier is a no-op.
    ///
    /// The single-writer lock (#6910) of an autocommit write is released
    /// before the barrier, for the same reason.
    async fn execute_statement(
        &mut self,
        statement: &vibesql_ast::Statement,
    ) -> Result<ExecutionResult> {
        let result = self.execute_statement_inner(statement).await;
        self.release_writer_if_autocommit().await;
        let result = result?;
        if statement_may_write(statement) && !self.txn_manager.in_transaction() {
            self.durability_barrier().await?;
        }
        Ok(result)
    }

    /// Wait until every WAL entry emitted so far is durable per the
    /// database's durability mode (no-op without a WAL).
    async fn durability_barrier(&mut self) -> Result<()> {
        let engine = match &self.wal_engine {
            Some(engine) => engine.clone(),
            None => {
                let engine = self.db.read().await.persistence_engine_handle();
                self.wal_engine = Some(engine.clone());
                engine
            }
        };
        if let Some(engine) = engine {
            // SQLSTATE 58030 (io_error): HTTP maps a structured error to 500
            // and pgwire carries the code, so a client never mistakes this
            // for a rejected statement — it was applied in memory, but its
            // durability is unknown.
            crate::persistence::durability_barrier(engine).await.map_err(|e| {
                SqlError::new(
                    crate::persistence::SQLSTATE_IO_ERROR,
                    format!(
                        "the statement was applied but could not be made durable in the WAL: {e}"
                    ),
                )
            })?;
        }
        Ok(())
    }

    /// Execute a parsed statement
    ///
    /// Reads take the database read lock for the statement only. Mutations
    /// (INSERT/UPDATE/DELETE/DDL/…) first become the database's single writer
    /// ([`Self::prepare_write`], #6910), then take the write lock for the
    /// statement only.
    async fn execute_statement_inner(
        &mut self,
        statement: &vibesql_ast::Statement,
    ) -> Result<ExecutionResult> {
        use vibesql_ast::Statement;

        // Replicated sessions never reach this path through `execute`;
        // the only way in is the named prepared-statement machinery
        // (`execute_prepared`), which executes from a bound AST without
        // the SQL text the consensus propose path needs.
        if self.replication.is_some() {
            return Err(SqlError::not_supported(
                "prepared-statement execution against the replicated database",
                "#5393",
            )
            .into());
        }

        match statement {
            // Read-only operations use read lock for concurrent execution
            Statement::Select(select_stmt) => {
                self.note_transaction_read();
                let db = self.db.read().await;
                let executor = vibesql_executor::SelectExecutor::new(&db);
                // Resolve real column names from the SELECT list (aliases,
                // derived expression names, schema-expanded `*`), matching
                // the executor's standalone behavior, instead of `col{i}`
                // placeholders (#5427). The replicated read path resolves
                // the same way, keeping the two label-for-label identical.
                let select_result = executor.execute_with_columns(select_stmt)?;

                let result_rows: Vec<Row> = select_result
                    .rows
                    .into_iter()
                    .map(|r| Row { values: r.values.to_vec() })
                    .collect();
                let columns =
                    select_result.columns.into_iter().map(|name| Column { name }).collect();

                Ok(ExecutionResult::Select { rows: result_rows, columns })
            }

            // Write operations require exclusive write lock
            Statement::Insert(insert_stmt) => {
                self.prepare_write().await?;
                let mut db = self.db.write().await;
                let affected = vibesql_executor::InsertExecutor::execute(&mut db, insert_stmt)?;
                // Track changes count for changes() and total_changes() functions
                db.set_last_changes_count(affected);
                db.increment_total_changes_count(affected);
                // Invalidate cache for modified table
                self.stmt_cache.invalidate_table(&insert_stmt.table_name);
                Ok(ExecutionResult::Insert { rows_affected: affected })
            }

            Statement::Update(update_stmt) => {
                self.prepare_write().await?;
                let mut db = self.db.write().await;
                let affected = vibesql_executor::UpdateExecutor::execute(update_stmt, &mut db)?;
                // Track changes count for changes() and total_changes() functions
                db.set_last_changes_count(affected);
                db.increment_total_changes_count(affected);
                // Invalidate cache for modified table
                self.stmt_cache.invalidate_table(&update_stmt.table_name);
                Ok(ExecutionResult::Update { rows_affected: affected })
            }

            Statement::Delete(delete_stmt) => {
                self.prepare_write().await?;
                let mut db = self.db.write().await;
                let affected = vibesql_executor::DeleteExecutor::execute(delete_stmt, &mut db)?;
                // Track changes count for changes() and total_changes() functions
                db.set_last_changes_count(affected);
                db.increment_total_changes_count(affected);
                // Invalidate cache for modified table
                self.stmt_cache.invalidate_table(&delete_stmt.table_name);
                Ok(ExecutionResult::Delete { rows_affected: affected })
            }

            // DDL operations require exclusive write lock
            Statement::CreateTable(create_stmt) => {
                self.prepare_write().await?;
                let mut db = self.db.write().await;
                vibesql_executor::CreateTableExecutor::execute(create_stmt, &mut db)?;
                Ok(ExecutionResult::CreateTable)
            }

            Statement::CreateIndex(index_stmt) => {
                self.prepare_write().await?;
                let mut db = self.db.write().await;
                vibesql_executor::CreateIndexExecutor::execute(index_stmt, &mut db)?;
                Ok(ExecutionResult::CreateIndex)
            }

            Statement::CreateView(view_stmt) => {
                self.prepare_write().await?;
                let mut db = self.db.write().await;
                vibesql_executor::advanced_objects::execute_create_view(view_stmt, &mut db)?;
                Ok(ExecutionResult::CreateView)
            }

            Statement::DropTable(drop_stmt) => {
                self.prepare_write().await?;
                let mut db = self.db.write().await;
                vibesql_executor::DropTableExecutor::execute(drop_stmt, &mut db)?;
                // Invalidate cache for dropped table
                self.stmt_cache.invalidate_table(&drop_stmt.table_name);
                Ok(ExecutionResult::DropTable)
            }

            Statement::DropIndex(drop_stmt) => {
                self.prepare_write().await?;
                let mut db = self.db.write().await;
                vibesql_executor::DropIndexExecutor::execute(drop_stmt, &mut db)?;
                Ok(ExecutionResult::DropIndex)
            }

            Statement::DropView(drop_stmt) => {
                self.prepare_write().await?;
                let mut db = self.db.write().await;
                vibesql_executor::advanced_objects::execute_drop_view(drop_stmt, &mut db)?;
                Ok(ExecutionResult::DropView)
            }

            // ANALYZE updates statistics, requires write lock
            Statement::Analyze(analyze_stmt) => {
                self.prepare_write().await?;
                let mut db = self.db.write().await;
                let message = vibesql_executor::AnalyzeExecutor::execute(analyze_stmt, &mut db)?;
                // Extract table count from message - the executor returns a message like
                // "ANALYZE completed - N table(s) analyzed"
                let tables_analyzed =
                    if analyze_stmt.table_name.is_some() { 1 } else { db.list_tables().len() };
                let _ = message; // Message is informational, we track count
                Ok(ExecutionResult::Analyze { tables_analyzed })
            }

            // VACUUM maps to MVCC garbage collection (no-op when MVCC is
            // disabled), requires write lock
            Statement::Vacuum(vacuum_stmt) => {
                if vacuum_stmt.into_file.is_some() {
                    return Err(anyhow::anyhow!("VACUUM INTO is not supported in VibeSQL"));
                }
                self.prepare_write().await?;
                let mut db = self.db.write().await;
                let _reclaimed = db.vacuum_mvcc().map_err(|e| anyhow::anyhow!("{}", e))?;
                Ok(ExecutionResult::Other { message: "VACUUM".to_string() })
            }

            // Session-local operations (no db lock needed)
            Statement::Prepare(prepare_stmt) => self.execute_prepare(prepare_stmt),

            Statement::Execute(execute_stmt) => self.execute_execute(execute_stmt).await,

            Statement::Deallocate(deallocate_stmt) => self.execute_deallocate(deallocate_stmt),

            Statement::DeclareCursor(declare_stmt) => self.execute_declare_cursor(declare_stmt),

            Statement::OpenCursor(open_stmt) => {
                // OpenCursor needs read access to execute the cursor's query
                self.note_transaction_read();
                let db = self.db.read().await;
                CursorExecutor::open(&mut self.cursors, open_stmt, &db)
                    .map_err(|e| anyhow::anyhow!("{}", e))?;
                Ok(ExecutionResult::OpenCursor { cursor_name: open_stmt.cursor_name.clone() })
            }

            Statement::Fetch(fetch_stmt) => self.execute_fetch(fetch_stmt),

            Statement::CloseCursor(close_stmt) => self.execute_close_cursor(close_stmt),

            // Transaction control
            Statement::BeginTransaction(_) => self.begin_transaction().await,

            Statement::Commit(_) => self.commit().await,

            Statement::Rollback(_) => self.rollback().await,

            // Savepoints (#6654): delegate to the same `Database` API the
            // CLI uses (`vibesql-cli/src/executor/mod.rs`) instead of
            // no-opping. `SAVEPOINT` outside an explicit `BEGIN` and the
            // matching outermost `RELEASE` implicitly open/close a
            // transaction at the storage layer (SQLite autocommit
            // semantics) bypassing this session's own `begin`/`commit`, so
            // `txn_manager.sync_active` re-syncs the session-level active
            // flag the wire protocol's `ReadyForQuery` status reports.
            Statement::Savepoint(savepoint_stmt) => {
                self.prepare_write().await?;
                let mut db = self.db.write().await;
                let message = vibesql_executor::SavepointExecutor::execute(savepoint_stmt, &mut db)
                    .map_err(|e| anyhow::anyhow!("{}", e))?;
                self.txn_manager.sync_active(db.in_transaction());
                Ok(ExecutionResult::Other { message })
            }

            Statement::RollbackToSavepoint(savepoint_stmt) => {
                self.prepare_write().await?;
                let mut db = self.db.write().await;
                let message =
                    vibesql_executor::RollbackToSavepointExecutor::execute(savepoint_stmt, &mut db)
                        .map_err(|e| anyhow::anyhow!("{}", e))?;
                self.txn_manager.sync_active(db.in_transaction());
                Ok(ExecutionResult::Other { message })
            }

            Statement::ReleaseSavepoint(release_stmt) => {
                self.prepare_write().await?;
                let mut db = self.db.write().await;
                let message =
                    vibesql_executor::ReleaseSavepointExecutor::execute(release_stmt, &mut db)
                        .map_err(|e| anyhow::anyhow!("{}", e))?;
                self.txn_manager.sync_active(db.in_transaction());
                Ok(ExecutionResult::Other { message })
            }

            // `PRAGMA busy_timeout [= <ms>]` (#6910): this session's wait
            // for the writer lock, as in SQLite.
            Statement::Pragma(pragma_stmt)
                if pragma_stmt.name.eq_ignore_ascii_case("busy_timeout") =>
            {
                self.execute_busy_timeout_pragma(pragma_stmt)
            }

            // PRAGMA statements are SQLite-specific configuration commands
            // We parse them for compatibility but treat them as no-ops
            Statement::Pragma(_pragma_stmt) => {
                Ok(ExecutionResult::Other { message: "PRAGMA".to_string() })
            }

            // EXPLAIN and EXPLAIN QUERY PLAN
            Statement::Explain(explain_stmt) => {
                self.note_transaction_read();
                let db = self.db.read().await;
                let result = vibesql_executor::ExplainExecutor::execute(explain_stmt, &db)?;

                // Format based on the statement options
                let plan_text = if explain_stmt.query_plan {
                    // SQLite-style EXPLAIN QUERY PLAN output
                    result.to_sqlite_eqp()
                } else {
                    match explain_stmt.format {
                        vibesql_ast::ExplainFormat::Json => result.to_json(),
                        vibesql_ast::ExplainFormat::Text => result.to_text(),
                    }
                };

                Ok(ExecutionResult::Explain {
                    plan_text,
                    columns: vec![Column { name: "QUERY PLAN".to_string() }],
                })
            }

            _ => {
                // For now, return a generic success for other statements
                Ok(ExecutionResult::Other { message: "Command completed successfully".to_string() })
            }
        }
    }

    /// Execute PREPARE statement - registers a named prepared statement
    fn execute_prepare(
        &mut self,
        prepare_stmt: &vibesql_ast::PrepareStmt,
    ) -> Result<ExecutionResult> {
        use vibesql_ast::PreparedStatementBody;

        let name = prepare_stmt.name.clone();

        // Get the SQL string to prepare
        let sql = match &prepare_stmt.statement {
            PreparedStatementBody::SqlString(s) => s.clone(),
            PreparedStatementBody::ParsedStatement(_stmt) => {
                // For parsed statements, we need to re-serialize to SQL for caching
                // For now, we'll create a prepared statement directly from the AST
                // This is a simplified approach - a full implementation would
                // need to serialize the AST back to SQL or work with AST directly
                return Err(anyhow::anyhow!(
                    "PREPARE ... AS syntax not yet supported. Use PREPARE ... FROM 'sql_string' instead"
                ));
            }
        };

        // Create the prepared statement
        let prepared = self
            .stmt_cache
            .get_or_prepare(&sql)
            .map_err(|e| anyhow::anyhow!("Failed to prepare statement: {}", e))?;

        // Store in named statements registry
        self.named_statements.insert(name.clone(), prepared);

        Ok(ExecutionResult::Prepare { statement_name: name })
    }

    /// Execute EXECUTE statement - runs a named prepared statement
    fn execute_execute(
        &mut self,
        execute_stmt: &vibesql_ast::ExecuteStmt,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ExecutionResult>> + Send + '_>>
    {
        let name = execute_stmt.name.clone();
        let param_exprs = execute_stmt.params.clone();

        Box::pin(async move {
            // Look up the named statement
            let prepared = self
                .named_statements
                .get(&name)
                .ok_or_else(|| anyhow::anyhow!("Prepared statement '{}' not found", name))?
                .clone();

            // Evaluate parameter expressions to get values
            let params: Vec<SqlValue> =
                param_exprs.iter().map(evaluate_expression).collect::<Result<Vec<_>>>()?;

            // Execute the prepared statement with parameters
            self.execute_prepared(&prepared, &params).await
        })
    }

    /// Execute DEALLOCATE statement - removes a named prepared statement
    fn execute_deallocate(
        &mut self,
        deallocate_stmt: &vibesql_ast::DeallocateStmt,
    ) -> Result<ExecutionResult> {
        use vibesql_ast::DeallocateTarget;

        match &deallocate_stmt.target {
            DeallocateTarget::Name(name) => {
                if self.named_statements.remove(name).is_none() {
                    return Err(anyhow::anyhow!("Prepared statement '{}' not found", name));
                }
                Ok(ExecutionResult::Deallocate { statement_name: name.clone() })
            }
            DeallocateTarget::All => {
                let count = self.named_statements.len();
                self.named_statements.clear();
                Ok(ExecutionResult::Other {
                    message: format!("Deallocated {} prepared statement(s)", count),
                })
            }
        }
    }

    /// Get prepared statement cache statistics
    #[allow(dead_code)]
    pub fn cache_stats(&self) -> PreparedStatementCacheStats {
        self.stmt_cache.stats()
    }

    /// Clear the prepared statement cache
    #[allow(dead_code)]
    pub fn clear_cache(&self) {
        self.stmt_cache.clear();
    }

    /// Begin a transaction (SQLite `BEGIN DEFERRED` semantics, #6910).
    ///
    /// Takes no lock: the session becomes the database's writer — and its
    /// storage-layer transaction begins — at its first write
    /// ([`Self::prepare_write`]). A transaction that only reads never blocks
    /// or waits for anyone. The session tracks an "in a transaction" flag,
    /// which the wire protocol reports as the `ReadyForQuery` status.
    pub async fn begin_transaction(&mut self) -> Result<ExecutionResult> {
        self.txn_manager.begin().map_err(|e| anyhow::anyhow!("{}", e))?;
        self.txn_read_generation = None;
        Ok(ExecutionResult::Begin)
    }

    /// Commit the current transaction
    ///
    /// Commits the session's storage transaction (if it wrote) and releases
    /// the writer lock.
    ///
    /// A failed storage commit is classified by whether the storage
    /// transaction is still open afterwards (#6910 review):
    /// - **Still open** (the commit was refused before it applied): the transaction stays open and
    ///   the lock held, so the client can fix it or `ROLLBACK`.
    /// - **Gone** (the usual case: `commit_transaction` ends the transaction and logs its commit
    ///   *before* the durable-mode `fsync`, so the failure was the sync): the changes are applied
    ///   and cannot be rolled back. The session's transaction ends, the lock is released, and the
    ///   error is SQLSTATE `58030` saying so — never a state where a later `ROLLBACK` would falsely
    ///   report undoing applied rows, or a retry would apply them twice.
    pub async fn commit(&mut self) -> Result<ExecutionResult> {
        if !self.txn_manager.in_transaction() {
            return Err(anyhow::anyhow!(
                "{}",
                crate::transaction::TransactionError::NoActiveTransaction
            ));
        }
        if self.writer.is_some() {
            let mut db = self.db.write().await;
            if db.in_transaction() {
                if let Err(e) = db.commit_transaction() {
                    if db.in_transaction() {
                        return Err(anyhow::anyhow!("Failed to commit transaction: {}", e));
                    }
                    drop(db);
                    self.end_transaction();
                    return Err(SqlError::new(
                        crate::persistence::SQLSTATE_IO_ERROR,
                        format!(
                            "COMMIT applied but durability could not be confirmed: {e}. The \
                             transaction's changes are applied and visible and can no longer be \
                             rolled back, but they may not survive a crash; the transaction has \
                             ended. Do not retry it blindly"
                        ),
                    )
                    .into());
                }
            }
        }
        self.end_transaction();
        Ok(ExecutionResult::Commit)
    }

    /// Rollback the current transaction
    ///
    /// Discards this session's changes: its storage transaction began under
    /// the writer lock it still holds, so the restored state is exactly the
    /// state before its first write, and no other session's write is undone.
    pub async fn rollback(&mut self) -> Result<ExecutionResult> {
        if !self.txn_manager.in_transaction() {
            return Err(anyhow::anyhow!(
                "{}",
                crate::transaction::TransactionError::NoActiveTransaction
            ));
        }
        if self.writer.is_some() {
            let mut db = self.db.write().await;
            if db.in_transaction() {
                db.rollback_transaction()
                    .map_err(|e| anyhow::anyhow!("Failed to rollback transaction: {}", e))?;
            }
        }
        self.end_transaction();
        Ok(ExecutionResult::Rollback)
    }

    /// Clear the session's transaction state and release the writer lock
    /// (after the storage transaction was committed or rolled back).
    fn end_transaction(&mut self) {
        let _ = self.txn_manager.rollback();
        self.txn_read_generation = None;
        self.writer = None;
    }

    /// `PRAGMA busy_timeout` (query) / `PRAGMA busy_timeout = <ms>` (set,
    /// this session only). Like SQLite, a negative value means 0 (fail at
    /// once) and the statement returns the timeout in effect.
    fn execute_busy_timeout_pragma(
        &mut self,
        pragma: &vibesql_ast::PragmaStmt,
    ) -> Result<ExecutionResult> {
        use vibesql_ast::PragmaValue;
        if let Some(value) = &pragma.value {
            let text = match value {
                PragmaValue::Number(s)
                | PragmaValue::SignedNumber(s)
                | PragmaValue::String(s)
                | PragmaValue::Identifier(s) => s,
            };
            let ms: i64 = text.trim().parse().map_err(|_| {
                SqlError::new(
                    SQLSTATE_INVALID_PARAMETER,
                    format!("busy_timeout expects an integer number of milliseconds, got {text:?}"),
                )
            })?;
            self.busy_timeout = Some(Duration::from_millis(ms.max(0) as u64));
        }
        let ms = i64::try_from(self.busy_timeout().as_millis()).unwrap_or(i64::MAX);
        Ok(ExecutionResult::Select {
            rows: vec![Row { values: vec![SqlValue::Bigint(ms)] }],
            columns: vec![Column { name: "timeout".to_string() }],
        })
    }

    /// Execute DECLARE CURSOR statement
    fn execute_declare_cursor(
        &mut self,
        stmt: &vibesql_ast::DeclareCursorStmt,
    ) -> Result<ExecutionResult> {
        CursorExecutor::declare(&mut self.cursors, stmt).map_err(|e| anyhow::anyhow!("{}", e))?;
        Ok(ExecutionResult::DeclareCursor { cursor_name: stmt.cursor_name.clone() })
    }

    /// Execute FETCH statement
    fn execute_fetch(&mut self, stmt: &vibesql_ast::FetchStmt) -> Result<ExecutionResult> {
        let fetch_result: CursorFetchResult =
            CursorExecutor::fetch(&mut self.cursors, stmt).map_err(|e| anyhow::anyhow!("{}", e))?;

        // Convert cursor rows to session rows
        let rows: Vec<Row> =
            fetch_result.rows.iter().map(|r| Row { values: r.values.to_vec() }).collect();
        let columns: Vec<Column> =
            fetch_result.columns.iter().map(|name| Column { name: name.clone() }).collect();

        Ok(ExecutionResult::Fetch { rows, columns })
    }

    /// Execute CLOSE CURSOR statement
    fn execute_close_cursor(
        &mut self,
        stmt: &vibesql_ast::CloseCursorStmt,
    ) -> Result<ExecutionResult> {
        CursorExecutor::close(&mut self.cursors, stmt).map_err(|e| anyhow::anyhow!("{}", e))?;
        Ok(ExecutionResult::CloseCursor { cursor_name: stmt.cursor_name.clone() })
    }
}

/// Roll back the storage transaction a dropped/closed session left open.
///
/// Called only by the session that holds the database's writer lock, before
/// it releases the lock: only the writer can have opened the storage
/// transaction, so an open one is the abandoned session's.
///
/// The permit is released only after a successful rollback; if the rollback
/// fails, writes to the database are disabled and the permit is kept
/// forever ([`crate::writer::rollback_then_release`]).
async fn rollback_abandoned_transaction(db: &SharedDatabase, permit: WriterPermit) {
    let mut guard = db.write().await;
    rollback_abandoned_locked(&mut guard, permit);
}

fn rollback_abandoned_locked(db: &mut vibesql_storage::Database, permit: WriterPermit) {
    crate::writer::rollback_then_release(db, permit, "a transaction abandoned by a closed session");
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.replication.is_some() {
            return;
        }
        let Some(permit) = self.writer.take() else {
            return;
        };
        // A session dropped while it is the writer (connection task aborted,
        // HTTP request cancelled mid-statement): roll back its transaction,
        // then release the writer lock.
        let db = self.db.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move { rollback_abandoned_transaction(&db, permit).await });
        } else if let Ok(mut guard) = db.as_arc().try_write() {
            rollback_abandoned_locked(&mut guard, permit);
        } else {
            // Fail closed: keep the database's writer lock rather than let
            // other sessions write into a transaction that may still be open.
            tracing::error!(
                "session dropped outside a runtime while it was the writer; its transaction \
                 could not be rolled back, so the database's writer lock stays held"
            );
            std::mem::forget(permit);
        }
    }
}

/// Transaction-control statements (rejected by stateless sessions).
fn is_transaction_control(statement: &vibesql_ast::Statement) -> bool {
    use vibesql_ast::Statement;
    matches!(
        statement,
        Statement::BeginTransaction(_)
            | Statement::Commit(_)
            | Statement::Rollback(_)
            | Statement::Savepoint(_)
            | Statement::RollbackToSavepoint(_)
            | Statement::ReleaseSavepoint(_)
    )
}

/// Whether `statement` may emit WAL entries and therefore needs a durability
/// barrier before it is acknowledged (#6773). Conservative: anything that is
/// not a known read-only or session-local statement counts as a write.
fn statement_may_write(statement: &vibesql_ast::Statement) -> bool {
    use vibesql_ast::Statement;
    !matches!(
        statement,
        Statement::Select(_)
            | Statement::Explain(_)
            | Statement::Prepare(_)
            | Statement::Deallocate(_)
            | Statement::DeclareCursor(_)
            | Statement::OpenCursor(_)
            | Statement::Fetch(_)
            | Statement::CloseCursor(_)
            | Statement::Pragma(_)
    )
}

/// Extract a string value from a `SET` statement's value expression.
fn set_value_string(expr: &vibesql_ast::Expression) -> Result<String> {
    match evaluate_expression(expr)? {
        SqlValue::Varchar(s) | SqlValue::Character(s) => Ok(s.to_string()),
        other => Err(SqlError::new(
            SQLSTATE_INVALID_PARAMETER,
            format!("expected a string value, got {}", other.type_name()),
        )
        .into()),
    }
}

/// Extract a non-negative millisecond value from a `SET` statement's
/// value expression.
fn set_value_ms(expr: &vibesql_ast::Expression, variable: &str) -> Result<u64> {
    let value = evaluate_expression(expr)?;
    let ms = match value {
        SqlValue::Integer(n) | SqlValue::Bigint(n) => n,
        SqlValue::Smallint(n) => i64::from(n),
        // Already a non-negative `u64`; no range check needed.
        SqlValue::Unsigned(n) => return Ok(n),
        other => {
            return Err(SqlError::new(
                SQLSTATE_INVALID_PARAMETER,
                format!("{variable} expects a non-negative integer, got {}", other.type_name()),
            )
            .into())
        }
    };
    u64::try_from(ms).map_err(|_| {
        anyhow::Error::from(SqlError::new(
            SQLSTATE_INVALID_PARAMETER,
            format!("{variable} must be non-negative"),
        ))
    })
}

/// Substitute a prepared statement's positional (`?`) and numbered (`$N`)
/// placeholders with rendered SQL literals, for routing a replicated
/// `EXECUTE` through the SQL-text propose path (#5393).
///
/// `?` placeholders are consumed left to right; `$N` placeholders refer to
/// `params[N - 1]`. String/quote-bearing literals are rendered safely via
/// [`vibesql_ast::ToSql`] (the same escaping the wire `Bind` path uses), so
/// values containing quotes cannot break out of the statement. Placeholders
/// inside string literals are not substituted.
pub(crate) fn substitute_named_params(sql: &str, params: &[SqlValue]) -> String {
    use vibesql_ast::pretty_print::ToSql;

    let mut out = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();
    let mut positional = 0usize;
    // Track whether we are inside a single- or double-quoted string literal
    // so placeholders in literal text are left untouched.
    let mut in_single = false;
    let mut in_double = false;

    while let Some(c) = chars.next() {
        match c {
            '\'' if !in_double => {
                in_single = !in_single;
                out.push(c);
            }
            '"' if !in_single => {
                in_double = !in_double;
                out.push(c);
            }
            '?' if !in_single && !in_double => {
                match params.get(positional) {
                    Some(v) => out.push_str(&v.to_sql()),
                    None => out.push('?'),
                }
                positional += 1;
            }
            '$' if !in_single && !in_double && chars.peek().is_some_and(char::is_ascii_digit) => {
                let mut digits = String::new();
                while chars.peek().is_some_and(char::is_ascii_digit) {
                    digits.push(chars.next().unwrap());
                }
                let idx: usize = digits.parse().unwrap_or(0);
                match idx.checked_sub(1).and_then(|i| params.get(i)) {
                    Some(v) => out.push_str(&v.to_sql()),
                    None => {
                        out.push('$');
                        out.push_str(&digits);
                    }
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// Evaluate an expression to a SqlValue (for EXECUTE parameters)
fn evaluate_expression(expr: &vibesql_ast::Expression) -> Result<SqlValue> {
    use vibesql_ast::Expression;

    match expr {
        // Expression::Literal wraps SqlValue directly
        Expression::Literal(val) => Ok(val.clone()),
        Expression::UnaryOp { op, expr: operand } => {
            // Handle negative numbers
            if let vibesql_ast::UnaryOperator::Minus = op {
                let val = evaluate_expression(operand)?;
                match val {
                    SqlValue::Integer(n) => Ok(SqlValue::Integer(-n)),
                    SqlValue::Bigint(n) => Ok(SqlValue::Bigint(-n)),
                    SqlValue::Float(n) => Ok(SqlValue::Float(-n)),
                    SqlValue::Double(n) => Ok(SqlValue::Double(-n)),
                    SqlValue::Numeric(n) => Ok(SqlValue::Numeric(-n)),
                    _ => Err(anyhow::anyhow!("Cannot negate non-numeric value")),
                }
            } else {
                Err(anyhow::anyhow!("Unsupported unary operator in EXECUTE parameter"))
            }
        }
        _ => Err(anyhow::anyhow!(
            "Unsupported expression type in EXECUTE parameters. Only literals are currently supported."
        )),
    }
}

#[cfg(test)]
mod tests {
    use vibesql_storage::Database;

    use super::*;

    fn create_shared_db() -> SharedDatabase {
        SharedDatabase::new(Database::new())
    }

    #[test]
    fn test_session_creation() {
        let db = create_shared_db();
        let session = Session::new("testdb".to_string(), "testuser".to_string(), db);
        assert_eq!(session.database, "testdb");
        assert_eq!(session.user, "testuser");
        assert!(!session.in_transaction());
    }

    fn ids(result: ExecutionResult) -> Vec<SqlValue> {
        match result {
            ExecutionResult::Select { rows, .. } => {
                rows.into_iter().map(|r| r.values[0].clone()).collect()
            }
            other => panic!("expected rows, got {other:?}"),
        }
    }

    fn busy_code(err: &anyhow::Error) -> Option<&'static str> {
        err.downcast_ref::<SqlError>().map(|e| e.code)
    }

    /// #6910: transactions are per session. `BEGIN` is DEFERRED (takes no
    /// lock), so two sessions can both be in a transaction; only the first
    /// to write becomes the writer, and the other's write is busy.
    #[tokio::test]
    async fn test_begin_is_deferred_and_writes_are_single_writer() {
        let db = create_shared_db();
        let mut a = Session::new("t".into(), "u".into(), db.clone());
        let mut b = Session::new("t".into(), "u".into(), db.clone());
        a.execute("CREATE TABLE t (id INT)").await.unwrap();
        a.begin_transaction().await.unwrap();
        b.begin_transaction().await.unwrap();
        assert!(a.in_transaction() && b.in_transaction());
        assert!(!a.holds_writer_lock() && !b.holds_writer_lock(), "BEGIN takes no lock");

        a.execute("INSERT INTO t VALUES (1)").await.unwrap();
        assert!(a.holds_writer_lock(), "the first write takes the writer lock");
        b.execute("PRAGMA busy_timeout = 30").await.unwrap();
        let err = b.execute("INSERT INTO t VALUES (2)").await.unwrap_err();
        assert_eq!(busy_code(&err), Some(crate::writer::SQLSTATE_BUSY), "{err:#}");
        assert!(b.in_transaction(), "a busy write leaves the transaction open");
        assert!(!b.holds_writer_lock());

        a.commit().await.unwrap();
        assert!(!a.holds_writer_lock(), "COMMIT releases the writer lock");
        // b never read, so its first write simply takes the free lock.
        b.execute("INSERT INTO t VALUES (2)").await.unwrap();
        b.commit().await.unwrap();
        assert_eq!(
            ids(a.execute("SELECT id FROM t ORDER BY id").await.unwrap()),
            vec![SqlValue::Integer(1), SqlValue::Integer(2)]
        );
    }

    /// #6910 (the point of the issue): A's ROLLBACK undoes only A's changes,
    /// never B's acknowledged autocommit write, which waited for A.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_rollback_never_discards_another_sessions_autocommit_write() {
        let db = create_shared_db();
        let mut a = Session::new("t".into(), "u".into(), db.clone());
        a.execute("CREATE TABLE t (id INT)").await.unwrap();
        a.execute("BEGIN").await.unwrap();
        a.execute("INSERT INTO t VALUES (99)").await.unwrap();

        let b_db = db.clone();
        let b = tokio::spawn(async move {
            let mut b = Session::new("t".into(), "u".into(), b_db);
            b.execute("INSERT INTO t VALUES (1)").await.map(|_| ())
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!b.is_finished(), "B's write must wait for A's transaction");
        a.execute("ROLLBACK").await.unwrap();
        b.await.unwrap().unwrap();
        a.execute("BEGIN").await.unwrap();
        a.execute("DELETE FROM t WHERE id = 1").await.unwrap();
        a.execute("ROLLBACK").await.unwrap();
        assert_eq!(ids(a.execute("SELECT id FROM t").await.unwrap()), vec![SqlValue::Integer(1)]);
    }

    /// #6910 upgrade rule: a deferred transaction that read before another
    /// writer was active cannot become the writer — busy immediately, no
    /// deadlock, no waiting out the timeout. After ROLLBACK it can retry.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_stale_read_then_write_upgrade_is_busy_not_deadlock() {
        let db = create_shared_db();
        let mut a = Session::new("t".into(), "u".into(), db.clone());
        let mut b = Session::new("t".into(), "u".into(), db.clone());
        a.execute("CREATE TABLE t (id INT, n INT)").await.unwrap();
        a.execute("INSERT INTO t VALUES (1, 0)").await.unwrap();

        a.execute("BEGIN").await.unwrap();
        b.execute("BEGIN").await.unwrap();
        a.execute("SELECT n FROM t").await.unwrap();
        b.execute("SELECT n FROM t").await.unwrap();
        a.execute("UPDATE t SET n = n + 1").await.unwrap();
        let started = std::time::Instant::now();
        let err = b.execute("UPDATE t SET n = n + 1").await.unwrap_err();
        assert_eq!(busy_code(&err), Some(crate::writer::SQLSTATE_BUSY), "{err:#}");
        assert!(started.elapsed() < Duration::from_secs(1), "must not wait out the timeout");
        a.execute("COMMIT").await.unwrap();
        // Still refused after A commits: B's read is stale.
        let err = b.execute("UPDATE t SET n = n + 1").await.unwrap_err();
        assert_eq!(busy_code(&err), Some(crate::writer::SQLSTATE_BUSY), "{err:#}");
        b.execute("ROLLBACK").await.unwrap();

        b.execute("BEGIN").await.unwrap();
        b.execute("SELECT n FROM t").await.unwrap();
        b.execute("UPDATE t SET n = n + 1").await.unwrap();
        b.execute("COMMIT").await.unwrap();
        assert_eq!(ids(a.execute("SELECT n FROM t").await.unwrap()), vec![SqlValue::Integer(2)]);
    }

    /// `PRAGMA busy_timeout` reports and sets this session's timeout.
    #[tokio::test]
    async fn test_busy_timeout_pragma() {
        let db = create_shared_db();
        db.writer_gate().set_busy_timeout_ms(1234);
        let mut s = Session::new("t".into(), "u".into(), db);
        assert_eq!(
            ids(s.execute("PRAGMA busy_timeout").await.unwrap()),
            vec![SqlValue::Bigint(1234)]
        );
        assert_eq!(
            ids(s.execute("PRAGMA busy_timeout = 50").await.unwrap()),
            vec![SqlValue::Bigint(50)]
        );
        assert_eq!(
            ids(s.execute("PRAGMA busy_timeout = -5").await.unwrap()),
            vec![SqlValue::Bigint(0)]
        );
    }

    /// Stateless (HTTP) sessions reject transaction control; dropping a
    /// session that is the writer rolls its transaction back, then releases
    /// the writer lock.
    #[tokio::test]
    async fn test_stateless_rejects_txn_control_and_drop_rolls_back() {
        let db = create_shared_db();
        let mut http = Session::new("t".into(), "u".into(), db.clone()).stateless();
        for sql in ["BEGIN", "COMMIT", "ROLLBACK", "SAVEPOINT s", "RELEASE s"] {
            assert!(http.execute(sql).await.is_err(), "{sql} must be rejected");
        }
        assert!(!db.read().await.in_transaction());
        http.execute("CREATE TABLE t (id INT)").await.unwrap();

        let mut session = Session::new("t".into(), "u".into(), db.clone());
        session.execute("BEGIN").await.unwrap();
        session.execute("INSERT INTO t VALUES (1)").await.unwrap();
        assert!(db.writer_gate().is_held());
        drop(session);
        for _ in 0..100 {
            if !db.writer_gate().is_held() {
                assert!(!db.read().await.in_transaction(), "rolled back before release");
                assert!(db.query("SELECT * FROM t").await.unwrap().rows.is_empty());
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("dropping a session must roll back its open transaction");
    }

    /// A WAL sink whose fsync fails on demand.
    struct FailingSyncSink {
        inner: std::io::Cursor<Vec<u8>>,
        fail: Arc<std::sync::atomic::AtomicBool>,
    }

    impl std::io::Write for FailingSyncSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            std::io::Write::write(&mut self.inner, buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl std::io::Seek for FailingSyncSink {
        fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
            std::io::Seek::seek(&mut self.inner, pos)
        }
    }

    impl vibesql_storage::wal::WalSink for FailingSyncSink {
        fn sync_durable(&mut self) -> std::io::Result<()> {
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(std::io::Error::other("injected fsync failure"));
            }
            Ok(())
        }
        fn provides_durable_sync(&self) -> bool {
            true
        }
    }

    /// #6910 review (HIGH): in durable mode a COMMIT whose fsync fails has
    /// already committed (storage ends the transaction and logs the commit
    /// before syncing). The session must not keep a phantom transaction: the
    /// error is 58030 "applied but durability could not be confirmed", the
    /// writer lock is released, a later ROLLBACK does not claim to undo the
    /// rows, and nothing is applied twice.
    #[tokio::test]
    async fn test_commit_sync_failure_reports_applied_and_ends_transaction() {
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sink =
            FailingSyncSink { inner: std::io::Cursor::new(Vec::new()), fail: Arc::clone(&fail) };
        let config = vibesql_storage::wal::PersistenceConfig {
            durability_mode: vibesql_storage::wal::DurabilityMode::Durable,
            ..Default::default()
        };
        let engine = vibesql_storage::wal::PersistenceEngine::with_writer(sink, config).unwrap();
        let mut database = Database::new();
        database.enable_persistence(engine);
        let db = SharedDatabase::new(database);

        let mut s = Session::new("t".into(), "u".into(), db.clone());
        s.execute("CREATE TABLE t (id INT)").await.unwrap();
        s.execute("BEGIN").await.unwrap();
        s.execute("INSERT INTO t VALUES (1)").await.unwrap();
        fail.store(true, std::sync::atomic::Ordering::SeqCst);

        let err = s.execute("COMMIT").await.unwrap_err();
        let sql = err.downcast_ref::<SqlError>().expect("structured error");
        assert_eq!(sql.code, crate::persistence::SQLSTATE_IO_ERROR, "{err:#}");
        assert!(sql.message.contains("COMMIT applied"), "{}", sql.message);
        assert!(!s.in_transaction(), "the transaction has ended");
        assert!(!s.holds_writer_lock() && !db.writer_gate().is_held());
        assert!(!db.read().await.in_transaction());
        assert!(s.execute("ROLLBACK").await.is_err(), "no false rollback acknowledgement");
        assert_eq!(
            ids(s.execute("SELECT id FROM t").await.unwrap()),
            vec![SqlValue::Integer(1)],
            "the committed row stays, exactly once"
        );
    }

    /// #6910 review: subscription refreshes are not the client's transaction
    /// read, so a deferred transaction that never read can still become the
    /// writer after another session wrote.
    #[tokio::test]
    async fn test_subscription_query_is_not_a_transaction_read() {
        let db = create_shared_db();
        let mut a = Session::new("t".into(), "u".into(), db.clone());
        let mut b = Session::new("t".into(), "u".into(), db.clone());
        a.execute("CREATE TABLE t (id INT)").await.unwrap();
        a.execute("BEGIN").await.unwrap();
        a.execute_subscription_query("SELECT id FROM t").await.unwrap();
        b.execute("INSERT INTO t VALUES (1)").await.unwrap();
        a.execute_subscription_query("SELECT id FROM t").await.unwrap();
        a.execute("INSERT INTO t VALUES (2)").await.expect("no spurious busy error");
        a.execute("COMMIT").await.unwrap();

        // A real read in the transaction still counts.
        a.execute("BEGIN").await.unwrap();
        a.execute("SELECT id FROM t").await.unwrap();
        b.execute("INSERT INTO t VALUES (3)").await.unwrap();
        let err = a.execute("INSERT INTO t VALUES (4)").await.unwrap_err();
        assert_eq!(busy_code(&err), Some(crate::writer::SQLSTATE_BUSY));
    }

    /// #6910 review: once a writer's transaction could not be rolled back
    /// (gate poisoned), every write is refused — no autocommit write can join
    /// the stray transaction — while reads keep working.
    #[tokio::test]
    async fn test_poisoned_gate_refuses_writes_but_not_reads() {
        let db = create_shared_db();
        let mut s = Session::new("t".into(), "u".into(), db.clone());
        s.execute("CREATE TABLE t (id INT)").await.unwrap();
        db.writer_gate().poison("test");
        let err = s.execute("INSERT INTO t VALUES (1)").await.unwrap_err();
        assert_eq!(busy_code(&err), Some(crate::writer::SQLSTATE_WRITES_DISABLED), "{err:#}");
        assert!(ids(s.execute("SELECT id FROM t").await.unwrap()).is_empty());
    }

    /// An implicit savepoint transaction (SAVEPOINT outside BEGIN) holds the
    /// writer lock until the outermost RELEASE commits it.
    #[tokio::test]
    async fn test_implicit_savepoint_transaction_holds_writer_until_release() {
        let db = create_shared_db();
        let mut s = Session::new("t".into(), "u".into(), db.clone());
        s.execute("CREATE TABLE t (id INT)").await.unwrap();
        assert!(!s.holds_writer_lock(), "an autocommit write releases the lock");
        s.execute("SAVEPOINT sp").await.unwrap();
        assert!(s.in_transaction() && s.holds_writer_lock());
        s.execute("INSERT INTO t VALUES (1)").await.unwrap();
        s.execute("RELEASE sp").await.unwrap();
        assert!(!s.in_transaction() && !s.holds_writer_lock());
        assert!(!db.read().await.in_transaction());
    }

    #[tokio::test]
    async fn test_transaction_state() {
        let db = create_shared_db();
        let mut session = Session::new("testdb".to_string(), "testuser".to_string(), db);

        // Not in transaction initially
        assert!(!session.in_transaction());

        // Begin transaction
        assert!(session.begin_transaction().await.is_ok());
        assert!(session.in_transaction());

        // Can't begin twice
        assert!(session.begin_transaction().await.is_err());

        // Commit
        assert!(session.commit().await.is_ok());
        assert!(!session.in_transaction());

        // Can't commit when not in transaction
        assert!(session.commit().await.is_err());
    }

    /// #6654: SAVEPOINT / ROLLBACK TO SAVEPOINT / RELEASE SAVEPOINT must
    /// actually delegate to the `Database` transaction API instead of
    /// no-opping. Asserts on row state (via a follow-up SELECT), not just
    /// that the statements return success — the old stub also returned
    /// success without ever touching the database.
    #[tokio::test]
    async fn test_savepoint_rollback_to_undoes_writes() {
        let db = create_shared_db();
        let mut session = Session::new("testdb".to_string(), "testuser".to_string(), db);

        session.execute("CREATE TABLE t (id INT)").await.unwrap();
        session.begin_transaction().await.unwrap();
        session.execute("INSERT INTO t VALUES (1)").await.unwrap();
        session.execute("SAVEPOINT sp1").await.unwrap();
        session.execute("INSERT INTO t VALUES (2)").await.unwrap();

        // Row-state check via the real db, not just a message check.
        {
            let db = session.shared_database().read().await;
            let table = db.get_table("t").unwrap();
            assert_eq!(table.row_count(), 2, "both rows visible before ROLLBACK TO");
        }

        session.execute("ROLLBACK TO SAVEPOINT sp1").await.unwrap();

        {
            let db = session.shared_database().read().await;
            let table = db.get_table("t").unwrap();
            assert_eq!(
                table.row_count(),
                1,
                "ROLLBACK TO SAVEPOINT must undo the write made after the savepoint"
            );
        }

        session.commit().await.unwrap();

        let db = session.shared_database().read().await;
        let table = db.get_table("t").unwrap();
        assert_eq!(table.row_count(), 1, "only the pre-savepoint row should survive COMMIT");
    }

    /// #6654: RELEASE SAVEPOINT must not undo writes made under the
    /// savepoint (it is not a rollback) and the session's transaction
    /// status must stay in sync when SAVEPOINT/RELEASE implicitly open and
    /// close a transaction outside of BEGIN/COMMIT.
    #[tokio::test]
    async fn test_savepoint_outside_begin_implicit_transaction_and_release() {
        let db = create_shared_db();
        let mut session = Session::new("testdb".to_string(), "testuser".to_string(), db);

        session.execute("CREATE TABLE t (id INT)").await.unwrap();

        // No explicit BEGIN: SAVEPOINT opens an implicit transaction.
        assert!(!session.in_transaction());
        session.execute("SAVEPOINT sp1").await.unwrap();
        assert!(
            session.in_transaction(),
            "SAVEPOINT outside BEGIN must be reflected in session transaction status"
        );

        session.execute("INSERT INTO t VALUES (1)").await.unwrap();
        session.execute("RELEASE SAVEPOINT sp1").await.unwrap();

        // Releasing the outermost (only) savepoint of an implicit
        // transaction auto-commits it.
        assert!(
            !session.in_transaction(),
            "RELEASE of the outermost implicit savepoint must auto-commit"
        );

        let db = session.shared_database().read().await;
        let table = db.get_table("t").unwrap();
        assert_eq!(table.row_count(), 1, "the write must survive the implicit auto-commit");
    }

    #[tokio::test]
    async fn test_prepare_and_execute() {
        let db = create_shared_db();
        let mut session = Session::new("testdb".to_string(), "testuser".to_string(), db);

        // Create a table first
        session.execute("CREATE TABLE users (id INT, name VARCHAR(100))").await.unwrap();

        // Prepare a statement (note: parser doesn't support ?, so use literal value)
        let stmt = session.prepare("SELECT * FROM users WHERE id = 1").unwrap();
        assert_eq!(stmt.param_count(), 0);

        // Execute the prepared statement
        let result = session.execute_prepared(&stmt, &[]).await;
        assert!(result.is_ok());

        // Verify we get a Select result
        match result.unwrap() {
            ExecutionResult::Select { .. } => (),
            _ => panic!("Expected Select result"),
        }
    }

    #[test]
    fn test_cache_hit() {
        let db = create_shared_db();
        let session = Session::new("testdb".to_string(), "testuser".to_string(), db);

        // First prepare - cache miss
        let _stmt1 = session.prepare("SELECT 1").unwrap();
        let stats = session.cache_stats();
        assert_eq!(stats.misses, 1);
        assert_eq!(stats.hits, 0);

        // Second prepare - cache hit
        let _stmt2 = session.prepare("SELECT 1").unwrap();
        let stats = session.cache_stats();
        assert_eq!(stats.misses, 1);
        assert_eq!(stats.hits, 1);
    }

    #[tokio::test]
    async fn test_auto_caching_in_execute() {
        let db = create_shared_db();
        let mut session = Session::new("testdb".to_string(), "testuser".to_string(), db);

        // First execute - cache miss
        session.execute("SELECT 1").await.unwrap();
        let stats = session.cache_stats();
        assert_eq!(stats.misses, 1);

        // Second execute - cache hit
        session.execute("SELECT 1").await.unwrap();
        let stats = session.cache_stats();
        assert_eq!(stats.hits, 1);
    }

    #[tokio::test]
    async fn test_analyze_single_table() {
        let db = create_shared_db();
        let mut session = Session::new("testdb".to_string(), "testuser".to_string(), db);

        // Create a table and insert data
        session.execute("CREATE TABLE users (id INT, name VARCHAR(100))").await.unwrap();
        session.execute("INSERT INTO users VALUES (1, 'Alice')").await.unwrap();
        session.execute("INSERT INTO users VALUES (2, 'Bob')").await.unwrap();

        // Analyze the table
        let result = session.execute("ANALYZE users").await.unwrap();

        // Verify we get an Analyze result
        match result {
            ExecutionResult::Analyze { tables_analyzed } => {
                assert_eq!(tables_analyzed, 1);
            }
            other => panic!("Expected Analyze result, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_analyze_all_tables() {
        let db = create_shared_db();
        let mut session = Session::new("testdb".to_string(), "testuser".to_string(), db);

        // Create multiple tables
        session.execute("CREATE TABLE users (id INT, name VARCHAR(100))").await.unwrap();
        session.execute("CREATE TABLE products (id INT, price INT)").await.unwrap();
        session.execute("INSERT INTO users VALUES (1, 'Alice')").await.unwrap();
        session.execute("INSERT INTO products VALUES (1, 100)").await.unwrap();

        // Analyze all tables (no table name)
        let result = session.execute("ANALYZE").await.unwrap();

        // Verify we get an Analyze result with 2 tables
        match result {
            ExecutionResult::Analyze { tables_analyzed } => {
                assert_eq!(tables_analyzed, 2);
            }
            other => panic!("Expected Analyze result, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_analyze_with_columns() {
        let db = create_shared_db();
        let mut session = Session::new("testdb".to_string(), "testuser".to_string(), db);

        // Create a table
        session.execute("CREATE TABLE users (id INT, name VARCHAR(100), age INT)").await.unwrap();
        session.execute("INSERT INTO users VALUES (1, 'Alice', 30)").await.unwrap();

        // Analyze specific columns
        let result = session.execute("ANALYZE users (id, name)").await.unwrap();

        // Verify we get an Analyze result
        match result {
            ExecutionResult::Analyze { tables_analyzed } => {
                assert_eq!(tables_analyzed, 1);
            }
            other => panic!("Expected Analyze result, got {:?}", other),
        }
    }

    #[test]
    fn test_analyze_statement_type() {
        let result = ExecutionResult::Analyze { tables_analyzed: 1 };
        assert_eq!(result.statement_type(), "ANALYZE");
    }

    #[tokio::test]
    async fn test_shared_database_across_sessions() {
        // Create a shared database
        let db = create_shared_db();

        // Create two sessions using the same shared database
        let mut session1 = Session::new("testdb".to_string(), "user1".to_string(), db.clone());
        let mut session2 = Session::new("testdb".to_string(), "user2".to_string(), db.clone());

        // Create a table through session 1
        session1.execute("CREATE TABLE shared_test (id INT, value VARCHAR(100))").await.unwrap();

        // Insert data through session 1
        session1.execute("INSERT INTO shared_test VALUES (1, 'from session 1')").await.unwrap();

        // Should be visible through session 2
        let result = session2.execute("SELECT * FROM shared_test").await.unwrap();
        match result {
            ExecutionResult::Select { rows, .. } => {
                assert_eq!(rows.len(), 1);
            }
            _ => panic!("Expected Select result"),
        }

        // Insert through session 2
        session2.execute("INSERT INTO shared_test VALUES (2, 'from session 2')").await.unwrap();

        // Should be visible through session 1
        let result = session1.execute("SELECT * FROM shared_test").await.unwrap();
        match result {
            ExecutionResult::Select { rows, .. } => {
                assert_eq!(rows.len(), 2);
            }
            _ => panic!("Expected Select result"),
        }
    }

    // =========================================================================
    // EXPLAIN QUERY PLAN Tests
    // =========================================================================

    #[tokio::test]
    async fn test_explain_query_plan_basic() {
        let db = create_shared_db();
        let mut session = Session::new("testdb".to_string(), "testuser".to_string(), db);

        // Create a table
        session.execute("CREATE TABLE users (id INT, name VARCHAR(100))").await.unwrap();

        // Test EXPLAIN QUERY PLAN
        let result = session.execute("EXPLAIN QUERY PLAN SELECT * FROM users").await.unwrap();

        match result {
            ExecutionResult::Explain { plan_text, columns } => {
                // Should have the QUERY PLAN column header
                assert_eq!(columns.len(), 1);
                assert_eq!(columns[0].name, "QUERY PLAN");

                // Should contain expected plan output
                assert!(
                    plan_text.contains("SCAN") || plan_text.contains("Scan"),
                    "Expected scan operation in plan: {}",
                    plan_text
                );
            }
            other => panic!("Expected Explain result, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_explain_text_format() {
        let db = create_shared_db();
        let mut session = Session::new("testdb".to_string(), "testuser".to_string(), db);

        // Create a table
        session.execute("CREATE TABLE users (id INT, name VARCHAR(100))").await.unwrap();

        // Test EXPLAIN (default text format)
        let result = session.execute("EXPLAIN SELECT * FROM users").await.unwrap();

        match result {
            ExecutionResult::Explain { plan_text, .. } => {
                // PostgreSQL-style text output
                assert!(plan_text.contains("Select"), "Expected Select in plan: {}", plan_text);
            }
            other => panic!("Expected Explain result, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_explain_json_format() {
        let db = create_shared_db();
        let mut session = Session::new("testdb".to_string(), "testuser".to_string(), db);

        // Create a table
        session.execute("CREATE TABLE users (id INT, name VARCHAR(100))").await.unwrap();

        // Test EXPLAIN FORMAT JSON
        let result = session.execute("EXPLAIN FORMAT JSON SELECT * FROM users").await.unwrap();

        match result {
            ExecutionResult::Explain { plan_text, .. } => {
                // Should be valid JSON structure
                assert!(plan_text.starts_with('{'), "JSON should start with {{: {}", plan_text);
                assert!(plan_text.ends_with('}'), "JSON should end with }}: {}", plan_text);
                assert!(
                    plan_text.contains("\"operation\""),
                    "JSON should have operation field: {}",
                    plan_text
                );
            }
            other => panic!("Expected Explain result, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_explain_with_index() {
        let db = create_shared_db();
        let mut session = Session::new("testdb".to_string(), "testuser".to_string(), db);

        // Create a table with an index
        session.execute("CREATE TABLE users (id INT, email VARCHAR(100))").await.unwrap();
        session.execute("CREATE INDEX idx_email ON users(email)").await.unwrap();

        // Test EXPLAIN with index usage
        let result = session
            .execute("EXPLAIN SELECT * FROM users WHERE email = 'test@example.com'")
            .await
            .unwrap();

        match result {
            ExecutionResult::Explain { plan_text, .. } => {
                // Should show some scan operation (index or seq scan depending on optimizer)
                assert!(
                    plan_text.contains("Scan") || plan_text.contains("Select"),
                    "Expected scan or select in plan: {}",
                    plan_text
                );
            }
            other => panic!("Expected Explain result, got {:?}", other),
        }
    }

    #[test]
    fn test_substitute_named_params_positional_and_numbered() {
        // Positional `?` consumed in order.
        assert_eq!(
            substitute_named_params(
                "INSERT INTO t VALUES (?, ?)",
                &[SqlValue::Integer(1), SqlValue::Varchar("Alice".into())]
            ),
            "INSERT INTO t VALUES (1, 'Alice')"
        );
        // Numbered `$N` indexes into params; reuse is allowed.
        assert_eq!(
            substitute_named_params(
                "SELECT $1, $2, $1",
                &[SqlValue::Integer(7), SqlValue::Integer(8)]
            ),
            "SELECT 7, 8, 7"
        );
    }

    #[test]
    fn test_substitute_named_params_escapes_quotes() {
        // A value containing a single quote is escaped (no statement
        // break-out): `O'Brien` -> `'O''Brien'`.
        assert_eq!(
            substitute_named_params(
                "INSERT INTO t VALUES (?)",
                &[SqlValue::Varchar("O'Brien".into())]
            ),
            "INSERT INTO t VALUES ('O''Brien')"
        );
    }

    #[test]
    fn test_substitute_named_params_ignores_placeholders_in_string_literals() {
        // A `?` / `$1` already inside a quoted literal is left untouched.
        assert_eq!(
            substitute_named_params("SELECT '? and $1', ?", &[SqlValue::Integer(5)]),
            "SELECT '? and $1', 5"
        );
    }

    #[test]
    fn test_explain_statement_type() {
        let result = ExecutionResult::Explain {
            plan_text: "QUERY PLAN\n`--SCAN users".to_string(),
            columns: vec![Column { name: "QUERY PLAN".to_string() }],
        };
        assert_eq!(result.statement_type(), "EXPLAIN");
    }
}
