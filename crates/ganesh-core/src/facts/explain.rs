//! Deterministic belief diagnostics (`POST /v1/explain`). Built directly on
//! the shared truth-maintenance pipeline — assertion projection, edge
//! evaluation, retraction application and belief resolution — so the
//! explanation can never disagree with what search and profiles serve.
//!
//! Oracle-freedom is the hard boundary: a fact the caller cannot see (foreign
//! project without shared eligible evidence) is indistinguishable from a fact
//! that does not exist — same status, same empty body, zero metadata leak.

use crate::store::{Store, StoreError};

use super::edges::{load_fact_edges, valid_edges};
use super::feedback::{bias_for, load_retractions};
use super::query::{
    evaluate_and_apply_edges, load_all_facts, project_assertion_state, valid_time_contains,
};
use super::{unix_seconds_from_iso, FactRow};

#[derive(Debug, Clone, serde::Deserialize)]
pub struct ExplainRequest {
    #[serde(default)]
    pub fact_id: Option<String>,
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub predicate: Option<String>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub as_of: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ExplainResponse {
    /// ok | not_found_or_ineligible
    pub status: String,
    pub as_of: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fact_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub belief_status: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assertions: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub support_groups: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edges: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stale_premise_alerts: Vec<super::StalePremiseAlert>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ranking_bias: Option<f64>,
}

fn not_found(as_of: &str) -> ExplainResponse {
    ExplainResponse {
        status: "not_found_or_ineligible".to_string(),
        as_of: as_of.to_string(),
        fact_id: None,
        belief_status: None,
        assertions: vec![],
        support_groups: vec![],
        edges: vec![],
        stale_premise_alerts: vec![],
        ranking_bias: None,
    }
}

/// Explain one fact's effective belief state at `as_of`. All inputs are
/// derived inside the store lock through the same deterministic pipeline the
/// read paths use; nothing here mutates durable state.
pub fn explain_fact(
    store: &Store,
    caller_projects: &[String],
    req: &ExplainRequest,
) -> Result<ExplainResponse, StoreError> {
    let as_of = req.as_of.clone().unwrap_or_else(crate::types::now_iso);
    if !crate::types::valid_calendar_date(&as_of) {
        return Err(super::invalid_fact(format!("as_of must be YYYY-MM-DD, got {as_of:?}")));
    }
    let as_of_epoch = unix_seconds_from_iso(&as_of)
        .ok_or_else(|| super::invalid_fact("as_of must be valid ISO chronology"))?;
    let scope = req.scope.clone().unwrap_or_default();
    let eligible = crate::store::eligible_revisions(store, caller_projects, &as_of, &scope)?;
    let mut facts = load_all_facts(store)?;
    let readout = project_assertion_state(store, &mut facts, &eligible, as_of_epoch)?;
    let _pairs = evaluate_and_apply_edges(store, &mut facts, &eligible, as_of_epoch, &readout)?;
    let retractions = load_retractions(store)?;

    // Locate the target: direct fact id, or subject+predicate lookup among
    // facts whose subject entity name matches case-insensitively.
    let target: Option<&FactRow> = if let Some(fact_id) = req.fact_id.as_deref() {
        facts.iter().find(|f| f.fact_id == fact_id)
    } else if let (Some(subject), Some(predicate)) = (req.subject.as_deref(), req.predicate.as_deref()) {
        let subject_norm = subject.trim().to_ascii_lowercase();
        let mut ids = Vec::new();
        for fact in &facts {
            ids.push(fact.subject_entity_id.clone());
        }
        let names = super::query::entity_names(store, &ids)?;
        facts.iter().find(|f| {
            f.predicate == predicate
                && names
                    .get(&f.subject_entity_id)
                    .is_some_and(|name| name.to_ascii_lowercase() == subject_norm)
        })
    } else {
        None
    };
    let Some(fact) = target else {
        return Ok(not_found(&as_of));
    };

    // Oracle boundary: a fact is explainable only when the caller could in
    // principle see it — it belongs to a caller project or carries
    // caller-eligible evidence. Anything else is indistinguishable from
    // nonexistence, with zero metadata leak.
    let owned = caller_projects.iter().any(|p| p == &fact.project);
    let visible_citations = super::query::fact_evidence_citations(store, fact, &readout, &eligible)?;
    if !owned && visible_citations.is_empty() {
        return Ok(not_found(&as_of));
    }

    // Effective belief status, in precedence order.
    let belief_status = if retractions.contains(&fact.fact_id) {
        "retracted"
    } else if visible_citations.is_empty() {
        "unsupported_or_revoked"
    } else if matches!(fact.status.as_str(), "needs_recheck" | "stale_dependency") {
        match fact.status.as_str() {
            "needs_recheck" => "needs_recheck",
            _ => "stale_dependency",
        }
    } else if fact.status == "conflicted" && valid_time_contains(fact, as_of_epoch) {
        "conflicted"
    } else if fact.status == "active" && valid_time_contains(fact, as_of_epoch) {
        if fact.staleness_tier == "archived" { "archived" } else { "active" }
    } else if fact.valid_until_epoch.is_some() {
        "superseded"
    } else {
        "unsupported_or_revoked"
    };

    // Support-group satisfaction breakdown: per assertion, per group, counts
    // of satisfied vs missing spans. Counts only — no text, and citation
    // tokens only for spans the caller may actually resolve.
    let assertion_rows = super::query::assertions_by_fact(store, std::slice::from_ref(&fact.fact_id))?;
    let assertion_ids: Vec<String> = assertion_rows
        .get(&fact.fact_id)
        .map(|rows| rows.iter().map(|a| a.assertion_id.clone()).collect())
        .unwrap_or_default();
    let group_rows = super::query::support_groups_by_assertion(store, &assertion_ids)?;
    let citation_keys = super::query::existing_citation_keys(
        store,
        &group_rows.values().flatten().map(|(_, passage, _)| passage.clone()).collect::<Vec<_>>(),
    )?;
    let mut assertions = Vec::new();
    let mut groups_out = Vec::new();
    if let Some(rows) = assertion_rows.get(&fact.fact_id) {
        for assertion in rows {
            let groups = group_rows.get(&assertion.assertion_id).cloned().unwrap_or_default();
            let mut by_group: Vec<(String, Vec<(String, String)>)> = Vec::new();
            for (group_id, passage, revision) in groups {
                match by_group.iter_mut().find(|(id, _)| id == &group_id) {
                    Some((_, spans)) => spans.push((passage, revision)),
                    None => by_group.push((group_id, vec![(passage, revision)])),
                }
            }
            let mut assertion_citations = Vec::new();
            let mut any_complete = false;
            for (group_id, spans) in &by_group {
                let mut satisfied = 0usize;
                let mut group_tokens = Vec::new();
                for (passage, revision) in spans {
                    let token = crate::citation::token_for(passage);
                    if eligible.contains_key(revision) && citation_keys.contains(&(passage.clone(), token.clone())) {
                        satisfied += 1;
                        group_tokens.push(token);
                    }
                }
                let total = spans.len();
                let missing = total - satisfied;
                if missing == 0 && total > 0 {
                    any_complete = true;
                    for token in &group_tokens {
                        if !assertion_citations.contains(token) {
                            assertion_citations.push(token.clone());
                        }
                    }
                }
                groups_out.push(serde_json::json!({
                    "group_id": group_id,
                    "assertion_id": assertion.assertion_id,
                    "satisfied": satisfied,
                    "missing": missing,
                    "total": total,
                    "complete": missing == 0 && total > 0,
                }));
            }
            if any_complete {
                assertions.push(serde_json::json!({
                    "assertion_id": assertion.assertion_id,
                    "valid_from": assertion.valid_from,
                    "asserted_at": assertion.created_at,
                    "authority": assertion.authority,
                    "tags": assertion.tags,
                    "citations": assertion_citations,
                }));
            }
        }
    }

    // Connected edges with their current validity.
    let edges = valid_edges(load_fact_edges(store)?, &eligible);
    let all_edges = load_fact_edges(store)?;
    let mut edge_reports = Vec::new();
    for edge in all_edges.iter().filter(|e| e.from_fact_id == fact.fact_id || e.to_fact_id == fact.fact_id) {
        edge_reports.push(serde_json::json!({
            "edge_id": edge.edge_id,
            "from_fact_id": edge.from_fact_id,
            "to_fact_id": edge.to_fact_id,
            "edge_type": edge.edge_type,
            "valid": edges.iter().any(|v| v.edge_id == edge.edge_id),
        }));
    }

    // Alerts pairing this fact as the superseded premise, from the capture
    // computed over the same pipeline (query-independent: explain reports the
    // pair whenever this fact is the outdated premise).
    let alerts: Vec<super::StalePremiseAlert> = _pairs
        .iter()
        .filter(|pair| pair.superseded_fact_id == fact.fact_id)
        .map(|pair| super::StalePremiseAlert {
            superseded_fact_id: pair.superseded_fact_id.clone(),
            subject: pair.subject.clone(),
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
        })
        .collect();

    let bias = bias_for(store, &fact.project, "fact", &fact.fact_id).ok().filter(|b| *b != 0.0);
    let _ = req.query.as_deref();

    Ok(ExplainResponse {
        status: "ok".to_string(),
        as_of,
        fact_id: Some(fact.fact_id.clone()),
        belief_status: Some(belief_status.to_string()),
        assertions,
        support_groups: groups_out,
        edges: edge_reports,
        stale_premise_alerts: alerts,
        ranking_bias: bias,
    })
}
