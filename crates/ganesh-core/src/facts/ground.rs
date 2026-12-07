//! Deterministic write-time byte-span grounding validation. Supports are
//! accepted only when they anchor into immutable, currently eligible Tier-1
//! passages in the fact's own project/scope context.

use super::*;
use crate::store::{Store, StoreError};
use rusqlite::params;

pub(crate) struct ValidatedSupport {
    pub(crate) occurred_at: Option<String>,
}

pub(crate) fn validate_supports(store: &Store, spec: &FactWriteSpec) -> Result<Vec<ValidatedSupport>, StoreError> {
    if spec.supports.is_empty() {
        return Err(invalid_fact("ungrounded fact: at least one byte-span support is required"));
    }
    let projects = vec![spec.project.clone()];
    let as_of = crate::types::now_iso();
    // Write/read parity: grounding means the support is not merely visible
    // but currently eligible in exactly the dependent fact's scope.
    let eligible = crate::store::eligible_revisions(store, &projects, &as_of, &spec.scope)?;
    let mut out = Vec::new();
    for input in &spec.supports {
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
        if !eligible.contains_key(&revision) {
            return Err(invalid_fact(format!(
                "support passage {} is not currently eligible in project {} and scope {:?}",
                input.passage_id, spec.project, spec.scope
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
