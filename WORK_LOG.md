# Work Log

The Loom Guide records merged pull requests and closed issues by date, newest first. The first update covers the previous 30 days.

## Archives

## Entries

### 2026-12-31

- **PR #7054**: refactor(executor): remove unused INSERT wrappers that discard statement context
- **PR #7052**: refactor(storage): reuse schema blob readers for CreateTable prefix fields
- **PR #7055**: refactor(scripts): read TCL triage run metadata in one query
- **PR #7053**: Remove the obsolete web-demo batch examples
- **PR #7051**: Remove the unused basic WHERE filter
- **PR #7050**: chore(benchmarks): remove three broken one-off benchmark scripts
- **PR #7015**: fix(executor): bind TEMP trigger ON main.<table> to main; repair main build
- **Issue #7046** (closed): Remove three unused INSERT wrappers that discard statement context
- **Issue #7044** (closed): Reuse WAL schema trailer readers for the five CreateTable prefix fields
- **Issue #7047** (closed): Read TCL triage run metadata in one query
- **Issue #7036** (closed): Remove the stale web-demo example generators batch_results_generator.rs and batch_query_runner.rs
- **Issue #7043** (closed): Remove the unused basic WHERE filter and its private truthiness helper
- **Issue #7029** (closed): Remove three broken one-off benchmark scripts that abort pytest collection (test_hash_join.py, test_profiling.py, test_expression_optimization.py)
- **Issue #7010** (closed): TEMP trigger ON main.<table> binds to a same-named temp table
- **PR #7042**: Preserve AUTOINCREMENT counters when reopening SQL snapshots
- **Issue #7038** (closed): WAL-disabled SQL snapshots fail to reopen a fresh AUTOINCREMENT table

### 2026-12-30

- **PR #7045**: Share physical table lookup across B-tree, IVFFlat and HNSW index builds
- **PR #7037**: chore: remove the unused SQLLogicTest punchlist generator
- **PR #7041**: refactor(storage): share vector distance functions between HNSW and IVFFlat
- **PR #7039**: test(executor): accept any bucket subset in the volatile DISTINCT ORDER BY test
- **PR #7031**: fix(scripts): read JSON from the CLI in the TCL website export
- **PR #7028**: fix(tcl): record native worker setup failures in both job modes
- **PR #7025**: Remove three unreachable Rust modules and retain storage debug tests
- **PR #7030**: Remove unused executor users fixture
- **PR #7033**: perf(tcl): read the compatibility headline counts in one query
- **PR #7032**: refactor(tcltest): share the results detail schema between creation and migration
- **PR #7027**: chore(web-demo): remove unreachable modules and help-* strings (#6998)
- **PR #7026**: Share standalone Tcl setup checks for execsql and db eval
- **PR #7023**: refactor(tcl): reuse _counts_from_details when reconciling shim trailer totals
- **PR #7024**: ci(tcl): publish regression checker output in the job summary
- **PR #7022**: Remove unused bulk setup handling from the static TCL runner
- **PR #7021**: Release processed native TCL test results
- **Issue #6951** (closed): Share physical table lookup across B-tree, IVFFlat and HNSW index creation
- **Issue #7018** (closed): Remove the uncalled scripts/generate_punchlist.py, which cannot read the default results database
- **Issue #6956** (closed): Share distance calculations between HNSW and IVFFlat while preserving L2 training
- **Issue #7035** (closed): Flaky test: distinct_volatile_alias_order_by_is_evaluated_once requires every random bucket to be drawn
- **Issue #6948** (closed): Remove terminal-table scraping from the TCL website export
- **Issue #7005** (closed): Use one error handler for native TCL workers
- **Issue #7016** (closed): Delete three Rust source files that no crate compiles (storage src/tests/mod.rs, executor order_by.rs and grant_tests/mod.rs, ~580 lines)
- **Issue #7013** (closed): Remove unused setup_users_table_with_active fixture from executor src/tests/common.rs
- **Issue #6944** (closed): Read the TCL compatibility headline counts in one query
- **Issue #7004** (closed): Share the TCL results schema between database creation and migration
- **Issue #6998** (closed): Remove unreachable web-demo modules (HelpModal, LoadingProgress, InteractiveExample and others, ~1,200 lines)
- **Issue #6947** (closed): Use one eligibility check for standalone execsql and db eval blocks in tcl_parser.py
- **Issue #7019** (closed): Reuse _counts_from_details when reconciling shim trailer totals
- **Issue #6958** (closed): Use the regression checker output in the SQLite TCL job summary
- **Issue #6946** (closed): Remove the unused bulk setup path from the static TCL runner
- **Issue #6949** (closed): Release processed native TCL results after each batch
- **PR #7014**: fix: attached autoindexes, partial CREATE TABLE and namesake collisions (#6968)
- **PR #7012**: fix(executor): resolve columns from schema-qualified tables
- **PR #7011**: fix: keep the main. qualifier in trigger targets, renames and sqlite_master
- **PR #7008**: Honor schema-qualified targets for UPDATE, DELETE and upserts
- **Issue #6968** (closed): Attached autoindexes vanish on reattach, failed CREATE TABLE leaves a partial table, and bare CREATE TABLE collides with namesakes
- **Issue #7009** (closed): Columns qualified by table name do not resolve against FROM main.<table>
- **Issue #6975** (closed): main. qualifier is lost in CREATE TRIGGER targets, rename rewrites and sqlite_master
- **Issue #6986** (closed): Qualified UPDATE/DELETE on a shadowed table modifies the same-named TEMP (or main) table

### 2026-12-29

- **PR #7006**: chore(loom): resync installed Loom to v0.20.203
- **PR #6980**: fix(persistence): keep a main index that has a same-named index in another schema
- **PR #6953**: chore(deps)(deps): update rusqlite requirement from 0.43 to 0.44 in /fuzz
- **PR #6989**: fix(storage): match indexes by owning schema for schema-qualified table names
- **PR #6976**: fix(alter): keep dependents on a schema-qualified ALTER TABLE RENAME TO
- **PR #6995**: fix(select): remove the covering-index fast path that returned wrong results with partial indexes
- **PR #6966**: feat(server): add idle-in-transaction timeout so an idle client can't hold the writer gate
- **PR #7002**: Document bound vector inserts and updates in the local Rust executor
- **PR #7001**: Preserve vector values in SQL dump round trips
- **PR #7003**: test(consensus): make the minority-partition leader-hint checks election-safe
- **PR #6965**: feat(storage): register full-text indexes and maintain postings through row mutations
- **PR #7000**: fix(storage): keep plain-column partial indexes complete across checkpoint reopen
- **PR #6977**: fix(persistence): keep TEMP table indexes out of persisted and exported output
- **PR #6971**: fix(storage): STORAGE_SIZE in replicated mode and an id index for blob metadata
- **PR #6970**: fix(wal): roll back an ALTER whose table image cannot be logged
- **PR #6994**: chore(loom): resync installed Loom to v0.20.200
- **PR #6930**: chore(deps)(deps): bump dtolnay/rust-toolchain from df2a88e9fe4098bad09cb42c3dec7187f15861fc to d915a31d3cb64096b97269d1c7dd6373c82e7d31
- **PR #6983**: docs(vector-search): make examples match what the engine supports
- **PR #6981**: fix(storage): index inserted rows at their physical position, not the live count
- **PR #6993**: fix(executor): store dimension-matching vectors through INSERT and UPDATE
- **PR #6987**: fix(index): keep a main index apart from a same-named TEMP or attached index
- **PR #6985**: fix(storage): scope table index drop/rename to the owning schema
- **PR #6972**: fix(server): stop durable_standalone_tests racing for listener ports
- **PR #6990**: chore(loom): resync installed Loom to v0.20.199
- **Issue #6962** (closed): SQL dump loses a main index when an attached database has a same-named index
- **Issue #6978** (closed): temp.-qualified DML skips explicit TEMP indexes: duplicates accepted and indexed reads miss rows
- **Issue #6961** (closed): Schema-qualified ALTER TABLE main.t RENAME TO drops the table's triggers in the live session
- **Issue #6984** (closed): Covering-index fast path uses unimplied partial indexes: missing/extra rows and 2.0 for INTEGER values
- **Issue #6920** (closed): Server: idle-in-transaction timeout so a vanished client can't hold the writer gate forever
- **Issue #6991** (closed): docs(vector): mark bound-parameter vector INSERT/UPDATE as supported
- **Issue #6992** (closed): persistence: a SQL dump containing vector values cannot be reloaded
- **Issue #6999** (closed): test flake: minority_partition_rejects_writes_while_the_majority_continues fails on test-integration
- **Issue #6797** (closed): storage(search): register full-text indexes and maintain postings through row mutations
- **Issue #6915** (closed): Plain-column partial indexes return incomplete results after a clean checkpoint reopen
- **Issue #6967** (closed): Index on a TEMP table is persisted, leaving the database unopenable
- **Issue #6916** (closed): STORAGE_SIZE: replicated-mode support and an id index for vibesql_storage lookups
- **Issue #6996** (closed): docs: vector-search still says SQL cannot store vectors, which #6993 fixed
- **Issue #6912** (closed): ALTER that grows a table past the 4 GiB WAL entry limit leaves an unlogged in-memory change
- **Issue #6973** (closed): docs(vector-search): remaining examples call unregistered vector_distance
- **Issue #6963** (closed): storage: inserts after an uncompacted delete index the wrong row position (indexed SELECT returns another row)
- **Issue #6982** (closed): vector: no SQL statement can store a vector, including a bound SqlValue::Vector
- **Issue #6936** (closed): Restore Loom's fallback command guard: the generic guard now depends on each machine's Repo Skills version
- **Issue #6979** (closed): Query on a main table reads an attached database's same-named index and returns wrong rows
- **Issue #6974** (closed): RENAME TO moves a same-named table's physical indexes from another schema
- **Issue #6923** (closed): Server tests: free_port() race makes durable_standalone_tests flaky ("Failed to bind HTTP server")

### 2026-12-28

- **PR #6964**: fix(persistence): keep spatial/vector indexes in attached-database SQL dumps
- **PR #6960**: fix(client): bound interval parsing, and two small cleanups
- **PR #6959**: docs(search): replace Boolean relevance arithmetic with tested keyword-filtered vector ranking
- **PR #6929**: chore(deps)(deps): bump mozilla-actions/sccache-action from 0.0.9 to 0.0.11 in the github-actions group across 1 directory
- **PR #6954**: chore(deps)(deps): bump the dependencies group across 1 directory with 13 updates
- **PR #6928**: chore(deps)(deps): bump ahash from 0.8.13 to 0.8.14 in the dependencies group
- **PR #6955**: chore(deps)(deps-dev): bump the dependencies group across 1 directory with 6 updates
- **PR #6957**: chore(loom): resync installed Loom to v0.20.196
- **Issue #6908** (closed): SQL dump of attached databases drops spatial/IVFFlat/HNSW index DDL
- **Issue #6940** (closed): JavaScript client: bound interval parsing, and two small cleanups
- **Issue #6795** (closed): docs(search): replace Boolean relevance arithmetic with tested keyword-filtered vector ranking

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
