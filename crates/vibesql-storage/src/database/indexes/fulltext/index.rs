//! In-memory inverted index: term dictionary, per-term postings, per-document
//! forward entries and corpus statistics.
//!
//! # Memory layout
//!
//! Sized for a few thousand to a few hundred thousand documents:
//!
//! - Each distinct term is interned once (`Arc<str>`, shared between the ordered dictionary and its
//!   slot) and assigned a dense `u32` term id.
//! - Postings are a `Vec<Posting>` per term, sorted by [`DocId`] (16 bytes per `(doc, term)` pair).
//!   Appending ascending doc ids — the common case for newly inserted rows — is amortised O(1);
//!   out-of-order insert and removal are a binary search plus a `memmove` of the tail.
//! - Each document keeps a compact forward entry (`Box<[(term_id, tf)]>`, 8 bytes per distinct
//!   term, plus its length) so removal/replacement never needs the original text and touches only
//!   that document's postings.
//! - Term ids of terms whose document frequency drops to zero are recycled and their postings
//!   freed, so long-running churn does not leak.
//!
//! Term ids are an internal detail that depend on mutation history; every
//! public view (iteration, equality, scores) is expressed in terms of term
//! strings and doc ids, so a maintained index and a fresh rebuild over the
//! same live documents are observably identical.

use std::{collections::BTreeMap, sync::Arc};

use super::tokenizer::analyze_document;

/// Stable identity of an indexed document (typically a row id / row position).
pub type DocId = u64;

/// Dense internal term identifier.
pub(super) type TermId = u32;

/// One entry of a term's postings list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Posting {
    /// Document containing the term.
    pub doc_id: DocId,
    /// Number of occurrences of the term in the document (always >= 1).
    pub term_freq: u32,
}

#[derive(Debug, Clone)]
pub(super) struct TermEntry {
    pub(super) term: Arc<str>,
    /// Sorted by `doc_id`, unique, never empty while the slot is occupied.
    pub(super) postings: Vec<Posting>,
}

#[derive(Debug, Clone)]
pub(super) struct DocEntry {
    /// Number of indexed terms (after stopword removal), across all fields.
    pub(super) length: u32,
    /// Distinct terms of the document with their frequencies, sorted by id.
    pub(super) terms: Box<[(TermId, u32)]>,
}

/// Full-text inverted index over a set of live documents.
///
/// See the [module documentation](super) for the document model and the BM25
/// contract. All iteration orders are deterministic (ascending term or doc id).
#[derive(Debug, Clone, Default)]
pub struct FulltextIndex {
    pub(super) dictionary: BTreeMap<Arc<str>, TermId>,
    /// Indexed by `TermId`; `None` marks a free (recyclable) slot.
    pub(super) terms: Vec<Option<TermEntry>>,
    pub(super) free_term_ids: Vec<TermId>,
    pub(super) docs: BTreeMap<DocId, DocEntry>,
    pub(super) total_length: u64,
}

impl FulltextIndex {
    /// Create an empty index.
    pub fn new() -> Self {
        Self::default()
    }

    /// Build an index from `(doc_id, fields)` pairs. A later duplicate id
    /// replaces an earlier one (insert-or-replace semantics).
    pub fn from_documents<D, F, S>(documents: D) -> Self
    where
        D: IntoIterator<Item = (DocId, F)>,
        F: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut index = Self::new();
        for (doc_id, fields) in documents {
            index.insert_or_replace(doc_id, fields);
        }
        index
    }

    // ------------------------------------------------------------------
    // Mutation
    // ------------------------------------------------------------------

    /// Index (or re-index) a document from its text fields.
    ///
    /// Omit `NULL` fields. If `doc_id` is already present its previous
    /// postings and statistics are removed first, exactly once. Returns `true`
    /// if an existing document was replaced.
    pub fn insert_or_replace<F, S>(&mut self, doc_id: DocId, fields: F) -> bool
    where
        F: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let tokens = analyze_document(fields);
        self.insert_or_replace_terms(doc_id, tokens)
    }

    /// Like [`insert_or_replace`](Self::insert_or_replace) but for terms that
    /// were already produced by [`analyze_document`] (lets callers analyze
    /// outside a lock). Terms are used verbatim.
    pub fn insert_or_replace_terms(&mut self, doc_id: DocId, mut tokens: Vec<String>) -> bool {
        let replaced = self.remove(doc_id);

        let length = u32::try_from(tokens.len()).unwrap_or(u32::MAX);
        tokens.sort_unstable();

        let mut doc_terms: Vec<(TermId, u32)> = Vec::new();
        let mut i = 0;
        while i < tokens.len() {
            let mut j = i + 1;
            while j < tokens.len() && tokens[j] == tokens[i] {
                j += 1;
            }
            let tf = u32::try_from(j - i).unwrap_or(u32::MAX);
            let term_id = self.intern(&tokens[i]);
            let entry = self.terms[term_id as usize].as_mut().expect("interned term slot");
            let postings = &mut entry.postings;
            // Fast path: ascending doc ids append at the tail.
            if postings.last().is_none_or(|p| p.doc_id < doc_id) {
                postings.push(Posting { doc_id, term_freq: tf });
            } else {
                match postings.binary_search_by_key(&doc_id, |p| p.doc_id) {
                    Ok(_) => unreachable!("doc {doc_id} was removed before re-insertion"),
                    Err(pos) => postings.insert(pos, Posting { doc_id, term_freq: tf }),
                }
            }
            doc_terms.push((term_id, tf));
            i = j;
        }
        doc_terms.sort_unstable_by_key(|&(id, _)| id);

        self.total_length += u64::from(length);
        self.docs.insert(doc_id, DocEntry { length, terms: doc_terms.into_boxed_slice() });
        replaced
    }

    /// Remove a document. Returns `false` (and changes nothing) if absent.
    pub fn remove(&mut self, doc_id: DocId) -> bool {
        let Some(entry) = self.docs.remove(&doc_id) else {
            return false;
        };
        self.total_length -= u64::from(entry.length);
        for &(term_id, _) in entry.terms.iter() {
            let slot = &mut self.terms[term_id as usize];
            let term_entry = slot.as_mut().expect("live term slot");
            let pos = term_entry
                .postings
                .binary_search_by_key(&doc_id, |p| p.doc_id)
                .expect("forward entry and postings agree");
            term_entry.postings.remove(pos);
            if term_entry.postings.is_empty() {
                let term = slot.take().expect("live term slot").term;
                self.dictionary.remove(&term);
                self.free_term_ids.push(term_id);
            }
        }
        true
    }

    /// Remove every document.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    fn intern(&mut self, term: &str) -> TermId {
        if let Some(&id) = self.dictionary.get(term) {
            return id;
        }
        let term: Arc<str> = Arc::from(term);
        let entry = TermEntry { term: Arc::clone(&term), postings: Vec::new() };
        let id = if let Some(id) = self.free_term_ids.pop() {
            self.terms[id as usize] = Some(entry);
            id
        } else {
            let id = TermId::try_from(self.terms.len()).expect("fewer than 2^32 distinct terms");
            self.terms.push(Some(entry));
            id
        };
        self.dictionary.insert(term, id);
        id
    }

    // ------------------------------------------------------------------
    // Corpus statistics
    // ------------------------------------------------------------------

    /// Number of live documents (`N`), including zero-length documents.
    pub fn doc_count(&self) -> usize {
        self.docs.len()
    }

    /// `true` if no documents are indexed.
    pub fn is_empty(&self) -> bool {
        self.docs.is_empty()
    }

    /// Sum of all live document lengths.
    pub fn total_doc_length(&self) -> u64 {
        self.total_length
    }

    /// Average document length (`avgdl`); `0.0` for an empty corpus.
    pub fn avg_doc_length(&self) -> f64 {
        if self.docs.is_empty() {
            0.0
        } else {
            self.total_length as f64 / self.docs.len() as f64
        }
    }

    /// Whether `doc_id` is live in the index.
    pub fn contains(&self, doc_id: DocId) -> bool {
        self.docs.contains_key(&doc_id)
    }

    /// Indexed length of a document, or `None` if it is not live.
    pub fn doc_length(&self, doc_id: DocId) -> Option<u32> {
        self.docs.get(&doc_id).map(|d| d.length)
    }

    /// Number of distinct terms with at least one live posting.
    pub fn term_count(&self) -> usize {
        self.dictionary.len()
    }

    /// Document frequency of an (already analyzed, lowercase) term.
    pub fn doc_freq(&self, term: &str) -> usize {
        self.postings(term).len()
    }

    /// Frequency of `term` in `doc_id` (0 if either is absent).
    pub fn term_freq(&self, term: &str, doc_id: DocId) -> u32 {
        let postings = self.postings(term);
        match postings.binary_search_by_key(&doc_id, |p| p.doc_id) {
            Ok(pos) => postings[pos].term_freq,
            Err(_) => 0,
        }
    }

    /// Postings of an (already analyzed) term, sorted by doc id. Empty if the
    /// term is not indexed.
    pub fn postings(&self, term: &str) -> &[Posting] {
        match self.dictionary.get(term) {
            Some(&id) => self.term_postings(id),
            None => &[],
        }
    }

    pub(super) fn term_postings(&self, id: TermId) -> &[Posting] {
        self.terms[id as usize].as_ref().map(|e| e.postings.as_slice()).unwrap_or(&[])
    }

    /// Live document ids in ascending order.
    pub fn doc_ids(&self) -> impl Iterator<Item = DocId> + '_ {
        self.docs.keys().copied()
    }

    /// Indexed terms with their document frequency, in ascending term order.
    pub fn terms(&self) -> impl Iterator<Item = (&str, usize)> + '_ {
        self.dictionary.iter().map(|(term, &id)| (term.as_ref(), self.term_postings(id).len()))
    }

    /// Distinct terms of a document with their frequencies, in ascending term
    /// order, or `None` if the document is not live.
    pub fn doc_terms(&self, doc_id: DocId) -> Option<Vec<(&str, u32)>> {
        let entry = self.docs.get(&doc_id)?;
        let mut out: Vec<(&str, u32)> = entry
            .terms
            .iter()
            .map(|&(id, tf)| {
                (self.terms[id as usize].as_ref().expect("live term slot").term.as_ref(), tf)
            })
            .collect();
        out.sort_unstable_by(|a, b| a.0.cmp(b.0));
        Some(out)
    }

    /// Rough estimate of heap bytes held by the index (for resource tracking).
    pub fn approx_heap_bytes(&self) -> usize {
        use std::mem::size_of;
        let mut bytes = self.terms.capacity() * size_of::<Option<TermEntry>>()
            + self.free_term_ids.capacity() * size_of::<TermId>();
        for entry in self.terms.iter().flatten() {
            // Interned string (Arc header + bytes) and postings buffer.
            bytes += entry.term.len() + 2 * size_of::<usize>();
            bytes += entry.postings.capacity() * size_of::<Posting>();
        }
        // BTreeMap node overhead is approximated by the key/value sizes.
        bytes += self.dictionary.len() * (size_of::<Arc<str>>() + size_of::<TermId>());
        for entry in self.docs.values() {
            bytes += size_of::<DocId>() + size_of::<DocEntry>();
            bytes += entry.terms.len() * size_of::<(TermId, u32)>();
        }
        bytes
    }

    /// Check internal consistency (postings ⇔ forward entries ⇔ statistics).
    ///
    /// Intended for tests of this and later phases (e.g. after mutation,
    /// rollback or recovery). Returns a description of the first violation.
    pub fn validate(&self) -> Result<(), String> {
        let mut total = 0u64;
        let mut pairs = 0usize;
        for (&doc_id, entry) in &self.docs {
            total += u64::from(entry.length);
            let mut tf_sum = 0u64;
            for window in entry.terms.windows(2) {
                if window[0].0 >= window[1].0 {
                    return Err(format!("doc {doc_id}: forward terms not strictly sorted"));
                }
            }
            for &(id, tf) in entry.terms.iter() {
                if tf == 0 {
                    return Err(format!("doc {doc_id}: zero term frequency"));
                }
                tf_sum += u64::from(tf);
                let Some(term) = self.terms.get(id as usize).and_then(Option::as_ref) else {
                    return Err(format!("doc {doc_id}: references free term id {id}"));
                };
                match term.postings.binary_search_by_key(&doc_id, |p| p.doc_id) {
                    Ok(pos) if term.postings[pos].term_freq == tf => {}
                    _ => {
                        return Err(format!(
                            "doc {doc_id}: posting for {:?} missing or tf mismatch",
                            term.term
                        ))
                    }
                }
                pairs += 1;
            }
            if tf_sum != u64::from(entry.length) {
                return Err(format!("doc {doc_id}: length {} != Σtf {tf_sum}", entry.length));
            }
        }
        if total != self.total_length {
            return Err(format!("total length {} != Σ doc lengths {total}", self.total_length));
        }
        let mut posting_pairs = 0usize;
        let mut live_slots = 0usize;
        for (id, slot) in self.terms.iter().enumerate() {
            let Some(entry) = slot else { continue };
            live_slots += 1;
            if entry.postings.is_empty() {
                return Err(format!("term {:?}: empty postings retained", entry.term));
            }
            if self.dictionary.get(&entry.term) != Some(&(id as TermId)) {
                return Err(format!("term {:?}: dictionary mismatch", entry.term));
            }
            for window in entry.postings.windows(2) {
                if window[0].doc_id >= window[1].doc_id {
                    return Err(format!("term {:?}: postings not strictly sorted", entry.term));
                }
            }
            for p in &entry.postings {
                if !self.docs.contains_key(&p.doc_id) {
                    return Err(format!("term {:?}: stale doc id {}", entry.term, p.doc_id));
                }
            }
            posting_pairs += entry.postings.len();
        }
        if live_slots != self.dictionary.len() {
            return Err("dictionary size != live term slots".to_string());
        }
        if live_slots + self.free_term_ids.len() != self.terms.len() {
            return Err("free list does not account for every empty slot".to_string());
        }
        if posting_pairs != pairs {
            return Err(format!("{posting_pairs} postings != {pairs} forward entries"));
        }
        Ok(())
    }
}

/// Logical equality: same live documents with the same lengths and the same
/// `(term, tf)` sets. Internal term-id assignment is ignored, so a maintained
/// index equals a fresh rebuild over the same documents.
impl PartialEq for FulltextIndex {
    fn eq(&self, other: &Self) -> bool {
        self.total_length == other.total_length
            && self.docs.len() == other.docs.len()
            && self.dictionary.len() == other.dictionary.len()
            && self.docs.iter().zip(other.docs.iter()).all(|((a_id, a), (b_id, b))| {
                a_id == b_id
                    && a.length == b.length
                    && self.doc_terms(*a_id) == other.doc_terms(*b_id)
            })
    }
}

impl Eq for FulltextIndex {}
