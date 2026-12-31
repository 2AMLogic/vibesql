//! Vector distance functions shared by the HNSW and IVFFlat indexes.
//!
//! Smaller values always mean "more similar". SQL-level vector operators are
//! evaluated separately by the executor.

use vibesql_ast::VectorDistanceMetric;

/// Compute distance between two vectors based on the given metric
pub(super) fn compute_distance(metric: VectorDistanceMetric, a: &[f64], b: &[f64]) -> f64 {
    match metric {
        VectorDistanceMetric::L2 => l2_distance(a, b),
        VectorDistanceMetric::Cosine => cosine_distance(a, b),
        VectorDistanceMetric::InnerProduct => inner_product_distance(a, b),
    }
}

/// Compute L2 (Euclidean) distance
#[inline]
pub(super) fn l2_distance(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b.iter()).map(|(x, y)| (x - y).powi(2)).sum::<f64>().sqrt()
}

/// Compute cosine distance (1 - cosine similarity)
#[inline]
fn cosine_distance(a: &[f64], b: &[f64]) -> f64 {
    let dot: f64 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let norm_a: f64 = a.iter().map(|x| x.powi(2)).sum::<f64>().sqrt();
    let norm_b: f64 = b.iter().map(|x| x.powi(2)).sum::<f64>().sqrt();

    if norm_a == 0.0 || norm_b == 0.0 {
        1.0 // Max distance for zero vectors
    } else {
        1.0 - (dot / (norm_a * norm_b))
    }
}

/// Compute inner product distance (negative inner product for distance ordering)
#[inline]
fn inner_product_distance(a: &[f64], b: &[f64]) -> f64 {
    // For inner product, larger values are more similar
    // So we negate to make it a distance (smaller = more similar)
    -a.iter().zip(b.iter()).map(|(x, y)| x * y).sum::<f64>()
}
