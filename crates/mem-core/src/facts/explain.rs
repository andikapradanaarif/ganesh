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
use super::truth::{expand_slots_with_edge_closure, valid_time_contains, FactSlot};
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
    /// Opt-in dev/bench-only stage timings and resolution counters. Default
    /// false: normal responses stay compact and deterministic across runs.
    #[serde(default)]
    pub include_metrics: bool,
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
    /// Structured belief-resolution diagnosis, populated deterministically
    /// from the exact `ResolvedTruth` / completeness / belief-status state
    /// this response already computed — never re-derived. Strictly absent
    /// on `not_found_or_ineligible`: the oracle boundary leaks zero metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<ExplainResolution>,
    /// Opt-in stage timings and deterministic resolution counters, present
    /// only when the request carried `include_metrics: true` (or the
    /// MEM_DEBUG_RESPONSE=1 development override was set).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution_metrics: Option<ExplainMetrics>,
}

/// Machine-readable belief-resolution diagnosis: the same truth the prose
/// fields report, decomposed into the four independent dimensions the
/// pipeline actually computes, plus one canonical primary reason.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct ExplainResolution {
    /// in_window | superseded | not_yet_valid | expired | conflicted
    pub temporal: String,
    /// grounded | unsupported_or_revoked | retracted
    pub evidence: String,
    /// satisfied | stale_dependency | needs_recheck | conflicted | corrected
    pub dependency: String,
    /// Canonical machine-readable primary reason:
    /// active | out_of_scope | retracted | unsupported_or_revoked |
    /// scoped_overridden | archived | superseded | corrected_by_edge |
    /// stale_dependency | conflicted_temporal | conflicted_edge |
    /// needs_recheck_depth | needs_recheck_breadth |
    /// needs_recheck_non_convergent | needs_recheck_premise
    pub reason: String,
    /// complete | depth_exceeded | breadth_exceeded | non_convergent
    pub completeness: String,
}

/// Opt-in development/benchmark observability for one explain read. Stage
/// timings are wall-clock milliseconds of this process; the counters are the
/// exact deterministic per-read work of THIS read's truth pipeline. Every
/// field is strictly caller-scoped — store-global cumulative counters (edge
/// scans, cache sizes, slot-metadata builds) never appear here, so one
/// tenant's explain response cannot carry information about another
/// tenant's traffic.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ExplainMetrics {
    pub sql_load_ms: f64,
    pub truth_resolution_ms: f64,
    pub total_ms: f64,
    pub facts_loaded: usize,
    pub slot_members_processed: usize,
    pub component_edges_evaluated: usize,
    pub diagnostic_edges_examined: usize,
    pub diagnostic_rows_preloaded: usize,
    pub diagnostic_rows_consumed: usize,
    pub uncertainty_edge_visits: usize,
    pub correction_rounds: usize,
    pub uncertainty_rounds: usize,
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
        resolution: None,
        resolution_metrics: None,
    }
}

/// Explain one fact's effective belief state at `as_of`. The two phases of
/// the deterministic pipeline are composed synchronously here — SQL inputs
/// under the store lock, truth resolution and response construction off it —
/// so library callers keep the exact historical behavior.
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
    explain_snapshot(store, caller_projects, req)?.finalize()
}

/// Every SQL input one explain read needs, captured under the store lock.
/// Truth resolution, target selection and response construction all run
/// off-lock in `finalize` over exactly this owned state — bit-identical to
/// the historical under-lock pipeline.
pub struct ExplainSnapshot {
    fact_id: Option<String>,
    subject: Option<String>,
    predicate: Option<String>,
    as_of: String,
    as_of_epoch: i64,
    scope: String,
    include_metrics: bool,
    caller_projects: Vec<String>,
    facts: Vec<FactRow>,
    eligible: std::collections::HashMap<String, crate::store::RevisionMeta>,
    sql: super::truth::TruthSqlSnapshot,
    edge_snapshot: super::truth::EdgeSnapshot,
    component_edges: Vec<usize>,
    closure_artifacts: super::truth::ClosureArtifacts,
    scans_after_sql: usize,
    /// Target-lookup SQL executions measured BEFORE the closure expansion
    /// ran — the delta can never double-count closure lookups.
    pre_closure_slot_lookups: usize,
    /// Diagnostic 1-hop endpoint rows, loaded ONLY for valid foreign-project
    /// edges: caller-owned edges never need the endpoint citation oracle, so
    /// a caller-owned wide hub loads zero diagnostic rows.
    endpoint_facts: Vec<FactRow>,
    endpoint_sql: super::truth::TruthSqlSnapshot,
    /// Display names for every subject/object entity of the closure slice —
    /// the superset of what target selection and alert rendering consume.
    names: std::collections::HashMap<String, String>,
    /// Ranking biases keyed by fact id for every plausible target row.
    biases: std::collections::HashMap<String, f64>,
    sql_load_ms: f64,
    started: std::time::Instant,
}

/// Capture every store-derived input of one explain read under the caller's
/// lock. Validation precedes EVERY store access exactly as before: a
/// targetless request never scans the fact table.
pub fn explain_snapshot(
    store: &Store,
    caller_projects: &[String],
    req: &ExplainRequest,
) -> Result<ExplainSnapshot, StoreError> {
    let started = std::time::Instant::now();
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
    // Pre-closure slot-lookup delta, captured BEFORE the closure expansion
    // runs: the read's own target-lookup cost can never be double-counted
    // against closure lookups.
    let pre_closure_slot_lookups = store.slot_lookup_queries.get().saturating_sub(sql_lookup_before);
    let mut component_edges: Vec<usize> = Vec::new();
    let mut closure_artifacts = super::truth::ClosureArtifacts::complete();
    let facts = if initial_slots.is_empty() {
        Vec::new()
    } else {
        let closure = expand_slots_with_edge_closure(store, initial_slots, &edge_snapshot, &eligible, &scope)?;
        component_edges = closure.component_edges;
        closure_artifacts = super::truth::ClosureArtifacts {
            completeness: closure.completeness,
            unloaded_neighbors: closure.unloaded_neighbors,
            unloaded_causes: closure.unloaded_causes,
            measurements: closure.measurements,
        };
        closure.facts
    };

    // Remaining SQL inputs, all supersets of what the off-lock half consumes:
    // the truth snapshot over the closure slice, diagnostic endpoint rows
    // for valid foreign-project edges only, display names, ranking biases.
    let all_ids: Vec<String> = facts.iter().map(|f| f.fact_id.clone()).collect();
    let sql = super::truth::TruthSqlSnapshot::load(store, &all_ids, &eligible)?;

    // Diagnostic endpoint preload, restricted to exactly the edges whose
    // visibility decision needs the endpoint citation oracle: valid edges
    // outside the caller's own projects. Caller-owned edges are reportable
    // regardless of endpoint evidence, and invalid foreign edges are never
    // reportable, so neither kind ever consumes a loaded endpoint row — a
    // caller-owned wide hub loads zero diagnostic rows here.
    let truth_ids: std::collections::HashSet<&str> = facts.iter().map(|f| f.fact_id.as_str()).collect();
    let mut endpoint_ids: Vec<String> = Vec::new();
    {
        let mut seen_edges = std::collections::HashSet::new();
        let mut seen = std::collections::HashSet::new();
        // The preload oracle is consumed ONLY by the diagnostic report of
        // the single explained target — edges incident to other closure
        // facts can never appear in the response — so the scan is restricted
        // to the candidate target rows: exactly the requested fact_id, or
        // the closure rows matching the requested predicate for a
        // subject+predicate lookup. Either way the candidates are a strict
        // superset of the final target selection, so the oracle content is
        // unchanged while wide closures no longer preload endpoints for
        // edges the report can never print.
        let candidate_ids: std::collections::HashSet<&str> = if let Some(fact_id) = req.fact_id.as_deref().filter(|id| !id.trim().is_empty()) {
            facts.iter()
                .filter(|f| f.fact_id == fact_id)
                .map(|f| f.fact_id.as_str())
                .collect()
        } else {
            let predicate = req.predicate.as_deref().unwrap_or("");
            facts.iter()
                .filter(|f| f.predicate == predicate)
                .map(|f| f.fact_id.as_str())
                .collect()
        };
        for fact in facts.iter().filter(|f| candidate_ids.contains(f.fact_id.as_str())) {
            for edge in edge_snapshot.incident(&fact.fact_id) {
                if !seen_edges.insert(edge.edge_id.as_str()) {
                    continue;
                }
                let caller_edge = caller_projects.iter().any(|p| p == &edge.project);
                if caller_edge || !super::edges::edge_revision_eligible(edge, &eligible) {
                    continue;
                }
                for endpoint in [&edge.from_fact_id, &edge.to_fact_id] {
                    if !truth_ids.contains(endpoint.as_str()) && seen.insert(endpoint.clone()) {
                        endpoint_ids.push(endpoint.clone());
                    }
                }
            }
        }
        endpoint_ids.sort_unstable();
    }
    let mut endpoint_facts: Vec<FactRow> = Vec::new();
    for chunk in endpoint_ids.chunks(500) {
        let marks = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql_text = format!("SELECT {FACT_COLUMNS} FROM facts WHERE fact_id IN ({marks})");
        let mut stmt = store.conn.prepare(&sql_text)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), fact_from_row)?;
        for row in rows {
            endpoint_facts.push(row?);
        }
    }
    // The endpoint snapshot is only worth its SQL when any diagnostic rows
    // will actually be projected — for caller-owned hubs (the fast path) it
    // is structurally empty and costs zero queries.
    let endpoint_sql = if endpoint_ids.is_empty() {
        super::truth::TruthSqlSnapshot::empty()
    } else {
        super::truth::TruthSqlSnapshot::load(store, &endpoint_ids, &eligible)?
    };

    // Name superset: subject/object entities of the closure slice plus the
    // preloaded diagnostic endpoints — target selection and alert rendering
    // only ever narrow this set.
    let mut name_ids: Vec<String> = Vec::new();
    for fact in facts.iter().chain(endpoint_facts.iter()) {
        name_ids.push(fact.subject_entity_id.clone());
        name_ids.extend(fact.object_entity_id.iter().cloned());
    }
    name_ids.sort();
    name_ids.dedup();
    let names = super::query::entity_names(store, &name_ids)?;

    // Bias preload over exactly the plausible targets: the direct fact id,
    // or every closure row matching the requested predicate.
    let mut biases = std::collections::HashMap::new();
    if let Some(fact_id) = req.fact_id.as_deref().filter(|id| !id.trim().is_empty()) {
        if let Some(fact) = facts.iter().find(|f| f.fact_id == fact_id) {
            let value = bias_for(store, &fact.project, "fact", &fact.fact_id, &scope)?;
            biases.insert(fact.fact_id.clone(), value);
        }
    } else if let Some(predicate) = req.predicate.as_deref() {
        for fact in facts.iter().filter(|f| f.predicate == predicate) {
            let value = bias_for(store, &fact.project, "fact", &fact.fact_id, &scope)?;
            biases.insert(fact.fact_id.clone(), value);
        }
    }

    let scans_after_sql = store.edge_scans.get();
    let sql_load_ms = started.elapsed().as_secs_f64() * 1000.0;
    Ok(ExplainSnapshot {
        fact_id: req.fact_id.clone(),
        subject: req.subject.clone(),
        predicate: req.predicate.clone(),
        as_of,
        as_of_epoch,
        scope,
        include_metrics: req.include_metrics,
        caller_projects: caller_projects.to_vec(),
        facts,
        eligible,
        sql,
        edge_snapshot,
        component_edges,
        closure_artifacts,
        scans_after_sql,
        pre_closure_slot_lookups,
        endpoint_facts,
        endpoint_sql,
        names,
        biases,
        sql_load_ms,
        started,
    })
}

impl ExplainSnapshot {
    /// Off-lock half for cross-crate callers: the response without the
    /// internal resolution counters.
    pub fn finalize_response(self) -> Result<ExplainResponse, StoreError> {
        self.finalize().map(|(response, _, _)| response)
    }

    /// Off-lock half: truth resolution over the pre-acquired SQL snapshot,
    /// then the exact target selection, oracle filtering and response
    /// construction the historical pipeline ran under the lock.
    pub(crate) fn finalize(mut self) -> Result<(ExplainResponse, super::truth::ResolutionCounters, super::truth::ResolutionCompleteness), StoreError> {
    let as_of_epoch = self.as_of_epoch;
    let scope = self.scope.as_str();
    let caller_projects = &self.caller_projects;

    // Truth is computed over EXACTLY the shared closure slice — the same
    // rows profiles evaluate — so explain can never disagree with profile or
    // search truth. Diagnostic-only 1-hop endpoints were loaded strictly
    // before evaluation as a separate slice and never join this one.
    // Truth evaluation sees ONLY the edges incident to the read's reachable
    // component — unrelated components of the global graph never enter
    // resolution. The component slice already includes out-of-scope
    // depends_on edges of loaded facts, so premise classification is
    // identical to full-table evaluation.
    let resolution_start = std::time::Instant::now();
    let component_eligible = super::truth::EligibleEdgeSnapshot::from_component(
        &self.edge_snapshot.graph,
        &self.component_edges,
        self.edge_snapshot.scans_before(),
    );
    let truth = super::truth::resolve_truth_from_snapshot_parts(
        &self.sql, &mut self.facts, &self.eligible, as_of_epoch, scope, &component_eligible,
        &self.closure_artifacts, self.scans_after_sql,
    )?;
    let truth_resolution_ms = resolution_start.elapsed().as_secs_f64() * 1000.0;
    let mut counters = truth.counters;
    // The pre-closure target lookup runs outside the closure's own counter
    // span — fold its real SQL executions into the read's counters.
    counters.slot_lookup_queries += self.pre_closure_slot_lookups;
    let completeness = truth.completeness;
    let readout = truth.readout;
    let alert_pairs = truth.alert_pairs;
    let temporal_conflicted_facts = truth.temporal_conflicted_facts;
    let corrected_facts = truth.corrected_facts;
    let edge_contradicted_facts = truth.edge_contradicted_facts;
    let recheck_causes = truth.recheck_causes;
    let singleton_superseded_at = truth.singleton_superseded_at;
    let retractions = readout.retractions.clone();
    let facts = &self.facts;
    let eligible = &self.eligible;

    // Caller visibility oracle shared by both lookup modes: a fact is
    // explainable only when the caller could in principle see it — it
    // belongs to a caller project or carries caller-eligible evidence.
    let caller_visible = |fact: &FactRow| {
        caller_projects.iter().any(|p| p == &fact.project)
            || !super::truth::fact_evidence_citations(fact, &readout, eligible).is_empty()
    };
    // Scoped reads never select a differently scoped row as the explanation
    // target, matching the belief-resolution visibility rule exactly.
    let scope_compatible = |fact: &FactRow| {
        scope.is_empty() || fact.scope.is_empty() || fact.scope.eq_ignore_ascii_case(scope)
    };

    // Locate the target: direct fact id, or subject+predicate lookup among
    // CALLER-VISIBLE facts whose subject entity name matches
    // case-insensitively. When several rows share the pair (rewrite history,
    // cross-scope copies), the choice is deterministic by best current
    // relevance at as_of: rows active at as_of first, then highest
    // valid_from_epoch, then highest fact_id — a foreign project row or an
    // older superseded row can never shadow the caller's active belief.
    let target: Option<&FactRow> = if let Some(fact_id) = self.fact_id.as_deref() {
        facts.iter().find(|f| f.fact_id == fact_id)
    } else if let (Some(subject), Some(predicate)) = (self.subject.as_deref(), self.predicate.as_deref()) {
        let subject_norm = subject.trim().to_ascii_lowercase();
        let names = &self.names;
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
        return Ok((not_found(&self.as_of), counters, completeness));
    };

    // Oracle boundary: anything the caller cannot see is indistinguishable
    // from nonexistence, with zero metadata leak.
    let owned = caller_projects.iter().any(|p| p == &fact.project);
    let visible_citations = super::truth::fact_evidence_citations(fact, &readout, eligible);
    if !owned && visible_citations.is_empty() {
        return Ok((not_found(&self.as_of), counters, completeness));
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
    // tokens only for spans the caller may actually resolve. The rows come
    // straight from the pre-acquired truth snapshot: the target belongs to
    // the closure slice, so its assertion/group/citation rows are the exact
    // rows the historical per-target SQL returned.
    let empty_assertions: Vec<super::AssertionRow> = Vec::new();
    let assertion_rows = self.sql.assertions.get(&fact.fact_id).unwrap_or(&empty_assertions);
    let citation_keys = &self.sql.citation_keys;
    let mut assertions = Vec::new();
    let mut groups_out = Vec::new();
    for assertion in assertion_rows {
        let groups = self.sql.support_groups.get(&assertion.assertion_id).cloned().unwrap_or_default();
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
                "asserted_at": super::truth::assertion_time_for_supports(&complete_pairs, eligible, &assertion.valid_from),
                "authority": assertion.authority,
                "tags": assertion.tags,
                "citations": assertion_citations,
            }));
        }
    }

    // Connected edges with their current validity, filtered for caller
    // visibility: an edge is reportable when it belongs to a caller-owned
    // project, or when it is currently valid AND both endpoints carry
    // caller-visible evidence. Revoked-edge and foreign-fact identifiers
    // never leak to a caller who could not independently observe them.
    // Truth evaluation is already complete: endpoints missing from the
    // closure slice were preloaded into a SEPARATE throwaway slice purely
    // as a citation oracle, so the diagnostic report can never feed back
    // into the target's truth. Only valid foreign-project edges consume the
    // oracle — the preload matched that exactly.
    // Diagnostic edges come straight from the endpoint index in O(deg) and
    // are validated one at a time — no global edge-table filtering, no
    // edge-id HashSet the size of the graph.
    let target_edges: Vec<_> = self.edge_snapshot.incident(&fact.fact_id).collect();
    counters.diagnostic_edges_examined = target_edges.len();
    let truth_ids: std::collections::HashSet<&str> = facts.iter().map(|f| f.fact_id.as_str()).collect();
    let mut target_endpoint_ids: Vec<String> = Vec::new();
    {
        let mut seen = std::collections::HashSet::new();
        for edge in &target_edges {
            for endpoint in [&edge.from_fact_id, &edge.to_fact_id] {
                if !truth_ids.contains(endpoint.as_str()) && seen.insert(endpoint.clone()) {
                    target_endpoint_ids.push(endpoint.clone());
                }
            }
        }
        target_endpoint_ids.sort_unstable();
    }
    // Diagnostic row accounting split: `preloaded` counts every endpoint
    // row the SQL preload materialized (across ALL lookup candidates),
    // `consumed` counts only those inside the final target's 1-hop
    // neighborhood — a multi-candidate subject+predicate lookup can preload
    // rows for edges of candidates the target selection never picks.
    counters.diagnostic_rows_preloaded = self.endpoint_facts.len();
    let target_endpoint_set: std::collections::HashSet<&str> =
        target_endpoint_ids.iter().map(String::as_str).collect();
    counters.diagnostic_rows_consumed = self
        .endpoint_facts
        .iter()
        .filter(|f| target_endpoint_set.contains(f.fact_id.as_str()))
        .count();
    let mut endpoint_facts = std::mem::take(&mut self.endpoint_facts);
    let endpoint_readout = if endpoint_facts.is_empty() {
        None
    } else {
        Some(super::truth::project_assertion_state_from_snapshot(
            &self.endpoint_sql, &mut endpoint_facts, eligible, as_of_epoch,
        ))
    };
    let endpoint_facts = &endpoint_facts;
    // O(1) endpoint lookup: the citation oracle answers one query per edge
    // endpoint, so linear scans would cost O(deg x rows) on wide hubs.
    let facts_by_id: std::collections::HashMap<&str, &FactRow> =
        facts.iter().map(|f| (f.fact_id.as_str(), f)).collect();
    let endpoint_by_id: std::collections::HashMap<&str, &FactRow> =
        endpoint_facts.iter().map(|f| (f.fact_id.as_str(), f)).collect();
    let endpoint_citations = |fact_id: &str| -> Vec<String> {
        if let Some(f) = facts_by_id.get(fact_id) {
            return super::truth::fact_evidence_citations(f, &readout, eligible);
        }
        match (endpoint_by_id.get(fact_id), endpoint_readout.as_ref()) {
            (Some(f), Some(ro)) => super::truth::fact_evidence_citations(f, ro, eligible),
            _ => Vec::new(),
        }
    };
    let mut edge_reports = Vec::new();
    for edge in target_edges {
        let valid = super::edges::edge_revision_eligible(edge, eligible);
        let caller_edge = caller_projects.iter().any(|p| p == &edge.project);
        // Caller-owned edges are reportable regardless of endpoint
        // evidence — the oracle is never consulted for them, which keeps
        // wide caller-owned hubs at zero endpoint-citation evaluations.
        let reportable = caller_edge
            || (valid
                && !endpoint_citations(&edge.from_fact_id).is_empty()
                && !endpoint_citations(&edge.to_fact_id).is_empty());
        if !reportable {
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
    let alert_names = &self.names;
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

    let bias_value = self.biases.get(&fact.fact_id).copied().unwrap_or(0.0);
    let bias = (bias_value != 0.0).then_some(bias_value);

    // Structured resolution diagnosis, derived deterministically from the
    // exact authoritative sets truth resolution already computed — never
    // from raw incident edges. A retracted, revoked, dead-premise or
    // out-of-scope edge never enters these sets, and mutual-correction
    // cycles are indistinguishable from direct contradictions here because
    // resolution itself treats them identically.
    let actually_temporal_conflicted = temporal_conflicted_facts.contains(&fact.fact_id);
    let actually_corrected = corrected_facts.contains(&fact.fact_id);
    let actually_edge_conflicted = edge_contradicted_facts.contains(&fact.fact_id);
    // The needs_recheck refinement reads the fact's OWN degradation cause —
    // never the read-wide aggregate completeness: an unrelated over-budget
    // chain sharing the logical slot cannot rewrite this fact's reason.
    let recheck_cause = recheck_causes.get(&fact.fact_id).copied();
    let oracles = ResolutionOracles {
        actually_temporal_conflicted, actually_corrected, actually_edge_conflicted, completeness,
        singleton_superseded_at: &singleton_superseded_at, recheck_cause,
    };
    let resolution = derive_resolution(
        belief_status, fact, as_of_epoch, &retractions, &visible_citations,
        &oracles,
    );
    let include_metrics = self.include_metrics || mem_brand::env_var("DEBUG_RESPONSE").is_ok_and(|v| v == "1");
    let resolution_metrics = include_metrics.then(|| ExplainMetrics {
        sql_load_ms: self.sql_load_ms,
        truth_resolution_ms,
        total_ms: self.started.elapsed().as_secs_f64() * 1000.0,
        facts_loaded: counters.facts_loaded,
        slot_members_processed: counters.slot_members_processed,
        component_edges_evaluated: counters.component_edges_evaluated,
        diagnostic_edges_examined: counters.diagnostic_edges_examined,
        diagnostic_rows_preloaded: counters.diagnostic_rows_preloaded,
        diagnostic_rows_consumed: counters.diagnostic_rows_consumed,
        uncertainty_edge_visits: counters.uncertainty_edge_visits,
        correction_rounds: counters.correction_rounds,
        uncertainty_rounds: counters.uncertainty_rounds,
    });

    Ok((ExplainResponse {
        status: "ok".to_string(),
        as_of: self.as_of.clone(),
        fact_id: Some(fact.fact_id.clone()),
        belief_status: Some(belief_status.to_string()),
        assertions,
        support_groups: groups_out,
        edges: edge_reports,
        stale_premise_alerts: alerts,
        ranking_bias: bias,
        resolution: Some(resolution),
        resolution_metrics,
    }, counters, completeness))
    }
}

/// Decompose the already-computed belief state into the structured
/// resolution diagnosis. Every input is a value the response pipeline
/// already derived — this function performs no truth evaluation of its own.
#[allow(clippy::too_many_arguments)]
/// Typed temporal diagnosis — internal only; `.as_str()` is the exact wire
/// vocabulary, preserving every existing JSON string byte-for-byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TemporalResolution {
    InWindow,
    Superseded,
    NotYetValid,
    Expired,
    Conflicted,
}

impl TemporalResolution {
    fn as_str(self) -> &'static str {
        match self {
            TemporalResolution::InWindow => "in_window",
            TemporalResolution::Superseded => "superseded",
            TemporalResolution::NotYetValid => "not_yet_valid",
            TemporalResolution::Expired => "expired",
            TemporalResolution::Conflicted => "conflicted",
        }
    }
}

/// Typed evidence diagnosis — same internal/wire split.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EvidenceResolution {
    Grounded,
    UnsupportedOrRevoked,
    Retracted,
}

impl EvidenceResolution {
    fn as_str(self) -> &'static str {
        match self {
            EvidenceResolution::Grounded => "grounded",
            EvidenceResolution::UnsupportedOrRevoked => "unsupported_or_revoked",
            EvidenceResolution::Retracted => "retracted",
        }
    }
}

/// Typed dependency diagnosis — same internal/wire split.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DependencyResolution {
    Satisfied,
    StaleDependency,
    NeedsRecheck,
    Corrected,
    Conflicted,
}

impl DependencyResolution {
    fn as_str(self) -> &'static str {
        match self {
            DependencyResolution::Satisfied => "satisfied",
            DependencyResolution::StaleDependency => "stale_dependency",
            DependencyResolution::NeedsRecheck => "needs_recheck",
            DependencyResolution::Corrected => "corrected",
            DependencyResolution::Conflicted => "conflicted",
        }
    }
}

/// The authoritative resolution oracles `derive_resolution` consults —
/// bundled because they are always produced together by the one truth
/// resolution and consumed together by the one derivation.
struct ResolutionOracles<'a> {
    actually_temporal_conflicted: bool,
    actually_corrected: bool,
    actually_edge_conflicted: bool,
    completeness: super::truth::ResolutionCompleteness,
    singleton_superseded_at: &'a std::collections::HashMap<String, i64>,
    recheck_cause: Option<super::edges::RecheckCause>,
}

fn derive_resolution(
    belief_status: &str,
    fact: &FactRow,
    as_of_epoch: i64,
    retractions: &std::collections::HashSet<String>,
    visible_citations: &[String],
    oracles: &ResolutionOracles<'_>,
) -> ExplainResolution {
    let actually_temporal_conflicted = oracles.actually_temporal_conflicted;
    let actually_corrected = oracles.actually_corrected;
    let actually_edge_conflicted = oracles.actually_edge_conflicted;
    let completeness = oracles.completeness;
    let singleton_superseded_at = oracles.singleton_superseded_at;
    let recheck_cause = oracles.recheck_cause;
    // Temporal dimension over the row's effective interval at as_of:
    // conflict inside the window first (the caller's current-truth
    // question), then the window position itself. A closed window reads as
    // supersession when a same-slot successor continues it, expiry when the
    // window simply ended — both derived from rows already in the closure.
    let in_window = valid_time_contains(fact, as_of_epoch);
    let temporal = if actually_temporal_conflicted && in_window {
        // Only projection-origin conflicts count as temporal conflict: an
        // edge-contradicted non-overlapping fact is temporally in-window and
        // carries its conflict in the dependency dimension instead.
        TemporalResolution::Conflicted
    } else if as_of_epoch < fact.valid_from_epoch {
        TemporalResolution::NotYetValid
    } else if let Some(until) = fact.valid_until_epoch {
        if as_of_epoch >= until {
            // Exact closure provenance only: supersession means an eligible
            // non-retracted same-claim-lane singleton successor opened at a
            // recorded epoch the read has reached. No scan over closure rows
            // — a differently-scoped or out-of-window row can never flip a
            // historical diagnosis.
            if singleton_superseded_at
                .get(&fact.fact_id)
                .is_some_and(|&succ_epoch| as_of_epoch >= succ_epoch)
            {
                TemporalResolution::Superseded
            } else {
                TemporalResolution::Expired
            }
        } else {
            TemporalResolution::InWindow
        }
    } else {
        TemporalResolution::InWindow
    };
    let evidence = if retractions.contains(&fact.fact_id) {
        EvidenceResolution::Retracted
    } else if visible_citations.is_empty() {
        EvidenceResolution::UnsupportedOrRevoked
    } else {
        EvidenceResolution::Grounded
    };
    let dependency = if fact.status == "stale_dependency" {
        DependencyResolution::StaleDependency
    } else if fact.status == "needs_recheck" {
        DependencyResolution::NeedsRecheck
    } else if actually_edge_conflicted {
        DependencyResolution::Conflicted
    } else if actually_corrected {
        DependencyResolution::Corrected
    } else {
        // An active fact with a retracted/revoked/out-of-scope incoming
        // corrects edge has NO effective dependency annotation: resolution
        // already proved the edge inert by excluding it from the corrected
        // set.
        DependencyResolution::Satisfied
    };
    let reason = match belief_status {
        // Per-fact provenance only: the aggregate read completeness still
        // surfaces honestly in `resolution.completeness`, but this fact's
        // reason reflects its own degradation — premise-shaped failure when
        // resolution recorded no budget or oscillation cause for it.
        "needs_recheck" => recheck_cause.unwrap_or(super::edges::RecheckCause::Premise).as_str(),
        "conflicted" => {
            if actually_edge_conflicted { "conflicted_edge" } else { "conflicted_temporal" }
        }
        "superseded" => {
            if actually_corrected { "corrected_by_edge" } else { "superseded" }
        }
        other => other,
    };
    let completeness_str = match completeness {
        super::truth::ResolutionCompleteness::Complete => "complete",
        super::truth::ResolutionCompleteness::DepthExceeded => "depth_exceeded",
        super::truth::ResolutionCompleteness::BreadthExceeded => "breadth_exceeded",
        super::truth::ResolutionCompleteness::NonConvergent => "non_convergent",
    };
    ExplainResolution {
        temporal: temporal.as_str().to_string(),
        evidence: evidence.as_str().to_string(),
        dependency: dependency.as_str().to_string(),
        reason: reason.to_string(),
        completeness: completeness_str.to_string(),
    }
}
