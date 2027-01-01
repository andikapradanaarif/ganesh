//! The adaptive execution driver: tier orchestration in lock-free
//! evaluation rounds alternating with locked pure-SQL fetch rounds.

use std::collections::HashSet;

use crate::facts::graph_read;
use crate::search::plan::{self, QueryIntent};
use crate::search::{evaluate_inner, plan::QueryPlan, query_terms, CorpusView, RetrievalConfig, SearchDebug};
use crate::search::select::RerankMemo;
use crate::store::{eligible_revisions, Store, StoreError};
use crate::types::{ExecutionOutcome, ExecutionStep, ExecutionTier, ExecutionTrace, SearchResponse};

use super::bridge::{append_candidates, bridge_passages, build_corpus_view_from_passages, BridgeCandidate};
use super::verdict::{cap_step, escalate_reason, l0_verdict, l1_corroboration, Verdict};
use super::{insufficient, AdaptiveNeed};

pub struct AdaptiveDriver {
    query: String,
    as_of: String,
    cfg: RetrievalConfig,
    top_k: usize,
    max_tier: ExecutionTier,
    pub(crate) need: AdaptiveNeed,
    pub(crate) tier: ExecutionTier,
    pub(crate) steps: Vec<ExecutionStep>,
    qvec: Option<Vec<f32>>,
    /// Precomputed hybrid query plan — injected off-lock alongside the
    /// embedding so semantic planning never runs under the store lock.
    qplan: Option<QueryPlan>,
    pub(crate) lexical_view: Option<CorpusView>,
    pub(crate) hybrid_view: Option<CorpusView>,
    pub(crate) rerank_memo: RerankMemo,
    pub(crate) dense_used: bool,
    pub(crate) rerank_used: bool,
    pub(crate) l4_candidates_found: usize,
    pub(crate) l4_passages_selected: usize,
    pub(crate) l4_bridge_ids: Vec<String>,
    /// Whether the L4 discovery pass genuinely ran — set the moment
    /// `bridge_passages` executes, independent of how many bridges it finds.
    pub(crate) l4_discovery_ran: bool,
    /// Capture-only discovery superset: every bridge candidate before the
    /// admission cap — empty unless `capture_funnel` is on, so the hot path
    /// pays zero extra allocation.
    pub(crate) l4_discovered_ids_capture: Vec<String>,
    /// Truth-verified structured query-seed metadata of the ADMITTED L4
    /// bridges plus the primary seeds' normalized mention surfaces —
    /// injected into `evaluate_inner` exclusively on the L4 re-evaluation
    /// so wide-cascade clamp interaction and entity-balanced selection
    /// activate exactly there and nowhere else (inert on L0-L3 and legacy).
    pub(crate) l4_structured_bridges: std::collections::HashMap<String, crate::search::select::StructuredBridgeMeta>,
    pub(crate) l4_seed_mentions: Vec<(String, Vec<String>)>,
    result: Option<(SearchResponse, ExecutionTrace)>,
    result_debug: Option<SearchDebug>,
    l3_debug: Option<SearchDebug>,
    l1_targeted_ids_capture: Vec<String>,
    /// Eligibility counts captured when a fetch round produced zero
    /// candidates on a non-empty eligible corpus — the empty debug then
    /// reports real counts instead of misleading zeros.
    /// The funnel preserved from the broadest empty recall fetch — carrying
    /// the typed dense execution truth (`ModelMismatch`, `MatrixUnavailable`,
    /// `EmbedderUnavailable`, `QueryEmbeddingFailed`, `Executed`) rather than
    /// a default `NotRequested` shell — or a counts-only funnel when recall
    /// never ran at all (stopword-only queries).
    empty_recall_funnel: Option<crate::search::RetrievalFunnel>,
    /// The exact query plan the terminating tier evaluated with — set inside
    /// `finish` so a certificate can never be computed from a stale pre-
    /// restart preparation plan. `None` until termination, reset to `None`
    /// by the full-state reconstruction in `restart()`.
    evaluated_plan: Option<QueryPlan>,
    pub(crate) l3_top: Vec<(String, String)>,
    pub(crate) l3_idf_union: f64,
    pub(crate) l3_evaluated: bool,
    l3_resp: Option<SearchResponse>,
    pub(crate) pending_targeted: Vec<String>,
    // ---- K1 corroboration state ----
    /// L0 escalated in doubt (`ambiguous_margin`, `low_coverage` or
    /// `strict_abstention_escalate`) — L1 must resolve, not inherit.
    /// Entities the indexed resolver matched in the query.
    l1_matched_entities: Vec<String>,
    /// Normalized surface forms of the matched entity mentions — the
    /// grammatical role check locates the mention span in the raw query.
    l1_matched_mentions: Vec<String>,
    /// Eligible passages grounded by effective entity facts at L1.
    l1_targeted_pids: HashSet<String>,
    /// H4: typed claim evidence behind every targeted hit — corroboration
    /// is only meaningful when the grounding fact is even ABOUT the asked
    /// claim, judged by overlap with the query's non-entity content terms.
    pub(crate) l1_targeted_evidence: Vec<crate::facts::graph_read::TargetedEvidence>,
    pub(crate) l1_non_entity_terms: std::collections::HashSet<String>,
}

/// Entity-balanced L4 admission, pure and deterministic: round-robin one
/// candidate at a time across distinct primary query seed entities (in
/// query-resolution order, each bucket pre-ordered by discovery), then fill
/// any leftover admission budget with the remaining highest-priority
/// candidates regardless of bucket. One high-degree hub entity can never
/// starve a second query entity: its bucket contributes exactly one
/// candidate per round like every other seed.
pub(crate) fn admit_bridges_balanced(discovered: Vec<BridgeCandidate>, cap: usize) -> Vec<BridgeCandidate> {
    // Buckets in first-appearance order — discovery emits primary seed
    // buckets in query-resolution order with the unattributed bucket last.
    let mut order: Vec<Option<String>> = Vec::new();
    let mut buckets: std::collections::HashMap<Option<String>, std::collections::VecDeque<BridgeCandidate>> = std::collections::HashMap::new();
    for cand in discovered {
        let key = cand.seed_entity_id.clone();
        if !buckets.contains_key(&key) {
            order.push(key.clone());
            buckets.insert(key.clone(), std::collections::VecDeque::new());
        }
        buckets.get_mut(&key).expect("bucket").push_back(cand);
    }
    let structured_keys: Vec<Option<String>> = order.iter().filter(|k| k.is_some()).cloned().collect();
    let mut admitted: Vec<BridgeCandidate> = Vec::new();
    // Round 1: round-robin across primary query seed buckets only.
    loop {
        if admitted.len() >= cap {
            return admitted;
        }
        let mut progressed = false;
        for key in &structured_keys {
            if admitted.len() >= cap {
                return admitted;
            }
            if let Some(cand) = buckets.get_mut(key).and_then(|b| b.pop_front()) {
                admitted.push(cand);
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
    // Round 2: leftover budget fills with the remaining highest-priority
    // candidates — unattributed pivots and Bridge B lexical hits included.
    let mut rest: Vec<BridgeCandidate> = buckets.into_values().flatten().collect();
    rest.sort_by(|a, b| b.hop_depth.cmp(&a.hop_depth).then(b.priority.cmp(&a.priority)).then(a.passage_id.cmp(&b.passage_id)));
    for cand in rest {
        if admitted.len() >= cap {
            break;
        }
        admitted.push(cand);
    }
    admitted
}

/// Traced fetch for the adaptive ladder: identical retrieval, plus the
/// empty-recall preservation channel. When the fetch comes back empty the
/// measured funnel — real dense execution status included — becomes the
/// ladder's empty-recall evidence, overwriting any narrower round's.
/// A free function (not a method) so callers can pass disjoint borrows of
/// the driver's `qvec` and `empty_recall_funnel` fields in one expression.
#[allow(clippy::too_many_arguments)]
fn fetch_view_traced(
    store: &Store,
    terms: &[String],
    qvec: Option<&[f32]>,
    cfg: &crate::search::RetrievalConfig,
    projects: &[String],
    as_of: &str,
    query_scope: &str,
    temporal_window: Option<&crate::temporal::TemporalWindow>,
    query_plan: crate::search::plan::QueryPlan,
    capture_funnel: bool,
    empty_recall_funnel: &mut Option<crate::search::RetrievalFunnel>,
) -> Result<Option<CorpusView>, StoreError> {
    let mut preserved = crate::search::RetrievalFunnel::default();
    let slot = if capture_funnel { Some(&mut preserved) } else { None };
    let view = CorpusView::fetch_with_temporal_traced(store, terms, qvec, cfg, projects, as_of, query_scope, temporal_window, query_plan, slot)?;
    if view.is_none() && capture_funnel {
        *empty_recall_funnel = Some(preserved);
    }
    Ok(view)
}

impl AdaptiveDriver {
    pub fn new(query: &str, as_of: &str, top_k: usize, cfg: &RetrievalConfig, max_tier: ExecutionTier) -> Self {
        let mut cfg2 = cfg.clone();
        cfg2.top_k = top_k.clamp(1, 24);
        let mut driver = AdaptiveDriver {
            query: query.to_string(),
            as_of: as_of.to_string(),
            cfg: cfg2,
            top_k: top_k.clamp(1, 24),
            max_tier,
            need: AdaptiveNeed::LexicalView,
            tier: ExecutionTier::L0,
            steps: Vec::new(),
            qvec: None,
            qplan: None,
            lexical_view: None,
            hybrid_view: None,
            rerank_memo: RerankMemo::default(),
            dense_used: false,
            rerank_used: false,
            l4_candidates_found: 0,
            l4_passages_selected: 0,
            l4_bridge_ids: Vec::new(),
            l4_discovery_ran: false,
            l4_discovered_ids_capture: Vec::new(),
            l4_structured_bridges: std::collections::HashMap::new(),
            l4_seed_mentions: Vec::new(),
            result: None,
            result_debug: None,
            l3_debug: None,
            l1_targeted_ids_capture: Vec::new(),
            empty_recall_funnel: None,
            evaluated_plan: None,
            l3_top: Vec::new(),
            l3_idf_union: 0.0,
            l3_evaluated: false,
            l3_resp: None,
            pending_targeted: Vec::new(),
            l1_matched_entities: Vec::new(),
            l1_matched_mentions: Vec::new(),
            l1_targeted_pids: HashSet::new(),
            l1_targeted_evidence: Vec::new(),
            l1_non_entity_terms: std::collections::HashSet::new(),
        };
        // K11a: wide reads can never satisfy L0/L1 (narrow-only tiers) —
        // record the structural skips up front and start directly at the
        // hybrid fetch, eliminating the wasted duplicate lexical fetch AND
        // the wasted L1 entity scan on every wide query. Capped reads still
        // execute their tier honestly.
        if driver.top_k > 3 && max_tier > ExecutionTier::L1 {
            driver.steps.push(ExecutionStep { tier: ExecutionTier::L0, outcome: ExecutionOutcome::Skipped, reason: "intent_requires_escalation".to_string() });
            driver.steps.push(ExecutionStep { tier: ExecutionTier::L1, outcome: ExecutionOutcome::Skipped, reason: "intent_requires_escalation".to_string() });
            driver.tier = ExecutionTier::L2;
            driver.need = AdaptiveNeed::HybridView;
        }
        driver
    }

    /// Reset generation-dependent retrieval state after a store-generation
    /// mismatch: every accumulated snapshot belongs to the old generation
    /// and must never mix with the new one. The query embedding and semantic
    /// plan are generation-INDEPENDENT preparation (they depend only on the
    /// query text) and survive the restart — recomputing them would repeat
    /// ONNX inference the caller already paid off-lock. Structural fast-path
    /// skips are re-derived by `new`.
    pub fn restart(&mut self) {
        let qvec = self.qvec.take();
        let qplan = self.qplan.take();
        let fresh = AdaptiveDriver::new(&self.query, &self.as_of, self.top_k, &self.cfg, self.max_tier);
        *self = fresh;
        self.qvec = qvec;
        self.qplan = qplan;
    }

    pub fn need(&self) -> AdaptiveNeed {
        self.need
    }

    pub fn top_k(&self) -> usize {
        self.top_k
    }

    /// The hybrid fetch consumes the raw-query embedding — computed by the
    /// caller OFF the store lock exactly like the legacy fetch path.
    pub fn needs_query_embedding(&self) -> bool {
        self.need == AdaptiveNeed::HybridView && self.qvec.is_none() && crate::embed::available()
    }

    pub fn set_query_embedding(&mut self, qvec: Option<Vec<f32>>) {
        self.qvec = qvec;
    }

    /// Inject the off-lock computed embedding AND semantic plan together
    /// (K9): `plan_query_with_embedding` — including any cold exemplar
    /// centroid initialization — must never run under the store lock.
    pub fn set_query_embedding_and_plan(&mut self, qvec: Option<Vec<f32>>, plan: QueryPlan) {
        self.qvec = qvec;
        self.qplan = Some(plan);
    }

    pub fn take_result(self) -> Option<(SearchResponse, ExecutionTrace)> {
        self.result
    }

    /// Result plus the exact plan the terminating tier evaluated with —
    /// always present together because `finish` records both atomically.
    pub fn take_result_with_plan(self) -> Option<(SearchResponse, ExecutionTrace, QueryPlan)> {
        match (self.result, self.evaluated_plan) {
            (Some((resp, trace)), Some(plan)) => Some((resp, trace, plan)),
            _ => None,
        }
    }

    pub fn take_result_with_debug(self) -> Option<(SearchResponse, ExecutionTrace, SearchDebug)> {
        match (self.result, self.result_debug) {
            (Some((resp, trace)), Some(debug)) => Some((resp, trace, debug)),
            _ => None,
        }
    }

    fn capture_debug(&self, debug: SearchDebug) -> Option<SearchDebug> {
        self.cfg.capture_funnel.then_some(debug)
    }

    /// Recall never ran at all (stopword-only terms): the empty funnel still
    /// certifies the real eligible corpus — zero counts would impersonate
    /// an empty store — while `DenseExecution::NotRequested` stays honest
    /// because the dense scan genuinely never executed. (See
    /// `fetch_view_traced` for the measured-empty path, where recall DID run.)
    fn capture_empty_recall_counts(&mut self, store: &Store, projects: &[String], as_of: &str, query_scope: &str) {
        if !self.cfg.capture_funnel {
            return;
        }
        if let Ok(eligible) = eligible_revisions(store, projects, as_of, query_scope) {
            let passages = crate::search::recall::eligible_passage_count(store, &eligible).unwrap_or(0);
            let f = crate::search::RetrievalFunnel {
                eligible_revisions: eligible.len(),
                eligible_passages: passages,
                ..Default::default()
            };
            self.empty_recall_funnel = Some(f);
        }
    }

    fn capture_l1_targeted(&mut self, targeted: &[String]) {
        if self.cfg.capture_funnel {
            for pid in targeted {
                if !self.l1_targeted_ids_capture.contains(pid) {
                    self.l1_targeted_ids_capture.push(pid.clone());
                }
            }
        }
    }

    fn trace(&self, tier_executed: ExecutionTier) -> ExecutionTrace {
        ExecutionTrace {
            tier_executed,
            max_tier: Some(self.max_tier),
            steps: self.steps.clone(),
            l4_candidates_found: self.l4_candidates_found,
            l4_passages_selected: self.l4_passages_selected,
            dense_used: self.dense_used,
            rerank_used: self.rerank_used,
        }
    }

    fn empty_capture_debug(&self) -> SearchDebug {
        let empty_plan = plan::plan_query_with_embedding(&self.query, self.top_k, None);
        let mut debug = SearchDebug {
            union_coverage: 0.0,
            top_coverage: 0.0,
            idf_union_coverage: 0.0,
            idf_top_coverage: 0.0,
            idf2_union_coverage: 0.0,
            terms: query_terms(&self.query),
            unmatched_terms: vec![],
            candidates: vec![],
            selected: vec![],
            trace: crate::accept::AcceptanceTrace::default(),
            rerank_scores: vec![],
            intent: empty_plan.intent,
            intent_weights: empty_plan.intent_weights,
            funnel: Some(crate::search::RetrievalFunnel::default()),
        };
        if let Some(preserved) = &self.empty_recall_funnel {
            debug.funnel = Some(preserved.clone());
        }
        debug
    }

    fn finish(&mut self, tier: ExecutionTier, resp: SearchResponse, debug: Option<SearchDebug>) {
        // Every terminating adaptive path echoes the requested as_of —
        // evaluate_inner-derived responses and hand-built insufficient()
        // answers alike — before certification and caching: a historical
        // adaptive read never reports wall-clock now as its effective time.
        let mut resp = resp;
        resp.effective_time = self.as_of.clone();
        // Certify the exact plan THIS terminating tier evaluated with:
        // lexical-only tiers (L0/L1) plan structurally without embedding
        // inference; hybrid tiers (L2-L4) evaluate the full hybrid plan.
        // Recorded here — never reconstructed by the caller — so a restart
        // can never leak a stale preparation plan into the certificate.
        self.evaluated_plan = Some(match tier {
            ExecutionTier::L0 | ExecutionTier::L1 => plan::plan_query_with_embedding(&self.query, self.top_k, None),
            _ => self.hybrid_plan(),
        });
        let trace = self.trace(tier);
        let debug = debug.or_else(|| self.cfg.capture_funnel.then(|| self.empty_capture_debug()));
        if let Some(mut debug) = debug {
            if let Some(f) = debug.funnel.as_mut() {
                f.l1_targeted_ids = self.l1_targeted_ids_capture.clone();
                f.l4_bridge_ids = self.l4_bridge_ids.clone();
                f.l4_discovered_ids = self.l4_discovered_ids_capture.clone();
                f.l4_discovery_ran = self.l4_discovery_ran;
            }
            self.result_debug = Some(debug);
        }
        self.result = Some((resp, trace));
        self.need = AdaptiveNeed::Done;
    }

    /// The hybrid query plan: precomputed off-lock when injected, else
    /// derived here (lock-free evaluation rounds only).
    fn hybrid_plan(&self) -> QueryPlan {
        self.qplan
            .unwrap_or_else(|| plan::plan_query_with_embedding(&self.query, self.top_k, self.qvec.as_deref()))
    }

    // ------------------------------------------------------------------
    // Fetch rounds — run under the store lock, pure SQL.
    // ------------------------------------------------------------------

    pub fn fetch_round(&mut self, store: &Store, projects: &[String], as_of: &str, query_scope: &str) -> Result<(), StoreError> {
        let _graph_expand_timer = match self.need {
            AdaptiveNeed::TargetedL1 | AdaptiveNeed::BridgeL4 => crate::profiling::timer(crate::profiling::Stage::GraphExpand),
            _ => None,
        };
        match self.need {
            AdaptiveNeed::LexicalView => {
                let terms = query_terms(&self.query);
                if terms.is_empty() {
                    // Stopword-only queries never reach recall, but the
                    // funnel must still certify the eligible corpus they
                    // missed — zero counts would impersonate an empty store.
                    self.capture_empty_recall_counts(store, projects, as_of, query_scope);
                    return Ok(());
                }
                let query_plan = plan::plan_query_with_embedding(&self.query, self.top_k, None);
                // Expanded-recall parity with the legacy pipeline: wide
                // intent classes widen the pool exactly as the non-adaptive
                // read path does — the ladder accelerates narrow lookups and
                // adds structured bridging, it never narrows retrieval.
                let mut cfg = self.cfg.clone();
                if query_plan.expanded_recall {
                    cfg.candidate_limit = cfg.candidate_limit.max(cfg.expanded_pool_floor);
                }
                let temporal_window = if self.top_k > 3 {
                    crate::temporal::parse_temporal_query_as_of(&self.query, as_of)
                } else {
                    None
                };
                // qvec = None: the dense scan inside fetch is skipped entirely,
                // so L0/L1 pay zero embedding scan cost.
                let view = fetch_view_traced(store, &terms, None, &cfg, projects, as_of, query_scope, temporal_window.as_ref(), query_plan, self.cfg.capture_funnel, &mut self.empty_recall_funnel)?;
                self.lexical_view = view;
                Ok(())
            }
            AdaptiveNeed::TargetedL1 => {
                let eligible = eligible_revisions(store, projects, as_of, query_scope)?;
                // Indexed entity resolution + bounded effective-truth read —
                // the single graph_read owner, zero ad-hoc visibility SQL.
                let detailed = graph_read::resolve_query_entities_detailed(store, &self.query, projects, 8)?;
                let seeds: Vec<String> = {
                    let mut v: Vec<String> = Vec::new();
                    for (eid, _) in &detailed {
                        if !v.contains(eid) {
                            v.push(eid.clone());
                        }
                    }
                    v
                };
                self.l1_matched_entities = seeds.clone();
                self.l1_matched_mentions = detailed.iter().map(|(_, norm)| norm.clone()).collect();
                // H4: the query's non-entity stemmed content terms — the
                // claim being asked ABOUT the entities. Stemmed tokens of
                // every matched entity mention are subtracted, so "Where
                // does Alice live?" reduces to {live} and a (Alice, likes,
                // Paris) grounding can never corroborate it.
                let all_terms: std::collections::HashSet<String> =
                    crate::search::tokenize::stemmed_tokens(&self.query).into_iter().collect();
                let mut mention_terms: std::collections::HashSet<String> = std::collections::HashSet::new();
                for (_, phrase_norm) in &detailed {
                    for t in crate::search::tokenize::stemmed_tokens(phrase_norm) {
                        mention_terms.insert(t);
                    }
                }
                self.l1_non_entity_terms = all_terms.difference(&mention_terms).cloned().collect();
                let (targeted, facts) = graph_read::effective_targeted_passages(store, &seeds, projects, as_of, query_scope, 16)?;
                self.capture_l1_targeted(&targeted);
                self.l1_targeted_pids = targeted.iter().cloned().collect();
                self.l1_targeted_evidence = graph_read::targeted_evidence_for(&facts);
                match self.lexical_view.as_mut() {
                    Some(view) => append_candidates(store, view, targeted, &eligible)?,
                    None => {
                        if targeted.is_empty() {
                            self.pending_targeted = targeted;
                        } else {
                            // K7: zero lexical hits but genuine grounded
                            // evidence — L1 must evaluate THAT evidence, so
                            // construct the corpus view directly from it.
                            let terms = query_terms(&self.query);
                            let query_plan = plan::plan_query_with_embedding(&self.query, self.top_k, None);
                            let view = build_corpus_view_from_passages(store, &terms, targeted, &eligible, query_plan, self.cfg.capture_funnel)?;
                            if view.candidates.is_empty() {
                                self.pending_targeted = Vec::new();
                            } else {
                                self.lexical_view = Some(view);
                            }
                        }
                    }
                }
                Ok(())
            }
            AdaptiveNeed::HybridView => {
                let terms = query_terms(&self.query);
                if terms.is_empty() {
                    self.capture_empty_recall_counts(store, projects, as_of, query_scope);
                    return Ok(());
                }
                self.dense_used = self.qvec.is_some();
                let query_plan = self.hybrid_plan();
                let mut cfg = self.cfg.clone();
                if query_plan.expanded_recall {
                    cfg.candidate_limit = cfg.candidate_limit.max(cfg.expanded_pool_floor);
                }
                let temporal_window = if self.top_k > 3 {
                    crate::temporal::parse_temporal_query_as_of(&self.query, as_of)
                } else {
                    None
                };
                let view = fetch_view_traced(store, &terms, self.qvec.as_deref(), &cfg, projects, as_of, query_scope, temporal_window.as_ref(), query_plan, self.cfg.capture_funnel, &mut self.empty_recall_funnel)?;
                self.hybrid_view = view;
                // Hybrid rounds always intend dense recall when the embedder
                // is available: a missing embedding here is a genuine
                // inference failure, not an intentional lexical-only scan.
                // The upgrade applies to the non-empty view's funnel AND the
                // preserved empty-recall funnel alike.
                if self.qvec.is_none() && crate::embed::available() {
                    if let Some(v) = self.hybrid_view.as_mut() {
                        if let Some(f) = v.funnel.as_mut() {
                            if f.dense_execution == crate::search::funnel::DenseExecution::NotRequested {
                                f.dense_execution = crate::search::funnel::DenseExecution::QueryEmbeddingFailed;
                            }
                        }
                    }
                    if let Some(f) = self.empty_recall_funnel.as_mut() {
                        if f.dense_execution == crate::search::funnel::DenseExecution::NotRequested {
                            f.dense_execution = crate::search::funnel::DenseExecution::QueryEmbeddingFailed;
                        }
                    }
                }
                // H6: a completely empty hybrid fetch must never strand
                // targeted-only grounded evidence — when neither retriever
                // surfaces the passages the graph knows answer the query,
                // the hybrid view is BUILT from that evidence so strict
                // acceptance remains free to abstain on the real text.
                if self.hybrid_view.is_none() {
                    let mut targeted_pids: Vec<String> = Vec::new();
                    if let Some(lex) = self.lexical_view.as_ref() {
                        for c in &lex.candidates {
                            if self.l1_targeted_pids.contains(&c.passage_id) && !targeted_pids.contains(&c.passage_id) {
                                targeted_pids.push(c.passage_id.clone());
                            }
                        }
                    }
                    for p in &self.pending_targeted {
                        if !targeted_pids.contains(p) {
                            targeted_pids.push(p.clone());
                        }
                    }
                    if targeted_pids.is_empty() && self.top_k > 3 {
                        // Wide reads skipped L1 up front: run the bounded
                        // targeted entity lookup now as a zero-cost fallback
                        // (empty on ordinary queries where hybrid fetch is
                        // non-empty and this whole branch never runs).
                        let seeds = graph_read::resolve_query_entities_indexed(store, &self.query, projects, 8)?;
                        if !seeds.is_empty() {
                            let (targeted, facts) = graph_read::effective_targeted_passages(store, &seeds, projects, as_of, query_scope, 16)?;
                            self.capture_l1_targeted(&targeted);
                            for p in &targeted {
                                self.l1_targeted_pids.insert(p.clone());
                            }
                            self.l1_targeted_evidence = graph_read::targeted_evidence_for(&facts);
                            targeted_pids = targeted;
                        }
                    }
                    if !targeted_pids.is_empty() {
                        let eligible = eligible_revisions(store, projects, as_of, query_scope)?;
                        let mut built = build_corpus_view_from_passages(store, &terms, targeted_pids, &eligible, query_plan, self.cfg.capture_funnel)?;
                        if !built.candidates.is_empty() {
                            // F14: the rescue view REPLACES the empty hybrid
                            // fetch, so it inherits that fetch's measured
                            // dense-execution truth — a model mismatch (or an
                            // executed empty scan, or an unavailable backend)
                            // must not regress to `NotRequested` just because
                            // targeted evidence rescued the round. Both fields
                            // copy together, preserving the invariant
                            // `dense_ran == (dense_execution == Executed)`.
                            // Zero work when capture is off: both funnels are
                            // `None` then.
                            if let (Some(bf), Some(preserved)) = (built.funnel.as_mut(), self.empty_recall_funnel.as_ref()) {
                                bf.dense_execution = preserved.dense_execution;
                                bf.dense_ran = preserved.dense_ran;
                            }
                            self.hybrid_view = Some(built);
                            // The rescue consumed the empty-fetch evidence —
                            // no stale state may outlive it.
                            self.empty_recall_funnel = None;
                        }
                    }

                }
                // L1 targeted hits join the hybrid pool (spec 2.3), even
                // when the lexical pool was empty and they never merged.
                if !self.pending_targeted.is_empty() {
                    if let Some(hybrid) = self.hybrid_view.as_mut() {
                        let eligible = eligible_revisions(store, projects, as_of, query_scope)?;
                        let pending = std::mem::take(&mut self.pending_targeted);
                        append_candidates(store, hybrid, pending, &eligible)?;
                    }
                }
                if let (Some(hybrid), Some(lexical)) = (self.hybrid_view.as_mut(), self.lexical_view.as_ref()) {
                    let present: HashSet<String> = hybrid.candidates.iter().map(|c| c.passage_id.clone()).collect();
                    let missing: Vec<crate::search::CandidateRow> = lexical
                        .candidates
                        .iter()
                        .filter(|c| !c.lexically_matched && !present.contains(&c.passage_id))
                        .cloned()
                        .collect();
                    for cand in missing {
                        if !hybrid.candidates.iter().any(|c| c.passage_id == cand.passage_id) {
                            let captured_pid = hybrid.funnel.as_ref().map(|_| cand.passage_id.clone());
                            hybrid.candidates.push(cand);
                            if let (Some(f), Some(pid)) = (hybrid.funnel.as_mut(), captured_pid) {
                                f.pool_ids.push(pid);
                            }
                        }
                    }
                }
                Ok(())
            }
            AdaptiveNeed::BridgeL4 => {
                if self.hybrid_view.is_none() {
                    return Ok(());
                }
                let mut visible_entities: std::collections::HashSet<String> = std::collections::HashSet::new();
                let mut chain_provenance: std::collections::HashMap<String, BridgeCandidate> = std::collections::HashMap::new();
                let bridges = bridge_passages(store, &self.query, projects, as_of, query_scope, &self.l3_top, self.hybrid_view.as_ref(), &mut visible_entities, &mut chain_provenance)?;
                // The discovery pass RAN — even when it returns zero bridges.
                // That distinction is the conditional-recall denominator:
                // "ran, found nothing" is evidence; "never ran" is not.
                self.l4_discovery_ran = true;
                self.l4_candidates_found = bridges.len();
                // Discovery-vs-admission attribution (capture-only): every
                // discovered bridge is remembered before the cap so the
                // funnel can distinguish "never found" from "found but cut".
                if self.cfg.capture_funnel {
                    self.l4_discovered_ids_capture = bridges.iter().map(|c| c.passage_id.clone()).collect();
                }
                // Entity-balanced admission: round-robin across distinct
                // primary query seed entities (each bucket pre-ordered
                // depth-tiered — hop_depth DESC, priority DESC — in
                // discovery) so a high-degree hub entity can never starve a
                // second query entity's bridges, then fill any leftover
                // budget depth-tiered as well.
                // The cap bounds marginal MiniLM inference; discovered-but-
                // not-admitted candidates report exactly in the funnel as
                // DroppedAtBridgeAdmission.
                let admitted = admit_bridges_balanced(bridges, 8);
                self.l4_bridge_ids = admitted.iter().map(|c| c.passage_id.clone()).collect();
                // Structured query-seed metadata for the L4 re-evaluation:
                // clamp exemption and entity-balanced selection key off it.
                self.l4_structured_bridges = admitted
                    .iter()
                    .filter(|c| c.structured_query_seed)
                    .map(|c| {
                        (
                            c.passage_id.clone(),
                            crate::search::select::StructuredBridgeMeta {
                                seed_entity_id: c.seed_entity_id.clone().unwrap_or_default(),
                                hop_depth: c.hop_depth,
                                priority: c.priority,
                                conflicted: c.conflicted,
                                chain_root: c.chain_root,
                                admitted: true,
                                claim_signatures: c.claim_signatures.clone(),
                            },
                        )
                    })
                    .collect();
                // Top-3-resident chain provenance (M1): a truth-resolved
                // chain passage the L3 pipeline already surfaced never went
                // through admission — it was never DISCOVERED as a bridge
                // because it was already pooled — but it is chain evidence
                // exactly as much as an admitted one. Merging it here keeps
                // it inside ctx.bridges and chain_evidence_set with its full
                // hop depth: the completion logic and chain-scoped coverage
                // can never treat an already-answering hop-2 passage as
                // chain-disconnected merely because L3 ranked it first.
                // Admission/funnel channels (l4_bridge_ids, candidates_found,
                // discovered_ids) are deliberately NOT widened — they certify
                // genuine bridge discovery only.
                for (pid, _) in &self.l3_top {
                    if self.l4_structured_bridges.contains_key(pid) {
                        continue;
                    }
                    if let Some(prov) = chain_provenance.get(pid) {
                        if prov.structured_query_seed {
                            self.l4_structured_bridges.insert(pid.clone(), crate::search::select::StructuredBridgeMeta {
                                seed_entity_id: prov.seed_entity_id.clone().unwrap_or_default(),
                                hop_depth: prov.hop_depth,
                                priority: prov.priority,
                                conflicted: prov.conflicted,
                                chain_root: prov.chain_root,
                                admitted: false,
                                claim_signatures: prov.claim_signatures.clone(),
                            });
                        }
                    }
                }
                // Primary seed mention surfaces for direct-evidence
                // preservation in selection — one indexed resolution,
                // same canonical owner the traversal used.
                {
                    let detailed = graph_read::resolve_query_entities_detailed(store, &self.query, projects, 8)?;
                    // Seed witness = resolution ∩ VISIBLE graph presence, in
                    // deterministic resolution order. Resolution alone
                    // witnesses only alias residue — a retracted fact leaves
                    // its entity aliases behind, so keying acceptance or
                    // selection on raw resolution would let a caller
                    // distinguish "retracted" from "never existed" (the
                    // oracle-free isolation invariant). Filtering to
                    // entities the truth pipeline actually surfaces in the
                    // effective graph makes the witness epistemically exact:
                    // a seed whose every fact is retracted, foreign,
                    // future-dated, wrong-scope or broken-support is
                    // indistinguishable from absence, while a broken-chain
                    // seed (the missing-intermediate case) keeps its witness
                    // through its remaining visible facts. Vec ordering is
                    // deterministic across processes — HashMap iteration
                    // order must never reach wire-visible behavior.
                    let mut ordered: Vec<(String, Vec<String>)> = Vec::new();
                    for (eid, norm) in detailed {
                        if !visible_entities.contains(&eid) {
                            continue;
                        }
                        // Mention surfaces must be stemmed through the exact
                        // production tokenizer: candidate matching compares
                        // against stemmed index_text tokens, so an unstemmed
                        // surname ("mills", "brooks", "adams") never matches
                        // its stemmed form and direct grounding silently
                        // loses the entity it was meant to preserve.
                        let stemmed = crate::search::stemmed_tokens(&norm).join(" ");
                        if stemmed.is_empty() {
                            continue;
                        }
                        if let Some(entry) = ordered.iter_mut().find(|(e, _)| *e == eid) {
                            if !entry.1.contains(&stemmed) {
                                entry.1.push(stemmed);
                            }
                        } else {
                            ordered.push((eid, vec![stemmed]));
                        }
                    }
                    self.l4_seed_mentions = ordered;
                }
                let top: Vec<String> = admitted.into_iter().map(|c| c.passage_id).collect();
                if let Some(view) = self.hybrid_view.as_mut() {
                    let eligible = eligible_revisions(store, projects, as_of, query_scope)?;
                    append_candidates(store, view, top, &eligible)?;
                }
                Ok(())
            }
            AdaptiveNeed::Done => Ok(()),
        }
    }

    // ------------------------------------------------------------------
    // Evaluation rounds — pure lock-free compute over owned snapshots.
    // ------------------------------------------------------------------

    pub fn evaluate_round(&mut self) {
        if self.need == AdaptiveNeed::Done {
            return;
        }
        loop {
            match self.tier {
                ExecutionTier::L0 => {
                    if !self.eval_tier0() { return; }
                }
                ExecutionTier::L1 => {
                    if !self.eval_tier1() { return; }
                }
                ExecutionTier::L2 => {
                    if !self.eval_tier2() { return; }
                }
                ExecutionTier::L3 => {
                    if !self.eval_tier3() { return; }
                }
                ExecutionTier::L4 => {
                    self.eval_tier4();
                    return;
                }
            }
        }
    }

    /// Returns true while the loop should continue evaluating (the next
    /// tier's data is already available); false means a fetch is needed.
    fn eval_tier0(&mut self) -> bool {
        let plan = plan::plan_query_with_embedding(&self.query, self.top_k, None);
        let multipart = crate::search::multipart::detect(&self.query);
        let temporal_window = crate::temporal::parse_temporal_query_as_of(&self.query, &self.as_of);
        // Narrow lookups only: coverage/acceptance at a lexical-only tier
        // cannot certify the wide conversational recall shape — measured on
        // the dev slice, wide questions that exit here lose evidence the
        // hybrid pipeline recovers, so wide reads always advance.
        let preconditions = plan.intent == QueryIntent::Single && temporal_window.is_none() && multipart.is_none() && self.top_k <= 3;
        let capped = self.max_tier == ExecutionTier::L0;

        // Skip evaluation entirely when the tier can never terminate the
        // ladder — the fetch still honestly ran, but acceptance inference is
        // wasted on a certain escalation.
        if !preconditions && !capped {
            self.steps.push(ExecutionStep { tier: ExecutionTier::L0, outcome: ExecutionOutcome::Skipped, reason: "intent_requires_escalation".to_string() });
            self.tier = ExecutionTier::L1;
            self.need = AdaptiveNeed::TargetedL1;
            return false;
        }

        let Some(view) = self.lexical_view.as_ref() else {
            return self.zero_candidates(ExecutionTier::L0, capped, AdaptiveNeed::TargetedL1, ExecutionTier::L1);
        };
        let (resp, debug) = evaluate_inner(view, &self.query, "", &self.cfg, &self.as_of, true, None, None);
        if capped {
            self.steps.push(cap_step(ExecutionTier::L0));
            self.finish(ExecutionTier::L0, resp, self.capture_debug(debug));
            return false;
        }
        match l0_verdict(view, &resp, &debug, &self.cfg) {
            Verdict::Satisfied(reason) => {
                self.steps.push(ExecutionStep { tier: ExecutionTier::L0, outcome: ExecutionOutcome::Satisfied, reason });
                self.finish(ExecutionTier::L0, resp, self.capture_debug(debug));
                false
            }
            Verdict::Escalate(reason) => {
                self.steps.push(ExecutionStep { tier: ExecutionTier::L0, outcome: ExecutionOutcome::Escalated, reason });
                self.tier = ExecutionTier::L1;
                self.need = AdaptiveNeed::TargetedL1;
                false
            }
        }
    }

    fn eval_tier1(&mut self) -> bool {
        let plan = plan::plan_query_with_embedding(&self.query, self.top_k, None);
        let multipart = crate::search::multipart::detect(&self.query);
        let temporal_window = crate::temporal::parse_temporal_query_as_of(&self.query, &self.as_of);
        let preconditions = matches!(plan.intent, QueryIntent::Single | QueryIntent::Temporal | QueryIntent::CurrentState) && multipart.is_none() && self.top_k <= 3;
        let capped = self.max_tier == ExecutionTier::L1;

        if !preconditions && !capped {
            self.steps.push(ExecutionStep { tier: ExecutionTier::L1, outcome: ExecutionOutcome::Skipped, reason: "intent_requires_escalation".to_string() });
            self.tier = ExecutionTier::L2;
            self.need = AdaptiveNeed::HybridView;
            return false;
        }

        let Some(view) = self.lexical_view.as_ref() else {
            return self.zero_candidates(ExecutionTier::L1, capped, AdaptiveNeed::HybridView, ExecutionTier::L2);
        };
        let (resp, debug) = evaluate_inner(view, &self.query, "", &self.cfg, &self.as_of, true, None, None);
        if capped {
            self.steps.push(cap_step(ExecutionTier::L1));
            self.finish(ExecutionTier::L1, resp, self.capture_debug(debug));
            return false;
        }
        // Acceptance is never weakened by soft mode: an abstaining decision
        // escalates so dense, rerank and QA can rescue or confirm it.
        let strict_ok = resp.status == "ok";
        let strong_hit = debug.idf_union_coverage >= 0.90;
        // K1: L1 never certifies an unchanged ambiguous lexical pool. Real
        // corroboration — an in-window temporal hit or an effective entity-
        // grounded fact confirming the selected passage — is mandatory.
        let corroboration = l1_corroboration(
            view,
            &resp,
            temporal_window.as_ref(),
            &self.l1_targeted_pids,
            &self.l1_targeted_evidence,
            &self.l1_non_entity_terms,
            &self.query,
            &self.l1_matched_mentions,
            &self.l1_matched_entities.iter().cloned().collect(),
        );
        let satisfied = corroboration.is_ok()
            && strong_hit
            && resp.status != "conflicting_evidence"
            && strict_ok
            && !resp.passages.is_empty();
        if satisfied {
            self.steps.push(ExecutionStep { tier: ExecutionTier::L1, outcome: ExecutionOutcome::Satisfied, reason: "entity_temporal_direct_hit".to_string() });
            self.finish(ExecutionTier::L1, resp, self.capture_debug(debug));
            false
        } else {
            let reason = match corroboration {
                Err(r) if r == "no_targeted_corroboration" => r,
                Err(r) if r == "ambiguous_margin" => r,
                _ => escalate_reason(&resp, debug.idf_union_coverage, 0.90),
            };
            self.steps.push(ExecutionStep { tier: ExecutionTier::L1, outcome: ExecutionOutcome::Escalated, reason });
            self.tier = ExecutionTier::L2;
            self.need = AdaptiveNeed::HybridView;
            false
        }
    }

    fn eval_tier2(&mut self) -> bool {
        let plan = self.hybrid_plan();
        let multipart = crate::search::multipart::detect(&self.query);
        let temporal_window = crate::temporal::parse_temporal_query_as_of(&self.query, &self.as_of);
        let preconditions = plan.intent == QueryIntent::Single && multipart.is_none() && temporal_window.is_none();
        let capped = self.max_tier == ExecutionTier::L2;

        if !preconditions && !capped {
            self.steps.push(ExecutionStep { tier: ExecutionTier::L2, outcome: ExecutionOutcome::Skipped, reason: "intent_requires_escalation".to_string() });
            // No fetch needed for L3 — the same hybrid view serves it.
            self.tier = ExecutionTier::L3;
            return true;
        }

        let Some(view) = self.hybrid_view.as_ref() else {
            if capped {
                self.steps.push(cap_step(ExecutionTier::L2));
                self.finish(ExecutionTier::L2, insufficient(&self.query, &self.as_of), None);
                return false;
            }
            self.steps.push(ExecutionStep { tier: ExecutionTier::L2, outcome: ExecutionOutcome::Escalated, reason: "no_candidates".to_string() });
            self.tier = ExecutionTier::L3;
            return true;
        };
        let (resp, debug) = evaluate_inner(view, &self.query, "", &self.cfg, &self.as_of, true, None, None);
        if capped {
            self.steps.push(cap_step(ExecutionTier::L2));
            self.finish(ExecutionTier::L2, resp, self.capture_debug(debug));
            return false;
        }
        // BM25+dense consensus, evaluated against the ACTUALLY SELECTED
        // top-1 passage — never blindly against the first pool row, which
        // fusion ordering may not even surface.
        let selected = resp
            .passages
            .first()
            .and_then(|p| view.candidates.iter().find(|c| c.passage_id == p.passage_id));
        let consensus = if self.top_k > 3 {
            // Wide reads: the acceptance gate already constrains what may
            // certify; both-retriever top-2 agreement on the selected
            // passage is the consensus bar.
            selected.is_some_and(|c| c.bm_rank <= 1 && c.dense_rank.is_some_and(|r| r <= 1))
        } else {
            // Narrow reads demand STRICT #1 agreement in both retrievers
            // AND genuine margin separation — either a singleton pool or
            // the same lexical dominance bar L0 uses — so a competitive
            // two-candidate pool (the "Node.js guide" vs "Ryan Dahl created
            // Node.js" shape) always escalates to the L3 cross-encoder
            // instead of being certified by ordinal agreement alone.
            let strict_top = selected.is_some_and(|c| c.bm_rank == 0 && c.dense_rank == Some(0));
            strict_top && {
                let mut lexical: Vec<&crate::search::CandidateRow> = view.candidates.iter().filter(|c| c.lexically_matched).collect();
                lexical.sort_by_key(|r| r.bm_rank);
                lexical.len() <= 1 || lexical[0].score <= lexical[1].score / 0.70
            }
        };
        let strict_ok = resp.status == "ok";
        let satisfied = consensus
            && debug.idf_union_coverage >= 0.85
            && resp.status != "conflicting_evidence"
            && strict_ok
            && !resp.passages.is_empty();
        if satisfied {
            self.steps.push(ExecutionStep { tier: ExecutionTier::L2, outcome: ExecutionOutcome::Satisfied, reason: "hybrid_consensus".to_string() });
            self.finish(ExecutionTier::L2, resp, self.capture_debug(debug));
            false
        } else {
            let reason = if !consensus {
                "bm25_dense_disagreement".to_string()
            } else {
                escalate_reason(&resp, debug.idf_union_coverage, 0.85)
            };
            self.steps.push(ExecutionStep { tier: ExecutionTier::L2, outcome: ExecutionOutcome::Escalated, reason });
            self.tier = ExecutionTier::L3;
            true
        }
    }

    fn eval_tier3(&mut self) -> bool {
        let capped = self.max_tier == ExecutionTier::L3;
        let Some(view) = self.hybrid_view.as_ref() else {
            // The hybrid fetch found nothing at all — L3 has no input; the
            // honest terminal answer is insufficient context, and L4 bridging
            // has no seeds to work with either.
            let resp = insufficient(&self.query, &self.as_of);
            self.steps.push(ExecutionStep { tier: ExecutionTier::L3, outcome: ExecutionOutcome::Satisfied, reason: "no_candidates".to_string() });
            self.finish(ExecutionTier::L3, resp, None);
            return false;
        };
        let mut memo = std::mem::take(&mut self.rerank_memo);
        let (resp, debug) = evaluate_inner(view, &self.query, "", &self.cfg, &self.as_of, false, Some(&mut memo), None);
        self.rerank_memo = memo;
        // Honest trace: rerank_used means the cross-encoder actually produced
        // scores — an available-but-failing reranker never certifies usage.
        self.rerank_used = !debug.rerank_scores.is_empty();
        // Capture L4 seed material: the final selected passages with text.
        self.l3_top = resp
            .passages
            .iter()
            .take(3)
            .map(|p| {
                let text = view.candidates.iter().find(|c| c.passage_id == p.passage_id).map(|c| c.text.clone()).unwrap_or_default();
                (p.passage_id.clone(), text)
            })
            .collect();
        self.l3_idf_union = debug.idf_union_coverage;
        self.l3_evaluated = true;
        self.l3_resp = Some(resp.clone());
        self.l3_debug = if self.cfg.capture_funnel { Some(debug.clone()) } else { None };

        if capped {
            self.steps.push(cap_step(ExecutionTier::L3));
            self.finish(ExecutionTier::L3, resp, self.capture_debug(debug));
            return false;
        }
        // K11b — surgical L4 escalation criteria: multi-hop structure,
        // uncovered multipart clauses, or genuinely cross-session-starved
        // list/preference reads. Single and Temporal questions NEVER
        // escalate on coverage alone — their evidence is single-source by
        // construction, so bridging them is pure latency cost.
        let plan = self.hybrid_plan();
        let multipart = crate::search::multipart::detect(&self.query);
        let uncovered_clause = multipart.as_ref().is_some_and(|mp| {
            mp.clauses.len() >= 2 && mp.clauses.iter().any(|clause| {
                !clause.is_empty() && clause.iter().all(|t| {
                    !self.l3_top.iter().any(|(_, text)| {
                        let stemmed = crate::search::stemmed_tokens(text);
                        stemmed.iter().any(|tok| tok == t)
                    })
                })
            })
        });
        let distinct_revs: HashSet<&str> = resp.passages.iter().map(|p| p.revision.as_str()).collect();
        let list_starved = self.top_k > 3
            && plan.intent == QueryIntent::ListOrCount
            && (distinct_revs.len() < 2 || debug.idf_union_coverage < 0.75);
        let preference_starved = self.top_k > 3
            && plan.intent == QueryIntent::PreferenceInference
            && debug.idf_union_coverage < 0.60;
        let escalate = plan.intent == QueryIntent::MultiHop || uncovered_clause || list_starved || preference_starved;
        if escalate {
            let reason = if plan.intent == QueryIntent::MultiHop {
                "intent_requires_escalation"
            } else if uncovered_clause {
                "uncovered_multipart_clause"
            } else {
                "low_coverage"
            };
            self.steps.push(ExecutionStep { tier: ExecutionTier::L3, outcome: ExecutionOutcome::Escalated, reason: reason.to_string() });
            self.tier = ExecutionTier::L4;
            self.need = AdaptiveNeed::BridgeL4;
            false
        } else {
            // Honest terminal reason: the cross-encoder only earns the
            // "reranked" qualifier when it actually produced scores — a
            // disabled or failing reranker reports plain "sufficient",
            // exactly matching the legacy path's vocabulary.
            let reason = if self.rerank_used { "reranked_sufficient" } else { "sufficient" };
            self.steps.push(ExecutionStep { tier: ExecutionTier::L3, outcome: ExecutionOutcome::Satisfied, reason: reason.to_string() });
            self.finish(ExecutionTier::L3, resp, self.capture_debug(debug));
            false
        }
    }

    fn eval_tier4(&mut self) {
        let Some(view) = self.hybrid_view.as_ref() else {
            let resp = insufficient(&self.query, &self.as_of);
            self.steps.push(ExecutionStep { tier: ExecutionTier::L4, outcome: ExecutionOutcome::Satisfied, reason: "no_candidates".to_string() });
            self.finish(ExecutionTier::L4, resp, None);
            return;
        };
        // Monotonic chain-aware acceptance (M3): the L3-result reuse
        // shortcut is only valid when NO chain-aware context exists at all.
        // When the router classified the read MultiHop and the seed witness
        // resolved graph presence (seed mentions or structured provenance),
        // chain-aware acceptance CHANGES the verdict even over a
        // byte-identical pool — chain-inconsistent verdict exclusion and
        // chain-scoped coverage decide abstention, not passage membership.
        // Skipping the re-evaluation here made broken-chain abstention
        // depend on whether an unrelated passage happened to be admitted as
        // a bridge: adding or removing a fact that never enters the answer
        // could flip insufficient_context to ok, a non-monotonic acceptance
        // surface. The memoized rerank scores make the re-evaluation cost
        // pure selection/acceptance compute — zero extra cross-encoder
        // inference.
        let multihop_pre = self.hybrid_plan().intent == QueryIntent::MultiHop;
        let chain_context_present = multihop_pre && (!self.l4_seed_mentions.is_empty() || !self.l4_structured_bridges.is_empty());
        if self.l4_bridge_ids.is_empty() && !chain_context_present {
            // Zero bridges survived eligibility AND no chain-aware context
            // exists: the pool is byte-identical to the one L3 just
            // evaluated and evaluation is deterministic, so re-running
            // selection would reproduce the identical response at full
            // cost — reuse the captured L3 result verbatim.
            self.steps.push(ExecutionStep { tier: ExecutionTier::L4, outcome: ExecutionOutcome::Satisfied, reason: "multihop_no_bridges".to_string() });
            let resp = self.l3_resp.clone().unwrap_or_else(|| insufficient(&self.query, &self.as_of));
            let l3_debug = self.l3_debug.take();
            self.finish(ExecutionTier::L4, resp, l3_debug);
            return;
        }
        // The completion invariant keys on the router's own classification:
        // L4 escalation also fires for non-multihop shapes (uncovered
        // conjunctive clauses, starved list/preference reads) whose answers
        // legitimately live in hop-1 direct evidence, so chain completion
        // may only veto when the router itself routed MultiHop. Keys on the
        // driver's own hybrid plan — the exact classification the ladder
        // escalated under (injected off-lock with the real query embedding
        // in production; semantic wh-frame detection is centroid-based,
        // never lexical).
        let multihop_intent = self.hybrid_plan().intent == QueryIntent::MultiHop;
        let structured_ctx = crate::search::select::StructuredBridgeContext {
            bridges: std::mem::take(&mut self.l4_structured_bridges),
            seed_mentions: std::mem::take(&mut self.l4_seed_mentions),
            multihop_intent,
        };
        let structured_ref = if structured_ctx.bridges.is_empty() && structured_ctx.seed_mentions.is_empty() { None } else { Some(&structured_ctx) };
        let mut memo = std::mem::take(&mut self.rerank_memo);
        let (resp, debug) = evaluate_inner(view, &self.query, "", &self.cfg, &self.as_of, false, Some(&mut memo), structured_ref);
        self.rerank_memo = memo;
        // The context is consumed by the evaluation round — restore it so
        // funnel/debug consumers still observe the admission metadata.
        self.l4_structured_bridges = structured_ctx.bridges;
        self.l4_seed_mentions = structured_ctx.seed_mentions;
        self.l4_passages_selected = resp
            .passages
            .iter()
            .filter(|p| self.l4_bridge_ids.iter().any(|b| b == &p.passage_id))
            .count();
        self.steps.push(ExecutionStep { tier: ExecutionTier::L4, outcome: ExecutionOutcome::Satisfied, reason: "multihop_expanded".to_string() });
        self.finish(ExecutionTier::L4, resp, self.capture_debug(debug));
    }

    /// Shared empty-pool escalation: record the miss and advance, or finish
    /// at the cap with honest insufficient context.
    fn zero_candidates(&mut self, tier: ExecutionTier, capped: bool, next_need: AdaptiveNeed, next_tier: ExecutionTier) -> bool {
        if capped {
            self.steps.push(cap_step(tier));
            self.finish(tier, insufficient(&self.query, &self.as_of), None);
        } else {
            self.steps.push(ExecutionStep { tier, outcome: ExecutionOutcome::Escalated, reason: "no_candidates".to_string() });
            self.tier = next_tier;
            self.need = next_need;
        }
        false
    }
}
