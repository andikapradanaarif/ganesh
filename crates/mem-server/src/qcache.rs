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
    include_abstained_passages: bool,
    adaptive: bool,
    max_tier: String,
    include_execution_trace: bool,
    include_completeness: bool,
    models: String,
}

impl QueryKey {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        token: (u64, i64),
        query: &str,
        projects: &[String],
        as_of: &str,
        scope: &str,
        top_k: usize,
        include_abstained_passages: bool,
        adaptive: bool,
        max_tier: Option<mem_core::types::ExecutionTier>,
        include_execution_trace: bool,
        include_completeness: bool,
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
            include_abstained_passages,
            adaptive,
            // M4-B isolation: adaptive responses are computed by a different
            // pipeline than legacy ones, and caps change semantics — entries
            // across modes/caps/trace shapes must never alias.
            max_tier: max_tier.map(|t| t.as_str().to_string()).unwrap_or_default(),
            include_execution_trace,
            // M4-C isolation: a certified response must never serve an
            // uncertified caller nor vice versa — the field presence IS the
            // wire contract difference.
            include_completeness,
            models: models.to_string(),
        }
    }
}

const CAPACITY: usize = 256;

/// Drop every entry keyed to a superseded token (PR #229 review): generation
/// and data-version are monotonic, so a mismatched entry is permanently dead
/// — it can never be served again. Logical invalidation alone is not enough
/// for a memory-retention store: entries carry verbatim passage text, and
/// deletion/revocation semantics must cover derived copies. Since every
/// search passes through get() with the current token, the first read after
/// any mutation physically drops the stale copies rather than merely
/// ceasing to serve them.
fn approx_bytes(resp: &mem_core::types::SearchResponse) -> usize {
    // Verbatim passage text dominates; fields/citations/ids are small constant
    // overhead per row. 1 KiB per response plus 256 B per passage covers the
    // structured envelope generously.
    1024 + resp.passages.iter().map(|p| p.text.len() + 256).sum::<usize>()
}

const BYTE_BUDGET: usize = 64 * 1024 * 1024;

fn purge_stale(guard: &mut (HashMap<QueryKey, mem_core::types::SearchResponse>, VecDeque<QueryKey>, usize), current: &QueryKey) {
    if guard.0.keys().any(|k| k.gen != current.gen || k.data_version != current.data_version) {
        guard.0.retain(|k, _| k.gen == current.gen && k.data_version == current.data_version);
        guard.1.retain(|k| k.gen == current.gen && k.data_version == current.data_version);
        guard.2 = guard.0.values().map(approx_bytes).sum();
    }
}

pub struct QueryCache {
    /// (entries, eviction order, approximate resident bytes). Byte accounting
    /// (PR #229 review round 6): an entry-count bound alone is meaningless
    /// when entries carry up to 15 verbatim passages of unbounded size —
    /// unique queries could accumulate hundreds of megabytes. Responses are
    /// evicted against a byte budget, entry count second.
    inner: Mutex<(HashMap<QueryKey, mem_core::types::SearchResponse>, VecDeque<QueryKey>, usize)>,
    hits: std::sync::atomic::AtomicU64,
    misses: std::sync::atomic::AtomicU64,
}

impl QueryCache {
    /// Drop every entry immediately (PR #229 review): mutation endpoints call
    /// this after a successful write so verbatim deleted or revoked passage
    /// text is not retained in memory awaiting a later search to trigger the
    /// lazy purge. Generation monotonicity means every entry is dead the
    /// moment the mutation commits — clearing loses only cache warmth, never
    /// correctness.
    pub fn clear(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.0.clear();
        guard.1.clear();
        guard.2 = 0;
    }

    pub(crate) fn new() -> Self {
        QueryCache {
            inner: Mutex::new((HashMap::new(), VecDeque::new(), 0)),
            hits: std::sync::atomic::AtomicU64::new(0),
            misses: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Poison-tolerant like the store lock: a panicking writer must not
    /// permanently wedge search. A dropped-inconsistency here costs at most
    /// an entry, never correctness — keys self-invalidate on mutation.
    ///
    /// THE counting point: hits and misses are each incremented exactly once
    /// per call, so this must be invoked exactly once per served query —
    /// at the post-lock double-checked recheck, the point where a miss is
    /// final and the query is definitely recomputed. The optimistic pre-lock
    /// probe must use get_if_present instead, or every uncached query
    /// increments misses twice (once per lookup), doubling the reported
    /// miss count.
    pub(crate) fn get(&self, key: &QueryKey) -> Option<mem_core::types::SearchResponse> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        purge_stale(&mut guard, key);
        let hit = guard.0.get(key).cloned();
        match &hit {
            Some(_) => self.hits.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            None => self.misses.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        };
        hit
    }

    /// Uncounted probe for the optimistic pre-lock check: a hit is a real
    /// serve and increments hits, but a miss is NOT final — the post-lock
    /// recheck still runs and is the authoritative counting point — so it
    /// increments nothing.
    pub(crate) fn get_if_present(&self, key: &QueryKey) -> Option<mem_core::types::SearchResponse> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        purge_stale(&mut guard, key);
        let hit = guard.0.get(key).cloned();
        if hit.is_some() {
            self.hits.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        hit
    }

    pub(crate) fn insert(&self, key: QueryKey, response: mem_core::types::SearchResponse) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        purge_stale(&mut guard, &key);
        let (map, order, bytes) = &mut *guard;
        if map.contains_key(&key) {
            return;
        }
        let entry_bytes = approx_bytes(&response);
        // Byte budget first (verbatim passage text dominates memory), entry
        // count second. An entry larger than the whole budget is still
        // cached alone — correctness of recall matters more than the bound,
        // and the next insertion evicts it.
        while (map.len() >= CAPACITY || *bytes + entry_bytes > BYTE_BUDGET) && !map.is_empty() {
            if let Some(oldest) = order.pop_front() {
                if let Some(evicted) = map.remove(&oldest) {
                    *bytes = bytes.saturating_sub(approx_bytes(&evicted));
                }
            } else {
                break;
            }
        }
        order.push_back(key.clone());
        *bytes += entry_bytes;
        map.insert(key, response);
    }

    pub(crate) fn stats(&self) -> (u64, u64) {
        (
            self.hits.load(std::sync::atomic::Ordering::Relaxed),
            self.misses.load(std::sync::atomic::Ordering::Relaxed),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(gen: u64, dv: i64) -> QueryKey {
        QueryKey::new((gen, dv), "q", &["p".to_string()], "2026-01-02", "", 3, false, false, None, false, false, "m")
    }

    #[test]
    fn include_abstained_passages_separates_keys() {
        let base = key(7, 8);
        let soft = QueryKey::new((7, 8), "q", &["p".to_string()], "2026-01-02", "", 3, true, false, None, false, false, "m");
        assert!(base != soft, "hard and soft abstention responses must never share a cache entry");
    }

    #[test]
    fn adaptive_mode_cap_and_trace_separate_keys() {
        let base = key(7, 8);
        let adaptive = QueryKey::new((7, 8), "q", &["p".to_string()], "2026-01-02", "", 3, false, true, None, false, false, "m");
        let capped = QueryKey::new((7, 8), "q", &["p".to_string()], "2026-01-02", "", 3, false, true, Some(mem_core::types::ExecutionTier::L2), false, false, "m");
        let capped_other = QueryKey::new((7, 8), "q", &["p".to_string()], "2026-01-02", "", 3, false, true, Some(mem_core::types::ExecutionTier::L3), false, false, "m");
        let traced = QueryKey::new((7, 8), "q", &["p".to_string()], "2026-01-02", "", 3, false, false, None, true, false, "m");
        let certified = QueryKey::new((7, 8), "q", &["p".to_string()], "2026-01-02", "", 3, false, false, None, false, true, "m");
        assert!(certified != QueryKey::new((7, 8), "q", &["p".to_string()], "2026-01-02", "", 3, false, false, None, false, false, "m"), "include_completeness isolates cache entries");
        assert!(base != adaptive, "adaptive responses are computed by a different pipeline — never alias");
        assert!(adaptive != capped, "tier caps change semantics — never alias");
        assert!(capped != capped_other, "distinct caps never alias");
        assert!(base != traced, "trace-bearing responses differ in shape — never alias");
    }

    fn response() -> mem_core::types::SearchResponse {
        mem_core::types::SearchResponse {
            status: "ok".into(),
            query: "q".into(),
            passages: vec![],
            confidence: "high".into(),
            top_margin: None,
            effective_time: "t".into(),
            qa_margin: None,
            idf_union_coverage: None,
            qa_passages: None,
            abstention_reasons: vec![],
            execution: None,
            completeness: None,
        }
    }

    #[test]
    fn stale_entries_are_physically_dropped_not_merely_unserved() {
        // PR #229 review: deletion/revocation semantics must cover derived
        // copies — a mismatched-generation entry is permanently dead and must
        // be dropped, not just skipped.
        let cache = QueryCache::new();
        cache.insert(key(1, 1), response());
        cache.insert(key(1, 1), response());
        {
            let guard = cache.inner.lock().unwrap();
            assert_eq!(guard.0.len(), 1, "same key dedups");
        }
        // Generation advances (mutation). The very next read touching the
        // cache must physically purge the pre-mutation entry.
        assert!(cache.get(&key(2, 1)).is_none());
        let guard = cache.inner.lock().unwrap();
        assert_eq!(guard.0.len(), 0, "stale entries dropped on first post-mutation observation");
        assert!(guard.1.is_empty(), "eviction order purged consistently");
    }

    #[test]
    fn entries_survive_when_token_unchanged() {
        let cache = QueryCache::new();
        cache.insert(key(1, 1), response());
        assert!(cache.get(&key(1, 1)).is_some(), "same-token hit survives purge");
        let guard = cache.inner.lock().unwrap();
        assert_eq!(guard.0.len(), 1);
    }

    #[test]
    fn external_data_version_advance_purges_too() {
        // External-connection writes bump only data_version: equally dead.
        let cache = QueryCache::new();
        cache.insert(key(1, 1), response());
        assert!(cache.get(&key(1, 2)).is_none());
        let guard = cache.inner.lock().unwrap();
        assert_eq!(guard.0.len(), 0, "data_version-advanced entries purged");
    }

    fn big_response(text_len: usize) -> mem_core::types::SearchResponse {
        let mut r = response();
        r.passages = vec![mem_core::types::PassageHit {
            passage_id: "p".into(),
            article_id: "a".into(),
            revision: "r".into(),
            rank: 1,
            text: "x".repeat(text_len),
            citation: "c".into(),
            section: String::new(),
            scope: String::new(),
            provenance: String::new(),
            effective_from: String::new(),
            effective_until: String::new(),
            occurred_at: String::new(),
        }];
        r
    }

    #[test]
    fn byte_budget_evicts_oversized_accumulation() {
        // Round-6 regression: the entry-count bound alone let unbounded
        // verbatim passage text accumulate without limit. Small entries
        // survive; byte-heavy churn must evict FIFO once the budget bites.
        let c = QueryCache::new();
        // Sanity: small entries accumulate within the count bound.
        for i in 0..4 {
            let mut k = key(1, 1);
            k.query = format!("small-{i}");
            c.insert(k, response());
        }
        let mut probe0 = key(1, 1);
        probe0.query = "small-0".to_string();
        assert!(c.get(&probe0).is_some(), "small entries within budget survive");
        // Each ~17MB response: four exceed the 64MB budget — the earliest
        // must be evicted even though the count cap is nowhere near.
        let big = 17 * 1024 * 1024;
        for i in 10..14 {
            let mut k = key(1, 1);
            k.query = format!("big-{i}");
            c.insert(k, big_response(big));
        }
        let mut probe = key(1, 1);
        probe.query = "big-10".to_string();
        assert!(c.get(&probe).is_none(), "oldest over-budget entry must be evicted");
        probe = key(1, 1);
        probe.query = "big-13".to_string();
        assert!(c.get(&probe).is_some(), "newest within-budget entry survives");
    }
}
