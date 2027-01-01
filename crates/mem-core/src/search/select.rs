use crate::accept::{self, AcceptanceTrace};
use crate::store::permitted;
use crate::types::SearchResponse;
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

/// Tiered-evaluation variant (M4-B): `skip_rerank` force-elides cross-encoder
/// inference for the L0-L2 fast paths even when the model is installed, and
/// Memoized cross-encoder state shared across adaptive tier rounds: exact
/// per-passage base logits plus the wide-cascade precise/backfill floor
/// envelope captured when the L3 cascade ran. The envelope lets a later
/// round place genuinely new passages (L4 bridges) on the same scale:
/// bridges that do not beat the precise head are clamped strictly below
/// the synthetic backfill tail so they can never evict direct candidates
/// the cascade itself would have floored.
#[derive(Default)]
pub(crate) struct RerankMemo {
    pub scores: std::collections::HashMap<String, f32>,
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
    pub claim_signatures: std::collections::BTreeSet<String>,
}

/// L4-only structured bridge context: passage-keyed provenance of every
/// admitted truth-verified query-seed bridge plus the normalized mention
/// surfaces of the primary seed entities. Constructed by the adaptive
/// driver exclusively for the L4 re-evaluation — `None` on legacy search
/// and L0-L3, so every mechanic keyed on it is inert outside L4 multi-hop.
#[derive(Debug, Default)]
pub(crate) struct StructuredBridgeContext {
    pub bridges: std::collections::HashMap<String, StructuredBridgeMeta>,
    /// seed entity id -> normalized mention surfaces of that entity in the
    /// query (for direct hop-1 grounding preservation).
    pub seed_mentions: Vec<(String, Vec<String>)>,
    /// Whether the query router classified this read MultiHop. The L4
    /// ladder also escalates non-multihop reads (uncovered conjunctive
    /// clauses, starved list/preference shapes) into bridge discovery, and
    /// those reads are legitimately answered by hop-1 direct evidence —
    /// the chain-completion invariant applies exactly when the router
    /// itself says the question needs chained reasoning.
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

/// `rerank_memo` carries deterministic base cross-encoder scores keyed by
/// passage id across re-evaluation rounds so L4 bridge merging pays inference
/// only for genuinely new passages. Both are inert on the legacy path, which
/// calls `evaluate` above.
#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_inner(view: &CorpusView, query: &str, caller: &str, cfg: &RetrievalConfig, as_of: &str, skip_rerank: bool, mut rerank_memo: Option<&mut RerankMemo>, structured: Option<&StructuredBridgeContext>) -> (SearchResponse, SearchDebug) {
    let mut debug = SearchDebug {
        union_coverage: 0.0,
        top_coverage: 0.0,
        idf_union_coverage: 0.0,
        idf_top_coverage: 0.0,
        idf2_union_coverage: 0.0,
        terms: vec![],
        unmatched_terms: vec![],
        candidates: vec![],
        selected: vec![],
        trace: AcceptanceTrace::default(),
        rerank_scores: vec![],
        intent: view.plan.intent,
        intent_weights: view.plan.intent_weights,
        funnel: view.funnel.clone(),
    };
    let empty = |status: &str| SearchResponse {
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
    };

    let terms = query_terms(query);
    debug.terms = terms.clone();
    if terms.is_empty() {
        return (empty("insufficient_context"), debug);
    }
    if !permitted(caller, "public") {
        return (empty("insufficient_context"), debug);
    }

    let rows: Vec<Candidate> = view
        .candidates
        .iter()
        .map(|c| Candidate { passage_id: c.passage_id.clone(), score: c.score })
        .collect();
    debug.candidates = rows.iter().map(|c| (c.passage_id.clone(), c.score)).collect();

    // Coverage analysis over distinct stemmed terms. The public response is
    // still top-k, but selection starts from a deeper candidate pool so a
    // passage covering a different facet of a compound question can be chosen
    // instead of a near-duplicate of the first hit.
    let mut candidate_texts: Vec<(String, Vec<String>, String)> = Vec::new();
    for cand in &view.candidates {
        candidate_texts.push((
            cand.passage_id.clone(),
            cand.index_text.split_whitespace().map(String::from).collect(),
            cand.article_id.clone(),
        ));
    }

    // Source titles define the subject vocabulary known to the service. If the
    // query mentions exactly one subject, selection is restricted to passages
    // from that subject when any are present. Queries naming zero or multiple
    // subjects remain unrestricted, preserving legitimate comparisons.
    let mut mentioned_subjects = std::collections::BTreeSet::new();
    for (article_id, title) in &view.sources {
        let subject_terms = title_subject_terms(title);
        if terms.iter().any(|t| subject_terms.contains(t)) {
            mentioned_subjects.insert(article_id.clone());
        }
    }
    let restricted_article = if mentioned_subjects.len() == 1 {
        mentioned_subjects.iter().next().cloned()
    } else {
        None
    };
    let eligible: Vec<usize> = match &restricted_article {
        Some(article) if candidate_texts.iter().any(|(_, _, a)| a == article) => {
            (0..candidate_texts.len()).filter(|idx| candidate_texts[*idx].2 == *article).collect()
        }
        _ => (0..candidate_texts.len()).collect(),
    };

    if let Some(f) = debug.funnel.as_mut() {
        f.pool_ids = view.candidates.iter().map(|c| c.passage_id.clone()).collect();
        f.subject_filtered_ids = eligible.iter().map(|&idx| view.candidates[idx].passage_id.clone()).collect();
    }

    let term_present = |term: &str, tokens: &[String]| tokens.iter().any(|h| h == term);

    // Document-frequency weights for query terms, computed once per query.
    let mut term_weights: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
    {
        for t in &terms {
            let d = view.df.get(t).copied().unwrap_or(0) as f64;
            term_weights.insert(t.clone(), ((view.npass as f64 + 1.0) / (d + 0.5)).ln() + 1.0);
        }
    }
    let weight_of = |t: &str| term_weights.get(t).copied().unwrap_or(1.0);

    // Graded date-aware selection. Ineligible queries execute the exact #178
    // path untouched. When activated, the best positive-scoring candidate is
    // promoted — strictly higher score wins, ties keep the better bm25 rank —
    // taking slot 1 when the bm25 first pick carries no signal itself, slot 2
    // otherwise. All selected passages update covered before the marginal
    // walk, protecting compound questions. No positive score: pure fallback.
    let mut promoted: Option<usize> = None;
    let precision = date_activation(query);
    let mut date_scores: Vec<f64> = vec![0.0; candidate_texts.len()];
    if let Some(prec) = precision {
        let mut subject_vocab: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut all_title_tokens: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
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
        let event_terms: Vec<String> = terms
            .iter()
            .filter(|t| !subject_vocab.contains(*t))
            .cloned()
            .collect();
        // Subject tokens for binding: distinctive idf comes from weight_of at
        // scoring time; here we collect query tokens that appear in titles.
        let subject_tokens: Vec<String> = query
            .to_lowercase()
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|w| !w.is_empty() && all_title_tokens.contains(*w))
            .map(|w| w.to_string())
            .collect();
        for (idx, _) in rows.iter().enumerate() {
            date_scores[idx] = passage_date_score(&view.candidates[idx].text, prec, &event_terms, &subject_tokens, &|t| weight_of(t));
        }
        // Strictly-higher wins; iteration order is eligible (bm25 rank order),
        // so equal scores keep the better-ranked candidate.
        let mut best: Option<(usize, f64)> = None;
        for &i in &eligible {
            let sc = date_scores[i];
            if sc > 0.0 && best.map(|(_, b)| sc > b).unwrap_or(true) {
                best = Some((i, sc));
            }
        }
        promoted = best.map(|(i, _)| i);
    }

    // Cross-encoder reranking v2 (predeclared, frozen before sem-xfer-v2
    // outcomes). Changes over 0386a9e4 are exactly the two reviewed fixes:
    //  1. The pair passed to the cross-encoder is "{title} — {section}\n{text}"
    //     (empty parts omitted), so the model sees the same heading/document
    //     context available to passages_fts and acceptance. Batch dates that
    //     live only in section headings become visible to the scorer.
    //  2. Selection policy (frozen after true rebuilt-0386a9e4 exposed-suite
    //     diagnostics, before any sem-xfer-v2 run): slots in cross-encoder
    //     order with token-Jaccard >= 0.7 diversity skip; the final slot picks
    //     the highest cross-encoder-scored remaining candidate that adds at
    //     least one uncovered query term when such a candidate exists,
    //     otherwise the next cross-encoder candidate (hybrid coverage slot).
    // Pool, eligibility, acceptance, and the three-passage limit are
    // unchanged. Ties keep better bm25 rank via stable sort over eligible order.
    let mut rerank_order: Option<Vec<usize>> = None;
    if crate::rerank::available() && !skip_rerank {
        let mut scored: Vec<(usize, f32)> = Vec::new();
        let mut contexts: Vec<(usize, String)> = Vec::new();
        for &i in &eligible {
            let section = view.candidates[i].section.clone();
            let text = view.candidates[i].text.clone();
            let title = view.candidates[i].title.clone();
            let ctx = rendered_context_text(
                &view.candidates[i].occurred_at,
                &view.candidates[i].source_type,
                &view.candidates[i].author,
                &title,
                &section,
                &text,
            );
            contexts.push((i, ctx));
        }
        // Batched INT8 ONNX inference: the whole eligible pool in one padded
        // forward pass (length-sorted internally to minimize padding waste).
        let mut scores: std::collections::HashMap<usize, f32> = std::collections::HashMap::new();
        let passages: Vec<String> = contexts.iter().map(|(_, c)| c.clone()).collect();
        // Deterministic temporal boost (workstream 2B): when the query carries
        // an explicit date/month/year/range, eligible passages whose
        // occurred_at falls inside the window receive a bounded additive
        // rerank bonus. Undated passages are untouched (neutral), hard as_of
        // eligibility is unaffected (it already ran in fetch), and queries
        // without a temporal parse — every undated doc corpus — are inert.
        let temporal_window = crate::temporal::parse_temporal_query_as_of(query, as_of);
        let temporal_boost: f32 = mem_brand::env_var("TEMPORAL_BOOST")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1.5);
        // Current-state soft recency (wide conversational reads only): a
        // bounded sub-point tie-breaker lets a newer short state update edge
        // out an older verbose state when the cross-encoder is nearly tied,
        // without ever becoming a hard visibility or date-filtering rule.
        // Explicit temporal-window queries are excluded because their window
        // boost is the intended chronology signal. Undated rows stay neutral.
        let current_weight = view.plan.intent_weights.current_state;
        let recency_active = cfg.top_k > 3
            && temporal_window.is_none()
            && current_weight > 0.0
            && (view.plan.intent == crate::search::plan::QueryIntent::CurrentState || current_weight >= 0.45);
        let mut recency_bonus: std::collections::HashMap<usize, f32> = std::collections::HashMap::new();
        if recency_active {
            let mut min_epoch = i64::MAX;
            let mut max_epoch = i64::MIN;
            let mut epochs: std::collections::HashMap<usize, i64> = std::collections::HashMap::new();
            for &(i, _) in &contexts {
                if let Some(epoch) = crate::facts::unix_seconds_from_iso(&view.candidates[i].occurred_at) {
                    epochs.insert(i, epoch);
                    min_epoch = min_epoch.min(epoch);
                    max_epoch = max_epoch.max(epoch);
                }
            }
            if max_epoch > min_epoch {
                let width = (max_epoch - min_epoch) as f32;
                let amplitude = 0.6 * current_weight.clamp(0.0, 1.0);
                for (i, epoch) in epochs {
                    recency_bonus.insert(i, amplitude * ((epoch - min_epoch) as f32 / width));
                }
            }
        }
        // Memoized base scoring (M4-B): base cross-encoder scores are a pure
        // deterministic function of (query, passage context), so scores
        // computed in an earlier tier round are reused verbatim and only
        // genuinely new passages (L4 bridges) cost inference. The legacy path
        // passes no memo and every score is computed exactly as before.
        let memoized = rerank_memo.is_some();
        let mut base_scores: Vec<Option<f32>> = Vec::with_capacity(contexts.len());
        let mut missing: Vec<usize> = Vec::new();
        for (pos, (i, _)) in contexts.iter().enumerate() {
            let pid = &view.candidates[*i].passage_id;
            let hit = rerank_memo.as_deref().and_then(|m| m.scores.get(pid).copied());
            if hit.is_none() {
                missing.push(pos);
            }
            base_scores.push(hit);
        }
        // Legacy path (no memo): the whole pool is missing by construction,
        // so scoring `passages` directly is identical and saves the clone.
        let infer: Vec<String> = if memoized { missing.iter().map(|&pos| passages[pos].clone()).collect() } else { Vec::new() };
        let infer_ref: &[String] = if memoized { &infer } else { &passages };
        // The inversion-guard envelope is snapshotted at ENTRY: a cascade
        // batch that itself captures the envelope this round must keep its
        // own genuine/synthetic scale verbatim — only genuinely new rows in
        // LATER rounds (L4 bridges) are placed relative to it.
        let clamp_envelope = rerank_memo.as_deref().and_then(|m| m.min_precise.zip(m.min_backfill));
        // Memoized wide rounds score small bridge-only batches through the
        // parallel exact path — a handful of new passages must not serialize
        // on one worker when prewarmed wide workers idle.
        let small_memoized_wide = memoized && cfg.top_k > 3 && !infer_ref.is_empty() && infer_ref.len() <= 8;
        let inferred_exec: Option<crate::models::RerankExecution> = if infer_ref.is_empty() {
            Some(crate::models::RerankExecution::default())
        } else if small_memoized_wide {
            crate::rerank::score_batch_parallel_small_traced(query, infer_ref)
        } else if cfg.top_k > 3 {
            crate::rerank::score_batch_wide_traced(query, infer_ref)
        } else {
            crate::rerank::score_batch_traced(query, infer_ref)
        };
        // The precise-window certificate is execution truth: the backend
        // reports exactly when the cascade floored rows — never inferred
        // from batch shape, worker count, or memo envelopes downstream.
        let exec_wide_window = inferred_exec.as_ref().and_then(|exec| exec.wide_precise_window);
        let inferred: Option<Vec<f32>> = inferred_exec.map(|exec| exec.scores);
        // Wide-cascade envelope capture: when the infer batch itself ran as
        // a cascade (top_k > 3 with more rows than the precise window), the
        // first precise_n logits are genuine and the tail is synthetic
        // floor — remember both minima so a later round can place genuinely
        // new passages relative to them.
        let precise_n = crate::rerank::wide_precise_rerank_n();
        if memoized && cfg.top_k > 3 && !small_memoized_wide && infer_ref.len() > precise_n {
            if let Some(sc) = inferred.as_ref() {
                if sc.len() == infer_ref.len() {
                    let min_p = sc[..precise_n].iter().copied().fold(f32::INFINITY, f32::min);
                    let min_b = sc[precise_n..].iter().copied().fold(f32::INFINITY, f32::min);
                    if min_p.is_finite() && min_b.is_finite() {
                        if let Some(m) = rerank_memo.as_deref_mut() {
                            if m.min_precise.is_none() {
                                m.min_precise = Some(min_p);
                                m.min_backfill = Some(min_b);
                            }
                        }
                    }
                }
            }
        }
        // Observational memo certificate: when this round's scoring genuinely
        // floored rows, remember the precise window so later rounds — whose
        // small bridge batches score exactly — still certify the cascade the
        // backfill rows were born in.
        if exec_wide_window.is_some() {
            if let Some(m) = rerank_memo.as_deref_mut() {
                if m.wide_precise_window.is_none() {
                    m.wide_precise_window = exec_wide_window;
                }
            }
        }
        if let Some(sc) = inferred {
            for (seq, (min_pos, s)) in missing.iter().zip(sc.iter()).enumerate() {
                // Synthetic-backfill inversion guard: a genuinely new
                // passage (an L4 bridge) whose real logit does not beat the
                // precise head is clamped strictly below the backfill tail —
                // weak bridges can never evict direct RRF candidates the
                // original cascade would itself have floored. Genuinely
                // strong bridges (s >= min_precise) keep their real score
                // and legitimately enter the head.
                let mut v = *s;
                if let Some((min_p, min_b)) = clamp_envelope {
                    // Truth-verified structured query-seed bridges are
                    // exempt: their evidence is certified by the M3.6-C
                    // truth pipeline itself, so noisy cross-encoder logits
                    // and the synthetic-backfill clamp must never starve
                    // them on multi-hop L4 reads. Unverified/non-query-seed
                    // bridges keep the clamp exactly — weak Bridge B hits
                    // still cannot evict direct RRF candidates.
                    let is_structured = structured.is_some_and(|ctx| {
                        ctx.bridges.contains_key(&view.candidates[contexts[*min_pos].0].passage_id)
                    });
                    if v < min_p && !is_structured {
                        v = min_b - 0.01 - (seq + 1) as f32 * 1e-4;
                    }
                }
                base_scores[*min_pos] = Some(v);
                if let Some(m) = rerank_memo.as_deref_mut() {
                    m.scores.insert(view.candidates[contexts[*min_pos].0].passage_id.clone(), v);
                }
            }
            for ((i, _), base) in contexts.iter().zip(base_scores.iter()) {
                let mut v = base.unwrap_or(f32::MIN);
                if let Some(w) = temporal_window.as_ref().filter(|w| cfg.top_k > 3 || w.kind != "relative_months") {
                    let occ = view
                        .candidates
                        .iter()
                        .find(|c| c.passage_id == rows[*i].passage_id)
                        .map(|c| c.occurred_at.clone())
                        .unwrap_or_default();
                    if !occ.is_empty() && temporal_in_window(&occ, w) {
                        v += temporal_boost;
                    }
                }
                v += recency_bonus.get(i).copied().unwrap_or(0.0);
                scores.insert(*i, v);
            }
        }
        // Honest failure semantics: when inference fails wholesale (and no
        // memoized genuine scores survive), the scores map is empty — there
        // IS no cross-encoder ordering. Emit nothing and fall back to the
        // documented no-reranker selection instead of sorting meaningless
        // f32::MIN noise and certifying it as reranking in the trace. With a
        // healthy model the map is always populated, so the frozen path is
        // bit-identical.
        if !scores.is_empty() {
            for (i, _) in &contexts {
                scored.push((*i, scores.get(i).cloned().unwrap_or(f32::MIN)));
            }
            scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            for (i, s) in &scored {
                debug.rerank_scores.push((rows[*i].passage_id.clone(), *s));
            }
            let order: Vec<usize> = scored.into_iter().map(|(i, _)| i).collect();
            if let Some(f) = debug.funnel.as_mut() {
                f.reranked_ids = order.iter().map(|&idx| rows[idx].passage_id.clone()).collect();
                f.rerank_ran = true;
                // The precise-window certificate is pure execution truth,
                // reported by the scoring backend itself: the wide cascade
                // sets it exactly when rows were synthetically floored, exact
                // scoring never does. A memoized certificate from an earlier
                // cascade round survives onto the funnel because the backfill
                // rows joined this round were floored under that window.
                f.wide_precise_window = exec_wide_window.or_else(|| rerank_memo.as_deref().and_then(|m| m.wide_precise_window));
            }
            rerank_order = Some(order);
        }
    }

    let multipart = if cfg.top_k >= 2 { crate::search::multipart::detect(query) } else { None };

    // Complementary selection: keep the best BM25 candidate, then add the
    // candidate with the largest weighted marginal coverage of query terms not
    // already covered. When no candidate adds a term, fill by original rank.
    // Extraction as a closure is not cosmetics: authority-loser resolution
    // must rerun selection over the loser-free pool BEFORE acceptance, so the
    // winner is substituted and acceptance evaluates the final passage set
    // rather than one built partly from retired evidence.
    let do_selection = |eligible: &[usize], rerank_order: &Option<Vec<usize>>| -> Vec<usize> {
    let want = cfg.top_k.min(eligible.len());
    let mut selected: Vec<usize> = Vec::new();
    // Distinct truth-resolved claims are never redundant evidence: two
    // structured-bridge candidates provenance-attributed by the L4 traversal
    // are independent factual claims even when template-shaped article text
    // makes them token-near-duplicates. At corpus scale, prize/award
    // terminals across independent chains routinely share Jaccard >= 0.7, so
    // unmodified near-duplicate suppression makes multi-terminal evidence
    // (paired/triple comparisons, conflict branches, temporal revisions)
    // structurally undeliverable. The exemption applies ONLY to pairs where
    // BOTH passages are structured bridges: non-L4 queries carry no
    // structured context at all, so non-multihop selection is bit-identical.
    let both_structured = |a: usize, b: usize| -> bool {
        let Some(ctx) = structured else { return false };
        let (Some(ma), Some(mb)) = (
            ctx.bridges.get(&view.candidates[a].passage_id),
            ctx.bridges.get(&view.candidates[b].passage_id),
        ) else {
            return false;
        };
        // Distinct claims only (M6): the exemption exists because distinct
        // truth-resolved claims are independent evidence even when template
        // text makes them token-near-duplicates. Same-seed, same-depth,
        // non-conflicted pairs with identical supporting claim tuples carry no
        // such independence guarantee — two near-identical statements of the
        // same (subject, predicate, object) claim ARE the redundancy Jaccard
        // suppression exists to filter, so they dedup like unstructured
        // passages. Mirrored directional claims ("Alice manages Carol" vs
        // "Carol manages Alice") share seed/depth/non-conflicted metadata yet
        // carry distinct claim signatures and remain protected.
        // Additionally, greedy bypass fires only when L4 bridge discovery
        // actually admitted at least one passage of the pair: two passages
        // already co-resident in `l3_top[..3]` were never reshaped by bridge
        // admission, so their greedy order stays bit-identical to legacy L3.
        (ma.admitted || mb.admitted)
            && (ma.seed_entity_id != mb.seed_entity_id
                || ma.conflicted
                || mb.conflicted
                || ma.hop_depth != mb.hop_depth
                || ma.claim_signatures != mb.claim_signatures)
    };
    let same_claim_bridge_dup = |a: usize, b: usize| -> bool {
        let Some(ctx) = structured else { return false };
        let (Some(ma), Some(mb)) = (
            ctx.bridges.get(&view.candidates[a].passage_id),
            ctx.bridges.get(&view.candidates[b].passage_id),
        ) else {
            return false;
        };
        !ma.conflicted
            && !mb.conflicted
            && ma.seed_entity_id == mb.seed_entity_id
            && ma.hop_depth == mb.hop_depth
            && ma.claim_signatures == mb.claim_signatures
    };
    if let Some(order) = rerank_order {
        // Slots 1..want-1: greedy cross-encoder order with Jaccard >= 0.7
        // diversity skip. Final slot: highest-scored remaining candidate that
        // adds at least one uncovered query term if any exist (hybrid
        // coverage slot, predeclared); otherwise next cross-encoder candidate.
        let mut covered = std::collections::BTreeSet::new();
        // Per-revision diversity cap (conversational/multi-hop mode only —
        // top_k = 3 factual gates stay bit-identical): overlapping windows
        // mean one session can fill every slot with near-duplicate chunks,
        // starving cross-session evidence. Pass 1 admits at most max_per_rev
        // passages per revision; over-cap candidates are skipped here and
        // naturally backfilled by the final fill pass below in rerank order.
        let diversity_mode = cfg.top_k > 3;
        let max_per_rev: usize = crate::search::plan::planned_max_per_rev(query, cfg.top_k);
        let mut rev_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        // Structural multi-part questions reserve the best available evidence
        // for each clause before ordinary greedy filling. This is query-shape
        // driven (never top_k flipping): a clause-A crowd-out cannot make the
        // clause-B answer invisible merely because it reranks below several
        // near-duplicates of clause A.
        if let Some(mp) = &multipart {
            for clause_terms in &mp.clauses {
                if selected.len() >= want {
                    break;
                }
                // Choose the strongest clause match, not merely the first
                // passage sharing any incidental framing term. Ties retain
                // exact cross-encoder order.
                let mut best: Option<(usize, usize)> = None;
                for &idx in order.iter() {
                    if selected.contains(&idx) {
                        continue;
                    }
                    let hits = clause_terms.iter().filter(|t| term_present(t, &candidate_texts[idx].1)).count();
                    if hits == 0 {
                        continue;
                    }
                    let dup = selected
                        .iter()
                        .any(|&sel| token_jaccard(&candidate_texts[sel].1, &candidate_texts[idx].1) >= 0.7 && !both_structured(sel, idx));
                    if dup {
                        continue;
                    }
                    if diversity_mode && rev_counts.get(&view.candidates[idx].revision).copied().unwrap_or(0) >= max_per_rev {
                        continue;
                    }
                    if best.map(|(_, best_hits)| hits > best_hits).unwrap_or(true) {
                        best = Some((idx, hits));
                    }
                }
                if let Some((idx, _)) = best {
                    if diversity_mode {
                        *rev_counts.entry(view.candidates[idx].revision.clone()).or_insert(0) += 1;
                    }
                    for t in &terms {
                        if term_present(t, &candidate_texts[idx].1) {
                            covered.insert(t.clone());
                        }
                    }
                    selected.push(idx);
                }
            }
        }
        // Entity-balanced structured bridge reservation (L4 multi-hop only —
        // `structured` is None on legacy search and L0-L3 so every mechanic
        // here is inert outside the L4 re-evaluation, and top_k <= 3 factual
        // gates are bit-identical):
        //   1. Direct seed grounding first: each primary query seed keeps its
        //      top direct (non-bridge) candidate in the top slots, so hop-1
        //      grounding is never crowded out by bridge evidence.
        //   2. Entity-balanced bridge slots: exactly one reserved structured
        //      bridge per seed, ordered within each seed bucket by the
        //      cross-encoder, capped so direct evidence is never evicted.
        //   3. Ordinary cross-encoder fill (below) plus the hybrid coverage
        //      slot complete the selection exactly as before.
        if cfg.top_k > 3 {
            if let Some(ctx) = structured {
                let reserve_cap = want.saturating_sub(1);
                let seed_order: Vec<String> = {
                    let mut v: Vec<String> = Vec::new();
                    for (seed, _) in &ctx.seed_mentions {
                        if !v.contains(seed) {
                            v.push(seed.clone());
                        }
                    }
                    for meta in ctx.bridges.values() {
                        if !v.contains(&meta.seed_entity_id) {
                            v.push(meta.seed_entity_id.clone());
                        }
                    }
                    v.sort();
                    v
                };
                let admit = |idx: usize, selected: &mut Vec<usize>, rev_counts: &mut std::collections::HashMap<String, usize>, covered: &mut std::collections::BTreeSet<String>| -> bool {
                    let dup = selected
                        .iter()
                        .any(|&sel| token_jaccard(&candidate_texts[sel].1, &candidate_texts[idx].1) >= 0.7 && !both_structured(sel, idx));
                    if dup || selected.contains(&idx) {
                        return false;
                    }
                    if diversity_mode && rev_counts.get(&view.candidates[idx].revision).copied().unwrap_or(0) >= max_per_rev {
                        return false;
                    }
                    if diversity_mode {
                        *rev_counts.entry(view.candidates[idx].revision.clone()).or_insert(0) += 1;
                    }
                    for t in &terms {
                        if term_present(t, &candidate_texts[idx].1) {
                            covered.insert(t.clone());
                        }
                    }
                    selected.push(idx);
                    true
                };
                // (1) direct seed grounding preservation.
                for (seed, mentions) in &ctx.seed_mentions {
                    if selected.len() >= reserve_cap {
                        break;
                    }
                    if mentions.iter().all(|m| m.split_whitespace().next().is_none()) {
                        continue;
                    }
                    let already = selected.iter().any(|&sel| {
                        matches_any_mention(mentions, &candidate_texts[sel].1)
                    });
                    if already {
                        continue;
                    }
                    let _seed = seed;
                    // Chain-root preference (M5): when the seed's hop-1
                    // direct evidence includes the ACTIVE chain-root link —
                    // the hop-1 passage whose object entity genuinely led to
                    // depth >= 2 chain evidence — prefer it over arbitrary
                    // hop-1 hub noise. A 12-fact hub entity otherwise
                    // delivers whichever noise membership the cross-encoder
                    // scored highest as its "direct grounding", while the
                    // one passage the chain actually passes through drops.
                    for prefer_root in [true, false] {
                        let mut found = false;
                        for &idx in order.iter() {
                            // Depth >= 2 bridges are never direct grounding, but
                            // a depth-1 candidate IS the seed's hop-1 direct
                            // evidence (the membership/link support itself) —
                            // preserving it here means the bridge reservation
                            // below falls through to the deep terminal exactly
                            // as the hop separation intends.
                            let meta = ctx.bridges.get(&view.candidates[idx].passage_id);
                            if meta.is_some_and(|m| m.hop_depth >= 2) {
                                continue;
                            }
                            if prefer_root && !meta.is_some_and(|m| m.chain_root) {
                                continue;
                            }
                            if matches_any_mention(mentions, &candidate_texts[idx].1)
                                && admit(idx, &mut selected, &mut rev_counts, &mut covered)
                            {
                                found = true;
                                break;
                            }
                        }
                        if found {
                            break;
                        }
                    }
                }
                // (2) round-robin entity-balanced bridge slots. Within each
                // seed bucket bridges order by (cross-encoder score, then
                // discovery priority DESC, hop_depth ASC, passage_id ASC) —
                // the exact deterministic ordering the spec pins.
                let ce_pos: std::collections::HashMap<usize, usize> = order.iter().enumerate().map(|(pos, &idx)| (idx, pos)).collect();
                let mut per_seed: std::collections::HashMap<&str, Vec<usize>> = std::collections::HashMap::new();
                for &idx in order.iter() {
                    let pid = &view.candidates[idx].passage_id;
                    if let Some(meta) = ctx.bridges.get(pid) {
                        per_seed.entry(meta.seed_entity_id.as_str()).or_default().push(idx);
                    }
                }
                for list in per_seed.values_mut() {
                    // Hop tier dominates: indirect multi-hop bridges (deep
                    // chain terminals first) ALWAYS outrank hop-1 passages
                    // inside the reservation — a hop-1 passage merely
                    // re-mentioning the query entity (hub noise fact or the
                    // link evidence itself, typically already pooled as
                    // direct grounding) must never consume the seed's single
                    // reserved slot ahead of the truth-verified hop-2/hop-3
                    // terminal the question actually requires. Cross-encoder
                    // order breaks ties strictly WITHIN the same hop tier.
                    list.sort_by(|&a, &b| {
                        let pa = ce_pos.get(&a).copied().unwrap_or(usize::MAX);
                        let pb = ce_pos.get(&b).copied().unwrap_or(usize::MAX);
                        let ma = ctx.bridges.get(&view.candidates[a].passage_id).expect("meta");
                        let mb = ctx.bridges.get(&view.candidates[b].passage_id).expect("meta");
                        mb.hop_depth.cmp(&ma.hop_depth)
                            .then(pa.cmp(&pb))
                            .then(mb.priority.cmp(&ma.priority))
                            .then(view.candidates[a].passage_id.cmp(&view.candidates[b].passage_id))
                    });
                }
                // Exactly ONE reserved bridge per seed — the spec pins "up
                // to 1 highest-ranked structured bridge per query seed
                // entity": multi-round reservation would let weakly-scored
                // redundant bridges leapfrog genuinely-scored direct
                // evidence, defeating the wide-cascade inversion guard the
                // reservation itself is exempt from. Already-selected top
                // entries (the hop-1 link passage typically arrives as
                // direct evidence) fall through to the seed's next bridge.
                for seed in &seed_order {
                    if selected.len() >= reserve_cap {
                        break;
                    }
                    let Some(list) = per_seed.get(seed.as_str()) else { continue };
                    let mut seed_reserved = 0usize;
                    for &idx in list.iter() {
                        if selected.contains(&idx) {
                            continue;
                        }
                        if admit(idx, &mut selected, &mut rev_counts, &mut covered) {
                            seed_reserved += 1;
                            // Exactly one reserved bridge per seed — EXCEPT
                            // conflict branches: when the truth pipeline
                            // surfaces both sides of an unresolved
                            // contradiction as structured evidence, silently
                            // settling on the cross-encoder's preferred branch
                            // is a truth-integrity failure, so a second
                            // conflicted branch may reserve alongside the
                            // first. Non-conflicted redundancy never benefits.
                            let first_conflicted = ctx.bridges.get(&view.candidates[idx].passage_id).is_some_and(|m| m.conflicted);
                            if !(first_conflicted && seed_reserved < 2) {
                                break;
                            }
                        }
                    }
                }
            }
        }
        // Chain-completeness fill (M5): spare slots complete partial chains
        // before generic cross-encoder filling can spend them on unlinked
        // decoys. A hop-3 chain whose terminal reserved its seed's single
        // bridge slot still needs the hop-2 intermediate for the shipped
        // evidence to reconstruct the reasoning path — truth-verified,
        // already-attributed, and strictly preferable to an unrelated
        // distractor that merely reranks well. Bounded by the same slot
        // budget as ordinary filling (want - 1) and restricted to seeds
        // already represented in the selection, so this pass can never
        // crowd out direct evidence for a chain the selection never
        // committed to — and it is inert outside L4 structured context
        // exactly like the reservation above.
        if cfg.top_k > 3 {
            if let Some(ctx) = structured {
                let mut max_depth_by_seed: std::collections::HashMap<&str, u8> = std::collections::HashMap::new();
                for &sel in &selected {
                    if let Some(meta) = ctx.bridges.get(&view.candidates[sel].passage_id) {
                        max_depth_by_seed
                            .entry(meta.seed_entity_id.as_str())
                            .and_modify(|d| *d = (*d).max(meta.hop_depth))
                            .or_insert(meta.hop_depth);
                    }
                }
                if max_depth_by_seed.values().any(|&d| d >= 3) {
                    let mut intermediates: Vec<usize> = order
                        .iter()
                        .filter(|&&idx| {
                            !selected.contains(&idx)
                                && ctx.bridges.get(&view.candidates[idx].passage_id).is_some_and(|m| {
                                    // True chain intermediates only: strictly
                                    // shallower than an already-selected
                                    // deeper terminal for the same seed (e.g.
                                    // hop-2 links for a selected hop-3 chain).
                                    // Sibling facts at the same max depth are
                                    // NOT intermediates and must never jump
                                    // ahead of higher-scored direct evidence.
                                    m.hop_depth >= 2
                                        && max_depth_by_seed
                                            .get(m.seed_entity_id.as_str())
                                            .is_some_and(|&max_d| m.hop_depth < max_d)
                                })
                        })
                        .copied()
                        .collect();
                    // Deepest-first within the same chain-completion intent:
                    // terminals before intermediates mirrors the reservation
                    // ordering, so partial chains complete tail-inward.
                    intermediates.sort_by(|&a, &b| {
                        let ma = ctx.bridges.get(&view.candidates[a].passage_id).expect("meta");
                        let mb = ctx.bridges.get(&view.candidates[b].passage_id).expect("meta");
                        mb.hop_depth.cmp(&ma.hop_depth).then(view.candidates[a].passage_id.cmp(&view.candidates[b].passage_id))
                    });
                    for idx in intermediates {
                        if selected.len() >= want.saturating_sub(1) || selected.len() >= want {
                            break;
                        }
                        let dup = selected
                            .iter()
                            .any(|&sel| token_jaccard(&candidate_texts[sel].1, &candidate_texts[idx].1) >= 0.7 && !both_structured(sel, idx));
                        if dup {
                            continue;
                        }
                        if diversity_mode && !rev_cap_admits(&mut rev_counts, &view.candidates[idx].revision, max_per_rev) {
                            continue;
                        }
                        for t in &terms {
                            if term_present(t, &candidate_texts[idx].1) {
                                covered.insert(t.clone());
                            }
                        }
                        selected.push(idx);
                    }
                }
            }
        }
        for &idx in order.iter() {
            if selected.len() >= want.saturating_sub(1) || selected.len() >= want {
                break;
            }
            let dup = selected
                .iter()
                .any(|&sel| token_jaccard(&candidate_texts[sel].1, &candidate_texts[idx].1) >= 0.7 && !both_structured(sel, idx));
            if !dup && !selected.contains(&idx) {
                if diversity_mode && !rev_cap_admits(&mut rev_counts, &view.candidates[idx].revision, max_per_rev) {
                    continue;
                }
                for t in &terms {
                    if term_present(t, &candidate_texts[idx].1) {
                        covered.insert(t.clone());
                    }
                }
                selected.push(idx);
            }
        }
        if selected.len() < want {
            let mut pick: Option<usize> = None;
            for &idx in order.iter() {
                if selected.contains(&idx) {
                    continue;
                }
                let adds = terms.iter().any(|t| !covered.contains(t) && term_present(t, &candidate_texts[idx].1));
                if adds {
                    pick = Some(idx);
                    break;
                }
            }
            if let Some(idx) = pick {
                selected.push(idx);
            }
            for &idx in order.iter() {
                if selected.len() >= want {
                    break;
                }
                if !selected.contains(&idx) {
                    // Near-duplicate suppression is a selection invariant,
                    // not a greedy-pass nicety — scoped to chain evidence
                    // only. The brute-force fill preserves legacy behavior for
                    // ordinary pool pairs so non-bridge parity stays
                    // bit-identical at every tier. For pairs where BOTH
                    // passages are truth-verified chain evidence, same-claim
                    // near-duplicates cannot re-enter through the back door
                    // (M6), while distinct-claim pairs — including mirrored
                    // directional claims ("Alice manages Carol" vs "Carol
                    // manages Alice") — survive.
                    if structured.is_some()
                        && selected.iter().any(|&sel| {
                            token_jaccard(&candidate_texts[sel].1, &candidate_texts[idx].1) >= 0.7
                                && same_claim_bridge_dup(sel, idx)
                        })
                    {
                        continue;
                    }
                    selected.push(idx);
                }
            }
        }
        // No re-sorting: the cross-encoder IS the ranking. The selected
        // indices refer to the fused candidate array, so a numeric sort here
        // would silently restore BM25/fused order and discard the rerank
        // order the greedy pass just applied — top-passage designation,
        // top-coverage acceptance inputs, hit ranks and citation order all
        // follow the cross-encoder, as documented.
    } else if want > 0 {
        match promoted {
            Some(idx) if date_scores[eligible[0]] <= 0.0 && idx != eligible[0] => {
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
            _ => {
                selected.push(eligible[0]);
            }
        }
        let mut covered = std::collections::BTreeSet::new();
        for &sel_idx in &selected {
            for t in &terms {
                if term_present(t, &candidate_texts[sel_idx].1) {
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
                let marginal: f64 = terms.iter()
                    .filter(|t| !covered.contains(*t) && term_present(t, &candidate_texts[idx].1))
                    .map(|t| weight_of(t))
                    .sum();
                if marginal > 0.0 && best.map(|(_, b)| marginal > b).unwrap_or(true) {
                    best = Some((idx, marginal));
                }
            }
            let next = match best {
                Some((idx, _)) => idx,
                None => *eligible.iter().find(|idx| !selected.contains(idx)).unwrap(),
            };
            for t in &terms {
                if term_present(t, &candidate_texts[next].1) {
                    covered.insert(t.clone());
                }
            }
            selected.push(next);
        }
        // Fallback order is the original BM25/fused rank order — intended
        // here because no cross-encoder opinion exists to preserve.
        selected.sort_unstable();
    }
    selected
    };
    let selection_timer = crate::profiling::timer(crate::profiling::Stage::Selection);
    let mut selected: Vec<usize> = do_selection(&eligible, &rerank_order);

    // Authority-loser resolution BEFORE acceptance, iterated to a FIXED
    // POINT. Each pass seeds claim keys from the current selection, retires
    // newly-seen lower-authority losers from the pool, and reselects — but
    // reselection can admit passages whose claim keys no prior selection
    // seeded, and those claims carry losers of their own. A single pass
    // therefore still let acceptance evaluate evidence the final pass would
    // retire. The loop terminates because every continuing iteration retires
    // at least one NEW revision from a finite pool; at fixpoint no selected
    // claim introduces unresolved losers, so acceptance below evaluates
    // exactly the passage set the answer ships and no post-acceptance loser
    // removal ever happens. Rerank scores are positional over the candidate
    // array, so filtering the order vectors costs no second cross-encoder
    // pass however many iterations run.
    let mut authority_losers: std::collections::HashSet<String> = std::collections::HashSet::new();
    loop {
        let ids: Vec<String> = selected.iter().map(|idx| candidate_texts[*idx].0.clone()).collect();
        let (_conflicted, losers) = conflicting_revisions(&ids, &view.candidates);
        let new_losers: Vec<String> = losers.iter().filter(|l| !authority_losers.contains(*l)).cloned().collect();
        if new_losers.is_empty() {
            break;
        }
        for l in new_losers {
            authority_losers.insert(l);
        }
        let keeps = |idx: usize| !authority_losers.contains(&view.candidates[idx].revision);
        let filtered_eligible: Vec<usize> = eligible.iter().cloned().filter(|&i| keeps(i)).collect();
        let filtered_order: Option<Vec<usize>> = rerank_order
            .as_ref()
            .map(|o| o.iter().cloned().filter(|&i| keeps(i)).collect());
        if filtered_eligible.is_empty() {
            selected = Vec::new();
            break;
        }
        selected = do_selection(&filtered_eligible, &filtered_order);
    }

    drop(selection_timer);

    let passage_texts: Vec<(String, Vec<String>)> = selected.iter()
        .map(|idx| (candidate_texts[*idx].0.clone(), candidate_texts[*idx].1.clone()))
        .collect();

    // L4 chain evidence: every structured bridge passage plus each query
    // seed's direct grounding (full stemmed mention token match). When the
    // adaptive ladder re-evaluated at L4 with a non-empty structured
    // context, this set is exactly the evidence the truth pipeline connects
    // to the query seeds.
    let chain_evidence_set: Option<std::collections::HashSet<String>> = structured.and_then(|ctx| {
        if !ctx.multihop_intent || (ctx.bridges.is_empty() && ctx.seed_mentions.is_empty()) {
            // Chain-aware acceptance is a multihop invariant: non-multihop
            // reads escalated to L4 (uncovered conjunctive clauses, starved
            // list/preference shapes) are answered by direct evidence whose
            // information need is NOT the chain — scoping their coverage or
            // excluding their verdicts by chain connectivity would veto
            // legitimate direct answers. With no chain context every
            // measurement is bit-identical to the pre-chain-aware pipeline.
            // The set is constructed whenever the router says MultiHop AND
            // the seed witness resolved graph presence — even with zero
            // admitted bridges — because broken-chain abstention must be
            // monotonic: it can never depend on whether an unrelated
            // passage happened to enter the bridge set (M3).
            return None;
        }
        let mut set: std::collections::HashSet<String> = ctx.bridges.keys().cloned().collect();
        for (_seed, mentions) in &ctx.seed_mentions {
            for cand in &view.candidates {
                let toks: Vec<String> = cand.index_text.split_whitespace().map(String::from).collect();
                if matches_any_mention(mentions, &toks) {
                    set.insert(cand.passage_id.clone());
                }
            }
        }
        Some(set)
    });
    // Chain-scoped coverage: a multihop question's information need IS the
    // chain — coverage contributed by chain-disconnected noise (an unrelated
    // distractor incidentally sharing "prize"/"performance" stems, a wrong
    // chain's direct matching nothing but the query's framing) is not
    // evidence for the answer and must not count toward acceptance. At
    // corpus scale the entity mentions alone (Ignacio Ostrow is rare and
    // IDF-heavy) plus one noisy decoy otherwise carry a broken-chain query
    // over the coverage threshold with zero relevant evidence. Scoped to
    // the chain-connected subset of the selection; the full selection still
    // ships to the caller and feeds every typed check — only the coverage
    // measurement is chain-aware. Inert without an L4 structured context,
    // so non-multihop and pre-L4 evaluation are bit-identical.
    let coverage_texts: Vec<(String, Vec<String>)> = match &chain_evidence_set {
        Some(set) if !set.is_empty() => {
            let scoped: Vec<(String, Vec<String>)> = passage_texts
                .iter()
                .filter(|(pid, _)| set.contains(pid))
                .cloned()
                .collect();
            if scoped.is_empty() { passage_texts.clone() } else { scoped }
        }
        _ => passage_texts.clone(),
    };

    let framing = framing_stems();
    let total = terms.len() as f64;
    let mut union_matched = std::collections::BTreeSet::new();
    for (_, tokens) in &coverage_texts {
        for t in &terms {
            if term_present(t, tokens) {
                union_matched.insert(t.clone());
            }
        }
    }
    // Framing words never appear in decisive evidence; typed verification
    // carries their sufficiency. They count as covered for coverage math only.
    for t in &terms {
        if framing.contains(t.as_str()) {
            union_matched.insert(t.clone());
        }
    }
    let union_coverage = union_matched.len() as f64 / total;
    let top_coverage = coverage_texts
        .first()
        .map(|(_, tokens)| terms.iter().filter(|t| term_present(t, tokens) || framing.contains(t.as_str())).count() as f64 / total)
        .unwrap_or(0.0);
    debug.unmatched_terms.retain(|t| !framing.contains(t.as_str()));
    debug.union_coverage = union_coverage;
    debug.top_coverage = top_coverage;

    // IDF-weighted coverage: rare query terms weigh more; terms absent from the
    // corpus entirely weigh the most and can never be covered. Missing-evidence
    // questions hinge on critical detail terms the corpus does not contain, so
    // their weighted coverage stays low.
    {
        let weight = |t: &str| -> f64 { weight_of(t) };
        let total_w: f64 = terms.iter().map(|t| weight(t)).sum();
        if total_w > 0.0 {
            let mut union_w = 0.0;
            let mut unmatched = Vec::new();
            for t in &terms {
                let hit_any = coverage_texts.iter().any(|(_, tokens)| term_present(t, tokens));
                if hit_any || framing.contains(t.as_str()) {
                    union_w += weight(t);
                } else {
                    unmatched.push(t.clone());
                }
            }
            unmatched.retain(|t| !framing.contains(t.as_str()));
            debug.unmatched_terms = unmatched;
            debug.idf_union_coverage = union_w / total_w;
            // Squared-weight variant: emphasizes rare critical terms further.
            let total_w2: f64 = terms.iter().map(|t| weight(t).powi(2)).sum();
            if total_w2 > 0.0 {
                let union_w2: f64 = terms.iter()
                    .filter(|t| coverage_texts.iter().any(|(_, tokens)| term_present(t, tokens)))
                    .map(|t| weight(t).powi(2)).sum();
                debug.idf2_union_coverage = union_w2 / total_w2;
            }
            if let Some((_, tokens0)) = passage_texts.first() {
                let top_w: f64 = terms.iter().filter(|t| term_present(t, tokens0)).map(|t| weight(t)).sum();
                debug.idf_top_coverage = top_w / total_w;
            }
        }
    }

    // Acceptance decision (issue #163): extracted into accept::decide so every
    // rule records the sentence span it relied on. Verbatim text of the
    // selected passages is loaded here for sentence-level evidence analysis;
    // ranking and selection above are unaffected.
    let mut verbatim_by_id: std::collections::HashMap<String, (String, String)> = std::collections::HashMap::new();
    for (pid, _) in &passage_texts {
        let row: (String, String) = view
            .candidates
            .iter()
            .find(|c| &c.passage_id == pid)
            .map(|c| (c.text.clone(), c.section.clone()))
            .unwrap_or_default();
        verbatim_by_id.insert(pid.clone(), row);
    }
    let selected_full: Vec<(String, String, String, Vec<String>)> = passage_texts.iter()
        .map(|(pid, tokens)| {
            let (text, section) = verbatim_by_id.get(pid).cloned().unwrap_or_default();
            (pid.clone(), text, section, tokens.clone())
        })
        .collect();
    debug.selected = passage_texts.iter().map(|(pid, _)| pid.clone()).collect();
    if let Some(f) = debug.funnel.as_mut() {
        f.selected_ids = debug.selected.clone();
    }

    // M2 phase 2: assemble guard-scanning pool context — passages that entered
    // the fused pool but were not selected. Disqualifying epistemic evidence
    // (rejection/exemption/indecision) anywhere in this pool blocks waiver.
    let mut pool_context: Vec<(String, String, String, Vec<String>)> = Vec::new();
    {
        let selected_ids: std::collections::BTreeSet<String> =
            passage_texts.iter().map(|(pid, _)| pid.clone()).collect();
        for c in view.candidates.iter().take(16) {
            if selected_ids.contains(&c.passage_id) || pool_context.len() >= 12 {
                continue;
            }
            // Candidates carry their verbatim text directly — resolving through
            // verbatim_by_id would yield empty strings for unselected passages
            // and blind the epistemic guards.
            if c.text.is_empty() {
                continue;
            }
            let toks = crate::search::stemmed_tokens(&c.text);
            pool_context.push((c.passage_id.clone(), c.text.clone(), c.section.clone(), toks));
        }
    }

    // Query terms that name a source subject are not measured properties.
    let mut subject_query_terms = std::collections::BTreeSet::new();
    for (_, title) in &view.sources {
        for t in title_subject_terms(title) {
            if terms.contains(&t) {
                subject_query_terms.insert(t);
            }
        }
    }

    let quantity = quantity_question(query);
    let quantity_unit_missing = quantity && terms.iter().any(|t| exact_number_unit(t))
        && terms.iter().filter(|t| exact_number_unit(t)).any(|t| !passage_texts.iter().any(|(_, tokens)| term_present(t, tokens)));
    let any_numeric = passage_texts.iter().any(|(_, tokens)| tokens.iter().any(|t| numeric_token(t)));
    // Cue-aware coverage (experiment B): state/transition questions often use
    // cue vocabulary the evidence expresses with different words ("verified"
    // vs "deployed ... passed"). A question cue term counts as covered when a
    // class-compatible cue appears in the selected passages.
    if cfg.transition_check || cfg.proposition_check {
        if let Some(required) = accept::cue_class_of(&terms) {
            let all_tokens: Vec<String> = passage_texts.iter().flat_map(|(_, t)| t.clone()).collect();
            let mut adjusted = debug.unmatched_terms.clone();
            adjusted.retain(|t| {
                let is_cue = accept::VERIFY_CUES.contains(&t.as_str())
                    || accept::PROPOSE_CUES.contains(&t.as_str())
                    || accept::ATTEMPT_CUES.contains(&t.as_str())
                    || accept::TRANSITION_CUES.contains(&t.as_str());
                if !is_cue {
                    return true;
                }
                let class_of_stem = |stem: &str| -> Option<&'static str> {
                    if accept::VERIFY_CUES.contains(&stem) { Some("verify") }
                    else if accept::PROPOSE_CUES.contains(&stem) { Some("propose") }
                    else if accept::ATTEMPT_CUES.contains(&stem) { Some("attempt") }
                    else if accept::TRANSITION_CUES.contains(&stem) { Some("transition") }
                    else { None }
                };
                let compat = accept::VERIFY_CUES.iter().chain(accept::PROPOSE_CUES.iter()).chain(accept::ATTEMPT_CUES.iter()).chain(accept::TRANSITION_CUES.iter())
                    .any(|cue| all_tokens.iter().any(|tok| tok == cue) && class_of_stem(cue).map(|c| accept::class_satisfies(required, c)).unwrap_or(false));
                !compat
            });
            if adjusted.len() < debug.unmatched_terms.len() {
                let total_w: f64 = terms.iter().map(|t| weight_of(t)).sum();
                if total_w > 0.0 {
                    let union_w: f64 = terms.iter()
                        .filter(|t| !adjusted.contains(*t) && coverage_texts.iter().any(|(_, tokens)| term_present(t, tokens)) || !adjusted.contains(*t) && accept::VERIFY_CUES.iter().chain(accept::PROPOSE_CUES.iter()).chain(accept::ATTEMPT_CUES.iter()).chain(accept::TRANSITION_CUES.iter()).any(|c| c == t))
                        .map(|t| weight_of(t))
                        .sum();
                    debug.idf_union_coverage = union_w / total_w;
                    debug.unmatched_terms = adjusted;
                }
            }
        }
    }

    let input = accept::DecideInput {
        query,
        terms: &terms,
        subject_terms: &subject_query_terms,
        passages: &selected_full,
        idf_union_coverage: debug.idf_union_coverage,
        union_coverage,
        top_coverage,
        min_idf_union_coverage: cfg.min_idf_union_coverage,
        min_union_coverage: cfg.min_union_coverage,
        min_top_coverage: cfg.min_top_coverage,
        quantity_question: quantity,
        quantity_unit_missing,
        any_numeric_token: any_numeric,
        quantity_binding: cfg.quantity_binding,
        dense_support: passage_texts.iter().any(|(pid, _)| {
            view.candidates.iter().any(|c| c.passage_id == *pid && c.dense_rank.is_some())
        }),
        transition_check: cfg.transition_check || cfg.proposition_check,
        proposition_check: cfg.proposition_check,
        context_chain: cfg.context_chain,
        action_check: cfg.action_check,
        skip_qa_verifier: skip_qa_verifier(cfg),
        chain_evidence: chain_evidence_set.as_ref(),
        pool_context: &pool_context,
    };
    let acceptance_timer = crate::profiling::timer(crate::profiling::Stage::Acceptance);
    let mut trace = accept::decide(&input);
    // Chain-completion invariant for wh-extractive multihop reads: the
    // extractive question shape ("what prize did the group that X performs
    // with earn?") asks for the object at the END of the entity chain — by
    // construction nothing at hop 1 can answer it, or the query would never
    // have been multihop-routed. When the L4 context witnesses seed graph
    // presence (the seeds resolved against fact-derived entities at all)
    // yet the selection carries NO depth >= 2 chain-connected evidence, the
    // chain is broken in the world the truth pipeline can see, and any
    // acceptance rests on chain-disconnected surface noise — at corpus
    // scale a wrong-chain direct plus one lexical decoy otherwise covers
    // enough stems to pass the coverage gates outright. Entity resolution
    // against the fact-derived index is the exact scope delimiter: corpora
    // whose extraction never wrote seed facts produce no witness and the
    // invariant stays inert, so sparsely-extracted conversational reads are
    // unaffected. Compare/structural multihop frames are not wh-extractive
    // and never enter this path.
    // Chain-completion is enforced by the acceptance mechanism itself, not
    // by a blunt shape veto (M2): wh-extractive multihop reads measure
    // coverage over chain-connected evidence only, and extractive verdicts
    // resting outside the chain are excluded — so a broken chain abstains
    // because its noise genuinely fails coverage and verification, while a
    // legitimate one-hop comparison whose answer IS the chain-connected
    // direct evidence (both seeds' hop-1 facts about the shared object)
    // passes on exactly that evidence. The earlier depth>=2-in-selection
    // veto could not tell those apart: it vetoed answerable one-hop
    // comparisons routed MultiHop and simultaneously over-vetoed partial
    // chains whose depth-2 evidence was real but irrelevant. What remains
    // here is the observational record of chain completeness in the trace.
    if trace.decision == "ok" {
        if let Some(ctx) = structured {
            if ctx.multihop_intent && !ctx.seed_mentions.is_empty() && crate::accept::qa_extractive_question(query) {
                let deep_evidence = selected.iter().any(|&idx| {
                    ctx.bridges.get(&view.candidates[idx].passage_id).is_some_and(|m| m.hop_depth >= 2)
                });
                if !deep_evidence {
                    trace.reasons.push(
                        "multihop chain note: wh-extractive question accepted without depth>=2 chain evidence in selection (chain-scoped coverage and verdicts satisfied)".to_string(),
                    );
                }
            }
        }
    }
    drop(acceptance_timer);
    let abstain = trace.decision != "ok";
    debug.trace = trace;
    let hits = super::select_hits::build_hits(view, &passage_texts, cfg.top_k);

    // Conflict status only — losers were resolved to a fixed point BEFORE
    // acceptance, so there is no post-acceptance retirement pass at all:
    // nothing the answer ships can be removed after acceptance evaluated it.
    let (conflicted, _loser_revs) = conflicting_revisions(
        &hits.iter().map(|h| h.passage_id.clone()).collect::<Vec<_>>(),
        &view.candidates,
    );

    // Structural invariant: ok can never ship an empty passage list. Loser
    // retirement before acceptance already reselects and re-evaluates, but if
    // every survivor is nevertheless retired — or the pool itself was nothing
    // but losers — the honest answer is insufficient context, not a vacuous
    // ok. This guard is deliberately unreachable in the common path; it is
    // the load-bearing wall for exactly the envelope the review reproduced.
    if hits.is_empty() {
        return (empty("insufficient_context"), debug);
    }

    if abstain {
        if !cfg.include_abstained_passages {
            return (empty("insufficient_context"), debug);
        }
        if let Some(f) = debug.funnel.as_mut() {
            f.delivered_ids = hits.iter().map(|h| h.passage_id.clone()).collect();
        }
        return (SearchResponse {
            status: "insufficient_context".to_string(),
            query: query.to_string(),
            passages: hits,
            confidence: "insufficient_context".to_string(),
            top_margin: None,
            effective_time: as_of.to_string(),
            qa_margin: None,
            idf_union_coverage: None,
            qa_passages: None,
            abstention_reasons: debug.trace.reasons.clone(),
            execution: None,
            completeness: None,
        }, debug);
    }

    if let Some(f) = debug.funnel.as_mut() {
        f.delivered_ids = hits.iter().map(|h| h.passage_id.clone()).collect();
    }
    (super::select_finish::finish_response(query, hits, conflicted, &debug, as_of), debug)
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
