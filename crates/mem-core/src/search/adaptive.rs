//! M4-B adaptive execution tiers (L0-L4) with deterministic multi-hop
//! expansion. Opt-in only: the legacy pipeline in `mod.rs`/`select.rs` is
//! bit-for-bit untouched, and every frozen `top_k <= 3` gate keeps running
//! the exact historical path. Zero LLM calls anywhere — every escalation
//! signal is structural, lexical, dense-vector or cross-encoder based.
//!
//! The driver is orchestrated in rounds so the server never holds the store
//! mutex across neural inference: each `fetch_round` runs under the lock,
//! each `evaluate_round` is pure lock-free compute over owned snapshots.

use crate::search::plan::{self, QueryIntent};
use crate::search::{query_terms, CorpusView, CandidateRow, RetrievalConfig, SearchDebug, evaluate_inner, salient_entities};
use crate::store::{eligible_revisions, Store, StoreError};
use crate::types::{ExecutionStep, ExecutionTier, ExecutionTrace, SearchResponse};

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

pub struct AdaptiveDriver {
    query: String,
    as_of: String,
    cfg: RetrievalConfig,
    top_k: usize,
    max_tier: ExecutionTier,
    need: AdaptiveNeed,
    tier: ExecutionTier,
    steps: Vec<ExecutionStep>,
    qvec: Option<Vec<f32>>,
    lexical_view: Option<CorpusView>,
    hybrid_view: Option<CorpusView>,
    rerank_memo: std::collections::HashMap<String, f32>,
    dense_used: bool,
    rerank_used: bool,
    l4_candidates_found: usize,
    l4_passages_selected: usize,
    l4_bridge_ids: Vec<String>,
    result: Option<(SearchResponse, ExecutionTrace)>,
    /// L3 evaluation artifacts needed to seed L4 bridging: final selected
    /// passage ids and their texts.
    l3_top: Vec<(String, String)>,
    l3_idf_union: f64,
    l3_evaluated: bool,
    /// L1 targeted passages that had no lexical pool to join (zero lexical
    /// candidates). They rejoin the hybrid pool at L2 so entity-resolvable
    /// queries with no lexical overlap are never stranded.
    pending_targeted: Vec<String>,
}

fn insufficient(query: &str, as_of: &str) -> SearchResponse {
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
    }
}

fn cap_step(tier: ExecutionTier) -> ExecutionStep {
    ExecutionStep { tier, outcome: "capped".to_string(), reason: "max_tier_reached".to_string() }
}

impl AdaptiveDriver {
    pub fn new(query: &str, as_of: &str, top_k: usize, cfg: &RetrievalConfig, max_tier: ExecutionTier) -> Self {
        let mut cfg2 = cfg.clone();
        cfg2.top_k = top_k.clamp(1, 24);
        AdaptiveDriver {
            query: query.to_string(),
            as_of: as_of.to_string(),
            cfg: cfg2,
            top_k: top_k.clamp(1, 24),
            max_tier,
            need: AdaptiveNeed::LexicalView,
            tier: ExecutionTier::L0,
            steps: Vec::new(),
            qvec: None,
            lexical_view: None,
            hybrid_view: None,
            rerank_memo: std::collections::HashMap::new(),
            dense_used: false,
            rerank_used: false,
            l4_candidates_found: 0,
            l4_passages_selected: 0,
            l4_bridge_ids: Vec::new(),
            result: None,
            l3_top: Vec::new(),
            l3_idf_union: 0.0,
            l3_evaluated: false,
            pending_targeted: Vec::new(),
        }
    }

    /// Full reset after a store-generation mismatch: every accumulated
    /// snapshot belongs to the old generation and must never mix with the
    /// new one.
    pub fn restart(&mut self) {
        let fresh = AdaptiveDriver::new(&self.query, &self.as_of, self.top_k, &self.cfg, self.max_tier);
        *self = fresh;
    }

    pub fn need(&self) -> AdaptiveNeed {
        self.need
    }

    /// The hybrid fetch consumes the raw-query embedding — computed by the
    /// caller OFF the store lock exactly like the legacy fetch path.
    pub fn needs_query_embedding(&self) -> bool {
        self.need == AdaptiveNeed::HybridView && self.qvec.is_none() && crate::embed::available()
    }

    pub fn set_query_embedding(&mut self, qvec: Option<Vec<f32>>) {
        self.qvec = qvec;
    }

    pub fn take_result(self) -> Option<(SearchResponse, ExecutionTrace)> {
        self.result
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

    fn finish(&mut self, tier: ExecutionTier, resp: SearchResponse) {
        let trace = self.trace(tier);
        self.result = Some((resp, trace));
        self.need = AdaptiveNeed::Done;
    }

    // ------------------------------------------------------------------
    // Fetch rounds — run under the store lock, pure SQL.
    // ------------------------------------------------------------------

    pub fn fetch_round(&mut self, store: &Store, projects: &[String], as_of: &str, query_scope: &str) -> Result<(), StoreError> {
        match self.need {
            AdaptiveNeed::LexicalView => {
                let terms = query_terms(&self.query);
                if terms.is_empty() {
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
                let view = CorpusView::fetch_with_temporal(store, &terms, None, &cfg, projects, as_of, query_scope, temporal_window.as_ref(), query_plan)?;
                self.lexical_view = view;
                Ok(())
            }
            AdaptiveNeed::TargetedL1 => {
                let targeted = self.targeted_fact_passages(store, projects, as_of, query_scope)?;
                match self.lexical_view.as_mut() {
                    Some(view) => append_candidates(store, view, targeted)?,
                    None => self.pending_targeted = targeted,
                }
                Ok(())
            }
            AdaptiveNeed::HybridView => {
                let terms = query_terms(&self.query);
                if terms.is_empty() {
                    return Ok(());
                }
                self.dense_used = self.qvec.is_some();
                let query_plan = plan::plan_query_with_embedding(&self.query, self.top_k, self.qvec.as_deref());
                let mut cfg = self.cfg.clone();
                if query_plan.expanded_recall {
                    cfg.candidate_limit = cfg.candidate_limit.max(cfg.expanded_pool_floor);
                }
                let temporal_window = if self.top_k > 3 {
                    crate::temporal::parse_temporal_query_as_of(&self.query, as_of)
                } else {
                    None
                };
                let view = CorpusView::fetch_with_temporal(store, &terms, self.qvec.as_deref(), &cfg, projects, as_of, query_scope, temporal_window.as_ref(), query_plan)?;
                self.hybrid_view = view;
                // L1 targeted hits join the hybrid pool (spec 2.3), even
                // when the lexical pool was empty and they never merged.
                if !self.pending_targeted.is_empty() {
                    if let Some(hybrid) = self.hybrid_view.as_mut() {
                        let pending = std::mem::take(&mut self.pending_targeted);
                        append_candidates(store, hybrid, pending)?;
                    }
                }
                if let (Some(hybrid), Some(lexical)) = (self.hybrid_view.as_mut(), self.lexical_view.as_ref()) {
                    let present: std::collections::HashSet<String> = hybrid.candidates.iter().map(|c| c.passage_id.clone()).collect();
                    let missing: Vec<CandidateRow> = lexical
                        .candidates
                        .iter()
                        .filter(|c| !c.lexically_matched && !present.contains(&c.passage_id))
                        .cloned()
                        .collect();
                    for cand in missing {
                        if !hybrid.candidates.iter().any(|c| c.passage_id == cand.passage_id) {
                            hybrid.candidates.push(cand);
                        }
                    }
                }
                Ok(())
            }
            AdaptiveNeed::BridgeL4 => {
                if self.hybrid_view.is_none() {
                    return Ok(());
                }
                let bridges = self.bridge_passages(store, projects, as_of, query_scope)?;
                self.l4_candidates_found = bridges.len();
                // At most the 8 highest-priority bridges enter the pool —
                // bounding the marginal MiniLM inference exactly per spec.
                let top: Vec<String> = bridges.into_iter().take(8).collect();
                self.l4_bridge_ids = top.clone();
                if let Some(view) = self.hybrid_view.as_mut() {
                    append_candidates(store, view, top)?;
                }
                Ok(())
            }
            AdaptiveNeed::Done => Ok(()),
        }
    }

    /// Entity/temporal targeted lookup (L1): indexed SQL only. Resolve
    /// caller-visible entities matching the query, pull up to 16 caller-
    /// eligible grounded fact_supports passages. Every row is filtered by
    /// project membership, valid_from <= as_of, retraction, status and —
    /// finally — revision eligibility, so nothing restricted can leak.
    fn targeted_fact_passages(&self, store: &Store, projects: &[String], as_of: &str, query_scope: &str) -> Result<Vec<String>, StoreError> {
        let seeds = resolve_query_entities(store, &self.query, projects, 8)?;
        if seeds.is_empty() {
            return Ok(Vec::new());
        }
        let eligible = eligible_revisions(store, projects, as_of, query_scope)?;
        fact_grounded_passages(store, &seeds, projects, as_of, &eligible, 16)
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
            self.steps.push(ExecutionStep { tier: ExecutionTier::L0, outcome: "skipped".to_string(), reason: "intent_requires_escalation".to_string() });
            self.tier = ExecutionTier::L1;
            self.need = AdaptiveNeed::TargetedL1;
            return false;
        }

        let Some(view) = self.lexical_view.as_ref() else {
            return self.zero_candidates(ExecutionTier::L0, capped, AdaptiveNeed::TargetedL1, ExecutionTier::L1);
        };
        let (resp, debug) = evaluate_inner(view, &self.query, "", &self.cfg, &self.as_of, true, None);
        if capped {
            self.steps.push(cap_step(ExecutionTier::L0));
            self.finish(ExecutionTier::L0, resp);
            return false;
        }
        match l0_verdict(view, &resp, &debug, &self.cfg) {
            Verdict::Satisfied(reason) => {
                self.steps.push(ExecutionStep { tier: ExecutionTier::L0, outcome: "satisfied".to_string(), reason });
                self.finish(ExecutionTier::L0, resp);
                false
            }
            Verdict::Escalate(reason) => {
                self.steps.push(ExecutionStep { tier: ExecutionTier::L0, outcome: "escalated".to_string(), reason });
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
            self.steps.push(ExecutionStep { tier: ExecutionTier::L1, outcome: "skipped".to_string(), reason: "intent_requires_escalation".to_string() });
            self.tier = ExecutionTier::L2;
            self.need = AdaptiveNeed::HybridView;
            return false;
        }

        let Some(view) = self.lexical_view.as_ref() else {
            return self.zero_candidates(ExecutionTier::L1, capped, AdaptiveNeed::HybridView, ExecutionTier::L2);
        };
        let (resp, debug) = evaluate_inner(view, &self.query, "", &self.cfg, &self.as_of, true, None);
        if capped {
            self.steps.push(cap_step(ExecutionTier::L1));
            self.finish(ExecutionTier::L1, resp);
            return false;
        }
        // Strong targeted hit: high coverage, in-window evidence when the
        // query is temporal, zero conflict, strict acceptance passing.
        let mut in_window_ok = true;
        if let Some(w) = temporal_window.as_ref() {
            in_window_ok = resp.passages.iter().any(|p| {
                view.candidates.iter().any(|c| c.passage_id == p.passage_id && crate::search::temporal_in_window(&c.occurred_at, w))
            });
        }
        // Acceptance is never weakened by soft mode: an abstaining decision
        // escalates so dense, rerank and QA can rescue or confirm it. Soft
        // mode governs response shaping only, never the exit decision.
        let strict_ok = resp.status == "ok";
        // Narrow lookups (top_k <= 3) exit on acceptance strength alone;
        // wide conversational reads must additionally clear the strong
        // targeted-hit coverage bar — early exits never weaken acceptance.
        let strong_hit = debug.idf_union_coverage >= 0.90;
        let satisfied = (self.top_k <= 3 || strong_hit)
            && in_window_ok
            && resp.status != "conflicting_evidence"
            && strict_ok
            && !resp.passages.is_empty();
        if satisfied {
            self.steps.push(ExecutionStep { tier: ExecutionTier::L1, outcome: "satisfied".to_string(), reason: "entity_temporal_direct_hit".to_string() });
            self.finish(ExecutionTier::L1, resp);
            false
        } else {
            let reason = escalate_reason(&resp, debug.idf_union_coverage, 0.90);
            self.steps.push(ExecutionStep { tier: ExecutionTier::L1, outcome: "escalated".to_string(), reason });
            self.tier = ExecutionTier::L2;
            self.need = AdaptiveNeed::HybridView;
            false
        }
    }

    fn eval_tier2(&mut self) -> bool {
        let plan = plan::plan_query_with_embedding(&self.query, self.top_k, self.qvec.as_deref());
        let multipart = crate::search::multipart::detect(&self.query);
        let temporal_window = crate::temporal::parse_temporal_query_as_of(&self.query, &self.as_of);
        let preconditions = plan.intent == QueryIntent::Single && multipart.is_none() && temporal_window.is_none();
        let capped = self.max_tier == ExecutionTier::L2;

        if !preconditions && !capped {
            self.steps.push(ExecutionStep { tier: ExecutionTier::L2, outcome: "skipped".to_string(), reason: "intent_requires_escalation".to_string() });
            // No fetch needed for L3 — the same hybrid view serves it.
            self.tier = ExecutionTier::L3;
            return true;
        }

        let Some(view) = self.hybrid_view.as_ref() else {
            if capped {
                self.steps.push(cap_step(ExecutionTier::L2));
                self.finish(ExecutionTier::L2, insufficient(&self.query, &self.as_of));
                return false;
            }
            self.steps.push(ExecutionStep { tier: ExecutionTier::L2, outcome: "escalated".to_string(), reason: "no_candidates".to_string() });
            self.tier = ExecutionTier::L3;
            return true;
        };
        let (resp, debug) = evaluate_inner(view, &self.query, "", &self.cfg, &self.as_of, true, None);
        if capped {
            self.steps.push(cap_step(ExecutionTier::L2));
            self.finish(ExecutionTier::L2, resp);
            return false;
        }
        // BM25+dense consensus: the fused #1 sits in the top-2 of BOTH
        // retrievers. bm_rank/dense_rank are 0-indexed; top-2 means <= 1.
        let consensus = view.candidates.first().is_some_and(|c| c.bm_rank <= 1 && c.dense_rank.is_some_and(|r| r <= 1));
        let strict_ok = resp.status == "ok";
        let satisfied = consensus
            && debug.idf_union_coverage >= 0.85
            && resp.status != "conflicting_evidence"
            && strict_ok
            && !resp.passages.is_empty();
        if satisfied {
            self.steps.push(ExecutionStep { tier: ExecutionTier::L2, outcome: "satisfied".to_string(), reason: "hybrid_consensus".to_string() });
            self.finish(ExecutionTier::L2, resp);
            false
        } else {
            let reason = if !consensus {
                "bm25_dense_disagreement".to_string()
            } else {
                escalate_reason(&resp, debug.idf_union_coverage, 0.85)
            };
            self.steps.push(ExecutionStep { tier: ExecutionTier::L2, outcome: "escalated".to_string(), reason });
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
            self.steps.push(ExecutionStep { tier: ExecutionTier::L3, outcome: "satisfied".to_string(), reason: "no_candidates".to_string() });
            self.finish(ExecutionTier::L3, resp);
            return false;
        };
        self.rerank_used = crate::rerank::available();
        let mut memo = std::mem::take(&mut self.rerank_memo);
        let (resp, debug) = evaluate_inner(view, &self.query, "", &self.cfg, &self.as_of, false, Some(&mut memo));
        self.rerank_memo = memo;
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

        if capped {
            self.steps.push(cap_step(ExecutionTier::L3));
            self.finish(ExecutionTier::L3, resp);
            return false;
        }
        // L4 escalation criteria (spec 2.4).
        let plan = plan::plan_query_with_embedding(&self.query, self.top_k, self.qvec.as_deref());
        let multipart = crate::search::multipart::detect(&self.query);
        let uncovered_clause = multipart.as_ref().is_some_and(|mp| {
            mp.clauses.iter().any(|clause| {
                !clause.is_empty() && clause.iter().all(|t| {
                    !self.l3_top.iter().any(|(_, text)| {
                        let stemmed = crate::search::stemmed_tokens(text);
                        stemmed.iter().any(|tok| tok == t)
                    })
                })
            })
        });
        let distinct_revs: std::collections::HashSet<&str> = resp.passages.iter().map(|p| p.revision.as_str()).collect();
        let cross_session_gap = self.top_k > 3
            && (debug.idf_union_coverage < 0.75
                || (plan.intent == QueryIntent::ListOrCount && distinct_revs.len() < 2));
        let escalate = plan.intent == QueryIntent::MultiHop || uncovered_clause || cross_session_gap;
        if escalate {
            let reason = if plan.intent == QueryIntent::MultiHop {
                "intent_requires_escalation"
            } else if uncovered_clause {
                "uncovered_multipart_clause"
            } else {
                "low_coverage"
            };
            self.steps.push(ExecutionStep { tier: ExecutionTier::L3, outcome: "escalated".to_string(), reason: reason.to_string() });
            self.tier = ExecutionTier::L4;
            self.need = AdaptiveNeed::BridgeL4;
            false
        } else {
            self.steps.push(ExecutionStep { tier: ExecutionTier::L3, outcome: "satisfied".to_string(), reason: "reranked_sufficient".to_string() });
            self.finish(ExecutionTier::L3, resp);
            false
        }
    }

    fn eval_tier4(&mut self) {
        let Some(view) = self.hybrid_view.as_ref() else {
            let resp = insufficient(&self.query, &self.as_of);
            self.steps.push(ExecutionStep { tier: ExecutionTier::L4, outcome: "satisfied".to_string(), reason: "no_candidates".to_string() });
            self.finish(ExecutionTier::L4, resp);
            return;
        };
        let mut memo = std::mem::take(&mut self.rerank_memo);
        let (resp, _debug) = evaluate_inner(view, &self.query, "", &self.cfg, &self.as_of, false, Some(&mut memo));
        self.rerank_memo = memo;
        self.l4_passages_selected = resp
            .passages
            .iter()
            .filter(|p| self.l4_bridge_ids.iter().any(|b| b == &p.passage_id))
            .count();
        self.steps.push(ExecutionStep { tier: ExecutionTier::L4, outcome: "satisfied".to_string(), reason: "multihop_expanded".to_string() });
        self.finish(ExecutionTier::L4, resp);
    }

    /// Shared empty-pool escalation: record the miss and advance, or finish
    /// at the cap with honest insufficient context.
    fn zero_candidates(&mut self, tier: ExecutionTier, capped: bool, next_need: AdaptiveNeed, next_tier: ExecutionTier) -> bool {
        if capped {
            self.steps.push(cap_step(tier));
            self.finish(tier, insufficient(&self.query, &self.as_of));
        } else {
            self.steps.push(ExecutionStep { tier, outcome: "escalated".to_string(), reason: "no_candidates".to_string() });
            self.tier = next_tier;
            self.need = next_need;
        }
        false
    }

    // ------------------------------------------------------------------
    // L4 bridging — deterministic, bounded, strictly caller-eligible.
    // ------------------------------------------------------------------

    /// Bridge A (structured entity/fact/edge graph) + Bridge B (uncovered-
    /// facet salient-entity cross-session), priority ordered, deduplicated
    /// against the already-pooled passages, capped at 12 distinct ids.
    fn bridge_passages(&self, store: &Store, projects: &[String], as_of: &str, query_scope: &str) -> Result<Vec<String>, StoreError> {
        let eligible = eligible_revisions(store, projects, as_of, query_scope)?;
        let terms = query_terms(&self.query);
        let top3_ids: Vec<String> = self.l3_top.iter().map(|(pid, _)| pid.clone()).collect();
        let top3_revs: std::collections::HashSet<String> = self
            .hybrid_view
            .as_ref()
            .map(|v| {
                v.candidates
                    .iter()
                    .filter(|c| top3_ids.iter().any(|t| t == &c.passage_id))
                    .map(|c| c.revision.clone())
                    .collect()
            })
            .unwrap_or_default();
        // Uncovered query terms: absent from every top-3 L3 passage.
        let mut uncovered: Vec<String> = Vec::new();
        {
            let top3_tokens: std::collections::HashSet<String> = self
                .l3_top
                .iter()
                .flat_map(|(_, text)| crate::search::stemmed_tokens(text))
                .collect();
            for t in &terms {
                if !top3_tokens.contains(t) && !uncovered.contains(t) {
                    uncovered.push(t.clone());
                }
            }
        }

        // ---- Bridge A: structured entity/fact/edge expansion ----
        let mut seeds = resolve_query_entities(store, &self.query, projects, 8)?;
        // Entities referenced by facts grounded in the top-3 L3 passages —
        // both BM25 and dense/reranked top-3 (the final selected set already
        // reflects the cross-encoder).
        if !top3_ids.is_empty() {
            let grounded = entities_of_facts_grounded_in(store, &top3_ids, projects, as_of)?;
            for e in grounded {
                if seeds.len() >= 8 {
                    break;
                }
                if !seeds.contains(&e) {
                    seeds.push(e);
                }
            }
        }
        // Priority-tagged bridge candidates: (passage_id, priority, tiebreak id)
        let mut tagged: Vec<(String, i64)> = Vec::new();
        if !seeds.is_empty() {
            let facts = expand_one_hop_facts(store, &seeds, projects, as_of, 32)?;
            let mut fact_ids: Vec<String> = facts.iter().map(|f| f.fact_id.clone()).collect();
            // One hop across fact_edges touching those facts (depends_on and
            // friends), endpoints re-validated against the same visibility rules.
            let edge_facts = expand_edge_endpoints(store, &fact_ids, projects, as_of, 32)?;
            for f in edge_facts {
                if !fact_ids.contains(&f.fact_id) {
                    fact_ids.push(f.fact_id.clone());
                }
            }
            let mut all_facts = facts;
            for fid in fact_ids.clone() {
                if !all_facts.iter().any(|f| f.fact_id == fid) {
                    if let Some(row) = load_fact_if_visible(store, &fid, projects, as_of)? {
                        all_facts.push(row);
                    }
                }
            }
            let seed_set: std::collections::HashSet<&str> = seeds.iter().map(String::as_str).collect();
            let top3_set: std::collections::HashSet<&str> = top3_ids.iter().map(String::as_str).collect();
            for fact in &all_facts {
                let pids = support_passages_of(store, &fact.fact_id)?;
                for pid in pids {
                    if top3_set.contains(pid.as_str()) || tagged.iter().any(|(p, _)| p == &pid) {
                        continue;
                    }
                    let mut prio = 0i64;
                    let connects_two = seed_set.contains(fact.subject_entity_id.as_str())
                        && fact.object_entity_id.as_deref().is_some_and(|o| seed_set.contains(o) && o != fact.subject_entity_id);
                    if connects_two {
                        prio += 2;
                    }
                    let object_lower = fact.object_text.to_ascii_lowercase();
                    if uncovered.iter().any(|t| object_lower.contains(t.as_str())) {
                        prio += 1;
                    }
                    tagged.push((pid, prio));
                }
            }
        }

        // ---- Bridge B: uncovered-facet salient-entity cross-session ----
        let mut entity_terms: Vec<String> = Vec::new();
        {
            let query_tokens: std::collections::HashSet<String> = terms.iter().cloned().collect();
            for (_, text) in &self.l3_top {
                for ent in salient_entities(text, &query_tokens) {
                    if entity_terms.len() >= 6 {
                        break;
                    }
                    if !entity_terms.contains(&ent) {
                        entity_terms.push(ent);
                    }
                }
            }
        }
        if !entity_terms.is_empty() && !uncovered.is_empty() {
            let entq = entity_terms.iter().map(|t| format!("\"{}\"", t.replace('"', ""))).collect::<Vec<_>>().join(" OR ");
            let unq = uncovered.iter().map(|t| format!("\"{}\"", t.replace('"', ""))).collect::<Vec<_>>().join(" OR ");
            let q = format!("({entq}) AND ({unq})");
            if let Ok(mut stmt) = store.conn.prepare(
                "SELECT f.passage_id, bm25(passages_fts) AS score, p.revision FROM passages_fts f
                 JOIN passages p ON p.id = f.passage_id
                 WHERE passages_fts MATCH ?1
                 ORDER BY score ASC, f.passage_id ASC
                 LIMIT 40",
            ) {
                if let Ok(rows) = stmt.query_map(rusqlite::params![q], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?, row.get::<_, String>(2)?))
                }) {
                    let mut cross: Vec<String> = Vec::new();
                    let mut same: Vec<String> = Vec::new();
                    for row in rows.flatten() {
                        if !eligible.contains_key(&row.2) {
                            continue;
                        }
                        if top3_revs.contains(&row.2) {
                            same.push(row.0);
                        } else {
                            cross.push(row.0);
                        }
                    }
                    // Cross-session bridges outrank same-session reinforcement.
                    for pid in cross.into_iter().chain(same) {
                        if !tagged.iter().any(|(p, _)| p == &pid) {
                            tagged.push((pid, 0));
                        }
                    }
                }
            }
        }
        // Multi-entity overlap via passage_entities (shared >= 2, different revision).
        if !entity_terms.is_empty() {
            let marks = entity_terms.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT pe.passage_id, COUNT(DISTINCT pe.entity) AS shared, p.revision FROM passage_entities pe
                 JOIN passages p ON p.id = pe.passage_id
                 WHERE pe.entity IN ({marks}) GROUP BY pe.passage_id
                 HAVING shared >= 2 ORDER BY shared DESC, pe.passage_id ASC LIMIT 40"
            );
            if let Ok(mut stmt) = store.conn.prepare(&sql) {
                let params: Vec<&dyn rusqlite::types::ToSql> = entity_terms.iter().map(|e| e as &dyn rusqlite::types::ToSql).collect();
                if let Ok(rows) = stmt.query_map(params.as_slice(), |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(2)?))
                }) {
                    for row in rows.flatten() {
                        if !eligible.contains_key(&row.1) || top3_revs.contains(&row.1) {
                            continue;
                        }
                        if !tagged.iter().any(|(p, _)| p == &row.0) {
                            tagged.push((row.0, 0));
                        }
                    }
                }
            }
        }

        // Priority order, stable by id; drop anything already in the pool.
        tagged.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let in_pool: std::collections::HashSet<String> = self
            .hybrid_view
            .as_ref()
            .map(|v| v.candidates.iter().map(|c| c.passage_id.clone()).collect())
            .unwrap_or_default();
        let mut out: Vec<String> = Vec::new();
        for (pid, _) in tagged {
            if out.len() >= 12 {
                break;
            }
            if in_pool.contains(&pid) || out.contains(&pid) {
                continue;
            }
            // Strict final eligibility: the passage's revision must be visible
            // to this caller at this as_of — zero revoked/superseded/foreign/
            // future evidence can ever bridge.
            let rev_ok = store
                .conn
                .query_row(
                    "SELECT revision FROM passages WHERE id = ?1",
                    rusqlite::params![pid],
                    |row| row.get::<_, String>(0),
                )
                .map(|rev| eligible.contains_key(&rev))
                .unwrap_or(false);
            if rev_ok {
                out.push(pid);
            }
        }
        Ok(out)
    }
}

// ----------------------------------------------------------------------
// Verdict helpers
// ----------------------------------------------------------------------

enum Verdict {
    Satisfied(String),
    Escalate(String),
}

fn l0_verdict(view: &CorpusView, resp: &SearchResponse, debug: &SearchDebug, cfg: &RetrievalConfig) -> Verdict {
    // Acceptance is never weakened at any tier: a conflicting or abstaining
    // decision ALWAYS escalates — even in soft mode, where passages ride
    // along with the abstention — so dense recall, reranking and QA get
    // their chance to rescue or confirm. Early exits are pure accelerators
    // over a strictly-ok acceptance.
    if resp.status == "conflicting_evidence" {
        return Verdict::Escalate("conflict_detected".to_string());
    }
    if resp.status != "ok" {
        return Verdict::Escalate("strict_abstention_escalate".to_string());
    }
    if debug.top_coverage < 0.85 || debug.idf_union_coverage < 0.90 {
        return Verdict::Escalate("low_coverage".to_string());
    }
    // Unambiguous BM25 dominance — FTS5 bm25 scores are negative, more
    // negative = stronger. The relative margin is expressed as division:
    // rank-1 dominates when it is at least 1/0.70 (~1.43x) stronger than
    // rank-2, i.e. score_1 <= score_2 / 0.70. (Multiplying by 0.70 instead
    // would weaken the reference toward zero, making the check vacuously
    // true for every negative score pair.)
    let dominance = {
        let mut lexical: Vec<&CandidateRow> = view.candidates.iter().filter(|c| c.lexically_matched).collect();
        lexical.sort_by_key(|r| r.bm_rank);
        if lexical.len() <= 1 {
            true
        } else {
            lexical[0].score <= lexical[1].score / 0.70
        }
    };
    if !dominance {
        return Verdict::Escalate("ambiguous_margin".to_string());
    }
    let strict_ok = cfg.include_abstained_passages || resp.status == "ok";
    if !strict_ok {
        return Verdict::Escalate("strict_abstention_escalate".to_string());
    }
    Verdict::Satisfied("exact_lexical_consensus".to_string())
}

fn escalate_reason(resp: &SearchResponse, coverage: f64, floor: f64) -> String {
    if resp.status == "conflicting_evidence" {
        "conflict_detected".to_string()
    } else if coverage < floor {
        "low_coverage".to_string()
    } else if resp.status != "ok" {
        "strict_abstention_escalate".to_string()
    } else {
        "ambiguous_margin".to_string()
    }
}

// ----------------------------------------------------------------------
// SQL helpers — bounded, indexed, strictly caller-eligible.
// ----------------------------------------------------------------------

/// Resolve caller-visible entities matching the query: canonical-name token
/// containment or exact alias hit, caller projects only, bounded.
fn resolve_query_entities(store: &Store, query: &str, projects: &[String], cap: usize) -> Result<Vec<String>, StoreError> {
    let query_tokens: std::collections::HashSet<String> = query
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| t.len() >= 3)
        .map(str::to_string)
        .collect();
    if query_tokens.is_empty() {
        return Ok(Vec::new());
    }
    let marks = projects.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let sql = format!("SELECT entity_id, canonical_name FROM entities WHERE project IN ({marks}) ORDER BY entity_id LIMIT 2000");
    let mut stmt = store.conn.prepare(&sql)?;
    let params: Vec<&dyn rusqlite::types::ToSql> = projects.iter().map(|p| p as &dyn rusqlite::types::ToSql).collect();
    let rows = stmt.query_map(params.as_slice(), |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut matched: Vec<String> = Vec::new();
    for row in rows {
        let (eid, name) = row?;
        let name_tokens: std::collections::HashSet<String> = name
            .to_ascii_lowercase()
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .collect();
        // Strict matching: every canonical-name token must be present in the
        // query. Loose single-token overlap would resolve entities the
        // querier cannot name ("quartet" alone must not resolve "Harbor
        // Quartet") — exactly the indirection the L4 bridge exists for.
        if !name_tokens.is_empty()
            && name_tokens.iter().all(|t| query_tokens.contains(t))
            && !matched.contains(&eid)
        {
            matched.push(eid);
        }
        if matched.len() >= cap {
            break;
        }
    }
    // Alias expansion: exact alias_norm hits in caller projects.
    if matched.len() < cap {
        let asql = format!("SELECT entity_id, alias_norm FROM entity_aliases WHERE project IN ({marks}) ORDER BY entity_id LIMIT 4000");
        let mut astmt = store.conn.prepare(&asql)?;
        let arows = astmt.query_map(params.as_slice(), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in arows {
            let (eid, alias) = row?;
            if query_tokens.contains(&alias) && !matched.contains(&eid) {
                matched.push(eid);
            }
            if matched.len() >= cap {
                break;
            }
        }
    }
    Ok(matched)
}

pub(crate) struct BridgeFact {
    fact_id: String,
    subject_entity_id: String,
    object_entity_id: Option<String>,
    object_text: String,
}

fn fact_visible_clause() -> &'static str {
    "f.project IN ({projects}) AND f.valid_from_epoch <= ? AND f.status IN ('active','conflicted')
     AND f.fact_id NOT IN (SELECT fact_id FROM fact_retractions)"
}

fn map_bridge_fact(row: &rusqlite::Row<'_>) -> rusqlite::Result<BridgeFact> {
    Ok(BridgeFact {
        fact_id: row.get(0)?,
        subject_entity_id: row.get(1)?,
        object_entity_id: row.get(2)?,
        object_text: row.get(3)?,
    })
}

/// Caller-eligible grounded support passages for facts touching the seed
/// entities. Bounded scan over indexed subject/object columns.
fn fact_grounded_passages(
    store: &Store,
    seeds: &[String],
    projects: &[String],
    as_of: &str,
    eligible: &std::collections::HashMap<String, crate::store::RevisionMeta>,
    cap: usize,
) -> Result<Vec<String>, StoreError> {
    if seeds.is_empty() {
        return Ok(Vec::new());
    }
    let as_of_epoch = crate::facts::unix_seconds_from_iso(as_of).unwrap_or(0);
    let smarks = seeds.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let pmarks = projects.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let vis = fact_visible_clause().replace("{projects}", &pmarks);
    let sql = format!(
        "SELECT DISTINCT fs.passage_id, p.revision FROM fact_supports fs
         JOIN facts f ON f.fact_id = fs.fact_id
         JOIN passages p ON p.id = fs.passage_id
         WHERE (f.subject_entity_id IN ({smarks}) OR f.object_entity_id IN ({smarks}))
           AND {vis}
         ORDER BY fs.passage_id LIMIT 40"
    );
    let mut stmt = store.conn.prepare(&sql)?;
    let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    for s in seeds {
        params.push(Box::new(s.clone()));
    }
    for s in seeds {
        params.push(Box::new(s.clone()));
    }
    for p in projects {
        params.push(Box::new(p.clone()));
    }
    params.push(Box::new(as_of_epoch));
    let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (pid, rev) = row?;
        if eligible.contains_key(&rev) && !out.contains(&pid) {
            out.push(pid);
        }
        if out.len() >= cap {
            break;
        }
    }
    Ok(out)
}

/// Entities referenced by facts grounded in the given passages — the seed
/// channel that lets L4 pivot from what L3 already found.
fn entities_of_facts_grounded_in(store: &Store, passage_ids: &[String], projects: &[String], as_of: &str) -> Result<Vec<String>, StoreError> {
    if passage_ids.is_empty() {
        return Ok(Vec::new());
    }
    let as_of_epoch = crate::facts::unix_seconds_from_iso(as_of).unwrap_or(0);
    let pidmarks = passage_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let pmarks = projects.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let vis = fact_visible_clause().replace("{projects}", &pmarks);
    let sql = format!(
        "SELECT DISTINCT f.subject_entity_id, f.object_entity_id FROM facts f
         JOIN fact_supports fs ON fs.fact_id = f.fact_id
         WHERE fs.passage_id IN ({pidmarks}) AND {vis}
         LIMIT 64"
    );
    let mut stmt = store.conn.prepare(&sql)?;
    let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    for p in passage_ids {
        params.push(Box::new(p.clone()));
    }
    for p in projects {
        params.push(Box::new(p.clone()));
    }
    params.push(Box::new(as_of_epoch));
    let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (s, o) = row?;
        if !out.contains(&s) {
            out.push(s);
        }
        if let Some(o) = o {
            if !out.contains(&o) {
                out.push(o);
            }
        }
    }
    Ok(out)
}

/// One hop across caller-visible facts touching the seed entities.
fn expand_one_hop_facts(store: &Store, seeds: &[String], projects: &[String], as_of: &str, cap: usize) -> Result<Vec<BridgeFact>, StoreError> {
    if seeds.is_empty() {
        return Ok(Vec::new());
    }
    let as_of_epoch = crate::facts::unix_seconds_from_iso(as_of).unwrap_or(0);
    let smarks = seeds.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let pmarks = projects.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let vis = fact_visible_clause().replace("{projects}", &pmarks);
    let sql = format!(
        "SELECT f.fact_id, f.subject_entity_id, f.object_entity_id, f.object_text FROM facts f
         WHERE (f.subject_entity_id IN ({smarks}) OR f.object_entity_id IN ({smarks}))
           AND {vis}
         ORDER BY f.fact_id LIMIT {cap}"
    );
    let mut stmt = store.conn.prepare(&sql)?;
    let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    for s in seeds {
        params.push(Box::new(s.clone()));
    }
    for s in seeds {
        params.push(Box::new(s.clone()));
    }
    for p in projects {
        params.push(Box::new(p.clone()));
    }
    params.push(Box::new(as_of_epoch));
    let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), map_bridge_fact)?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// One hop across fact_edges touching the given facts — the depends_on
/// chain channel. Endpoint ids only; visibility re-validated on load.
fn expand_edge_endpoints(store: &Store, fact_ids: &[String], projects: &[String], _as_of: &str, cap: usize) -> Result<Vec<BridgeFact>, StoreError> {
    if fact_ids.is_empty() {
        return Ok(Vec::new());
    }
    let fmarks = fact_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let pmarks = projects.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let sql = format!(
        "SELECT DISTINCT e.from_fact_id, e.to_fact_id FROM fact_edges e
         WHERE e.project IN ({pmarks}) AND (e.from_fact_id IN ({fmarks}) OR e.to_fact_id IN ({fmarks}))
         ORDER BY e.edge_id LIMIT {cap}"
    );
    let mut stmt = store.conn.prepare(&sql)?;
    let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    for p in projects {
        params.push(Box::new(p.clone()));
    }
    for f in fact_ids {
        params.push(Box::new(f.clone()));
    }
    for f in fact_ids {
        params.push(Box::new(f.clone()));
    }
    let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut endpoints: Vec<String> = Vec::new();
    for row in rows {
        let (a, b) = row?;
        for e in [a, b] {
            if !fact_ids.contains(&e) && !endpoints.contains(&e) {
                endpoints.push(e);
            }
        }
    }
    let mut out = Vec::new();
    for eid in endpoints {
        if let Some(f) = load_fact_if_visible(store, &eid, projects, _as_of)? {
            out.push(f);
        }
    }
    Ok(out)
}

fn load_fact_if_visible(store: &Store, fact_id: &str, projects: &[String], as_of: &str) -> Result<Option<BridgeFact>, StoreError> {
    let as_of_epoch = crate::facts::unix_seconds_from_iso(as_of).unwrap_or(0);
    let pmarks = projects.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let vis = fact_visible_clause().replace("{projects}", &pmarks);
    let sql = format!(
        "SELECT f.fact_id, f.subject_entity_id, f.object_entity_id, f.object_text FROM facts f
         WHERE f.fact_id = ? AND {vis} LIMIT 1"
    );
    let mut stmt = store.conn.prepare(&sql)?;
    let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = vec![Box::new(fact_id.to_string())];
    for p in projects {
        params.push(Box::new(p.clone()));
    }
    params.push(Box::new(as_of_epoch));
    let mut rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), map_bridge_fact)?;
    match rows.next() {
        Some(Ok(f)) => Ok(Some(f)),
        Some(Err(e)) => Err(e.into()),
        None => Ok(None),
    }
}

fn support_passages_of(store: &Store, fact_id: &str) -> Result<Vec<String>, StoreError> {
    let mut stmt = store.conn.prepare("SELECT passage_id FROM fact_supports WHERE fact_id = ?1 ORDER BY passage_id LIMIT 8")?;
    let rows = stmt.query_map(rusqlite::params![fact_id], |row| row.get::<_, String>(0))?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Hydrate arbitrary passage ids into candidate rows at fusion floor —
/// strictly filtered to eligible revisions by the caller beforehand, with
/// the exact `f.passage_id = p.id` identity guard and scan fallback of the
/// main hydration path.
fn append_candidates(store: &Store, view: &mut CorpusView, pids: Vec<String>) -> Result<(), StoreError> {
    let present: std::collections::HashSet<String> = view.candidates.iter().map(|c| c.passage_id.clone()).collect();
    let todo: Vec<String> = pids.into_iter().filter(|p| !present.contains(p)).collect();
    if todo.is_empty() {
        return Ok(());
    }
    let revs: Vec<String> = {
        let mut v = Vec::new();
        for pid in &todo {
            if let Ok(rev) = store.conn.query_row("SELECT revision FROM passages WHERE id = ?1", rusqlite::params![pid], |row| row.get::<_, String>(0)) {
                v.push(rev);
            }
        }
        v
    };
    let chain = crate::store::chain_ancestors_for(store, revs.iter().map(String::as_str))?;
    for pid in todo {
        if view.candidates.iter().any(|c| c.passage_id == pid) {
            continue;
        }
        let cols = "f.index_text, p.revision, p.section, p.text, r.article_id, s.title,
                        COALESCE(r.occurred_at,''), r.source_type, r.author,
                        COALESCE(r.scope,''), COALESCE(r.effective_from,''), COALESCE(r.effective_until,'')";
        type Row = (String, String, String, String, String, String, String, String, String, String, String, String);
        let read_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<Row> {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?, row.get(8)?, row.get(9)?, row.get(10)?, row.get(11)?))
        };
        let fast = format!(
            "SELECT {cols}
                 FROM passages p
                 JOIN revisions r ON p.revision = r.revision
                 JOIN sources s ON r.article_id = s.article_id
                 JOIN passage_fts_map m ON m.passage_id = p.id
                 JOIN passages_fts f ON f.rowid = m.fts_rowid
                 WHERE p.id = ?1 AND f.passage_id = p.id"
        );
        let row: Row = match store.conn.query_row(&fast, rusqlite::params![pid], read_row) {
            Ok(row) => row,
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                let fallback = format!(
                    "SELECT {cols}
                         FROM passages p
                         JOIN revisions r ON p.revision = r.revision
                         JOIN sources s ON r.article_id = s.article_id
                         JOIN passages_fts f ON f.passage_id = p.id
                         WHERE p.id = ?1"
                );
                match store.conn.query_row(&fallback, rusqlite::params![pid], read_row) {
                    Ok(row) => row,
                    Err(_) => continue,
                }
            }
            Err(_) => continue,
        };
        let (index_text, revision, section, text, article_id, title, occurred, stype, author, scope, eff_from, eff_until) = row;
        let ancestors = chain.get(&revision).cloned().unwrap_or_default();
        view.candidates.push(CandidateRow {
            passage_id: pid,
            score: 0.0,
            index_text,
            article_id,
            revision,
            section,
            text,
            title,
            dense_rank: None,
            occurred_at: occurred,
            source_type: stype,
            author,
            claim_key: String::new(),
            authority: 0,
            ancestors,
            lexically_matched: false,
            bm_rank: usize::MAX,
            scope,
            effective_from: eff_from,
            effective_until: eff_until,
        });
    }
    Ok(())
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
                    driver.set_query_embedding(qvec);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facts::edges::{upsert_fact_edge, FactEdgeSpec};
    use crate::facts::write::upsert_fact;
    use crate::facts::FactWriteSpec;
    use crate::facts::FactSupportInput;
    use crate::store::Store;
    use crate::types::ManifestEntry;
    use rusqlite::params;

    fn entry(revision: &str, article: &str, project: &str) -> ManifestEntry {
        ManifestEntry {
            article_id: article.into(), title: article.into(), pageid: 0, revision: revision.into(),
            revision_url: String::new(), publisher: "t".into(), url: String::new(), license: "CC0".into(),
            license_url: String::new(), permission: "t".into(), retrieved: String::new(),
            bytes: 0, sha256: String::new(), file: String::new(), family: String::new(),
            effective_from: None, effective_until: None, occurred_at: Some("2026-01-01".into()),
            author: "a".into(), source_type: "log".into(), project: project.into(),
            scope: String::new(), authority: 0, supersedes: None, supersede_mode: String::new(),
            claim_key: String::new(), audience: String::new(), supports: vec![],
        }
    }

    fn imp(store: &mut Store, revision: &str, article: &str, project: &str, text: &str) {
        let mut e = entry(revision, article, project);
        e.sha256 = crate::citation::sha256_hex(text.as_bytes());
        e.bytes = text.len() as u64;
        store.import_snapshot(&e, text.as_bytes()).expect("import");
    }

    fn test_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("adaptive.db")).unwrap();
        (dir, store)
    }

    fn projects() -> Vec<String> {
        vec!["alpha".to_string()]
    }

    fn passage_of(store: &Store, revision: &str) -> (String, String) {
        store.conn.query_row(
            "SELECT id, text FROM passages WHERE revision = ?1 ORDER BY seq LIMIT 1",
            params![revision],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        ).unwrap()
    }

    fn support(passage_id: &str, text: &str, needle: &str) -> FactSupportInput {
        let start = text.find(needle).expect("needle in passage");
        FactSupportInput {
            passage_id: passage_id.to_string(),
            span_start: start,
            span_end: start + needle.len(),
            span_digest: crate::facts::sha256_span_prefix(&text.as_bytes()[start..start + needle.len()]),
        }
    }

    /// Write a fact with explicit subject/object entities and a support
    /// span — the minimum M3.6-B/C graph state L1/L4 bridging consumes.
    #[allow(clippy::too_many_arguments)]
    fn write_fact(
        store: &mut Store,
        key: &str,
        project: &str,
        subject: &str,
        predicate: &str,
        object: &str,
        object_entity: Option<&str>,
        valid_from: &str,
        supports: Vec<FactSupportInput>,
    ) -> String {
        let spec = FactWriteSpec {
            idempotency_key: key.into(), project: project.into(), scope: String::new(),
            subject: subject.into(), subject_aliases: vec![], entity_kind: "person".into(),
            predicate: predicate.into(), object_text: object.into(),
            object_entity: object_entity.map(str::to_string), object_entity_aliases: vec![],
            slot_cardinality: "multi".into(), valid_from: Some(valid_from.into()),
            authority: 0, extractor_id: "test".into(), tags: Vec::new(), fact_semantics: String::new(),
            supports, support_groups: vec![],
        };
        upsert_fact(store, &spec).expect("upsert fact").fact_id
    }

    fn cfg_soft_wide() -> RetrievalConfig {
        RetrievalConfig { include_abstained_passages: true, ..RetrievalConfig::default() }
    }

    fn run(store: &Store, query: &str, top_k: usize, cfg: &RetrievalConfig, max_tier: ExecutionTier) -> (SearchResponse, ExecutionTrace) {
        search_adaptive(store, query, &projects(), "2026-06-01", top_k, "", cfg, max_tier).expect("adaptive search")
    }

    // ---------------------------------------------------------------
    // 1. Tier ladder: exact lexical fast path terminates at L0 with
    //    zero dense scan and zero reranking.
    // ---------------------------------------------------------------
    #[test]
    fn l0_exact_lexical_hit_terminates_at_l0() {
        let (_dir, mut store) = test_store();
        imp(&mut store, "r-node", "node", "alpha", "Ryan Dahl created Node.js in 2009. Node.js is a JavaScript runtime built on the V8 engine.");
        imp(&mut store, "r-deno", "deno", "alpha", "Deno is a modern runtime for JavaScript and TypeScript built in Rust.");
        imp(&mut store, "r-bun", "bun", "alpha", "Bun is a fast all-in-one JavaScript runtime with a bundler and test runner.");
        store.rebuild_index().expect("rebuild");
        let cfg = cfg_soft_wide();
        let (resp, trace) = run(&store, "Who created Node.js?", 3, &cfg, ExecutionTier::L4);
        assert_eq!(trace.tier_executed, ExecutionTier::L0, "dominant exact lexical hit must terminate at L0: {trace:?}");
        assert!(!trace.dense_used, "L0 pays zero dense scan");
        assert!(!trace.rerank_used, "L0 pays zero reranking");
        assert!(trace.steps.iter().any(|s| s.tier == ExecutionTier::L0 && s.outcome == "satisfied" && s.reason == "exact_lexical_consensus"), "steps: {:?}", trace.steps);
        assert!(resp.passages.iter().any(|p| p.text.contains("Ryan Dahl created Node.js")), "the cited passage is the exact hit: {:?}", resp.status);
        assert_eq!(resp.execution, None, "core never attaches the trace on its own — that is the server contract");
    }

    // ---------------------------------------------------------------
    // 1b. L1 entity-targeted hit: an entity-anchored query whose lexical
    //     match is too weak for L0 terminates at L1 with zero dense scan
    //     and zero reranking.
    // ---------------------------------------------------------------
    #[test]
    fn l1_entity_targeted_hit_terminates_at_l1() {
        let (_dir, mut store) = test_store();
        // Two near-equal-strength lexical competitors: either one alone
        // covers the query completely, but neither dominates the other by
        // the required margin — L0 cannot settle the ambiguity and must
        // escalate. The entity-anchored L1 tier evaluates the merged pool
        // and exits on acceptance strength, which its exit criteria allow.
        imp(&mut store, "r-paris", "parislog", "alpha", "Alice lives in Paris. She moved there in early spring.");
        imp(&mut store, "r-paris2", "parislog2", "alpha", "Alice lives in Paris. She moved there in late spring.");
        imp(&mut store, "r-node", "nodelog", "alpha", "Node.js is a JavaScript runtime built on the V8 engine.");
        store.rebuild_index().expect("rebuild");
        let (pa, ta) = passage_of(&store, "r-paris");
        write_fact(&mut store, "fact-lives", "alpha", "Alice", "lives_in", "Paris", Some("Paris"), "2025-01-01",
            vec![support(&pa, &ta, "Alice lives in Paris")]);
        store.rebuild_index().expect("rebuild");
        let cfg = cfg_soft_wide();
        let (resp, trace) = run(&store, "Where does Alice live?", 3, &cfg, ExecutionTier::L4);
        assert_eq!(trace.tier_executed, ExecutionTier::L1, "entity-anchored hit terminates at L1: {:?}", trace.steps);
        assert!(!trace.dense_used, "L1 pays zero dense scan");
        assert!(!trace.rerank_used, "L1 pays zero reranking");
        assert!(trace.steps.iter().any(|s| s.tier == ExecutionTier::L1 && s.outcome == "satisfied" && s.reason == "entity_temporal_direct_hit"), "steps: {:?}", trace.steps);
        assert!(resp.passages.iter().any(|p| p.text.contains("Alice lives in Paris")), "targeted passage returned: {:?}", resp.passages.iter().map(|p| &p.passage_id).collect::<Vec<_>>());
    }

    // ---------------------------------------------------------------
    // 2. max_tier caps strictly prevent escalation and report "capped".
    // ---------------------------------------------------------------
    #[test]
    fn max_tier_caps_the_ladder() {
        let (_dir, mut store) = test_store();
        imp(&mut store, "r-node", "node", "alpha", "Ryan Dahl created Node.js in 2009. Node.js is a JavaScript runtime built on the V8 engine.");
        imp(&mut store, "r-deno", "deno", "alpha", "Deno is a modern runtime for JavaScript and TypeScript built in Rust.");
        store.rebuild_index().expect("rebuild");
        let cfg = cfg_soft_wide();
        for cap in [ExecutionTier::L0, ExecutionTier::L1, ExecutionTier::L2, ExecutionTier::L3] {
            let (_resp, trace) = run(&store, "Who created Node.js?", 3, &cfg, cap);
            assert!(trace.tier_executed <= cap, "never exceed the cap: executed {:?} cap {cap:?}", trace.tier_executed);
            let final_step = trace.steps.last().expect("at least one step");
            assert!(
                final_step.outcome == "capped" && final_step.reason == "max_tier_reached" || final_step.outcome == "satisfied",
                "terminal step at cap {cap:?} is capped or satisfied: {final_step:?}"
            );
            if trace.tier_executed == cap && final_step.outcome == "capped" {
                assert_eq!(final_step.reason, "max_tier_reached");
            }
        }
    }

    // ---------------------------------------------------------------
    // 3. Strict abstention preservation: a false-premise query with a
    //    partial lexical match must never ship a false ok at L0/L1/L2.
    // ---------------------------------------------------------------
    #[test]
    fn false_premise_never_exits_early_with_false_ok() {
        let (_dir, mut store) = test_store();
        imp(&mut store, "r-node", "node", "alpha", "Ryan Dahl created Node.js in 2009. Node.js is a JavaScript runtime built on the V8 engine.");
        imp(&mut store, "r-deno", "deno", "alpha", "Deno is a modern runtime for JavaScript and TypeScript built in Rust.");
        store.rebuild_index().expect("rebuild");
        // Strict mode: acceptance is fully armed.
        let cfg = RetrievalConfig::default();
        let (resp, trace) = run(&store, "In what year did Brendan Eich create Node.js in 1995?", 3, &cfg, ExecutionTier::L4);
        assert_ne!(resp.status, "ok", "the false premise must never ship as ok (status={})", resp.status);
        // Under strict acceptance the early tiers must not have produced a
        // satisfied exit with ok — any satisfied step implies acceptance ok.
        for step in &trace.steps {
            if step.outcome == "satisfied" && matches!(step.tier, ExecutionTier::L0 | ExecutionTier::L1 | ExecutionTier::L2) {
                panic!("early tier {} satisfied a false premise: {step:?}", step.tier.as_str());
            }
        }
    }

    /// L2 hybrid consensus exit — driver-level mechanics over a synthetic
    /// view: the fused #1 sits in the top-2 of BOTH retrievers, coverage
    /// and acceptance clear, so the ladder exits at L2 having paid dense
    /// inference but zero cross-encoder inference.
    #[test]
    fn l2_hybrid_consensus_exits_with_dense_and_no_rerank() {
        let query = "Who created the runtime platform?";
        let cfg = cfg_soft_wide();
        let mut driver = AdaptiveDriver::new(query, "2026-06-01", 3, &cfg, ExecutionTier::L4);
        let row = |pid: &str, bm_rank: usize, dense_rank: Option<usize>, score: f64, text: &str| CandidateRow {
            passage_id: pid.into(), score, index_text: crate::search::stemmed_tokens(text).join(" "), article_id: "a".into(),
            revision: "r1".into(), section: String::new(), text: text.into(), title: "t".into(),
            dense_rank, occurred_at: String::new(), source_type: "log".into(), author: "t".into(),
            claim_key: String::new(), authority: 0, ancestors: std::collections::HashSet::new(),
            lexically_matched: bm_rank != usize::MAX, bm_rank, scope: String::new(),
            effective_from: String::new(), effective_until: String::new(),
        };
        let t1 = "Ryan Dahl created the runtime platform in 2009. The platform executes server side JavaScript at scale.";
        let t2 = "Deno is a modern execution engine for JavaScript and TypeScript built in Rust.";
        let candidates = vec![
            row("r1#p1", 0, Some(0), -8.0, t1),
            row("r1#p2", 1, Some(1), -5.0, t2),
        ];
        let mut df = std::collections::HashMap::new();
        for term in crate::search::query_terms(query) {
            df.insert(term, 1);
        }
        let view = CorpusView {
            candidates,
            sources: vec![("a".into(), "t".into())],
            df,
            npass: 2,
            plan: plan::plan_query_with_embedding(query, 3, None),
        };
        driver.hybrid_view = Some(view);
        driver.dense_used = true;
        driver.tier = ExecutionTier::L2;
        driver.need = AdaptiveNeed::HybridView;
        driver.evaluate_round();
        let (resp, trace) = driver.take_result().expect("l2 finishes");
        assert_eq!(trace.tier_executed, ExecutionTier::L2, "consensus exits at L2: {trace:?}");
        assert!(trace.dense_used, "hybrid consensus paid dense inference");
        assert!(!trace.rerank_used, "L2 skips the cross-encoder entirely");
        assert!(trace.steps.iter().any(|s| s.tier == ExecutionTier::L2 && s.outcome == "satisfied" && s.reason == "hybrid_consensus"), "steps: {:?}", trace.steps);
        assert!(resp.passages.iter().any(|p| p.text.contains("created the runtime platform")), "the answering passage is returned: {:?}", resp.passages.iter().map(|p| &p.passage_id).collect::<Vec<_>>());
    }

    /// Conflicting revisions never short-circuit into a false ok: the
    /// ladder escalates past every early tier and the terminal response
    /// surfaces conflicting_evidence exactly as the legacy path does.
    #[test]
    fn conflicting_revisions_surface_identically_to_legacy() {
        let (_dir, mut store) = test_store();
        // Two independent equal-authority positions on the same claim —
        // neither descends from the other, so the tie is a genuine conflict.
        let mut e1 = entry("r-blue", "banner-a", "alpha");
        e1.claim_key = "banner-color".into();
        let t1 = "The deployment banner is blue in the current release. The design team approved the palette in January.";
        e1.sha256 = crate::citation::sha256_hex(t1.as_bytes());
        e1.bytes = t1.len() as u64;
        store.import_snapshot(&e1, t1.as_bytes()).expect("import blue");
        let mut e2 = entry("r-green", "banner-b", "alpha");
        e2.claim_key = "banner-color".into();
        let t2 = "The deployment banner is green in the current release. The brand committee chose the new color in February.";
        e2.sha256 = crate::citation::sha256_hex(t2.as_bytes());
        e2.bytes = t2.len() as u64;
        store.import_snapshot(&e2, t2.as_bytes()).expect("import green");
        store.rebuild_index().expect("rebuild");

        let cfg = RetrievalConfig::default();
        let query = "What color is the deployment banner in the current release?";
        let (resp, trace) = run(&store, query, 3, &cfg, ExecutionTier::L4);
        assert_eq!(resp.status, "conflicting_evidence", "the tie must surface as conflict, never a winner: {resp:?}");
        assert_ne!(resp.status, "ok", "never a false ok");
        // The conflict was visible already at L0 — the step log must show
        // escalation rather than a satisfied early exit.
        for step in &trace.steps {
            if step.outcome == "satisfied" && matches!(step.tier, ExecutionTier::L0 | ExecutionTier::L1 | ExecutionTier::L2) {
                panic!("early tier {} satisfied through a conflict: {step:?}", step.tier.as_str());
            }
        }
        // Identical surfacing to the legacy non-adaptive read path.
        let legacy = crate::search::search_full(&store, query, &projects(), "2026-06-01", 3, "", &cfg).expect("legacy search");
        assert_eq!(legacy.status, resp.status, "adaptive and legacy surface the identical status");
    }

    // ---------------------------------------------------------------
    // 4. L4 multi-hop rescue — the motivating cat1 test: the structured
    //    entity/fact chain bridges Session 2 even though it never
    //    mentions Alice, and both sessions land in the final passages.
    // ---------------------------------------------------------------
    /// The cat1 chain corpus: two sessions + distractors + the won_award
    /// fact. The Alice→Harbor Quartet LINKING fact is deliberately not
    /// written here — every caller controls its placement exactly.
    fn seed_quartet_chain(store: &mut Store) -> (String, String) {
        imp(store, "r-s1", "session1", "alpha", "Alice plays cello with the Harbor Quartet. The ensemble rehearses every Thursday evening.");
        imp(store, "r-s2", "session2", "alpha", "The Harbor Quartet won the 2025 Pacific Chamber Prize in Portland. The jury praised their precision.");
        for i in 0..15 {
            imp(store, &format!("r-distract-{i}"), &format!("distract{i}"), "alpha",
                match i % 5 {
                    0 => "The city council approved a new cycling lane along the riverfront in March.",
                    1 => "A bakery on Fifth Street introduced a sourdough subscription service this spring.",
                    2 => "The botanical garden extended its orchid exhibition through the summer season.",
                    3 => "Local historians published a survey of railway architecture in the valley.",
                    _ => "The community pool opened registration for beginner swimming lessons in June.",
                });
        }
        store.rebuild_index().expect("rebuild");
        let (p1, _t1) = passage_of(store, "r-s1");
        let (p2, t2) = passage_of(store, "r-s2");
        write_fact(store, "fact-won", "alpha", "Harbor Quartet", "won_award", "Pacific Chamber Prize", Some("Pacific Chamber Prize"), "2025-01-01",
            vec![support(&p2, &t2, "The Harbor Quartet won the 2025 Pacific Chamber Prize")]);
        store.rebuild_index().expect("rebuild");
        (p1, p2)
    }

    /// Write the linking fact with explicit project/valid-time placement.
    fn write_link(store: &mut Store, key: &str, project: &str, valid_from: &str) -> String {
        let (p1, t1) = passage_of(store, "r-s1");
        let fid = write_fact(store, key, project, "Alice", "member_of", "Harbor Quartet", Some("Harbor Quartet"), valid_from,
            vec![support(&p1, &t1, "Alice plays cello with the Harbor Quartet")]);
        store.rebuild_index().expect("rebuild");
        fid
    }

    /// Tight recall config: candidate_limit 2 guarantees Session 2 (weak
    /// single-term lexical match) sits outside the L3 fusion pool, so the
    /// bridge genuinely rescues it instead of finding it already hydrated.
    fn cfg_chain() -> RetrievalConfig {
        // candidate_limit 1 with a matching expansion floor: wide-intent
        // expansion must not re-inflate the tiny fixture pool — the bridge
        // premise must genuinely sit outside the L3 pool for the rescue
        // tests to mean anything.
        RetrievalConfig { candidate_limit: 1, expanded_pool_floor: 1, ..cfg_soft_wide() }
    }

    #[test]
    fn l4_bridges_structured_entity_chain_across_sessions() {
        let (_dir, mut store) = test_store();
        let (p1, p2) = seed_quartet_chain(&mut store);
        write_link(&mut store, "fact-member", "alpha", "2025-01-01");
        let cfg = cfg_chain();
        let (resp, trace) = run(&store, "What award did Alice's quartet win?", 6, &cfg, ExecutionTier::L4);
        assert_eq!(trace.tier_executed, ExecutionTier::L4, "multi-hop lexical gap must reach L4: steps {:?}", trace.steps);
        assert!(trace.l4_candidates_found >= 1, "the bridge must discover candidates: {trace:?}");
        let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
        assert!(ids.contains(&p1.as_str()), "Session 1 (direct evidence) in final passages: {ids:?}");
        assert!(ids.contains(&p2.as_str()), "Session 2 (bridged evidence, never mentions Alice) in final passages: {ids:?}");
        assert!(trace.l4_passages_selected >= 1, "at least one bridge passage survived selection: {trace:?}");
        // Citations resolve for every returned passage.
        for p in &resp.passages {
            assert!(!p.citation.is_empty(), "every passage carries a citation");
        }
    }

    // ---------------------------------------------------------------
    // 5. fact_edges depends_on bridge: a query about Fact B pulls Fact
    //    A's supporting passage through the edge hop.
    // ---------------------------------------------------------------
    #[test]
    fn l4_depends_on_edge_pulls_premise_passage() {
        let (_dir, mut store) = test_store();
        // Fact A (the premise) is about Portland's music scene — zero lexical
        // overlap with the query, so no retriever can ever pool it. Only the
        // depends_on edge from Fact B can pull its supporting passage.
        imp(&mut store, "r-dep-a", "article-alpha", "alpha", "Portland cultivates a strong chamber music scene. Ensembles practice in halls near the river.");
        imp(&mut store, "r-dep-b", "article-beta", "alpha", "Because the quartet is local, Alice attends their rehearsals on Thursdays.");
        store.rebuild_index().expect("rebuild");
        let (pa, ta) = passage_of(&store, "r-dep-a");
        let (pb, tb) = passage_of(&store, "r-dep-b");
        let fact_a = write_fact(&mut store, "fact-premise", "alpha", "Portland", "cultivates", "chamber music scene", None, "2025-01-01",
            vec![support(&pa, &ta, "Portland cultivates a strong chamber music scene")]);
        let fact_b = write_fact(&mut store, "fact-dependent", "alpha", "Alice", "attends_rehearsals_of", "Harbor Quartet", Some("Harbor Quartet"), "2025-01-01",
            vec![support(&pb, &tb, "Alice attends their rehearsals on Thursdays")]);
        upsert_fact_edge(&mut store, &FactEdgeSpec {
            project: "alpha".into(), from_fact_id: fact_b.clone(), to_fact_id: fact_a.clone(),
            edge_type: "depends_on".into(), revision: String::new(),
        }).expect("edge");
        store.rebuild_index().expect("rebuild");
        let cfg = cfg_chain();
        let (resp, trace) = run(&store, "How do Alice's rehearsals compare with their premise?", 6, &cfg, ExecutionTier::L4);
        let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
        assert!(ids.contains(&pb.as_str()), "dependent passage present: {ids:?}");
        assert_eq!(trace.tier_executed, ExecutionTier::L4, "multihop intent reaches L4: {:?}", trace.steps);
        assert!(trace.l4_candidates_found >= 1, "the depends_on edge must discover the premise passage: {trace:?}");
        assert!(ids.contains(&pa.as_str()), "premise passage bridged into final passages: {ids:?}");
    }

    // ---------------------------------------------------------------
    // 6. Oracle-free ACL isolation: a linking fact in a foreign project
    //    (or retracted, or future-dated) must produce byte-identical
    //    results to a store where it does not exist at all.
    // ---------------------------------------------------------------
    fn chain_store(seed_link: Option<(&str, &str, &str)>, retract: bool) -> (tempfile::TempDir, Store) {
        let (dir, mut store) = test_store();
        let (_p1, _p2) = seed_quartet_chain(&mut store);
        if let Some((project, valid_from, key)) = seed_link {
            // A foreign-project link needs foreign-project grounding: write
            // the same Alice sentence into a beta revision (invisible to the
            // alpha caller) so the fact passes write-time grounding.
            if project != "alpha" {
                imp(&mut store, "r-s1-beta", "session1-beta", project, "Alice plays cello with the Harbor Quartet. The ensemble rehearses every Thursday evening.");
                store.rebuild_index().expect("rebuild");
                let (pb, tb) = passage_of(&store, "r-s1-beta");
                let fid = write_fact(&mut store, key, project, "Alice", "member_of", "Harbor Quartet", Some("Harbor Quartet"), valid_from,
                    vec![support(&pb, &tb, "Alice plays cello with the Harbor Quartet")]);
                store.rebuild_index().expect("rebuild");
                if retract {
                    store.conn.execute("INSERT OR REPLACE INTO fact_retractions (fact_id, project, retracted_at, actor, reason) VALUES (?1, ?, '2026-01-01T00:00:00Z', 'test', 'oracle test')", params![fid, project]).unwrap();
                }
                return (dir, store);
            }
            let fid = write_link(&mut store, key, project, valid_from);
            if retract {
                store.conn.execute("INSERT OR REPLACE INTO fact_retractions (fact_id, project, retracted_at, actor, reason) VALUES (?1, ?, '2026-01-01T00:00:00Z', 'test', 'oracle test')", params![fid, project]).unwrap();
            }
        }
        (dir, store)
    }

    fn trace_shape(resp: &SearchResponse, trace: &ExecutionTrace) -> String {
        // Existence-oracle shape: everything an attacker could observe about
        // the restricted fact — status, passage identity, and every L4
        // counter — must match the world where the fact never existed.
        let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
        format!("{}|{:?}|{}|{}|{}|{}", resp.status, ids, trace.l4_candidates_found, trace.l4_passages_selected, trace.tier_executed.as_str(), trace.steps.len())
    }

    #[test]
    fn foreign_project_link_is_oracle_free() {
        let cfg = cfg_chain();
        let (_d0, baseline) = chain_store(None, false);
        let (b_resp, b_trace) = search_adaptive(&baseline, "What award did Alice's quartet win?", &projects(), "2026-06-01", 6, "", &cfg, ExecutionTier::L4).unwrap();
        let baseline_shape = trace_shape(&b_resp, &b_trace);

        let (_d1, foreign) = chain_store(Some(("beta", "2025-01-01", "fact-member-beta")), false);
        let (f_resp, f_trace) = search_adaptive(&foreign, "What award did Alice's quartet win?", &projects(), "2026-06-01", 6, "", &cfg, ExecutionTier::L4).unwrap();
        assert_eq!(baseline_shape, trace_shape(&f_resp, &f_trace), "a foreign-project linking fact must be indistinguishable from absence");
    }

    #[test]
    fn retracted_link_is_oracle_free() {
        let cfg = cfg_chain();
        let (_d0, baseline) = chain_store(None, false);
        let (b_resp, b_trace) = search_adaptive(&baseline, "What award did Alice's quartet win?", &projects(), "2026-06-01", 6, "", &cfg, ExecutionTier::L4).unwrap();
        let baseline_shape = trace_shape(&b_resp, &b_trace);

        let (_d1, retracted) = chain_store(Some(("alpha", "2025-01-01", "fact-member-retr")), true);
        let (r_resp, r_trace) = search_adaptive(&retracted, "What award did Alice's quartet win?", &projects(), "2026-06-01", 6, "", &cfg, ExecutionTier::L4).unwrap();
        assert_eq!(baseline_shape, trace_shape(&r_resp, &r_trace), "a retracted linking fact must be indistinguishable from absence");
    }

    #[test]
    fn future_dated_link_is_oracle_free() {
        let cfg = cfg_chain();
        let (_d0, baseline) = chain_store(None, false);
        let (b_resp, b_trace) = search_adaptive(&baseline, "What award did Alice's quartet win?", &projects(), "2026-06-01", 6, "", &cfg, ExecutionTier::L4).unwrap();
        let baseline_shape = trace_shape(&b_resp, &b_trace);

        let (_d1, future) = chain_store(Some(("alpha", "2027-01-01", "fact-member-future")), false);
        let (f_resp, f_trace) = search_adaptive(&future, "What award did Alice's quartet win?", &projects(), "2026-06-01", 6, "", &cfg, ExecutionTier::L4).unwrap();
        assert_eq!(baseline_shape, trace_shape(&f_resp, &f_trace), "a future-dated linking fact must be indistinguishable from absence");
    }
}
