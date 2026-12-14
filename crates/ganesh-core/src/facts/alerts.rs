//! Superseded- and stale-premise alerting: deterministic pairing of
//! outdated premises against their current replacement at read time, plus
//! the zero-LLM query-time match that decides whether a given query actually
//! references the outdated premise. Alerting is derived state only — it
//! never feeds back into truth resolution.

use std::collections::{HashMap, HashSet};

use crate::store::RevisionMeta;

use super::truth::{dominance_key, fact_evidence_citations, logical_slot, valid_time_contains, AssertionReadout};
use super::FactRow;

/// One captured superseded-premise alert pair, resolved during the locked
/// snapshot phase. Query matching itself is pure and happens in `rank`.
pub(crate) struct AlertPairCapture {
    pub superseded_fact_id: String,
    pub subject: String,
    pub predicate: String,
    pub superseded_object: String,
    pub superseded_valid_from: String,
    pub superseded_valid_until: Option<String>,
    pub superseded_citations: Vec<String>,
    pub current_fact_id: String,
    pub current_object: String,
    pub current_valid_from: String,
    pub current_citations: Vec<String>,
    pub reason: String,
}

/// Superseded-premise alert pairs, pointwise in as_of and scope-safe.
/// A row valid at as_of — including a singleton stamped chain-level
/// "superseded" whose interval still CONTAINS as_of — is truth at as_of,
/// never an outdated premise. Scope rules mirror belief visibility: in
/// scoped reads only compatible rows pair; in unscoped reads rows pair
/// strictly within their durable claim_slot so a scoped belief never
/// cross-contaminates another scope's alerts. Private or revoked
/// premises are invisible here exactly as everywhere else.
pub(crate) fn collect_alert_pairs(
    facts: &[FactRow],
    evidence_ok: &HashMap<String, bool>,
    evaluation: &super::edges::EdgeEvaluation,
    readout: &AssertionReadout,
    eligible: &HashMap<String, RevisionMeta>,
    scope: &str,
    as_of_epoch: i64,
) -> Vec<AlertPairCapture> {
// Superseded-premise alert pairs, pointwise in as_of and scope-safe.
// A row valid at as_of — including a singleton stamped chain-level
// "superseded" whose interval still CONTAINS as_of — is truth at as_of,
// never an outdated premise. Scope rules mirror belief visibility: in
// scoped reads only compatible rows pair; in unscoped reads rows pair
// strictly within their durable claim_slot so a scoped belief never
// cross-contaminates another scope's alerts. Private or revoked
// premises are invisible here exactly as everywhere else.
let scope_visible = |row: &FactRow| {
    scope.is_empty() || row.scope.is_empty() || row.scope.eq_ignore_ascii_case(scope)
};
let active_at_asof = |row: &FactRow| {
    valid_time_contains(row, as_of_epoch)
        && matches!(super::truth::BeliefStatus::parse(&row.status), Some(super::truth::BeliefStatus::Active | super::truth::BeliefStatus::Conflicted | super::truth::BeliefStatus::Superseded))
        && evidence_ok.get(&row.fact_id).copied().unwrap_or(false)
};
let mut active_slots: HashMap<(String, String, String), Vec<&FactRow>> = HashMap::new();
for fact in facts.iter() {
    if fact.slot_cardinality == "single" && scope_visible(fact) && active_at_asof(fact) {
        active_slots.entry(logical_slot(fact)).or_default().push(fact);
    }
}
let mut pairs = Vec::new();
for fact in facts.iter() {
    if fact.slot_cardinality != "single" || !evidence_ok.get(&fact.fact_id).copied().unwrap_or(false) {
        continue;
    }
    if !scope_visible(fact) {
        continue;
    }
    // Rows valid at as_of are current truth at as_of, never outdated
    // premises — regardless of their chain-level status stamp.
    if active_at_asof(fact) {
        continue;
    }
    // Future facts are not superseded at all: their interval has not
    // even started at as_of, so there is nothing to warn about.
    if fact.valid_from_epoch > as_of_epoch {
        continue;
    }
    let winners: Vec<&&FactRow> = active_slots
        .get(&logical_slot(fact))
        .map(|rows| {
            rows.iter()
                .filter(|row| {
                    row.fact_id != fact.fact_id
                        // Unscoped reads pair strictly within the durable
                        // claim_slot: cross-scope pairings would leak one
                        // scope's truth maintenance into another's alerts.
                        && (!scope.is_empty() || row.claim_slot == fact.claim_slot)
                })
                .collect()
        })
        .unwrap_or_default();
    // Winner selection mirrors belief dominance exactly: scope specificity
    // breaks ties the same way resolve_visible_beliefs does, so a scoped
    // correction sharing valid_from with the unscoped base row is the
    // current truth in its own scope's alerts.
    let Some(winner) = winners.iter().max_by_key(|row| (dominance_key(row, scope), row.fact_id.as_str())) else {
        continue;
    };
    // A premise is outdated only when its replacement is not older than
    // the premise itself (or the row was explicitly corrected) — a
    // future-dated belief can never retroactively supersede the past.
    if fact.valid_from_epoch > winner.valid_from_epoch && !evaluation.corrected.contains(&fact.fact_id) {
        continue;
    }
    // A superseded row whose object identity matches the current winner
    // is not an outdated premise — the belief content is current truth
    // again (interrupted-validity restoration), so pairing it would cry
    // wolf on every correct answer.
    if super::object_identity_key(fact.object_entity_id.as_deref(), &fact.object_text)
        == super::object_identity_key(winner.object_entity_id.as_deref(), &winner.object_text)
    {
        continue;
    }
    let superseded_citations = fact_evidence_citations(fact, readout, eligible);
    let current_citations = fact_evidence_citations(winner, readout, eligible);
    if superseded_citations.is_empty() || current_citations.is_empty() {
        continue;
    }
    pairs.push(AlertPairCapture {
        superseded_fact_id: fact.fact_id.clone(),
        subject: fact.subject_entity_id.clone(),
        predicate: fact.predicate.clone(),
        superseded_object: fact.object_text.clone(),
        superseded_valid_from: fact.valid_from.clone(),
        superseded_valid_until: Some(winner.valid_from.clone()),
        superseded_citations,
        current_fact_id: winner.fact_id.clone(),
        current_object: winner.object_text.clone(),
        current_valid_from: winner.valid_from.clone(),
        current_citations,
        reason: if evaluation.stale_premises.contains(&fact.fact_id) {
            "stale_dependency".to_string()
        } else {
            "superseded_premise".to_string()
        },
    });
}
    pairs
}

/// Zero-LLM stale-premise interception. An alert fires only when the query
/// explicitly references the outdated premise: either the exact object
/// text, or every distinguishing content term of the superseded object
/// that does not appear in the current replacement. Querying about the
/// current value alone therefore never emits a spurious alert, and pairs
/// were captured strictly from caller-eligible citation-backed facts.
pub(crate) fn match_stale_premise_alerts(
    pairs: &[AlertPairCapture],
    query: &str,
    entity_hit_ids: &HashSet<String>,
    secondary_entity_hit_ids: &HashSet<String>,
    names: &HashMap<String, String>,
) -> Vec<super::StalePremiseAlert> {
    let query_tokens = super::query::phrase_tokens(query);
    // Subject scoping: when the query names any caller-visible entity, the
    // premise it references is THAT subject's belief — superseded rows of
    // other subjects are noise and must not alert. Subject-free premise
    // queries ("who still lives in Paris?") hit no entity and retain
    // object-only matching across all subjects.
    let subject_scoped = !entity_hit_ids.is_empty() || !secondary_entity_hit_ids.is_empty();
    let mut alerts = Vec::new();
    for pair in pairs {
        if subject_scoped
            && !entity_hit_ids.contains(&pair.subject)
            && !secondary_entity_hit_ids.contains(&pair.subject)
        {
            continue;
        }
        let old_tokens = super::query::phrase_tokens(&pair.superseded_object);
        if old_tokens.is_empty() {
            continue;
        }
        let exact = super::query::phrase_contained(&query_tokens, &old_tokens);
        // Stemmed comparison on both sides: a term only counts as
        // distinguishing when its stem is absent from the replacement, and a
        // natural query inflection ("allow" for "allows") still matches.
        let stemmed = |tokens: &[String]| -> HashSet<String> {
            tokens.iter().map(|t| crate::search::tokenize::stem_token(t)).collect()
        };
        let new_stems = stemmed(&super::query::phrase_tokens(&pair.current_object));
        let query_stems = stemmed(&query_tokens);
        let distinguishing: Vec<String> = old_tokens
            .iter()
            .filter(|token| token.len() >= 3 && !new_stems.contains(&crate::search::tokenize::stem_token(token)))
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let strong = !distinguishing.is_empty()
            && distinguishing.iter().all(|token| query_stems.contains(&crate::search::tokenize::stem_token(token)));
        if exact || strong {
            alerts.push(super::StalePremiseAlert {
                superseded_fact_id: pair.superseded_fact_id.clone(),
                subject: names.get(&pair.subject).cloned().unwrap_or_else(|| pair.subject.clone()),
                predicate: pair.predicate.clone(),
                superseded_object: pair.superseded_object.clone(),
                superseded_valid_from: pair.superseded_valid_from.clone(),
                superseded_valid_until: pair.superseded_valid_until.clone(),
                superseded_citations: pair.superseded_citations.clone(),
                current_fact_id: pair.current_fact_id.clone(),
                current_object: pair.current_object.clone(),
                current_valid_from: pair.current_valid_from.clone(),
                current_citations: pair.current_citations.clone(),
                reason: pair.reason.clone(),
            });
        }
    }
    alerts
}
