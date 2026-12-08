//! Storage-level WAL chokepoint for in-place row updates (#6892).
//!
//! Every SQL path that rewrites an existing row — plain `UPDATE` (all of its
//! fast paths), `INSERT ... ON CONFLICT DO UPDATE`, `ON DUPLICATE KEY
//! UPDATE`, foreign-key `ON UPDATE CASCADE / SET NULL / SET DEFAULT` and
//! `ON DELETE SET NULL / SET DEFAULT`, and the direct `update_row_by_pk` /
//! `update_row_matching` APIs — ends in one of the four `Table` mutators
//! `update_row`, `update_row_selective`, `update_row_unchecked` and
//! `update_column_inplace`. Those mutators are the chokepoint: each one emits a
//! [`WalOp::Update`] through the table's [`TableWalHook`] after the row is
//! rewritten, so a new caller cannot forget to log.
//!
//! The hook is (re)installed by [`crate::Database::get_table_mut`] — the only
//! way to obtain a `&mut Table` from a `Database` — whenever persistence is
//! enabled and the table is a persisted (non-temp, non-ATTACHed) table. It
//! holds only a `Weak` reference to the engine, so it never extends the
//! engine's lifetime, and it is cleared for temp tables, when persistence is
//! off, and during crash-recovery replay (which must not re-log what it
//! replays).
//!
//! Ordering and transactions: the op is sent synchronously, in program order,
//! through the same engine as every other WAL op, so it lands between the
//! enclosing `TxnBegin` / `StatementSavepoint` and `TxnCommit` /
//! `TxnRollback` / `RollbackStatementSavepoint` exactly like `Insert` and
//! `Delete` — a rolled-back UPDATE is discarded by recovery the same way.

use std::sync::{Arc, Weak};

use crate::{
    wal::{PersistenceEngine, WalOp},
    Row,
};

/// Per-table WAL emitter for in-place row updates. See the module docs.
#[derive(Clone)]
pub struct TableWalHook {
    engine: Weak<PersistenceEngine>,
    table_id: u32,
    table_name: String,
}

impl std::fmt::Debug for TableWalHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TableWalHook")
            .field("table_id", &self.table_id)
            .field("table_name", &self.table_name)
            .finish_non_exhaustive()
    }
}

impl TableWalHook {
    pub(crate) fn new(engine: &Arc<PersistenceEngine>, table_id: u32, table_name: &str) -> Self {
        Self { engine: Arc::downgrade(engine), table_id, table_name: table_name.to_string() }
    }

    /// Whether this hook already targets `engine` under `table_name`, so
    /// `Database::get_table_mut` can skip reinstalling it on the hot path.
    pub(crate) fn matches(&self, engine: &Arc<PersistenceEngine>, table_name: &str) -> bool {
        std::ptr::eq(self.engine.as_ptr(), Arc::as_ptr(engine)) && self.table_name == table_name
    }

    /// Whether the engine is still alive (i.e. emitting is meaningful). Lets
    /// mutators skip cloning the pre-image when nothing will be logged.
    #[inline]
    pub(crate) fn is_live(&self) -> bool {
        self.engine.strong_count() > 0
    }

    /// Emit a `WalOp::Update` for physical row `row_index`, whose effective
    /// rowid was `rowid` before the update and is `new_rowid` after it (WAL
    /// format v8: replay locates the row by `rowid`, #6893, and restores
    /// `new_rowid`, #6900).
    pub(crate) fn log_update(
        &self,
        row_index: usize,
        old_row: &Row,
        new_row: &Row,
        rowid: u64,
        new_rowid: u64,
    ) {
        let Some(engine) = self.engine.upgrade() else {
            return;
        };
        let op = WalOp::Update {
            table_id: self.table_id,
            table_name: self.table_name.clone(),
            row_id: row_index as u64,
            old_values: old_row.values.to_vec(),
            new_values: new_row.values.to_vec(),
            rowid: Some(rowid),
            new_rowid: Some(new_rowid),
        };
        if let Err(e) = engine.send(op) {
            log::error!("Failed to emit WAL op: {}", e);
        }
    }
}
