# Work Plan

The Loom Guide maintains this snapshot of GitHub backlog labels. See the [VibeSQL roadmap](docs/ROADMAP.md) for project direction.

The generated timestamp dates the snapshot. Labels may change between updates.

<!-- guide:plan-body:start -->
_Generated: 2027-01-01T10:07:44Z (snapshot; compare against live labels)_
## Operator Attention: Merge-Risk-Hold Pileup

Judge-approved PRs under a hold (`loom:blocked` or `loom:operator`) — a human merge decision, or the prerequisite shown, is missing.

- **#6969**: fix(wal): log trigger DDL so triggers survive crash recovery *(held: champion merge-risk hold)*
- **#6988**: fix(alter): defer view checks like SQLite (altertab 21.x); keep database openable after a failed attached CREATE TABLE *(held: champion merge-risk hold)*
- **#7007**: Persist full-text index definitions across snapshots and WAL recovery *(held: champion merge-risk hold)*

## Very Important

`loom:very-important` (one counts per workspace); every stage takes these first.

_None._

## Important

`loom:important`; taken before unlabelled work.

- **#6174**: conformance(tcl): ALTER TABLE semantics (~243 certified failures: altercol, alter, alter2/3, ...)
- **#6467**: conformance(tcl): pragma3 data_version + pragma4 multi-connection ATTACH — two distinct root causes, not a generic shim limitation
- **#6914**: WAL: CREATE TRIGGER (and triggers carried by RENAME TO) are not logged; triggers are lost on crash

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

## PRs Awaiting Review

PRs waiting on Judge (`loom:review-requested`).

_None._

## Approved (Awaiting Merge)

PRs that passed review (`loom:pr`); unmarked PRs are queued for Champion auto-merge, PRs marked `*(held …)*` are not (the hold decides), and PRs marked `*(draft: not queued)*` are drafts the Champion queue skips.

- **#6969**: fix(wal): log trigger DDL so triggers survive crash recovery — closes #6914 *(held: champion merge-risk hold)*
- **#6988**: fix(alter): defer view checks like SQLite (altertab 21.x); keep database openable after a failed attached CREATE TABLE *(held: champion merge-risk hold)*
- **#7007**: Persist full-text index definitions across snapshots and WAL recovery — closes #6798 *(held: champion merge-risk hold)*

## Proposed

Issues carrying `loom:curated`.

- **#6174**: conformance(tcl): ALTER TABLE semantics (~243 certified failures: altercol, alter, alter2/3, ...) *(curated)*
- **#6775**: Epic: ranked full-text search with maintained inverted indexes and tested hybrid queries *(curated)*
- **#6798**: storage(search): preserve full-text definitions and rebuild postings during persistence recovery *(curated)*
- **#6914**: WAL: CREATE TRIGGER (and triggers carried by RENAME TO) are not logged; triggers are lost on crash *(curated)*

## Proposed (Architect / Hermit)

- **#6950**: Remove unused format_time_with_precision helper from executor datetime functions *(hermit)* *(held)*
- **#6997**: Remove the benchmarks/suite shell harness (broken loader, no SQLite side, timings include cargo) *(hermit)* *(held)*
- **#7034**: Remove unused parse_subquery and consume_until_semicolon_or_eof helpers from the SQL parser *(hermit)* *(held)*
- **#7040**: Remove unused ArenaParser::alloc_str and ArenaParser::arena wrappers *(hermit)* *(held)*
- **#7048**: Remove the unused output path copy from CLI CodegenConfig *(hermit)* *(held)*
- **#7056**: Remove the test-only get_sql_mode helper from CLI config *(hermit)*
- **#7057**: Remove obsolete static Tcl parser scaffolding *(hermit)*

## Epics

- **#5779**: Epic: Drive SQLite TCL conformance toward 100%
- **#6775**: Epic: ranked full-text search with maintained inverted indexes and tested hybrid queries

## Backlog Balance

| Bucket | Count |
|------|-------|
| Operator merge-risk holds | 3 |
| Very important | 0 |
| Important | 3 |
| Ready (`loom:issue`, net of holds/building/open-linked-PRs) | 0 |
| In Progress (`loom:building`) | 2 |
| Held, no other bucket | 5 |
| PRs awaiting review | 0 |
| Approved PRs awaiting merge | 3 |
| Curated | 4 |
| Architect / Hermit proposals | 7 |
| Active epics | 2 |
<!-- guide:plan-body:end -->
