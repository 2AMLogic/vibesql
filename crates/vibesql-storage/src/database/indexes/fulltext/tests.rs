//! Tests for the full-text postings primitive (issue #6796).

use std::collections::{BTreeMap, BTreeSet, HashSet};

use super::{tokenizer::*, *};

// ============================================================================
// Legacy reference: the executor's tokenizer exactly as it existed before the
// extraction (crates/vibesql-executor/src/evaluator/expressions/fulltext.rs at
// c80cb20d0). Kept verbatim as a parity oracle.
// ============================================================================

fn legacy_tokenize(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '*')
        .filter(|s| !s.is_empty() && s.len() >= 3) // Minimum word length of 3
        .map(|s| s.to_string())
        .collect()
}

fn legacy_is_stopword(word: &str) -> bool {
    STOPWORDS.contains(&word.to_lowercase().as_str())
}

fn legacy_remove_stopwords(tokens: Vec<String>) -> Vec<String> {
    tokens.into_iter().filter(|token| !legacy_is_stopword(token)).collect()
}

/// The legacy natural-language matcher (non-empty query branch).
fn legacy_natural_language_match(search_terms: &str, text_values: &[String]) -> bool {
    let search_tokens = legacy_remove_stopwords(legacy_tokenize(search_terms));
    if search_tokens.is_empty() {
        return true;
    }
    let combined_text = text_values.join(" ");
    let text_token_set: HashSet<_> = legacy_tokenize(&combined_text).into_iter().collect();
    search_tokens.iter().any(|term| text_token_set.contains(term))
}

/// Deterministic xorshift PRNG (no external dependency, stable across runs).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

const PIECES: &[&str] = &[
    "Apple",
    "apple",
    "BANANA",
    "the",
    "The",
    "and",
    "of",
    "ab",
    "abc",
    "a",
    "data*",
    "*",
    "**x",
    "MySQL",
    "mysql's",
    "e-mail",
    "naïve",
    "Straße",
    "İstanbul",
    "ΣΟΦΟΣ",
    "中",
    "中文",
    "日本語",
    "x1",
    "x12",
    "123",
    "co-op",
    "ÉCOLE",
    "école",
    "can't",
    "yours",
    "Yourself",
    "über",
    "\u{0301}",
    "ǅ",
    "ﬁ",
    "émigré",
    "fox",
    "dog",
    "quick",
    "lazy",
    "Lazy",
    "cherry",
];
const SEPARATORS: &[&str] =
    &[" ", "  ", ",", ", ", ".", "-", "_", "\t", "\n", "!?", "'", "\"", "/"];

fn random_text(rng: &mut Rng, max_pieces: usize) -> String {
    let mut s = String::new();
    for _ in 0..rng.below(max_pieces + 1) {
        s.push_str(PIECES[rng.below(PIECES.len())]);
        s.push_str(SEPARATORS[rng.below(SEPARATORS.len())]);
    }
    s
}

// ============================================================================
// Tokenizer characterisation and parity
// ============================================================================

#[test]
fn stopwords_sorted_and_unique_for_binary_search() {
    for w in STOPWORDS.windows(2) {
        assert!(w[0] < w[1], "STOPWORDS must be strictly sorted: {:?} >= {:?}", w[0], w[1]);
    }
    for &w in STOPWORDS {
        assert!(is_stopword(w));
        assert!(is_stopword(&w.to_uppercase()));
    }
    assert!(!is_stopword("apple"));
    assert!(!is_stopword(""));
}

#[test]
fn tokenizer_characterisation() {
    // Lowercase, punctuation split, 3-byte minimum, stopwords retained.
    assert_eq!(tokenize("The Quick, brown-fox!"), ["the", "quick", "brown", "fox"]);
    assert_eq!(tokenize("ab abc a"), ["abc"]);
    // `*` is a token character; apostrophes split ("t" is then too short).
    assert_eq!(tokenize("data* can't x*y"), ["data*", "can", "x*y"]);
    // Digits are alphanumeric.
    assert_eq!(tokenize("x1 x12 123"), ["x12", "123"]);
    // Byte-length minimum: one 3-byte CJK char survives, "é" + 1 char (3 bytes) too.
    assert_eq!(tokenize("中 éa ab"), ["中", "éa"]);
    // Unicode lowercasing before splitting: "İ" lowercases to "i̇" whose
    // combining dot is not alphanumeric and therefore splits.
    assert_eq!(tokenize("İstanbul"), ["stanbul"]);
    // Final sigma handling of str::to_lowercase.
    assert_eq!(tokenize("ΣΟΦΟΣ"), ["σοφος"]);
    assert_eq!(tokenize(""), Vec::<String>::new());
    assert_eq!(analyze_query("the AND of apple"), ["apple"]);
    assert_eq!(analyze_query("the and of"), Vec::<String>::new());
}

#[test]
fn tokenizer_parity_with_legacy_matcher() {
    let fixed = [
        "MySQL Database Guide",
        "Learn about MySQL database management",
        "PostgreSQL: Advanced features; e-mail, co-op... İSTANBUL ΣΟΦΟΣ",
        "the and of a an",
        "naïve café Straße ﬁle ǅungla",
        "中文 日本語 中",
    ];
    for text in fixed {
        assert_eq!(tokenize(text), legacy_tokenize(text), "{text:?}");
        assert_eq!(analyze_query(text), legacy_remove_stopwords(legacy_tokenize(text)));
    }
    let mut rng = Rng(0x5eed_6796);
    for _ in 0..2000 {
        let text = random_text(&mut rng, 12);
        assert_eq!(tokenize(&text), legacy_tokenize(&text), "{text:?}");
        let analyzed = analyze_query(&text);
        assert_eq!(analyzed, legacy_remove_stopwords(legacy_tokenize(&text)), "{text:?}");
        for t in legacy_tokenize(&text) {
            assert_eq!(is_stopword(&t), legacy_is_stopword(&t));
        }
    }
}

#[test]
fn multi_field_analysis_equals_space_join() {
    let mut rng = Rng(42);
    for _ in 0..1000 {
        let fields: Vec<String> = (0..rng.below(4)).map(|_| random_text(&mut rng, 5)).collect();
        let joined = fields.join(" ");
        assert_eq!(analyze_document(&fields), analyze_query(&joined), "{fields:?}");
    }
}

#[test]
fn index_match_set_parity_with_legacy_natural_language_matcher() {
    let mut rng = Rng(7);
    let docs: Vec<Vec<String>> = (0..200)
        .map(|_| (0..1 + rng.below(3)).map(|_| random_text(&mut rng, 8)).collect())
        .collect();
    let index = FulltextIndex::from_documents(
        docs.iter().enumerate().map(|(i, fields)| (i as DocId, fields.iter())),
    );
    index.validate().unwrap();
    for _ in 0..300 {
        let q = random_text(&mut rng, 4);
        let query = FulltextQuery::parse(&q);
        if query.is_empty() {
            // Legacy Boolean contract: empty query matches everything. The
            // ranked contract: no candidates, score 0 (documented divergence
            // left for #6799 to reconcile at the SQL layer).
            assert!(index.candidates(&query).is_empty());
            continue;
        }
        let candidates: BTreeSet<DocId> = index.candidates(&query).into_iter().collect();
        for (i, fields) in docs.iter().enumerate() {
            let non_empty: Vec<String> = fields.iter().filter(|f| !f.is_empty()).cloned().collect();
            let legacy = !non_empty.is_empty() && legacy_natural_language_match(&q, &non_empty);
            assert_eq!(candidates.contains(&(i as DocId)), legacy, "query {q:?} doc {fields:?}");
            let score = index.score(&query, i as DocId, &Bm25Params::default());
            assert_eq!(score > 0.0, legacy);
        }
    }
}

// ============================================================================
// Postings and statistics
// ============================================================================

#[test]
fn basic_postings_and_stats() {
    let mut idx = FulltextIndex::new();
    assert!(idx.is_empty());
    assert_eq!(idx.avg_doc_length(), 0.0);
    assert!(!idx.insert_or_replace(10, ["Apple banana APPLE", "the cherry"]));
    assert!(!idx.insert_or_replace(5, ["banana"]));
    assert!(!idx.insert_or_replace(7, Vec::<&str>::new())); // all-NULL row
    idx.validate().unwrap();

    assert_eq!(idx.doc_count(), 3);
    assert_eq!(idx.doc_length(10), Some(4)); // apple banana apple cherry ("the" dropped)
    assert_eq!(idx.doc_length(5), Some(1));
    assert_eq!(idx.doc_length(7), Some(0));
    assert_eq!(idx.doc_length(99), None);
    assert_eq!(idx.total_doc_length(), 5);
    assert!((idx.avg_doc_length() - 5.0 / 3.0).abs() < 1e-15);
    assert_eq!(idx.term_count(), 3);
    assert_eq!(idx.doc_freq("banana"), 2);
    assert_eq!(idx.doc_freq("the"), 0);
    assert_eq!(idx.term_freq("apple", 10), 2);
    assert_eq!(idx.term_freq("apple", 5), 0);
    assert_eq!(
        idx.postings("banana"),
        [Posting { doc_id: 5, term_freq: 1 }, Posting { doc_id: 10, term_freq: 1 }]
    );
    assert_eq!(idx.doc_ids().collect::<Vec<_>>(), [5, 7, 10]);
    assert_eq!(idx.terms().collect::<Vec<_>>(), [("apple", 1), ("banana", 2), ("cherry", 1)]);
    assert_eq!(idx.doc_terms(10).unwrap(), [("apple", 2), ("banana", 1), ("cherry", 1)]);
    assert_eq!(idx.doc_terms(7).unwrap(), Vec::<(&str, u32)>::new());
    assert!(idx.approx_heap_bytes() > 0);
}

#[test]
fn replace_and_remove_update_stats_exactly_once() {
    let mut idx = FulltextIndex::new();
    idx.insert_or_replace(1, ["apple apple banana"]);
    idx.insert_or_replace(2, ["banana cherry"]);

    // Replace: old terms gone, new ones in, length/total updated once.
    assert!(idx.insert_or_replace(1, ["cherry durian"]));
    idx.validate().unwrap();
    assert_eq!(idx.doc_count(), 2);
    assert_eq!(idx.total_doc_length(), 4);
    assert_eq!(idx.doc_freq("apple"), 0);
    assert_eq!(idx.doc_freq("banana"), 1);
    assert_eq!(idx.doc_freq("cherry"), 2);

    // Replacing with identical content is idempotent.
    let before = idx.clone();
    assert!(idx.insert_or_replace(1, ["cherry durian"]));
    assert_eq!(idx, before);

    // Removing an absent id is a no-op.
    assert!(!idx.remove(42));
    assert_eq!(idx, before);

    assert!(idx.remove(2));
    assert!(!idx.remove(2)); // double delete
    idx.validate().unwrap();
    assert_eq!(idx.doc_count(), 1);
    assert_eq!(idx.total_doc_length(), 2);
    assert_eq!(idx.term_count(), 2);
    assert!(idx.postings("banana").is_empty());

    assert!(idx.remove(1));
    idx.validate().unwrap();
    assert!(idx.is_empty());
    assert_eq!(idx.term_count(), 0);
    assert_eq!(idx.total_doc_length(), 0);
    assert_eq!(idx, FulltextIndex::new());
}

#[test]
fn term_ids_are_recycled_and_equality_ignores_them() {
    let mut a = FulltextIndex::new();
    for i in 0..50u64 {
        a.insert_or_replace(i, [format!("term{i} shared")]);
    }
    for i in 0..50u64 {
        a.remove(i);
    }
    let slots_after_churn = a.terms.len();
    for i in 0..50u64 {
        a.insert_or_replace(i, [format!("other{i} shared")]);
    }
    a.validate().unwrap();
    assert_eq!(a.terms.len(), slots_after_churn, "free term ids must be reused");

    // Different insertion order => different term ids, same logical index.
    let b =
        FulltextIndex::from_documents((0..50u64).rev().map(|i| (i, [format!("other{i} shared")])));
    assert_eq!(a, b);
    let mut c = b.clone();
    c.insert_or_replace(3, ["other3 shared extra"]);
    assert_ne!(a, c);
}

/// Exhaustive reference: stores the analyzed tokens of every live document and
/// recomputes everything from scratch.
#[derive(Default)]
struct Oracle {
    docs: BTreeMap<DocId, Vec<String>>,
}

impl Oracle {
    fn avgdl(&self) -> f64 {
        let total: usize = self.docs.values().map(Vec::len).sum();
        if self.docs.is_empty() {
            0.0
        } else {
            total as f64 / self.docs.len() as f64
        }
    }

    fn df(&self, term: &str) -> usize {
        self.docs.values().filter(|t| t.iter().any(|x| x == term)).count()
    }

    fn score(&self, query: &FulltextQuery, doc: DocId, p: &Bm25Params) -> f64 {
        let Some(tokens) = self.docs.get(&doc) else { return 0.0 };
        let n = self.docs.len() as f64;
        let mut s = 0.0;
        for term in query.terms() {
            let tf = tokens.iter().filter(|t| *t == term).count() as f64;
            if tf == 0.0 {
                continue;
            }
            let df = self.df(term) as f64;
            let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
            let norm = p.k1() * (1.0 - p.b() + p.b() * tokens.len() as f64 / self.avgdl());
            s += idf * tf * (p.k1() + 1.0) / (tf + norm);
        }
        s
    }

    fn check(&self, idx: &FulltextIndex, queries: &[FulltextQuery]) {
        idx.validate().unwrap();
        assert_eq!(idx.doc_count(), self.docs.len());
        assert_eq!(
            idx.doc_ids().collect::<Vec<_>>(),
            self.docs.keys().copied().collect::<Vec<_>>()
        );
        let total: usize = self.docs.values().map(Vec::len).sum();
        assert_eq!(idx.total_doc_length(), total as u64);
        assert!((idx.avg_doc_length() - self.avgdl()).abs() < 1e-12);
        let mut vocab: BTreeMap<&str, Vec<Posting>> = BTreeMap::new();
        for (&id, tokens) in &self.docs {
            assert_eq!(idx.doc_length(id), Some(tokens.len() as u32));
            let mut counts: BTreeMap<&str, u32> = BTreeMap::new();
            for t in tokens {
                *counts.entry(t.as_str()).or_default() += 1;
            }
            for (t, tf) in counts {
                vocab.entry(t).or_default().push(Posting { doc_id: id, term_freq: tf });
            }
        }
        assert_eq!(
            idx.terms().map(|(t, _)| t).collect::<Vec<_>>(),
            vocab.keys().copied().collect::<Vec<_>>()
        );
        for (term, postings) in &vocab {
            assert_eq!(idx.postings(term), postings.as_slice(), "term {term:?}");
        }
        // Fresh rebuild is logically identical to the maintained index.
        let rebuilt =
            FulltextIndex::from_documents(self.docs.iter().map(|(&id, t)| (id, [t.join(" ")])));
        assert_eq!(&rebuilt, idx);

        for params in [Bm25Params::default(), Bm25Params::new(2.0, 0.3).unwrap()] {
            for q in queries {
                let results = idx.search(q, &params);
                let mut expected: Vec<ScoredDoc> = self
                    .docs
                    .keys()
                    .map(|&d| ScoredDoc { doc_id: d, score: self.score(q, d, &params) })
                    .filter(|s| s.score > 0.0)
                    .collect();
                expected.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.doc_id.cmp(&b.doc_id)));
                assert_eq!(results.len(), expected.len());
                for (r, e) in results.iter().zip(&expected) {
                    assert_eq!(r.doc_id, e.doc_id);
                    assert!((r.score - e.score).abs() <= 1e-12 * e.score.max(1.0));
                    // search and score agree bit-for-bit, and match the rebuild.
                    assert_eq!(r.score.to_bits(), idx.score(q, r.doc_id, &params).to_bits());
                    assert_eq!(r.score.to_bits(), rebuilt.score(q, r.doc_id, &params).to_bits());
                }
                assert_eq!(idx.candidates(q), {
                    let mut ids: Vec<DocId> = expected.iter().map(|s| s.doc_id).collect();
                    ids.sort_unstable();
                    ids
                });
            }
        }
    }
}

#[test]
fn randomized_mutations_match_exhaustive_oracle() {
    let mut rng = Rng(0x6796_6775);
    let mut idx = FulltextIndex::new();
    let mut oracle = Oracle::default();
    let queries: Vec<FulltextQuery> = [
        "apple",
        "quick lazy fox",
        "mysql data*",
        "the and",
        "中文 école",
        "cherry cherry dog",
        "nothing-indexed-here",
    ]
    .iter()
    .map(|q| FulltextQuery::parse(q))
    .collect();

    for step in 0..600 {
        let id = rng.below(60) as DocId;
        match rng.below(10) {
            0..=5 => {
                let fields: Vec<String> =
                    (0..rng.below(3)).map(|_| random_text(&mut rng, 10)).collect();
                let replaced = idx.insert_or_replace(id, &fields);
                assert_eq!(replaced, oracle.docs.contains_key(&id));
                oracle.docs.insert(id, analyze_document(&fields));
            }
            _ => {
                assert_eq!(idx.remove(id), oracle.docs.remove(&id).is_some());
            }
        }
        if step % 25 == 0 {
            oracle.check(&idx, &queries);
        }
    }
    oracle.check(&idx, &queries);
    // Drain everything: no residue.
    for id in 0..60 {
        idx.remove(id);
    }
    idx.validate().unwrap();
    assert_eq!(idx, FulltextIndex::new());
    assert_eq!(idx.term_count(), 0);
}

// ============================================================================
// BM25
// ============================================================================

fn small_corpus() -> FulltextIndex {
    FulltextIndex::from_documents([
        (1, ["apple banana apple"]),
        (2, ["banana cherry"]),
        (3, ["cherry durian elderberry fig"]),
    ])
}

const EPS: f64 = 1e-12;

#[test]
fn bm25_hand_computed_values() {
    let idx = small_corpus();
    let p = Bm25Params::default();
    // N = 3, Σ|D| = 9, avgdl = 3.
    assert_eq!(idx.avg_doc_length(), 3.0);

    // "apple": df=1, idf = ln(1 + 2.5/1.5) = ln(8/3).
    // d1: tf=2, |D|=avgdl → norm = k1 = 1.2; 2·2.2/(2+1.2) = 1.375.
    let q = FulltextQuery::parse("apple");
    assert!((idx.idf("apple") - (8.0f64 / 3.0).ln()).abs() < EPS);
    let s1 = idx.score(&q, 1, &p);
    assert!((s1 - 1.375 * (8.0f64 / 3.0).ln()).abs() < EPS);
    assert!((s1 - 1.3486402228911234).abs() < EPS);
    assert_eq!(idx.score(&q, 2, &p), 0.0);
    assert_eq!(idx.score(&q, 3, &p), 0.0);

    // "banana cherry": both df=2, idf = ln(1 + 1.5/2.5) = ln(1.6).
    // d1 (|D|=3, banana tf1): 2.2/(1 + 1.2)                 = 1.0
    // d2 (|D|=2, both tf1):   2 · 2.2/(1 + 1.2·(0.25+0.5)) = 2 · 2.2/1.9
    // d3 (|D|=4, cherry tf1): 2.2/(1 + 1.2·(0.25+1.0))     = 0.88
    let q = FulltextQuery::parse("banana cherry");
    let idf = 1.6f64.ln();
    let got = idx.search(&q, &p);
    assert_eq!(got.iter().map(|s| s.doc_id).collect::<Vec<_>>(), [2, 1, 3]);
    assert!((got[0].score - 2.0 * 2.2 / 1.9 * idf).abs() < EPS);
    assert!((got[0].score - 1.088429457200651).abs() < EPS);
    assert!((got[1].score - idf).abs() < EPS);
    assert!((got[1].score - 0.47000362924573563).abs() < EPS);
    assert!((got[2].score - 0.88 * idf).abs() < EPS);
    assert!((got[2].score - 0.4136031937362474).abs() < EPS);
}

#[test]
fn bm25_repeated_query_terms_collapse() {
    let idx = small_corpus();
    let p = Bm25Params::default();
    let once = idx.search(&FulltextQuery::parse("apple"), &p);
    let twice = idx.search(&FulltextQuery::parse("Apple APPLE apple, the"), &p);
    assert_eq!(once, twice);
    assert_eq!(FulltextQuery::parse("b-anana banana Banana").terms(), ["anana", "banana"]);
}

#[test]
fn bm25_edge_cases_score_zero() {
    let p = Bm25Params::default();
    let empty = FulltextIndex::new();
    let q = FulltextQuery::parse("apple");
    assert!(empty.search(&q, &p).is_empty());
    assert_eq!(empty.score(&q, 1, &p), 0.0);
    assert_eq!(empty.idf("apple"), 0.0);

    let idx = small_corpus();
    for text in ["", "   ", "the and of", "ab cd", "!!!"] {
        let q = FulltextQuery::parse(text);
        assert!(q.is_empty(), "{text:?}");
        assert!(idx.search(&q, &p).is_empty());
        assert!(idx.candidates(&q).is_empty());
        assert_eq!(idx.score(&q, 1, &p), 0.0);
    }
    // Unknown doc id and unknown term.
    assert_eq!(idx.score(&FulltextQuery::parse("apple"), 99, &p), 0.0);
    assert!(idx.search(&FulltextQuery::parse("zebra"), &p).is_empty());

    // Zero-length documents count toward N and avgdl but never match.
    let mut z = small_corpus();
    z.insert_or_replace(4, ["the of and"]);
    z.insert_or_replace(5, Vec::<String>::new());
    assert_eq!(z.doc_count(), 5);
    assert_eq!(z.avg_doc_length(), 9.0 / 5.0);
    let results = z.search(&FulltextQuery::parse("banana cherry apple"), &p);
    assert!(results.iter().all(|r| r.doc_id <= 3 && r.score.is_finite() && r.score > 0.0));
    assert_eq!(z.score(&FulltextQuery::parse("banana"), 4, &p), 0.0);
}

#[test]
fn bm25_scores_finite_positive_even_for_ubiquitous_terms() {
    // A term in every document still has positive IDF in this variant.
    let idx = FulltextIndex::from_documents((0..100u64).map(|i| (i, ["common"])));
    let p = Bm25Params::default();
    let r = idx.search(&FulltextQuery::parse("common"), &p);
    assert_eq!(r.len(), 100);
    assert!(r.iter().all(|s| s.score.is_finite() && s.score > 0.0));
    // All equal → ordered by ascending doc id.
    assert_eq!(r.iter().map(|s| s.doc_id).collect::<Vec<_>>(), (0..100).collect::<Vec<_>>());
}

#[test]
fn bm25_reference_corpus_ordering() {
    // Term-frequency saturation, length normalisation, rare vs common.
    let idx = FulltextIndex::from_documents(
        [
            // Saturation group: equal length (6), different tf of "kiwi".
            (10, "kiwi filler1 filler2 filler3 filler4 filler5"),
            (11, "kiwi kiwi kiwi kiwi kiwi filler6"),
            // Length group: same tf of "mango", different lengths.
            (20, "mango short"),
            (21, "mango long1 long2 long3 long4 long5 long6 long7 long8 long9"),
            // Rare vs common: "lime" in one doc, "pear" in many.
            (30, "lime alpha"),
            (31, "pear beta"),
            (32, "pear gamma"),
            (33, "pear delta"),
            (34, "pear epsilon"),
        ]
        .map(|(id, text)| (id, [text])),
    );
    let p = Bm25Params::default();
    let s = |q: &str, d: DocId| idx.score(&FulltextQuery::parse(q), d, &p);

    // Saturation: 5x the occurrences is better, but far less than 5x the
    // score, and each extra occurrence adds less than the previous one.
    let (one, five) = (s("kiwi", 10), s("kiwi", 11));
    assert!(five > one && five < 2.5 * one, "one={one} five={five}");
    let tf_curve: Vec<f64> = (1..=5u64)
        .map(|tf| {
            let doc = vec!["kiwi"; tf as usize].join(" ") + &" pad".repeat(6 - tf as usize);
            let mut probe = idx.clone();
            probe.insert_or_replace(99, [doc]);
            probe.score(&FulltextQuery::parse("kiwi"), 99, &p)
        })
        .collect();
    for w in tf_curve.windows(3) {
        assert!(w[1] - w[0] > w[2] - w[1], "diminishing returns: {tf_curve:?}");
    }
    // Upper bound: tf contribution never exceeds idf·(k1+1).
    assert!(five < idx.idf("kiwi") * (p.k1() + 1.0));

    // Length normalisation: shorter doc ranks higher with b>0, equal with b=0.
    assert!(s("mango", 20) > s("mango", 21));
    let flat = Bm25Params::new(1.2, 0.0).unwrap();
    let q = FulltextQuery::parse("mango");
    assert_eq!(idx.score(&q, 20, &flat), idx.score(&q, 21, &flat));

    // Rare beats common at equal tf and length.
    assert!(idx.idf("lime") > idx.idf("pear"));
    let ranked = idx.search(&FulltextQuery::parse("lime pear"), &p);
    assert_eq!(ranked.iter().map(|r| r.doc_id).collect::<Vec<_>>(), [30, 31, 32, 33, 34]);

    // k1 = 0 disables tf: score = idf for any tf.
    let binary = Bm25Params::new(0.0, 0.75).unwrap();
    let q = FulltextQuery::parse("kiwi");
    assert!((idx.score(&q, 10, &binary) - idx.idf("kiwi")).abs() < EPS);
    assert!((idx.score(&q, 11, &binary) - idx.idf("kiwi")).abs() < EPS);
}

#[test]
fn bm25_params_validation() {
    let d = Bm25Params::default();
    assert_eq!((d.k1(), d.b()), (1.2, 0.75));
    assert!(Bm25Params::new(0.0, 0.0).is_ok());
    assert!(Bm25Params::new(3.0, 1.0).is_ok());
    for (k1, b) in [
        (-0.1, 0.5),
        (1.2, -0.1),
        (1.2, 1.1),
        (f64::NAN, 0.5),
        (f64::INFINITY, 0.5),
        (1.2, f64::NAN),
    ] {
        let err = Bm25Params::new(k1, b).unwrap_err();
        assert!(err.to_string().contains("invalid BM25 parameters"));
    }
}

#[test]
fn out_of_order_and_wide_doc_ids() {
    let mut idx = FulltextIndex::new();
    for id in [u64::MAX, 0, 1 << 40, 7, 3, u64::MAX - 1] {
        idx.insert_or_replace(id, ["shared token"]);
    }
    idx.validate().unwrap();
    let ids: Vec<DocId> = idx.postings("shared").iter().map(|p| p.doc_id).collect();
    assert_eq!(ids, [0, 3, 7, 1 << 40, u64::MAX - 1, u64::MAX]);
    idx.remove(7);
    idx.remove(u64::MAX);
    idx.validate().unwrap();
    assert_eq!(idx.doc_freq("token"), 4);
}
