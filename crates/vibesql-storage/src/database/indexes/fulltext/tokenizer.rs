//! Shared full-text tokenizer and stopword list.
//!
//! This is the single source of truth for how text is broken into terms by
//! both the scan-based `MATCH ... AGAINST` evaluator (in `vibesql-executor`)
//! and the storage-side postings index ([`super::FulltextIndex`]). It lives in
//! `vibesql-storage` because the executor already depends on storage, while
//! storage must never depend on the executor.
//!
//! The behaviour was extracted verbatim from
//! `vibesql-executor/src/evaluator/expressions/fulltext.rs` (issue #6796) and
//! is characterised by the tests in `super::tests`:
//!
//! - The **whole** input is lowercased with [`str::to_lowercase`] (full Unicode case mapping)
//!   *before* splitting. Order matters: some characters lowercase to multi-char sequences
//!   containing non-alphanumeric combining marks (e.g. `İ` → `i̇`), which then act as separators.
//! - Tokens are maximal runs of characters that are [`char::is_alphanumeric`] or the literal `*`
//!   (kept so that `data*` survives as one token; the natural-language path treats it as an
//!   ordinary character).
//! - Tokens shorter than **3 bytes** (UTF-8 length, not chars) are dropped. So `"ab"` is dropped,
//!   but a single 3-byte CJK character such as `"中"` is kept.
//! - Stopwords ([`STOPWORDS`]) are removed by [`remove_stopwords`] / [`analyze_query`] /
//!   [`analyze_document`] only; [`tokenize`] itself keeps them. (The legacy natural-language
//!   matcher removes stopwords from the query but not from the document. Because a stopword can
//!   never be a query term, dropping them from indexed documents changes no match result.)
//!
//! Boolean-mode (`IN BOOLEAN MODE`) matching uses substring semantics and does
//! **not** go through this tokenizer; it is intentionally untouched.

/// Common English stopwords excluded from full-text queries and indexed
/// documents.
///
/// Must stay sorted (ASCII byte order) and deduplicated: [`is_stopword`] uses a
/// binary search. A unit test enforces this.
pub const STOPWORDS: &[&str] = &[
    "a",
    "about",
    "after",
    "all",
    "am",
    "an",
    "and",
    "any",
    "are",
    "as",
    "at",
    "be",
    "been",
    "before",
    "being",
    "by",
    "can",
    "could",
    "did",
    "do",
    "does",
    "doing",
    "down",
    "during",
    "each",
    "even",
    "for",
    "from",
    "further",
    "had",
    "has",
    "have",
    "having",
    "he",
    "her",
    "here",
    "hers",
    "herself",
    "him",
    "himself",
    "his",
    "how",
    "i",
    "if",
    "in",
    "into",
    "is",
    "it",
    "its",
    "itself",
    "just",
    "me",
    "might",
    "my",
    "myself",
    "no",
    "nor",
    "not",
    "of",
    "off",
    "on",
    "once",
    "only",
    "or",
    "other",
    "out",
    "over",
    "own",
    "same",
    "should",
    "so",
    "some",
    "than",
    "that",
    "the",
    "their",
    "theirs",
    "them",
    "themselves",
    "then",
    "there",
    "these",
    "they",
    "this",
    "those",
    "through",
    "to",
    "too",
    "under",
    "until",
    "up",
    "very",
    "was",
    "we",
    "were",
    "what",
    "when",
    "where",
    "which",
    "while",
    "who",
    "whom",
    "why",
    "with",
    "would",
    "you",
    "your",
    "yours",
    "yourself",
    "yourselves",
];

/// Minimum token length in **bytes** (UTF-8). Shorter tokens are discarded.
pub const MIN_TOKEN_BYTES: usize = 3;

/// Tokenize text into lowercase terms (stopwords retained).
///
/// See the module documentation for the exact rules.
pub fn tokenize(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '*')
        .filter(|s| !s.is_empty() && s.len() >= MIN_TOKEN_BYTES)
        .map(|s| s.to_string())
        .collect()
}

/// Check whether a word is a stopword (case-insensitive).
pub fn is_stopword(word: &str) -> bool {
    // Fast path: tokens produced by `tokenize` are already lowercase.
    if STOPWORDS.binary_search(&word).is_ok() {
        return true;
    }
    if word.chars().any(char::is_uppercase) {
        return STOPWORDS.binary_search(&word.to_lowercase().as_str()).is_ok();
    }
    false
}

/// Filter stopwords out of a token list, preserving order and duplicates.
pub fn remove_stopwords(tokens: Vec<String>) -> Vec<String> {
    tokens.into_iter().filter(|token| !is_stopword(token)).collect()
}

/// Analyze a natural-language query: tokenize and drop stopwords.
///
/// Order and duplicates are preserved; deduplication is the scorer's concern
/// (see [`super::FulltextQuery`]).
pub fn analyze_query(query: &str) -> Vec<String> {
    remove_stopwords(tokenize(query))
}

/// Analyze a (possibly multi-column) document into its indexed terms.
///
/// Each field is tokenized independently and the results concatenated, which
/// is token-for-token identical to tokenizing the fields joined with a space
/// (what the scan evaluator does). Stopwords are removed. Callers represent SQL
/// `NULL` fields by omitting them; `NULL`, empty and all-stopword fields all
/// contribute zero terms.
pub fn analyze_document<I, S>(fields: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out = Vec::new();
    for field in fields {
        out.extend(tokenize(field.as_ref()).into_iter().filter(|t| !is_stopword(t)));
    }
    out
}
