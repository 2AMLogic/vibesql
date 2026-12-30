# Work Plan

The Loom Guide maintains this snapshot of GitHub backlog labels. See the [VibeSQL roadmap](docs/ROADMAP.md) for project direction.

The generated timestamp dates the snapshot. Labels may change between updates.

<!-- guide:plan-body:start -->
_Generated: 2026-12-30T03:12:40Z (snapshot; compare against live labels)_
## Operator Attention: Merge-Risk-Hold Pileup

Judge-approved PRs under a hold (`loom:blocked` or `loom:operator`) — a human merge decision, or the prerequisite shown, is missing.

- **#6969**: fix(wal): log trigger DDL so triggers survive crash recovery *(held: champion merge-risk hold)*

## Very Important

`loom:very-important` (one counts per workspace); every stage takes these first.

_None._

## Important

`loom:important`; taken before unlabelled work.

- **#6174**: conformance(tcl): ALTER TABLE semantics (~243 certified failures: altercol, alter, alter2/3, ...)
- **#6467**: conformance(tcl): pragma3 data_version + pragma4 multi-connection ATTACH — two distinct root causes, not a generic shim limitation
- **#6914**: WAL: CREATE TRIGGER (and triggers carried by RENAME TO) are not logged; triggers are lost on crash
- **#6958**: Use the regression checker output in the SQLite TCL job summary

## Ready

Human-approved issues (`loom:issue`) ready for implementation — excluding held (`loom:blocked`/`loom:operator`/`loom:frozen`), `loom:building`, and issues with an open linked PR (native admission `OPEN_PR`; listed under Issues with Open PRs).

_None._

## Issues with Open PRs (Not Dispatchable)

`loom:issue` issues an open linked PR already holds — native admission would refuse them (`OPEN_PR`); listed with the PR and its stage, not counted above.

- **#6174**: conformance(tcl): ALTER TABLE semantics (~243 certified failures: altercol, alter, alter2/3, ...) — open PR #6988 (held)

## In Progress

Issues currently being built (`loom:building`).

- **#6798**: storage(search): preserve full-text definitions and rebuild postings during persistence recovery
- **#6914**: WAL: CREATE TRIGGER (and triggers carried by RENAME TO) are not logged; triggers are lost on crash
- **#7010**: TEMP trigger ON main.<table> binds to a same-named temp table

## PRs Awaiting Review

PRs waiting on Judge (`loom:review-requested`).

- **#7015**: fix(executor): bind TEMP trigger ON main.<table> to main; repair main build

## Approved (Awaiting Merge)

PRs that passed review (`loom:pr`); unmarked PRs are queued for Champion auto-merge, PRs marked `*(held …)*` are not (the hold decides), and PRs marked `*(draft: not queued)*` are drafts the Champion queue skips.

- **#6969**: fix(wal): log trigger DDL so triggers survive crash recovery — closes #6914 *(held: champion merge-risk hold)*

## Proposed

Issues carrying `loom:curated`.

- **#6174**: conformance(tcl): ALTER TABLE semantics (~243 certified failures: altercol, alter, alter2/3, ...) *(curated)*
- **#6775**: Epic: ranked full-text search with maintained inverted indexes and tested hybrid queries *(curated)*
- **#6798**: storage(search): preserve full-text definitions and rebuild postings during persistence recovery *(curated)*
- **#6914**: WAL: CREATE TRIGGER (and triggers carried by RENAME TO) are not logged; triggers are lost on crash *(curated)*
- **#7010**: TEMP trigger ON main.<table> binds to a same-named temp table *(curated)*

## Proposed (Architect / Hermit)

- **#6944**: Read the TCL compatibility headline counts in one query *(hermit)*
- **#6946**: Remove the unused bulk setup path from the static TCL runner *(hermit)*
- **#6947**: Use one eligibility check for standalone execsql and db eval blocks in tcl_parser.py *(hermit)*
- **#6948**: Remove terminal-table scraping from the TCL website export *(hermit)*
- **#6949**: Release processed native TCL results after each batch *(hermit)*
- **#6950**: Remove unused format_time_with_precision helper from executor datetime functions *(hermit)*
- **#6951**: Share physical table lookup across B-tree, IVFFlat and HNSW index creation *(hermit)*
- **#6956**: Share distance calculations between HNSW and IVFFlat while preserving L2 training *(hermit)*
- **#6958**: Use the regression checker output in the SQLite TCL job summary *(hermit)*
- **#6997**: Remove the benchmarks/suite shell harness (broken loader, no SQLite side, timings include cargo) *(hermit)*
- **#6998**: Remove unreachable web-demo modules (HelpModal, LoadingProgress, InteractiveExample and others, ~1,200 lines) *(hermit)*
- **#7004**: Share the TCL results schema between database creation and migration *(hermit)*
- **#7005**: Use one error handler for native TCL workers *(hermit)*
- **#7013**: Remove unused setup_users_table_with_active fixture from executor src/tests/common.rs *(hermit)*
- **#7016**: Delete three Rust source files that no crate compiles (storage src/tests/mod.rs, executor order_by.rs and grant_tests/mod.rs, ~580 lines) *(hermit)*

## Epics

- **#5779**: Epic: Drive SQLite TCL conformance toward 100%
- **#6775**: Epic: ranked full-text search with maintained inverted indexes and tested hybrid queries

## Backlog Balance

| Bucket | Count |
|------|-------|
| Operator merge-risk holds | 1 |
| Very important | 0 |
| Important | 4 |
| Ready (`loom:issue`, net of holds/building/open-linked-PRs) | 0 |
| In Progress (`loom:building`) | 3 |
| Held, no other bucket | 4 |
| PRs awaiting review | 1 |
| Approved PRs awaiting merge | 1 |
| Curated | 5 |
| Architect / Hermit proposals | 15 |
| Active epics | 2 |
<!-- guide:plan-body:end -->
