//! M4-B adaptive execution tiers (L0-L4) with deterministic multi-hop
//! expansion. Opt-in only: the legacy pipeline in `search/mod.rs`/`select.rs`
//! is bit-for-bit untouched, and every frozen `top_k <= 3` gate keeps running
//! the exact historical path. Zero LLM calls anywhere — every escalation
//! signal is structural, lexical, dense-vector or cross-encoder based.
//!
//! The driver is orchestrated in rounds so the server never holds the store
//! mutex across neural inference: each `fetch_round` runs under the lock,
//! each `evaluate_round` is pure lock-free compute over owned snapshots.
//! All fact/edge/entity reads flow through `facts::graph_read` — the single
//! effective-truth owner — so scope dominance, historical valid-time
//! projection, retractions, edge-revision eligibility and complete
//! conjunctive support groups are enforced exactly as M3.6-C specifies.

pub mod bridge;
pub mod driver;
pub mod verdict;

#[cfg(test)]
mod tests;

pub use driver::AdaptiveDriver;

use crate::search::RetrievalConfig;
use crate::store::{Store, StoreError};
use crate::types::{ExecutionTier, ExecutionTrace, SearchResponse};

/// What the driver needs next — the server loop locks the store only for
/// fetch needs and runs everything else lock-free.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdaptiveNeed {
    /// L0: BM25-only corpus view (zero embedding, zero dense scan).
    LexicalView,
    /// L1: entity/temporal targeted fact-grounded passages.
    TargetedL1,
    /// L2: full hybrid corpus view (dense scan — needs the query embedding
    /// computed off-lock first).
    HybridView,
    /// L4: structured multi-hop + uncovered-facet bridge passages.
    BridgeL4,
    /// Terminal: `take_result` yields response + trace.
    Done,
}

pub(crate) fn insufficient(query: &str, as_of: &str) -> SearchResponse {
    SearchResponse {
        status: "insufficient_context".to_string(),
        query: query.to_string(),
        passages: vec![],
        confidence: "insufficient_context".to_string(),
        top_margin: None,
        effective_time: as_of.to_string(),
        qa_margin: None,
        idf_union_coverage: None,
        qa_passages: None,
        abstention_reasons: vec![],
        execution: None,
        completeness: None,
    }
}

// ----------------------------------------------------------------------
// Synchronous convenience driver — the exact same tier logic, for tests
// and single-threaded callers. The server uses the round-based interface
// so neural inference never runs under its store mutex.
// ----------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn search_adaptive(
    store: &Store,
    query: &str,
    projects: &[String],
    as_of: &str,
    top_k: usize,
    query_scope: &str,
    cfg: &RetrievalConfig,
    max_tier: ExecutionTier,
) -> Result<(SearchResponse, ExecutionTrace), StoreError> {
    let mut driver = AdaptiveDriver::new(query, as_of, top_k, cfg, max_tier);
    loop {
        match driver.need() {
            AdaptiveNeed::Done => break,
            need => {
                if need == AdaptiveNeed::HybridView && driver.needs_query_embedding() {
                    let qvec = crate::embed::embed_query(query);
                    let plan = crate::search::plan::plan_query_with_embedding(query, driver.top_k(), qvec.as_deref());
                    driver.set_query_embedding_and_plan(qvec, plan);
                }
                driver.fetch_round(store, projects, as_of, query_scope)?;
                driver.evaluate_round();
            }
        }
    }
    let (resp, trace) = driver.take_result().unwrap_or_else(|| {
        let resp = insufficient(query, as_of);
        let trace = ExecutionTrace {
            tier_executed: ExecutionTier::L0,
            max_tier: Some(max_tier),
            steps: vec![],
            l4_candidates_found: 0,
            l4_passages_selected: 0,
            dense_used: false,
            rerank_used: false,
        };
        (resp, trace)
    });
    Ok((resp, trace))
}


#[allow(clippy::too_many_arguments)]
pub fn search_adaptive_with_debug(
    store: &Store,
    query: &str,
    projects: &[String],
    as_of: &str,
    top_k: usize,
    query_scope: &str,
    cfg: &RetrievalConfig,
    max_tier: ExecutionTier,
) -> Result<Option<(SearchResponse, ExecutionTrace, crate::search::SearchDebug)>, StoreError> {
    let mut driver = AdaptiveDriver::new(query, as_of, top_k, cfg, max_tier);
    loop {
        match driver.need() {
            AdaptiveNeed::Done => break,
            need => {
                if need == AdaptiveNeed::HybridView && driver.needs_query_embedding() {
                    let qvec = crate::embed::embed_query(query);
                    let plan = crate::search::plan::plan_query_with_embedding(query, driver.top_k(), qvec.as_deref());
                    driver.set_query_embedding_and_plan(qvec, plan);
                }
                driver.fetch_round(store, projects, as_of, query_scope)?;
                driver.evaluate_round();
            }
        }
    }
    Ok(driver.take_result_with_debug())
}
