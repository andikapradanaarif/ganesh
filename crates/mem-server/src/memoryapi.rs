//! Memory-native verb API (M4-D): `recall`, `timeline` and `diff` — additive
//! composition endpoints over the existing passage-search, fact-profile,
//! aggregation and truth-resolution machinery. Handlers stay thin: every
//! memory, visibility and truth decision is made in mem-core, and no request
//! field can ever widen the credential-resolved project set.

use axum::{extract::State, http::StatusCode, Json};
use mem_core::facts;
use serde_json::{json, Value};
use std::sync::Arc;

use crate::AppState;

fn bad_request(detail: &str) -> (StatusCode, Json<Value>) {
    (StatusCode::BAD_REQUEST, Json(json!({"error": detail})))
}

fn verb_error(e: mem_core::store::StoreError) -> (StatusCode, Json<Value>) {
    match e {
        mem_core::store::StoreError::InvalidFact { detail } => bad_request(&detail),
        other => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("store error: {other}")}))),
    }
}

fn valid_or_400(value: &str, field: &str) -> Result<(), (StatusCode, Json<Value>)> {
    if mem_core::types::valid_calendar_date(value) {
        Ok(())
    } else {
        Err(bad_request(&format!("invalid {field}: expected YYYY-MM-DD")))
    }
}

#[derive(Debug, serde::Deserialize)]
pub struct MemoryTimelineHttpRequest {
    pub subject: String,
    #[serde(default)]
    pub predicate: Option<String>,
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub to: Option<String>,
    #[serde(default)]
    pub as_of: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub key: Option<String>,
}

/// POST /v1/memory/timeline: the deterministic truth-native valid-time
/// history of one entity's logical slots. Visibility is exactly the
/// credential-resolved project set; resolution runs off-lock.
pub async fn timeline_handler(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<MemoryTimelineHttpRequest>,
) -> Result<Json<facts::verbs::MemoryTimelineResponse>, (StatusCode, Json<Value>)> {
    let key = crate::key_from_headers(&headers, req.key.as_deref());
    let projects = state.policy.resolve(key.as_deref());
    if req.subject.trim().is_empty() {
        return Err(bad_request("subject must be non-empty"));
    }
    let as_of = req.as_of.clone().unwrap_or_else(mem_core::types::now_iso);
    valid_or_400(&as_of, "as_of")?;
    if let Some(f) = req.from.as_deref() {
        valid_or_400(f, "from")?;
    }
    if let Some(t) = req.to.as_deref() {
        valid_or_400(t, "to")?;
    }
    if let (Some(f), Some(t)) = (req.from.as_deref(), req.to.as_deref()) {
        if f > t {
            return Err(bad_request("from must not be after to"));
        }
    }
    let limit = req.limit.unwrap_or(50);
    if !(1..=200).contains(&limit) {
        return Err(bad_request("limit must be within 1..=200"));
    }
    tokio::task::spawn_blocking(move || {
        let snapshot = {
            let guard = crate::lock_store(&state)?;
            facts::verbs::memory_timeline_snapshot(&guard, &projects, &facts::verbs::MemoryTimelineRequest {
                subject: req.subject.clone(),
                predicate: req.predicate.clone(),
                scope: req.scope.trim().to_string(),
                from: req.from.clone(),
                to: req.to.clone(),
                as_of: as_of.clone(),
                limit,
            }).map_err(verb_error)?
        };
        snapshot.resolve().map(Json).map_err(verb_error)
    }).await.map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "timeline worker failed"}))))?
}

#[derive(Debug, serde::Deserialize)]
pub struct MemoryDiffHttpRequest {
    pub since: String,
    #[serde(default)]
    pub until: Option<String>,
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub predicate: Option<String>,
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub key: Option<String>,
}

/// POST /v1/memory/diff: the deterministic dual-resolution diff of effective
/// beliefs at two valid-time points — added, removed and single-slot
/// transitions, with the citation-openability invariant enforced at `until`.
pub async fn diff_handler(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<MemoryDiffHttpRequest>,
) -> Result<Json<facts::verbs::MemoryDiffResponse>, (StatusCode, Json<Value>)> {
    let key = crate::key_from_headers(&headers, req.key.as_deref());
    let projects = state.policy.resolve(key.as_deref());
    valid_or_400(&req.since, "since")?;
    let until = req.until.clone().unwrap_or_else(mem_core::types::now_iso);
    valid_or_400(&until, "until")?;
    if req.since > until {
        return Err(bad_request("since must not be after until"));
    }
    let limit = req.limit.unwrap_or(50);
    if !(1..=200).contains(&limit) {
        return Err(bad_request("limit must be within 1..=200"));
    }
    tokio::task::spawn_blocking(move || {
        let snapshot = {
            let guard = crate::lock_store(&state)?;
            facts::verbs::memory_diff_snapshot(&guard, &projects, &facts::verbs::MemoryDiffRequest {
                since: req.since.clone(),
                until: until.clone(),
                subject: req.subject.clone(),
                predicate: req.predicate.clone(),
                scope: req.scope.trim().to_string(),
                limit,
            }).map_err(verb_error)?
        };
        snapshot.resolve().map(Json).map_err(verb_error)
    }).await.map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "diff worker failed"}))))?
}

#[derive(Debug, serde::Deserialize)]
pub struct MemoryRecallHttpRequest {
    pub query: String,
    #[serde(default)]
    pub as_of: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub top_k: Option<usize>,
    #[serde(default = "default_true")]
    pub adaptive: bool,
    #[serde(default)]
    pub max_tier: Option<mem_core::types::ExecutionTier>,
    #[serde(default)]
    pub include_abstained_passages: bool,
    #[serde(default = "default_true")]
    pub include_completeness: bool,
    #[serde(default = "default_true")]
    pub include_profile: bool,
    #[serde(default = "default_profile_budget")]
    pub profile_token_budget: usize,
    #[serde(default)]
    pub include_aggregations: bool,
    #[serde(default)]
    pub include_execution_trace: bool,
    #[serde(default)]
    pub active_project: Option<String>,
    #[serde(default)]
    pub key: Option<String>,
}

fn default_true() -> bool { true }
fn default_profile_budget() -> usize { 600 }

/// One clean composition response: passages exactly as the shared search
/// pipeline emits them, plus the opt-in sections, each omitted when absent.
#[derive(Debug, serde::Serialize)]
pub struct MemoryRecallResponse {
    pub query: String,
    pub effective_time: String,
    pub status: String,
    pub confidence: String,
    pub passages: Vec<mem_core::types::PassageHit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completeness: Option<mem_core::types::CompletenessCertificate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<facts::profile::EntityProfileResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aggregations: Option<facts::aggregate::AdvisoryAggregationReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution: Option<mem_core::types::ExecutionTrace>,
}

/// POST /v1/memory/recall: pure composition of the shared passage-search
/// pipeline (M4-B adaptive ladder, M4-C certificates) with the M4-A packed
/// evidence-gap profile and advisory aggregations. Never widens visibility.
pub async fn recall_handler(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<MemoryRecallHttpRequest>,
) -> Result<Json<MemoryRecallResponse>, (StatusCode, Json<Value>)> {
    let key = crate::key_from_headers(&headers, req.key.as_deref());
    let projects = state.policy.resolve(key.as_deref());
    if req.query.trim().is_empty() {
        return Err(bad_request("query must be non-empty"));
    }
    if let Some(a) = req.as_of.as_deref() {
        valid_or_400(a, "as_of")?;
    }
    if req.max_tier.is_some() && !req.adaptive {
        return Err(bad_request("max_tier requires adaptive: true"));
    }
    let top_k = req.top_k.unwrap_or(5);
    if !(1..=24).contains(&top_k) {
        return Err(bad_request("top_k must be within 1..=24"));
    }
    if req.profile_token_budget > 32_768 {
        return Err(bad_request("profile_token_budget must be <= 32768"));
    }
    if req.active_project.as_deref().map(str::trim).filter(|s| !s.is_empty()).is_some() {
        crate::recipient_project(&state.policy, key.as_deref(), req.active_project.as_deref())
            .map_err(|(sc, body)| (sc, Json(json!({"error": body.error}))))?;
    }
    let as_of = req.as_of.clone().unwrap_or_else(mem_core::types::now_iso);
    // Single-generation composition discipline (R2/R7): the search section
    // reports the exact scope and store generation it was computed from, and
    // the profile/aggregation sections snapshot under a lock that first
    // re-validates that generation. A concurrent mutation mid-composition
    // retries the full recall — bounded at 3 attempts exactly like the
    // adaptive ladder's own restart discipline; a permanently contested
    // store yields the final attempt cleanly rather than erroring.
    let mut composed = None;
    for attempt in 0..3usize {
        let exec = crate::execute_search_pipeline(&state, crate::SearchExecutionInput {
            query: req.query.clone(),
            key: key.clone(),
            projects: projects.clone(),
            as_of: as_of.clone(),
            scope: req.scope.clone(),
            top_k,
            adaptive: req.adaptive,
            max_tier: req.max_tier,
            include_abstained_passages: req.include_abstained_passages,
            include_completeness: req.include_completeness,
            include_execution_trace: req.include_execution_trace,
            active_project: req.active_project.clone(),
            record_delivery: false,
        }).await.map_err(|(sc, body)| (sc, Json(json!({"error": body.error}))))?;
        let generation = exec.generation;

        // Evidence-gap profile composition: citations already shipped inside
        // `passages` are excluded from the profile so the packed memory carries
        // exactly what the passages did not already say. Off-lock, never gated
        // into existence for non-entity queries (intent_gate stays authoritative).
        // The scope is ALWAYS the search section's own effective scope —
        // derived or trimmed — never the raw request string.
        let (profile, profile_coherent) = if req.include_profile {
            let exclude_citations: Vec<String> = exec.response.passages.iter().map(|p| p.citation.clone()).collect();
            let options = mem_core::facts::pack::ProfilePackOptions {
                token_budget: Some(req.profile_token_budget),
                intent_gate: true,
                evidence_gap_only: true,
                exclude_fact_ids: vec![],
                exclude_citations,
                min_relevance: None,
            };
            let query = req.query.clone();
            let as_of2 = as_of.clone();
            let scope2 = exec.effective_scope.clone();
            let projects2 = projects.clone();
            let state2 = Arc::clone(&state);
            tokio::task::spawn_blocking(move || -> Result<(Option<facts::profile::EntityProfileResponse>, bool), (StatusCode, Json<Value>)> {
                if let Some(decision) = mem_core::facts::pack::presql_gate_decision(&query, &options) {
                    let gated = mem_core::facts::pack::gated_pack_response(&query, &as_of2, decision, options.token_budget);
                    return Ok(((!gated.entity_profiles.is_empty()).then_some(gated), true));
                }
                let snapshot = {
                    let guard = crate::lock_store(&state2)?;
                    if guard.storage_version_token() != generation {
                        return Ok((None, false));
                    }
                    facts::profile::profile_snapshot(&guard, &projects2, &query, &as_of2, &scope2, false)
                        .map_err(verb_error)?
                };
                let packed = snapshot.rank_packed(80, &options);
                Ok(((!packed.entity_profiles.is_empty()).then_some(packed), true))
            }).await.map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "profile worker failed"}))))??
        } else {
            (None, true)
        };

        // Advisory aggregations over the same query-matched surviving effective
        // facts facts/search ranks — off-lock exactly like the facts endpoint,
        // same effective scope and same generation gate as the profile section.
        let (aggregations, agg_coherent) = if req.include_aggregations {
            let query = req.query.clone();
            let as_of2 = as_of.clone();
            let scope2 = exec.effective_scope.clone();
            let projects2 = projects.clone();
            let state2 = Arc::clone(&state);
            tokio::task::spawn_blocking(move || -> Result<(Option<facts::aggregate::AdvisoryAggregationReport>, bool), (StatusCode, Json<Value>)> {
                let snapshot = {
                    let guard = crate::lock_store(&state2)?;
                    if guard.storage_version_token() != generation {
                        return Ok((None, false));
                    }
                    facts::fact_search_snapshot(&guard, &projects2, &query, &as_of2, &scope2, false)
                        .map_err(verb_error)?
                };
                Ok((snapshot.rank_with_options(10, true).map_err(verb_error)?.aggregations, true))
            }).await.map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "aggregation worker failed"}))))??
        } else {
            (None, true)
        };

        if (profile_coherent && agg_coherent) || attempt == 2 {
            composed = Some((exec, profile, aggregations));
            break;
        }
    }
    let (exec, profile, aggregations) = composed.expect("the composition loop always breaks with an attempt");
    let search = exec.response;
    crate::record_search_delivery(&state, key.as_deref(), req.active_project.as_deref(), &search)
        .map_err(|(sc, body)| (sc, Json(json!({"error": body.error}))))?;

    Ok(Json(MemoryRecallResponse {
        query: search.query.clone(),
        effective_time: search.effective_time.clone(),
        status: search.status.clone(),
        confidence: search.confidence.clone(),
        passages: search.passages.clone(),
        completeness: search.completeness.clone(),
        profile,
        aggregations,
        execution: if req.include_execution_trace { search.execution } else { None },
    }))
}
