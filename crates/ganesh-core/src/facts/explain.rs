//! Deterministic belief diagnostics (`POST /v1/explain`). Built directly on
//! the shared truth-maintenance pipeline — assertion projection, edge
//! evaluation, retraction application and belief resolution — so the
//! explanation can never disagree with what search and profiles serve.
//!
//! Oracle-freedom is the hard boundary: a fact the caller cannot see (foreign
//! project without shared eligible evidence) is indistinguishable from a fact
//! that does not exist — same status, same empty body, zero metadata leak.

use crate::store::{Store, StoreError};

use super::feedback::bias_for;
use super::truth::{expand_slots_with_edge_closure, project_assertion_state, valid_time_contains, FactSlot};
use super::{fact_from_row, unix_seconds_from_iso, FactRow, FACT_COLUMNS};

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
    explain_fact_counted(store, caller_projects, req).map(|(response, _, _)| response)
}

/// `explain_fact` with the resolution counters of its truth pipeline
/// attached — the regression oracle proving targeted explain never scans
/// the whole fact table. Counters are observability only: the response is
/// byte-identical either way.
pub(crate) fn explain_fact_counted(
    store: &Store,
    caller_projects: &[String],
    req: &ExplainRequest,
) -> Result<(ExplainResponse, super::truth::ResolutionCounters, super::truth::ResolutionCompleteness), StoreError> {
    let as_of = req.as_of.clone().unwrap_or_else(crate::types::now_iso);
    if !crate::types::valid_calendar_date(&as_of) {
        return Err(super::invalid_fact(format!("as_of must be YYYY-MM-DD, got {as_of:?}")));
    }
    let as_of_epoch = unix_seconds_from_iso(&as_of)
        .ok_or_else(|| super::invalid_fact("as_of must be valid ISO chronology"))?;
    let scope = req.scope.clone().unwrap_or_default();

    // Honest input contract: explain needs a target. A bare `query` field
    // without fact coordinates is rejected instead of silently ignored —
    // there is no dead surface on this endpoint. Validation precedes EVERY
    // store access: a targetless request never scans the fact table.
    let has_fact_id = req.fact_id.as_deref().is_some_and(|id| !id.trim().is_empty());
    let has_pair = req.subject.as_deref().is_some_and(|s| !s.trim().is_empty())
        && req.predicate.as_deref().is_some_and(|p| !p.trim().is_empty());
    if !has_fact_id && !has_pair {
        return Err(super::invalid_fact(
            "explain requires fact_id or both subject and predicate",
        ));
    }

    let eligible = crate::store::eligible_revisions(store, caller_projects, &as_of, &scope)?;

    // Bounded targeted loading instead of a whole-table scan: locate the
    // candidate target slot(s) directly in SQL, then close over exactly the
    // truth-affecting edge neighborhood (shared with entity profiles, so
    // explain can never disagree with profile truth). The target's own
    // logical slot is always loaded in full, which scoped-overlay dominance
    // requires.
    // The durable edge table is loaded exactly once per explain read and
    // shared by the closure, edge evaluation and the diagnostic report. It
    // is loaded BEFORE the target lookup so a connected target's slot can
    // be served from the already-built cached slot metadata with zero SQL.
    let edge_snapshot = super::truth::EdgeSnapshot::load(store)?;
    let sql_lookup_before = store.slot_lookup_queries.get();
    let mut initial_slots: std::collections::HashSet<FactSlot> = std::collections::HashSet::new();
    if let Some(fact_id) = req.fact_id.as_deref().filter(|id| !id.trim().is_empty()) {
        // Slot lookup order: the already-built cached metadata first (zero
        // SQL on warm reads of edge-incident facts), direct instrumented
        // SQL only when the index is cold or the fact is edge-free — the
        // fallback never TRIGGERS the metadata build, so isolated explains
        // keep their zero-metadata-scan cost profile.
        let cached_slot = edge_snapshot
            .graph
            .cached_slot_index()
            .and_then(|index| index.member_by_fact.get(fact_id))
            .map(|(slot, _)| slot.clone());
        let slot = match cached_slot {
            Some(slot) => Some(slot),
            None => super::truth::query_fact_slot(store, fact_id)?,
        };
        if let Some(slot) = slot {
            initial_slots.insert(slot);
        }
    } else if let (Some(subject), Some(predicate)) = (req.subject.as_deref(), req.predicate.as_deref()) {
        let mut stmt = store.conn.prepare(
            "SELECT DISTINCT f.project, f.subject_entity_id, f.predicate FROM facts f
             JOIN entities e ON e.entity_id = f.subject_entity_id
             WHERE LOWER(e.canonical_name) = LOWER(?1) AND f.predicate = ?2"
        )?;
        let rows = stmt.query_map(rusqlite::params![subject.trim(), predicate], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
        })?;
        for row in rows {
            initial_slots.insert(row?);
        }
    }
    let mut component_edges: Vec<usize> = Vec::new();
    let mut closure_artifacts = super::truth::ClosureArtifacts::complete();
    let mut facts = if initial_slots.is_empty() {
        Vec::new()
    } else {
        let closure = expand_slots_with_edge_closure(store, initial_slots, &edge_snapshot, &eligible, &scope)?;
        component_edges = closure.component_edges;
        closure_artifacts = super::truth::ClosureArtifacts {
            completeness: closure.completeness,
            unloaded_neighbors: closure.unloaded_neighbors,
            measurements: closure.measurements,
        };
        closure.facts
    };

    // Truth is computed over EXACTLY the shared closure slice — the same
    // rows profiles evaluate — so explain can never disagree with profile or
    // search truth. Diagnostic-only 1-hop endpoints are loaded strictly
    // AFTER evaluation below and never join this slice.
    // Truth evaluation sees ONLY the edges incident to the read's reachable
    // component — unrelated components of the global graph never enter
    // resolution. The component slice already includes out-of-scope
    // depends_on edges of loaded facts, so premise classification is
    // identical to full-table evaluation.
    let component_eligible = super::truth::EligibleEdgeSnapshot::from_component(
        &edge_snapshot.graph,
        &component_edges,
        edge_snapshot.scans_before(),
    );
    let truth = super::truth::resolve_truth_with_closure(store, &mut facts, &eligible, as_of_epoch, &scope, &component_eligible, &closure_artifacts)?;
    let mut counters = truth.counters;
    // The pre-closure target lookup runs outside the closure's own counter
    // span — fold its real SQL executions into the read's counters.
    counters.slot_lookup_queries += store.slot_lookup_queries.get().saturating_sub(sql_lookup_before);
    let completeness = truth.completeness;
    let readout = truth.readout;
    let alert_pairs = truth.alert_pairs;
    let retractions = readout.retractions.clone();

    // Caller visibility oracle shared by both lookup modes: a fact is
    // explainable only when the caller could in principle see it — it
    // belongs to a caller project or carries caller-eligible evidence.
    let caller_visible = |fact: &FactRow| {
        caller_projects.iter().any(|p| p == &fact.project)
            || !super::truth::fact_evidence_citations(fact, &readout, &eligible).is_empty()
    };
    // Scoped reads never select a differently scoped row as the explanation
    // target, matching the belief-resolution visibility rule exactly.
    let scope_compatible = |fact: &FactRow| {
        scope.is_empty() || fact.scope.is_empty() || fact.scope.eq_ignore_ascii_case(&scope)
    };

    // Locate the target: direct fact id, or subject+predicate lookup among
    // CALLER-VISIBLE facts whose subject entity name matches
    // case-insensitively. When several rows share the pair (rewrite history,
    // cross-scope copies), the choice is deterministic by best current
    // relevance at as_of: rows active at as_of first, then highest
    // valid_from_epoch, then highest fact_id — a foreign project row or an
    // older superseded row can never shadow the caller's active belief.
    let target: Option<&FactRow> = if let Some(fact_id) = req.fact_id.as_deref() {
        facts.iter().find(|f| f.fact_id == fact_id)
    } else if let (Some(subject), Some(predicate)) = (req.subject.as_deref(), req.predicate.as_deref()) {
        let subject_norm = subject.trim().to_ascii_lowercase();
        let mut ids = Vec::new();
        for fact in &facts {
            ids.push(fact.subject_entity_id.clone());
        }
        let names = super::query::entity_names(store, &ids)?;
        facts
            .iter()
            .filter(|f| {
                f.predicate == predicate
                    && caller_visible(f)
                    && scope_compatible(f)
                    && names
                        .get(&f.subject_entity_id)
                        .is_some_and(|name| name.to_ascii_lowercase() == subject_norm)
            })
            .max_by_key(|f| {
                let current = valid_time_contains(f, as_of_epoch)
                    && matches!(f.status.as_str(), "active" | "conflicted");
                (current, f.valid_from_epoch, f.fact_id.clone())
            })
    } else {
        None
    };
    let Some(fact) = target else {
        return Ok((not_found(&as_of), counters, completeness));
    };

    // Oracle boundary: anything the caller cannot see is indistinguishable
    // from nonexistence, with zero metadata leak.
    let owned = caller_projects.iter().any(|p| p == &fact.project);
    let visible_citations = super::truth::fact_evidence_citations(fact, &readout, &eligible);
    if !owned && visible_citations.is_empty() {
        return Ok((not_found(&as_of), counters, completeness));
    }

    // Scoped-overlay dominance: exact parity with search and profiles — the
    // same resolve_visible_beliefs over the complete fact set decides which
    // rows survive dominance within this scoped read. A row that is valid,
    // evidenced and unretracted but absent from the resolved set was
    // suppressed by a scoped correction overlaying its logical slot.
    let mut dominated = false;
    if !scope.is_empty() && scope_compatible(fact) {
        dominated = !truth.beliefs.iter().any(|row| facts[row.fact_idx].fact_id == fact.fact_id);
    }

    // Scope parity: a fact invisible in this scoped read can never explain
    // as active — search and profiles exclude it, so explain reports the
    // scope mismatch honestly instead of contradicting them.
    let out_of_scope = !scope.is_empty() && !scope_compatible(fact);

    // Effective belief status, in precedence order.
    let belief_status = if out_of_scope {
        "out_of_scope"
    } else if retractions.contains(&fact.fact_id) {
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
        if dominated {
            "scoped_overridden"
        } else if fact.staleness_tier == "archived" {
            "archived"
        } else {
            "active"
        }
    } else if fact.valid_until_epoch.is_some() {
        "superseded"
    } else {
        "unsupported_or_revoked"
    };

    // Support-group satisfaction breakdown: per assertion, per group, counts
    // of satisfied vs missing spans. Counts only — no text, and citation
    // tokens only for spans the caller may actually resolve.
    let assertion_rows = super::truth::assertions_by_fact(store, std::slice::from_ref(&fact.fact_id))?;
    let assertion_ids: Vec<String> = assertion_rows
        .get(&fact.fact_id)
        .map(|rows| rows.iter().map(|a| a.assertion_id.clone()).collect())
        .unwrap_or_default();
    let group_rows = super::truth::support_groups_by_assertion(store, &assertion_ids)?;
    let citation_keys = super::query::existing_citation_keys(
        store,
        &group_rows.values().flatten().map(|(_, passage, _, _)| passage.clone()).collect::<Vec<_>>(),
    )?;
    let mut assertions = Vec::new();
    let mut groups_out = Vec::new();
    if let Some(rows) = assertion_rows.get(&fact.fact_id) {
        for assertion in rows {
            let groups = group_rows.get(&assertion.assertion_id).cloned().unwrap_or_default();
            // (group_id, [(passage, revision)], write-time group_size)
            type GroupBreakdown = Vec<(String, Vec<(String, String)>, i64)>;
            let mut by_group: GroupBreakdown = Vec::new();
            for (group_id, passage, revision, size) in groups {
                match by_group.iter_mut().find(|(id, _, _)| id == &group_id) {
                    Some((_, spans, _)) => spans.push((passage, revision)),
                    None => by_group.push((group_id, vec![(passage, revision)], size)),
                }
            }
            let mut assertion_citations = Vec::new();
            let mut any_complete = false;
            let mut complete_pairs: Vec<(String, String)> = Vec::new();
            for (group_id, spans, expected) in &by_group {
                let mut satisfied = 0usize;
                let mut group_tokens = Vec::new();
                let mut group_pairs = Vec::new();
                for (passage, revision) in spans {
                    let token = crate::citation::token_for(passage);
                    if eligible.contains_key(revision) && citation_keys.contains(&(passage.clone(), token.clone())) {
                        satisfied += 1;
                        group_tokens.push(token);
                        group_pairs.push((passage.clone(), revision.clone()));
                    }
                }
                // Write-time cardinality is the completeness oracle: a group
                // whose rows were partially purged reports its ORIGINAL span
                // count as total, so a shrunken group can never look whole.
                let total = (*expected).max(spans.len() as i64) as usize;
                let missing = total.saturating_sub(satisfied);
                let complete = missing == 0 && total > 0 && spans.len() == total;
                if complete {
                    any_complete = true;
                    complete_pairs.extend(group_pairs);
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
                    "complete": complete,
                }));
            }
            if any_complete {
                assertions.push(serde_json::json!({
                    "assertion_id": assertion.assertion_id,
                    "valid_from": assertion.valid_from,
                    // Assertion time is evidence time — the latest occurred_at
                    // among the surviving complete-group backing — never the
                    // assertion row's creation metadata.
                    "asserted_at": super::truth::assertion_time_for_supports(&complete_pairs, &eligible, &assertion.valid_from),
                    "authority": assertion.authority,
                    "tags": assertion.tags,
                    "citations": assertion_citations,
                }));
            }
        }
    }

    // Connected edges with their current validity, filtered for caller
    // visibility: an edge is reportable when it belongs to a caller-owned
    // project, or when it is currently valid AND both endpoints carry
    // caller-visible evidence. Revoked-edge and foreign-fact identifiers
    // never leak to a caller who could not independently observe them.
    // Truth evaluation is already complete: endpoints missing from the
    // closure slice are loaded and projected into a SEPARATE throwaway
    // slice purely as a citation oracle, so the diagnostic report can never
    // feed back into the target's truth.
    // Diagnostic edges come straight from the endpoint index in O(deg) and
    // are validated one at a time — no global edge-table filtering, no
    // edge-id HashSet the size of the graph.
    let target_edges: Vec<_> = edge_snapshot.incident(&fact.fact_id).collect();
    counters.diagnostic_edges_examined = target_edges.len();
    let truth_ids: std::collections::HashSet<&str> = facts.iter().map(|f| f.fact_id.as_str()).collect();
    let mut endpoint_ids: Vec<String> = Vec::new();
    {
        let mut seen = std::collections::HashSet::new();
        for edge in &target_edges {
            for endpoint in [&edge.from_fact_id, &edge.to_fact_id] {
                if !truth_ids.contains(endpoint.as_str()) && seen.insert(endpoint.clone()) {
                    endpoint_ids.push(endpoint.clone());
                }
            }
        }
        endpoint_ids.sort_unstable();
    }
    let mut endpoint_facts: Vec<FactRow> = Vec::new();
    for chunk in endpoint_ids.chunks(500) {
        let marks = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!("SELECT {FACT_COLUMNS} FROM facts WHERE fact_id IN ({marks})");
        let mut stmt = store.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), fact_from_row)?;
        for row in rows {
            endpoint_facts.push(row?);
        }
    }
    counters.diagnostic_rows_loaded = endpoint_facts.len();
    let endpoint_readout = if endpoint_facts.is_empty() {
        None
    } else {
        Some(project_assertion_state(store, &mut endpoint_facts, &eligible, as_of_epoch)?)
    };
    let endpoint_citations = |fact_id: &str| -> Vec<String> {
        if let Some(f) = facts.iter().find(|f| f.fact_id == fact_id) {
            return super::truth::fact_evidence_citations(f, &readout, &eligible);
        }
        match (endpoint_facts.iter().find(|f| f.fact_id == fact_id), endpoint_readout.as_ref()) {
            (Some(f), Some(ro)) => super::truth::fact_evidence_citations(f, ro, &eligible),
            _ => Vec::new(),
        }
    };
    let mut edge_reports = Vec::new();
    for edge in target_edges {
        let valid = super::edges::edge_revision_eligible(edge, &eligible);
        let caller_edge = caller_projects.iter().any(|p| p == &edge.project);
        let shared_visible = valid
            && !endpoint_citations(&edge.from_fact_id).is_empty()
            && !endpoint_citations(&edge.to_fact_id).is_empty();
        if !caller_edge && !shared_visible {
            continue;
        }
        edge_reports.push(serde_json::json!({
            "edge_id": edge.edge_id,
            "from_fact_id": edge.from_fact_id,
            "to_fact_id": edge.to_fact_id,
            "edge_type": edge.edge_type,
            "valid": valid,
        }));
    }

    // Alerts pairing this fact as the superseded premise, from the capture
    // computed over the same pipeline (query-independent: explain reports the
    // pair whenever this fact is the outdated premise).
    // Alert subjects resolve to human display names exactly as in search —
    // a raw entity id is never a caller-facing subject label.
    let alert_subject_ids: Vec<String> = alert_pairs
        .iter()
        .filter(|pair| pair.superseded_fact_id == fact.fact_id)
        .map(|pair| pair.subject.clone())
        .collect();
    let alert_names = super::query::entity_names(store, &alert_subject_ids)?;
    let alerts: Vec<super::StalePremiseAlert> = alert_pairs
        .iter()
        .filter(|pair| pair.superseded_fact_id == fact.fact_id)
        .map(|pair| super::StalePremiseAlert {
            superseded_fact_id: pair.superseded_fact_id.clone(),
            subject: alert_names.get(&pair.subject).cloned().unwrap_or_else(|| pair.subject.clone()),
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

    let bias_value = bias_for(store, &fact.project, "fact", &fact.fact_id, &scope)?;
    let bias = (bias_value != 0.0).then_some(bias_value);

    Ok((ExplainResponse {
        status: "ok".to_string(),
        as_of,
        fact_id: Some(fact.fact_id.clone()),
        belief_status: Some(belief_status.to_string()),
        assertions,
        support_groups: groups_out,
        edges: edge_reports,
        stale_premise_alerts: alerts,
        ranking_bias: bias,
    }, counters, completeness))
}
