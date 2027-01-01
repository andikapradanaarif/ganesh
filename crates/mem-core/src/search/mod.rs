use crate::accept::AcceptanceTrace;
use crate::store::{permitted, Store, StoreError};
use crate::types::SearchResponse;

pub mod adaptive;
pub mod tokenize;
pub mod plan;
pub mod funnel;
pub mod recall;
pub mod select;
pub(crate) mod multipart;
pub mod completeness;
mod select_date;
mod select_finish;
mod select_hits;
mod conflict;
#[cfg(test)]
mod tests;

pub use tokenize::*;
pub use funnel::*;
pub use recall::*;
pub use select::*;
pub(crate) use conflict::conflicting_revisions;


/// occurred_at (ISO or ISO-prefixed) inside the temporal window? Open bounds
/// are empty strings; malformed dates never match.
pub(crate) fn temporal_in_window(occ: &str, w: &crate::temporal::TemporalWindow) -> bool {
    let date = occ.get(..10).unwrap_or(occ);
    if date.len() != 10 || date.as_bytes().get(4) != Some(&b'-') {
        return false;
    }
    (w.start.is_empty() || date >= w.start.as_str()) && (w.end.is_empty() || date <= w.end.as_str())
}

/// Retrieval and abstention parameters. Calibrated on the development
/// question set only; see fixtures/questions/FREEZE.md section 7.
#[derive(Debug, Clone)]
pub struct RetrievalConfig {
    /// Maximum passages returned per the evidence contract.
    pub top_k: usize,
    /// Minimum IDF-weighted fraction of distinct content query terms that must
    /// appear in at least one of the top-k passages (union coverage) for the
    /// system not to abstain. Rare terms weigh more; terms absent from the
    /// corpus weigh the most and can never be covered.
    pub min_idf_union_coverage: f64,
    /// Minimum unweighted union coverage, as a backstop.
    pub min_union_coverage: f64,
    /// Minimum fraction of distinct content query terms that must appear in
    /// the single best passage for the system not to abstain.
    pub min_top_coverage: f64,
    /// Number of rows pulled from the FTS index before abstention analysis.
    pub candidate_limit: usize,
    /// Experiment A (issue #163): quantity evidence must bind a digit literal
    /// or number word to a measured-property term in the same sentence.
    /// Default off reproduces the revised v2 reference behavior.
    pub quantity_binding: bool,
    /// Experiment B (issue #163): state/transition questions need cue-class,
    /// polarity and environment compatible evidence in one sentence.
    pub transition_check: bool,
    /// Experiment C (issue #165): proposition verdicts — explicit contradiction
    /// of the asked predicate also settles yes/no questions.
    pub proposition_check: bool,
    /// Experiment D (issue #167): dated-entry context — section headings and
    /// unambiguous single-subject antecedents augment continuation sentences.
    pub context_chain: bool,
    /// Experiment E (issue #169): action-aware positive support.
    pub action_check: bool,
    /// Opt-in soft abstention; strict default false keeps frozen gates identical.
    pub include_abstained_passages: bool,
    /// Pool floor for wide-intent expanded recall (ListOrCount / MultiHop /
    /// PreferenceInference at top_k > 3). Default 64 reproduces the frozen
    /// pipeline exactly; test fixtures can pin it down to keep tiny pools
    /// observable. Read once from MEM_EXPANDED_POOL_FLOOR at construction.
    pub expanded_pool_floor: usize,
    pub capture_funnel: bool,
}


struct Candidate {
    passage_id: String,
    score: f64,
}


#[derive(Debug, Clone)]
pub struct SearchDebug {
    pub union_coverage: f64,
    pub top_coverage: f64,
    pub idf_union_coverage: f64,
    pub idf_top_coverage: f64,
    pub idf2_union_coverage: f64,
    pub terms: Vec<String>,
    pub unmatched_terms: Vec<String>,
    pub candidates: Vec<(String, f64)>,
    pub selected: Vec<String>,
    pub trace: AcceptanceTrace,
    pub rerank_scores: Vec<(String, f32)>,
    pub intent: plan::QueryIntent,
    pub intent_weights: plan::IntentWeights,
    pub funnel: Option<RetrievalFunnel>,
}


/// Evaluate a query against a pre-fetched corpus view. Pure compute: no
/// SQLite access, safe to run outside any store lock.
pub fn evaluate_view(view: &CorpusView, query: &str, caller: &str, cfg: &RetrievalConfig) -> (SearchResponse, SearchDebug) {
    evaluate(view, query, caller, cfg, "")
}


pub fn search(store: &Store, query: &str, caller: &str, cfg: &RetrievalConfig) -> Result<SearchResponse, StoreError> {
    Ok(search_debug(store, query, caller, cfg)?.0)
}


/// Fetch phase of the full M2 read path — the ONLY phase that needs the
/// store. Pair with [`evaluate_phase`] so callers (the server) can drop the
/// store lock before neural inference. Returns the view and the effective
/// config (top_k clamped), or None when no candidates survive eligibility.
#[allow(clippy::too_many_arguments)]
pub fn fetch_phase(
    store: &Store,
    query: &str,
    qvec: Option<&[f32]>,
    projects: &[String],
    as_of: &str,
    top_k: usize,
    query_scope: &str,
    cfg: &RetrievalConfig,
) -> Result<(Option<CorpusView>, RetrievalConfig), StoreError> {
    let query_plan = plan::plan_query_with_embedding(query, top_k.clamp(1, 24), qvec);
    fetch_phase_with_plan(store, query, qvec, projects, as_of, top_k, query_scope, cfg, query_plan)
}

/// Fetch phase with a caller-precomputed query plan (M3/K9): the plan —
/// including any cold 30-exemplar centroid initialization — is computed
/// OFF the store lock by the caller alongside the query embedding, so no
/// ONNX inference ever runs under `Mutex<Store>`. The caller must plan
/// against the same clamped width (`top_k.clamp(1, 24)`) this fetch uses.
#[allow(clippy::too_many_arguments)]
pub fn fetch_phase_with_plan(
    store: &Store,
    query: &str,
    qvec: Option<&[f32]>,
    projects: &[String],
    as_of: &str,
    top_k: usize,
    query_scope: &str,
    cfg: &RetrievalConfig,
    query_plan: plan::QueryPlan,
) -> Result<(Option<CorpusView>, RetrievalConfig), StoreError> {
    let mut cfg2 = cfg.clone();
    cfg2.top_k = top_k.clamp(1, 24);
    if cfg2.top_k > 3 && query_plan.expanded_recall {
        cfg2.candidate_limit = cfg2.candidate_limit.max(cfg2.expanded_pool_floor);
    }
    let terms = query_terms(query);
    if terms.is_empty() {
        return Ok((None, cfg2));
    }
    // The query embedding is computed by the caller BEFORE the store lock is
    // taken (ONNX inference under the lock would serialize every search
    // against citation opens and defeat the concurrency split). fetch_phase
    // only consumes the vector.
    let temporal_window = if cfg2.top_k > 3 {
        crate::temporal::parse_temporal_query_as_of(query, as_of)
    } else {
        None
    };
    let view = CorpusView::fetch_with_temporal(store, &terms, qvec, &cfg2, projects, as_of, query_scope, temporal_window.as_ref(), query_plan)?;
    Ok((view, cfg2))
}


/// Evaluate phase of the full M2 read path — pure computation on the fetched
/// view, no store access: reranking, QA verification and acceptance run
/// lock-free.
pub fn evaluate_phase(view: &CorpusView, query: &str, as_of: &str, cfg: &RetrievalConfig) -> SearchResponse {
    let (mut resp, _dbg) = evaluate(view, query, "", cfg, as_of);
    resp.effective_time = as_of.to_string();
    resp
}

/// evaluate_phase plus the scoring debug channel — observability callers
/// (execution traces) need the actual rerank score production to report
/// honest usage rather than mere backend availability.
pub fn evaluate_with_debug(view: &CorpusView, query: &str, as_of: &str, cfg: &RetrievalConfig) -> (SearchResponse, crate::search::SearchDebug) {
    let (mut resp, debug) = evaluate(view, query, "", cfg, as_of);
    resp.effective_time = as_of.to_string();
    (resp, debug)
}

/// Restart-exhaustion fallback evaluation (M3/K5): evaluate ONE consistent
/// snapshot while honoring the caller's `max_tier` cap — never executing
/// model work the cap forbids — and shape the honest
/// `concurrent_mutation_fallback` trace:
///
/// - `cap <= L1`: lexical-only evaluation, no dense, no rerank,
///   `tier_executed: cap`;
/// - `cap == L2`: hybrid evaluation without the cross-encoder,
///   `tier_executed: L2`, `rerank_used: false`;
/// - `cap >= L3`: the full legacy evaluation, `tier_executed: L3`.
///
/// `dense_used` is reported exactly as the caller computed it from the
/// fetch inputs (a lexical-only fallback fetch passes no embedding, so it
/// is naturally false there).
pub fn capped_snapshot_evaluation(
    view: &CorpusView,
    query: &str,
    as_of: &str,
    cfg: &RetrievalConfig,
    cap: crate::types::ExecutionTier,
    dense_used: bool,
) -> (SearchResponse, crate::types::ExecutionTrace) {
    use crate::types::{ExecutionOutcome, ExecutionStep, ExecutionTier};
    let execute_l3 = cap >= ExecutionTier::L3;
    let tier = if execute_l3 { ExecutionTier::L3 } else { cap };
    let (resp, rerank_scored) = if execute_l3 {
        let (resp, debug) = evaluate_with_debug(view, query, as_of, cfg);
        (resp, !debug.rerank_scores.is_empty())
    } else {
        let (mut resp, _dbg) = evaluate_inner(view, query, "", cfg, as_of, true, None, None);
        resp.effective_time = as_of.to_string();
        (resp, false)
    };
    let trace = crate::types::ExecutionTrace {
        tier_executed: tier,
        max_tier: Some(cap),
        steps: vec![ExecutionStep {
            tier,
            outcome: ExecutionOutcome::Satisfied,
            reason: "concurrent_mutation_fallback".to_string(),
        }],
        l4_candidates_found: 0,
        l4_passages_selected: 0,
        dense_used,
        // Honest trace: usage means scores were actually produced, never
        // mere availability of the backend.
        rerank_used: execute_l3 && rerank_scored,
    };
    (resp, trace)
}


/// Full M2 read path: explicit permitted projects (resolved from credentials
/// upstream), effective time and per-request top_k.
pub fn search_full(
    store: &Store,
    query: &str,
    projects: &[String],
    as_of: &str,
    top_k: usize,
    query_scope: &str,
    cfg: &RetrievalConfig,
) -> Result<SearchResponse, StoreError> {
    let mut cfg2 = cfg.clone();
    cfg2.top_k = top_k.clamp(1, 24);
    let terms = query_terms(query);
    if terms.is_empty() {
        return Ok(SearchResponse {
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
        });
    }
    // One query embedding serves dense recall and semantic intent planning;
    // the plan is computed before recall sizing and then travels inside the
    // CorpusView so evaluation can never observe a different routing decision.
    let qvec = crate::embed::embed_query(query);
    let query_plan = plan::plan_query_with_embedding(query, cfg2.top_k, qvec.as_deref());
    if cfg2.top_k > 3 && query_plan.expanded_recall {
        cfg2.candidate_limit = cfg2.candidate_limit.max(cfg2.expanded_pool_floor);
    }
    let temporal_window = if cfg2.top_k > 3 { crate::temporal::parse_temporal_query_as_of(query, as_of) } else { None };
    match CorpusView::fetch_with_temporal(store, &terms, qvec.as_deref(), &cfg2, projects, as_of, query_scope, temporal_window.as_ref(), query_plan)? {
        Some(view) => Ok(evaluate_phase(&view, query, as_of, &cfg2)),
        None => Ok(SearchResponse {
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
        }),
    }
}


pub fn search_debug(store: &Store, query: &str, caller: &str, cfg: &RetrievalConfig) -> Result<(SearchResponse, SearchDebug), StoreError> {
    let forced_cfg = RetrievalConfig { capture_funnel: true, ..cfg.clone() };
    let cfg = &forced_cfg;
    let terms = query_terms(query);
    let empty_debug = |terms: &[String]| {
        let empty_plan = plan::plan_query(query, cfg.top_k.clamp(1, 24));
        SearchDebug {
            union_coverage: 0.0,
            top_coverage: 0.0,
            idf_union_coverage: 0.0,
            idf_top_coverage: 0.0,
            idf2_union_coverage: 0.0,
            terms: terms.to_vec(),
            unmatched_terms: vec![],
            candidates: vec![],
            selected: vec![],
            trace: AcceptanceTrace::default(),
            rerank_scores: vec![],
            intent: empty_plan.intent,
            intent_weights: empty_plan.intent_weights,
            funnel: cfg.capture_funnel.then(RetrievalFunnel::default),
        }
    };
    let empty = SearchResponse {
        status: "insufficient_context".to_string(),
        query: query.to_string(),
        passages: vec![],
        confidence: "insufficient_context".to_string(),
        top_margin: None,
        effective_time: crate::types::now_iso(),
        qa_margin: None,
        idf_union_coverage: None,
            qa_passages: None,
            abstention_reasons: vec![],
            execution: None,
            completeness: None,
    };
    if terms.is_empty() || !permitted(caller, "public") {
        let mut d = empty_debug(&terms);
        // Stopword-only queries miss everything, but the funnel must still
        // certify the eligible corpus — except for unauthorized callers,
        // whose zero counts honestly certify that eligibility itself was
        // never evaluated for them.
        if permitted(caller, "public") {
            let projects = vec!["public".to_string()];
            let now = crate::types::now_iso();
            populate_empty_recall_funnel(store, &projects, &now, "", &mut d);
        }
        return Ok((empty, d));
    }
    let projects = vec!["public".to_string()];
    let now = crate::types::now_iso();
    let mut cfg2 = cfg.clone();
    cfg2.top_k = cfg2.top_k.clamp(1, 24);
    let qvec = crate::embed::embed_query(query);
    let query_plan = plan::plan_query_with_embedding(query, cfg2.top_k, qvec.as_deref());
    if cfg2.top_k > 3 && query_plan.expanded_recall {
        cfg2.candidate_limit = cfg2.candidate_limit.max(cfg2.expanded_pool_floor);
    }
    let temporal_window = if cfg2.top_k > 3 { crate::temporal::parse_temporal_query_as_of(query, &now) } else { None };
    let embedding_failed = qvec.is_none() && crate::embed::available();
    let mut empty_funnel = RetrievalFunnel::default();
    let traced_slot = if cfg2.capture_funnel { Some(&mut empty_funnel) } else { None };
    match CorpusView::fetch_with_temporal_traced(store, &terms, qvec.as_deref(), &cfg2, &projects, &now, "", temporal_window.as_ref(), query_plan, traced_slot)? {
        Some(view) => {
            let (mut r, mut d) = evaluate(&view, query, caller, &cfg2, &now);
            // The legacy read always requests dense recall — a missing
            // embedding with an available backend is genuine inference
            // failure, never an intentional skip.
            if embedding_failed {
                if let Some(f) = d.funnel.as_mut() {
                    if f.dense_execution == crate::search::funnel::DenseExecution::NotRequested {
                        f.dense_execution = crate::search::funnel::DenseExecution::QueryEmbeddingFailed;
                    }
                }
            }
            r.effective_time = now;
            Ok((r, d))
        }
        None => {
            let mut d = empty_debug(&terms);
            if cfg2.capture_funnel {
                // The preserved funnel carries the REAL recall evidence of
                // this empty read — typed dense execution (mismatch,
                // unavailable, executed-and-found-nothing), eligibility
                // counts, recall ids — rather than a default shell. The
                // embedding-failure upgrade applies exactly as on the
                // non-empty branch.
                if embedding_failed && empty_funnel.dense_execution == crate::search::funnel::DenseExecution::NotRequested {
                    empty_funnel.dense_execution = crate::search::funnel::DenseExecution::QueryEmbeddingFailed;
                }
                d.funnel = Some(empty_funnel);
            } else {
                populate_empty_recall_funnel(store, &projects, &now, "", &mut d);
            }
            Ok((empty, d))
        }
    }
}

/// Zero-candidate recall on a non-empty eligible corpus is itself funnel
/// evidence: when capture is on, the empty debug still reports the real
/// eligibility counts so a miss is distinguishable from an empty store.
fn populate_empty_recall_funnel(store: &crate::store::Store, projects: &[String], as_of: &str, query_scope: &str, debug: &mut SearchDebug) {
    if let Some(f) = debug.funnel.as_mut() {
        if let Ok(eligible) = crate::store::eligible_revisions(store, projects, as_of, query_scope) {
            f.eligible_revisions = eligible.len();
            f.eligible_passages = crate::search::recall::eligible_passage_count(store, &eligible).unwrap_or(0);
        }
    }
}


#[allow(clippy::too_many_arguments)]
pub fn search_debug_full(
    store: &Store,
    query: &str,
    projects: &[String],
    as_of: &str,
    top_k: usize,
    query_scope: &str,
    cfg: &RetrievalConfig,
) -> Result<(SearchResponse, SearchDebug), StoreError> {
    let terms = query_terms(query);
    let mut cfg2 = cfg.clone();
    cfg2.top_k = top_k.clamp(1, 24);
    let empty_debug = |terms: &[String]| {
        let empty_plan = plan::plan_query(query, cfg2.top_k);
        SearchDebug {
            union_coverage: 0.0,
            top_coverage: 0.0,
            idf_union_coverage: 0.0,
            idf_top_coverage: 0.0,
            idf2_union_coverage: 0.0,
            terms: terms.to_vec(),
            unmatched_terms: vec![],
            candidates: vec![],
            selected: vec![],
            trace: AcceptanceTrace::default(),
            rerank_scores: vec![],
            intent: empty_plan.intent,
            intent_weights: empty_plan.intent_weights,
            funnel: cfg2.capture_funnel.then(RetrievalFunnel::default),
        }
    };
    let empty = SearchResponse {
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
    };
    if terms.is_empty() {
        let mut d = empty_debug(&terms);
        populate_empty_recall_funnel(store, projects, as_of, query_scope, &mut d);
        return Ok((empty, d));
    }
    let qvec = crate::embed::embed_query(query);
    let query_plan = plan::plan_query_with_embedding(query, cfg2.top_k, qvec.as_deref());
    if cfg2.top_k > 3 && query_plan.expanded_recall {
        cfg2.candidate_limit = cfg2.candidate_limit.max(cfg2.expanded_pool_floor);
    }
    let temporal_window = if cfg2.top_k > 3 { crate::temporal::parse_temporal_query_as_of(query, as_of) } else { None };
    let embedding_failed = qvec.is_none() && crate::embed::available();
    let mut empty_funnel = RetrievalFunnel::default();
    let traced_slot = if cfg2.capture_funnel { Some(&mut empty_funnel) } else { None };
    match CorpusView::fetch_with_temporal_traced(store, &terms, qvec.as_deref(), &cfg2, projects, as_of, query_scope, temporal_window.as_ref(), query_plan, traced_slot)? {
        Some(view) => {
            let (r, mut d) = evaluate(&view, query, "", &cfg2, as_of);
            if embedding_failed {
                if let Some(f) = d.funnel.as_mut() {
                    if f.dense_execution == crate::search::funnel::DenseExecution::NotRequested {
                        f.dense_execution = crate::search::funnel::DenseExecution::QueryEmbeddingFailed;
                    }
                }
            }
            Ok((r, d))
        }
        None => {
            let mut d = empty_debug(&terms);
            if cfg2.capture_funnel {
                if embedding_failed && empty_funnel.dense_execution == crate::search::funnel::DenseExecution::NotRequested {
                    empty_funnel.dense_execution = crate::search::funnel::DenseExecution::QueryEmbeddingFailed;
                }
                d.funnel = Some(empty_funnel);
            } else {
                populate_empty_recall_funnel(store, projects, as_of, query_scope, &mut d);
            }
            Ok((empty, d))
        }
    }
}


impl Default for RetrievalConfig {
    fn default() -> Self {
        RetrievalConfig {
            top_k: 3,
            min_idf_union_coverage: 0.75,
            min_union_coverage: 0.0,
            min_top_coverage: 0.0,
            candidate_limit: mem_brand::env_var("RERANK_POOL").ok().and_then(|v| v.parse().ok()).unwrap_or(32),
            quantity_binding: mem_brand::env_var("QUANTITY_BINDING").map(|v| v != "0").unwrap_or(true),
            transition_check: mem_brand::env_var("TRANSITION_CHECK").map(|v| v != "0").unwrap_or(true),
            proposition_check: mem_brand::env_var("PROPOSITION_CHECK").map(|v| v != "0").unwrap_or(true),
            context_chain: mem_brand::env_var("CONTEXT_CHAIN").map(|v| v != "0").unwrap_or(true),
            action_check: mem_brand::env_var("ACTION_CHECK").map(|v| v != "0").unwrap_or(true),
            include_abstained_passages: false,
            expanded_pool_floor: mem_brand::env_var("EXPANDED_POOL_FLOOR").ok().and_then(|v| v.parse().ok()).unwrap_or(64),
            capture_funnel: false,
        }
    }
}
