//! Tier exit verdicts — pure functions over evaluation output, shared by
//! every driver round so the escalation contract lives in exactly one place.

use crate::search::{CorpusView, RetrievalConfig, SearchDebug};
use crate::types::{ExecutionOutcome, ExecutionStep, ExecutionTier, SearchResponse};

pub(crate) enum Verdict {
    Satisfied(String),
    Escalate(String),
}

pub(crate) fn cap_step(tier: ExecutionTier) -> ExecutionStep {
    ExecutionStep { tier, outcome: ExecutionOutcome::Capped, reason: "max_tier_reached".to_string() }
}

pub(crate) fn l0_verdict(view: &CorpusView, resp: &SearchResponse, debug: &SearchDebug, cfg: &RetrievalConfig) -> Verdict {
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
        let mut lexical: Vec<&crate::search::CandidateRow> = view.candidates.iter().filter(|c| c.lexically_matched).collect();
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

pub(crate) fn escalate_reason(resp: &SearchResponse, coverage: f64, floor: f64) -> String {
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

/// L1 corroboration verdict (K1): an entity/temporal targeted lookup may
/// only certify what real corroboration supports — never an unchanged
/// ambiguous lexical pool. Returns the satisfaction reason when the exit is
/// legitimate, or the escalation reason otherwise.
/// H4 claim relevance, tightened to predicate alignment (S1): the fact's
/// stemmed predicate words (split on `_`/`-`/non-alphanumeric) must overlap
/// at least one non-entity content term of the query. Object-text overlap
/// is NOT sufficient for L1 early-exit certification — a fact like
/// (Alice, asked_about, "where Ben lives") shares object words with the
/// query yet asserts nothing about where Alice lives. Object-grounded
/// candidates stay in the pool so L2/L3 still evaluate them; only the L1
/// early exit demands predicate alignment. Domain-general — no predicate
/// tables, purely lexical-claim overlap.
/// U1: the grammatical role a clear directional wh-question assigns to the
/// matched entity. Purely structural detection over closed-class function
/// words (auxiliaries/copulas) — zero content-verb dictionaries.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum RoleConstraint {
    /// Not a clear directional question — predicate alignment only.
    None,
    /// Active wh-object/adjunct ("Where does Alice live?", "Who did Alice
    /// hire?"): the query entity is the grammatical SUBJECT — only facts
    /// whose subject is a query entity may corroborate.
    RequireSubject,
    /// Active wh-subject ("Who hired Alice?", "Who founded Acme?"): the
    /// query entity is the grammatical OBJECT — only facts whose object is
    /// a query entity may corroborate.
    RequireObject,
    /// Passive or otherwise unclassifiable directional shape — fail closed
    /// so the ladder escalates to L2/L3 neural disambiguation.
    FailClosed,
}

/// Detect the directional role constraint from the raw query and the
/// matched entity mention surface forms (normalized). Structural scan of
/// the token span between the wh-word and the first entity mention:
/// - any `was`/`were` in the query → passive ambiguity → fail closed;
/// - any copula (`is`/`are`/`am`) before the mention → copular, direction
///   undecidable → fail closed;
/// - any auxiliary (`did`/`does`/`do`/`has`/`have`/`had`/`will`/`would`/
///   `can`/`could`) before the mention → inversion: the entity is the
///   subject of the clause → RequireSubject;
/// - otherwise the predicate verb precedes the entity mention with no
///   inversion → the entity is the object/adjunct → RequireObject.
pub(crate) fn directional_role_constraint(query: &str, mention_norms: &[String]) -> RoleConstraint {
    let tokens: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_ascii_lowercase())
        .collect();
    if tokens.len() < 2 || !matches!(tokens[0].as_str(), "who" | "whom" | "what" | "where" | "when") {
        return RoleConstraint::None;
    }
    if tokens.iter().any(|t| t == "was" || t == "were") {
        return RoleConstraint::FailClosed;
    }
    // Earliest entity mention start position (token index) and its width.
    let mut mention_span: Option<(usize, usize)> = None;
    for norm in mention_norms {
        let words: Vec<&str> = norm.split_whitespace().collect();
        if words.is_empty() || words.len() > tokens.len() {
            continue;
        }
        for start in 0..=(tokens.len() - words.len()) {
            if tokens[start..start + words.len()].iter().map(String::as_str).eq(words.iter().copied()) {
                let better = mention_span.is_none_or(|(pos, _)| start < pos);
                if better {
                    mention_span = Some((start, words.len()));
                }
                break;
            }
        }
    }
    let Some((mention_start, _width)) = mention_span else {
        return RoleConstraint::None;
    };
    const AUX: [&str; 10] = ["did", "does", "do", "has", "have", "had", "will", "would", "can", "could"];
    let pre: &[String] = &tokens[1..mention_start.min(tokens.len())];
    if pre.iter().any(|t| t == "is" || t == "are" || t == "am") {
        return RoleConstraint::FailClosed;
    }
    if pre.iter().any(|t| AUX.contains(&t.as_str())) {
        return RoleConstraint::RequireSubject;
    }
    if !pre.is_empty() {
        return RoleConstraint::RequireObject;
    }
    RoleConstraint::FailClosed
}

pub(crate) fn claim_relevant(
    evidence: &crate::facts::graph_read::TargetedEvidence,
    non_entity_terms: &std::collections::HashSet<String>,
    query: &str,
    mention_norms: &[String],
    matched_entities: &std::collections::HashSet<String>,
) -> bool {
    if non_entity_terms.is_empty() {
        // T3: fail CLOSED. No claim content beyond the entity mention
        // itself means there is nothing to discriminate with — for an
        // open-ended entity query ("Who is Alice?") ANY fact would
        // otherwise corroborate, letting an arbitrary decoy certify an
        // ambiguous pool at L1. Escalate to L2/L3 instead.
        return false;
    }
    // U1: directional role safety — for clear directional questions the
    // corroborating fact must place the query entity in the grammatically
    // correct role. "Who hired Alice?" is answered by (X, hired, Alice) —
    // never by (Alice, hired, Ben), however well the predicate aligns.
    match directional_role_constraint(query, mention_norms) {
        RoleConstraint::FailClosed => return false,
        RoleConstraint::RequireSubject => {
            if !matched_entities.contains(&evidence.subject_entity_id) {
                return false;
            }
        }
        RoleConstraint::RequireObject => {
            let Some(object) = evidence.object_entity_id.as_deref() else { return false };
            if !matched_entities.contains(object) {
                return false;
            }
        }
        RoleConstraint::None => {}
    }
    let pred_text: String = evidence
        .predicate
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    for t in crate::search::tokenize::stemmed_tokens(&pred_text) {
        if non_entity_terms.contains(&t) {
            return true;
        }
    }
    false
}

// The query/mention/entity-id triple is passed flat rather than bundled
// because every caller already holds them as separate locals; same
// precedent as the retrieval-wide helpers.
#[allow(clippy::too_many_arguments)]
pub(crate) fn l1_corroboration(
    view: &CorpusView,
    resp: &SearchResponse,
    temporal_window: Option<&crate::temporal::TemporalWindow>,
    l1_targeted_pids: &std::collections::HashSet<String>,
    l1_targeted_evidence: &[crate::facts::graph_read::TargetedEvidence],
    l1_non_entity_terms: &std::collections::HashSet<String>,
    query: &str,
    l1_matched_mentions: &[String],
    l1_matched_entities: &std::collections::HashSet<String>,
) -> Result<(), String> {
    let Some(top1) = resp.passages.first() else {
        return Err("no_targeted_corroboration".to_string());
    };
    // Temporal corroboration: the selected top-1 falls inside the window —
    // and, exactly like the entity branch, the window must not certify an
    // ambiguous lexical tie: multiple competitive head hits inside the same
    // window mean the temporal filter does not disambiguate either.
    if let Some(w) = temporal_window {
        let in_window = |occurred: &str| crate::search::temporal_in_window(occurred, w);
        let top_in = view.candidates.iter().any(|c| c.passage_id == top1.passage_id && in_window(&c.occurred_at));
        if !top_in {
            return Err("no_targeted_corroboration".to_string());
        }
        let head_in_window = view
            .candidates
            .iter()
            .filter(|c| c.lexically_matched && c.bm_rank <= 1 && in_window(&c.occurred_at))
            .count();
        if head_in_window > 1 {
            return Err("ambiguous_margin".to_string());
        }
        return Ok(());
    }
    // Zero entity/temporal hits at all: an ordinary lexical hit is never an
    // "entity_temporal_direct_hit" — escalate unconditionally.
    if l1_targeted_pids.is_empty() {
        return Err("no_targeted_corroboration".to_string());
    }
    // U1(a): L1 NEVER overrides a multi-passage lexical competition.
    // Directional or partial-graph rivalries ("Alice hired Ben" vs "Carol
    // hired Alice") are exactly what the neural cross-encoder exists to
    // disambiguate — the entity early-exit is reserved for unambiguous
    // singleton lookups and zero-lexical targeted rescues.
    let lexical_count = view.candidates.iter().filter(|c| c.lexically_matched).count();
    if lexical_count > 1 {
        return Err("ambiguous_margin".to_string());
    }
    // Entity corroboration: the selected top-1 is itself grounded by an
    // effective entity fact, AND targeting uniquely prefers it over every
    // rival in the competitive lexical head.
    if !l1_targeted_pids.contains(&top1.passage_id) {
        return Err("no_targeted_corroboration".to_string());
    }
    // H4/S1: corroboration must be claim-relevant. A fact grounding the
    // top-1 only corroborates when its stemmed predicate tokens overlap
    // the query's non-entity content terms — (Alice, likes, Paris) can
    // never authorize answering "Where does Alice live?".
    let relevant_on = |pid: &str| {
        l1_targeted_evidence
            .iter()
            .any(|e| e.passage_id == pid && claim_relevant(e, l1_non_entity_terms, query, l1_matched_mentions, l1_matched_entities))
    };
    if !relevant_on(&top1.passage_id) {
        return Err("no_targeted_corroboration".to_string());
    }
    let head: Vec<&crate::search::CandidateRow> = view
        .candidates
        .iter()
        .filter(|c| c.lexically_matched && c.bm_rank <= 1)
        .collect();
    let head_relevant = head.iter().filter(|c| relevant_on(&c.passage_id)).count();
    if head_relevant > 1 {
        // Targeting does not disambiguate: multiple competitive hits carry
        // claim-relevant grounding — escalate rather than pick a winner.
        return Err("ambiguous_margin".to_string());
    }
    // L0's prior lexical ambiguity is exactly what the corroboration
    // resolves: the entity fact uniquely preferring the selected passage
    // over every non-targeted rival IS the disambiguation signal. When the
    // head contains no second targeted competitor, the preference is unique
    // even where L0 could not separate the raw lexical tie.
    Ok(())
}
