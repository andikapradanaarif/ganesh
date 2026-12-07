//! Owner Web API (M2 phase 2): inspection, correction with optimistic
//! concurrency, withdrawal, and source deletion — strictly owner-authenticated
//! under the credential policy. All mutations flow through the same
//! ganesh-core store service used by REST search and MCP.

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::Html,
    Json,
};
use ganesh_core::store::{self};
use serde_json::{json, Value};
use std::sync::Arc;

use crate::AppState;

pub mod correct;
pub mod value;

pub use correct::*;
pub use value::*;


pub(crate) fn store500(e: ganesh_core::store::StoreError) -> (StatusCode, Json<Value>) {
    (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("store error: {e}")})))
}

/// Owner authorization result: read visibility, mutation authority, and the
/// non-secret actor label are deliberately distinct. `projects` carries the
/// implicit public sphere for read filtering; `owned` does not — mutation
/// authority over a revision requires its project in `owned`. `actor` is the
/// installation label recorded in authorship/audit, NEVER the bearer key.
pub struct OwnerAuth {
    pub projects: Vec<String>,
    pub owned: Vec<String>,
    pub actor: String,
}


/// Owner authorization: the resolved key must carry `owner: true` in policy.
pub(crate) fn authorize(state: &AppState, key: Option<&str>) -> Result<OwnerAuth, (StatusCode, Json<Value>)> {
    let Some(k) = key else {
        return Err((StatusCode::FORBIDDEN, Json(json!({"error": "owner credential required"}))));
    };
    let entry = state.policy.keys.get(k);
    match entry {
        Some(e) if e.owner => {
            let actor = {
                let label = e.installation.trim();
                if label.is_empty() { "owner".to_string() } else { label.to_string() }
            };
            Ok(OwnerAuth {
                projects: state.policy.resolve(Some(k)),
                owned: state.policy.owned_projects(Some(k)),
                actor,
            })
        }
        _ => Err((StatusCode::FORBIDDEN, Json(json!({"error": "owner credential required"})))),
    }
}


#[derive(serde::Deserialize)]
pub struct KeyQuery {
    key: Option<String>,
}


#[derive(serde::Deserialize)]
pub struct ListQuery {
    key: Option<String>,
    project: Option<String>,
    scope: Option<String>,
    status: Option<String>,
    source_type: Option<String>,
}


pub async fn list_revisions_handler(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Query(q): Query<ListQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let auth = authorize(&state, crate::key_from_headers(&headers, q.key.as_deref()).as_deref())?;
    let guard = crate::lock_store(&state)?;
    let rows = store::list_revisions(
        &guard,
        &auth.projects,
        q.project.as_deref().unwrap_or(""),
        q.scope.as_deref().unwrap_or(""),
        q.status.as_deref().unwrap_or(""),
        q.source_type.as_deref().unwrap_or(""),
    ).map_err(store500)?;
    Ok(Json(json!({ "revisions": rows })))
}


pub async fn revision_detail_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Query(q): Query<KeyQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let auth = authorize(&state, crate::key_from_headers(&headers, q.key.as_deref()).as_deref())?;
    let guard = crate::lock_store(&state)?;
    let rows = store::list_revisions(&guard, &auth.projects, "", "", "", "").map_err(store500)?;
    let Some(row) = rows.iter().find(|r| r.revision == id) else {
        return Err((StatusCode::NOT_FOUND, Json(json!({"error": "revision not found or not visible"}))));
    };
    let passages = store::revision_passages(&guard, &id);
    Ok(Json(json!({
        "revision": row,
        "passages": passages.iter().map(|(pid, section, text)| json!({
            "passage_id": pid, "section": section, "text": text,
        })).collect::<Vec<_>>(),
    })))
}


pub async fn revision_timeline_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Query(q): Query<KeyQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let auth = authorize(&state, crate::key_from_headers(&headers, q.key.as_deref()).as_deref())?;
    let guard = crate::lock_store(&state)?;
    // Access rule: the timeline is visible only when the revision itself is
    // visible to this caller (or was before deletion — deleted revisions show
    // their purge events to the owner who is inspecting history).
    let rows = store::list_revisions(&guard, &auth.projects, "", "", "", "").map_err(store500)?;
    let visible = rows.iter().any(|r| r.revision == id);
    let timeline = store::revision_timeline(&guard, &id);
    // Audit history uses the same access rules as the underlying material:
    // an invisible revision's timeline must not reveal existence, title or
    // path to owners of other projects — regardless of whether events exist.
    if !visible {
        return Err((StatusCode::NOT_FOUND, Json(json!({"error": "revision not found or not visible"}))));
    }
    Ok(Json(json!({
        "revision": id,
        "visible_now": visible,
        "events": timeline.iter().map(|(ts, event, detail)| json!({
            "ts": ts, "event": event, "detail": detail,
        })).collect::<Vec<_>>(),
    })))
}


#[derive(serde::Deserialize)]
pub struct WithdrawBody {
    key: Option<String>,
    reason: Option<String>,
}


pub async fn withdraw_revision_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(body): Json<WithdrawBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let key = crate::key_from_headers(&headers, body.key.as_deref());
    let auth = authorize(&state, key.as_deref())?;
    let guard = crate::lock_store(&state)?;
    let rows = store::list_revisions(&guard, &auth.projects, "", "", "", "").map_err(store500)?;
    let orig = rows.iter().find(|r| r.revision == id);
    // Ownership-keyed mutation authority, same rule as correct/delete:
    // a share recipient must never withdraw the owner's revision.
    match orig {
        Some(row) if auth.owned.contains(&row.project) => {}
        _ => return Err((StatusCode::NOT_FOUND, Json(json!({"error": "revision not found or not visible"})))),
    }
    let actor_detail = format!(
        "{}: {}",
        auth.actor,
        body.reason.as_deref().unwrap_or("")
    );
    match store::withdraw_revision(&guard, &id, &actor_detail) {
        Ok(()) => { state.qcache.clear(); Ok(Json(json!({"status": "withdrawn", "revision": id}))) },
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("{e:?}")})))),
    }
}


#[derive(serde::Deserialize)]
pub struct RevokeBody {
    key: Option<String>,
    /// Target project whose access is revoked — selective revocation, the
    /// per-project primitive withdrawal generalizes. Required.
    project: Option<String>,
    reason: Option<String>,
}


/// Selective revocation: remove one project's access to a revision while
/// other projects retain it. Owner-authenticated, ownership-checked on the
/// revision's owning project — a share recipient can never revoke access to
/// someone else's material.
pub async fn revoke_revision_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(body): Json<RevokeBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let key = crate::key_from_headers(&headers, body.key.as_deref());
    let auth = authorize(&state, key.as_deref())?;
    let target = body.project.as_deref().map(str::trim).filter(|p| !p.is_empty());
    let Some(target) = target else {
        return Err((StatusCode::BAD_REQUEST, Json(json!({"error": "project required: the project whose access is revoked"}))));
    };
    let guard = crate::lock_store(&state)?;
    let rows = store::list_revisions(&guard, &auth.projects, "", "", "", "").map_err(store500)?;
    let orig = rows.iter().find(|r| r.revision == id);
    match orig {
        Some(row) if auth.owned.contains(&row.project) => {}
        _ => return Err((StatusCode::NOT_FOUND, Json(json!({"error": "revision not found or not visible"})))),
    }
    let actor_detail = format!(
        "{}: {}",
        auth.actor,
        body.reason.as_deref().unwrap_or("")
    );
    match store::revoke_with_actor(&guard, &id, target, &actor_detail) {
        Ok(()) => { state.qcache.clear(); Ok(Json(json!({"status": "revoked", "revision": id, "project": target}))) },
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("{e:?}")})))),
    }
}


#[derive(serde::Deserialize)]
pub struct DeleteQuery {
    key: Option<String>,
    reason: Option<String>,
}


pub async fn delete_source_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Query(q): Query<DeleteQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let auth = authorize(&state, crate::key_from_headers(&headers, q.key.as_deref()).as_deref())?;
    let guard = crate::lock_store(&state)?;
    // Deletion authority keys on OWNERSHIP, not visibility: every revision
    // of the source must belong to a project in the caller's key. Read-grant
    // visibility is wrong in both directions — it would let anyone a public
    // or audience-shared source was shared WITH destroy the owner's data,
    // and it would deadlock retention compliance because withdrawal makes a
    // revision invisible to its own owner. 404 keeps existence hidden.
    // Note: `owned` excludes the implicit public sphere — a key administers
    // public content only when "public" is explicitly in its project list.
    let (total, non_owned) = store::source_deletion_authority(&guard, &id, &auth.owned);
    if total == 0 || non_owned > 0 {
        return Err((StatusCode::NOT_FOUND, Json(json!({"error": "source not found or not visible"}))));
    }
    let actor_detail = format!(
        "{}: {}",
        auth.actor,
        q.reason.as_deref().unwrap_or("")
    );
    match store::delete_source(&guard, &id, &actor_detail) {
        Ok((revs, passages)) => { state.qcache.clear(); Ok(Json(json!({
            "status": "deleted",
            "source": id,
            "revisions_removed": revs,
            "passages_purged": passages,
        })))
        }
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("{e:?}")})))),
    }
}


/// Selective per-revision purge — the retention-granularity primitive the
/// source-level delete cannot express: one lesson out of an `ls-<project>`
/// stream, one backing evidence revision, exactly one revision row.
///
/// Authority keys on OWNERSHIP, never visibility. `list_revisions` is the
/// wrong oracle here in both directions: it would let share recipients probe
/// or destroy owner content, and because withdrawal hides a revision from
/// every listing it would deadlock retention compliance — an owner who
/// withdraws first could never purge afterward. `revision_owner_project`
/// reads pure existence instead. The 404 is deliberately oracle-free:
/// cross-project owners and share recipients cannot distinguish "does not
/// exist" from "not yours".
pub async fn delete_revision_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Query(q): Query<DeleteQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let auth = authorize(&state, crate::key_from_headers(&headers, q.key.as_deref()).as_deref())?;
    let guard = crate::lock_store(&state)?;
    match store::revision_owner_project(&guard, &id) {
        Some(project) if auth.owned.contains(&project) => {}
        _ => return Err((StatusCode::NOT_FOUND, Json(json!({"error": "revision not found or not visible"})))),
    }
    // The audit trail records the policy identity plus optional owner-supplied
    // reason — never the raw bearer key, which is a credential and must not
    // persist in cleartext anywhere in the database.
    let actor_detail = format!(
        "{}: {}",
        auth.actor,
        q.reason.as_deref().unwrap_or("")
    );
    match store::delete_revision_with_actor(&guard, &id, &actor_detail) {
        Ok(n) => { state.qcache.clear(); Ok(Json(json!({
            "status": "deleted",
            "revision": id,
            "passages_purged": n,
        })))
        }
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("{e:?}")})))),
    }
}


/// Embedded owner UI: zero external dependencies, vanilla JS against the API.
pub async fn ui_handler() -> Html<&'static str> {
    Html(include_str!("ui.html"))
}
