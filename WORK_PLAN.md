# Work Plan

The Loom Guide maintains this snapshot of GitHub backlog labels. See the [VibeSQL roadmap](docs/ROADMAP.md) for project direction.

The generated timestamp dates the snapshot. Labels may change between updates.

<!-- guide:plan-body:start -->
_Generated: 2026-12-27T04:26:57Z (snapshot; compare against live labels)_

## Operator Attention: Merge-Risk-Hold Pileup

Judge-approved PRs under a hold (`loom:blocked` or `loom:operator`) — a human merge decision, or the prerequisite shown, is missing.

_None._

## Very Important

`loom:very-important` (one counts per workspace); every stage takes these first.

_None._

## Important

`loom:important`; taken before unlabelled work.

_None._

## Ready

Human-approved issues (`loom:issue`) ready for implementation — excluding held (`loom:blocked`/`loom:operator`/`loom:frozen`), `loom:building`, and issues with an open linked PR (native admission `OPEN_PR`; listed under Issues with Open PRs).

_None._

## Issues with Open PRs (Not Dispatchable)

`loom:issue` issues an open linked PR already holds — native admission would refuse them (`OPEN_PR`); listed with the PR and its stage, not counted above.

_None._

## In Progress

Issues currently being built (`loom:building`).

_None._

## PRs Awaiting Review

PRs waiting on Judge (`loom:review-requested`).

- **#6928**: chore(deps)(deps): bump ahash from 0.8.13 to 0.8.14 in the dependencies group
- **#6929**: chore(deps)(deps): bump mozilla-actions/sccache-action from 0.0.9 to 0.0.11 in the github-actions group
- **#6930**: chore(deps)(deps): bump dtolnay/rust-toolchain from df2a88e9fe4098bad09cb42c3dec7187f15861fc to d915a31d3cb64096b97269d1c7dd6373c82e7d31
- **#6934**: chore(deps)(deps-dev): bump the dependencies group across 1 directory with 7 updates
- **#6935**: chore(deps)(deps): bump the dependencies group across 1 directory with 12 updates
- **#6943**: chore(loom): resync installed Loom to v0.20.187

## Approved (Awaiting Merge)

PRs that passed review (`loom:pr`); unmarked PRs are queued for Champion auto-merge, PRs marked `*(held …)*` are not (the hold decides).

_None._

## Proposed

Issues carrying `loom:curated`.

- **#6174**: conformance(tcl): ALTER TABLE semantics (~243 certified failures: altercol, alter, alter2/3, ...) *(curated)* *(held)*
- **#6775**: Epic: ranked full-text search with maintained inverted indexes and tested hybrid queries *(curated)*
- **#6908**: SQL dump of attached databases drops spatial/IVFFlat/HNSW index DDL *(curated)*
- **#6914**: WAL: CREATE TRIGGER (and triggers carried by RENAME TO) are not logged; triggers are lost on crash *(curated)*
- **#6940**: JavaScript client: bound interval parsing, and two small cleanups *(curated)*

## Proposed (Architect / Hermit)

- **#6944**: Read the TCL compatibility headline counts in one query *(hermit)*

## Epics

- **#5779**: Epic: Drive SQLite TCL conformance toward 100%
- **#6775**: Epic: ranked full-text search with maintained inverted indexes and tested hybrid queries

## Backlog Balance

| Bucket | Count |
|------|-------|
| Operator merge-risk holds | 0 |
| Very important | 0 |
| Important | 0 |
| Ready (`loom:issue`, net of holds/building/open-linked-PRs) | 0 |
| In Progress (`loom:building`) | 0 |
| Held, no other bucket | 0 |
| PRs awaiting review | 6 |
| Approved PRs awaiting merge | 0 |
| Curated | 5 |
| Architect / Hermit proposals | 1 |
| Active epics | 2 |
<!-- guide:plan-body:end -->
