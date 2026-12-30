//! IVFFlat (Inverted File with Flat quantization) index for approximate nearest neighbor search
//!
//! This implements the IVFFlat algorithm:
//! 1. Partition vectors into clusters using k-means
//! 2. At query time, find the nearest cluster(s) and search only those
//!
//! Parameters:
//! - `lists`: Number of clusters (default 100)
//! - `probes`: Number of clusters to search at query time (default 1)

use std::{cmp::Ordering, collections::BinaryHeap};

use vibesql_ast::VectorDistanceMetric;

use super::distance::{compute_distance, l2_distance};

/// IVFFlat index structure for approximate nearest neighbor search
#[derive(Debug, Clone)]
pub struct IVFFlatIndex {
    /// Cluster centroids - shape: (num_lists, dimensions)
    centroids: Vec<Vec<f64>>,
    /// Inverted lists - for each cluster, store (row_id, vector) pairs
    inverted_lists: Vec<Vec<(usize, Vec<f64>)>>,
    /// Distance metric used for similarity calculations
    metric: VectorDistanceMetric,
    /// Number of dimensions in each vector
    dimensions: usize,
    /// Number of probes (clusters to search) at query time
    probes: usize,
    /// Whether the index has been trained (has valid centroids)
    trained: bool,
}

/// Result entry for nearest neighbor search
#[derive(Clone)]
struct SearchResult {
    row_id: usize,
    distance: f64,
}

impl PartialEq for SearchResult {
    fn eq(&self, other: &Self) -> bool {
        self.distance == other.distance
    }
}

impl Eq for SearchResult {}

impl PartialOrd for SearchResult {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SearchResult {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reverse ordering for max-heap (we want smallest distances at top)
        other.distance.partial_cmp(&self.distance).unwrap_or(Ordering::Equal)
    }
}

impl IVFFlatIndex {
    /// Create a new IVFFlat index with the specified parameters
    pub fn new(dimensions: usize, num_lists: u32, metric: VectorDistanceMetric) -> Self {
        Self {
            centroids: Vec::with_capacity(num_lists as usize),
            inverted_lists: vec![Vec::new(); num_lists as usize],
            metric,
            dimensions,
            probes: 1, // Default to searching 1 cluster
            trained: false,
        }
    }

    /// Set the number of probes for query time
    pub fn set_probes(&mut self, probes: usize) {
        self.probes = probes.max(1);
    }

    /// Get the number of probes
    pub fn probes(&self) -> usize {
        self.probes
    }

    /// Get the metric used by this index
    pub fn metric(&self) -> VectorDistanceMetric {
        self.metric
    }

    /// Get the number of lists (clusters)
    pub fn num_lists(&self) -> usize {
        self.inverted_lists.len()
    }

    /// Get the number of dimensions of vectors in this index
    pub fn dimensions(&self) -> usize {
        self.dimensions
    }

    /// Check if the index is trained
    pub fn is_trained(&self) -> bool {
        self.trained
    }

    /// Build/train the index from a set of vectors
    ///
    /// This performs k-means clustering to find centroids, then assigns
    /// each vector to its nearest cluster.
    pub fn build(&mut self, vectors: Vec<(usize, Vec<f64>)>) -> Result<(), String> {
        if vectors.is_empty() {
            self.trained = true;
            return Ok(());
        }

        let num_lists = self.inverted_lists.len();

        // Validate dimensions
        for (row_id, vec) in &vectors {
            if vec.len() != self.dimensions {
                return Err(format!(
                    "Vector at row {} has {} dimensions, expected {}",
                    row_id,
                    vec.len(),
                    self.dimensions
                ));
            }
        }

        // Run k-means to find centroids
        self.centroids = self.kmeans_clustering(&vectors, num_lists)?;

        // Clear existing inverted lists
        for list in &mut self.inverted_lists {
            list.clear();
        }

        // Assign each vector to its nearest centroid
        for (row_id, vector) in vectors {
            let nearest_list = self.find_nearest_centroid(&vector);
            self.inverted_lists[nearest_list].push((row_id, vector));
        }

        self.trained = true;
        Ok(())
    }

    /// Insert a single vector into the index
    pub fn insert(&mut self, row_id: usize, vector: Vec<f64>) -> Result<(), String> {
        if vector.len() != self.dimensions {
            return Err(format!(
                "Vector has {} dimensions, expected {}",
                vector.len(),
                self.dimensions
            ));
        }

        if !self.trained || self.centroids.is_empty() {
            // Index not trained yet - just store in first list
            // The index should be rebuilt after sufficient data is added
            self.inverted_lists[0].push((row_id, vector));
        } else {
            let nearest_list = self.find_nearest_centroid(&vector);
            self.inverted_lists[nearest_list].push((row_id, vector));
        }

        Ok(())
    }

    /// Remove a vector from the index
    pub fn remove(&mut self, row_id: usize) {
        for list in &mut self.inverted_lists {
            list.retain(|(id, _)| *id != row_id);
        }
    }

    /// Perform approximate nearest neighbor search
    ///
    /// Returns the row IDs of the k nearest neighbors, ordered by distance
    pub fn search(&self, query: &[f64], k: usize) -> Result<Vec<(usize, f64)>, String> {
        if query.len() != self.dimensions {
            return Err(format!(
                "Query has {} dimensions, expected {}",
                query.len(),
                self.dimensions
            ));
        }

        if !self.trained || self.centroids.is_empty() {
            // Not trained - do exhaustive search on all vectors
            return self.exhaustive_search(query, k);
        }

        // Find the nearest `probes` centroids
        let nearest_centroids = self.find_nearest_centroids(query, self.probes);

        // Search only the selected lists
        let mut heap: BinaryHeap<SearchResult> = BinaryHeap::new();

        for list_idx in nearest_centroids {
            for (row_id, vector) in &self.inverted_lists[list_idx] {
                let distance = compute_distance(self.metric, query, vector);

                if heap.len() < k {
                    heap.push(SearchResult { row_id: *row_id, distance });
                } else if let Some(worst) = heap.peek() {
                    if distance < worst.distance {
                        heap.pop();
                        heap.push(SearchResult { row_id: *row_id, distance });
                    }
                }
            }
        }

        // Convert heap to sorted results
        let mut results: Vec<_> = heap.into_iter().map(|r| (r.row_id, r.distance)).collect();
        results.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(Ordering::Equal));

        Ok(results)
    }

    /// Perform exhaustive search (when index is not trained)
    fn exhaustive_search(&self, query: &[f64], k: usize) -> Result<Vec<(usize, f64)>, String> {
        let mut heap: BinaryHeap<SearchResult> = BinaryHeap::new();

        for list in &self.inverted_lists {
            for (row_id, vector) in list {
                let distance = compute_distance(self.metric, query, vector);

                if heap.len() < k {
                    heap.push(SearchResult { row_id: *row_id, distance });
                } else if let Some(worst) = heap.peek() {
                    if distance < worst.distance {
                        heap.pop();
                        heap.push(SearchResult { row_id: *row_id, distance });
                    }
                }
            }
        }

        let mut results: Vec<_> = heap.into_iter().map(|r| (r.row_id, r.distance)).collect();
        results.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(Ordering::Equal));

        Ok(results)
    }

    /// Find the index of the nearest centroid to a vector
    fn find_nearest_centroid(&self, vector: &[f64]) -> usize {
        let mut best_idx = 0;
        let mut best_dist = f64::INFINITY;

        for (idx, centroid) in self.centroids.iter().enumerate() {
            let dist = compute_distance(self.metric, vector, centroid);
            if dist < best_dist {
                best_dist = dist;
                best_idx = idx;
            }
        }

        best_idx
    }

    /// Find the indices of the k nearest centroids
    fn find_nearest_centroids(&self, vector: &[f64], k: usize) -> Vec<usize> {
        let mut distances: Vec<(usize, f64)> = self
            .centroids
            .iter()
            .enumerate()
            .map(|(idx, centroid)| (idx, compute_distance(self.metric, vector, centroid)))
            .collect();

        distances.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(Ordering::Equal));

        distances.into_iter().take(k.min(self.centroids.len())).map(|(idx, _)| idx).collect()
    }

    /// Perform k-means clustering to find centroids
    fn kmeans_clustering(
        &self,
        vectors: &[(usize, Vec<f64>)],
        k: usize,
    ) -> Result<Vec<Vec<f64>>, String> {
        let n = vectors.len();

        if n == 0 {
            return Ok(Vec::new());
        }

        // Use fewer clusters if we don't have enough data points
        let actual_k = k.min(n);

        if actual_k == 0 {
            return Ok(Vec::new());
        }

        // Initialize centroids using k-means++ initialization
        let mut centroids = self.kmeans_plusplus_init(vectors, actual_k);

        // Run Lloyd's algorithm for a fixed number of iterations
        const MAX_ITERATIONS: usize = 50;
        const CONVERGENCE_THRESHOLD: f64 = 1e-6;

        for _ in 0..MAX_ITERATIONS {
            // Assign each vector to nearest centroid
            let mut assignments = vec![Vec::new(); actual_k];

            for (_, vector) in vectors {
                let mut best_idx = 0;
                let mut best_dist = f64::INFINITY;

                for (idx, centroid) in centroids.iter().enumerate() {
                    let dist = compute_distance(self.metric, vector, centroid);
                    if dist < best_dist {
                        best_dist = dist;
                        best_idx = idx;
                    }
                }

                assignments[best_idx].push(vector);
            }

            // Compute new centroids
            let mut new_centroids = Vec::with_capacity(actual_k);
            let mut max_shift = 0.0f64;

            for (idx, assigned) in assignments.iter().enumerate() {
                if assigned.is_empty() {
                    // Keep old centroid if no vectors assigned
                    new_centroids.push(centroids[idx].clone());
                } else {
                    // Compute mean of assigned vectors
                    let mut new_centroid = vec![0.0; self.dimensions];
                    for vector in assigned {
                        for (i, val) in vector.iter().enumerate() {
                            new_centroid[i] += val;
                        }
                    }
                    for val in &mut new_centroid {
                        *val /= assigned.len() as f64;
                    }

                    // Track convergence
                    let shift = l2_distance(&centroids[idx], &new_centroid);
                    max_shift = max_shift.max(shift);

                    new_centroids.push(new_centroid);
                }
            }

            centroids = new_centroids;

            // Check for convergence
            if max_shift < CONVERGENCE_THRESHOLD {
                break;
            }
        }

        Ok(centroids)
    }

    /// Initialize centroids using k-means++ algorithm
    fn kmeans_plusplus_init(&self, vectors: &[(usize, Vec<f64>)], k: usize) -> Vec<Vec<f64>> {
        let n = vectors.len();
        if n == 0 || k == 0 {
            return Vec::new();
        }

        let mut centroids = Vec::with_capacity(k);
        let mut used_indices = std::collections::HashSet::new();

        // Choose first centroid randomly (use first vector for determinism)
        centroids.push(vectors[0].1.clone());
        used_indices.insert(0);

        // Choose remaining centroids
        for _ in 1..k {
            // Compute squared distances to nearest centroid for each point
            let distances: Vec<f64> = vectors
                .iter()
                .map(|(_, v)| {
                    centroids.iter().map(|c| l2_distance(v, c)).fold(f64::INFINITY, f64::min)
                })
                .collect();

            // Find the point with maximum distance to nearest centroid
            let (max_idx, _) = distances
                .iter()
                .enumerate()
                .filter(|(idx, _)| !used_indices.contains(idx))
                .max_by(|(_, a), (_, b)| a.partial_cmp(b).unwrap_or(Ordering::Equal))
                .unwrap_or((0, &0.0));

            centroids.push(vectors[max_idx].1.clone());
            used_indices.insert(max_idx);
        }

        centroids
    }

    /// Get total number of vectors in the index
    pub fn len(&self) -> usize {
        self.inverted_lists.iter().map(|l| l.len()).sum()
    }

    /// Check if the index is empty
    pub fn is_empty(&self) -> bool {
        self.inverted_lists.iter().all(|l| l.is_empty())
    }

    /// Get all row IDs stored in the index
    pub fn all_row_ids(&self) -> Vec<usize> {
        self.inverted_lists.iter().flat_map(|list| list.iter().map(|(row_id, _)| *row_id)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ivfflat_basic() {
        let mut index = IVFFlatIndex::new(3, 2, VectorDistanceMetric::L2);

        // Build index with some vectors
        let vectors = vec![
            (0, vec![1.0, 0.0, 0.0]),
            (1, vec![0.0, 1.0, 0.0]),
            (2, vec![0.0, 0.0, 1.0]),
            (3, vec![1.0, 1.0, 0.0]),
        ];

        index.build(vectors).unwrap();
        assert!(index.is_trained());
        assert_eq!(index.len(), 4);
    }

    #[test]
    fn test_ivfflat_search_l2() {
        let mut index = IVFFlatIndex::new(2, 2, VectorDistanceMetric::L2);

        let vectors = vec![
            (0, vec![0.0, 0.0]),
            (1, vec![1.0, 0.0]),
            (2, vec![0.0, 1.0]),
            (3, vec![1.0, 1.0]),
        ];

        index.build(vectors).unwrap();
        index.set_probes(2); // Search all clusters for exact results

        // Search near origin - should find (0,0) first
        let results = index.search(&[0.1, 0.1], 2).unwrap();
        assert!(!results.is_empty());
        assert_eq!(results[0].0, 0); // (0,0) should be closest
    }

    #[test]
    fn test_ivfflat_search_cosine() {
        let mut index = IVFFlatIndex::new(2, 2, VectorDistanceMetric::Cosine);

        let vectors = vec![
            (0, vec![1.0, 0.0]),
            (1, vec![0.0, 1.0]),
            (2, vec![0.707, 0.707]), // 45 degrees
        ];

        index.build(vectors).unwrap();
        index.set_probes(2);

        // Search for vector similar to (1, 0) - should find it first
        let results = index.search(&[1.0, 0.1], 2).unwrap();
        assert!(!results.is_empty());
        assert_eq!(results[0].0, 0);
    }

    #[test]
    fn test_ivfflat_search_scores_per_metric() {
        use VectorDistanceMetric::{Cosine, InnerProduct, L2};

        // (metric, stored, query, expected score)
        let cases = [
            (L2, [3.0, 4.0], [1.0, 0.0], 20.0_f64.sqrt()),
            (Cosine, [3.0, 4.0], [1.0, 0.0], 0.4),
            (InnerProduct, [3.0, 4.0], [1.0, 0.0], -3.0),
            (Cosine, [3.0, 4.0], [0.0, 0.0], 1.0),
            (Cosine, [0.0, 0.0], [1.0, 0.0], 1.0),
        ];

        for (metric, stored, query, expected) in cases {
            // `insert` alone leaves the index untrained (exhaustive search);
            // `build` trains it (centroid-probing search).
            let mut untrained = IVFFlatIndex::new(2, 1, metric);
            untrained.insert(0, stored.to_vec()).unwrap();
            let mut trained = IVFFlatIndex::new(2, 1, metric);
            trained.build(vec![(0, stored.to_vec())]).unwrap();

            for index in [untrained, trained] {
                let results = index.search(&query, 1).unwrap();
                assert_eq!(results.len(), 1);
                assert!(
                    (results[0].1 - expected).abs() < 1e-12,
                    "{metric:?} {stored:?} {query:?}: got {}, expected {expected}",
                    results[0].1
                );
            }
        }
    }

    #[test]
    fn test_ivfflat_kmeans_seeding_uses_l2() {
        let index = IVFFlatIndex::new(2, 2, VectorDistanceMetric::Cosine);
        let vectors = vec![(0, vec![1.0, 0.0]), (1, vec![10.0, 0.0]), (2, vec![0.0, 1.0])];

        // The second seed is the farthest point by L2 ([10, 0]), not by the
        // configured cosine metric ([0, 1]).
        let seeds = index.kmeans_plusplus_init(&vectors, 2);
        assert_eq!(seeds, vec![vec![1.0, 0.0], vec![10.0, 0.0]]);
    }

    #[test]
    fn test_ivfflat_insert_remove() {
        let mut index = IVFFlatIndex::new(2, 2, VectorDistanceMetric::L2);

        let vectors = vec![(0, vec![0.0, 0.0]), (1, vec![1.0, 1.0])];

        index.build(vectors).unwrap();
        assert_eq!(index.len(), 2);

        // Insert new vector
        index.insert(2, vec![0.5, 0.5]).unwrap();
        assert_eq!(index.len(), 3);

        // Remove vector
        index.remove(1);
        assert_eq!(index.len(), 2);
    }

    #[test]
    fn test_ivfflat_empty_index() {
        let mut index = IVFFlatIndex::new(3, 4, VectorDistanceMetric::L2);

        index.build(vec![]).unwrap();
        assert!(index.is_trained());
        assert!(index.is_empty());

        let results = index.search(&[1.0, 2.0, 3.0], 5).unwrap();
        assert!(results.is_empty());
    }
}
