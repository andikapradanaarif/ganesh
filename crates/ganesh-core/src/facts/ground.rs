//! Deterministic write-time byte-span grounding validation. Supports are
//! accepted only when they anchor into immutable Tier-1 passages eligible at
//! the fact's valid time in the fact's own project/scope context.

use super::*;
use crate::store::{Store, StoreError};
use rusqlite::params;

pub(crate) struct ValidatedSupport {
    pub(crate) occurred_at: Option<String>,
}

pub(crate) fn validate_supports(store: &Store, spec: &FactWriteSpec) -> Result<Vec<ValidatedSupport>, StoreError> {
    if spec.support_groups.iter().any(|group| group.is_empty()) {
        return Err(invalid_fact("empty conjunctive support group: a group must require at least one byte span"));
    }
    let inputs = super::write::flattened_supports(spec);
    if inputs.is_empty() {
        return Err(invalid_fact("ungrounded fact: at least one byte-span support is required"));
    }
    let projects = vec![spec.project.clone()];
    let now = crate::types::now_iso();
    let mut eligibility_cache: std::collections::HashMap<String, std::collections::HashMap<String, crate::store::RevisionMeta>> = std::collections::HashMap::new();
    let mut out = Vec::new();
    for input in &inputs {
        let row = match store.conn.query_row(
            "SELECT p.text, p.revision, r.occurred_at
             FROM passages p JOIN revisions r ON p.revision = r.revision
             WHERE p.id = ?1",
            params![input.passage_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?)),
        ) {
            Ok(row) => row,
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                return Err(invalid_fact(format!("support passage {} does not exist", input.passage_id)));
            }
            Err(e) => return Err(e.into()),
        };
        let (text, revision, occurred_at) = row;
        if crate::store::is_tier2(store, &revision)? {
            return Err(invalid_fact(format!(
                "support passage {} belongs to tier-2 revision {revision}: facts must bottom out in tier-1 evidence",
                input.passage_id
            )));
        }
        // Historical writes are evaluated at the fact's valid time (or, when
        // valid_from is being defaulted, at the supporting revision's own
        // occurred_at). A correction that becomes effective later therefore
        // does not make older evidence impossible to ground, while revocations,
        // deletions and project invisibility remain fail-closed because they
        // are not resurrected by an earlier as_of.
        let grounding_as_of = spec
            .valid_from
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .or_else(|| occurred_at.clone())
            .unwrap_or_else(|| now.clone());
        if !eligibility_cache.contains_key(&grounding_as_of) {
            let eligible = crate::store::eligible_revisions(store, &projects, &grounding_as_of, &spec.scope)?;
            eligibility_cache.insert(grounding_as_of.clone(), eligible);
        }
        let eligible = eligibility_cache
            .get(&grounding_as_of)
            .ok_or_else(|| invalid_fact("internal grounding eligibility cache miss"))?;
        if !eligible.contains_key(&revision) {
            return Err(invalid_fact(format!(
                "support passage {} is not eligible in project {} and scope {:?} at fact valid time {}",
                input.passage_id, spec.project, spec.scope, grounding_as_of
            )));
        }
        if input.span_start >= input.span_end || input.span_end > text.len() {
            return Err(invalid_fact(format!(
                "invalid byte span {}..{} for passage {} of {} bytes",
                input.span_start, input.span_end, input.passage_id, text.len()
            )));
        }
        if !text.is_char_boundary(input.span_start) || !text.is_char_boundary(input.span_end) {
            return Err(invalid_fact(format!(
                "span {}..{} is not on UTF-8 character boundaries in passage {}",
                input.span_start, input.span_end, input.passage_id
            )));
        }
        let actual = sha256_span_prefix(&text.as_bytes()[input.span_start..input.span_end]);
        if input.span_digest != actual {
            return Err(invalid_fact(format!(
                "span digest mismatch for passage {}: expected {}, got {}",
                input.passage_id, actual, input.span_digest
            )));
        }
        out.push(ValidatedSupport { occurred_at });
    }
    Ok(out)
}
