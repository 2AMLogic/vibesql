# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.3.0] - 2026-12-24

This release makes **WAL persistence and crash recovery on by default** for file-backed CLI databases (advancing on-disk formats to **WAL v8** and **binary catalog v20** while preserving backward compatibility) and brings the same shared WAL lifecycle to `vibesql-server` via a new **durable standalone mode** (`[storage] data_dir`) with SQLite-style single-writer session transactions. Across **763 commits since v0.2.0**, `vibesql-consensus` upgrades to `openraft` 0.10 with opt-in **`LeaseRead` linearizable reads**, the SQL engine lands full **SQLite JSON1/JSON5/JSONB + lateral `json_each`/`json_tree` table-valued functions**, file-backed **`ATTACH` / `DETACH DATABASE`**, **`STRICT`** and **`WITHOUT ROWID`** semantics, and cost-based **MULTI-INDEX OR** plans, and releases now ship **prebuilt `x86_64` and `aarch64` Linux binaries** (`vibesql` and `vibesql-server`). A major SQLite 3.51 conformance push across `ALTER TABLE`, foreign keys, triggers, CTEs, window functions, collations, and PRAGMAs pairs with a parallel native-TCL runner and a canonical **SQLite-compatibility % metric** enforced by a two-bucket skip-honesty audit.

### Storage, WAL Durability & Crash Recovery

WAL durability is now the default for file-backed CLI databases, backed by rowid-keyed replay, table-image `ALTER TABLE` logging, full spatial/vector index persistence, and file-backed attached schemas.

#### WAL Durability & Crash Recovery (Format v8)

- **WAL persistence on by default for file-backed CLI databases** — opt-in WAL lifecycle, committed-DML crash recovery replay, and cross-restart LSN resumption (#5698, #5706, #5760, #5770)
- **Key row operations on rowid and log `ALTER TABLE` as a `ReplaceTable` image (WAL v8)** — decouple `Update`/`Delete` replay from post-compaction physical row offsets, preserve `UPDATE ... SET rowid = N`, log child FK schema images on parent renames, and guard frame-size limits (#6906)
- **WAL-log every in-place row mutation via a `Table`-level chokepoint** (#6899)
- **Fsync WAL durability barriers and redirect the writer handle after checkpoint truncation** (#6894)
- **Truncate torn WAL tails before appending on reopen and cap corrupt/torn WAL scans** (#6897, #6904)
- **Close orphaned WAL transactions on open so uncommitted crash tails cannot swallow later writes** (#6922)
- **Flush buffered WAL headers on empty sync so checkpoint truncation never short-reads** (#5799)
- **Replay B-tree, spatial, IVFFlat, and HNSW `CREATE INDEX` / `DROP INDEX` and rebuild index bodies during crash recovery** (#6757, #6788, #6891)
- **Record explicit `SAVEPOINT` / `ROLLBACK TO` markers and implicit statement-savepoint rollbacks in the WAL** (#6437, #6727)
- **Carry PK and `sql_source` metadata in WAL `CreateTable` entries and persist SQLite rowids across `REPLACE INTO` reloads** (#5891, #5895)
- **Cover checkpoint headers with CRC (v2) and guard against stale or unreadable checkpoints/snapshots** (#5850, #5890)
- **Serialize concurrent CLI sessions via an exclusive `<stem>.lock` file and make save/checkpoint failures loud and WAL-preserving** (#5858, #5888)
- **Prune archived WAL checkpoints on save (`keep_checkpoints`) and surface failed removals** (#6024, #6124)

#### Binary Catalog Persistence (Format v20) & Indexing

- **Persist spatial, IVFFlat, and HNSW vector indexes across checkpoint and reopen (binary format v20)** — trailing typed index catalog section with deferred body rebuild after snapshot load or WAL replay (#6888)
- **Report real spatial/vector index kinds in CLI metadata and preserve spatial/vector DDL on reload** (#6904)
- **Serialize views (format v10) and generated-column expressions (format v11) in the binary catalog** (#5778, #5824)
- **Rehydrate `CHECK`, `FOREIGN KEY`, and `UNIQUE` constraints from `sql_source` and re-parse persisted view/index expressions with the full grammar** (#5863, #5878, #6355)
- **Tolerate unresolvable persisted expression indexes on load without aborting open** (#6593)
- **Persist verbatim `CREATE TRIGGER` and subquery-bearing trigger expressions across checkpoints while excluding `TEMP` views/triggers** (#5956, #6183, #6293)
- **Snapshot catalog, tables, and index operations at `SAVEPOINT` so `ROLLBACK TO` undoes `DELETE` and `UPDATE`** (#6418)
- **Full-text postings primitive with corpus statistics and Lucene-variant BM25 scoring** — standalone inverted index and shared `MATCH ... AGAINST` tokenizer in `vibesql-storage` (#6796, #6903)
- **Restore `vibesql_storage` blob metadata persistence and narrow `STORAGE_SIZE` blob lookup** (#6446, #6913)
- **Maintain user-defined indexes across `ON CONFLICT DO UPDATE` upserts and attached-schema DML** (#6492, #6496)
- **Resolve B-tree, spatial, and vector `CREATE INDEX` physical builds against schema-qualified tables** (#6426, #6501, #6509)
- **Correct index range-scan, skip-scan, covering-index, and equality/`IN`-list probe precision for integers beyond `f64` mantissa precision, and stop coercing numeric-looking `TEXT` to `INTEGER` in index probes** (#6569, #6587, #6615, #6617)
- **Enumerate schema tables and `sqlite_master` entries in object-creation order with stable `creation_seq`-backed `rowid`/`oid`** (#5900, #6325, #6606)

#### Attached Databases (`ATTACH` / `DETACH`)

- **Session-scoped `ATTACH DATABASE` / `DETACH DATABASE` (Phase 1) and file-backed attached schema load/persist through WAL/checkpoint recovery (Phase 2)** (#6310, #6367, #6427, #6538)
- **Persist, re-home, and dump attached views, triggers, and indexes in creation order without mis-homing into `main`, and scope unqualified `CREATE VIEW` table references to `main`** (#6476, #6499, #6506, #6514)
- **Preserve typeless columns and attached `CREATE TABLE` text across checkpoints and reloads** (#6507, #6745)
- **Recognize `<alias>.sqlite_master` in queries and DDL/DML guards, and route `sqlite_sequence` bookkeeping to each table's owning schema** (#6348, #6353, #6454, #6505)

### Server, Replication & Consensus

`vibesql-server` now supports durable single-node deployments alongside Raft-replicated clusters, while `vibesql-consensus` adds low-latency lease-based linearizable leader reads on `openraft` 0.10.

- **Durable single-node standalone server mode via `[storage] data_dir`** — shared `WalLifecycle` recovery before listener bind, `durable` (fsync) and `lazy` WAL barrier modes, periodic background checkpoints, and clean `SIGTERM`/`SIGINT` drain + final checkpoint (#6773, #6907)
- **SQLite-style single-writer transactions per standalone server session** — writer serialization, honest `SQLSTATE 58030` durability failure reporting, subscription read exemption, and poisoned-gate safety on failed rollback (#6910, #6919)
- **`openraft` 0.10 upgrade + opt-in `LeaseRead` linearizable read policy** — serve linearizable leader reads without a quorum heartbeat round while the monotonic quorum-ack lease holds (with automatic `ReadIndex` fallback and a 1 s wall-vs-monotonic clock-step monitor), preserving 0.9 on-disk log/snapshot compatibility (#5389, #6902)
- **Implement `SAVEPOINT`, `ROLLBACK TO`, and `RELEASE SAVEPOINT` for server sessions** (#6655)
- **Implement `SubscriptionPause` / `SubscriptionResume` real-time flow control** (#6528)
- **Set `TCP_NODELAY` on client-facing server sockets** — eliminates flat ~40 ms Nagle/delayed-ACK latency (#6432)
- **Share a single lock-guarded `Database` across `HttpState`, `StorageState`, and subscriptions** (#6488)

### SQL Compatibility

#### JSON1, JSON5, JSONB & Table-Valued Functions

- **JSON1 scalar & operator suite** — `json_valid`, `json_extract`, `json_type`, `json_quote`, `json_array`, `json_object`, `json_insert`, `json_replace`, `json_set`, `json_remove`, `json_patch`, `json_array_length`, `json_error_position`, and `->` / `->>` operators, plus JSON5 leniency and numeric argument support (#5903, #5984, #5985, #6126)
- **SQLite-compatible JSONB binary encoding** — `jsonb()` and `jsonb_*()` blob producers with subtype `0`, and JSONB blob acceptance across `json_each`, `json_tree`, `json_valid` flags, and `json_quote` (#6035, #6036, #6037)
- **`json_each` and `json_tree` table-valued functions in `FROM` position** — non-correlated execution, lateral dependent-join correlation with left-only `WHERE` pushdown, hidden `json`/`root` and `rowid` columns, and JSONB parse-tree offset `id` parity (#5983, #5991, #5992, #5996, #5998, #6004, #6029, #6060, #6063)
- **JSON aggregates & runtime subtype fidelity** — `json_group_array` and `json_group_object` REAL/BLOB formatting, runtime JSON subtype propagation across `subtype()`, `->`/`->>`, `json_quote`, `CAST`, and scalar subqueries, `9.0e+999` infinity sentinel, exact-length array slot auto-vivification, and 1,000-level nesting depth without recursion overflow (#6020, #6026, #6056, #6057, #6059, #6062, #6128)

#### `ALTER TABLE` & Schema Revalidation

- **Full-schema dependent-object revalidation on `ALTER TABLE RENAME TO` and `RENAME COLUMN`** — re-parse and validate views (including circular-view detection, `WINDOW` clauses, and frame CTEs) and triggers (`SELECT`, `UPDATE`/`DELETE`/upsert targets, `WHEN` clauses, `JOIN USING`, compound `ORDER BY`, and derived tables) in creation order with SQLite `"after rename"` diagnostics (#6174, #6280, #6431, #6643, #6660, #6663, #6713, #6728, #6749, #6760, #6762, #6763, #6764, #6766, #6768, #6777, #6778, #6781, #6785)
- **Comprehensive identifier rewriting across `RENAME TABLE` and `RENAME COLUMN`** — rewrite `CHECK`/`PRIMARY KEY`/`FOREIGN KEY` clauses, generated columns, `NEW`/`OLD` and `excluded.<col>` trigger/upsert references, parenthesized `FROM` groups, index metadata, `TEMP`-schema dependents, and SQLite `bQuote`/keyword/string-literal quoting without corrupting type, function, or collation names (#5896, #5938, #5961, #6263, #6424, #6435, #6553, #6564, #6567, #6631, #6706, #6736, #6739, #6780)
- **Preserve triggers, index definitions, canonical `CREATE` headers, exact identifier case, `creation_seq`, `sqlite_sequence`, and regenerated autoindex names across `RENAME`** (#6423, #6603, #6608, #6610, #6744, #6748)
- **Honor `PRAGMA legacy_alter_table` and `PRAGMA writable_schema` gating during `ALTER TABLE`** (#6628, #6640, #6653)
- **`ALTER TABLE ADD COLUMN` parity** — enforce SQLite `ADD COLUMN` restrictions and column ordering, backfill stored/virtual generated columns before schema mutation, persist `ADD COLUMN CHECK` constraints, validate `CHECK`/generated `NOT NULL`/`STRICT` defaults against existing rows, and support typeless `ADD COLUMN` (#5908, #5920, #6223, #6240, #6422, #6573, #6731, #6743)
- **`ALTER TABLE DROP COLUMN` parity** — accept `ALTER TABLE DROP <col>` shorthand, re-validate views/triggers/`CHECK`/FK/generated-column dependencies, enforce multi-column `UNIQUE` errors, and support `PRAGMA writable_schema` edits (#5784, #5797, #5828, #5879, #6208, #6351, #6557)
- **Accept schema-qualified table names in `ALTER TABLE` and `ANALYZE`, and match SQLite system-table/view `ALTER` error wording** (#6332, #6340, #6529)

#### Foreign Keys

- **Self-referential, composite, and `UNIQUE`-index-backed foreign key enforcement** — enforce self-FK `UPDATE`/`DELETE`, assemble composite child keys in declared FK order, check `UNIQUE`-index parent keys on the `UPDATE` fast path, and skip enforcement when a parent-key `UPDATE` leaves the key value unchanged (#6170, #6178, #6197, #6331, #6334, #6352)
- **Cascade, `REPLACE`, `OR IGNORE`, and `DROP TABLE` semantics** — cap FK `CASCADE` recursion at `trigger_depth_limit`, invalidate the columnar cache on cascade mutations, rebind child FKs on `ALTER TABLE RENAME TO`, run SQLite's implicit FK-enforcing `DELETE` on `DROP TABLE`, enforce `NO ACTION` / `RESTRICT` timing on `REPLACE` conflict deletes, and never let `OR IGNORE` suppress FK violations (#5929, #5930, #6205, #6220, #6279, #6283, #6285, #6409, #6580, #6684)
- **Deferral, trigger self-healing, and prepare-time validation** — enforce `NOT DEFERRABLE INITIALLY DEFERRED` immediately, defer `NO ACTION` checks until statement end when triggers can self-heal, validate FK schemas at prepare time (even on zero-row DML) with order-independent BFS closure discovery, gate numeric coercion on parent affinity, ignore bitmap-deleted child rows, and accept string-literal `REFERENCES` targets and `MATCH` clauses (#5899, #6341, #6556, #6568, #6581, #6589, #6592, #6632, #6637, #6645, #6650, #6657)

#### Triggers & Conflict Resolution

- **Schema scoping and firing order** — key trigger catalogs per schema, place triggers on temp tables in `temp`, scope unqualified trigger-body table references to the owning schema, fire `TEMP` triggers before `MAIN` triggers on the same event, accept quoted schema qualifiers, and reject qualified DML targets or index hints inside trigger bodies (#6176, #6184, #6210, #6275, #6299, #6301, #6491, #6652, #6718)
- **Prepare-time binding, `REPLACE` conflict deletes, and rowid semantics** — resolve trigger-body and `WHEN` columns at prepare time, expose `-1` in `BEFORE INSERT` before allocating auto-rowid afterward, interleave `INSERT`/`UPDATE OR REPLACE` conflict-delete triggers while preserving `BEFORE UPDATE` same-row writes and `OLD` collation on `AFTER DELETE` self-heal, keep `recursive_triggers` off by default, and honor `UPDATE OR FAIL` partial-apply persistence (#5740, #5741, #5909, #5967, #6222, #6238, #6262, #6266, #6297, #6308, #6333, #6661)

#### `STRICT` Tables, `WITHOUT ROWID`, Constraints & Rowids

- **Enforce `STRICT` table typing** — runtime column and generated-column type enforcement, `ANY`-column `NUMERIC` affinity preservation, and `ADD COLUMN` / `INSERT` default checks (#5905, #6218, #6272, #6573)
- **`WITHOUT ROWID` primary-key-ordered scans and autoindex ordinal parity** (#5931, #6171, #6204)
- **Constraint and `AUTOINCREMENT` fidelity** — real `sqlite_sequence`-backed `AUTOINCREMENT` and table-level `PRIMARY KEY(col AUTOINCREMENT)`, deduplicated repeated PK columns, per-key-part `COLLATE` in `PK`/`UNIQUE` checks, `NUMERIC`-cast `CHECK` evaluation with verbatim violation text and `DQS_DML` fallback, `NOT NULL` enforcement on explicit `NULL` into `DEFAULT` columns, and `i64::MAX` / negative-IPK `rowid` parity (#5676, #5879, #5928, #5936, #5937, #6146, #6187, #6207, #6235, #6276, #6287, #6288, #6582, #6598)

#### DML, `UPSERT` & `RETURNING`

- **Ordered/limited `UPDATE` and enhanced `DELETE`** — support `UPDATE ... [ORDER BY] LIMIT [OFFSET]`, `DELETE` table aliases, `INDEXED BY` / `NOT INDEXED` hints on `UPDATE`/`DELETE`, `DELETE LIMIT` without `ORDER BY`, integral-`REAL` and negative `LIMIT`/`OFFSET`, rowid-ordered mutations, and trigger-body `LIMIT`/`ORDER BY` rejection (#5739, #5742, #5754, #5755, #6231, #6246)
- **Generalized multi-clause `UPSERT`** — multiple `ON CONFLICT` clauses with leftmost-match selection, tuple `SET (a, b) = (SELECT ...)` expansion evaluated once per row with outer collation preserved, `COLLATE`-aware conflict-target matching, and `UNIQUE`/`PK`/`NOT NULL` enforcement on the `DO UPDATE` arm (#5865, #5872, #5922, #5964, #6085, #6099, #6114)
- **`RETURNING` and `last_insert_rowid()` accuracy** — resolve `RETURNING` against the real table name rather than its alias, recompute `RETURNING` subqueries per mutated/inserted row, and update `last_insert_rowid()` for multi-row `INSERT ... SELECT`, implicit-rowid tables, and out-of-order batch rowids (#5935, #5954, #5968, #5973, #5976, #5978)

#### CTEs, Window Functions, Aggregates & Row Values

- **Recursive & nested CTE parity** — queue-model recursive CTE evaluation with lazy `LIMIT` stop and `COLLATE`-aware `ORDER BY` priority-queue traversal, compound non-recursive seeds, nested `WITH` scopes and forward sibling references, DML `WITH` visibility inside `UPDATE SET` and trigger subqueries, circular-CTE detection, and strict seed/recursive-term validation (#5838, #5907, #5957, #5970, #6189, #6212, #6226, #6243, #6260, #6294, #6300, #6430)
- **Window functions & statistical/ordered-set aggregates** — `STDDEV` / `VARIANCE` (row + columnar), `MEDIAN` / `PERCENTILE` / `PERCENTILE_CONT` / `PERCENTILE_DISC`, `WITHIN GROUP (ORDER BY ...)`, `WINDOW` clauses on `WITH`-prefixed queries, window functions in `INSERT VALUES`, window chaining and frame-bound expressions, aggregate `FILTER` correlation, and multi-window output sort precedence (#5854, #5918, #6017, #6191, #6215, #6227, #6242, #6244, #6267, #6270, #6273, #6274, #6769)
- **Row-value (tuple) comparisons & subqueries** — row-value `IN`-lists, subquery comparisons, `CASE`/`BETWEEN` tuple handling, tuple element `COLLATE` and affinity coercion, correlated outer-`rowid` resolution across nested scopes, prepare-time arity validation, and SQLite misuse error parity (#5791, #5810, #6046, #6064, #6078, #6088, #6089, #6095, #6104, #6106, #6108, #6112, #6113)
- **Joins, compound `SELECT`s, `VALUES` & `ORDER BY`** — left-driven `RIGHT JOIN` nested loops, comma-join `VALUES` materialization and `USING` support, `column1..N` auto-naming, `CTAS` expression/view column naming, duplicate unaliased `FROM` table preservation, total-order mixed-type `ORDER BY` with `NULL` group-key ordering, leftmost-arm compound `ORDER BY` collation, B-tree-sorted `INTERSECT`/`EXCEPT`, single compound `LIMIT`/`OFFSET` application, `INSERT ... VALUES ... UNION ... ORDER BY` and nested-`BEGIN` SQLite error parity, and volatile `ORDER BY`/`GROUP BY` single-evaluation (#5664, #5666, #5673, #5677, #5682, #5708, #5711, #5718, #5722, #5724, #5726, #5800, #5814, #5860, #5914, #5926, #5933, #5966, #6028, #6092, #6211, #6213, #6217, #6228, #6229, #6259, #6419, #6425, #6517, #6636, #6752)

#### Collation, Type Affinity & Built-in Functions

- **SQLite `datatype3` collation & affinity rules** — §7.1 comparison collation precedence across `IN`-lists, `IS`/`BETWEEN`, `MIN`/`MAX`, view wildcards, correlated subqueries, and collation-gated index probes; `TEXT`/`NUMERIC`/`NONE` comparison and `BOOLEAN`/`CLOB` insert affinity; string/blob truthiness in `WHERE`/`CASE`/bitwise ops; SQLite `%!.15g` `REAL`→`TEXT` formatting; and coerced-operand division types (#5679, #5750, #5769, #5803, #5805, #5823, #5825, #5829, #5856, #5884, #5901, #5902, #5912, #5924, #5952, #5959, #6100, #6116, #6127, #6172, #6206, #6281, #6286, #6328, #6329, #6347, #6565, #6638)
- **Built-in scalar functions & date safety** — variadic `IF()`/`IIF()`, two-argument `UNHEX(X, Y)`, PRAGMA-gated `REGEXP()`/`REGEXPI()` and `MATCH`/`REGEXP ... ESCAPE`, bounded `PRINTF()` width/precision and `%e`, C-string NUL-termination in `LENGTH()`/`SUBSTR()`/`QUOTE()`, UTF-8 character stepping in `LIKE '%'`, non-literal `GLOB` in aggregation, `ERROR([msg])` test builtin, and calendar-invalid date rejection at `Date::new()` (#5958, #6025, #6027, #6091, #6093, #6102, #6186, #6277, #6457, #6585, #6613, #6646)

#### PRAGMAs & Schema Introspection

- **Database, schema, and storage PRAGMAs** — implement `database_list`, `schema_version` (with DDL/`VACUUM` auto-increment and explicit override semantics), `user_version`, `application_id`, `data_version`, `page_size`, `page_count`, `synchronous`, `cache_size`, `default_cache_size`, `cache_spill`, `auto_vacuum`, `temp_store`, `temp_store_directory`, `encoding`, `lock_status`, `filename`, `automatic_index`, `cell_size_check`, `fullfsync`, `checkpoint_fullfsync`, `empty_result_callbacks`, `query_only`, `read_uncommitted`, `ignore_check_constraints`, `full_column_names` / `short_column_names`, and `REINDEX` unknown-object error parity (#5969, #5971, #5975, #6175, #6185, #6239, #6289, #6298, #6302, #6309, #6338, #6342, #6343, #6413, #6456, #6771, #6772, #6245)
- **Catalog & integrity introspection** — add `pragma_compile_options` table (shadowable by user tables/views), `collation_list`, `index_list`, `index_info`, and `index_xinfo` (with collation/expression `cid` and order-preserving catalog reads inside transactions), verbatim type/`DEFAULT`/PK metadata and schema qualification on `table_info`, cross-schema `foreign_key_check`, and `integrity_check` / `quick_check` table-argument validation (#6029, #6058, #6069, #6185, #6209, #6221, #6284, #6295, #6302, #6311, #6324, #6349, #6541)

#### Parser & Lexer

- **SQLite operator precedence & composable expressions** — bind `||` tighter than `*`/`/`/`%`, bind `&`/`|`/`<<`/`>>` tighter than comparisons, parse `BETWEEN`/`LIKE`/`GLOB` bounds at the shift/relational tier, make `IN`/`NOT IN` and `ISNULL`/`NOTNULL`/`NOT NULL` composable operands, reject tight postfixes after `IS NULL`/`IS TRUE`, and fold empty `IN ()` to a constant (#5811, #5849, #5892, #5906, #5917, #5919, #5934, #6747)
- **SQLite lexical, parameter & DDL/DML leniency** — SQLite fallback keywords as identifiers (`keyword1.test` 116/116) including `WINDOW`/`OVER`/`FILTER`/`TRUE`/`FALSE`/`UNKNOWN` while rejecting unquoted `ON` as a table/attach name; `/* ... */` block comments and threaded query-comment hints; `@name` and `?NNN` (`SQLITE_MAX_VARIABLE_NUMBER`-bounded) parameters (rejected in `CREATE VIEW`); multi-char operators in `CREATE INDEX` expressions (rejecting dot-qualified columns); quoted-string identifiers with `DQS_DDL` hints; body-less `CONSTRAINT <name>` clauses; interleaved generated-column clauses; `NUMBER(p, s)` and quoted/multi-arg type names; and SQLite hex/numeric token diagnostics (#5674, #5675, #5678, #5859, #5908, #5923, #5950, #5953, #5965, #5979, #6188, #6219, #6230, #6236, #6261, #6336, #6337, #6410, #6460, #6548, #6551, #6554, #6559, #6572, #6579, #6753, #6761, #6770)

### Planner, Optimizer & EXPLAIN QUERY PLAN

- **Cost-based `MULTI-INDEX OR` execution and EQP rendering** — 5-part optimizer/executor track executing `OR` predicates as rowid-deduplicated per-branch index unions chosen by cost model, with SQLite-compatible `MULTI-INDEX OR` `EXPLAIN QUERY PLAN` output for single-table and correlated-join plans (#5668, #5688, #5689, #5690, #5691, #5693)
- **Cost expression indexes in single-table index selection and make `SEARCH`-over-`SCAN` tie-breaking deterministic** (#5694, #5701)
- **Push outer `WHERE` predicates into `UNION ALL` compound-view branches for index utilization** (#5751)
- **Enforce `INDEXED BY` hints to require the named index scan** (#6475)
- **Hoist uncorrelated `WHERE` scalar subqueries to literals before per-row filtering** (#5875)
- **Gate `NOT IN` → anti-join rewrites on provable non-NULLness** (#6111)
- **Render real scan/search `EXPLAIN QUERY PLAN` trees for `DELETE`/`UPDATE`, `SUBQUERY` nodes for un-flattenable subqueries, and refined `DISTINCT`/compound plans** (#5725, #6642, #6651)

### Columnar Engine & Performance

- **Adaptive columnar representation cache** — per-table access-pattern signal plumbing, hotness-aware eviction, incremental columnar-cache maintenance across `INSERT`s, `~/.vibesqlrc` `[database] columnar_cache_budget` configuration, and true cache disablement at `budget = 0` (#6199, #6201, #6203, #6216, #6264, #6265)
- **Expanded vectorized & SIMD execution** — null-bitmap vectorized `IS NULL` / `IS NOT NULL` filters, SIMD filter routing for computed-column `WHERE` predicates, single-table and joined-batch columnar `GROUP BY` on derived expression keys, terminal `ORDER BY` and join `HAVING` on columnar `GROUP BY`, allocation-free columnar `LIKE` matching, and columnar `MIN`/`MAX` over expressions (#5681, #5997, #5999, #6001, #6003, #6013, #6015)
- **Columnar join & output correctness** — preserve left-row order in columnar `LEFT OUTER JOIN` probes, bail out to the row path on residual `ON` conjuncts, honor table qualifiers on 3+-table duplicate-named join keys, detect ambiguous unqualified `WHERE` columns on columnar joins, and keep expression-index rebuild warnings off merged stdout (#5704, #5710, #5867, #5960, #6626)
- **Catalog & index-lookup scaling** — O(1) amortized `IndexManager::resolve_index_key` lookup, early-exit lazy DFS circular-FK detection to eliminate O(N²) `CREATE TABLE` scaling, and zero-rescan FK cascade traversal (#6354, #6666, #6668)
- **Benchmarks & OLTP profiling** — `?`-template parsed-statement caching and `TPCC_WRITE_FAITHFUL` mode in TPC-C, dedicated HNSW recall@k phase and strict multi-engine failure gating in `make benchmark-all` (fixing TPC-DS isolated `set -e` early exit and `bench-tpch.sh` counters), comparative TPC-C CPU profile and v0.2.0 contention analysis, and refreshed 4-engine cloud benchmark data on AWS `c7i.8xlarge` (#5648, #5649, #5650, #5759, #5761, #5762, #5763, #6248, #6249, #6251, #6400)

### SQLite TCL Conformance & Harness

- **Canonical SQLite-compatibility % metric & skip-honesty audit** — define the in-scope compatibility metric in `make test-tcl-status`, enforce Bucket-A (out-of-scope by design) vs. Bucket-B skip classification with `verify_skips.py`, audit and reclassify 164 C-API/VFS/extension files, un-skip masked passing suites (`types.test`, `alter4`, `altertab`), and add root-cause failure triage tooling (#5779, #6074, #6138, #6163, #6164, #6165, #6167, #6169, #6182, #6233, #6468, #6602, #6630, #6681, #6709, #6779)
- **Parallel native-TCL runner & forensic isolation** — `--jobs N` worker parallelism with isolated per-file temp directories, single-transaction batch result persistence under one `run_id`, dedicated single-file forensics DB (`tcl_single_file_results.vbsql`) so ad-hoc runs cannot perturb canonical `MAX(run_id)`, explicit marker rows for timeouts/aborts, loop circuit-breakers, Cargo target-dir binary discovery, Tcl 8.x `tclsh` resolution, and `remote-run.sh` EC2 benchmark/conformance lifecycle wrapper (#5705, #5717, #5733, #5768, #5822, #5846, #5913, #5916, #5962, #5963, #6129, #6133, #6134, #6139, #6142, #6143, #6150, #6152, #6157, #6159, #6161, #6181, #6365, #6511, #6917)
- **High-fidelity `sqlite3` TCL shim** — cross-batch `ATTACH`/`DETACH` and `TEMP` view/trigger replay, `sqlite3_prepare`/`bind`/`step` and `sqlite3_get_autocommit` C-API emulation, named `-db` multi-connection routing without live-DB force-delete clobbering, per-connection `changes()`/`total_changes()` and `last_insert_rowid()` tracking, raw-protocol `NULL` vs. `""` framing, quote-aware variable binding, and WAL-inclusive trial-check backups (#5667, #5743, #5748, #5793, #5885, #5949, #5951, #6098, #6103, #6214, #6237, #6268, #6269, #6282, #6316, #6318, #6319, #6320, #6339, #6345, #6364, #6429, #6433, #6434, #6453, #6472, #6483, #6486, #6503, #6533, #6535, #6540, #6571, #6577, #6611, #6614, #6622, #6629, #6633, #6648, #6659, #6662, #6783)

### Bindings & Web Demo

- **Nocturnal Glass-Box SQL:1999 origin-proof console (`web-demo` & WASM)** — redesigned browser SQL console backed by new `vibesql-wasm-bindings` `Database.run()` multi-statement execution and `Database.explain()` native EQP, physical operator tree, and VDBE bytecode inspection (#6918)
- **Python bindings (`vibesql-python-bindings`)** — bind parameters per `execute()` call instead of caching substituted SQL, remove dead `__init__.py`, and expose `vibesql.__version__` directly from `CARGO_PKG_VERSION` (#6361, #6411, #6417)
- **Localization (`vibesql-l10n`)** — embed `.ftl` translation resources at compile time in debug builds as well as release builds (#6619)
- **Web demo & TypeScript workspace maintenance** — update Monaco Editor 0.56 export specifiers, pin TypeScript 6.x for ESLint compatibility, adopt ESLint flat config in `@vibesql/drizzle`, and remove orphaned `packages/vibesql-client` (#6390, #6396, #6397, #6527, #6691, #6692, #6722, #6723)

### Infrastructure & Release Engineering

- **Prebuilt Linux release binaries & pinned workspace MSRV (`1.95`)** — `release-binaries.yml` builds, smoke-tests, and checksums `vibesql` and `vibesql-server` natively for `x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu` (`GLIBC_2.35` floor), verifies `rust-version = "1.95"`, attaches archives and `SHA256SUMS` to a draft GitHub Release gated on operator publish, and wires CLI `--version` / REPL banner to `CARGO_PKG_VERSION` (#6776, #6898, #6911)
- **crates.io OIDC Trusted Publishing & release pipeline hardening** — migrate `release-crates.yml` from static tokens to short-lived OIDC tokens via `rust-lang/crates-io-auth-action` in the protected `crates` environment with idempotent per-crate existence checks, resurrect `vibesql-cli` crates.io publishing, enable `skip-existing: true` and `macos-15` wheel runners on `release-pypi.yml`, update repository metadata to `2AMLogic/vibesql`, and bind `.repo/release-policy.md` seams (#5640, #5641, #5642, #5654, #6358, #6857, #6858, #6859, #6867, #6886)
- **CI throughput, coverage & formatting gates** — split unit and integration test jobs, add a dedicated root-package integration job, run WASM builds + `web-demo` lint/build/test and pnpm `packages` checks on PRs, enforce nightly `rustfmt` via `fmt-check`, allowlist `loom-fleet-dispatch[bot]` in contributor labeling, and restrict Rust cache saves to `main` (#6148, #6393, #6403, #6428, #6449, #6494, #6498, #6730, #6740, #6751, #6887)
- **Codebase & architecture hygiene** — prune dead/unwired scaffolding across `vibesql-executor`, `vibesql-storage`, `vibesql-catalog`, and `vibesql-server` (dead CoW transaction change buffer, unwired scheduler/UDF/aggregate-pushdown/late-materialization/`parallel_sink`/`CacheManager` stubs), extract `executor/pragma.rs`, and add crate READMEs (#6357, #6442, #6471, #6473, #6500, #6513, #6519, #6523, #6525, #6539, #6545, #6549, #6552, #6605, #6620, #6625, #6671, #6674, #6683, #6687, #6705, #6712, #6784)
- **Security advisories & dependency upgrades** — drop `rsa` via `aws-lc-rs` `reqsign` patch and resolve RustSec and Dependabot npm advisories across workspace crates and `web-demo` (#6816, #6818, #6827, #6828, #6830, #6833, #6926); upgrade `openraft` 0.9 → 0.10 (#6902), `pyo3` 0.29 → 0.30 (#6866), `rusqlite` 0.40 → 0.43 (#6844, #6860, #6876), `rustyline` 18 → 19 (#6865), `opendal` 0.57 → 0.59 (#6068, #6082, #6198, #6335, #6702), `rstar` 0.13 → 0.14 (#6863), `sysinfo` 0.39 → 0.40 (#6864, #6885), and `lru` 0.18 → 0.19 (#6862); update Loom 0.20, worktree/hook guards, Repo Skills, and Squad tooling (#5777, #6130, #6466, #6810, #6895, #6925, #6927, #6937)

---

## [0.2.0] - 2026-06-15

This release introduces a **Raft-based replication track** (new `vibesql-consensus` crate) and turns on the **MVCC visibility + on-demand GC** subsystem end-to-end. 369 commits since v0.1.4 also push SQLite compatibility forward — full SQLITE_MAX_TRIGGER_DEPTH (1000) trigger semantics, window-function correctness, ALTER TABLE RENAME COLUMN with trigger-body rewrite — and bring EXPLAIN QUERY PLAN output much closer to sqlite3 parity.

### Replication & Consensus

A new `vibesql-consensus` workspace crate built on `openraft` introduces single-group whole-database replication. The MVCC state machine applies committed transactions from the Raft log; HTTP and prepared-statement writes can now be routed through consensus.

- **Durable Raft log + vote persistence** (#5357)
- **In-process channel network + multi-node test cluster** (#5364)
- **TCP transport + cluster config + `make test-cluster`** (#5368)
- **Network snapshot transfer + durable snapshots + purge safety** (#5369, #5374)
- **MVCC state machine — apply committed txns from the Raft log** (#5378, #5384)
- **Freeze nondeterministic SQL at propose time** (#5377, #5382)
- **Freeze volatile DEFAULTs + validate replicated trigger bodies** (#5396)
- **Linearizable leader reads + stale-leader fencing** (#5387)
- **Bounded-staleness follower reads + read-your-writes tokens** (#5390)
- **Reject residual TIME→TIMESTAMP casts over non-target operands** (#5398, #5405)
- **Boot TCP test clusters on pre-bound ephemeral listeners** (#5507, #5514)

### Replicated server surface

The server now exposes the consensus surface across its HTTP and PostgreSQL-wire endpoints.

- **Replicated operational surface** — prepared-stmt writes, /health role, HTTP gating (#5411)
- **Interactive transactions (BEGIN…COMMIT) in replicated sessions** (#5402)
- **Mid-transaction RYW + savepoints in replicated sessions** (#5413)
- **Route HTTP `/api/query` + CRUD-create writes through consensus** (#5423)
- **Route HTTP CRUD by-id endpoints through consensus** (#5441)
- **Route HTTP GraphQL queries + mutations through consensus** (#5447)
- **Route HTTP blob storage writes through consensus** (#5457)
- **Buffer prepared EXECUTE inside a replicated transaction** (#5430)
- **Route replicated sessions' writes through MvccRaftNode** (#5395)
- **Feed HTTP SSE subscriptions from applied consensus entries** (#5452)
- **Coalesce apply-path change events for replicated subscriptions** (#5456, #5467)
- **Names-only replicated Describe to avoid materializing rows** (#5503)
- **Prune replicated subscription re-queries by changed PK** (#5496)
- **Resolve real column names in replicated SELECT results** (#5428)

### MVCC

VibeSQL's MVCC subsystem now covers the read path end-to-end, with on-demand garbage collection wired to `VACUUM`.

- **Stamp xmin/xmax on INSERT/UPDATE/DELETE behind `mvcc_enabled`** (#5193)
- **TxnSnapshot + Row::visible_to predicate (Phase 1b)** (#5184)
- **Add xmin/xmax to Row + bump vbsql to v7 (Phase 1a)** (#5142)
- **Phase 1d read-path visible_to filtering + FK deferred-replay coordination** (#5209)
- **Extend visible_to to index scans, PK lookup, UNIQUE scans** (#5204, #5222)
- **Widen snapshots for autocommit + in-txn self-write visibility** (#5223)
- **On-demand `vacuum_mvcc` for old-version garbage collection** (#5224)
- **Thread visibility filter through DML read sites** (#5205, #5225)
- **Enable SIMD/columnar fast paths under `mvcc_enabled`** (#5227)
- **Parse `VACUUM` / `VACUUM INTO` and map execution to MVCC GC** (#5226)

### SQL Compatibility

#### Triggers

Trigger semantics got a heavy pass to align with sqlite3 3.51.

- **Honor `sqlite3_limit(SQLITE_LIMIT_TRIGGER_DEPTH)` at runtime** (#5605)
- **Reach SQLite's full SQLITE_MAX_TRIGGER_DEPTH (1000) via on-demand stack growth** (#5610)
- **Raise recursion depth cap 16 → 700 toward SQLite** (#5533)
- **Honor `PRAGMA recursive_triggers = off`** (#5550)
- **Schema-aware trigger firing for temp vs. main triggers** (#5592)
- **Parse `CREATE TEMP/TEMPORARY TRIGGER` + schema-qualified names** (#5532)
- **Parse `CREATE TRIGGER`: `IF NOT EXISTS`, reject `FOR EACH STATEMENT`, surface body syntax errors** (#5495)
- **Reject `CREATE TRIGGER` with bound parameter in body / `WHEN`** (#5499)
- **Accept unparenthesized `UPDATE OF` column list** (#5580)
- **Accept subquery in trigger `WHEN` clause** (#5586)
- **Support `RAISE()` in trigger bodies** (#5415)
- **Reject `RAISE()` outside trigger programs at parse time** (#5424)
- **Resolve `NEW`/`OLD` in trigger `WHEN`-clause subqueries** (#5585, #5593)
- **Resolve `NEW.rowid` / `OLD.rowid` (oid / _rowid_) in trigger bodies** (#5519)
- **Live columnar values for BEFORE/AFTER UPDATE triggers** (#5543, #5546)
- **Live `count(*)` for combined BEFORE+AFTER DELETE triggers** (#5542)
- **Interleave BEFORE/AFTER row triggers per-row in multi-row DML** (#5504)
- **Cascade-drop triggers ON a dropped table (temp lifecycle)** (#5597)
- **Cascade-drop INSTEAD OF triggers when their view is dropped** (#5604)
- **List temp views + temp triggers in `sqlite_temp_master`** (#5582)
- **Transactional DDL rollback + `DROP TRIGGER IF EXISTS`** (#5506)
- **`UPDATE OR REPLACE/IGNORE` conflict resolution + DELETE triggers on WITHOUT ROWID** (#5522)
- **Fire child UPDATE triggers on `ON DELETE SET NULL`/`SET DEFAULT` cascades** (#5518)
- **Statement-end orphan FK check after cascade-fired `RAISE(IGNORE)`** (#5498)
- **Auto-commit statement atomicity for cascade / `RAISE(ABORT)` and multi-row DML** (#5473)
- **`OLD/NEW` in `INSERT…SELECT` trigger bodies + trigger\*.test triage** (#5493)
- **Rewrite trigger table refs + verbatim SQL on `ALTER TABLE RENAME`** (#5510)

#### Window Functions

- **Match SQLite last-pass row order and sort `GROUP BY` output by key** (#5311)
- **Propagate `PARTITION BY` evaluation errors instead of NULL-keying** (#5305)
- **Honor `NULLS FIRST/LAST` and collation in sort and RANGE frames** (#5297)
- **Resolve aggregate args of embedded window functions via hidden columns** (#5280)
- **Evaluate window functions mixed with aggregates in one `SELECT`** (#5265)
- **Window IN-subqueries and ordinal `ORDER BY` through wildcards** (#5256)
- **window1.test residuals — nested scope binding, UNION-arm misuse, text coercion** (#5273)
- **WHERE push-down into window subqueries + covering-index window-sort EQP** (#5349)
- **Pre-compute aggregates in `OVER (PARTITION BY/ORDER BY/frame)`** (#5127)
- **Reject non-window aggregates in `ORDER BY` of window queries** (#5094, #5119)
- **Detect window-function misuse in positional `GROUP BY`** (#5111)
- **`COUNT()`/`COUNT(*)` over post-aggregate frames now counts all frame rows** (#5089)
- **Preserve REAL type in `sum()` over float inputs**
- **`GROUP_CONCAT` dispatch and `RANGE ORDER BY` validation** (#5058)
- **Thread `case_sensitive_like` PRAGMA through all filter paths**
- **Recurse through all expression variants for window detection** (#5095, #5121)

#### ALTER TABLE

- **`ALTER TABLE RENAME COLUMN` with trigger-body column rewrite** (#5602)
- **Abort `RENAME COLUMN` on ambiguous trigger-body column ref** (#5607)
- **Edit verbatim `sqlite_master.sql` in place for `DROP COLUMN` / `RENAME TO`** (#5635)
- **Sync catalog schema on ALTER + edit verbatim SQL in place** (#5633)
- **Match sqlite3 wording for `ALTER TABLE RENAME TO` collision** (#5560)

#### Foreign Keys

- **Partial-index awareness unblocks fkey1-6.0/6.1/6.2** (#5213)
- **Wire `sqlite3_db_status DBSTATUS_DEFERRED_FKS` bridge** (#5211)
- **Persist DEFERRABLE clause and skip auto-save inside txn** (#5185)
- **Self-ref multi-row INSERT + tcl-shim multi-table parse** (#5180)
- **Collation-aware comparison in CASCADE/SET NULL/SET DEFAULT helpers** (#5176)
- **Self-FK + deferral introspection (Phase C3 of #5085)** (#5141)
- **Deferred FK violation queue + COMMIT-time enforcement (Phase C2 of #5085)** (#5133)
- **Catalog metadata + `PRAGMA defer_foreign_keys` (Phase C1 of #5085)** (#5124)
- **Emit "foreign key mismatch" error class for invalid FK targets** (#5120)
- **Fire child row triggers on FK ON DELETE/UPDATE CASCADE** (#5463)

#### Parser

- **Parse `VACUUM` / `VACUUM INTO`** (#5226)
- **Support `WITH` clause before `VALUES` statement** (#5358)
- **Support `date()` and `time()` as scalar function calls** (#5316)
- **Accept `TEMP/TEMPORARY` modifier on `CREATE TRIGGER`** (#5229)
- **Support partial-index `WHERE` clauses in `CREATE INDEX`** (#5109)
- **Support `RESTRICT`, post-constraint `DEFAULT`, empty statements** (#5088)

### EXPLAIN QUERY PLAN

EQP output moved much closer to sqlite3 parity this cycle.

- **Expand views / subqueries in EQP output (windowpushd)** (#5354)
- **Flatten plain views in EQP output** (#5360)
- **Render blocked view bodies as CO-ROUTINE blocks in EQP** (#5366)
- **Emit temp B-tree annotations for GROUP BY/DISTINCT/compound** (#5370)
- **Ordering-index scan lines + compound `ORDER BY` shape** (#5372)
- **Suppress `ORDER BY` temp B-tree for rowid-alias natural-order scans** (#5380)
- **Emit EQP window-sort entries for `OVER`-clause sorting passes** (#5244)
- **Suppress statement `ORDER BY` temp-B-tree entry when covered by first window sort key** (#5249)
- **Restrict window-sort index suppression to the innermost pass** (#5250)

### Storage & Indexes

- **Schema-aware index manager — same-named indexes coexist across schemas** (#5540, #5555)
- **Schema-aware spatial indexes — same-name cross-schema coexistence** (#5558, #5576)
- **Schema-aware indexes + `sqlite_temp_master`** (#5513, #5539)
- **HNSW threshold-triggered graph compaction to restore recall** (#5461)
- **Vector index per-row maintenance — keep IVFFlat/HNSW in sync on non-compacting INSERT/UPDATE/DELETE** (#5453)
- **Rebuild IVFFlat/HNSW vector indexes on table compaction** (#5449)
- **Make full-tree index rebuild reversible mid-transaction** (#5443)
- **Undo disk-backed (spilled) index mutations on ROLLBACK** (#5433)
- **Scope spilled-index undo to statement savepoint (RAISE(ABORT))** (#5458)
- **Copy-on-write Operations snapshot for txn rollback** (#5426)
- **Preserve original index-name case in SQL dump** (#5579, #5590)
- **Quote identifiers in SQL-dump index DDL round-trip** (#5567)
- **Index-ordered scans wrong after mid-statement tombstone delete** (#5524, #5530)
- **Repopulate catalog index metadata on binary load** (#5220)
- **Preserve original-case identifier echo across dump/reload** (#5618, #5621)
- **Persist `CREATE TRIGGER` in SQL-dump format** (#5086)

### Planner & Optimizer

- **Select partial indexes via structural predicate implication** (#5331)
- **Preserve NULL semantics in scalar-comparison decorrelation** (#5281)
- **Implicit-outer-aggregate-collapse + correlated window subquery** (#5134)
- **Scope-aware outer-aggregate-collapse for nested FROM subqueries** (#5139)

### Performance

- **Add HNSW recall@k benchmark to the suite for regression tracking** (#5476)
- **Add explicit SIMD intrinsics for filtered `SUM` on f64** (#5042)
- **Incremental columnar maintenance for INSERT/UPDATE** (#5043)
- **Extend vectorized execution to LEFT/RIGHT JOINs and `ORDER BY`** (#5039)
- **Early bail-out checks in columnar JOIN dispatch** (#5051)

### Web Demo

- **Surface HNSW recall@k on the trends dashboard** (#5481)
- **Restore expectedRows/expectedCount payloads for example validation** (#5259)
- **Restore sqllogictest SQL payloads** (#5257)
- **Pin web-demo as standalone pnpm workspace and resync lockfile** (#5252)

### Infrastructure

- **New `vibesql-consensus` workspace crate** — published to crates.io alongside the rest of the workspace.
- **Consolidate `rusqlite` under `[workspace.dependencies]`** (#5171, follow-up clean-up #5237)
- **Migrate pnpm overrides to `pnpm-workspace.yaml`** (#5169)
- **Loom 0.10.0 installation** (#5168)
- **Add VibeSQL-specific `/loom:release` skill** — interactive release flow with awareness of the four version-bearing files and the dual crates.io / PyPI tag-triggered workflows.
- **Add `scripts/version.sh` for version sync + release tagging** (#5356)
- **`pyo3` 0.28 → 0.29** (#5379), **`arrow` 58.1 → 59.0** (#5242), **`rusqlite` 0.39 → 0.40** (#5163), **`rstar` 0.12 → 0.13** (#5162)
- **Routine dependabot grouped bumps** across web-demo, benchmarks, and root.

---

## [0.1.4] - 2026-01-18

This release focuses on **SQLite compatibility** and **morsel-driven parallel execution**. With 878 commits since v0.1.3, highlights include 100% TCL test pass rate on Priority 1 tests, memory-bounded operators with spill-to-disk, UPDATE FROM syntax, and CHECK constraint enforcement.

### Performance

#### Phase 10: Morsel-Driven Parallel Execution

- **Morsel-driven dispatcher** - Work-stealing parallel dispatcher with adaptive morsel sizing (#4160)
- **Parallel GROUP BY** - Morsel-driven work-stealing for GROUP BY operations (#4166)
- **Parallel hash join** - Morsel-driven build and probe phases (#4169, #4146)
- **Parallel sort** - Morsel-driven parallel sort with work-stealing (#4172)
- **Parallel nested loop joins** - Morsel-driven parallelism for nested loop joins (#4276, #4280)
- **Adaptive morsel sizing** - Query-characteristic-based morsel size adaptation (#4170)
- **Per-operation morsel sizes** - Tuned morsel sizes per operation type (#4291)
- **Tree-based parallel merge** - Efficient parallel merge for hash table build (#4279)

#### Memory-Bounded Operators

- **External sort** - Spill-to-disk sorting for datasets larger than memory (#4190)
- **Memory-bounded aggregation** - Graceful degradation under memory pressure (#4190)
- **Memory-bounded join** - Hash join with configurable memory limits (#4190)

#### Query Execution

- **Native columnar by default** - Enable native-columnar execution by default (#4204)
- **Columnar HAVING** - HAVING clause support for columnar GROUP BY execution (#4183, #4185)
- **Parallel columnar filter** - Parallel filter mask creation for columnar execution (#4210, #4248)
- **CTE filter-while-copy** - Filter optimization for CTE scans (#4207)
- **Bloom filter pre-filtering** - Scan-time pre-filtering for multi-way joins (#4372)
- **Cost-based INL decision** - Cost-based index nested loop decision for semi-joins (#4354, #4361)
- **Column pruning integration** - Integrate column pruning into aggregation execution (#4377, #4383)
- **Batch insert optimization** - Use batch insert for INSERT...SELECT bulk transfer
- **Early short-circuit** - Early termination for constant FALSE WHERE clauses

### Added

#### SQLite Compatibility

- **TCL test suite** - 100% pass rate on Priority 1 tests (select, where, join, aggregate, etc.)
- **UPDATE FROM** - Multi-table UPDATE syntax (SQLite extension) (#4969)
- **DELETE with ORDER BY LIMIT** - SQLite extension for ordered deletion (#4973)
- **CHECK constraint enforcement** - Runtime validation of CHECK constraints (#4967)
- **Row value comparisons** - Tuple comparison expressions (#4968)
- **DEFERRABLE constraints** - Foreign key deferral support (#4988)
- **ON CONFLICT DO NOTHING/UPDATE** - Upsert clause support (#4888)
- **RTRIM collation** - Collation that ignores trailing spaces (#4962)
- **json() function** - JSON validation and minification (#4932)
- **VALUES as view source** - VALUES clause in CREATE VIEW (#4800)
- **IN table_name syntax** - `column IN table_name` shorthand (#4885)
- **JSON extraction operators** - `->` and `->>` operators for JSON access
- **Multiple datetime modifiers** - Chain modifiers in DATETIME function (#4965)
- **SQLite multi-word type aliases** - Accept type names like `UNSIGNED BIG INT` (#4936)
- **Parenthesized join aliases** - Alias support for parenthesized join expressions

#### SQL Features

- **Recursive CTE support** - WITH RECURSIVE for hierarchical queries (#4480, #4481)
- **CREATE ASSERTION** - SQL:1999 F671/F672 runtime enforcement (#4238)
- **Aggregate ORDER BY** - ORDER BY clause support in aggregate functions (#4590)
- **Session-scoped temp tables** - Isolated temporary tables per session (#4797)
- **Temp schema resolution** - Qualified table references for temp schema (#4976)
- **Expression indexes** - Indexes on computed expressions (#4768, #4975)
- **Column-level collation** - COLLATE clause on column definitions (#4570)
- **COLLATE NOCASE** - Case-insensitive comparisons and BETWEEN
- **GROUPS frame unit** - Window function GROUPS frame support
- **Window function validation** - Validate argument counts and OVER clause requirement (#4978, #4979, #4982)
- **ROWID pseudo-column** - INTEGER PRIMARY KEY aliasing (#4562)

#### CLI Improvements

- **Dot-command support** - SQLite-style `.tables`, `.schema`, `.help` commands (#4197, #4203)
- **Positional database argument** - `vibesql mydb.vbsql` syntax (#4201)
- **Auto-detection** - Automatic database file format detection
- **Raw output format** - TCL test compatibility mode (#4222)

#### Developer Experience

- **SQL pretty-printer** - AST node pretty-printing (#4195)
- **Improved sqlite_master** - Better SQL column for views and triggers (#4189)
- **Concurrent read queries** - SharedDatabase for parallel read execution (#4306)
- **TCL test infrastructure** - Native TCL execution with skip list management
- **Benchmark improvements** - CLI-based TPC-H, MySQL dialect support, Docker auto-start

### Fixed

#### Query Correctness (488 bug fixes)

- **NATURAL/USING JOIN fixes** - Correct column ordering and COALESCE semantics for RIGHT/FULL JOIN (#4791, #4792, #4801, #4811, #4897)
- **Window function fixes** - Result ordering, context validation, argument count validation (#4987, #4989)
- **Type affinity handling** - SQLite-compatible coercion in UPDATE, IN expressions, comparisons (#4822, #4889)
- **LIKE/GLOB improvements** - Unicode support, escape character handling, multi-byte characters (#4809, #4830, #4832, #4884)
- **Aggregate fixes** - MIN/MAX return NULL for all-NULL values, detect misuse in scalar subqueries (#4823, #4864)
- **Trigger fixes** - Fire DELETE triggers during REPLACE INTO, default to ROW granularity (#4796, #4898)
- **Operator precedence** - Correct `||` precedence to match SQLite (#4963)
- **Generated columns** - Recompute on UPDATE (#4961)
- **WITHOUT ROWID** - Enforce table constraints (#4970)
- **Integer display** - Show large integers as exact values, not scientific notation (#4895)
- **NaN handling** - Convert NaN arithmetic results to NULL (#4820)
- **Rowid preservation** - Preserve row_id in index scan WHERE clauses (#4964)

#### Join & Subquery Fixes

- **Chained NATURAL JOIN** - Deduplicate joined columns in SELECT * (#4902)
- **N-way COALESCE** - Proper COALESCE chain for chained NATURAL FULL JOINs (#4903, #4904)
- **USING column resolution** - Deterministic column selection and ordering (#4842, #4856)
- **Predicate pushdown** - Prevent pushdown for unqualified columns in outer joins (#4919)
- **Subquery validation** - Validate ON clause subqueries for right-table references (#4812)
- **IN→EXISTS rewrite** - Qualify unqualified column refs in rewrite (#4894)

#### Parser & Evaluation

- **Parenthesized subqueries** - Handle in IN expressions
- **ORDER BY term limit** - Enforce maximum ORDER BY terms (#4933)
- **ESCAPE validation** - Reject empty and multi-character ESCAPE strings (#4935)
- **Set operation errors** - Propagate column count mismatch for INTERSECT/EXCEPT (#4931)
- **CASE WHEN truthiness** - Non-zero numbers as truthy (#4833)
- **Unary minus on strings** - SQLite compatibility (#4825)
- **Printf format specifiers** - Correct flags, width, and 32-bit representation (#4835, #4937, #4960)

### Changed

- **Default to native columnar** - Enable native-columnar execution by default for analytical workloads
- **Schema naming** - Use 'main' schema instead of 'public' for SQLite compatibility (#4623)
- **Case-sensitive tables** - SQL:1999 compliant table identifier handling (#4396, #4403)
- **Removed 25+ unused dependencies** - Dependency cleanup across 6 crates (#4860)

### Infrastructure

- **Cloudflare Pages deployment** - Replace GitHub Pages with Cloudflare Pages
- **TCL test CI integration** - Automated TCL test suite in CI (#4226)
- **macOS CI update** - Update from deprecated macos-13 to macos-15
- **vibesql-bench-common** - Shared benchmark infrastructure crate (#4398)

---

## [0.1.3] - 2025-12-08

This release focuses on **Phase 9 performance optimization** and **cross-connection subscription enhancements**. With over 500 merged PRs since v0.1.2, highlights include O(1) row deletion, skip-scan optimization, Bloom filter joins, selective column updates for subscriptions, and comprehensive observability metrics.

### Performance

#### Phase 9b Core Optimizations

- **Deletion bitmap** - O(1) row deletion via bitmap-tracked slots (#3789)
- **SimpleFastPath column caching** - Cache column names for prepared statements (#3788)
- **Streaming range scan** - Iterator-based range scans avoiding full materialization (#3793)
- **Single-row PK DELETE fast path** - Optimized deletion for single-row primary key lookups (#3801)
- **Skip unaffected indexes** - Skip updating user-defined indexes when UPDATE doesn't touch indexed columns (#3800)
- **Covering index scan** - Return results directly from indexes without table lookup (#3804)

#### Query Execution

- **Skip-scan optimization** - Non-prefix index usage for range queries (#4081, #4088, #4089)
- **Bloom filter joins** - Build-side Bloom filters for hash join optimization (#4079)
- **ONEPASS UPDATE** - Single-pass optimization for single-row UPDATE operations (#4080)
- **Streaming range SELECT** - Pre-allocation for streaming range queries (#4073)
- **Lazy FromResult materialization** - Deferred row cloning in query results (#4068)
- **DISTINCT containment check** - Avoid cloning when checking DISTINCT containment (#4070)
- **Streaming aggregation** - Fast path for SUM range queries (#3818)
- **Early projection** - Project columns early in PK range scans (#3814)
- **Range scan row cloning** - Reduce cloning overhead in range scan fast path (#3848)
- **Column-to-column predicates** - Support column comparisons in columnar filtering (#4048)
- **Columnar deduplication** - DISTINCT queries in columnar join path (#3787)
- **LIMIT/OFFSET in columnar** - Support LIMIT/OFFSET in columnar join path (#3782)
- **Column resolution caching** - 34% faster Sysbench point lookups (#3593)

#### Optimizer Improvements

- **Semi-join filter pushdown** - Early semi-join filter pushdown for aggregate IN subqueries (#3685)
- **Composite key selectivity** - Fix composite key selectivity estimation (#3680)
- **IN subquery conversion** - Convert IN subqueries with GROUP BY/HAVING to semi-joins (#3666)
- **Case-insensitive column lookup** - Optimize column_index_cache for case-insensitive lookups (#3726)

#### Storage Engine

- **SmallVec for Row.values** - Reduce heap allocations for rows with ≤8 columns (#3954)
- **String interning** - Intern low-cardinality string columns (#3973)
- **Arc\<str\> for strings** - Use Arc\<str\> for Varchar/Character values (#3904)
- **Batch index updates** - Batch optimize B+tree and spatial index operations (#3877, #3882, #3888, #3896, #3916)
- **DELETE hot path** - Direct delete_by_pk_fast avoiding double-cloning (#3860)
- **Lazy row ID adjustment** - O(1) single-row deletes (#3725)
- **Index point lookup** - Reduce allocation overhead in index point lookups (#3701)
- **Skip trigger overhead** - Skip trigger overhead when no triggers defined (#3704)
- **LIMIT-aware range scan** - Early termination for LIMIT queries (#3699)
- **Batch DELETE** - Batch index updates for DELETE operations (#3693)
- **Incremental index adjustment** - Incremental adjustment for DELETE operations (#3416)

#### Index Optimizations

- **O(n²) index creation fix** - Fix O(n²) index creation scalability issue (#3679)
- **Hash join row combination** - Optimize row combination in hash joins (#3677)
- **Plan caching** - SimpleFastPath plan caching for prepared statements (#3676)

#### Data Loading

- **TPC data loading** - Optimize TPC data loading for large scale factors (#3640)
- **Fix O(n²) batch insert** - Fix O(n²) data loading in batch insert (#3671)

### Added

#### Cross-Connection Subscriptions

- **Real-time notifications** - Notify subscribers across connections when data changes (#3825)
- **Delta updates** - Send only changed rows for cross-connection notifications (#3834)
- **Async select optimization** - Use async select for efficient notification dispatch (#3832)
- **Selective column updates** - Send only changed columns in subscription updates (#3843, #3854)
- **Partial event type** - New SSE event type for selective column updates (#3952)
- **PartialRowUpdate messages** - Wire protocol support for selective updates (#3930)
- **Per-subscription config** - Configure selective update thresholds per subscription (#3996)
- **PK-based delta computation** - Use primary key columns for efficient delta detection (#3895)
- **Subscription filtering** - Add filtering expressions to subscriptions (#3846)
- **Protocol extensions** - Add Ack, Pause, Resume subscription protocol messages (#3837)
- **PK detection** - Detect primary key columns for selective subscription updates (#3861)

#### Observability & Metrics

- **Subscription metrics** - Active subscriptions gauge metric (#4015)
- **Bytes saved counter** - Track bytes saved by selective updates (#4017)
- **Eligibility breakdown** - Metrics for selective update eligibility reasons (#4009)
- **Partial update efficiency** - Metrics for partial vs full update ratio (#3951, #3893)
- **Selective-eligible gauge** - Track subscriptions eligible for selective updates (#3922)
- **HTTP efficiency endpoint** - `/stats/subscriptions/efficiency` endpoint (#3986)
- **Observability documentation** - Comprehensive metrics documentation (#4003)

#### Server Configuration

- **Environment variable overrides** - Configure server via environment variables (#4020)
- **API key env vars** - Set API keys via `VIBESQL_API_KEY` (#4027)
- **HTTP auth env vars** - Configure HTTP auth via environment (#4024)
- **Selective update thresholds** - Make column update thresholds configurable (#3969)

#### Developer Experience

- **VIBESQL_DEBUG flag** - Umbrella flag for enabling all debug output (#4056)
- **JSON debug output** - Structured JSON format for debug output (#4057)
- **Profiling decision tree** - Documentation for choosing profiling tools (#4058)
- **Skip-scan in EXPLAIN** - Show skip-scan plans in EXPLAIN output (#4087)
- **CPU profiling guide** - Guide for using samply profiler
- **DELETE hot path profiling** - Profiling instrumentation for DELETE operations (#3873)
- **Range scan profiling** - Add range scan profiling instrumentation (#3830)

#### SQL Compatibility

- **CREATE TABLE IF NOT EXISTS** - Standard SQL syntax support (#3820)
- **PostgreSQL type conversion** - Expanded type conversion coverage (#3897)
- **Window functions in CASE** - Support window functions in CASE and IS NULL expressions (#3813)

#### Internationalization

- **19 language translations** - Complete translations for web demo:
  - Arabic (ar) (#3760)
  - Dutch (nl) (#3759)
  - Hindi (hi) (#3757)
  - Indonesian (id) (#3769)
  - Italian (it) (#3756)
  - Polish (pl) (#3758)
  - Russian (ru) (#3755)
  - Swedish (sv) (#3772)
  - Thai (th) (#3771)
  - Turkish (tr) (#3762)
  - Ukrainian (uk) (#3768)
  - Vietnamese (vi) (#3770)
- **Locale switching** - Runtime locale switching for web demo (#3819)
- **Conformance page i18n** - Locale support for conformance page

#### TypeScript Client

- **Subscription events** - Emit subscription events from Connection class (#3881)
- **PartialData parser** - Parse SubscriptionPartialData (0xF7) messages (#3870, #3886)
- **Type narrowing fix** - Resolve TypeScript type narrowing in Connection.query() (#3878)

### Changed

- **DML cost estimation** - Use statistics-based cost estimates for DML optimization (#3968, #3974)
- **Row size WAL cost** - Consider row size in WAL write cost estimation (#3976)
- **Statistics fallback** - Prefer actual avg_row_bytes over schema estimates (#4018)
- **Switched to samply** - Replace flamegraph with samply (no sudo required)
- **Separate benchmark features** - Separate benchmark comparison features to avoid DuckDB overhead (#3594)

### Fixed

#### Benchmark Integrity

- **Remove SQL bypasses** - Remove fast-path SQL bypasses from TPC-C benchmark (#4046)
- **Sysbench SQL** - Replace direct API bypass with SQL in sysbench update_index (#4047)
- **DELETE timing** - Fix sysbench DELETE benchmark to measure actual DELETE time (#4037)
- **TPC-DS deduplication** - Deduplicate TPC-DS benchmark results by averaging iterations (#3817)

#### Query Correctness

- **Columnar cache invalidation** - Add columnar cache invalidation for ALTER TABLE, INSERT, TRUNCATE (#3931, #3941, #3946, #3989)
- **Missing columnar invalidation** - Fix missing columnar cache invalidation in REPLACE path (#3890)
- **Ambiguous column resolution** - Resolve ambiguous columns to leftmost table in LEFT JOINs (#3783)
- **Constant folding** - Add constant folding before predicate extraction in columnar join (#3775)
- **Semi-join equijoin extraction** - Extract equijoin predicates for comma-separated tables in semi-join (#3744)
- **Multi-column LEFT JOIN** - Add multi-column LEFT OUTER JOIN support (#3723)
- **Multi-column hash join** - Add multi-column hash join for WHERE clause conditions (#3670)
- **Table name normalization** - Normalize table names to lowercase for case-insensitive lookups (#3661)
- **Predicate pushdown validation** - Validate predicate pushdown in covering index scan (#3811)
- **Window functions in aggregates** - Apply window functions to aggregate queries for AVG(SUM(...)) patterns (#3706)

#### Storage & Indexes

- **Deleted row filtering** - SELECT queries filter deleted rows from deletion bitmap (#3791)
- **Index rebuild after compaction** - Rebuild user-defined indexes after table compaction (#3808)
- **Index rebuild after load** - Rebuild indexes after loading data from binary format (#3607)

#### Server

- **Connection closure** - Fix connection closure after ~150-190 queries (#3669)
- **Cross-connection reliability** - Improve cross-connection subscription notification reliability (#3867)
- **Axum compatibility** - Update axum route parameter syntax for v0.7 compatibility (#3853)
- **HTTP SSE port overflow** - Fix HTTP SSE tests port overflow on high TCP ports (#3836)

#### TPC Benchmark Alignment

- **TPC-DS Q69** - Implement official TPC-DS Q69 query per specification (#3729)
- **TPC-DS Q69 cartesian** - Remove cartesian product bug from Q69 query (#3717)
- **DuckDB TPC-H compat** - Fix DuckDB compatibility for TPC-H Q7-Q9 (#3686)
- **TPC-DS data generation** - Align TPC-DS data generation with DuckDB for consistent validation (#3652)
- **Warehouse loader RNG** - Align warehouse loader RNG parameters with DuckDB (#3796)
- **TPC-DS RNG patterns** - Align RNG patterns in VibeSQL loaders with DuckDB (#3792)

#### CLI

- **Table output** - Show actual column names and values in table output (#3812)

### Documentation

- **TPC-H Q4 analysis** - Root cause analysis for Q4 performance gap (#4043)
- **Anti-gaming warnings** - Add benchmark integrity warnings (#4044, #4045, #4049)
- **Selective update docs** - Document configuration options (#4007)
- **Metrics documentation** - Document all observability metrics (#4003, #4022, #4025)
- **Cloudflare CDN setup** - Add Cloudflare CDN setup guide for Brotli compression

---

## [0.1.2] - 2024-12-04

### Added

#### Vector Search
- **Distance operators** - `<->` (L2/Euclidean), `<#>` (inner product), `<=>` (cosine)
- **Distance functions** - `l2_distance()`, `inner_product()`, `cosine_distance()`, `cosine_similarity()`
- **IVFFlat index** - Inverted file index for approximate nearest neighbor search
- **HNSW index** - Hierarchical Navigable Small World graph for high-performance ANN

#### HTTP Server & API
- **REST API** - Auto-generated CRUD endpoints for all tables
- **GraphQL endpoint** - Full query support with schema introspection
- **Relationship resolution** - Nested queries following foreign key relationships
- **Authentication** - API key and token-based HTTP authentication
- **SSE subscriptions** - Real-time data streaming with Server-Sent Events
- **Delta updates** - Efficient change notifications for subscriptions
- **Backpressure handling** - Configurable channel buffers and rate limiting
- **Subscription limits** - Per-connection and global quotas
- **Retry with exponential backoff** - Automatic recovery from transient errors
- **Pagination** - `limit` and `offset` query parameters

#### Blob Storage
- **SQL integration** - `vibesql_storage` system table for blob metadata
- **HTTP endpoints** - Upload and download blobs via REST API
- **OpenDAL integration** - Cloud storage backends (S3, GCS, Azure, local filesystem)
- **TypeScript SDK** - Storage methods in `@vibesql/client`

#### SDK & Tooling
- **Drizzle ORM adapter** - `@vibesql/drizzle` package using sqlite-proxy driver
- **TypeScript codegen** - `vibesql-cli codegen` command for type-safe database access

#### Scheduled Functions
- **Cron scheduling** - Execute SQL statements on a schedule
- **Job management** - Create, list, pause, resume scheduled jobs

### Changed

- Unified benchmark CLI (`scripts/bench`) with consistent interface
- Consolidated benchmark result processing into `process_results.py`
- Improved SQLite dialect compatibility for dogfooding scenarios

### Fixed

- Clippy warning for approximate PI constant in tests
- WASM UUID generation with `js` feature for RNG support

---

## [0.1.0] - Unreleased

### Added

#### Core SQL Engine
- **Complete SQL:1999 Core compliance** - All 169 mandatory Core features implemented
- **100% sqltest conformance** - 739/739 tests passing
- **100% SQLLogicTest conformance** - 623 files (~5.9M tests)
- **In-memory storage engine** with full CRUD operations
- **Type system** supporting all SQL:1999 data types (INTEGER, VARCHAR, NUMERIC, DATE, TIMESTAMP, BOOLEAN, etc.)
- **NULL handling** with proper three-valued logic

#### Query Features
- **SELECT queries** with full expression support
- **Complex JOINs** - INNER, LEFT, RIGHT, FULL OUTER, CROSS
- **Subqueries** - scalar, correlated, and in predicates
- **Common Table Expressions (CTEs)** with recursive support
- **Window functions** - ROW_NUMBER, RANK, DENSE_RANK, LAG, LEAD, aggregates with OVER
- **Aggregate functions** - COUNT, SUM, AVG, MIN, MAX, with DISTINCT support
- **GROUP BY and HAVING** clauses
- **ORDER BY with multiple columns** and NULL ordering (NULLS FIRST/LAST)
- **LIMIT and OFFSET** for pagination
- **DISTINCT** queries
- **Set operations** - UNION, INTERSECT, EXCEPT (with ALL variants)

#### DML Operations
- **INSERT** - single row, multi-row, and INSERT...SELECT
- **UPDATE** - with WHERE clauses and subqueries
- **DELETE** - with WHERE clauses
- **TRUNCATE TABLE** optimization

#### DDL & Schema Management
- **CREATE TABLE** with comprehensive column options
- **ALTER TABLE** - ADD COLUMN, DROP COLUMN, RENAME COLUMN, etc.
- **DROP TABLE** with CASCADE/RESTRICT
- **CREATE/DROP INDEX** including B-tree, R-tree, and FULLTEXT indexes
- **CREATE/DROP VIEW** with OR REPLACE and column lists
- **CREATE/DROP SCHEMA**
- **Constraint support** - PRIMARY KEY, FOREIGN KEY, UNIQUE, CHECK, NOT NULL
- **Default values** and auto-increment

#### Security & Privileges
- **GRANT/REVOKE** privilege system
- **User and role management**
- **Table and column-level permissions**
- **WITH GRANT OPTION** support

#### Advanced SQL Features
- **Transaction support** - BEGIN, COMMIT, ROLLBACK, SAVEPOINT
- **Foreign key constraints** with referential integrity
- **Check constraints** with complex expressions
- **Sequences** for auto-incrementing values
- **Domains** for custom type definitions
- **Stored procedures & functions** with IN/OUT/INOUT parameters
- **Triggers** (BEFORE/AFTER)
- **Full-text search** with MATCH AGAINST and FULLTEXT indexes
- **Spatial/geometric types** with ST_* functions and R-tree indexes

#### Server & APIs
- **PostgreSQL wire protocol** - Compatible with psql, JDBC, ODBC clients
- **HTTP REST API** - Full CRUD operations with JSON responses
- **GraphQL API** - Schema introspection and queries
- **Real-time subscriptions** - Convex-like reactivity with delta updates
- **Server-Sent Events (SSE)** for HTTP streaming
- **WebSocket support** for persistent connections
- **Authentication and session management**

#### Extended Features
- **Vector types** - VECTOR(n) for AI/ML embeddings
- **Vector similarity search** - Cosine, Euclidean, dot product distance functions
- **Vector indexes** - HNSW and IVFFlat for approximate nearest neighbor
- **File/blob storage** - STORAGE_URL, STORAGE_SIZE functions
- **Scheduled functions** - SCHEDULE AFTER/AT, CREATE CRON

#### Query Optimization
- **Columnar execution engine** - SIMD-accelerated analytical queries
- **Columnar cache** - Lazy conversion with automatic invalidation on mutations
- **Cost-based join reordering** for multi-way joins
- **Predicate pushdown** - Filters pushed to table scans
- **Subquery-to-join transformation** - Converts correlated subqueries to efficient joins
- **Hash joins** for equi-join conditions
- **Index-based query optimization**
- **Query plan caching** for repeated queries
- **Parallel execution** - Hardware-aware parallelism for scans, joins, aggregation

#### Functions & Operators
- **200+ built-in functions**
- **Arithmetic operators** - +, -, *, /, %
- **Comparison operators** - =, <>, <, >, <=, >=
- **Logical operators** - AND, OR, NOT
- **String functions** - CONCAT, SUBSTRING, LENGTH, UPPER, LOWER, TRIM, POSITION
- **Numeric functions** - ABS, CEIL, FLOOR, ROUND, POWER, SQRT, trigonometric functions
- **Date/time functions** - CURRENT_DATE, CURRENT_TIME, CURRENT_TIMESTAMP, EXTRACT, date arithmetic
- **Conversion functions** - CAST, COALESCE, NULLIF
- **Conditional expressions** - CASE...WHEN...THEN...ELSE...END
- **Pattern matching** - LIKE, BETWEEN, IN
- **NULL handling** - IS NULL, IS NOT NULL, COALESCE, NULLIF

#### Bindings & Interfaces
- **Rust library** - Full programmatic API
- **Command-line interface (vibesql-cli)** - Interactive SQL shell with:
  - PostgreSQL-compatible meta-commands (\d, \dt, \l, etc.)
  - Multiple output formats (table, CSV, JSON, markdown, HTML)
  - Query history and auto-completion
  - Import/export functionality (\copy command)
  - Persistence (\save command for SQL dumps)
- **WebAssembly bindings** - Run in browser with live demo
- **Python bindings** - DB-API 2.0 compatible interface via PyO3
- **TypeScript SDK** - React hooks (useSubscription, useQuery) and Drizzle ORM adapter

#### Testing & Benchmarks
- **4,800+ unit tests** with comprehensive coverage
- **SQLLogicTest integration** - 623 files (~5.9M individual tests)
- **TPC-H benchmark** - All 22 queries passing
- **TPC-C benchmark** - All OLTP transactions passing
- **TPC-DS benchmark** - 97/99 queries passing
- **Sysbench** - OLTP workload testing

### Architecture

- **11 modular crates**:
  - `vibesql-types` - SQL:1999 type system
  - `vibesql-ast` - Abstract Syntax Tree definitions
  - `vibesql-parser` - Hand-written SQL parser
  - `vibesql-storage` - Storage engine with B-tree, R-tree, FULLTEXT indexes
  - `vibesql-catalog` - Schema and metadata management
  - `vibesql-executor` - Query execution with columnar engine
  - `vibesql-server` - Network server (PostgreSQL protocol, HTTP, GraphQL)
  - `vibesql-cli` - Command-line interface
  - `vibesql-wasm-bindings` - WebAssembly bindings
  - `vibesql-python-bindings` - Python interface
  - `vibesql-sqllogictest` - Conformance testing infrastructure

### Documentation
- **API documentation** for all public interfaces
- **CLI Guide** with meta-commands and output formats
- **Python Bindings Guide** with DB-API 2.0 reference
- **HTTP/GraphQL API documentation**
- **Live browser demo** at https://rjwalters.github.io/vibesql/

### Links

- **Repository**: https://github.com/rjwalters/vibesql
- **Documentation**: https://docs.rs/vibesql
- **Live Demo**: https://rjwalters.github.io/vibesql/
- **Crates.io**: https://crates.io/crates/vibesql
