//! Fail-closed processor-output schema validation: the fixed contract the
//! consolidation proposal document must satisfy before any record is built.

use serde_json::Value;

/// Fail-closed schema surface: wrong-SHAPED top-level arrays are malformed
/// processor output, not empty proposals. A processor emitting
/// "lessons": {} or "evidence": "..." is confused in a way that silently
/// collapsing to empty arrays would hide — the exact class of LLM-output
/// ambiguity this contract exists to catch.
pub(crate) fn validate_proposal_shape(proposal: &Value) -> Result<(), String> {
    // The document itself must be an object — [] or "not an object" are
    // malformed processor output, not empty successful proposals.
    let obj = match proposal.as_object() {
        Some(o) => o,
        None => return Err(format!("top-level proposal must be a JSON object, got {}", json_type(proposal))),
    };
    // The contract is FIXED, exactly like unknown CLI flags: a misspelled
    // key ("evidense", "completedWork") is processor confusion that must
    // surface as a schema error — never silently collapse into a successful
    // empty consolidation that bypasses even nonzero-on-rejection, because
    // no records are ever constructed from keys nobody reads.
    const TOP_LEVEL: [&str; 3] = ["evidence", "checkpoints", "lessons"];
    for key in obj.keys() {
        if !TOP_LEVEL.contains(&key.as_str()) {
            return Err(format!("unknown top-level key {key:?} — the proposal contract is fixed: evidence, checkpoints, lessons"));
        }
    }
    for key in TOP_LEVEL {
        let v = match proposal.get(key) {
            // All three arrays are required even when empty: an honest empty
            // consolidation is three empty arrays, while a MISSING array is
            // indistinguishable from a processor that never understood the
            // contract.
            None => return Err(format!("missing required top-level key {key:?} — an honest empty consolidation is three empty arrays")),
            Some(v) => v,
        };
        if !v.is_array() {
            return Err(format!("{key} must be an array, got {}", json_type(v)));
        }
        let allowed: &[&str] = match key {
            "evidence" => &["title", "text", "scope", "occurred_at"],
            "checkpoints" => &["objective", "completed_work", "last_verified_action", "blocker", "next_step", "verification_status", "supports_evidence_indices", "occurred_at"],
            _ => &["category", "scope", "use_when", "check_locally", "what_was_tried", "outcome", "verification_status", "audience", "supports_evidence_indices", "occurred_at"],
        };
        for (i, item) in v.as_array().unwrap().iter().enumerate() {
            let record = match item.as_object() {
                Some(r) => r,
                None => return Err(format!("{key}[{i}] must be an object, got {}", json_type(item))),
            };
            for k in record.keys() {
                if !allowed.contains(&k.as_str()) {
                    return Err(format!("{key}[{i}] has unknown key {k:?} — allowed keys: {}", allowed.join(", ")));
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn json_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

