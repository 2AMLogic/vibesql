//! Full-text postings primitive with corpus statistics and BM25 scoring
//! (issue #6796, part of the ranked full-text search epic #6775).
//!
//! This module is a **standalone, in-memory** building block. It knows nothing
//! about tables, schemas, transactions, the WAL or SQL; other phases layer on
//! top of it:
//!
//! - #6797 binds a [`FulltextIndex`] to a table's text columns (`Database::create_fulltext_index` /
//!   `lookup_fulltext_index`), using the physical row position as the [`DocId`] and rebuilding the
//!   body from live rows after the table changes.
//! - #6798 persists the *definition* and rebuilds postings from recovered rows (the index is a pure
//!   function of its live `(DocId, fields)` set, so a rebuild is always a correct recovery
//!   strategy; see [`FulltextIndex::from_documents`] and the logical [`PartialEq`]).
//! - #6799 scores `MATCH ... AGAINST` with [`FulltextIndex::score`] / [`FulltextIndex::search`];
//!   the scan path can build a throwaway index over the statement's table rows to get identical
//!   numbers.
//! - #6800 enumerates candidates with [`FulltextIndex::candidates`].
//!
//! # Documents
//!
//! A document is identified by a caller-chosen [`DocId`] (a `u64`, wide enough
//! for both physical row positions and rowid bit patterns) and consists of an
//! ordered list of text fields (the indexed columns). Fields are analyzed with
//! the shared [`tokenizer`]: lowercased, split on non-alphanumerics, tokens
//! under 3 bytes and stopwords dropped. `NULL` fields are represented by
//! omitting them; `NULL`, empty and all-stopword fields contribute nothing.
//!
//! Every document that has been inserted and not removed is **live** and
//! counts toward the corpus size `N`, even if it has zero indexed terms (so
//! `N` equals the number of live rows of the indexed table, independent of any
//! query's filter). Document length `|D|` is the number of indexed terms
//! (after stopword removal) summed across all fields.
//!
//! # BM25
//!
//! For a query `Q` (analyzed with the same tokenizer, stopwords removed,
//! **duplicate terms collapsed** so `"apple apple"` scores like `"apple"`):
//!
//! ```text
//! score(D, Q) = Σ_{t ∈ distinct(Q)} idf(t) · tf(t,D)·(k1 + 1)
//!                                           / (tf(t,D) + k1·(1 − b + b·|D|/avgdl))
//! idf(t)      = ln(1 + (N − df(t) + 0.5) / (df(t) + 0.5))
//! avgdl       = (Σ |D|) / N
//! ```
//!
//! This is the Lucene/Okapi variant whose IDF is always positive, so every
//! matching document scores a finite value `> 0` and every non-matching
//! document (no query term present, unknown [`DocId`], empty or all-stopword
//! query, empty corpus) scores exactly `0.0`. Defaults: `k1 = 1.2`, `b = 0.75`
//! ([`Bm25Params::default`]). Terms are summed in ascending lexicographic term
//! order so scores are bit-for-bit deterministic and identical between
//! [`FulltextIndex::score`] and [`FulltextIndex::search`].

mod index;
mod scoring;
pub mod tokenizer;

#[cfg(test)]
mod tests;

pub use index::{DocId, FulltextIndex, Posting};
pub use scoring::{Bm25ParamError, Bm25Params, FulltextQuery, ScoredDoc};
