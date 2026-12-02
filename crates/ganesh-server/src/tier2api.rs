//! Tier-2 write API: evidence, checkpoint and lesson ingestion with durable
//! idempotent receipts. Handlers are thin: credential resolution, ownership
//! inputs, then one call into the shared core write logic — REST, MCP and the
//! capture spool all converge on the same behavior.

use axum::{
    extract::State,
    http::StatusCode,
    Json,
};
use ganesh_core::tier2::{self, Tier2Error};
use serde_json::{json, Value};
use std::sync::Arc;

use crate::AppState;

/// Agent-write authorization: distinct from owner authorization. Any
/// credentialed installation may write into projects its key owns; the actor
/// label is the non-secret installation name, never the bearer key.
pub struct WriterAuth {
    pub owned: Vec<String>,
    pub projects: Vec<String>,
    pub actor: String,
}

fn authorize_writer(state: &AppState, key: Option<&str>) -> WriterAuth {
    let actor = key
        .and_then(|k| state.policy.keys.get(k))
        .map(|e| {
            let t = e.installation.trim();
            if t.is_empty() { "agent".to_string() } else { t.to_string() }
        })
        .unwrap_or_else(|| "agent".to_string());
    WriterAuth {
        owned: state.policy.owned_projects(key),
        projects: state.policy.resolve(key),
        actor,
    }
}

fn map_err(e: Tier2Error) -> (StatusCode, Json<Value>) {
    match e {
        Tier2Error::Validation(m) => {
            // Grounding failures are a property of the WORLD (a support that
            // has not arrived yet), validation failures a property of the
            // BYTES (permanent). Capture dead-letters only the latter, so the
            // distinction is contractual here, pinned by the same tests that
            // pin the oracle-free message templates.
            // World-state failures are exactly the bare opaque template —
            // the target may simply not have been captured yet. Anything
            // with a type or content suffix (including "grounding must
            // bottom out in tier-1 evidence", a permanent byte-state type
            // error despite its vocabulary) is validation.
            // Grounding is exactly the ordering-transient templates: a
            // support or supersede target that has not been captured yet
            // can arrive on a later flush, so retrying is correct. Article
            // namespace conflicts are NOT ordering-transient — the
            // conflicting revisions belong to another project's writers,
            // whoever writes second fails regardless of flush order, and no
            // amount of retrying resolves it in normal operation. Retrying
            // forever would be false hope; dead-lettering surfaces the
            // failure explicitly for operator resolution.
            let bare = m.ends_with("is not usable");
            let ordering_transient = m.starts_with("support ") || m.starts_with("supersedes target ");
            let kind = if bare && ordering_transient { "grounding" } else { "validation" };
            (StatusCode::BAD_REQUEST, Json(json!({"error": m, "error_kind": kind})))
        }
        Tier2Error::Ownership(m) => (StatusCode::FORBIDDEN, Json(json!({"error": m}))),
        Tier2Error::Conflict(m) => (StatusCode::CONFLICT, Json(json!({"error": m}))),
        Tier2Error::Gone(event_id, revision) => (StatusCode::GONE, Json(json!({
            "status": "deleted_by_retention", "event_id": event_id, "revision": revision,
        }))),
        Tier2Error::Store(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("{e}")}))),
    }
}

/// Post-write index maintenance, same contract as owner corrections: failures
/// are logged and surfaced, never swallowed.
fn rebuild_and_status(state: &AppState, guard: &ganesh_core::store::Store) -> &'static str {
    match guard.rebuild_index() {
        Ok(_) => {
            state.index_degraded.store(false, std::sync::atomic::Ordering::Relaxed);
            "rebuilt"
        }
        Err(e) => {
            eprintln!("index rebuild after tier-2 write failed: {e}");
            state.index_degraded.store(true, std::sync::atomic::Ordering::Relaxed);
            "degraded"
        }
    }
}

/// Honest index health for idempotent replays: no rebuild is needed because
/// nothing changed, but the receipt must not claim a healthy index when the
/// service is actually degraded — the caller uses this signal operationally.
fn current_index_status(state: &AppState) -> &'static str {
    if state.index_degraded.load(std::sync::atomic::Ordering::Relaxed) {
        "degraded"
    } else {
        "rebuilt"
    }
}

fn receipt_json(r: &tier2::WriteReceipt, index_status: &str) -> Value {
    json!({
        "status": r.status,
        "event_id": r.event_id,
        "revision": r.revision,
        "citation": r.citation,
        "index_status": index_status,
    })
}

pub async fn evidence_handler(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let key = crate::key_from_headers(&headers, body.get("key").and_then(Value::as_str));
    let auth = authorize_writer(&state, key.as_deref());
    let spec: tier2::EvidenceSpec = serde_json::from_value(body)
        .map_err(|e| (StatusCode::BAD_REQUEST, Json(json!({"error": format!("malformed evidence spec: {e}")}))))?;
    let mut guard = state.store.lock().unwrap();
    match tier2::write_evidence(&mut guard, &spec, &auth.actor, &auth.owned, &auth.projects) {
        Ok(r) => {
            let index_status = if r.status == "accepted" { rebuild_and_status(&state, &guard) } else { current_index_status(&state) };
            Ok(Json(receipt_json(&r, index_status)))
        }
        Err(e) => Err(map_err(e)),
    }
}

pub async fn checkpoint_handler(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let key = crate::key_from_headers(&headers, body.get("key").and_then(Value::as_str));
    let auth = authorize_writer(&state, key.as_deref());
    let spec: tier2::CheckpointSpec = serde_json::from_value(body)
        .map_err(|e| (StatusCode::BAD_REQUEST, Json(json!({"error": format!("malformed checkpoint spec: {e}")}))))?;
    let mut guard = state.store.lock().unwrap();
    match tier2::write_checkpoint(&mut guard, &spec, &auth.actor, &auth.owned, &auth.projects) {
        Ok(r) => {
            let index_status = if r.status == "accepted" { rebuild_and_status(&state, &guard) } else { current_index_status(&state) };
            Ok(Json(receipt_json(&r, index_status)))
        }
        Err(e) => Err(map_err(e)),
    }
}

pub async fn lesson_handler(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let key = crate::key_from_headers(&headers, body.get("key").and_then(Value::as_str));
    let auth = authorize_writer(&state, key.as_deref());
    let spec: tier2::LessonSpec = serde_json::from_value(body)
        .map_err(|e| (StatusCode::BAD_REQUEST, Json(json!({"error": format!("malformed lesson spec: {e}")}))))?;
    // Standing sharing policy: publishing is disclosure, so every audience
    // target must be explicitly authorized — owned (same-project writes are
    // already authority-checked downstream) or listed in the key's
    // publish_targets. "public" is never implicit in either set.
    if !spec.audience.is_empty() {
        let permitted = state.policy.publish_permitted(key.as_deref());
        for target in &spec.audience {
            let t = target.trim();
            if !t.is_empty() && !permitted.iter().any(|p| p == t) {
                return Err((StatusCode::FORBIDDEN, Json(json!({
                    "error": format!("audience target {t:?} is not in this key's owned projects or publish_targets")
                }))));
            }
        }
    }
    let mut guard = state.store.lock().unwrap();
    match tier2::write_lesson(&mut guard, &spec, &auth.actor, &auth.owned, &auth.projects) {
        Ok(r) => {
            let index_status = if r.status == "accepted" { rebuild_and_status(&state, &guard) } else { current_index_status(&state) };
            Ok(Json(receipt_json(&r, index_status)))
        }
        Err(e) => Err(map_err(e)),
    }
}
