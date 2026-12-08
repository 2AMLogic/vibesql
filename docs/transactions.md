# Transactions

VibeSQL provides full transaction support with configurable durability guarantees.

## Basic Transaction Syntax

```sql
-- Begin a transaction
BEGIN;
-- or
BEGIN TRANSACTION;
-- or
START TRANSACTION;

-- Perform operations
INSERT INTO accounts (id, balance) VALUES (1, 1000);
UPDATE accounts SET balance = balance - 100 WHERE id = 1;

-- Commit the transaction
COMMIT;

-- Or rollback to discard changes
ROLLBACK;
```

## Savepoints

Savepoints allow partial rollback within a transaction:

```sql
BEGIN;
INSERT INTO orders (id, total) VALUES (1, 500);

SAVEPOINT order_items;
INSERT INTO order_items (order_id, product_id) VALUES (1, 100);
INSERT INTO order_items (order_id, product_id) VALUES (1, 200);

-- Oops, wrong items - rollback to savepoint
ROLLBACK TO SAVEPOINT order_items;

-- Re-insert correct items
INSERT INTO order_items (order_id, product_id) VALUES (1, 150);

RELEASE SAVEPOINT order_items;
COMMIT;
```

## Transaction Durability Hints

VibeSQL supports per-transaction durability hints that control how changes are persisted to disk. This allows you to trade off between performance and data safety on a per-transaction basis.

### Syntax

```sql
BEGIN [TRANSACTION] WITH DURABILITY [=] <mode>
START TRANSACTION WITH DURABILITY [=] <mode>
```

The `=` sign is optional.

### Durability Modes

> **Precondition: persistence must be enabled.** Durability hints only matter
> for a database that has a file-backed WAL persistence engine (the `vibesql`
> CLI enables one by default for file-backed databases; library users call
> `Database::enable_persistence`). For an in-memory database with no
> persistence engine, every mode — including `DURABLE` — is a no-op: nothing
> is written anywhere and nothing survives the process.

Two different things are called "writing to disk" below, and they give
different guarantees:

- **Flush** — the WAL writer hands buffered bytes to the operating system.
  They survive a *process* crash (e.g. `SIGKILL`), but **not** a power loss or
  kernel crash, because they may still sit in the OS page cache.
- **Sync** — a flush followed by `File::sync_data` (fsync / `F_FULLFSYNC` on
  macOS) on the WAL file. Synced bytes survive power loss to the extent the
  storage device honors the request. New WAL and checkpoint files and renames
  are also followed by a directory fsync (Unix) so their directory entries
  survive.

| Mode | WAL Write | Sync on Commit | Guarantee for a successful `COMMIT` |
|------|-----------|----------------|-------------------------------------|
| `DEFAULT` | Database setting | Database setting | Same as the database's configured mode |
| `DURABLE` | Yes | Yes (`sync_data`) | The commit and every earlier WAL entry are synced before `COMMIT` returns |
| `LAZY` | Batched | No | Survives a process crash once the batch is flushed; survives power loss only after a later sync (explicit sync, checkpoint, `DURABLE` commit, or clean shutdown) |
| `VOLATILE` | Database setting | No | No durability promise for this commit |

### Mode Details

#### DEFAULT

Uses the database's configured durability mode. This is the behavior when no durability hint is specified. The CLI and `PersistenceConfig::default()` use `Lazy`.

```sql
BEGIN WITH DURABILITY DEFAULT;
-- Same as: BEGIN;
```

#### DURABLE

Forces a WAL **sync** at commit. `COMMIT` returns only after every WAL entry
written so far (including this transaction's) has been written, flushed, and
synced with `File::sync_data`. If any part of that fails — or if an earlier,
automatic WAL batch failed — `COMMIT` returns an error instead of acknowledging
the transaction. Use this for critical operations like financial transactions.

```sql
-- Force durable commit for critical data
BEGIN WITH DURABILITY = DURABLE;
INSERT INTO accounts (id, balance) VALUES (1, 1000);
UPDATE ledger SET posted = TRUE WHERE account_id = 1;
COMMIT;  -- returns after the WAL is synced to stable storage
```

**Characteristics:**
- WAL synced (`sync_data`) before `COMMIT` returns
- A successful commit survives process crashes and power loss (subject to the storage device honoring fsync)
- Each commit pays for one storage sync; its latency depends on the device and OS (on macOS, `F_FULLFSYNC` is typically several milliseconds)

**Limits:**
- An error from a durable `COMMIT` does **not** roll back the in-memory transaction: the changes were already applied in memory when the sync failed. Treat the error as "durability unknown" and do not assume either outcome. Once the WAL writer has failed, it rejects further writes and every later sync/commit also fails.
- The commit-time sync applies to explicit transactions (`BEGIN ... COMMIT`). Auto-commit statements outside a transaction do not trigger a sync by themselves, even in a `Durable` database. The CLI checkpoints (and therefore syncs) after each modifying statement for file-backed databases.

#### LAZY

Batched WAL writes with no sync at commit. Entries are flushed to the OS by a
time threshold (default 50 ms) or a count threshold (default 1000 entries),
whichever comes first, but they are **not** fsynced by these batch flushes.

```sql
-- Lazy transaction for bulk imports
START TRANSACTION WITH DURABILITY LAZY;
INSERT INTO logs SELECT * FROM staging_logs;
INSERT INTO metrics SELECT * FROM staging_metrics;
COMMIT;  -- returns without waiting for the WAL
```

**Characteristics:**
- WAL entries batched for efficiency; batch flushes never fsync
- A process crash can lose entries that were not yet flushed (roughly the last flush interval of work)
- A power loss or kernel crash can lose everything since the last **sync**. Syncs happen at explicit syncs (`Database::sync_persistence`), checkpoints (the CLI checkpoints after each modifying statement), `DURABLE` commits, and clean engine shutdown — not on a timer
- Good balance of speed and safety for most workloads

#### VOLATILE

Skips the commit-time sync for this transaction and makes no durability
promise for it. The hint does not switch the database's persistence engine off:
in a database with persistence enabled, the transaction's operations are still
appended to the WAL like any other (and are made durable by the next sync).
Use for temporary computations that don't need persistence.

```sql
-- Volatile transaction for temporary computations
BEGIN TRANSACTION WITH DURABILITY = VOLATILE;
CREATE TEMP TABLE results AS
    SELECT user_id, SUM(amount) as total
    FROM orders
    GROUP BY user_id;
-- Use results for further queries...
COMMIT;  -- No sync at commit
```

**Characteristics:**
- No commit-time sync and no durability promise
- Temp tables are never written to the WAL regardless of mode
- A *database* configured in `Volatile` mode discards WAL entries entirely; then nothing survives shutdown

#### Paranoid (database mode only)

`DurabilityMode::Paranoid` exists as a database-level configuration, but it
currently behaves like `Durable` for commits (sync at `COMMIT` of an explicit
transaction). It does **not** sync after every individual operation; do not
rely on per-operation synchronization.

### Performance

Commit latency is dominated by the storage sync in `DURABLE` mode and by
nothing in `LAZY`/`VOLATILE` mode. Actual numbers depend heavily on hardware,
filesystem, and OS (fsync on a consumer SSD under macOS `F_FULLFSYNC` is
several milliseconds; on server NVMe with power-loss protection it can be tens
of microseconds). Measure with `cargo bench -p vibesql-storage --bench
durability_modes` on your own hardware rather than relying on fixed figures.

### Examples

#### Critical Financial Transaction

```sql
-- Ensure this transaction survives any crash
BEGIN WITH DURABILITY = DURABLE;
UPDATE accounts SET balance = balance - 500.00 WHERE id = 123;
UPDATE accounts SET balance = balance + 500.00 WHERE id = 456;
INSERT INTO transfers (from_id, to_id, amount, timestamp)
    VALUES (123, 456, 500.00, CURRENT_TIMESTAMP);
COMMIT;
```

#### Bulk Data Import

```sql
-- Prioritize speed for bulk import
START TRANSACTION WITH DURABILITY LAZY;
INSERT INTO events SELECT * FROM staging_events;
INSERT INTO metrics SELECT * FROM staging_metrics;
DELETE FROM staging_events;
DELETE FROM staging_metrics;
COMMIT;
```

#### Temporary Analytics

```sql
-- No persistence needed for temporary calculations
BEGIN WITH DURABILITY = VOLATILE;
CREATE TEMP TABLE user_stats AS
    SELECT
        user_id,
        COUNT(*) as order_count,
        SUM(total) as lifetime_value
    FROM orders
    GROUP BY user_id;

SELECT * FROM user_stats WHERE lifetime_value > 10000;
COMMIT;
```

#### Mixed Workload

```sql
-- Most operations use default durability
BEGIN;
INSERT INTO logs (message) VALUES ('Processing started');
COMMIT;

-- Critical operation forces durable commit
BEGIN WITH DURABILITY = DURABLE;
UPDATE user_preferences SET verified = TRUE WHERE user_id = 123;
COMMIT;

-- Bulk operation uses lazy mode
START TRANSACTION WITH DURABILITY = LAZY;
INSERT INTO analytics SELECT * FROM raw_events WHERE processed = FALSE;
UPDATE raw_events SET processed = TRUE WHERE processed = FALSE;
COMMIT;
```

## Transaction Isolation

VibeSQL uses SERIALIZABLE isolation level, providing the strongest isolation guarantees.

```sql
-- Set transaction characteristics (SQL:1999 E152)
SET TRANSACTION ISOLATION LEVEL SERIALIZABLE;
SET TRANSACTION READ ONLY;
SET TRANSACTION READ WRITE;
SET LOCAL TRANSACTION ISOLATION LEVEL SERIALIZABLE;
```

## See Also

- [CLI Guide](CLI_GUIDE.md) - Transaction commands in the CLI
- [HTTP API](http-api.md) - Transaction support in REST API
