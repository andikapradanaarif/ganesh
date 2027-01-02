use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::accept::{self, AcceptanceTrace};
use crate::store::permitted;
use crate::types::SearchResponse;
use super::select_state::{SelectionPhase, SelectionState};
use super::*;

pub use super::select_date::*;

fn skip_qa_verifier(cfg: &RetrievalConfig) -> bool {
    // Opt-in soft wide reads still ship their selected passages whether QA
    // abstains or not, so verifier latency cannot change the response body.
    // Skipping it also leaves qa_margin absent/zero, caps confidence at
    // "uncertain", and disables the semantic coverage override. Strict and
    // top_k <= 3 reads keep the verifier exactly.
    cfg.include_abstained_passages && cfg.top_k > 3
}

pub(crate) fn evaluate(view: &CorpusView, query: &str, caller: &str, cfg: &RetrievalConfig, as_of: &str) -> (SearchResponse, SearchDebug) {
    evaluate_inner(view, query, caller, cfg, as_of, false, None, None)
}

/// Memoized cross-encoder state shared across adaptive tier rounds: exact
/// per-passage base logits plus the wide-cascade precise/backfill floor
/// envelope captured when the L3 cascade ran. The envelope lets a later
/// round place genuinely new passages (L4 bridges) on the same scale:
/// bridges that do not beat the precise head are clamped strictly below
/// the synthetic backfill tail so they can never evict direct candidates
/// the cascade itself would have floored.
#[derive(Default)]
pub(crate) struct RerankMemo {
    pub scores: HashMap<String, f32>,
    pub min_precise: Option<f32>,
    pub min_backfill: Option<f32>,
    /// Strictly observational cascade certificate: the precise window the
    /// wide cascade actually floored rows under in an earlier round, copied
    /// verbatim from the scoring call's execution metadata. Never consulted
    /// for ranking or clamping — `min_precise`/`min_backfill` carry that.
    pub wide_precise_window: Option<usize>,
}

/// Truth-verified provenance of one admitted structured L4 bridge: the
/// primary query seed entity its chain descends from, the chain depth, and
/// the discovery priority — the exact inputs entity-balanced selection
/// orders on.
#[derive(Debug, Clone)]
pub(crate) struct StructuredBridgeMeta {
    pub seed_entity_id: String,
    pub hop_depth: u8,
    pub priority: i64,
    /// One branch of an unresolved contradiction — both branches of a
    /// conflict must surface together or neither does.
    pub conflicted: bool,
    /// Depth-1 passage supporting the seed's ACTIVE chain-root link — the
    /// hop-1 fact whose object entity genuinely led to depth >= 2 chain
    /// evidence. Direct-grounding preservation prefers these over arbitrary
    /// hop-1 hub noise.
    pub chain_root: bool,
    /// True when this passage was genuinely admitted by L4 bridge discovery;
    /// false when merged purely as top-3-resident chain provenance (M1).
    /// Greedy dedup exemption applies only when L4 actually brought in at
    /// least one passage of the pair — pairs already resident together in
    /// `l3_top[..3]` keep legacy L3 greedy ordering bit-identical.
    pub admitted: bool,
    /// Canonical claim signatures (`subject_entity_id|predicate|object`) of
    /// the supporting fact(s), distinguishing duplicate evidence of the same
    /// claim from distinct claims sharing seed/depth/non-conflicted metadata.
    pub claim_signatures: BTreeSet<String>,
    /// Authoritative truth-layer conflict-group memberships (`slot:...` or
    /// `edge:...` -> conflicted `branch_id` / `fact_id` values emitted here).
    pub conflict_groups: BTreeMap<String, BTreeSet<String>>,
}

/// L4-only structured bridge context: passage-keyed provenance of every
/// admitted truth-verified query-seed bridge plus the normalized mention
/// surfaces of the primary seed entities. Constructed by the adaptive
/// driver exclusively for the L4 re-evaluation — `None` on legacy search
/// and L0-L3, so every mechanic keyed on it is inert outside L4 multi-hop.
#[derive(Debug, Default)]
pub(crate) struct StructuredBridgeContext {
    pub bridges: HashMap<String, StructuredBridgeMeta>,
    /// Unresolved conflict group id (`slot:...` or `edge:...`) -> ALL distinct
    /// resolved branch IDs (`fact_id`) in that truth-layer conflict group.
    pub conflict_group_branches: HashMap<String, BTreeSet<String>>,
    /// seed entity id -> normalized mention surfaces of that entity in the
    /// query (for direct hop-1 grounding preservation).
    pub seed_mentions: Vec<(String, Vec<String>)>,
    /// Whether the query router classified this read MultiHop.
    pub multihop_intent: bool,
}

/// Multi-alias mention matching (M4): TRUE when every stemmed token of AT
/// LEAST ONE alias surface appears in the passage tokens. Entity resolution
/// can surface several alias forms of one canonical entity ("nadi korhonen",
/// "nadia korhonen"); requiring the union of every alias's tokens — the
/// flattened-all semantics — means NO passage ever matches unless it
/// mentions every spelling at once, silently stripping direct grounding and
/// chain-evidence membership for exactly the entities aliasing was meant to
/// rescue.
fn matches_any_mention(mentions: &[String], tokens: &[String]) -> bool {
    mentions.iter().any(|surface| {
        let toks: Vec<&str> = surface.split_whitespace().collect();
        !toks.is_empty() && toks.iter().all(|mt| tokens.iter().any(|tok| tok == mt))
    })
}

struct PreparedCandidates {
    terms: Vec<String>,
    candidate_texts: Vec<(String, Vec<String>, String)>,
    eligible: Vec<usize>,
    term_weights: HashMap<String, f64>,
    promoted: Option<usize>,
    date_scores: Vec<f64>,
}

impl PreparedCandidates {
    fn weight_of(&self, term: &str) -> f64 {
        self.term_weights.get(term).copied().unwrap_or(1.0)
    }
}

struct CoverageMetrics {
    chain_evidence_set: Option<HashSet<String>>,
    coverage_texts: Vec<(String, Vec<String>)>,
    union_coverage: f64,
    top_coverage: f64,
}

struct EvalContext<'a> {
    view: &'a CorpusView,
    query: &'a str,
    cfg: &'a RetrievalConfig,
    as_of: &'a str,
    structured: Option<&'a StructuredBridgeContext>,
}

fn empty_response(query: &str, as_of: &str, status: &str) -> SearchResponse {
    SearchResponse {
        status: status.to_string(),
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

fn new_debug(view: &CorpusView, terms: &[String]) -> SearchDebug {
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
        intent: view.plan.intent,
        intent_weights: view.plan.intent_weights,
        funnel: view.funnel.clone(),
    }
}

fn term_present(term: &str, tokens: &[String]) -> bool {
    tokens.iter().any(|h| h == term)
}

/// Graded date-aware promotion scores for eligible candidates.
fn compute_date_scores(
    view: &CorpusView,
    query: &str,
    terms: &[String],
    mentioned_subjects: &BTreeSet<String>,
    eligible: &[usize],
    term_weights: &HashMap<String, f64>,
) -> (Option<usize>, Vec<f64>) {
    let mut date_scores = vec![0.0; view.candidates.len()];
    let Some(prec) = date_activation(query) else {
        return (None, date_scores);
    };
    let mut subject_vocab: BTreeSet<String> = BTreeSet::new();
    let mut all_title_tokens: BTreeSet<String> = BTreeSet::new();
    for (article_id, title) in &view.sources {
        for tok in title.to_lowercase().split(|c: char| !c.is_ascii_alphanumeric()) {
            if !tok.is_empty() {
                all_title_tokens.insert(tok.to_string());
            }
        }
        if mentioned_subjects.contains(article_id) {
            for t in title_subject_terms(title) {
                subject_vocab.insert(t);
            }
        }
    }
    let event_terms: Vec<String> = terms.iter().filter(|t| !subject_vocab.contains(*t)).cloned().collect();
    let subject_tokens: Vec<String> = query
        .to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty() && all_title_tokens.contains(*w))
        .map(|w| w.to_string())
        .collect();
    let weight_of = |t: &str| term_weights.get(t).copied().unwrap_or(1.0);
    for (idx, cand) in view.candidates.iter().enumerate() {
        date_scores[idx] = passage_date_score(&cand.text, prec, &event_terms, &subject_tokens, &weight_of);
    }
    let mut best: Option<(usize, f64)> = None;
    for &i in eligible {
        let sc = date_scores[i];
        if sc > 0.0 && best.map(|(_, b)| sc > b).unwrap_or(true) {
            best = Some((i, sc));
        }
    }
    (best.map(|(i, _)| i), date_scores)
}

/// Stage 1: candidate tokenization, subject-restriction filter, IDF weights,
/// and graded date-aware promotion scores.
fn prepare_candidates(view: &CorpusView, query: &str, terms: Vec<String>, debug: &mut SearchDebug) -> PreparedCandidates {
    debug.candidates = view.candidates.iter().map(|c| (c.passage_id.clone(), c.score)).collect();
    let candidate_texts: Vec<(String, Vec<String>, String)> = view
        .candidates
        .iter()
        .map(|cand| {
            (
                cand.passage_id.clone(),
                cand.index_text.split_whitespace().map(String::from).collect(),
                cand.article_id.clone(),
            )
        })
        .collect();

    // Source titles define the subject vocabulary known to the service. If the
    // query mentions exactly one subject, selection is restricted to passages
    // from that subject when any are present. Queries naming zero or multiple
    // subjects remain unrestricted, preserving legitimate comparisons.
    let mut mentioned_subjects = BTreeSet::new();
    for (article_id, title) in &view.sources {
        let subject_terms = title_subject_terms(title);
        if terms.iter().any(|t| subject_terms.contains(t)) {
            mentioned_subjects.insert(article_id.clone());
        }
    }
    let restricted_article = (mentioned_subjects.len() == 1).then(|| mentioned_subjects.iter().next().cloned()).flatten();
    let eligible: Vec<usize> = match &restricted_article {
        Some(article) if candidate_texts.iter().any(|(_, _, a)| a == article) => {
            (0..candidate_texts.len()).filter(|&idx| candidate_texts[idx].2 == *article).collect()
        }
        _ => (0..candidate_texts.len()).collect(),
    };
    if let Some(f) = debug.funnel.as_mut() {
        f.pool_ids = view.candidates.iter().map(|c| c.passage_id.clone()).collect();
        f.subject_filtered_ids = eligible.iter().map(|&idx| view.candidates[idx].passage_id.clone()).collect();
    }

    let mut term_weights = HashMap::new();
    for t in &terms {
        let d = view.df.get(t).copied().unwrap_or(0) as f64;
        term_weights.insert(t.clone(), ((view.npass as f64 + 1.0) / (d + 0.5)).ln() + 1.0);
    }
    let (promoted, date_scores) = compute_date_scores(view, query, &terms, &mentioned_subjects, &eligible, &term_weights);
    PreparedCandidates { terms, candidate_texts, eligible, term_weights, promoted, date_scores }
}

fn compute_recency_bonuses(view: &CorpusView, contexts: &[(usize, String)], active: bool) -> HashMap<usize, f32> {
    let mut recency_bonus = HashMap::new();
    if !active {
        return recency_bonus;
    }
    let mut min_epoch = i64::MAX;
    let mut max_epoch = i64::MIN;
    let mut epochs = HashMap::new();
    for &(i, _) in contexts {
        if let Some(epoch) = crate::facts::unix_seconds_from_iso(&view.candidates[i].occurred_at) {
            epochs.insert(i, epoch);
            min_epoch = min_epoch.min(epoch);
            max_epoch = max_epoch.max(epoch);
        }
    }
    if max_epoch > min_epoch {
        let width = (max_epoch - min_epoch) as f32;
        let amplitude = 0.6 * view.plan.intent_weights.current_state.clamp(0.0, 1.0);
        for (i, epoch) in epochs {
            recency_bonus.insert(i, amplitude * ((epoch - min_epoch) as f32 / width));
        }
    }
    recency_bonus
}

fn capture_cascade_envelope(memo: &mut RerankMemo, scores: &[f32], precise_n: usize) {
    let min_p = scores[..precise_n].iter().copied().fold(f32::INFINITY, f32::min);
    let min_b = scores[precise_n..].iter().copied().fold(f32::INFINITY, f32::min);
    if min_p.is_finite() && min_b.is_finite() && memo.min_precise.is_none() {
        memo.min_precise = Some(min_p);
        memo.min_backfill = Some(min_b);
    }
}

fn apply_clamp_and_memo(
    ectx: &EvalContext<'_>,
    contexts: &[(usize, String)],
    missing: &[usize],
    inferred: &[f32],
    clamp_envelope: Option<(f32, f32)>,
    base_scores: &mut [Option<f32>],
    mut rerank_memo: Option<&mut RerankMemo>,
) {
    for (seq, (min_pos, s)) in missing.iter().zip(inferred.iter()).enumerate() {
        // Synthetic-backfill inversion guard: genuinely new weak bridges are
        // clamped strictly below the backfill tail. Truth-verified structured
        // query-seed bridges are exempt so noisy logits never starve them.
        let mut v = *s;
        if let Some((min_p, min_b)) = clamp_envelope {
            let pid = &ectx.view.candidates[contexts[*min_pos].0].passage_id;
            let is_structured = ectx.structured.is_some_and(|ctx| ctx.bridges.contains_key(pid));
            if v < min_p && !is_structured {
                v = min_b - 0.01 - (seq + 1) as f32 * 1e-4;
            }
        }
        base_scores[*min_pos] = Some(v);
        if let Some(m) = rerank_memo.as_deref_mut() {
            m.scores.insert(ectx.view.candidates[contexts[*min_pos].0].passage_id.clone(), v);
        }
    }
}

/// Stage 2: memoized cross-encoder scoring with temporal/recency bonuses,
/// wide-cascade clamp envelope capture, and deterministic ordering.
fn rerank_candidates(
    ectx: &EvalContext<'_>,
    eligible: &[usize],
    skip_rerank: bool,
    mut rerank_memo: Option<&mut RerankMemo>,
    debug: &mut SearchDebug,
) -> Option<Vec<usize>> {
    if !crate::rerank::available() || skip_rerank {
        return None;
    }
    let contexts: Vec<(usize, String)> = eligible
        .iter()
        .map(|&i| {
            let c = &ectx.view.candidates[i];
            let ctx = rendered_context_text(&c.occurred_at, &c.source_type, &c.author, &c.title, &c.section, &c.text);
            (i, ctx)
        })
        .collect();
    let passages: Vec<String> = contexts.iter().map(|(_, c)| c.clone()).collect();
    let temporal_window = crate::temporal::parse_temporal_query_as_of(ectx.query, ectx.as_of);
    let temporal_boost: f32 = mem_brand::env_var("TEMPORAL_BOOST").ok().and_then(|v| v.parse().ok()).unwrap_or(1.5);
    let current_weight = ectx.view.plan.intent_weights.current_state;
    let recency_active = ectx.cfg.top_k > 3
        && temporal_window.is_none()
        && current_weight > 0.0
        && (ectx.view.plan.intent == crate::search::plan::QueryIntent::CurrentState || current_weight >= 0.45);
    let recency_bonus = compute_recency_bonuses(ectx.view, &contexts, recency_active);

    let memoized = rerank_memo.is_some();
    let mut base_scores: Vec<Option<f32>> = Vec::with_capacity(contexts.len());
    let mut missing: Vec<usize> = Vec::new();
    for (pos, (i, _)) in contexts.iter().enumerate() {
        let pid = &ectx.view.candidates[*i].passage_id;
        let hit = rerank_memo.as_deref().and_then(|m| m.scores.get(pid).copied());
        if hit.is_none() {
            missing.push(pos);
        }
        base_scores.push(hit);
    }
    let infer: Vec<String> = if memoized { missing.iter().map(|&pos| passages[pos].clone()).collect() } else { Vec::new() };
    let infer_ref: &[String] = if memoized { &infer } else { &passages };
    let clamp_envelope = rerank_memo.as_deref().and_then(|m| m.min_precise.zip(m.min_backfill));
    let small_memoized_wide = memoized && ectx.cfg.top_k > 3 && !infer_ref.is_empty() && infer_ref.len() <= 8;
    let inferred_exec = if infer_ref.is_empty() {
        Some(crate::models::RerankExecution::default())
    } else if small_memoized_wide {
        crate::rerank::score_batch_parallel_small_traced(ectx.query, infer_ref)
    } else if ectx.cfg.top_k > 3 {
        crate::rerank::score_batch_wide_traced(ectx.query, infer_ref)
    } else {
        crate::rerank::score_batch_traced(ectx.query, infer_ref)
    };
    let exec_wide_window = inferred_exec.as_ref().and_then(|exec| exec.wide_precise_window);
    let inferred = inferred_exec.map(|exec| exec.scores);
    let precise_n = crate::rerank::wide_precise_rerank_n();
    if memoized && ectx.cfg.top_k > 3 && !small_memoized_wide && infer_ref.len() > precise_n {
        if let (Some(sc), Some(m)) = (inferred.as_ref(), rerank_memo.as_deref_mut()) {
            if sc.len() == infer_ref.len() {
                capture_cascade_envelope(m, sc, precise_n);
            }
        }
    }
    if exec_wide_window.is_some() {
        if let Some(m) = rerank_memo.as_deref_mut() {
            if m.wide_precise_window.is_none() {
                m.wide_precise_window = exec_wide_window;
            }
        }
    }
    let mut scores = HashMap::new();
    if let Some(sc) = inferred {
        apply_clamp_and_memo(ectx, &contexts, &missing, &sc, clamp_envelope, &mut base_scores, rerank_memo.as_deref_mut());
        let active_window = temporal_window.as_ref().filter(|w| ectx.cfg.top_k > 3 || w.kind != "relative_months");
        for ((i, _), base) in contexts.iter().zip(base_scores.iter()) {
            let mut v = base.unwrap_or(f32::MIN);
            if let Some(w) = active_window {
                let occ = &ectx.view.candidates[*i].occurred_at;
                if !occ.is_empty() && temporal_in_window(occ, w) {
                    v += temporal_boost;
                }
            }
            v += recency_bonus.get(i).copied().unwrap_or(0.0);
            scores.insert(*i, v);
        }
    }
    if scores.is_empty() {
        return None;
    }
    let mut scored: Vec<(usize, f32)> = contexts.iter().map(|(i, _)| (*i, scores.get(i).copied().unwrap_or(f32::MIN))).collect();
    scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    for (i, s) in &scored {
        debug.rerank_scores.push((ectx.view.candidates[*i].passage_id.clone(), *s));
    }
    let order: Vec<usize> = scored.into_iter().map(|(i, _)| i).collect();
    if let Some(f) = debug.funnel.as_mut() {
        f.reranked_ids = order.iter().map(|&idx| ectx.view.candidates[idx].passage_id.clone()).collect();
        f.rerank_ran = true;
        f.wide_precise_window = exec_wide_window.or_else(|| rerank_memo.as_deref().and_then(|m| m.wide_precise_window));
    }
    Some(order)
}

fn select_multipart_clauses(state: &mut SelectionState<'_>, order: &[usize], multipart: &crate::search::multipart::MultiPartQuery) {
    for clause_terms in &multipart.clauses {
        if !state.has_room(state.want()) {
            break;
        }
        let mut best: Option<(usize, usize)> = None;
        for &idx in order {
            if !state.can_admit(idx, SelectionPhase::MultipartClause) {
                continue;
            }
            let hits = clause_terms.iter().filter(|t| state.term_present(idx, t)).count();
            if hits > 0 && best.map(|(_, best_hits)| hits > best_hits).unwrap_or(true) {
                best = Some((idx, hits));
            }
        }
        if let Some((idx, _)) = best {
            state.try_admit(idx, SelectionPhase::MultipartClause);
        }
    }
}

fn select_direct_grounding(
    state: &mut SelectionState<'_>,
    order: &[usize],
    view: &CorpusView,
    ctx: &StructuredBridgeContext,
    reserve_cap: usize,
) {
    for (seed, mentions) in &ctx.seed_mentions {
        if !state.has_room(reserve_cap) {
            break;
        }
        if mentions.iter().all(|m| m.split_whitespace().next().is_none()) {
            continue;
        }
        // R2: ownership-aware already-grounded check — when this seed has its
        // own ownership-verified `chain_root` passage available, an incidental
        // mention inside a partner's passage must NEVER suppress it.
        let has_owned_root = order.iter().any(|&idx| {
            ctx.bridges
                .get(&view.candidates[idx].passage_id)
                .is_some_and(|m| m.chain_root && m.seed_entity_id == *seed && m.hop_depth < 2)
        });
        let already_grounded = if has_owned_root {
            state.selected().iter().any(|&sel| {
                ctx.bridges
                    .get(&view.candidates[sel].passage_id)
                    .is_some_and(|m| m.chain_root && m.seed_entity_id == *seed)
            })
        } else {
            state.selected().iter().any(|&sel| matches_any_mention(mentions, state.tokens_of(sel)))
        };
        if already_grounded {
            continue;
        }
        for prefer_root in [true, false] {
            let picked = order.iter().copied().find(|&idx| {
                let meta = ctx.bridges.get(&view.candidates[idx].passage_id);
                if meta.is_some_and(|m| m.hop_depth >= 2) {
                    return false;
                }
                // F7: chain_root direct grounding must belong to this seed —
                // another seed's chain_root passage that incidentally mentions
                // this seed cannot hijack its direct grounding slot.
                if prefer_root && !meta.is_some_and(|m| m.chain_root && m.seed_entity_id == *seed) {
                    return false;
                }
                matches_any_mention(mentions, state.tokens_of(idx)) && state.can_admit(idx, SelectionPhase::DirectGrounding)
            });
            if let Some(idx) = picked {
                state.try_admit(idx, SelectionPhase::DirectGrounding);
                break;
            }
        }
    }
}

fn select_bridge_reservations(
    state: &mut SelectionState<'_>,
    order: &[usize],
    view: &CorpusView,
    ctx: &StructuredBridgeContext,
    reserve_cap: usize,
) {
    let mut seed_order: Vec<String> = Vec::new();
    for (seed, _) in &ctx.seed_mentions {
        if !seed_order.contains(seed) {
            seed_order.push(seed.clone());
        }
    }
    for meta in ctx.bridges.values() {
        if !seed_order.contains(&meta.seed_entity_id) {
            seed_order.push(meta.seed_entity_id.clone());
        }
    }
    seed_order.sort();

    let ce_pos: HashMap<usize, usize> = order.iter().enumerate().map(|(pos, &idx)| (idx, pos)).collect();
    let mut per_seed: HashMap<&str, Vec<usize>> = HashMap::new();
    for &idx in order {
        if let Some(meta) = ctx.bridges.get(&view.candidates[idx].passage_id) {
            per_seed.entry(meta.seed_entity_id.as_str()).or_default().push(idx);
        }
    }
    for list in per_seed.values_mut() {
        list.sort_by(|&a, &b| {
            let pa = ce_pos.get(&a).copied().unwrap_or(usize::MAX);
            let pb = ce_pos.get(&b).copied().unwrap_or(usize::MAX);
            let ma = ctx.bridges.get(&view.candidates[a].passage_id).expect("meta");
            let mb = ctx.bridges.get(&view.candidates[b].passage_id).expect("meta");
            mb.hop_depth
                .cmp(&ma.hop_depth)
                .then(pa.cmp(&pb))
                .then(mb.priority.cmp(&ma.priority))
                .then(view.candidates[a].passage_id.cmp(&view.candidates[b].passage_id))
        });
    }
    for seed in &seed_order {
        if !state.has_room(reserve_cap) {
            break;
        }
        let Some(list) = per_seed.get(seed.as_str()) else { continue };
        for &idx in list {
            if state.is_selected(idx) || !state.can_admit(idx, SelectionPhase::BridgeReservation) {
                continue;
            }
            let meta = ctx.bridges.get(&view.candidates[idx].passage_id).expect("meta");
            let active_groups: Vec<(&str, &BTreeSet<String>)> = meta
                .conflict_groups
                .keys()
                .filter_map(|gid| ctx.conflict_group_branches.get(gid).filter(|all| all.len() >= 2).map(|all| (gid.as_str(), all)))
                .collect();
            if active_groups.is_empty() {
                if state.try_admit(idx, SelectionPhase::BridgeReservation) {
                    break;
                }
                continue;
            }
            // F1: atomic conflict-group reservation — admit ALL K distinct
            // branch representatives together if they fit in remaining budget,
            // or skip the entire conflicted group (never reserve a subset).
            if try_admit_conflict_group(state, list, view, ctx, idx, &active_groups, reserve_cap) {
                break;
            }
        }
    }
}

fn record_group_sigs<'a>(
    cand: usize,
    view: &CorpusView,
    ctx: &'a StructuredBridgeContext,
    active_groups: &[(&'a str, &BTreeSet<String>)],
    cov: &mut HashMap<&'a str, BTreeSet<&'a str>>,
) {
    if let Some(m) = ctx.bridges.get(&view.candidates[cand].passage_id) {
        for &(gid, _) in active_groups {
            if let Some(sigs) = m.conflict_groups.get(gid) {
                cov.entry(gid).or_default().extend(sigs.iter().map(String::as_str));
            }
        }
    }
}

fn try_admit_conflict_group<'a>(
    state: &mut SelectionState<'_>,
    seed_list: &[usize],
    view: &CorpusView,
    ctx: &'a StructuredBridgeContext,
    anchor: usize,
    active_groups: &[(&'a str, &BTreeSet<String>)],
    reserve_cap: usize,
) -> bool {
    let mut covered: HashMap<&'a str, BTreeSet<&'a str>> = HashMap::new();
    for &sel in state.selected() {
        record_group_sigs(sel, view, ctx, active_groups, &mut covered);
    }
    let mut group_picks: Vec<usize> = vec![anchor];
    record_group_sigs(anchor, view, ctx, active_groups, &mut covered);
    for &(gid, all_sigs) in active_groups {
        for sig in all_sigs {
            if covered.get(gid).is_some_and(|c| c.contains(sig.as_str())) {
                continue;
            }
            let Some(&rep) = seed_list.iter().find(|&&cand| {
                !state.is_selected(cand)
                    && !group_picks.contains(&cand)
                    && state.can_admit(cand, SelectionPhase::BridgeReservation)
                    && ctx.bridges.get(&view.candidates[cand].passage_id).is_some_and(|m| m.conflict_groups.get(gid).is_some_and(|s| s.contains(sig)))
            }) else {
                return false;
            };
            group_picks.push(rep);
            record_group_sigs(rep, view, ctx, active_groups, &mut covered);
        }
    }
    if state.selected().len() + group_picks.len() > reserve_cap {
        return false;
    }
    // Pre-flight shared revision caps before mutating state so the group
    // admission is strictly all-or-nothing.
    if state.diversity_mode() {
        let mut projected = state.rev_counts_clone();
        for &cand in &group_picks {
            if !super::recall::rev_cap_admits(&mut projected, &view.candidates[cand].revision, state.max_per_rev()) {
                return false;
            }
        }
    }
    for cand in group_picks {
        let ok = state.try_admit(cand, SelectionPhase::BridgeReservation);
        debug_assert!(ok, "atomic conflict-group member rejected after pre-flight");
    }
    true
}

fn select_chain_completion(
    state: &mut SelectionState<'_>,
    order: &[usize],
    view: &CorpusView,
    ctx: &StructuredBridgeContext,
    fill_cap: usize,
) {
    let mut max_depth_by_seed: HashMap<&str, u8> = HashMap::new();
    for &sel in state.selected() {
        if let Some(meta) = ctx.bridges.get(&view.candidates[sel].passage_id) {
            max_depth_by_seed
                .entry(meta.seed_entity_id.as_str())
                .and_modify(|d| *d = (*d).max(meta.hop_depth))
                .or_insert(meta.hop_depth);
        }
    }
    if !max_depth_by_seed.values().any(|&d| d >= 3) {
        return;
    }
    let mut intermediates: Vec<usize> = order
        .iter()
        .filter(|&&idx| {
            !state.is_selected(idx)
                && ctx.bridges.get(&view.candidates[idx].passage_id).is_some_and(|m| {
                    m.hop_depth >= 2
                        && max_depth_by_seed.get(m.seed_entity_id.as_str()).is_some_and(|&max_d| m.hop_depth < max_d)
                })
        })
        .copied()
        .collect();
    intermediates.sort_by(|&a, &b| {
        let ma = ctx.bridges.get(&view.candidates[a].passage_id).expect("meta");
        let mb = ctx.bridges.get(&view.candidates[b].passage_id).expect("meta");
        mb.hop_depth.cmp(&ma.hop_depth).then(view.candidates[a].passage_id.cmp(&view.candidates[b].passage_id))
    });
    for idx in intermediates {
        if !state.has_room(fill_cap) {
            break;
        }
        state.try_admit(idx, SelectionPhase::ChainCompletion);
    }
}

fn select_reranked(
    ectx: &EvalContext<'_>,
    prepared: &PreparedCandidates,
    eligible: &[usize],
    order: &[usize],
    multipart: Option<&crate::search::multipart::MultiPartQuery>,
) -> Vec<usize> {
    let want = ectx.cfg.top_k.min(eligible.len());
    let diversity_mode = ectx.cfg.top_k > 3;
    let max_per_rev = crate::search::plan::planned_max_per_rev(ectx.query, ectx.cfg.top_k);
    let mut state = SelectionState::new(ectx.view, &prepared.candidate_texts, &prepared.terms, ectx.structured, want, diversity_mode, max_per_rev);
    let fill_cap = want.saturating_sub(1).min(want);

    if let Some(mp) = multipart {
        select_multipart_clauses(&mut state, order, mp);
    }
    if ectx.cfg.top_k > 3 {
        if let Some(ctx) = ectx.structured {
            select_direct_grounding(&mut state, order, ectx.view, ctx, fill_cap);
            select_bridge_reservations(&mut state, order, ectx.view, ctx, fill_cap);
            select_chain_completion(&mut state, order, ectx.view, ctx, fill_cap);
        }
    }
    for &idx in order {
        if !state.has_room(fill_cap) {
            break;
        }
        state.try_admit(idx, SelectionPhase::RankedFill);
    }
    if state.has_room(want) {
        let pick = order.iter().copied().find(|&idx| {
            !state.is_selected(idx) && prepared.terms.iter().any(|t| !state.is_covered(t) && state.term_present(idx, t))
        });
        if let Some(idx) = pick {
            state.try_admit(idx, SelectionPhase::ComplementaryFill);
        }
        for &idx in order {
            if !state.has_room(want) {
                break;
            }
            state.try_admit(idx, SelectionPhase::Backfill);
        }
    }
    state.into_selected()
}

fn select_fallback_no_rerank(prepared: &PreparedCandidates, eligible: &[usize], want: usize) -> Vec<usize> {
    if want == 0 {
        return Vec::new();
    }
    let mut selected = Vec::new();
    match prepared.promoted {
        Some(idx) if prepared.date_scores[eligible[0]] <= 0.0 && idx != eligible[0] => {
            selected.push(idx);
            if selected.len() < want {
                selected.push(eligible[0]);
            }
        }
        Some(idx) if idx != eligible[0] => {
            selected.push(eligible[0]);
            if selected.len() < want && !selected.contains(&idx) {
                selected.push(idx);
            }
        }
        _ => selected.push(eligible[0]),
    }
    let mut covered = BTreeSet::new();
    for &sel_idx in &selected {
        for t in &prepared.terms {
            if term_present(t, &prepared.candidate_texts[sel_idx].1) {
                covered.insert(t.clone());
            }
        }
    }
    while selected.len() < want {
        let mut best: Option<(usize, f64)> = None;
        for &idx in eligible.iter().skip(1) {
            if selected.contains(&idx) {
                continue;
            }
            let marginal: f64 = prepared
                .terms
                .iter()
                .filter(|t| !covered.contains(*t) && term_present(t, &prepared.candidate_texts[idx].1))
                .map(|t| prepared.weight_of(t))
                .sum();
            if marginal > 0.0 && best.map(|(_, b)| marginal > b).unwrap_or(true) {
                best = Some((idx, marginal));
            }
        }
        let next = match best {
            Some((idx, _)) => idx,
            None => *eligible.iter().find(|idx| !selected.contains(idx)).unwrap(),
        };
        for t in &prepared.terms {
            if term_present(t, &prepared.candidate_texts[next].1) {
                covered.insert(t.clone());
            }
        }
        selected.push(next);
    }
    selected.sort_unstable();
    selected
}

/// Stage 3: unified selection over either cross-encoder order or BM25/marginal fallback.
fn select_evidence(
    ectx: &EvalContext<'_>,
    prepared: &PreparedCandidates,
    eligible: &[usize],
    rerank_order: Option<&[usize]>,
    multipart: Option<&crate::search::multipart::MultiPartQuery>,
) -> Vec<usize> {
    match rerank_order {
        Some(order) => select_reranked(ectx, prepared, eligible, order, multipart),
        None => select_fallback_no_rerank(prepared, eligible, ectx.cfg.top_k.min(eligible.len())),
    }
}

/// Stage 4: iterative lower-authority loser retirement over [`select_evidence`].
fn resolve_authority_fixpoint(
    ectx: &EvalContext<'_>,
    prepared: &PreparedCandidates,
    rerank_order: Option<&[usize]>,
    multipart: Option<&crate::search::multipart::MultiPartQuery>,
) -> Vec<usize> {
    let mut selected = select_evidence(ectx, prepared, &prepared.eligible, rerank_order, multipart);
    let mut authority_losers: HashSet<String> = HashSet::new();
    loop {
        let ids: Vec<String> = selected.iter().map(|&idx| prepared.candidate_texts[idx].0.clone()).collect();
        let (_conflicted, losers) = conflicting_revisions(&ids, &ectx.view.candidates);
        let new_losers: Vec<String> = losers.iter().filter(|l| !authority_losers.contains(*l)).cloned().collect();
        if new_losers.is_empty() {
            break;
        }
        authority_losers.extend(new_losers);
        let keeps = |idx: usize| !authority_losers.contains(&ectx.view.candidates[idx].revision);
        let filtered_eligible: Vec<usize> = prepared.eligible.iter().copied().filter(|&i| keeps(i)).collect();
        if filtered_eligible.is_empty() {
            return Vec::new();
        }
        let filtered_order: Option<Vec<usize>> = rerank_order.map(|o| o.iter().copied().filter(|&i| keeps(i)).collect());
        selected = select_evidence(ectx, prepared, &filtered_eligible, filtered_order.as_deref(), multipart);
    }
    selected
}

/// Stage 5: chain-scoped `chain_evidence_set`, `coverage_texts`, and
/// unweighted + IDF-weighted coverage metrics.
fn measure_coverage(
    ectx: &EvalContext<'_>,
    prepared: &PreparedCandidates,
    passage_texts: &[(String, Vec<String>)],
    debug: &mut SearchDebug,
) -> CoverageMetrics {
    let chain_evidence_set = ectx.structured.and_then(|ctx| {
        if !ctx.multihop_intent || (ctx.bridges.is_empty() && ctx.seed_mentions.is_empty()) {
            return None;
        }
        let mut set: HashSet<String> = ctx.bridges.keys().cloned().collect();
        for (_seed, mentions) in &ctx.seed_mentions {
            for cand in &ectx.view.candidates {
                let toks: Vec<String> = cand.index_text.split_whitespace().map(String::from).collect();
                if matches_any_mention(mentions, &toks) {
                    set.insert(cand.passage_id.clone());
                }
            }
        }
        Some(set)
    });
    let coverage_texts: Vec<(String, Vec<String>)> = match &chain_evidence_set {
        Some(set) if !set.is_empty() => {
            let scoped: Vec<(String, Vec<String>)> = passage_texts.iter().filter(|(pid, _)| set.contains(pid)).cloned().collect();
            if scoped.is_empty() { passage_texts.to_vec() } else { scoped }
        }
        _ => passage_texts.to_vec(),
    };

    let framing = framing_stems();
    let total = prepared.terms.len() as f64;
    let mut union_matched = BTreeSet::new();
    for (_, tokens) in &coverage_texts {
        for t in &prepared.terms {
            if term_present(t, tokens) {
                union_matched.insert(t.clone());
            }
        }
    }
    for t in &prepared.terms {
        if framing.contains(t.as_str()) {
            union_matched.insert(t.clone());
        }
    }
    let union_coverage = union_matched.len() as f64 / total;
    let top_coverage = coverage_texts
        .first()
        .map(|(_, tokens)| prepared.terms.iter().filter(|t| term_present(t, tokens) || framing.contains(t.as_str())).count() as f64 / total)
        .unwrap_or(0.0);
    debug.unmatched_terms.retain(|t| !framing.contains(t.as_str()));
    debug.union_coverage = union_coverage;
    debug.top_coverage = top_coverage;

    let total_w: f64 = prepared.terms.iter().map(|t| prepared.weight_of(t)).sum();
    if total_w > 0.0 {
        let mut union_w = 0.0;
        let mut unmatched = Vec::new();
        for t in &prepared.terms {
            let hit_any = coverage_texts.iter().any(|(_, tokens)| term_present(t, tokens));
            if hit_any || framing.contains(t.as_str()) {
                union_w += prepared.weight_of(t);
            } else {
                unmatched.push(t.clone());
            }
        }
        unmatched.retain(|t| !framing.contains(t.as_str()));
        debug.unmatched_terms = unmatched;
        debug.idf_union_coverage = union_w / total_w;
        let total_w2: f64 = prepared.terms.iter().map(|t| prepared.weight_of(t).powi(2)).sum();
        if total_w2 > 0.0 {
            let union_w2: f64 = prepared
                .terms
                .iter()
                .filter(|t| coverage_texts.iter().any(|(_, tokens)| term_present(t, tokens)))
                .map(|t| prepared.weight_of(t).powi(2))
                .sum();
            debug.idf2_union_coverage = union_w2 / total_w2;
        }
        if let Some((_, tokens0)) = passage_texts.first() {
            let top_w: f64 = prepared.terms.iter().filter(|t| term_present(t, tokens0)).map(|t| prepared.weight_of(t)).sum();
            debug.idf_top_coverage = top_w / total_w;
        }
    }
    CoverageMetrics { chain_evidence_set, coverage_texts, union_coverage, top_coverage }
}

fn cue_class_of_stem(stem: &str) -> Option<&'static str> {
    if accept::VERIFY_CUES.contains(&stem) {
        Some("verify")
    } else if accept::PROPOSE_CUES.contains(&stem) {
        Some("propose")
    } else if accept::ATTEMPT_CUES.contains(&stem) {
        Some("attempt")
    } else if accept::TRANSITION_CUES.contains(&stem) {
        Some("transition")
    } else {
        None
    }
}

fn apply_cue_coverage_adjustment(
    prepared: &PreparedCandidates,
    passage_texts: &[(String, Vec<String>)],
    coverage_texts: &[(String, Vec<String>)],
    debug: &mut SearchDebug,
) {
    let Some(required) = accept::cue_class_of(&prepared.terms) else {
        return;
    };
    let all_tokens: Vec<String> = passage_texts.iter().flat_map(|(_, t)| t.clone()).collect();
    let mut adjusted = debug.unmatched_terms.clone();
    adjusted.retain(|t| {
        if cue_class_of_stem(t).is_none() {
            return true;
        }
        let compat = accept::VERIFY_CUES
            .iter()
            .chain(accept::PROPOSE_CUES.iter())
            .chain(accept::ATTEMPT_CUES.iter())
            .chain(accept::TRANSITION_CUES.iter())
            .any(|cue| all_tokens.iter().any(|tok| tok == cue) && cue_class_of_stem(cue).is_some_and(|c| accept::class_satisfies(required, c)));
        !compat
    });
    if adjusted.len() < debug.unmatched_terms.len() {
        let total_w: f64 = prepared.terms.iter().map(|t| prepared.weight_of(t)).sum();
        if total_w > 0.0 {
            let union_w: f64 = prepared
                .terms
                .iter()
                .filter(|t| {
                    !adjusted.contains(*t)
                        && (coverage_texts.iter().any(|(_, tokens)| term_present(t, tokens)) || cue_class_of_stem(t).is_some())
                })
                .map(|t| prepared.weight_of(t))
                .sum();
            debug.idf_union_coverage = union_w / total_w;
            debug.unmatched_terms = adjusted;
        }
    }
}

/// Stage 6: assemble `DecideInput`, run `accept::decide`, and append the
/// observational multihop chain note when accepted without depth >= 2 evidence.
fn evaluate_acceptance(
    ectx: &EvalContext<'_>,
    prepared: &PreparedCandidates,
    coverage: &CoverageMetrics,
    selected: &[usize],
    passage_texts: &[(String, Vec<String>)],
    debug: &mut SearchDebug,
) -> AcceptanceTrace {
    let mut verbatim_by_id: HashMap<String, (String, String)> = HashMap::new();
    for (pid, _) in passage_texts {
        let row = ectx.view.candidates.iter().find(|c| &c.passage_id == pid).map(|c| (c.text.clone(), c.section.clone())).unwrap_or_default();
        verbatim_by_id.insert(pid.clone(), row);
    }
    let selected_full: Vec<(String, String, String, Vec<String>)> = passage_texts
        .iter()
        .map(|(pid, tokens)| {
            let (text, section) = verbatim_by_id.get(pid).cloned().unwrap_or_default();
            (pid.clone(), text, section, tokens.clone())
        })
        .collect();
    debug.selected = passage_texts.iter().map(|(pid, _)| pid.clone()).collect();
    if let Some(f) = debug.funnel.as_mut() {
        f.selected_ids = debug.selected.clone();
    }

    let selected_ids: BTreeSet<&str> = passage_texts.iter().map(|(pid, _)| pid.as_str()).collect();
    let mut pool_context = Vec::new();
    for c in ectx.view.candidates.iter().take(16) {
        if selected_ids.contains(c.passage_id.as_str()) || pool_context.len() >= 12 || c.text.is_empty() {
            continue;
        }
        let toks = crate::search::stemmed_tokens(&c.text);
        pool_context.push((c.passage_id.clone(), c.text.clone(), c.section.clone(), toks));
    }

    let mut subject_query_terms = BTreeSet::new();
    for (_, title) in &ectx.view.sources {
        for t in title_subject_terms(title) {
            if prepared.terms.contains(&t) {
                subject_query_terms.insert(t);
            }
        }
    }
    let quantity = quantity_question(ectx.query);
    let quantity_unit_missing = quantity
        && prepared.terms.iter().any(|t| exact_number_unit(t))
        && prepared.terms.iter().filter(|t| exact_number_unit(t)).any(|t| !passage_texts.iter().any(|(_, tokens)| term_present(t, tokens)));
    let any_numeric = passage_texts.iter().any(|(_, tokens)| tokens.iter().any(|t| numeric_token(t)));
    if ectx.cfg.transition_check || ectx.cfg.proposition_check {
        apply_cue_coverage_adjustment(prepared, passage_texts, &coverage.coverage_texts, debug);
    }

    let input = accept::DecideInput {
        query: ectx.query,
        terms: &prepared.terms,
        subject_terms: &subject_query_terms,
        passages: &selected_full,
        idf_union_coverage: debug.idf_union_coverage,
        union_coverage: coverage.union_coverage,
        top_coverage: coverage.top_coverage,
        min_idf_union_coverage: ectx.cfg.min_idf_union_coverage,
        min_union_coverage: ectx.cfg.min_union_coverage,
        min_top_coverage: ectx.cfg.min_top_coverage,
        quantity_question: quantity,
        quantity_unit_missing,
        any_numeric_token: any_numeric,
        quantity_binding: ectx.cfg.quantity_binding,
        dense_support: passage_texts
            .iter()
            .any(|(pid, _)| ectx.view.candidates.iter().any(|c| c.passage_id == *pid && c.dense_rank.is_some())),
        transition_check: ectx.cfg.transition_check || ectx.cfg.proposition_check,
        proposition_check: ectx.cfg.proposition_check,
        context_chain: ectx.cfg.context_chain,
        action_check: ectx.cfg.action_check,
        skip_qa_verifier: skip_qa_verifier(ectx.cfg),
        chain_evidence: coverage.chain_evidence_set.as_ref(),
        pool_context: &pool_context,
    };
    let _acceptance_timer = crate::profiling::timer(crate::profiling::Stage::Acceptance);
    let mut trace = accept::decide(&input);
    if trace.decision == "ok" {
        if let Some(ctx) = ectx.structured {
            if ctx.multihop_intent && !ctx.seed_mentions.is_empty() && crate::accept::qa_extractive_question(ectx.query) {
                let deep_evidence = selected
                    .iter()
                    .any(|&idx| ctx.bridges.get(&ectx.view.candidates[idx].passage_id).is_some_and(|m| m.hop_depth >= 2));
                if !deep_evidence {
                    trace.reasons.push(
                        "multihop chain note: wh-extractive question accepted without depth>=2 chain evidence in selection (chain-scoped coverage and verdicts satisfied)".to_string(),
                    );
                }
            }
        }
    }
    trace
}

enum ConflictGateOutcome {
    None,
    AllBranchesCovered,
    PartialBranches { total_branches: usize },
}

/// F1 universal post-selection conflict gate (ALL `top_k = 1..∞`): inspects
/// every hit against `ctx.bridges` and `ctx.conflict_group_branches` so no
/// unresolved contradiction can ever ship as `status: "ok"`.
fn evaluate_fact_conflict_gate(hits: &[crate::types::PassageHit], structured: Option<&StructuredBridgeContext>) -> ConflictGateOutcome {
    let Some(ctx) = structured else {
        return ConflictGateOutcome::None;
    };
    let mut covered: HashMap<&str, BTreeSet<&str>> = HashMap::new();
    for hit in hits {
        let Some(meta) = ctx.bridges.get(&hit.passage_id) else { continue };
        for (gid, sigs) in &meta.conflict_groups {
            if ctx.conflict_group_branches.get(gid).is_some_and(|all| all.len() >= 2) {
                covered.entry(gid.as_str()).or_default().extend(sigs.iter().map(String::as_str));
            }
        }
    }
    if covered.is_empty() {
        return ConflictGateOutcome::None;
    }
    let mut partial_max: Option<usize> = None;
    for (gid, cov_sigs) in &covered {
        let total = ctx.conflict_group_branches[*gid].len();
        if cov_sigs.len() < total {
            partial_max = Some(partial_max.map_or(total, |prev| prev.max(total)));
        }
    }
    match partial_max {
        Some(total_branches) => ConflictGateOutcome::PartialBranches { total_branches },
        None => ConflictGateOutcome::AllBranchesCovered,
    }
}

/// Stage 7: hit construction, conflict status check, universal F1 fact-conflict
/// gate, strict/soft abstention envelope, and final response assembly.
fn build_response(ectx: &EvalContext<'_>, passage_texts: &[(String, Vec<String>)], trace: AcceptanceTrace, mut debug: SearchDebug) -> (SearchResponse, SearchDebug) {
    let abstain = trace.decision != "ok";
    debug.trace = trace;
    let hits = super::select_hits::build_hits(ectx.view, passage_texts, ectx.cfg.top_k);
    let (rev_conflicted, _loser_revs) = conflicting_revisions(&hits.iter().map(|h| h.passage_id.clone()).collect::<Vec<_>>(), &ectx.view.candidates);
    if hits.is_empty() {
        return (empty_response(ectx.query, ectx.as_of, "insufficient_context"), debug);
    }
    let (fact_conflicted, partial_conflict) = match evaluate_fact_conflict_gate(&hits, ectx.structured) {
        ConflictGateOutcome::None => (false, None),
        ConflictGateOutcome::AllBranchesCovered => (true, None),
        ConflictGateOutcome::PartialBranches { total_branches } => (false, Some(total_branches)),
    };
    if let Some(n) = partial_conflict {
        debug.trace.reasons.push(format!("unresolved fact conflict: result budget cannot accommodate all {n} conflicting branches"));
        debug.trace.decision = "insufficient_context".to_string();
    }
    let conflicted = rev_conflicted || fact_conflicted;
    if abstain || partial_conflict.is_some() {
        if !ectx.cfg.include_abstained_passages {
            let mut resp = empty_response(ectx.query, ectx.as_of, "insufficient_context");
            if partial_conflict.is_some() {
                resp.abstention_reasons = debug.trace.reasons.clone();
            }
            return (resp, debug);
        }
        if let Some(f) = debug.funnel.as_mut() {
            f.delivered_ids = hits.iter().map(|h| h.passage_id.clone()).collect();
        }
        return (
            SearchResponse {
                status: "insufficient_context".to_string(),
                query: ectx.query.to_string(),
                passages: hits,
                confidence: "insufficient_context".to_string(),
                top_margin: None,
                effective_time: ectx.as_of.to_string(),
                qa_margin: None,
                idf_union_coverage: None,
                qa_passages: None,
                abstention_reasons: debug.trace.reasons.clone(),
                execution: None,
                completeness: None,
            },
            debug,
        );
    }
    if let Some(f) = debug.funnel.as_mut() {
        f.delivered_ids = hits.iter().map(|h| h.passage_id.clone()).collect();
    }
    (super::select_finish::finish_response(ectx.query, hits, conflicted, &debug, ectx.as_of), debug)
}

/// `rerank_memo` carries deterministic base cross-encoder scores keyed by
/// passage id across re-evaluation rounds so L4 bridge merging pays inference
/// only for genuinely new passages. Both are inert on the legacy path, which
/// calls `evaluate` above.
#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_inner(
    view: &CorpusView,
    query: &str,
    caller: &str,
    cfg: &RetrievalConfig,
    as_of: &str,
    skip_rerank: bool,
    rerank_memo: Option<&mut RerankMemo>,
    structured: Option<&StructuredBridgeContext>,
) -> (SearchResponse, SearchDebug) {
    let terms = query_terms(query);
    let mut debug = new_debug(view, &terms);
    if terms.is_empty() || !permitted(caller, "public") {
        return (empty_response(query, as_of, "insufficient_context"), debug);
    }
    let ectx = EvalContext { view, query, cfg, as_of, structured };
    let prepared = prepare_candidates(view, query, terms, &mut debug);
    let rerank_order = rerank_candidates(&ectx, &prepared.eligible, skip_rerank, rerank_memo, &mut debug);
    let multipart = (cfg.top_k >= 2).then(|| crate::search::multipart::detect(query)).flatten();

    let selection_timer = crate::profiling::timer(crate::profiling::Stage::Selection);
    let selected = resolve_authority_fixpoint(&ectx, &prepared, rerank_order.as_deref(), multipart.as_ref());
    drop(selection_timer);

    let passage_texts: Vec<(String, Vec<String>)> = selected
        .iter()
        .map(|&idx| (prepared.candidate_texts[idx].0.clone(), prepared.candidate_texts[idx].1.clone()))
        .collect();
    let coverage = measure_coverage(&ectx, &prepared, &passage_texts, &mut debug);
    let trace = evaluate_acceptance(&ectx, &prepared, &coverage, &selected, &passage_texts, &mut debug);
    build_response(&ectx, &passage_texts, trace, debug)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qa_verifier_elision_is_limited_to_soft_wide_reads() {
        let mut cfg = RetrievalConfig { top_k: 10, ..RetrievalConfig::default() };
        assert!(!skip_qa_verifier(&cfg), "strict wide reads keep QA verification");
        cfg.include_abstained_passages = true;
        assert!(skip_qa_verifier(&cfg), "soft wide reads skip it for latency");
        cfg.top_k = 3;
        assert!(!skip_qa_verifier(&cfg), "frozen top_k=3 reads always keep it");
    }
}
