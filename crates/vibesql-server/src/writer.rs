//! SQLite-style single-writer locking for standalone `vibesql-server`
//! databases (#6910).
//!
//! # Model
//!
//! A standalone database has one storage-layer transaction context and is
//! mutated in place, so the server serializes **writers** per database, the
//! way SQLite does, instead of letting sessions share one transaction:
//!
//! - **Writer lock.** Each database has one [`WriterGate`] (carried by its [`SharedDatabase`]).
//!   Every write takes it first: an autocommit write holds it for that one statement; a write
//!   inside an explicit transaction takes it at the transaction's first write and holds it until
//!   `COMMIT`/`ROLLBACK` (or until the session ends, which rolls back). The storage transaction is
//!   begun only once the session holds the lock, so a `ROLLBACK` restores exactly the state the
//!   writer started from — no other session can have written in between — and never discards
//!   another session's acknowledged writes.
//! - **`BEGIN` is DEFERRED.** Plain `BEGIN` takes no lock; the lock is taken by the first write
//!   (SQLite's default `BEGIN DEFERRED`). Many drivers (psycopg, JDBC with `autocommit=false`) wrap
//!   *every* statement, reads included, in `BEGIN … COMMIT`; taking the lock at `BEGIN` would
//!   serialize all of those readers behind one another. `BEGIN IMMEDIATE`/`EXCLUSIVE` are not
//!   parsed yet, so there is no way to take the lock at `BEGIN`.
//! - **Busy timeout.** A writer waits for the lock (FIFO) for up to the busy timeout, then fails
//!   with [`SQLSTATE_BUSY`] (`55006`, HTTP 409) and nothing is applied. The timeout is `[server]
//!   busy_timeout_ms` (default 5000, env `VIBESQL_SERVER_BUSY_TIMEOUT_MS`), overridable per session
//!   with `PRAGMA busy_timeout = <ms>`; `0` fails immediately.
//! - **Upgrade rule (no deadlock).** A deferred transaction that *read* before its first write is
//!   upgrading from reader to writer. If another writer was active at any point since that
//!   transaction's first read, its reads may be stale (or may have seen uncommitted rows), so the
//!   upgrade fails **immediately** with [`SQLSTATE_BUSY`] instead of waiting — SQLite's
//!   `SQLITE_BUSY_SNAPSHOT` rule. The client rolls back and retries. A transaction that writes
//!   before reading just waits under the busy timeout.
//!
//!   Deadlock is impossible: the writer lock is the only lock held across statements, and a
//!   session waiting for it holds nothing (the database `RwLock` is taken only after the writer
//!   lock, and only for one statement). There is no wait-for cycle to form.
//!
//! # What readers see
//!
//! Reads never take the writer lock; they take the database `RwLock`'s read side for one
//! statement, which a writer holds exclusively only while applying one statement. So reads are
//! never blocked for longer than a single write statement, and never see a half-applied
//! statement. But rows are mutated in place (no MVCC in default builds), so a read **can see the
//! uncommitted changes of another session's open write transaction** — READ UNCOMMITTED for
//! other sessions' reads, and for read-only transactions. A read-then-write transaction cannot
//! *commit* writes based on such a read: the upgrade rule above fails it. Isolating readers from
//! an in-flight writer needs a second copy of the data (MVCC), which this model does not add.

use std::time::Duration;

use tokio::sync::RwLockWriteGuard;
use vibesql_executor::{SharedDatabase, WriterPermit};
use vibesql_storage::Database;

use crate::replication::SqlError;

/// SQLSTATE `55006` (`object_in_use`): the database's writer lock is held
/// by another session (busy timeout expired, or a deferred transaction's
/// upgrade to writer was refused). Retryable; nothing was applied. HTTP maps
/// it to 409 Conflict.
///
/// PostgreSQL reports a `lock_timeout` expiry as `55P03`
/// (`lock_not_available`); `55006` is kept because it is the standard
/// (non-vendor) class-55 code and #6907 already shipped it for this case.
pub const SQLSTATE_BUSY: &str = "55006";

/// Default busy timeout (`[server] busy_timeout_ms`).
pub const DEFAULT_BUSY_TIMEOUT: Duration =
    Duration::from_millis(vibesql_executor::DEFAULT_BUSY_TIMEOUT_MS);

/// The busy error for an expired wait.
pub fn busy_timeout_error(waited: Duration) -> SqlError {
    SqlError::new(
        SQLSTATE_BUSY,
        format!(
            "database is locked: another session holds the writer lock (an open write \
             transaction or a running write); gave up after the busy timeout of {} ms. Nothing \
             was applied; retry, or raise the busy timeout (PRAGMA busy_timeout / [server] \
             busy_timeout_ms)",
            waited.as_millis()
        ),
    )
}

/// The busy error for a refused reader-to-writer upgrade.
pub fn busy_snapshot_error() -> SqlError {
    SqlError::new(
        SQLSTATE_BUSY,
        "database is locked: another session wrote (or was writing) since this transaction's \
         first read, so its reads may be stale and it cannot become the writer. Nothing was \
         applied; ROLLBACK and retry the transaction (use the first statement after BEGIN to \
         write if the transaction must not fail this way)",
    )
}

/// SQLSTATE `55000` (`object_not_in_prerequisite_state`): writes to this
/// database are disabled because a writer's transaction could not be rolled
/// back (see [`rollback_then_release`]). Reads still work; restart the
/// server to recover (crash recovery discards the unterminated transaction).
pub const SQLSTATE_WRITES_DISABLED: &str = "55000";

/// The error for a write to a database whose writer gate is poisoned.
pub fn writes_disabled_error(reason: &str) -> SqlError {
    SqlError::new(
        SQLSTATE_WRITES_DISABLED,
        format!(
            "writes to this database are disabled: {reason}. Nothing was applied. Reads still \
             work; restart the server to recover"
        ),
    )
}

/// Refuse a write if `db`'s writer gate is poisoned.
pub fn check_writable(db: &SharedDatabase) -> Result<(), SqlError> {
    match db.writer_gate().poisoned() {
        Some(reason) => Err(writes_disabled_error(reason)),
        None => Ok(()),
    }
}

/// Roll back `db`'s open storage transaction (if any), then release the
/// writer's `permit`. The rollback is retried once; if it still fails, the
/// gate is **poisoned** and the permit leaked, so the gate is never released
/// over an open storage transaction and no later write — from any session —
/// can join it. Returns whether the permit was released. `context` names the
/// transaction, e.g. "a transaction abandoned by a closed session".
pub fn rollback_then_release(
    db: &mut impl RollbackTarget,
    permit: WriterPermit,
    context: &str,
) -> bool {
    if db.in_transaction() {
        let mut result = db.rollback_transaction();
        if result.is_err() && db.in_transaction() {
            tracing::warn!("{context}: rollback failed, retrying once: {:?}", result);
            result = db.rollback_transaction();
        }
        match result {
            Ok(()) => tracing::info!("rolled back {context}"),
            Err(e) if db.in_transaction() => {
                let reason = format!("could not roll back {context} ({e})");
                tracing::error!(
                    "{reason}; DISABLING WRITES to this database (the writer lock stays held so \
                     no write can join the open transaction); restart the server to recover"
                );
                permit.gate().poison(reason);
                std::mem::forget(permit);
                return false;
            }
            Err(e) => {
                tracing::warn!("{context}: rollback reported {e}, but no transaction is open")
            }
        }
    }
    drop(permit);
    true
}

/// The storage transaction API [`rollback_then_release`] needs (a trait so
/// tests can inject a failing rollback, which a real `Database` practically
/// never produces).
pub trait RollbackTarget {
    fn in_transaction(&self) -> bool;
    fn rollback_transaction(&mut self) -> Result<(), vibesql_storage::StorageError>;
}

impl RollbackTarget for Database {
    fn in_transaction(&self) -> bool {
        Database::in_transaction(self)
    }
    fn rollback_transaction(&mut self) -> Result<(), vibesql_storage::StorageError> {
        Database::rollback_transaction(self)
    }
}

/// Wait up to `db`'s default busy timeout for its writer lock.
pub async fn acquire_default(db: &SharedDatabase) -> Result<WriterPermit, SqlError> {
    let timeout = Duration::from_millis(db.writer_gate().busy_timeout_ms());
    acquire(db, timeout).await
}

/// Wait up to `timeout` for `db`'s writer lock.
pub async fn acquire(db: &SharedDatabase, timeout: Duration) -> Result<WriterPermit, SqlError> {
    check_writable(db)?;
    let gate = db.writer_gate();
    if let Some(permit) = gate.try_acquire() {
        return Ok(permit);
    }
    if timeout.is_zero() {
        return Err(busy_timeout_error(timeout));
    }
    tokio::time::timeout(timeout, gate.acquire()).await.map_err(|_| busy_timeout_error(timeout))
}

/// Upgrade a deferred transaction that has read to writer: succeeds only if
/// the lock is free now and no writer released it since `read_generation`
/// (the gate generation observed before the transaction's first read).
/// Never waits — waiting could only end in the same refusal.
pub fn upgrade(db: &SharedDatabase, read_generation: u64) -> Result<WriterPermit, SqlError> {
    check_writable(db)?;
    let permit = db.writer_gate().try_acquire().ok_or_else(busy_snapshot_error)?;
    if permit.gate().generation() != read_generation {
        return Err(busy_snapshot_error());
    }
    Ok(permit)
}

/// The database write lock for one autocommit write, plus the writer lock it
/// was taken under. Field order matters: the `RwLock` guard drops first.
pub struct AutocommitWrite<'a> {
    guard: RwLockWriteGuard<'a, Database>,
    _permit: WriterPermit,
}

impl std::ops::Deref for AutocommitWrite<'_> {
    type Target = Database;
    fn deref(&self) -> &Database {
        &self.guard
    }
}

impl std::ops::DerefMut for AutocommitWrite<'_> {
    fn deref_mut(&mut self) -> &mut Database {
        &mut self.guard
    }
}

/// Take the writer lock (database-default busy timeout) and then the
/// database write lock for one autocommit write that bypasses
/// [`crate::session::Session`] (e.g. blob metadata). Release before the
/// durability barrier so concurrent writers share fsyncs.
pub async fn autocommit_write(db: &SharedDatabase) -> Result<AutocommitWrite<'_>, SqlError> {
    let permit = acquire_default(db).await?;
    let guard = db.write().await;
    debug_assert!(!guard.in_transaction(), "a storage transaction is open without a writer");
    Ok(AutocommitWrite { guard, _permit: permit })
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Instant};

    use super::*;

    fn db() -> SharedDatabase {
        SharedDatabase::new(Database::new())
    }

    #[tokio::test]
    async fn acquire_waits_then_succeeds_when_released() {
        let db = db();
        let held = acquire(&db, DEFAULT_BUSY_TIMEOUT).await.unwrap();
        let waiter = {
            let db = db.clone();
            tokio::spawn(async move { acquire(&db, Duration::from_secs(5)).await.map(|_| ()) })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiter.is_finished(), "a second writer must wait");
        drop(held);
        waiter.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn acquire_times_out_with_busy() {
        let db = db();
        let _held = acquire(&db, DEFAULT_BUSY_TIMEOUT).await.unwrap();
        let started = Instant::now();
        let err = acquire(&db, Duration::from_millis(100)).await.unwrap_err();
        assert!(started.elapsed() >= Duration::from_millis(100));
        assert_eq!(err.code, SQLSTATE_BUSY);
        assert!(err.message.contains("busy timeout of 100 ms"), "{}", err.message);
        let err = acquire(&db, Duration::ZERO).await.unwrap_err();
        assert_eq!(err.code, SQLSTATE_BUSY);
    }

    #[tokio::test]
    async fn waiters_are_served_in_order() {
        let db = db();
        let held = acquire(&db, DEFAULT_BUSY_TIMEOUT).await.unwrap();
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut waiters = Vec::new();
        for i in 0..4 {
            let (db, order) = (db.clone(), Arc::clone(&order));
            waiters.push(tokio::spawn(async move {
                let _permit = acquire(&db, Duration::from_secs(5)).await.unwrap();
                order.lock().unwrap().push(i);
            }));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        drop(held);
        for waiter in waiters {
            waiter.await.unwrap();
        }
        assert_eq!(*order.lock().unwrap(), vec![0, 1, 2, 3]);
    }

    #[tokio::test]
    async fn upgrade_refused_when_held_or_stale_and_allowed_when_quiet() {
        let db = db();
        // Quiet since the read: the upgrade succeeds.
        let read_gen = db.writer_gate().generation();
        let permit = upgrade(&db, read_gen).unwrap();
        // Held by someone else: refused immediately, without waiting.
        let started = Instant::now();
        let err = upgrade(&db, db.writer_gate().generation()).unwrap_err();
        assert_eq!(err.code, SQLSTATE_BUSY);
        assert!(started.elapsed() < Duration::from_millis(50));
        // A writer came and went after the read: refused (stale read).
        drop(permit);
        assert_eq!(upgrade(&db, read_gen).unwrap_err().code, SQLSTATE_BUSY);
        // A fresh read after that is fine.
        upgrade(&db, db.writer_gate().generation()).unwrap();
    }

    /// A storage transaction whose rollback fails `failures` times.
    struct FlakyTxn {
        open: bool,
        failures: usize,
    }

    impl RollbackTarget for FlakyTxn {
        fn in_transaction(&self) -> bool {
            self.open
        }
        fn rollback_transaction(&mut self) -> Result<(), vibesql_storage::StorageError> {
            if self.failures > 0 {
                self.failures -= 1;
                return Err(vibesql_storage::StorageError::TransactionError("injected".into()));
            }
            self.open = false;
            Ok(())
        }
    }

    /// #6910 review: a rollback that fails once is retried, and the gate is
    /// released only after it succeeded.
    #[tokio::test]
    async fn rollback_then_release_retries_once() {
        let db = db();
        let permit = acquire(&db, DEFAULT_BUSY_TIMEOUT).await.unwrap();
        let mut txn = FlakyTxn { open: true, failures: 1 };
        assert!(rollback_then_release(&mut txn, permit, "test"));
        assert!(!txn.open);
        assert!(!db.writer_gate().is_held());
        assert!(db.writer_gate().poisoned().is_none());
    }

    /// #6910 review: a rollback that keeps failing never releases the gate
    /// over the open transaction; writes are refused (55000) from then on,
    /// immediately rather than after a busy wait, while reads still work.
    #[tokio::test]
    async fn failed_rollback_poisons_the_gate_and_refuses_writes() {
        let db = db();
        let permit = acquire(&db, DEFAULT_BUSY_TIMEOUT).await.unwrap();
        let mut txn = FlakyTxn { open: true, failures: 2 };
        assert!(!rollback_then_release(&mut txn, permit, "test"));
        assert!(txn.open);
        assert!(db.writer_gate().is_held(), "the gate must stay held over the open transaction");
        assert!(db.writer_gate().poisoned().is_some());
        let started = Instant::now();
        let err = acquire(&db, Duration::from_secs(5)).await.unwrap_err();
        assert_eq!(err.code, SQLSTATE_WRITES_DISABLED);
        assert!(started.elapsed() < Duration::from_millis(100));
        assert_eq!(upgrade(&db, 0).unwrap_err().code, SQLSTATE_WRITES_DISABLED);
        assert_eq!(autocommit_write(&db).await.err().unwrap().code, SQLSTATE_WRITES_DISABLED);
        db.query("SELECT 1").await.unwrap();
    }

    #[tokio::test]
    async fn autocommit_write_uses_the_database_busy_timeout() {
        let db = db();
        db.writer_gate().set_busy_timeout_ms(30);
        let _held = acquire(&db, DEFAULT_BUSY_TIMEOUT).await.unwrap();
        let err = autocommit_write(&db).await.err().expect("busy");
        assert_eq!(err.code, SQLSTATE_BUSY);
        assert!(err.message.contains("30 ms"), "{}", err.message);
    }
}
