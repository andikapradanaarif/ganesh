//! Bounded generation-keyed search response cache (issue #228).
//!
//! A repeated identical query against an unmutated store is pure recompute:
//! same candidates, same rerank scores, same verdicts — cross-encoder and QA
//! inference included. This cache keys responses on everything a response
//! can depend on, so a hit is bit-identical to recomputation BY CONSTRUCTION
//! rather than by TTL guesswork:
//!
//! - `(store_generation, pragma_data_version)` — same-connection content
//!   mutations bump the generation; external-connection commits advance the
//!   data version. Any write, correction, withdrawal, revocation or deletion
//!   therefore invalidates instantly, with no propagation delay.
//! - `sorted_resolved_projects` — the credential-resolved visibility set.
//!   Cross-project reads can never share an entry, so the cache is not a
//!   confused-deputy side channel. Raw bearer keys are never key material
//!   (and never logged): only the resolved project list they produce.
//! - `query, as_of, query_scope, top_k` — the request semantics.
//! - active model identities — a backend swap (cascade install, override)
//!   produces different keys.
//!
//! What the cache deliberately does NOT suppress: delivery telemetry. Usage
//! events are recorded by the handler OUTSIDE this cache boundary, so a hit
//! writes exactly the same `usage_events` rows a miss would — audit and
//! value accounting are cache-invariant. Usage rows are never read by the
//! retrieval path (verified: only the owner inspection API reads them), so
//! recording them cannot invalidate entries either.
//!
//! FIFO eviction at 256 entries: staleness is impossible by key design, so
//! eviction is pure memory bounding — order of insertion, no LRU complexity.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

#[derive(Hash, PartialEq, Eq, Clone)]
pub(crate) struct QueryKey {
    gen: u64,
    data_version: i64,
    query: String,
    projects: Vec<String>,
    as_of: String,
    scope: String,
    top_k: usize,
    models: String,
}

impl QueryKey {
    pub(crate) fn new(
        token: (u64, i64),
        query: &str,
        projects: &[String],
        as_of: &str,
        scope: &str,
        top_k: usize,
        models: &str,
    ) -> Self {
        let mut sorted: Vec<String> = projects.to_vec();
        sorted.sort();
        sorted.dedup();
        QueryKey {
            gen: token.0,
            data_version: token.1,
            query: query.to_string(),
            // Injective key material (PR #229 review): the project list is
            // hashed as a sequence, never joined — a join separator that can
            // also appear inside a project name would collide distinct
            // visibility sets (["a,b"] vs ["a","b"]) and leak cached private
            // results across credentials.
            projects: sorted,
            as_of: as_of.to_string(),
            scope: scope.to_string(),
            top_k,
            models: models.to_string(),
        }
    }
}

const CAPACITY: usize = 256;

pub struct QueryCache {
    inner: Mutex<(HashMap<QueryKey, ganesh_core::types::SearchResponse>, VecDeque<QueryKey>)>,
    hits: std::sync::atomic::AtomicU64,
    misses: std::sync::atomic::AtomicU64,
}

impl QueryCache {
    pub(crate) fn new() -> Self {
        QueryCache {
            inner: Mutex::new((HashMap::new(), VecDeque::new())),
            hits: std::sync::atomic::AtomicU64::new(0),
            misses: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Poison-tolerant like the store lock: a panicking writer must not
    /// permanently wedge search. A dropped-inconsistency here costs at most
    /// an entry, never correctness — keys self-invalidate on mutation.
    pub(crate) fn get(&self, key: &QueryKey) -> Option<ganesh_core::types::SearchResponse> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let hit = guard.0.get(key).cloned();
        match &hit {
            Some(_) => self.hits.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            None => self.misses.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        };
        hit
    }

    pub(crate) fn insert(&self, key: QueryKey, response: ganesh_core::types::SearchResponse) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (map, order) = &mut *guard;
        if map.contains_key(&key) {
            return;
        }
        while map.len() >= CAPACITY {
            if let Some(oldest) = order.pop_front() {
                map.remove(&oldest);
            } else {
                break;
            }
        }
        order.push_back(key.clone());
        map.insert(key, response);
    }

    pub(crate) fn stats(&self) -> (u64, u64) {
        (
            self.hits.load(std::sync::atomic::Ordering::Relaxed),
            self.misses.load(std::sync::atomic::Ordering::Relaxed),
        )
    }
}
