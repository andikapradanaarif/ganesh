//! Token-budgeted entity-profile packing, relevance filtering and
//! evidence-gap gating (M4-A). Everything here is deterministic, zero-dep and
//! makes no model-provider calls: the pipeline consumes already-authorized,
//! already-scored profile candidates and decides which whole items survive
//! into the rendered `entity_profiles` JSON. Truth resolution is never
//! repeated or altered — resolve truth once, rank and present it many ways.
//!
//! The subtractive exclusion filters (`exclude_fact_ids`, `exclude_citations`)
//! are applied ONLY over caller-visible authorized candidates, strictly after
//! truth resolution and visibility: a foreign or nonexistent id/token can
//! never match anything, so the packing counters are oracle-free by
//! construction — they cannot leak the existence of any row the caller could
//! not already read.

use super::profile::{EntityProfile, EntityProfileCategory, EntityProfileItem, EntityProfileResponse};
use crate::search::plan::{plan_query, QueryIntent};

/// Deterministic zero-dependency token estimator calibrated for JSON
/// envelopes plus English text. The exact formula, by construction O(N),
/// monotone in concatenation and independent of platform/locale:
///
/// - Maximal runs of ASCII-alphanumeric characters of length `n` contribute
///   `n.div_ceil(4)` tokens — approximating BPE subword splitting on ordinary
///   words (4–5 chars/token in English) and on 24-char hex citation tokens
///   (exactly 6 tokens each).
/// - Maximal runs of non-whitespace punctuation/symbol characters of length
///   `m` contribute `m.div_ceil(2)` tokens — structural JSON punctuation
///   (`":"`, `","`, brackets) prices at roughly half a token per character,
///   matching observed BPE behavior on serialization noise.
/// - Whitespace and non-ASCII-alphanumeric bytes inside neither class
///   contribute nothing on their own; they only terminate runs.
///
/// Non-ASCII alphanumeric characters (Unicode letters) are treated as part
/// of alphanumeric runs, one character each — the estimate stays a strict
/// function of the input string with no hidden state.
pub fn estimate_tokens(text: &str) -> usize {
    let mut tokens = 0usize;
    let mut alnum = 0usize;
    let mut punct = 0usize;
    let mut flush = |alnum: &mut usize, punct: &mut usize| {
        if *alnum > 0 {
            tokens += (*alnum).div_ceil(4);
            *alnum = 0;
        }
        if *punct > 0 {
            tokens += (*punct).div_ceil(2);
            *punct = 0;
        }
    };
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            if punct > 0 {
                flush(&mut alnum, &mut punct);
            }
            alnum += 1;
        } else if ch.is_whitespace() {
            flush(&mut alnum, &mut punct);
        } else {
            if alnum > 0 {
                flush(&mut alnum, &mut punct);
            }
            punct += 1;
        }
    }
    flush(&mut alnum, &mut punct);
    tokens
}

/// Typed packing/gating options for one profile request. All fields are
/// additive and optional: a request carrying none of them (`is_active() ==
/// false`) must produce byte-identical output to the legacy unpackced path,
/// with the `packing` summary omitted entirely.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct ProfilePackOptions {
    /// Hard whole-item token budget for the rendered `entity_profiles` JSON.
    /// `Some(0)` deterministically returns an empty packed profile
    /// (`gated_out_budget`) before any SQL work.
    #[serde(default)]
    pub token_budget: Option<usize>,
    /// When true, apply query-intent gating (`should_attach_entity_profile`)
    /// BEFORE doing SQL/ranking work when possible, returning
    /// `gated_out_intent`.
    #[serde(default)]
    pub intent_gate: bool,
    /// When true, require at least one relevant net-new item (not in
    /// `exclude_fact_ids` and carrying at least one citation not in
    /// `exclude_citations`); otherwise gate the entire profile out
    /// (`gated_out_no_evidence_gap`).
    #[serde(default)]
    pub evidence_gap_only: bool,
    /// Caller-already-retrieved fact IDs to exclude from profile output.
    #[serde(default)]
    pub exclude_fact_ids: Vec<String>,
    /// Caller-already-retrieved passage citation tokens used to measure
    /// passage overlap.
    #[serde(default)]
    pub exclude_citations: Vec<String>,
    /// Optional override for the relevance score floor. When `None` and
    /// packing/gating is active, use the intent-calibrated default floor.
    #[serde(default)]
    pub min_relevance: Option<f64>,
}

impl ProfilePackOptions {
    pub fn is_active(&self) -> bool {
        self.token_budget.is_some()
            || self.intent_gate
            || self.evidence_gap_only
            || !self.exclude_fact_ids.is_empty()
            || !self.exclude_citations.is_empty()
            || self.min_relevance.is_some()
    }
}

/// Observability report for one packed profile response. Additive-only on
/// the wire: present exactly when the caller requested packing/gating.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct ProfilePackingSummary {
    pub token_budget: Option<usize>,
    pub estimated_tokens: usize,
    pub serialized_bytes: usize,
    pub intent: String,
    /// "attached" | "gated_out_intent" | "gated_out_no_evidence_gap" |
    /// "gated_out_budget" | "gated_out_empty"
    pub gate_decision: String,
    pub candidates_total: usize,
    pub dropped_by_fact_dedup: usize,
    pub dropped_by_relevance: usize,
    pub dropped_by_passage_overlap: usize,
    pub dropped_by_budget: usize,
    pub items_kept: usize,
    pub net_new_items_kept: usize,
}

pub fn intent_name(intent: QueryIntent) -> &'static str {
    match intent {
        QueryIntent::Single => "single",
        QueryIntent::ListOrCount => "list_or_count",
        QueryIntent::MultiHop => "multi_hop",
        QueryIntent::Temporal => "temporal",
        QueryIntent::CurrentState => "current_state",
        QueryIntent::PreferenceInference => "preference_inference",
    }
}

/// One fully-authorized, fully-scored profile candidate — the pipeline input.
/// Assembly data is carried whole so packing never needs to touch the store
/// or re-resolve truth.
#[derive(Debug, Clone)]
pub(crate) struct PackItem {
    pub entity: String,
    pub entity_id: String,
    pub category: &'static str,
    pub score: f64,
    pub lexical: f64,
    pub dense: f64,
    pub fact_id: String,
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub valid_from: String,
    pub valid_from_epoch: i64,
    pub asserted_at: String,
    pub tags: Vec<String>,
    pub citations: Vec<String>,
}

/// Broad-trait/summary cue detection for the embedder-unavailable exception.
/// Deliberately conservative and deterministic: only explicit aggregate/
/// trait summary phrasing qualifies — never mere topical overlap failure.
fn broad_trait_summary_query(query: &str) -> bool {
    let lower = query.to_ascii_lowercase();
    ["everything", "personality", "tell me about", "describe ", "summarize", "summary of", "what is she like", "what is he like", "what are they like"]
        .iter()
        .any(|cue| lower.contains(cue))
}

/// The intent-calibrated relevance floor. Dense scores in this system are
/// cosine x 6.0 of the bge-small-en-v1.5 embedding against the canonical
/// fact text — WHICH INCLUDES THE SUBJECT ENTITY NAME. That composition
/// matters: the model is heavily anisotropic and the shared subject token
/// dominates, so the measured baseline distribution is far above zero:
///
///   - same-entity unrelated trivia ("camping", "sister birthday",
///     "spreadsheet license", "dentist", "mint tea") vs topical queries:
///     dense 3.2-4.0 across Single/List/Preference query shapes;
///   - genuinely relevant items and zero-lexical paraphrases
///     ("lives in Paris", "apartment in the 7th arrondissement",
///     "adores impressionist art"): dense 4.4-5.0;
///   - cross-entity / entity-free noise: dense 2.0-2.65.
///
/// The thresholds below sit inside the measured separation band: strict
/// tier 4.2 (cos 0.70) admits the weakest measured positive paraphrase
/// (4.41+) while rejecting the strongest measured same-entity trivia
/// (4.00); medium/broad tier 3.9 (cos 0.65) rejects the strongest measured
/// preference-query trivia (3.86) while keeping broader directional
/// evidence for list/aggregate and trait-inference intents. In
/// embedder-unavailable mode the dense component is identically zero, so
/// the unified `lexical >= 1.0 OR dense >= threshold` rule collapses to the
/// lexical-only floor — the only mode-dependent behavior is the
/// broad-trait exception, which applies only when no embedder exists, the
/// query is an explicit trait/summary ask, and NO candidate has any content
/// overlap at all.
pub(crate) fn dense_threshold(intent: QueryIntent) -> f64 {
    match intent {
        QueryIntent::Single | QueryIntent::Temporal | QueryIntent::CurrentState => 4.2,
        QueryIntent::ListOrCount | QueryIntent::MultiHop | QueryIntent::PreferenceInference => 3.9,
    }
}

fn floor_passes(
    intent: QueryIntent,
    item: &PackItem,
    min_relevance: Option<f64>,
    waive_floor: bool,
) -> bool {
    if let Some(floor) = min_relevance {
        return item.score >= floor;
    }
    if waive_floor {
        return true;
    }
    item.lexical >= 1.0 || item.dense >= dense_threshold(intent)
}

/// The empty pre-SQL gated response: constructed without touching the store,
/// shared by the core early-exit path and the REST adapter's lock-free
/// short-circuit so both byte-match.
pub fn gated_pack_response(query: &str, as_of: &str, gate_decision: &str, token_budget: Option<usize>) -> EntityProfileResponse {
    let intent = plan_query(query, 3).intent;
    EntityProfileResponse {
        status: "insufficient_context".to_string(),
        query: query.to_string(),
        entity_profiles: Vec::new(),
        effective_time: as_of.to_string(),
        packing: Some(ProfilePackingSummary {
            token_budget,
            estimated_tokens: 0,
            serialized_bytes: 0,
            intent: intent_name(intent).to_string(),
            gate_decision: gate_decision.to_string(),
            candidates_total: 0,
            dropped_by_fact_dedup: 0,
            dropped_by_relevance: 0,
            dropped_by_passage_overlap: 0,
            dropped_by_budget: 0,
            items_kept: 0,
            net_new_items_kept: 0,
        }),
    }
}

/// Whether the pre-SQL early exit applies: intent-gated-out queries and
/// zero-budget requests never need truth resolution, SQL or ONNX.
pub fn presql_gate_decision(query: &str, options: &ProfilePackOptions) -> Option<&'static str> {
    if options.token_budget == Some(0) {
        return Some("gated_out_budget");
    }
    if options.intent_gate && !crate::search::plan::should_attach_entity_profile(query) {
        return Some("gated_out_intent");
    }
    None
}

/// Canonical category ordering shared with the legacy assembler — packed
/// output must be presentation-identical in shape to unpacked output.
const CATEGORY_ORDER: &[&str] = &[
    "places_travel", "activities_hobbies", "events", "work_projects", "preferences_tools",
    "items_purchases", "people_family", "health_food", "plans_goals", "other",
];

fn item_json(item: &EntityProfileItem) -> String {
    serde_json::to_string(item).unwrap_or_default()
}

/// Render the selected candidates into the final grouped profile structure.
/// Shared verbatim by the budget trial-fit loop and the final assembly so
/// the measured envelope is byte-identical to the emitted one. Assigns
/// ordinal relevance ranks in global selection order and applies
/// display-name disambiguation whenever two distinct surviving entity ids
/// share one display name.
fn render_selected(selected: &[&PackItem]) -> Vec<EntityProfile> {
    // Display-name collision detection across the surviving set.
    let mut name_ids: std::collections::HashMap<&str, std::collections::HashSet<&str>> = std::collections::HashMap::new();
    for item in selected {
        name_ids.entry(item.entity.as_str()).or_default().insert(item.entity_id.as_str());
    }
    let display_for = |entity: &str, entity_id: &str| -> String {
        if name_ids.get(entity).is_some_and(|ids| ids.len() > 1) {
            format!("{entity} [{entity_id}]")
        } else {
            entity.to_string()
        }
    };
    // Group by entity → category, preserving first-seen entity order by
    // sorted entity/id for determinism.
    type EntityGroups<'a> = std::collections::BTreeMap<(String, String), std::collections::HashMap<&'static str, Vec<(usize, &'a PackItem)>>>;
    let mut by_entity: EntityGroups = std::collections::BTreeMap::new();
    for (rank, item) in selected.iter().enumerate() {
        by_entity
            .entry((item.entity.clone(), item.entity_id.clone()))
            .or_default()
            .entry(item.category)
            .or_default()
            .push((rank + 1, item));
    }
    let mut profiles = Vec::new();
    for ((entity, entity_id), cats) in by_entity {
        let mut cat_rows: Vec<(f64, &'static str, Vec<EntityProfileItem>)> = Vec::new();
        for (cat, mut items) in cats {
            let relevance = items.iter().map(|(_, i)| i.score).sum::<f64>();
            items.sort_by(|a, b| a.1.valid_from_epoch.cmp(&b.1.valid_from_epoch).then(a.1.fact_id.cmp(&b.1.fact_id)));
            let rendered = items
                .into_iter()
                .map(|(rank, i)| EntityProfileItem {
                    fact_id: i.fact_id.clone(),
                    subject: i.subject.clone(),
                    predicate: i.predicate.clone(),
                    object: i.object.clone(),
                    valid_from: i.valid_from.clone(),
                    asserted_at: i.asserted_at.clone(),
                    relevance_rank: rank,
                    tags: i.tags.clone(),
                    citations: i.citations.clone(),
                })
                .collect::<Vec<_>>();
            if !rendered.is_empty() {
                cat_rows.push((relevance, cat, rendered));
            }
        }
        cat_rows.sort_by(|a, b| {
            b.0.total_cmp(&a.0).then(
                CATEGORY_ORDER.iter().position(|x| *x == a.1).unwrap_or(99)
                    .cmp(&CATEGORY_ORDER.iter().position(|x| *x == b.1).unwrap_or(99)),
            )
        });
        let categories = cat_rows
            .into_iter()
            .map(|(_, name, items)| EntityProfileCategory { name: name.to_string(), items })
            .collect::<Vec<_>>();
        if !categories.is_empty() {
            profiles.push(EntityProfile {
                entity: display_for(&entity, &entity_id),
                entity_id,
                categories,
            });
        }
    }
    profiles.sort_by(|a, b| a.entity.cmp(&b.entity).then(a.entity_id.cmp(&b.entity_id)));
    profiles
}

fn profiles_json(profiles: &[EntityProfile]) -> String {
    serde_json::to_string(profiles).unwrap_or_default()
}

/// The exact 3-stage packing pipeline over authorized scored candidates.
/// Never truncates item text, never strips or truncates citation tokens:
/// every surviving item is byte-complete.
pub(crate) fn pack_candidates(
    query: &str,
    as_of: &str,
    candidates: Vec<PackItem>,
    max_facts_per_entity: usize,
    options: &ProfilePackOptions,
    dense_available: bool,
) -> EntityProfileResponse {
    let intent = plan_query(query, 3).intent;
    let intent_str = intent_name(intent).to_string();
    let mut summary = ProfilePackingSummary {
        token_budget: options.token_budget,
        estimated_tokens: 0,
        serialized_bytes: 0,
        intent: intent_str,
        gate_decision: String::new(),
        candidates_total: candidates.len(),
        dropped_by_fact_dedup: 0,
        dropped_by_relevance: 0,
        dropped_by_passage_overlap: 0,
        dropped_by_budget: 0,
        items_kept: 0,
        net_new_items_kept: 0,
    };
    let finish = |status: &str, profiles: Vec<EntityProfile>, summary: ProfilePackingSummary| -> EntityProfileResponse {
        EntityProfileResponse {
            status: status.to_string(),
            query: query.to_string(),
            entity_profiles: profiles,
            effective_time: as_of.to_string(),
            packing: Some(summary),
        }
    };

    // ---- Stage 1: fact deduplication + relevance floor, strictly over the
    // caller-visible authorized candidate set. candidates_total was captured
    // BEFORE any exclusion, so exclusion filters cannot reveal foreign facts.
    let exclude_facts: std::collections::HashSet<&str> = options.exclude_fact_ids.iter().map(String::as_str).collect();
    let any_overlap = candidates.iter().any(|c| c.lexical >= 1.0);
    let waive_floor = !dense_available
        && !any_overlap
        && matches!(intent, QueryIntent::ListOrCount | QueryIntent::MultiHop | QueryIntent::PreferenceInference)
        && broad_trait_summary_query(query);
    let mut remaining: Vec<PackItem> = Vec::new();
    for cand in candidates {
        if exclude_facts.contains(cand.fact_id.as_str()) {
            summary.dropped_by_fact_dedup += 1;
            continue;
        }
        if !floor_passes(intent, &cand, options.min_relevance, waive_floor) {
            summary.dropped_by_relevance += 1;
            continue;
        }
        remaining.push(cand);
    }

    // ---- Stage 2: passage-overlap measurement + evidence-gap gate.
    let exclude_cites: std::collections::HashSet<&str> = options.exclude_citations.iter().map(String::as_str).collect();
    let is_net_new = |item: &PackItem| item.citations.iter().any(|c| !exclude_cites.contains(c.as_str()));
    let net_new_count = remaining.iter().filter(|c| is_net_new(c)).count();
    if options.evidence_gap_only {
        if net_new_count == 0 {
            summary.dropped_by_passage_overlap += remaining.len();
            summary.gate_decision = "gated_out_no_evidence_gap".to_string();
            return finish("insufficient_context", Vec::new(), summary);
        }
        if intent != QueryIntent::ListOrCount {
            // Strictly net-new cross-session evidence; list/count keeps
            // passage-covered siblings so multi-occurrence lists are not
            // artificially split (net-new still wins priority in the sort).
            let mut kept = Vec::new();
            for cand in remaining {
                if is_net_new(&cand) {
                    kept.push(cand);
                } else {
                    summary.dropped_by_passage_overlap += 1;
                }
            }
            remaining = kept;
        }
    }

    // ---- Stage 3: deterministic global ordering, whole-item greedy
    // token-budgeted packing, per-entity output cap, final assembly.
    remaining.sort_by(|a, b| {
        (!is_net_new(a))
            .cmp(&(!is_net_new(b)))
            .then(b.score.total_cmp(&a.score))
            .then(b.valid_from_epoch.cmp(&a.valid_from_epoch))
            .then(a.fact_id.cmp(&b.fact_id))
            .then(a.entity_id.cmp(&b.entity_id))
    });
    let max_facts = max_facts_per_entity.clamp(1, 200);
    let mut per_entity: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    let mut selected: Vec<&PackItem> = Vec::new();
    let mut current_tokens = estimate_tokens(&profiles_json(&render_selected(&selected)));
    // Hoist empty-selection render cost out of the loop; the empty structure
    // serializes to `[]`, two chars — deterministic baseline.
    for cand in &remaining {
        let count = per_entity.get(cand.entity_id.as_str()).copied().unwrap_or(0);
        if count >= max_facts {
            continue;
        }
        if let Some(budget) = options.token_budget {
            // Fast lower-bound skip: the item's own token cost alone can only
            // grow inside its entity/category envelope, so when it cannot fit
            // the remaining budget even envelope-free it never will.
            let item_lower = estimate_tokens(&item_json(&EntityProfileItem {
                fact_id: cand.fact_id.clone(),
                subject: cand.subject.clone(),
                predicate: cand.predicate.clone(),
                object: cand.object.clone(),
                valid_from: cand.valid_from.clone(),
                asserted_at: cand.asserted_at.clone(),
                relevance_rank: 1,
                tags: cand.tags.clone(),
                citations: cand.citations.clone(),
            }));
            if current_tokens + item_lower > budget {
                summary.dropped_by_budget += 1;
                continue;
            }
            // Transactional whole-item fit check: trial-render the complete
            // structure with this item added — envelope growth included — and
            // accept only when the WHOLE rendered JSON stays inside budget.
            let mut trial = selected.clone();
            trial.push(cand);
            let trial_tokens = estimate_tokens(&profiles_json(&render_selected(&trial)));
            if trial_tokens > budget {
                summary.dropped_by_budget += 1;
                continue;
            }
            selected = trial;
            current_tokens = trial_tokens;
        } else {
            selected.push(cand);
        }
        per_entity.insert(cand.entity_id.as_str(), count + 1);
    }

    let profiles = render_selected(&selected);
    let rendered = profiles_json(&profiles);
    summary.estimated_tokens = estimate_tokens(&rendered);
    summary.serialized_bytes = rendered.len();
    summary.items_kept = selected.len();
    summary.net_new_items_kept = selected.iter().filter(|c| is_net_new(c)).count();
    let (status, decision) = if summary.items_kept > 0 {
        ("ok", "attached")
    } else if summary.dropped_by_budget > 0 {
        ("insufficient_context", "gated_out_budget")
    } else {
        ("insufficient_context", "gated_out_empty")
    };
    summary.gate_decision = decision.to_string();
    finish(status, profiles, summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimator_is_deterministic_monotone_and_sane() {
        let a = "Alice likes mint tea";
        let b = " every morning";
        assert_eq!(estimate_tokens(a), estimate_tokens(a), "deterministic");
        assert!(estimate_tokens(a) <= estimate_tokens(&format!("{a}{b}")), "monotone in concatenation");
        assert!(estimate_tokens("x") >= 1, "non-zero for content");
        // English sentence: ~4-5 chars/token → 21 chars ≈ 5-6 tokens.
        let sentence = "Alice likes tea";
        let est = estimate_tokens(sentence);
        assert!((3..=8).contains(&est), "sane English estimate {est} for {sentence:?}");
        // A 24-char hex citation token costs exactly 6 tokens.
        assert_eq!(estimate_tokens("0123456789abcdef01234567"), 6);
        // JSON envelope punctuation is priced but dominated by content.
        let jsonish = r#"{"fact_id":"f1","citations":["0123456789abcdef01234567"]}"#;
        let je = estimate_tokens(jsonish);
        assert!((10..=40).contains(&je), "sane JSON estimate {je}");
        // Empty and whitespace-only inputs are zero.
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("   \n\t "), 0);
    }

    #[test]
    fn estimator_monotonicity_holds_piecewise() {
        for (a, b) in [
            ("hello", " world"),
            ("{\"a\":", "\"bcdef\"}"),
            ("tok0123456789abcdef0123456", "7"),
        ] {
            assert!(estimate_tokens(a) <= estimate_tokens(&format!("{a}{b}")), "{a:?} + {b:?}");
            assert!(estimate_tokens(b) <= estimate_tokens(&format!("{a}{b}")), "{a:?} + {b:?}");
        }
    }

    #[test]
    fn options_activity_tracking() {
        assert!(!ProfilePackOptions::default().is_active());
        assert!(ProfilePackOptions { token_budget: Some(0), ..Default::default() }.is_active());
        assert!(ProfilePackOptions { intent_gate: true, ..Default::default() }.is_active());
        assert!(ProfilePackOptions { evidence_gap_only: true, ..Default::default() }.is_active());
        assert!(ProfilePackOptions { exclude_fact_ids: vec!["f".into()], ..Default::default() }.is_active());
        assert!(ProfilePackOptions { exclude_citations: vec!["c".into()], ..Default::default() }.is_active());
        assert!(ProfilePackOptions { min_relevance: Some(1.0), ..Default::default() }.is_active());
    }

    // ---- Pipeline fixtures: fully deterministic synthetic candidates, no
    // store, no embedder. Dense values are written directly into the items.

    #[allow(clippy::too_many_arguments)]
    fn item(fact_id: &str, entity: &str, entity_id: &str, category: &'static str, object: &str,
            lexical: f64, dense: f64, epoch: i64, citations: &[&str]) -> PackItem {
        PackItem {
            entity: entity.to_string(),
            entity_id: entity_id.to_string(),
            category,
            score: lexical + dense,
            lexical,
            dense,
            fact_id: fact_id.to_string(),
            subject: entity.to_string(),
            predicate: "lives_in".to_string(),
            object: object.to_string(),
            valid_from: "2026-01-01".to_string(),
            valid_from_epoch: epoch,
            asserted_at: "2026-01-02".to_string(),
            tags: vec!["residence".to_string()],
            citations: citations.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn packed_items(out: &EntityProfileResponse) -> Vec<&EntityProfileItem> {
        out.entity_profiles.iter().flat_map(|p| p.categories.iter()).flat_map(|c| c.items.iter()).collect()
    }

    /// "Where does Alice live?" — a structural Single-intent query.
    const SINGLE_QUERY: &str = "Where does Alice live?";

    #[test]
    fn relevance_floor_defeats_cat4_trivia_flooding() {
        // The cat4 failure shape: one query-relevant fact already retrieved
        // (excluded) plus a crowd of unrelated entity trivia. Every trivia
        // item must die on the relevance floor — none may fill the budget.
        let mut candidates = vec![item("f-live", "Alice", "e1", "places_travel", "Paris", 1.0, 3.0, 100, &["c-live"])];
        for (i, trivia) in ["camping in the woods", "dog named biscuit", "sister birthday march",
                            "bought a kayak paddle", "mint tea preference", "piano recital practice",
                            "new running shoes", "weekend painting class", "sourdough baking experiment",
                            "office desk plant"].iter().enumerate() {
            candidates.push(item(&format!("f-trivia-{i}"), "Alice", "e1", "activities_hobbies", trivia, 0.0, 0.5, 100 + i as i64, &[&format!("c-trivia-{i}")]));
        }
        let out = pack_candidates(SINGLE_QUERY, "2026-01-15", candidates, 80, &ProfilePackOptions {
            token_budget: Some(600),
            evidence_gap_only: true,
            exclude_fact_ids: vec!["f-live".to_string()],
            exclude_citations: vec![],
            ..Default::default()
        }, true);
        let packing = out.packing.as_ref().unwrap();
        assert_eq!(packing.candidates_total, 11);
        assert_eq!(packing.dropped_by_fact_dedup, 1, "the already-retrieved fact deducts exactly once");
        assert_eq!(packing.dropped_by_relevance, 10, "every unrelated trivia item dies on the floor");
        assert!(out.entity_profiles.is_empty(), "zero filler trivia emitted: {:?}", out.entity_profiles);
        assert_eq!(out.status, "insufficient_context");
        assert!(matches!(packing.gate_decision.as_str(), "gated_out_no_evidence_gap" | "gated_out_empty"), "{}", packing.gate_decision);
    }

    #[test]
    fn dense_thresholds_are_intent_calibrated() {
        // The strict tier (4.2) sits above the broad tier (3.9): dense 4.0
        // passes a preference query but fails single-hop — directional
        // evidence broadens strictly by intent, never by operator mood.
        // Values sit inside the measured bge-small baseline band documented
        // on dense_threshold.
        let pref_query = "What personality traits does Alice value in friends?";
        assert_eq!(crate::search::plan::plan_query(pref_query, 3).intent, crate::search::plan::QueryIntent::PreferenceInference);
        let mk = || vec![item("f1", "Alice", "e1", "preferences_tools", "honesty in friendships", 0.0, 4.0, 100, &["c1"])];
        let pref = pack_candidates(pref_query, "2026-01-15", mk(), 80, &ProfilePackOptions {
            token_budget: Some(600), ..Default::default()
        }, true);
        assert_eq!(pref.packing.as_ref().unwrap().items_kept, 1, "dense 4.0 clears the 3.9 preference floor");
        let single = pack_candidates(SINGLE_QUERY, "2026-01-15", mk(), 80, &ProfilePackOptions {
            token_budget: Some(600), ..Default::default()
        }, true);
        let sp = single.packing.as_ref().unwrap();
        assert_eq!(sp.dropped_by_relevance, 1, "dense 4.0 fails the strict 4.2 single-hop floor");
        assert_eq!(sp.items_kept, 0);
    }

    #[test]
    fn evidence_gap_gates_passage_covered_profiles() {
        // Covered control: every relevant item's citations are already inside
        // exclude_citations — zero evidence gap, whole profile gates out.
        let covered = pack_candidates(SINGLE_QUERY, "2026-01-15", vec![
            item("f1", "Alice", "e1", "places_travel", "Paris", 1.0, 3.0, 100, &["c-shared", "c-other"]),
        ], 80, &ProfilePackOptions {
            token_budget: Some(600),
            evidence_gap_only: true,
            exclude_citations: vec!["c-shared".to_string(), "c-other".to_string()],
            ..Default::default()
        }, true);
        let cp = covered.packing.as_ref().unwrap();
        assert_eq!(cp.gate_decision, "gated_out_no_evidence_gap");
        assert!(covered.entity_profiles.is_empty());
        assert_eq!(cp.dropped_by_passage_overlap, 1);

        // Net-new control: one citation outside the exclusion set — the
        // profile attaches with exactly the net-new evidence.
        let netnew = pack_candidates(SINGLE_QUERY, "2026-01-15", vec![
            item("f1", "Alice", "e1", "places_travel", "Paris", 1.0, 3.0, 100, &["c-shared", "c-fresh"]),
        ], 80, &ProfilePackOptions {
            token_budget: Some(600),
            evidence_gap_only: true,
            exclude_citations: vec!["c-shared".to_string()],
            ..Default::default()
        }, true);
        let np = netnew.packing.as_ref().unwrap();
        assert_eq!(np.gate_decision, "attached");
        assert_eq!(np.net_new_items_kept, 1);
        assert_eq!(netnew.status, "ok");
    }

    #[test]
    fn evidence_gap_drops_covered_siblings_except_list_intent() {
        // Non-list intents carry STRICTLY net-new evidence: the covered
        // sibling drops even though it is relevant.
        let candidates = || vec![
            item("f-new", "Alice", "e1", "places_travel", "Paris", 1.0, 3.0, 100, &["c-fresh"]),
            item("f-covered", "Alice", "e1", "places_travel", "Berlin", 1.0, 2.9, 99, &["c-covered"]),
        ];
        let single = pack_candidates(SINGLE_QUERY, "2026-01-15", candidates(), 80, &ProfilePackOptions {
            token_budget: Some(600), evidence_gap_only: true,
            exclude_citations: vec!["c-covered".to_string()], ..Default::default()
        }, true);
        let sp = single.packing.as_ref().unwrap();
        assert_eq!(sp.dropped_by_passage_overlap, 1, "covered sibling drops on single-hop");
        assert_eq!(sp.items_kept, 1);

        // ListOrCount keeps covered siblings AFTER net-new items so a
        // multi-occurrence count is not artificially split — but net-new
        // still wins priority order.
        let list_query = "Which cities has Alice lived in?";
        assert_eq!(crate::search::plan::plan_query(list_query, 3).intent, crate::search::plan::QueryIntent::ListOrCount);
        let list = pack_candidates(list_query, "2026-01-15", candidates(), 80, &ProfilePackOptions {
            token_budget: Some(600), evidence_gap_only: true,
            exclude_citations: vec!["c-covered".to_string()], ..Default::default()
        }, true);
        let lp = list.packing.as_ref().unwrap();
        assert_eq!(lp.dropped_by_passage_overlap, 0, "list/count keeps covered siblings");
        assert_eq!(lp.items_kept, 2);
        assert_eq!(lp.net_new_items_kept, 1);

        // Fully-covered list control: every occurrence already retrieved —
        // the whole list gates out.
        let all_covered = pack_candidates(list_query, "2026-01-15", candidates(), 80, &ProfilePackOptions {
            token_budget: Some(600), evidence_gap_only: true,
            exclude_citations: vec!["c-covered".to_string(), "c-fresh".to_string()], ..Default::default()
        }, true);
        assert_eq!(all_covered.packing.as_ref().unwrap().gate_decision, "gated_out_no_evidence_gap");
    }

    #[test]
    fn zero_budget_gates_presql_and_empty_budget_decision() {
        assert_eq!(presql_gate_decision(SINGLE_QUERY, &ProfilePackOptions {
            token_budget: Some(0), ..Default::default()
        }), Some("gated_out_budget"));
        let gated = gated_pack_response(SINGLE_QUERY, "2026-01-15", "gated_out_budget", Some(0));
        assert_eq!(gated.status, "insufficient_context");
        assert!(gated.entity_profiles.is_empty());
        let p = gated.packing.as_ref().unwrap();
        assert_eq!(p.gate_decision, "gated_out_budget");
        assert_eq!(p.candidates_total, 0, "pre-SQL: zero store work happened");
    }

    #[test]
    fn intent_gate_short_circuits_profile_free_queries() {
        // A narrow single-fact lookup is structurally profile-free.
        assert_eq!(presql_gate_decision(SINGLE_QUERY, &ProfilePackOptions {
            intent_gate: true, ..Default::default()
        }), Some("gated_out_intent"));
        // An aggregate query passes the gate (no early exit).
        assert_eq!(presql_gate_decision("Which cities has Alice lived in?", &ProfilePackOptions {
            intent_gate: true, ..Default::default()
        }), None);
        let gated = gated_pack_response(SINGLE_QUERY, "2026-01-15", "gated_out_intent", None);
        assert_eq!(gated.packing.as_ref().unwrap().gate_decision, "gated_out_intent");
        assert_eq!(gated.packing.as_ref().unwrap().intent, "single");
    }

    #[test]
    fn whole_item_budget_never_truncates_text_or_citations() {
        // Three relevant net-new items, budget tuned so not all fit: every
        // survivor must be byte-complete with its full citation array, and
        // the measured envelope must respect the budget.
        let candidates = vec![
            item("f1", "Alice", "e1", "places_travel", "Paris the city of lights and long walks", 1.0, 3.0, 100, &["c1", "c1b"]),
            item("f2", "Alice", "e1", "places_travel", "Berlin with its long complicated compound nouns", 1.0, 2.9, 99, &["c2"]),
            item("f3", "Alice", "e1", "places_travel", "Rome", 1.0, 2.8, 98, &["c3", "c3b", "c3c"]),
        ];
        // Measured envelope costs for this fixture: one item ≈ 139 tokens
        // in-envelope, two ≈ 230 — budget 200 admits exactly the first.
        let budget = 200usize;
        let out = pack_candidates(SINGLE_QUERY, "2026-01-15", candidates, 80, &ProfilePackOptions {
            token_budget: Some(budget), ..Default::default()
        }, true);
        let packing = out.packing.as_ref().unwrap();
        assert!(packing.estimated_tokens <= budget, "envelope respects budget: {} > {budget}", packing.estimated_tokens);
        assert!(packing.items_kept >= 1, "smaller items still pack when larger ones overflow");
        assert!(packing.dropped_by_budget >= 1, "overflow items counted");
        for item in packed_items(&out) {
            assert!(!item.citations.is_empty(), "surviving items carry complete citations");
            assert!(item.object.len() >= 4, "object text never truncated: {:?}", item.object);
        }
        // Budget-free control: everything fits.
        let free = pack_candidates(SINGLE_QUERY, "2026-01-15", vec![
            item("f1", "Alice", "e1", "places_travel", "Paris", 1.0, 3.0, 100, &["c1"]),
            item("f2", "Alice", "e1", "places_travel", "Berlin", 1.0, 2.9, 99, &["c2"]),
        ], 80, &ProfilePackOptions { evidence_gap_only: false, min_relevance: Some(0.0), ..Default::default() }, true);
        assert_eq!(free.packing.as_ref().unwrap().items_kept, 2);
    }

    #[test]
    fn display_name_collision_disambiguates_entities() {
        let out = pack_candidates(SINGLE_QUERY, "2026-01-15", vec![
            item("f1", "Paris", "e-paris-fr", "places_travel", " Seine riverbanks", 1.0, 3.0, 100, &["c1"]),
            item("f2", "Paris", "e-paris-tx", "places_travel", " the Texas courthouse", 1.0, 2.9, 99, &["c2"]),
        ], 80, &ProfilePackOptions { min_relevance: Some(0.0), ..Default::default() }, true);
        let names: Vec<&str> = out.entity_profiles.iter().map(|p| p.entity.as_str()).collect();
        assert_eq!(names.len(), 2);
        assert!(names.iter().all(|n| n.contains('[') && n.contains(']')), "colliding display names disambiguated: {names:?}");
        assert!(names.iter().any(|n| n.contains("e-paris-fr")), "{names:?}");
        // Single-entity control: no disambiguation noise.
        let one = pack_candidates(SINGLE_QUERY, "2026-01-15", vec![
            item("f1", "Paris", "e-paris-fr", "places_travel", "Seine", 1.0, 3.0, 100, &["c1"]),
        ], 80, &ProfilePackOptions { min_relevance: Some(0.0), ..Default::default() }, true);
        assert_eq!(one.entity_profiles[0].entity, "Paris");
    }

    #[test]
    fn min_relevance_override_replaces_intent_floor() {
        let candidates = vec![
            item("f1", "Alice", "e1", "places_travel", "Paris", 1.0, 3.0, 100, &["c1"]),
            item("f2", "Alice", "e1", "places_travel", "Berlin", 0.0, 0.2, 99, &["c2"]),
        ];
        // Override at 0.5: the weak item (score 0.2) drops even though the
        // intent floor is irrelevant once the override is set.
        let out = pack_candidates(SINGLE_QUERY, "2026-01-15", candidates.clone(), 80, &ProfilePackOptions {
            min_relevance: Some(0.5), ..Default::default()
        }, true);
        assert_eq!(out.packing.as_ref().unwrap().dropped_by_relevance, 1);
        assert_eq!(out.packing.as_ref().unwrap().items_kept, 1);
        // Override at 0.0: everything survives the floor.
        let open = pack_candidates(SINGLE_QUERY, "2026-01-15", candidates, 80, &ProfilePackOptions {
            min_relevance: Some(0.0), ..Default::default()
        }, true);
        assert_eq!(open.packing.as_ref().unwrap().items_kept, 2);
    }

    #[test]
    fn foreign_exclusion_tokens_match_nothing() {
        // Oracle safety at the pipeline level: exclusion ids/tokens that do
        // not correspond to any caller-visible candidate are indistinguishable
        // from random strings — counters are bit-identical.
        let mk = || vec![item("f1", "Alice", "e1", "places_travel", "Paris", 1.0, 3.0, 100, &["c1"])];
        let foreign = pack_candidates(SINGLE_QUERY, "2026-01-15", mk(), 80, &ProfilePackOptions {
            token_budget: Some(600),
            exclude_fact_ids: vec!["foreign-beta-fact".to_string()],
            exclude_citations: vec!["foreign-beta-citation".to_string()],
            ..Default::default()
        }, true);
        let random = pack_candidates(SINGLE_QUERY, "2026-01-15", mk(), 80, &ProfilePackOptions {
            token_budget: Some(600),
            exclude_fact_ids: vec!["random-nonexistent".to_string()],
            exclude_citations: vec!["random-nonexistent".to_string()],
            ..Default::default()
        }, true);
        assert_eq!(foreign.packing, random.packing, "foreign and random exclusions are indistinguishable");
        assert_eq!(foreign.status, random.status);
        assert_eq!(serde_json::to_string(&foreign.entity_profiles).unwrap(), serde_json::to_string(&random.entity_profiles).unwrap());
    }

    #[test]
    fn broad_trait_exception_applies_only_without_dense_overlap() {
        // Embedder-unavailable broad-trait ask: zero content overlap anywhere,
        // explicit trait phrasing → the floor is waived so entity-matched
        // items survive to the evidence-gap stage.
        let query = "Tell me everything about Alice";
        let mk = || vec![item("f1", "Alice", "e1", "activities_hobbies", "painting landscapes", 0.0, 0.0, 100, &["c1"])];
        let waived = pack_candidates(query, "2026-01-15", mk(), 80, &ProfilePackOptions {
            token_budget: Some(600), ..Default::default()
        }, false);
        assert_eq!(waived.packing.as_ref().unwrap().items_kept, 1, "broad-trait exception waives the lexical floor in lexical-only mode");
        // Same query WITH an embedder: no exception — the unified floor applies.
        let dense_mode = pack_candidates(query, "2026-01-15", mk(), 80, &ProfilePackOptions {
            token_budget: Some(600), ..Default::default()
        }, true);
        assert_eq!(dense_mode.packing.as_ref().unwrap().dropped_by_relevance, 1, "no exception when dense retrieval exists");
        // Non-trait narrow query, lexical-only: floor applies.
        let narrow = pack_candidates(SINGLE_QUERY, "2026-01-15", mk(), 80, &ProfilePackOptions {
            token_budget: Some(600), ..Default::default()
        }, false);
        assert_eq!(narrow.packing.as_ref().unwrap().dropped_by_relevance, 1);
    }

    #[test]
    fn empty_candidate_set_gates_out_empty() {
        let out = pack_candidates(SINGLE_QUERY, "2026-01-15", Vec::new(), 80, &ProfilePackOptions {
            token_budget: Some(600), ..Default::default()
        }, true);
        let p = out.packing.as_ref().unwrap();
        assert_eq!(p.gate_decision, "gated_out_empty");
        assert_eq!(p.candidates_total, 0);
        assert_eq!(out.status, "insufficient_context");
    }

    #[test]
    fn chronological_ordering_and_category_grouping_survive_packing() {
        let out = pack_candidates(SINGLE_QUERY, "2026-01-15", vec![
            item("f-new", "Alice", "e1", "places_travel", "Berlin", 1.0, 3.0, 200, &["c2"]),
            item("f-old", "Alice", "e1", "places_travel", "Paris", 1.0, 2.9, 100, &["c1"]),
        ], 80, &ProfilePackOptions { min_relevance: Some(0.0), ..Default::default() }, true);
        let cat = &out.entity_profiles[0].categories[0];
        let epochs: Vec<&str> = cat.items.iter().map(|i| i.valid_from.as_str()).collect();
        // Presentation is chronological inside the category even though
        // selection priority was relevance-ordered.
        assert_eq!(epochs, vec!["2026-01-01", "2026-01-01"], "same-date fixture control");
        let objects: Vec<&str> = cat.items.iter().map(|i| i.object.as_str()).collect();
        assert_eq!(objects, vec!["Paris", "Berlin"], "epoch 100 precedes epoch 200: {objects:?}");
    }
}
