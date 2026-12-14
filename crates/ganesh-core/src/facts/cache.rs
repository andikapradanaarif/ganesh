//! Bounded thread-safe embedding caches shared by the write and read
//! paths. Write-side object candidates and read-side projected fact texts
//! use deliberately distinct pools so neither fan-out evicts the other;
//! entries are exact model outputs keyed by model identity, so caching can
//! never alter matching or scoring semantics.

use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex};

/// Bounded thread-safe object-text embedding cache. Consolidation writes in
/// one entity slot share a small object vocabulary, but the write path embeds
/// candidate object texts on every write; caching by (model, object_text)
/// collapses the resulting O(N^2) inference storm to one inference per
/// distinct object text per process. Entries are exact model outputs, so
/// duplicate-matching semantics are bit-for-bit unchanged.
#[derive(Default)]
pub(crate) struct ObjectEmbeddingCache {
    pub(crate) entries: HashMap<(String, String), Vec<f32>>,
    fifo: VecDeque<(String, String)>,
}

impl ObjectEmbeddingCache {
    fn insert(&mut self, key: (String, String), vector: Vec<f32>) {
        // Another writer may have filled this miss during inference.
        if self.entries.contains_key(&key) { return; }
        if self.entries.len() == OBJECT_EMBEDDING_CACHE_CAP {
            self.entries.remove(&self.fifo.pop_front().expect("full FIFO"));
        }
        self.fifo.push_back(key.clone());
        self.entries.insert(key, vector);
    }
}

pub(crate) static OBJECT_CACHE: LazyLock<Mutex<ObjectEmbeddingCache>> = LazyLock::new(Default::default);

/// Separate bounded FIFO cache for caller-visible projected fact semantic
/// embeddings. Projections are keyed by their exact semantic text, which
/// already contains the visible tag projection, so entries survive any
/// number of unrelated revocations while a projection change (or a model
/// identity change, via the key prefix) can never reuse an incompatible
/// vector. The cache is deliberately distinct from the write-path object
/// cache: projected read-side texts share little vocabulary with write-side
/// object candidates, and one pool must not evict the other.
static PROJECTED_FACT_CACHE: LazyLock<Mutex<ObjectEmbeddingCache>> = LazyLock::new(Default::default);

/// Embed caller-visible fact semantic texts with cross-query reuse. The
/// model-and-format key (`<model>|fact-semantic-v3`) matches the durable
/// embedding watermark format, so a model swap invalidates projections
/// exactly as it invalidates stored vectors. Returns None when inference is
/// unavailable or fails — callers treat that as "no dense evidence" and must
/// never fall back to the stale durable union vector. Empty input returns an
/// empty vector without invoking inference (so `embed_batch` is never called
/// with an empty slice).
pub(crate) fn cached_projected_fact_embeddings(texts: &[String]) -> Option<Vec<Vec<f32>>> {
    cached_object_embeddings(
        &PROJECTED_FACT_CACHE,
        format!("{}|fact-semantic-v3", crate::embed::model_hash()),
        texts,
        crate::embed::embed_batch,
    )
}

pub(crate) const OBJECT_EMBEDDING_CACHE_CAP: usize = 8192;

/// Embed object texts with cross-write reuse. Cache misses are embedded in
/// one deduplicated batch and inserted; the returned vectors match the input
/// order exactly. Returns None when the embedder is unavailable or inference
/// fails, exactly like a direct embed_batch call.
pub(super) fn cached_object_embeddings(
    cache: &Mutex<ObjectEmbeddingCache>, model: String, texts: &[String],
    embed: impl FnOnce(&[String]) -> Option<Vec<Vec<f32>>>,
) -> Option<Vec<Vec<f32>>> {
    if texts.is_empty() {
        return Some(Vec::new());
    }
    if model.is_empty() {
        return None;
    }
    let mut vectors: Vec<Option<Vec<f32>>> = vec![None; texts.len()];
    let mut misses: Vec<String> = Vec::new();
    {
        let cache = cache.lock().ok()?;
        let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for (i, text) in texts.iter().enumerate() {
            if let Some(v) = cache.entries.get(&(model.clone(), text.clone())) {
                vectors[i] = Some(v.clone());
            } else if seen.insert(text.as_str()) {
                misses.push(text.clone());
            }
        }
    }
    if !misses.is_empty() {
        let embedded = embed(&misses)?;
        if embedded.len() != misses.len() {
            return None;
        }
        // Never cache malformed vectors: empty output or a width mismatch
        // against the active model is an inference failure, not a cacheable
        // result. Returning None degrades the caller exactly like unavailable
        // inference; crucially, callers must never substitute the durable
        // union vector for a failed projected embedding.
        let dim = crate::embed::model_dim();
        if embedded.iter().any(|v| v.is_empty() || (dim > 0 && v.len() != dim)) {
            return None;
        }
        let mut cache = cache.lock().ok()?;
        let mut miss_map = HashMap::new();
        for (text, vector) in misses.iter().zip(embedded) {
            cache.insert((model.clone(), text.clone()), vector.clone());
            miss_map.insert(text.clone(), vector);
        }
        for (i, text) in texts.iter().enumerate() {
            if vectors[i].is_none() {
                vectors[i] = miss_map.get(text).cloned();
            }
        }
    }
    vectors.into_iter().collect::<Option<Vec<_>>>()
}

