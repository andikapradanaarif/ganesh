//! Tier-2 grounded memory: checkpoints and lessons written through the service
//! boundary with deterministic validation, idempotent event acceptance and
//! mandatory tier-1 grounding. All write logic lives in the core so REST, MCP
//! and capture share one behavior; adapters are thin forwarders.
//!
//! Authority model: agent-written records are authority 0 (provenance
//! agent_reported), strictly below owner corrections (authority >= 1). Agent
//! writes never mutate tier-1 content and never supersede owner corrections.

use serde_json::json;
use super::*;


// ---------------------------------------------------------------------------
// POST /v1/checkpoints — tier-2 working-memory checkpoint
// ---------------------------------------------------------------------------

pub fn render_checkpoint(spec: &CheckpointSpec) -> String {
    let mut out = format!("Objective: {}", spec.objective.trim());
    for (label, v) in [
        ("Completed work", &spec.completed_work),
        ("Last verified action", &spec.last_verified_action),
        ("Blocker", &spec.blocker),
        ("Next step", &spec.next_step),
        ("Workspace revision", &spec.workspace_rev),
    ] {
        if let Some(v) = v.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            out.push_str(&format!("\n{label}: {v}"));
        }
    }
    out
}


/// Reconstruct the canonical searchable text from a merged typed payload —
/// the exact output `render_checkpoint` would have produced for these field
/// values. Owner corrections re-render through this so briefs, search and
/// citations can never disagree about what a record says. Returns None when
/// the payload lacks a non-empty objective (a malformed checkpoint).
pub fn render_checkpoint_payload(obj: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    let get = |k: &str| obj.get(k).and_then(serde_json::Value::as_str).map(str::to_string);
    let spec = CheckpointSpec {
        event_id: String::new(),
        project: String::new(),
        scope: String::new(),
        occurred_at: None,
        objective: get("objective")?,
        completed_work: get("completed_work"),
        last_verified_action: get("last_verified_action"),
        blocker: get("blocker"),
        next_step: get("next_step"),
        workspace_rev: get("workspace_rev"),
        verification_status: String::new(),
        supports: vec![],
        supersedes: None,
        inline_evidence: None,
    };
    if spec.objective.trim().is_empty() {
        return None;
    }
    Some(render_checkpoint(&spec))
}


/// Lesson analogue of `render_checkpoint_payload`: exact `render_lesson`
/// output for the merged typed fields, None when any required field is
/// missing or empty.
pub fn render_lesson_payload(obj: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    let get = |k: &str| obj.get(k).and_then(serde_json::Value::as_str).map(str::to_string).unwrap_or_default();
    let spec = LessonSpec {
        event_id: String::new(),
        occurred_at: None,
        project: String::new(),
        audience: vec![],
        category: String::new(),
        scope: String::new(),
        use_when: get("use_when"),
        check_locally: get("check_locally"),
        what_was_tried: get("what_was_tried"),
        outcome: get("outcome"),
        verification_status: String::new(),
        supports: vec![],
        supersedes: None,
        claim_key: String::new(),
        inline_evidence: None,
    };
    for v in [&spec.use_when, &spec.check_locally, &spec.what_was_tried, &spec.outcome] {
        if v.trim().is_empty() {
            return None;
        }
    }
    Some(render_lesson(&spec))
}


pub(crate) fn checkpoint_payload_json(spec: &CheckpointSpec) -> String {
    let mut obj = json!({ "objective": spec.objective.trim() });
    for (key, v) in [
        ("completed_work", &spec.completed_work),
        ("last_verified_action", &spec.last_verified_action),
        ("blocker", &spec.blocker),
        ("next_step", &spec.next_step),
        ("workspace_rev", &spec.workspace_rev),
    ] {
        if let Some(v) = v.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            obj[key] = json!(v);
        }
    }
    serde_json::to_string(&obj).unwrap()
}


// ---------------------------------------------------------------------------
// POST /v1/lessons — tier-2 reusable lesson, optionally cross-project
// ---------------------------------------------------------------------------

pub fn render_lesson(spec: &LessonSpec) -> String {
    format!(
        "{}\nCheck locally: {}\nWhat was tried: {}\nOutcome: {}",
        spec.use_when.trim(),
        spec.check_locally.trim(),
        spec.what_was_tried.trim(),
        spec.outcome.trim()
    )
}


pub(crate) fn lesson_payload_json(spec: &LessonSpec) -> String {
    serde_json::to_string(&json!({
        "use_when": spec.use_when.trim(),
        "check_locally": spec.check_locally.trim(),
        "what_was_tried": spec.what_was_tried.trim(),
        "outcome": spec.outcome.trim(),
    }))
    .unwrap()
}
