# Work Log

The Loom Guide records merged pull requests and closed issues by date, newest first. The first update covers the previous 30 days.

## Archives

## Entries

### 2026-12-27

- **PR #6942**: Update installed Loom from 0.20.116 to 0.20.187

### 2026-12-24

- **PR #6939**: fix(ci): build PyPI sdist from workspace root with vendored patches
- **PR #6938**: chore: release v0.3.0

### 2026-12-23

- **PR #6937**: fix(hooks): restore Loom's fallback command guard

### 2026-12-09

- **PR #6927**: chore(tooling): update Loom 0.19.1178→0.20.116, switch Repo Skills to linked mode
- **PR #6926**: fix(deps): resolve 17 open Dependabot npm security alerts
- **PR #6925**: chore: repo hygiene pass (2026-12-09)
- **PR #6924**: chore(deps)(deps): bump the dependencies group with 5 updates
- **PR #6922**: fix(wal): close orphaned transactions on open so they cannot swallow later writes
- **PR #6919**: feat(server): SQLite-style single-writer transactions per session (#6910)
- **Issue #6921** (closed): WAL recovery: a transaction left open by a crash swallows later acknowledged autocommit writes
- **Issue #6910** (closed): Server: one transaction per database is shared by all sessions; another session's ROLLBACK discards acknowledged autocommit writes

### 2026-12-08

- **PR #6918**: feat(wasm,web-demo): nocturnal Glass-Box SQL:1999 origin-proof console
- **PR #6917**: fix(tcl): resolve the vibesql binary via cargo's target dir, not ./target
- **PR #6913**: feat(executor,storage): STORAGE_SIZE returns real blob size via narrow lookup
- **PR #6911**: docs(release): record that publishing the binaries draft is the approval gate
- **PR #6907**: feat(server): durable single-node standalone mode via [storage] data_dir
- **PR #6906**: fix(wal): key row ops on rowid and log ALTER TABLE as a table image (WAL v8)
- **PR #6904**: fix(cli,storage): report real index kind, keep spatial/vector DDL, cap torn-WAL files
- **PR #6903**: feat(storage): full-text postings primitive with corpus stats and BM25 (#6796)
- **PR #6902**: feat(consensus): openraft 0.10 upgrade + opt-in LeaseRead linearizable reads
- **PR #6899**: fix(storage): WAL-log every in-place row update via a Table-level chokepoint
- **PR #6898**: ci(release): publish prebuilt Linux binaries and pin workspace MSRV
- **PR #6897**: fix(wal): truncate torn WAL tail before appending on reopen
- **PR #6895**: chore(squad): install Squad in linked mode (stable channel)
- **PR #6894**: fix(storage): fsync WAL durability barriers and redirect writer after truncation
- **PR #6891**: fix(wal): rebuild user index bodies after replaying DML in crash recovery
- **PR #6888**: fix(storage): persist spatial / IVFFlat / HNSW indexes across checkpoint + reopen (binary format v20)
- **PR #6887**: ci(web-demo): build WASM bindings and lint/build/test web-demo on PRs
- **PR #6886**: ci(release): move macos-14 runner pin to macos-15
- **PR #6885**: fix(deps): sync Cargo.lock and fix sysinfo 0.40 bench breakage
- **PR #6884**: chore(deps)(deps): bump the dependencies group across 1 directory with 14 updates
- **PR #6882**: chore(deps)(deps-dev): bump the dependencies group across 1 directory with 11 updates
- **PR #6881**: chore(deps)(deps): update duckdb requirement from >=2.0.0 to >=2.0.1 in /benchmarks
- **PR #6878**: chore(deps)(deps-dev): bump the dependencies group across 1 directory with 6 updates
- **PR #6876**: chore(deps)(deps): update rusqlite requirement from 0.41 to 0.43 in /fuzz
- **PR #6871**: chore(deps)(deps-dev): bump tsup from 8.5.1 to 9.0.0
- **PR #6869**: chore(deps)(deps-dev): bump jsdom from 30.1.3 to 31.0.1 in /web-demo
- **PR #6867**: chore(deps)(deps): bump rust-lang/crates-io-auth-action from 1.0.5 to 1.0.6 in the github-actions group
- **PR #6866**: chore(deps)(deps): bump pyo3 from 0.29.3 to 0.30.1
- **PR #6865**: chore(deps)(deps): bump rustyline from 18.0.1 to 19.0.0
- **PR #6864**: chore(deps)(deps): bump sysinfo from 0.39.6 to 0.40.1
- **PR #6863**: chore(deps)(deps): bump rstar from 0.13.0 to 0.14.0
- **PR #6862**: chore(deps)(deps): bump lru from 0.18.5 to 0.19.0
- **PR #6859**: chore: point package metadata at 2AMLogic/vibesql
- **Issue #6909** (closed): WAL replay: indexes on a table renamed after the last checkpoint keep the old table name
- **Issue #6905** (closed): WAL replay: post-checkpoint UPDATE/DELETE hit the wrong row when the table had deleted rows at checkpoint time
- **Issue #6901** (closed): WAL: prune or report accumulated .torn-<lsn> forensic files
- **Issue #6900** (closed): WAL: UPDATE … SET rowid and ALTER TABLE row rewrites are not crash-recoverable
- **Issue #6896** (closed): WAL: engine appends after a torn tail, so commits acknowledged after reopen are unrecoverable
- **Issue #6893** (closed): WAL replay: row ids in later WAL entries can be wrong if the live engine compacted the table before the crash
- **Issue #6892** (closed): WAL: SQL UPDATE is never written to the WAL; updates after the last checkpoint are lost on crash
- **Issue #6890** (closed): sqlite_master.sql drops SPATIAL / USING ivfflat|hnsw from spatial and vector index DDL
- **Issue #6889** (closed): CLI: SHOW INDEX always reports BTREE for spatial/IVFFlat/HNSW indexes
- **Issue #6838** (closed): CI: move macos-14 runner pins to macos-15 before the 2026-11-02 image retirement
- **Issue #6819** (closed): web-demo: PR CI never lints, builds or tests web-demo (only a frozen-lockfile install)
- **Issue #6801** (closed): WAL: engine writer keeps old inode after checkpoint truncate_wal rename; post-checkpoint commits lost
- **Issue #6796** (closed): search: add a full-text postings primitive with corpus statistics and BM25 scoring
- **Issue #6794** (closed): web-demo: make WASM-dependent tests reproducible under happy-dom
- **Issue #6787** (closed): WAL crash recovery leaves B-tree index bodies stale: replayed DML bypasses index maintenance (wrong results)
- **Issue #6786** (closed): Spatial / IVFFlat / HNSW indexes lost or downgraded to B-tree across a clean checkpoint + reopen
- **Issue #6776** (closed): Releases: publish prebuilt vibesql-server / CLI binaries (linux arm64 + amd64)
- **Issue #6774** (closed): WAL: WalWriter::sync() only flushes — no fsync, so 'durable' commits can be lost on power loss
- **Issue #6773** (closed): Server: durable single-node mode without Raft (standalone server is in-memory today)
- **Issue #6765** (closed): chore(loom): adopt + baseline the hyperparameters config block — heavy-build concurrency knobs (loom#9698)
- **Issue #6721** (closed): Champion: Merge-Risk Hold Digest
- **Issue #6711** (closed): Follow-on from PR #6709: root-cause ATTACH replay WAL open-refusal / autoindex collision to enable alter.test enrollment
- **Issue #6707** (closed): conformance(loom-daemon): daemon.log timestamps are local time (+7h from UTC) with no offset marker, causing cross-log correlation errors
- **Issue #6444** (closed): Wire STORAGE_SIZE() to real blob metadata (needs database context in function evaluators)
- **Issue #5389** (closed): Raft B2 follow-on: lease fast path for linearizable reads (openraft 0.10 ReadPolicy::LeaseRead)
