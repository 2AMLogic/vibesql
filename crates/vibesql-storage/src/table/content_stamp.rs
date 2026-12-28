//! Identity of a table's current row contents (#6797).
//!
//! Derived structures that are rebuilt on demand (full-text postings) need a
//! cheap, sound answer to "have this table's rows changed since I was built?".
//! A [`ContentStamp`] gives one:
//!
//! - **A stamp value identifies exactly one row state.** Values come from a process-wide counter
//!   and are never reused. A table keeps its value only while its rows (and their physical
//!   positions) are unchanged; cloning a table copies the value along with the rows, so a
//!   transaction or savepoint snapshot restores the stamp together with the contents it described.
//! - **Writes are free.** A mutator only clears the value through `&mut self` (a plain store). A
//!   fresh value is assigned lazily by the next reader.

use std::sync::atomic::{AtomicU64, Ordering};

/// Value meaning "rows changed since a reader last asked".
const UNSTAMPED: u64 = 0;

/// Next unused stamp value, shared by every table in the process.
static NEXT_STAMP: AtomicU64 = AtomicU64::new(UNSTAMPED + 1);

#[derive(Debug, Default)]
pub(crate) struct ContentStamp(AtomicU64);

impl ContentStamp {
    /// Record that row contents or physical positions are about to change.
    #[inline]
    pub(super) fn invalidate(&mut self) {
        *self.0.get_mut() = UNSTAMPED;
    }

    /// The value identifying the current contents, assigning one if needed.
    pub(super) fn get(&self) -> u64 {
        let current = self.0.load(Ordering::Acquire);
        if current != UNSTAMPED {
            return current;
        }
        let fresh = NEXT_STAMP.fetch_add(1, Ordering::Relaxed);
        match self.0.compare_exchange(UNSTAMPED, fresh, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => fresh,
            // A concurrent reader of the same contents stamped it first.
            Err(winner) => winner,
        }
    }
}

impl Clone for ContentStamp {
    fn clone(&self) -> Self {
        ContentStamp(AtomicU64::new(self.0.load(Ordering::Acquire)))
    }
}
