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
use ganesh_core::store::{self, Store};
use ganesh_core::types::ManifestEntry;
use serde_json::{json, Value};
use std::sync::Arc;

use crate::AppState;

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
fn authorize(state: &AppState, key: Option<&str>) -> Result<OwnerAuth, (StatusCode, Json<Value>)> {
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
    let guard = state.store.lock().unwrap();
    let rows = store::list_revisions(
        &guard,
        &auth.projects,
        q.project.as_deref().unwrap_or(""),
        q.scope.as_deref().unwrap_or(""),
        q.status.as_deref().unwrap_or(""),
        q.source_type.as_deref().unwrap_or(""),
    );
    Ok(Json(json!({ "revisions": rows })))
}

pub async fn revision_detail_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Query(q): Query<KeyQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let auth = authorize(&state, crate::key_from_headers(&headers, q.key.as_deref()).as_deref())?;
    let guard = state.store.lock().unwrap();
    let rows = store::list_revisions(&guard, &auth.projects, "", "", "", "");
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
    let guard = state.store.lock().unwrap();
    // Access rule: the timeline is visible only when the revision itself is
    // visible to this caller (or was before deletion — deleted revisions show
    // their purge events to the owner who is inspecting history).
    let rows = store::list_revisions(&guard, &auth.projects, "", "", "", "");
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
pub struct CorrectBody {
    key: Option<String>,
    /// Replacement claim text. When absent, only scope narrowing applies.
    new_text: Option<String>,
    /// Narrowed applicability scope (e.g. "staging"); empty keeps the original.
    narrow_scope: Option<String>,
    /// Optimistic concurrency precondition: the chain head the caller saw.
    expected_revision_id: Option<String>,
    /// Explicit support-link replacement. Absent: the predecessor's links are
    /// inherited — a correction never silently severs the claim's evidence
    /// contract. Present (even empty): the owner's informed decision.
    supports: Option<Vec<String>>,
    /// Owner note recorded in the audit timeline.
    reason: Option<String>,
    /// Explicit opt-in to partial supersession. Default is full: an owner
    /// correction — including scope narrowing ("all deployments" -> "staging
    /// only") — retires the overbroad predecessor everywhere, because the
    /// owner has asserted the old claim is wrong as stated.
    partial: Option<bool>,
    /// When the correction takes effect (YYYY-MM-DD). Default: the
    /// correction's creation date — a correction must never rewrite reads
    /// from before it existed.
    effective_from: Option<String>,
    /// Explicit escape hatch for correcting without an optimistic-concurrency
    /// precondition. Omitting expected_revision_id is otherwise a 400: silent
    /// blind corrections are exactly how stale-UI edits destroy newer work.
    force: Option<bool>,
    /// Optional updated Tier-2 typed fields for checkpoint/lesson corrections:
    /// a JSON object merged into the carried payload — present keys replace,
    /// null values delete. When absent while `new_text` rewrites content, the
    /// brief surfaces the corrected text itself and the pre-correction typed
    /// fields are marked stale rather than served as contradicted prose.
    #[serde(default)]
    tier2_update: Option<serde_json::Value>,
}

pub async fn correct_revision_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(body): Json<CorrectBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let key = crate::key_from_headers(&headers, body.key.as_deref());
    let auth = authorize(&state, key.as_deref())?;
    // Optimistic-concurrency precondition is mandatory: a correction issued
    // without the chain head the caller saw is a blind write, and blind
    // writes are how stale owner UIs silently destroy newer corrections.
    // `force: true` is the explicit, audit-marked escape hatch.
    let forced = body.force.unwrap_or(false);
    if body.expected_revision_id.is_none() && !forced {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "expected_revision_id required: pass the chain head you saw, or force: true to override"})),
        ));
    }
    // Caller-supplied effective_from is lexicographically compared against
    // as_of dates, so it must be a real YYYY-MM-DD date — same validation as
    // as_of itself.
    if let Some(f) = body.effective_from.as_deref().map(|f| f.trim()).filter(|f| !f.is_empty()) {
        // Real calendar dates, not shape plus broad ranges: 2026-02-31 passes
        // the naive check yet never occurs, and lexicographic windows would
        // silently mis-order it. Same rule as the import boundary.
        let valid = ganesh_core::types::valid_calendar_date(f);
        if !valid {
            return Err((StatusCode::BAD_REQUEST, Json(json!({"error": "invalid effective_from: expected YYYY-MM-DD"}))));
        }
    }
    let mut guard = state.store.lock().unwrap();

    let rows = store::list_revisions(&guard, &auth.projects, "", "", "", "");
    let Some(orig) = rows.iter().find(|r| r.revision == id).cloned() else {
        return Err((StatusCode::NOT_FOUND, Json(json!({"error": "revision not found or not visible"}))));
    };
    // Mutation authority keys on OWNERSHIP: visibility (public sphere or an
    // audience share) must never confer the right to alter another owner's
    // revision. 404 rather than 403 — existence of the revision is itself
    // not revealed beyond what reads already disclose.
    if !auth.owned.iter().any(|p| *p == orig.project) {
        return Err((StatusCode::NOT_FOUND, Json(json!({"error": "revision not found or not visible"}))));
    }

    // Optimistic concurrency: resolve the chain head; if it differs from what
    // the caller expects, the item changed while open — 409 with the newer payload.
    // Branching correction histories have several terminal heads, and they are
    // independent positions — never an arbitrary single successor. Correcting
    // a revision whose chain has branched is ambiguous: the owner must choose
    // a branch by posting against the chosen branch head itself.
    let heads: Vec<String> = store::chain_heads(&guard, &id).into_iter().collect();
    if heads.len() > 1 {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({
                "error": "conflict: correction history has branched — correct a chosen branch head",
                "ambiguous": true,
                "current_heads": heads,
            })),
        ));
    }
    let head = heads.into_iter().next().unwrap_or_else(|| id.clone());
    if let Some(expected) = &body.expected_revision_id {
        if *expected != head {
            let rows2 = store::list_revisions(&guard, &auth.projects, "", "", "", "");
            let newer = rows2.iter().find(|r| r.revision == head);
            return Err((
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "conflict: revision chain advanced while open",
                    "current_head": head,
                    "newer_revision": newer,
                })),
            ));
        }
    }

    // Tier-2 metadata carry-over, computed BEFORE the correction text so a
    // typed-metadata curation can re-render what the record says. Three
    // cases: (a) the owner supplies updated typed fields — merge, present
    // keys replace and null deletes, validate write-time caps and required
    // fields, sync the serving columns and re-render the passage text from
    // the merged payload; (b) the owner rewrites content with new_text but
    // supplies no typed update — the typed fields may now contradict the
    // authoritative prose, so the payload surfaces the corrected text and
    // marks the typed fields stale instead of serving contradictions;
    // (c) scope-only correction — the typed payload carries unchanged
    // because nothing it says was contradicted.
    let predecessor_tier2: Option<(String, String, String, String, String, String)> = guard
        .conn
        .query_row(
            "SELECT record_kind, category, use_when, check_locally, verification_status, payload_json FROM tier2_meta WHERE revision = ?1",
            rusqlite::params![head],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
        )
        .ok();
    // (kind, category, payload_json, use_when_col, check_locally_col, vstatus_col)
    let mut tier2_carry: Option<(String, String, String, String, String, String)> = None;
    let mut rendered_replacement: Option<String> = None;
    // The caps system exists because the brief budget is enforced at write
    // time, not by read-path truncation of meaningful content — so the
    // correction path is a write boundary too. Tier-2 corrected text carries
    // the same body cap as the original write; tier-1 evidence corrections
    // stay uncapped because verbatim evidence never enters the brief.
    if predecessor_tier2.is_some() {
        if let Some(t) = &body.new_text {
            if t.len() > ganesh_core::tier2::LESSON_BODY_CAP {
                return Err((StatusCode::BAD_REQUEST, Json(json!({
                    "error": format!("new_text is {} bytes, exceeding the {}-byte body cap for tier-2 records — distill and link evidence for detail", t.len(), ganesh_core::tier2::LESSON_BODY_CAP)
                }))));
            }
        }
    }
    // Freeform text correction and typed curation are mutually exclusive
    // correction dimensions: combining them would let the prose contradict
    // the typed projection in one and the same revision.
    if body.new_text.is_some() && body.tier2_update.is_some() {
        return Err((StatusCode::BAD_REQUEST, Json(json!({
            "error": "pass either new_text (freeform correction) or tier2_update (typed curation), not both"
        }))));
    }
    if let Some(u) = &body.tier2_update {
        if !u.is_object() {
            return Err((StatusCode::BAD_REQUEST, Json(json!({
                "error": "tier2_update must be an object of curatable field updates"
            }))));
        }
    }
    if body.tier2_update.is_some() && predecessor_tier2.is_none() {
        return Err((StatusCode::BAD_REQUEST, Json(json!({
            "error": "tier2_update targets typed tier-2 records; this revision is not a tier-2 record"
        }))));
    }
    if let Some((kind, category, pred_uw, pred_cl, pred_vs, payload)) = predecessor_tier2 {
        let mut obj: serde_json::Map<String, Value> = serde_json::from_str(&payload).ok().and_then(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        }).unwrap_or_default();
        let type_edited = body.new_text.is_some();
        match (&body.tier2_update, type_edited) {
            (Some(update), _) => {
                // The owner is explicitly curating typed state: any earlier
                // corrected-text fallback (from a text-only correction up the
                // lineage) is superseded by the typed projection, exactly as
                // a first correction with typed updates never sets it.
                obj.remove("corrected_text");
                obj.remove("typed_fields_stale");
                if let Value::Object(u) = update {
                    // Unknown keys are dead state — the renderer would never
                    // project them, so accepting them would silently drop
                    // owner intent. Validate against the curatable field set
                    // for the record kind before merging anything.
                    // NOTE: scope is deliberately absent — applicability
                    // scope lives in the revision column and is corrected
                    // through narrow_scope, never through typed curation.
                    let curatable: &[&str] = if kind == "lesson" {
                        &["use_when", "check_locally", "what_was_tried", "outcome", "verification_status", "category"]
                    } else {
                        &["objective", "completed_work", "last_verified_action", "blocker", "next_step", "workspace_rev", "verification_status"]
                    };
                    for k in u.keys() {
                        if !curatable.contains(&k.as_str()) {
                            return Err((StatusCode::BAD_REQUEST, Json(json!({
                                "error": format!("tier2_update key {k:?} is not a curatable {kind} field")
                            }))));
                        }
                    }
                    for (k, v) in u {
                        // Non-nullable metadata columns: null here does not
                        // mean "delete" — verification_status and category
                        // are columns with no empty state, and silently
                        // falling back to the predecessor's value would
                        // misrepresent the owner's intent. Reject explicitly.
                        if v.is_null() && matches!(k.as_str(), "verification_status" | "category") {
                            return Err((StatusCode::BAD_REQUEST, Json(json!({
                                "error": format!("tier2_update field {k} is not nullable — supply a valid value or omit the key")
                            }))));
                        }
                        // Whitespace parity with write time: blank-curated
                        // optional fields trim to absent rather than storing
                        // whitespace the renderer drops but the brief shows.
                        if let Value::String(s) = v {
                            if s.trim().is_empty() {
                                // Non-nullable columns have no empty state:
                                // a blank explicit value is as invalid as
                                // null, never a silent predecessor fallback.
                                if matches!(k.as_str(), "verification_status" | "category") {
                                    return Err((StatusCode::BAD_REQUEST, Json(json!({
                                        "error": format!("tier2_update field {k} is not nullable — blank values are rejected, not inherited")
                                    }))));
                                }
                                obj.remove(k);
                                continue;
                            }
                        }
                        if v.is_null() {
                            obj.remove(k);
                        } else {
                            obj.insert(k.clone(), v.clone());
                        }
                    }
                }
                // Validate the merged payload exactly as write time would:
                // the same per-field byte caps, the same body cap on the
                // re-rendered text, required fields present, and a valid
                // verification status. A correction must never produce a
                // record the write path itself would have rejected.
                for (k, v) in obj.iter() {
                    match v {
                        Value::Null => {}
                        Value::String(s) => {
                            if s.len() > ganesh_core::tier2::TIER2_FIELD_CAP {
                                return Err((StatusCode::BAD_REQUEST, Json(json!({
                                    "error": format!("tier2_update field {k} is {} bytes, exceeding the {}-byte field cap", s.len(), ganesh_core::tier2::TIER2_FIELD_CAP)
                                }))));
                            }
                        }
                        // Non-string typed state cannot survive the canonical
                        // renderer (which projects as_str), so accepting it
                        // would split the brief's verbatim projection from the
                        // re-rendered passage text — one record, two truths.
                        _ => {
                            return Err((StatusCode::BAD_REQUEST, Json(json!({
                                "error": format!("tier2_update field {k} must be a string or null")
                            }))));
                        }
                    }
                }
                if let Some(vs) = obj.get("verification_status").and_then(Value::as_str) {
                    if !ganesh_core::tier2::VALID_STATUSES.contains(&vs) {
                        return Err((StatusCode::BAD_REQUEST, Json(json!({
                            "error": format!("verification_status must be one of {}", ganesh_core::tier2::VALID_STATUSES.join("|"))
                        }))));
                    }
                }
                // Write-time constraints the merge must not bypass: category
                // vocabulary and the imperative-trigger form that makes
                // lessons load at all (FrontierMemory 1.0 — passive summaries
                // are ignored by design).
                if kind == "lesson" {
                    if let Some(cat) = obj.get("category").and_then(Value::as_str) {
                        if !ganesh_core::tier2::VALID_CATEGORIES.contains(&cat) {
                            return Err((StatusCode::BAD_REQUEST, Json(json!({
                                "error": format!("category must be one of {}", ganesh_core::tier2::VALID_CATEGORIES.join("|"))
                            }))));
                        }
                    }
                    if let Some(uw) = obj.get("use_when").and_then(Value::as_str) {
                        if uw.trim().is_empty() || !uw.trim().to_ascii_lowercase().starts_with("use when") {
                            return Err((StatusCode::BAD_REQUEST, Json(json!({
                                "error": "use_when must be a non-empty imperative trigger of the form \"Use when...\""
                            }))));
                        }
                    }
                }
                let rendered = match kind.as_str() {
                    "lesson" => ganesh_core::tier2::render_lesson_payload(&obj),
                    _ => ganesh_core::tier2::render_checkpoint_payload(&obj),
                };
                let Some(rendered) = rendered else {
                    return Err((StatusCode::BAD_REQUEST, Json(json!({
                        "error": "tier2_update would hollow out required typed fields — the record must keep its mandatory content"
                    }))));
                };
                if rendered.len() > ganesh_core::tier2::LESSON_BODY_CAP {
                    return Err((StatusCode::BAD_REQUEST, Json(json!({
                        "error": format!("re-rendered body {} bytes exceeds the {}-byte cap", rendered.len(), ganesh_core::tier2::LESSON_BODY_CAP)
                    }))));
                }
                rendered_replacement = Some(rendered);
            }
            (None, true) => {
                obj.clear();
                obj.insert("corrected_text".to_string(), json!(body.new_text.clone().unwrap_or_default()));
                obj.insert("typed_fields_stale".to_string(), json!(true));
            }
            (None, false) => {}
        }
        let payload_out = serde_json::to_string(&Value::Object(obj.clone())).unwrap_or_else(|_| "{}".to_string());
        // Serving columns sync FROM THE MERGED PAYLOAD — never blindly
        // carried. Whatever briefs project, searches match and citations
        // open, all three read the same typed state.
        if obj.get("typed_fields_stale").and_then(Value::as_bool).unwrap_or(false) {
            // Text-only correction: the typed fields no longer describe the
            // authoritative prose, so nothing typed may serve — and the
            // rewritten freeform text must never inherit a stale
            // "observed"/"verified" stamp it did not earn.
            tier2_carry = Some((kind, category, payload_out, String::new(), String::new(), "unverified".to_string()));
        } else {
            let col_uw = obj.get("use_when").and_then(Value::as_str).map(str::to_string).unwrap_or(pred_uw);
            let col_cl = obj.get("check_locally").and_then(Value::as_str).map(str::to_string).unwrap_or(pred_cl);
            let col_vs = obj.get("verification_status").and_then(Value::as_str).map(str::to_string).unwrap_or(pred_vs);
            let col_cat = obj.get("category").and_then(Value::as_str).map(str::to_string).unwrap_or(category);
            tier2_carry = Some((kind, col_cat, payload_out, col_uw, col_cl, col_vs));
        }
    }

    // Compose the correction text: replacement, narrowed applicability note,
    // re-rendered typed payload for metadata curations, or verbatim
    // carry-over when only scope narrows.
    let original_text: String = store::revision_passages(&guard, &head)
        .iter()
        .map(|(_, _, t)| t.clone())
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut new_text = match (&body.new_text, &body.narrow_scope) {
        (Some(t), _) if !t.trim().is_empty() => t.clone(),
        (None, Some(scope)) if !scope.trim().is_empty() => original_text.clone(),
        // Typed-metadata curation is itself a correction dimension since the
        // tier-2 payload carries served state.
        (None, _) if body.tier2_update.is_some() => original_text.clone(),
        _ => {
            return Err((StatusCode::BAD_REQUEST, Json(json!({"error": "new_text, narrow_scope or tier2_update required"}))));
        }
    };
    // Metadata curations re-render the searchable/citable passage text from
    // the merged typed payload with the canonical formatter: /v1/brief,
    // /v1/search and open_citation all project one and the same record.
    if body.new_text.is_none() {
        if let Some(rendered) = rendered_replacement {
            new_text = rendered;
        }
    }

    // Lifecycle metadata comes from the chain HEAD, not the URL-named
    // revision: correcting through an older revision must not silently undo
    // scope narrowings, audience changes or authority evolution that later
    // corrections established. orig keys existence and ownership only.
    let head_row = rows.iter().find(|r| r.revision == head).cloned().unwrap_or_else(|| orig.clone());
    let head_occurred_at: Option<String> = guard.conn.query_row(
        "SELECT occurred_at FROM revisions WHERE revision = ?1",
        rusqlite::params![head],
        |r| r.get::<_, Option<String>>(0),
    ).ok().flatten().filter(|s| !s.trim().is_empty());
    // Support links are part of the claim's evidence contract: silently
    // dropping them converts a multi-source-supported claim into a
    // self-grounded one, so later revocation of its evidence no longer
    // invalidates it. Corrections inherit the predecessor's links by default;
    // an explicit `supports` array in the request is the informed owner
    // decision to replace (or deliberately clear) them.
    let inherited_supports: Vec<String> = {
        let mut stmt = guard.conn.prepare("SELECT support_revision FROM supports WHERE claim_revision = ?1")
            .expect("supports query");
        stmt.query_map(rusqlite::params![head], |r| r.get::<_, String>(0))
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    };
    let supports = match &body.supports {
        Some(explicit) => explicit.clone(),
        None => inherited_supports,
    };

    // Unique owner-correction revision id: head plus ordinal suffix.
    let ordinal = {
        let mut n = 1usize;
        loop {
            let cand = format!("{}-oc{}", head, n);
            let exists = store::revision_exists(&guard, &cand);
            if !exists {
                break n;
            }
            n += 1;
        }
    };
    let new_revision = format!("{}-oc{}", head, ordinal);
    let bytes = new_text.as_bytes().to_vec();
    let entry = ManifestEntry {
        article_id: head_row.article_id.clone(),
        title: head_row.title.clone(),
        pageid: 0,
        revision: new_revision.clone(),
        revision_url: String::new(),
        publisher: "owner".to_string(),
        url: String::new(),
        license: String::new(),
        license_url: String::new(),
        permission: String::new(),
        retrieved: String::new(),
        bytes: bytes.len() as u64,
        sha256: ganesh_core::citation::sha256_hex(&bytes),
        file: String::new(),
        family: String::new(),
        effective_from: Some(match body.effective_from.as_deref() {
            Some(f) if !f.trim().is_empty() => f.trim().to_string(),
            _ => ganesh_core::types::now_iso()[..10].to_string(),
        }),
        effective_until: None,
        // Corrections keep the original event time: fixing a typo in last
        // week's checkpoint must not jump it ahead of today's active work.
        // Only if the chain head somehow carries no event time does the
        // correction stamp its own.
        occurred_at: Some(head_occurred_at.clone().unwrap_or_else(ganesh_core::types::now_rfc3339)),
        author: auth.actor.clone(),
        source_type: head_row.source_type.clone(),
        project: head_row.project.clone(),
        // Normalize owner-written scopes (trim + lowercase): the free-text UI
        // field makes "Staging"/"staging " easy typos, and scope comparisons
        // must never silently miss on casing or whitespace.
        scope: body.narrow_scope.as_deref().map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()).unwrap_or_else(|| head_row.scope.clone()),
        authority: head_row.authority.max(1),
        supersedes: Some(head.clone()),
        supersede_mode: if body.partial.unwrap_or(false) {
            "partial".to_string()
        } else {
            "full".to_string()
        },
        claim_key: head_row.claim_key.clone(),
        audience: head_row.audience.clone(),
        supports,
    };
    let detail = format!(
        "{}{} corrected {head}: {}",
        if forced { "[forced] " } else { "" },
        auth.actor,
        body.reason.as_deref().unwrap_or("")
    );
    // Mandatory grounding is a write-time invariant the correction path
    // must re-prove: the explicit supports array is the owner's informed
    // replacement, not a bypass. Every final link must exist, be tier-1 and
    // be home-visible exactly as at write time — arbitrary strings are
    // rejected, not recorded — and a correction that would leave an
    // observed or cross-project-published record ungrounded fails closed.
    // The owner's legitimate levers are explicit: downgrade
    // verification_status or withdraw the audience first, then clear.
    if let Some((_, _, _, _, _, final_vs)) = &tier2_carry {
        let home_context = [entry.project.clone()];
        for sup in &entry.supports {
            if let Err(e) = ganesh_core::tier2::validate_support(&guard, sup, &home_context) {
                return Err((StatusCode::BAD_REQUEST, Json(json!({
                    "error": format!("corrected support links must satisfy write-time grounding rules: {e}")
                }))));
            }
        }
        let cross_project = !entry.audience.is_empty();
        if entry.supports.is_empty() && (final_vs == "observed" || cross_project) {
            return Err((StatusCode::BAD_REQUEST, Json(json!({
                "error": format!(
                    "correction would leave the record ungrounded: verification_status={final_vs}{} requires at least one tier-1 support — downgrade verification_status or withdraw the audience before clearing supports",
                    if cross_project { " with cross-project audience" } else { "" }
                )
            }))));
        }
    }

    let outcome = {
        let store_ref: &mut Store = &mut guard;
        // Correction import, its audit record AND the tier-2 metadata
        // carry-over commit in one transaction — a crash can never leave an
        // unaudited correction or a corrected revision without its metadata.
        let carry = tier2_carry.clone();
        let new_rev = new_revision.clone();
        store_ref.import_snapshot_with_event_hook(&entry, &bytes, Some(("correct", &detail)), move |tx| {
            if let Some((kind, category, payload, use_when, check_locally, vstatus)) = carry {
                // Columns were synced from the merged payload at composition
                // time — the serving columns, the payload projection and the
                // re-rendered passage text are one consistent typed state.
                tx.execute(
                    "INSERT INTO tier2_meta (revision, record_kind, category, use_when, check_locally, verification_status, payload_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    rusqlite::params![new_rev, kind, category, use_when, check_locally, vstatus, payload],
                ).map_err(ganesh_core::store::StoreError::Sqlite)?;
            }
            Ok(())
        })
    };
    match outcome {
        Ok(_) => {
            // Rebuild failures must never vanish into `.ok()`: the correction
            // is durably committed but search would serve a stale index with
            // no signal anywhere. Log the error, record the degradation for
            // /v1/health, and tell the caller exactly what state they are in.
            let index_status = match guard.rebuild_index() {
                Ok(_) => {
                    state.index_degraded.store(false, std::sync::atomic::Ordering::Relaxed);
                    "rebuilt"
                }
                Err(e) => {
                    eprintln!("index rebuild after correction of {head} failed: {e}");
                    state.index_degraded.store(true, std::sync::atomic::Ordering::Relaxed);
                    "degraded"
                }
            };
            Ok(Json(json!({
                "status": "corrected",
                "revision": new_revision,
                "supersedes": head,
                "scope": entry.scope,
                "index_status": index_status,
            })))
        }
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("{e:?}")})))),
    }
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
    let guard = state.store.lock().unwrap();
    let rows = store::list_revisions(&guard, &auth.projects, "", "", "", "");
    let orig = rows.iter().find(|r| r.revision == id);
    // Ownership-keyed mutation authority, same rule as correct/delete:
    // a share recipient must never withdraw the owner's revision.
    match orig {
        Some(row) if auth.owned.iter().any(|p| *p == row.project) => {}
        _ => return Err((StatusCode::NOT_FOUND, Json(json!({"error": "revision not found or not visible"})))),
    }
    let actor_detail = format!(
        "{}: {}",
        auth.actor,
        body.reason.as_deref().unwrap_or("")
    );
    match store::withdraw_revision(&guard, &id, &actor_detail) {
        Ok(()) => Ok(Json(json!({"status": "withdrawn", "revision": id}))),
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
    let guard = state.store.lock().unwrap();
    let rows = store::list_revisions(&guard, &auth.projects, "", "", "", "");
    let orig = rows.iter().find(|r| r.revision == id);
    match orig {
        Some(row) if auth.owned.iter().any(|p| *p == row.project) => {}
        _ => return Err((StatusCode::NOT_FOUND, Json(json!({"error": "revision not found or not visible"})))),
    }
    let actor_detail = format!(
        "{}: {}",
        auth.actor,
        body.reason.as_deref().unwrap_or("")
    );
    match store::revoke_with_actor(&guard, &id, target, &actor_detail) {
        Ok(()) => Ok(Json(json!({"status": "revoked", "revision": id, "project": target}))),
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
    let guard = state.store.lock().unwrap();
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
        Ok((revs, passages)) => Ok(Json(json!({
            "status": "deleted",
            "source": id,
            "revisions_removed": revs,
            "passages_purged": passages,
        }))),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("{e:?}")})))),
    }
}

#[derive(serde::Deserialize)]
pub struct ValueQuery {
    key: Option<String>,
    project: Option<String>,
    from: Option<String>,
    to: Option<String>,
}

/// Owner value view: deliveries, citation opens, reported uses and observed
/// outcomes per revision, with unknown outcomes counted as unknown — never
/// guessed.
///
/// Visibility contract (the one-access-decision rule, strictly scoped to the
/// caller's authorized projects):
/// - Events attach to revisions visible to this caller. Revisions in
///   unowned, unshared or revoked projects are excluded entirely — restricted
///   memory cannot leak even its existence through aggregate counts.
/// - HISTORICAL and SUPERSEDED revisions remain visible for owner value
///   auditing on purpose: supersession retires a revision from current reads,
///   not from the record of what was delivered and used. The revision rows
///   still exist and remain visible, so their usage history stays auditable.
/// - DELETED revisions are filtered out cleanly: deletion purges the
///   revision row (retention compliance), and since visibility can no longer
///   be established, their usage events drop out of the view entirely.
///   Free-text notes on surviving rows are scrubbed to '[purged]' at
///   deletion time.
/// - A `project` filter outside the caller's authorized projects yields a
///   clean empty result — never cross-project activity metadata.
pub async fn value_handler(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Query(q): Query<ValueQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let auth = authorize(&state, crate::key_from_headers(&headers, q.key.as_deref()).as_deref())?;
    for (field, v) in [("from", &q.from), ("to", &q.to)] {
        if let Some(d) = v.as_deref().filter(|d| !d.is_empty()) {
            if !ganesh_core::types::valid_calendar_date(d) {
                return Err((StatusCode::BAD_REQUEST, Json(json!({"error": format!("invalid {field}: expected YYYY-MM-DD")}))));
            }
        }
    }
    let guard = state.store.lock().unwrap();
    let metas = store::all_revision_meta(&guard);
    let visible: std::collections::HashSet<String> = metas
        .iter()
        .filter(|m| store::visible_to(&guard, m, &auth.projects))
        .map(|m| m.revision.clone())
        .collect();
    let home_of: std::collections::HashMap<String, String> = metas
        .iter()
        .map(|m| (m.revision.clone(), m.project.clone()))
        .collect();

    // Event scan within the optional window. ts is ISO; date filters compare
    // the first 10 chars lexicographically — valid calendar dates order
    // correctly.
    let mut events: Vec<(String, String, String, String, String, String)> = Vec::new();
    if let Ok(mut stmt) = guard.conn.prepare(
        "SELECT ts, event_type, revision, project, actor, detail FROM usage_events ORDER BY id"
    ) {
        if let Ok(rows) = stmt.query_map(rusqlite::params![], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?,
                row.get::<_, String>(3)?, row.get::<_, String>(4)?, row.get::<_, String>(5)?))
        }) {
            for r in rows.flatten() {
                let day = r.0.get(..10).unwrap_or("").to_string();
                if let Some(f) = q.from.as_deref().filter(|f| !f.is_empty()) {
                    if day.as_str() < f { continue; }
                }
                if let Some(t) = q.to.as_deref().filter(|t| !t.is_empty()) {
                    if day.as_str() > t { continue; }
                }
                events.push(r);
            }
        }
    }
    // Visibility + optional project filter. The project filter matches the
    // activity context recorded on the event — and a filter outside the
    // caller's authorized projects matches nothing, cleanly: auditing
    // activity in a project the caller cannot read would leak cross-project
    // activity metadata even when every revision rows is individually
    // visible.
    let project_filter = q.project.as_deref().unwrap_or("").trim().to_string();
    let filter_permitted = project_filter.is_empty() || auth.projects.iter().any(|p| *p == project_filter);
    // Activity-project authorization applies to EVERY event, not only when
    // an explicit filter is present: an event recorded against recipient
    // project B discloses recipient identity, installation actor, timing and
    // outcome-chain metadata of project-B activity, so a caller authorized
    // only for project A must never roll it up — filtered or not. Events
    // whose recipient is honestly "unknown" carry no project attribution by
    // construction, so they may appear in unfiltered rollups (never in
    // project-filtered ones) — they cannot identify unauthorized recipient
    // activity because they do not identify any recipient at all.
    // "unknown" rows are not a free pass: they still carry the actor
    // installation name, free-text detail and timing of activity in SOME
    // project the viewer may not be authorized for. They roll up only for a
    // viewer whose authorized projects cover EVERY project of the acting
    // installation's keys — so no matter which project the unattributed
    // activity actually occurred in, the viewer is authorized for it.
    let mut install_projects: std::collections::HashMap<String, std::collections::HashSet<String>> = std::collections::HashMap::new();
    for entry in state.policy.keys.values() {
        install_projects.entry(entry.installation.clone()).or_default().extend(entry.projects.iter().cloned());
    }
    events.retain(|e| {
        let activity_permitted = if e.3 == "unknown" {
            install_projects.get(&e.4).map(|acting| acting.iter().all(|p| auth.projects.iter().any(|ap| ap == p))).unwrap_or(false)
        } else {
            auth.projects.iter().any(|p| *p == e.3)
        };
        visible.contains(&e.2)
            && filter_permitted
            && activity_permitted
            && (project_filter.is_empty() || e.3 == project_filter)
    });

    // Per-revision rollup.
    let mut per_rev: std::collections::BTreeMap<String, serde_json::Map<String, Value>> = std::collections::BTreeMap::new();
    let mut totals = serde_json::Map::new();
    for key in ["deliveries", "citations_opened", "reported_uses", "outcomes_helpful", "outcomes_unhelpful", "outcomes_declined"] {
        totals.insert(key.to_string(), json!(0));
    }
    let mut bump = |rev: &str, field: &str| {
        let entry = per_rev.entry(rev.to_string()).or_insert_with(|| {
            let mut m = serde_json::Map::new();
            m.insert("revision".into(), json!(rev));
            m.insert("home_project".into(), json!(home_of.get(rev).cloned().unwrap_or_default()));
            for k in ["deliveries", "citations_opened", "reported_uses", "outcomes_helpful", "outcomes_unhelpful", "outcomes_declined"] {
                m.insert(k.into(), json!(0));
            }
            m
        });
        let cur = entry.get(field).and_then(Value::as_i64).unwrap_or(0);
        entry.insert(field.to_string(), json!(cur + 1));
        let tcur = totals.get(field).and_then(Value::as_i64).unwrap_or(0);
        totals.insert(field.to_string(), json!(tcur + 1));
    };
    for (_, etype, rev, _, _, _) in &events {
        match etype.as_str() {
            "delivered" => bump(rev, "deliveries"),
            "citation_opened" => bump(rev, "citations_opened"),
            "used" => bump(rev, "reported_uses"),
            "helpful" => { bump(rev, "reported_uses"); bump(rev, "outcomes_helpful"); }
            "unhelpful" => { bump(rev, "reported_uses"); bump(rev, "outcomes_unhelpful"); }
            "declined" => bump(rev, "outcomes_declined"),
            _ => {}
        }
    }
    // Unknown outcomes: deliveries lacking any observed outcome report, per
    // revision — explicitly counted, never guessed. Declined IS an observed
    // outcome (the agent actively refused), so it is not unknown.
    let mut unknown_total = 0i64;
    for (_, m) in per_rev.iter_mut() {
        let d = m.get("deliveries").and_then(Value::as_i64).unwrap_or(0);
        // reported_uses counts exactly the used+helpful+unhelpful events
        // (one bump per event); declined is tracked separately. Observed
        // outcomes are their sum — everything else delivered is unknown.
        let observed = m.get("reported_uses").and_then(Value::as_i64).unwrap_or(0)
            + m.get("outcomes_declined").and_then(Value::as_i64).unwrap_or(0);
        let unknown = (d - observed).max(0);
        m.insert("outcomes_unknown".into(), json!(unknown));
        unknown_total += unknown;
    }
    totals.insert("outcomes_unknown".into(), json!(unknown_total));

    // Traceable examples: recent deliveries with their same-actor downstream
    // chain (citation opens and outcomes), newest first, bounded.
    let mut examples = Vec::new();
    let deliveries: Vec<&(String, String, String, String, String, String)> = events.iter().filter(|e| e.1 == "delivered").collect();
    for d in deliveries.iter().rev().take(20) {
        let (ts, _, rev, project, actor, detail) = d;
        // Chain attribution must be exact: same revision, same actor, same
        // ACTIVITY project, and at-or-after this delivery — otherwise an
        // outcome from an earlier delivery or another project silently
        // attaches to a newer delivery row.
        let chain: Vec<Value> = events.iter()
            .filter(|e| e.2 == *rev && e.4 == *actor && e.3 == *project && e.1 != "delivered" && e.0.as_str() >= ts.as_str())
            .map(|e| json!({ "ts": e.0, "event": e.1, "detail": e.5 }))
            .collect();
        // Unknown means no outcome REPORT — consistent with outcomes_unknown,
        // which counts citation_opened as not-an-outcome. Citation opens stay
        // in the chain for traceability when real outcomes exist, but a
        // citation-only chain is still an unknown outcome.
        let has_outcome = chain.iter().any(|c| matches!(c["event"].as_str(), Some("used") | Some("helpful") | Some("unhelpful") | Some("declined")));
        examples.push(json!({
            "revision": rev,
            "delivered_at": ts,
            "project": project,
            "actor": actor,
            "via": detail,
            "outcome": if has_outcome { json!(chain) } else { json!("unknown") },
        }));
    }

    Ok(Json(json!({
        "project_filter": project_filter,
        "from": q.from.as_deref().unwrap_or(""),
        "to": q.to.as_deref().unwrap_or(""),
        "totals": Value::Object(totals),
        "revisions": per_rev.into_values().collect::<Vec<_>>(),
        "examples": examples,
    })))
}

/// Embedded owner UI: zero external dependencies, vanilla JS against the API.
pub async fn ui_handler() -> Html<&'static str> {
    Html(include_str!("ui.html"))
}
