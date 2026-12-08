//! Natural-language queries, BM25 parameters and scoring over a
//! [`FulltextIndex`]. The formula is documented on the [parent module](super).

use std::{collections::HashMap, fmt};

use super::{
    index::{DocId, FulltextIndex},
    tokenizer::analyze_query,
};

/// Validated BM25 parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bm25Params {
    k1: f64,
    b: f64,
}

/// Error returned by [`Bm25Params::new`] for out-of-range parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bm25ParamError {
    /// Offending `k1`.
    pub k1: f64,
    /// Offending `b`.
    pub b: f64,
}

impl fmt::Display for Bm25ParamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid BM25 parameters k1={}, b={} (require finite k1 >= 0 and 0 <= b <= 1)",
            self.k1, self.b
        )
    }
}

impl std::error::Error for Bm25ParamError {}

impl Bm25Params {
    /// Standard default term-frequency saturation (`k1 = 1.2`).
    pub const DEFAULT_K1: f64 = 1.2;
    /// Standard default length normalisation (`b = 0.75`).
    pub const DEFAULT_B: f64 = 0.75;

    /// Create parameters; requires finite `k1 >= 0` and `0 <= b <= 1`.
    pub fn new(k1: f64, b: f64) -> Result<Self, Bm25ParamError> {
        if k1.is_finite() && k1 >= 0.0 && b.is_finite() && (0.0..=1.0).contains(&b) {
            Ok(Self { k1, b })
        } else {
            Err(Bm25ParamError { k1, b })
        }
    }

    /// Term-frequency saturation parameter.
    pub fn k1(&self) -> f64 {
        self.k1
    }

    /// Length-normalisation parameter.
    pub fn b(&self) -> f64 {
        self.b
    }

    /// BM25 contribution of a single term occurrence count.
    ///
    /// `tf > 0` is assumed; `avgdl == 0` (only possible when no document has
    /// any term, hence no match) is treated as a length ratio of 1.
    #[inline]
    fn term_score(&self, idf: f64, tf: u32, doc_len: u32, avgdl: f64) -> f64 {
        let tf = f64::from(tf);
        let len_ratio = if avgdl > 0.0 { f64::from(doc_len) / avgdl } else { 1.0 };
        let norm = self.k1 * (1.0 - self.b + self.b * len_ratio);
        idf * (tf * (self.k1 + 1.0)) / (tf + norm)
    }
}

impl Default for Bm25Params {
    fn default() -> Self {
        Self { k1: Self::DEFAULT_K1, b: Self::DEFAULT_B }
    }
}

/// An analyzed natural-language query: distinct, non-stopword terms in
/// ascending lexicographic order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FulltextQuery {
    terms: Vec<String>,
}

impl FulltextQuery {
    /// Analyze query text with the shared tokenizer (stopwords removed,
    /// duplicates collapsed).
    pub fn parse(text: &str) -> Self {
        Self::from_terms(analyze_query(text))
    }

    /// Build from already-analyzed terms (sorted and deduplicated here).
    pub fn from_terms(mut terms: Vec<String>) -> Self {
        terms.sort_unstable();
        terms.dedup();
        Self { terms }
    }

    /// Distinct query terms, ascending.
    pub fn terms(&self) -> &[String] {
        &self.terms
    }

    /// `true` for an empty or all-stopword query (which matches nothing and
    /// scores 0 everywhere in the ranked contract).
    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }
}

/// A document and its BM25 score.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScoredDoc {
    /// Matching document.
    pub doc_id: DocId,
    /// BM25 score (finite, `> 0`).
    pub score: f64,
}

impl FulltextIndex {
    /// BM25 inverse document frequency of an analyzed term:
    /// `ln(1 + (N - df + 0.5) / (df + 0.5))`. Always `>= 0`; `0.0` for an
    /// empty corpus.
    pub fn idf(&self, term: &str) -> f64 {
        self.idf_for_df(self.doc_freq(term))
    }

    fn idf_for_df(&self, df: usize) -> f64 {
        if self.is_empty() {
            return 0.0;
        }
        let n = self.doc_count() as f64;
        let df = df as f64;
        (1.0 + (n - df + 0.5) / (df + 0.5)).ln()
    }

    /// Sorted, deduplicated ids of documents containing at least one query
    /// term (the candidate set for ranked retrieval).
    pub fn candidates(&self, query: &FulltextQuery) -> Vec<DocId> {
        let mut out: Vec<DocId> = Vec::new();
        for term in query.terms() {
            out.extend(self.postings(term).iter().map(|p| p.doc_id));
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// BM25 score of one document. `0.0` if the document is not live or
    /// contains no query term.
    pub fn score(&self, query: &FulltextQuery, doc_id: DocId, params: &Bm25Params) -> f64 {
        let Some(doc_len) = self.doc_length(doc_id) else {
            return 0.0;
        };
        let avgdl = self.avg_doc_length();
        let mut score = 0.0;
        for term in query.terms() {
            let postings = self.postings(term);
            if let Ok(pos) = postings.binary_search_by_key(&doc_id, |p| p.doc_id) {
                let idf = self.idf_for_df(postings.len());
                score += params.term_score(idf, postings[pos].term_freq, doc_len, avgdl);
            }
        }
        score
    }

    /// Score every matching document. Results are ordered by descending score,
    /// ties broken by ascending doc id. Scores are bit-identical to
    /// [`score`](Self::score).
    pub fn search(&self, query: &FulltextQuery, params: &Bm25Params) -> Vec<ScoredDoc> {
        let avgdl = self.avg_doc_length();
        let mut acc: HashMap<DocId, f64> = HashMap::new();
        // Terms in ascending order, so each document's additions happen in the
        // same order as in `score`.
        for term in query.terms() {
            let postings = self.postings(term);
            if postings.is_empty() {
                continue;
            }
            let idf = self.idf_for_df(postings.len());
            for p in postings {
                let doc_len = self.docs.get(&p.doc_id).expect("posting doc is live").length;
                *acc.entry(p.doc_id).or_insert(0.0) +=
                    params.term_score(idf, p.term_freq, doc_len, avgdl);
            }
        }
        let mut out: Vec<ScoredDoc> =
            acc.into_iter().map(|(doc_id, score)| ScoredDoc { doc_id, score }).collect();
        out.sort_unstable_by(|a, b| b.score.total_cmp(&a.score).then(a.doc_id.cmp(&b.doc_id)));
        out
    }
}
