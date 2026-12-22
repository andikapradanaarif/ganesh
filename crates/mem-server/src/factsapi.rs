//! Durable fact API: authenticated writes, credential-derived reads and
//! owner-only staleness maintenance. Handlers stay thin; every memory,
//! grounding and visibility decision is made in mem-core.

use axum::{extract::State, http::StatusCode, Json};
use mem_core::facts::{self, FactSearchResponse, FactWriteSpec};
use mem_core::store::StoreError;
use serde_json::{json, Value};
use std::sync::Arc;

use crate::AppState;

/// The single HTTP mapping for every core fact error. Classification is
/// typed at construction in mem-core — never string inspection — and the
/// statuses and bodies are byte-identical to the pre-typing behavior:
/// not-found-or-ineligible is an oracle-free 404, malformed input and
/// idempotency conflicts are 400, anything infrastructural is a 500.
fn fact_error(e: StoreError) -> (StatusCode, Json<Value>) {
    match e {
        StoreError::FactNotFoundOrIneligible { detail } => (StatusCode::NOT_FOUND, Json(json!({"error": detail}))),
        StoreError::InvalidFact { detail } | StoreError::FactIdempotencyConflict { detail } => {
            (StatusCode::BAD_REQUEST, Json(json!({"error": detail})))
        }
        other => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("store error: {other}")}))),
    }
}

/// POST /v1/facts: project ownership is credential-derived. A request may
/// carry `key` for backward compatibility, but headers are authoritative and
/// no self-asserted caller/project field can widen mutation authority.
pub async fn write_fact_handler(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let key = crate::key_from_headers(&headers, body.get("key").and_then(Value::as_str));
    let spec: FactWriteSpec = serde_json::from_value(body)
        .map_err(|e| (StatusCode::BAD_REQUEST, Json(json!({"error": format!("malformed fact spec: {e}")}))))?;
    let owned = state.policy.owned_projects(key.as_deref());
    if key.is_none() || !owned.iter().any(|p| p == &spec.project) {
        return Err((StatusCode::FORBIDDEN, Json(json!({
            "error": format!("credential is not authorized to write facts in project {:?}", spec.project)
        }))));
    }
    let mut guard = crate::lock_store(&state)?;
    let receipt = facts::upsert_fact(&mut guard, &spec).map_err(fact_error)?;
    // Exact replays change no retrieval-visible state: the query cache
    // survives them, mirroring the core mutation-generation gate.
    if receipt.status != "already_present" {
        state.qcache.clear();
    }
    Ok(Json(serde_json::to_value(receipt).unwrap_or_else(|_| json!({"status":"ok"}))))
}

#[derive(Debug, serde::Deserialize)]
pub struct FactSearchHttpRequest {
    pub query: String,
    #[serde(default)]
    pub as_of: Option<String>,
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub include_archived: bool,
    #[serde(default)]
    pub top_k: Option<usize>,
    /// M4-C opt-in advisory aggregations. Default false keeps the response
    /// byte-identical to pre-M4-C behavior.
    #[serde(default)]
    pub include_aggregations: bool,
    #[serde(default)]
    pub key: Option<String>,
}

/// POST /v1/facts/search: read visibility is exactly the credential-resolved
/// project set used by passage search; there is no request-controlled project
/// override. Fact-level visibility additionally requires live Tier-1 support.
pub async fn search_facts_handler(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<FactSearchHttpRequest>,
) -> Result<Json<FactSearchResponse>, (StatusCode, Json<Value>)> {
    let key = crate::key_from_headers(&headers, req.key.as_deref());
    let projects = state.policy.resolve(key.as_deref());
    let as_of = req.as_of.clone().unwrap_or_else(mem_core::types::now_iso);
    if !mem_core::types::valid_calendar_date(&as_of) {
        return Err((StatusCode::BAD_REQUEST, Json(json!({"error": "invalid as_of: expected YYYY-MM-DD"}))));
    }
    if req.query.trim().is_empty() {
        return Err((StatusCode::BAD_REQUEST, Json(json!({"error": "query must be non-empty"}))));
    }
    // Mirror the profile endpoint: the snapshot captures every SQL/lexical
    // input under the store lock, then all neural inference (query embedding,
    // projected visible-tag dense embeddings, MiniLM reranking) ranks off-lock
    // inside the blocking worker, so concurrent reads never queue behind
    // inference holding `Mutex<Store>`.
    tokio::task::spawn_blocking(move || {
        let snapshot = {
            let guard = crate::lock_store(&state)?;
            facts::fact_search_snapshot(&guard, &projects, &req.query, &as_of, &req.scope, req.include_archived)
                .map_err(fact_error)?
        };
        snapshot.rank_with_options(req.top_k.unwrap_or(10), req.include_aggregations).map(Json).map_err(fact_error)
    }).await.map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "fact search worker failed"}))))?
}

#[derive(Debug, serde::Deserialize)]
pub struct FactProfileHttpRequest {
    pub query: String,
    #[serde(default)]
    pub as_of: Option<String>,
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub include_archived: bool,
    #[serde(default)]
    pub max_facts_per_entity: Option<usize>,
    #[serde(default)]
    pub token_budget: Option<usize>,
    #[serde(default)]
    pub intent_gate: bool,
    #[serde(default)]
    pub evidence_gap_only: bool,
    #[serde(default)]
    pub exclude_fact_ids: Vec<String>,
    #[serde(default)]
    pub exclude_citations: Vec<String>,
    #[serde(default)]
    pub min_relevance: Option<f64>,
    #[serde(default)]
    pub key: Option<String>,
}

impl FactProfileHttpRequest {
    fn pack_options(&self) -> mem_core::facts::pack::ProfilePackOptions {
        mem_core::facts::pack::ProfilePackOptions {
            token_budget: self.token_budget,
            intent_gate: self.intent_gate,
            evidence_gap_only: self.evidence_gap_only,
            exclude_fact_ids: self.exclude_fact_ids.clone(),
            exclude_citations: self.exclude_citations.clone(),
            min_relevance: self.min_relevance,
        }
    }
}

/// POST /v1/facts/profile: deterministic citation-grounded aggregation over
/// exactly the credential-resolved project set. The request cannot select a
/// project and the core profile builder cannot emit unsupported/private rows.
pub async fn profile_facts_handler(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<FactProfileHttpRequest>,
) -> Result<Json<facts::profile::EntityProfileResponse>, (StatusCode, Json<Value>)> {
    let key = crate::key_from_headers(&headers, req.key.as_deref());
    let projects = state.policy.resolve(key.as_deref());
    let as_of = req.as_of.clone().unwrap_or_else(mem_core::types::now_iso);
    if !mem_core::types::valid_calendar_date(&as_of) {
        return Err((StatusCode::BAD_REQUEST, Json(json!({"error": "invalid as_of: expected YYYY-MM-DD"}))));
    }
    if req.query.trim().is_empty() {
        return Err((StatusCode::BAD_REQUEST, Json(json!({"error": "query must be non-empty"}))));
    }
    // Bounded-work validation for the additive packing options: budgets are
    // capped, the relevance override must be a finite non-negative score,
    // and exclusion lists stay small enough that subtractive filtering can
    // never become a request-amplification vector.
    if req.token_budget.is_some_and(|b| b > 32_768) {
        return Err((StatusCode::BAD_REQUEST, Json(json!({"error": "token_budget must be <= 32768"}))));
    }
    if req.min_relevance.is_some_and(|v| !v.is_finite() || v < 0.0) {
        return Err((StatusCode::BAD_REQUEST, Json(json!({"error": "min_relevance must be a finite non-negative number"}))));
    }
    if req.exclude_fact_ids.len() > 512 {
        return Err((StatusCode::BAD_REQUEST, Json(json!({"error": "exclude_fact_ids must contain at most 512 entries"}))));
    }
    if req.exclude_citations.len() > 512 {
        return Err((StatusCode::BAD_REQUEST, Json(json!({"error": "exclude_citations must contain at most 512 entries"}))));
    }
    let options = req.pack_options();
    // Lock-free early exit: intent-gated-out and zero-budget requests never
    // touch the store mutex, SQLite or ONNX — the gated response is a pure
    // function of the query string.
    if let Some(decision) = mem_core::facts::pack::presql_gate_decision(&req.query, &options) {
        return Ok(Json(mem_core::facts::pack::gated_pack_response(&req.query, &as_of, decision, options.token_budget)));
    }
    tokio::task::spawn_blocking(move || {
        let snapshot = {
            let guard = crate::lock_store(&state)?;
            facts::profile::profile_snapshot(&guard, &projects, &req.query, &as_of, &req.scope, req.include_archived)
                .map_err(fact_error)?
        };
        Ok(Json(snapshot.rank_packed(req.max_facts_per_entity.unwrap_or(80), &options)))
    }).await.map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "profile worker failed"}))))?
}

#[derive(Debug, serde::Deserialize)]
pub struct ArchiveHttpRequest {
    pub as_of: String,
    pub stale_after_days: u32,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub key: Option<String>,
}

/// POST /v1/facts/archive-stale: owner-only maintenance. The operation is
/// constrained to projects owned by the presenting owner credential; an owner
/// key with no owned projects is never allowed to mean "all projects".
pub async fn archive_stale_handler(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<ArchiveHttpRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let key = crate::key_from_headers(&headers, req.key.as_deref());
    let auth = crate::owner::authorize(&state, key.as_deref())?;
    if auth.owned.is_empty() {
        return Err((StatusCode::FORBIDDEN, Json(json!({"error": "owner credential owns no projects"}))));
    }
    let projects = match req.project.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        Some(project) => {
            if !auth.owned.iter().any(|p| p == project) {
                return Err((StatusCode::FORBIDDEN, Json(json!({
                    "error": format!("owner credential does not own project {project:?}")
                }))));
            }
            vec![project.to_string()]
        }
        None => auth.owned.clone(),
    };
    if !mem_core::types::valid_calendar_date(&req.as_of) {
        return Err((StatusCode::BAD_REQUEST, Json(json!({"error": "invalid as_of: expected YYYY-MM-DD"}))));
    }
    let policy = facts::StalenessPolicy { as_of: req.as_of, stale_after_days: req.stale_after_days };
    let guard = crate::lock_store(&state)?;
    let report = facts::archive_stale_facts_in_projects(&guard, &policy, &projects).map_err(fact_error)?;
    if report.archived > 0 {
        state.qcache.clear();
    }
    Ok(Json(serde_json::to_value(report).unwrap_or_else(|_| json!({"status":"ok"}))))
}

/// POST /v1/facts/edges: owner-only durable edge writes. The credential must
/// own the edge's project; both endpoints must exist inside that project —
/// a foreign-project or unknown fact is indistinguishably `404` (zero oracle
/// leak), a non-owner credential is `403`, and malformed shapes (self-loops,
/// unknown edge types, missing establishing revisions) are `400`.
pub async fn write_fact_edge_handler(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let key = crate::key_from_headers(&headers, body.get("key").and_then(Value::as_str));
    let spec: facts::edges::FactEdgeSpec = serde_json::from_value(body)
        .map_err(|e| (StatusCode::BAD_REQUEST, Json(json!({"error": format!("malformed edge spec: {e}")}))))?;
    // Truth maintenance is owner authority: `authorize` requires a
    // REGISTERED key flagged `owner: true` — a same-project non-owner key
    // never passes, no matter which projects it lists.
    let auth = crate::owner::authorize(&state, key.as_deref())?;
    if !auth.owned.iter().any(|p| p == &spec.project) {
        return Err((StatusCode::FORBIDDEN, Json(json!({
            "error": format!("credential is not authorized to write edges in project {:?}", spec.project)
        }))));
    }
    let mut guard = crate::lock_store(&state)?;
    let receipt = facts::edges::upsert_fact_edge(&mut guard, &spec).map_err(fact_error)?;
    if receipt.status != "already_present" {
        state.qcache.clear();
    }
    Ok(Json(serde_json::to_value(receipt).unwrap_or_else(|_| json!({"status":"ok"}))))
}

/// POST /v1/feedback: split feedback API. `kind: "ranking"` is accepted from
/// any authenticated caller with access to the project and only ever records
/// a clamped ranking tie-breaker. `kind: "belief"` is owner-only truth
/// maintenance — non-owners are `403`, ungrounded or malformed payloads are
/// `400`, and foreign-project facts are indistinguishable `404`s.
pub async fn feedback_handler(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let key = crate::key_from_headers(&headers, body.get("key").and_then(Value::as_str));
    let request: facts::feedback::FeedbackRequest = serde_json::from_value(body)
        .map_err(|e| (StatusCode::BAD_REQUEST, Json(json!({"error": format!("malformed feedback: {e}")}))))?;
    match &request {
        facts::feedback::FeedbackRequest::Ranking { project, target_kind, target_id, signal, scope } => {
            // Ranking feedback requires a REGISTERED key: `resolve` always
            // adds "public" even for garbage credentials, so registration —
            // not resolution — is the authentication boundary. The actor
            // label is the non-secret installation name, NEVER the bearer
            // key itself.
            let Some(entry) = key.as_deref().and_then(|k| state.policy.keys.get(k)) else {
                return Err((StatusCode::FORBIDDEN, Json(json!({
                    "error": format!("credential is not authorized for project {project:?}")
                }))));
            };
            let actor = {
                let label = entry.installation.trim();
                if label.is_empty() { "agent".to_string() } else { label.to_string() }
            };
            let projects = state.policy.resolve(key.as_deref());
            if !projects.iter().any(|p| p == project) {
                return Err((StatusCode::FORBIDDEN, Json(json!({
                    "error": format!("credential is not authorized for project {project:?}")
                }))));
            }
            let mut guard = crate::lock_store(&state)?;
            let receipt = facts::feedback::submit_ranking_feedback(&mut guard, project, target_kind, target_id, signal, scope, &actor)
                .map_err(fact_error)?;
            state.qcache.clear();
            Ok(Json(serde_json::to_value(receipt).unwrap_or_else(|_| json!({"status":"ok"}))))
        }
        facts::feedback::FeedbackRequest::Belief { project, fact_id, action, object_text, valid_from, supports, support_groups, reason } => {
            // Owner-only truth maintenance: `authorize` rejects unregistered
            // keys AND registered keys without the owner flag — project
            // listing alone never confers mutation authority. The actor is
            // the non-secret installation label.
            let auth = crate::owner::authorize(&state, key.as_deref())?;
            if !auth.owned.iter().any(|p| p == project) {
                return Err((StatusCode::FORBIDDEN, Json(json!({
                    "error": format!("credential is not authorized to modify beliefs in project {project:?}")
                }))));
            }
            let mut guard = crate::lock_store(&state)?;
            let receipt = facts::feedback::submit_belief_feedback(
                &mut guard, project, fact_id, action, object_text.as_deref(), valid_from.as_deref(),
                supports.clone(), support_groups.clone(), reason, &auth.actor,
            ).map_err(fact_error)?;
            if receipt.status != "already_present" {
                state.qcache.clear();
            }
            Ok(Json(serde_json::to_value(receipt).unwrap_or_else(|_| json!({"status":"ok"}))))
        }
    }
}

#[derive(Debug, serde::Deserialize)]
pub struct ExplainHttpRequest {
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
    /// Opt-in dev/bench stage timings and resolution counters — forwarded
    /// verbatim into the core request; default false keeps responses compact.
    #[serde(default)]
    pub include_metrics: bool,
    #[serde(default)]
    pub key: Option<String>,
}

/// POST /v1/explain: deterministic belief diagnostics over exactly the
/// credential-resolved project set. Foreign or unsupported facts are
/// indistinguishable from missing ones — one uniform `not_found_or_ineligible`
/// with zero metadata leak.
pub async fn explain_handler(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<ExplainHttpRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let key = crate::key_from_headers(&headers, req.key.as_deref());
    let projects = state.policy.resolve(key.as_deref());
    let core_req = facts::explain::ExplainRequest {
        fact_id: req.fact_id.clone(),
        subject: req.subject.clone(),
        predicate: req.predicate.clone(),
        query: req.query.clone(),
        as_of: req.as_of.clone(),
        scope: req.scope.clone(),
        include_metrics: req.include_metrics,
    };
    // Same two-phase discipline as search and profile: the snapshot captures
    // every SQL input under the store lock, the guard drops immediately, and
    // truth resolution plus response construction run off-lock inside the
    // blocking worker.
    tokio::task::spawn_blocking(move || {
        let snapshot = {
            let guard = crate::lock_store(&state)?;
            facts::explain::explain_snapshot(&guard, &projects, &core_req).map_err(fact_error)?
        };
        let response = snapshot.finalize_response().map_err(fact_error)?;
        Ok::<_, (StatusCode, Json<Value>)>(Json(serde_json::to_value(response).unwrap_or_else(|_| json!({"status":"error"}))))
    }).await.map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "explain worker failed"}))))?
}
