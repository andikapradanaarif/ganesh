//! Owner Web API (M2 phase 2): inspection, correction with optimistic
//! concurrency, withdrawal, and source deletion — strictly owner-authenticated
//! under the credential policy. All mutations flow through the same
//! ganesh-core store service used by REST search and MCP.

use axum::{
    extract::{Query, State},
    http::StatusCode,
    Json,
};
use ganesh_core::store::{self};
use serde_json::{json, Value};
use std::sync::Arc;

use crate::AppState;
use super::*;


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
    let guard = crate::lock_store(&state)?;
    let metas = store::all_revision_meta(&guard).map_err(store500)?;
    let mut visible: std::collections::HashSet<String> = std::collections::HashSet::new();
    for m in &metas {
        if store::visible_to(&guard, m, &auth.projects).map_err(store500)? {
            visible.insert(m.revision.clone());
        }
    }
    let home_of: std::collections::HashMap<String, String> = metas
        .iter()
        .map(|m| (m.revision.clone(), m.project.clone()))
        .collect();

    // Event scan within the optional window. ts is ISO; date filters compare
    // the first 10 chars lexicographically — valid calendar dates order
    // correctly.
    let mut events: Vec<(String, String, String, String, String, String)> = Vec::new();
    for r in store::usage_event_rows(&guard) {
        let day = r.0.get(..10).unwrap_or("").to_string();
        if let Some(f) = q.from.as_deref().filter(|f| !f.is_empty()) {
            if day.as_str() < f { continue; }
        }
        if let Some(t) = q.to.as_deref().filter(|t| !t.is_empty()) {
            if day.as_str() > t { continue; }
        }
        events.push(r);
    }
    // Visibility + optional project filter. The project filter matches the
    // activity context recorded on the event — and a filter outside the
    // caller's authorized projects matches nothing, cleanly: auditing
    // activity in a project the caller cannot read would leak cross-project
    // activity metadata even when every revision rows is individually
    // visible.
    let project_filter = q.project.as_deref().unwrap_or("").trim().to_string();
    let filter_permitted = project_filter.is_empty() || auth.projects.contains(&project_filter);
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
            auth.projects.contains(&e.3)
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
    for m in per_rev.values_mut() {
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
