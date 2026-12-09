//! Database-wide single-writer gate for multi-session front ends (#6910).
//!
//! A [`vibesql_storage::Database`] has exactly one transaction context, and
//! its rows are mutated in place. A front end that serves several sessions
//! from one database (`vibesql-server`) therefore serializes writers the way
//! SQLite does: at most one session may be writing at a time, and a session
//! that opens a write transaction keeps the right to write until its
//! `COMMIT`/`ROLLBACK`. The [`WriterGate`] is that right; holding a
//! [`WriterPermit`] is being the writer.
//!
//! The gate is deliberately separate from the database's `RwLock`: the
//! `RwLock` is held only while one statement applies (readers take its read
//! side and are never blocked for longer than that), while a permit may be
//! held across many statements. Lock order is always *gate, then `RwLock`*;
//! nobody waits for the gate while holding the `RwLock`.
//!
//! The gate also keeps a **write generation**, bumped every time a permit is
//! released. A session that read inside a deferred transaction before it
//! became the writer compares the generation it saw before its first read
//! with the generation when it acquires the permit; a difference means
//! another writer was active in between, so its reads may be stale (or may
//! have observed uncommitted data) and its upgrade to writer must fail with a
//! busy error — SQLite's `SQLITE_BUSY_SNAPSHOT` rule.
//!
//! The gate does not implement timeouts itself (this crate only enables
//! tokio's `sync` feature); front ends bound [`WriterGate::acquire`] with
//! their own busy timeout.

use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

use tokio::sync::{Mutex, OwnedMutexGuard};

/// Default busy timeout: how long a writer waits for the gate before giving
/// up, in milliseconds. Front ends may override it per database
/// ([`WriterGate::set_busy_timeout_ms`]) or per session.
pub const DEFAULT_BUSY_TIMEOUT_MS: u64 = 5_000;

/// The single-writer gate of one shared database. See the module docs.
#[derive(Debug)]
pub struct WriterGate {
    lock: Arc<Mutex<()>>,
    generation: AtomicU64,
    busy_timeout_ms: AtomicU64,
    /// Set (once, permanently) when a writer could not roll back its storage
    /// transaction: the gate is then never released again and front ends
    /// refuse every further write, so no write can join that transaction.
    poisoned: std::sync::OnceLock<String>,
}

impl Default for WriterGate {
    fn default() -> Self {
        Self::new()
    }
}

impl WriterGate {
    /// A free gate with the default busy timeout.
    pub fn new() -> Self {
        Self {
            lock: Arc::new(Mutex::new(())),
            generation: AtomicU64::new(0),
            busy_timeout_ms: AtomicU64::new(DEFAULT_BUSY_TIMEOUT_MS),
            poisoned: std::sync::OnceLock::new(),
        }
    }

    /// Permanently disable writes through this gate (see `poisoned`). The
    /// caller must keep (or leak) the permit it holds, so the gate is never
    /// released over the open transaction. The first reason wins.
    pub fn poison(&self, reason: impl Into<String>) {
        let _ = self.poisoned.set(reason.into());
    }

    /// Why writes are disabled, if they are.
    pub fn poisoned(&self) -> Option<&str> {
        self.poisoned.get().map(String::as_str)
    }

    /// Wait (FIFO, unbounded) until the gate is free and take it. Bound the
    /// wait with a timeout; dropping the future gives up the place in line.
    pub async fn acquire(self: &Arc<Self>) -> WriterPermit {
        let guard = Arc::clone(&self.lock).lock_owned().await;
        WriterPermit { gate: Arc::clone(self), _guard: guard }
    }

    /// Take the gate if it is free right now.
    pub fn try_acquire(self: &Arc<Self>) -> Option<WriterPermit> {
        let guard = Arc::clone(&self.lock).try_lock_owned().ok()?;
        Some(WriterPermit { gate: Arc::clone(self), _guard: guard })
    }

    /// Whether some session currently holds the gate.
    pub fn is_held(&self) -> bool {
        self.lock.try_lock().is_err()
    }

    /// Number of permits released so far (see the module docs).
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// The database-wide default busy timeout, in milliseconds.
    pub fn busy_timeout_ms(&self) -> u64 {
        self.busy_timeout_ms.load(Ordering::Relaxed)
    }

    /// Set the database-wide default busy timeout, in milliseconds.
    pub fn set_busy_timeout_ms(&self, ms: u64) {
        self.busy_timeout_ms.store(ms, Ordering::Relaxed);
    }
}

/// Proof of being the database's single writer. Released on drop, which
/// bumps the gate's write generation *before* the next waiter can take it.
#[derive(Debug)]
pub struct WriterPermit {
    gate: Arc<WriterGate>,
    _guard: OwnedMutexGuard<()>,
}

impl WriterPermit {
    /// The gate this permit belongs to.
    pub fn gate(&self) -> &Arc<WriterGate> {
        &self.gate
    }
}

impl Drop for WriterPermit {
    fn drop(&mut self) {
        // Runs before `_guard` is dropped, so the next holder always
        // observes the bumped generation.
        self.gate.generation.fetch_add(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn permit_is_exclusive_and_release_bumps_generation() {
        let gate = Arc::new(WriterGate::new());
        assert!(!gate.is_held());
        let permit = gate.acquire().await;
        assert!(gate.is_held());
        assert!(gate.try_acquire().is_none(), "a second writer must not get the gate");
        assert_eq!(gate.generation(), 0);
        drop(permit);
        assert!(!gate.is_held());
        assert_eq!(gate.generation(), 1);
        let again = gate.try_acquire().expect("free after release");
        assert!(Arc::ptr_eq(again.gate(), &gate));
    }

    #[tokio::test]
    async fn poison_is_permanent_and_first_reason_wins() {
        let gate = WriterGate::new();
        assert!(gate.poisoned().is_none());
        gate.poison("first");
        gate.poison("second");
        assert_eq!(gate.poisoned(), Some("first"));
    }

    #[tokio::test]
    async fn busy_timeout_is_configurable() {
        let gate = WriterGate::new();
        assert_eq!(gate.busy_timeout_ms(), DEFAULT_BUSY_TIMEOUT_MS);
        gate.set_busy_timeout_ms(25);
        assert_eq!(gate.busy_timeout_ms(), 25);
    }
}
