//! Valid-time belief-revision timeline maintenance for single-valued slots.
//! The timeline is recomputed from durable facts rather than inferred from
//! insertion order, so late-arriving writes repair predecessor intervals
//! without ever moving an already closed conflict boundary.

use super::*;
use crate::store::StoreError;
use rusqlite::{params, Connection};
use super::write::audit_fact_tx;

fn copy_supports_to_canonical_tx(conn: &Connection, from_fact: &str, canonical_fact: &str) -> Result<(), StoreError> {
    if from_fact == canonical_fact {
        return Ok(());
    }
    // Byte-span rows contain no quote text, so consolidating them is a pure
    // evidence-preserving normalization. INSERT OR IGNORE makes repeated
    // timeline recomputation idempotent.
    conn.execute(
        "INSERT OR IGNORE INTO fact_supports (fact_id, passage_id, span_start, span_end, span_digest)
         SELECT ?2, passage_id, span_start, span_end, span_digest FROM fact_supports WHERE fact_id = ?1",
        params![from_fact, canonical_fact],
    )?;
    Ok(())
}

fn update_timeline_row_tx(
    conn: &Connection,
    row: &FactRow,
    status: &str,
    valid_until: Option<&str>,
    valid_until_epoch: Option<i64>,
    supersedes: Option<&str>,
) -> Result<(), StoreError> {
    // Closed intervals are immutable history. Once a fact is valid only in
    // the past it stays archived; the latest open interval preserves its
    // independent hot/archived staleness lifecycle.
    let tier = if valid_until_epoch.is_some() { "archived" } else { row.staleness_tier.as_str() };
    let changed = row.status != status
        || row.valid_until.as_deref() != valid_until
        || row.valid_until_epoch != valid_until_epoch
        || row.supersedes_fact_id.as_deref() != supersedes
        || row.staleness_tier != tier;
    conn.execute(
        "UPDATE facts SET status = ?2, valid_until = ?3, valid_until_epoch = ?4, staleness_tier = ?5, supersedes_fact_id = ?6
         WHERE fact_id = ?1",
        params![row.fact_id, status, valid_until, valid_until_epoch, tier, supersedes],
    )?;
    if changed {
        let event = if status == "conflicted" { "fact-conflicted" } else if valid_until_epoch.is_some() { "fact-superseded" } else { "fact-timeline-repaired" };
        audit_fact_tx(conn, &row.fact_id, event, &format!("timeline repaired in claim slot {}", row.claim_slot))?;
    }
    Ok(())
}

/// Recompute the complete valid-time chain for one single-valued claim slot.
/// Insertion order must never create overlapping intervals: a late middle-
/// dated write caps its predecessor and is capped by its successor, while an
/// already closed conflict keeps the first successor's timestamp forever.
pub(crate) fn apply_belief_revision_tx(conn: &Connection, new_fact: &FactRow) -> Result<(), StoreError> {
    if new_fact.slot_cardinality != "single" {
        return Ok(());
    }
    // Open competitors intentionally exclude closed rows: a resolved conflict
    // must never have its valid_until moved by a later write. Closed rows are
    // nevertheless loaded separately below because repairing an out-of-order
    // insertion requires adjusting the predecessor interval that they encode.
    // Composite column identity — the claim_slot string is audit lineage
    // only, and pre-existing databases carry a non-injective encoding in it.
    let open_sql = format!(
        "SELECT {FACT_COLUMNS} FROM facts WHERE project = ?1 AND subject_entity_id = ?2 AND predicate = ?3 AND scope = ?4 AND slot_cardinality = 'single'
         AND status IN ('active','conflicted') AND valid_until_epoch IS NULL"
    );
    let mut stmt = conn.prepare(&open_sql)?;
    let open_rows = stmt.query_map(params![new_fact.project, new_fact.subject_entity_id, new_fact.predicate, new_fact.scope], fact_from_row)?;
    let mut rows: Vec<FactRow> = open_rows.collect::<Result<Vec<_>, _>>()?;
    drop(stmt);
    let closed_sql = format!(
        "SELECT {FACT_COLUMNS} FROM facts WHERE project = ?1 AND subject_entity_id = ?2 AND predicate = ?3 AND scope = ?4 AND slot_cardinality = 'single'
         AND NOT (status IN ('active','conflicted') AND valid_until_epoch IS NULL)"
    );
    let mut stmt = conn.prepare(&closed_sql)?;
    let closed_rows = stmt.query_map(params![new_fact.project, new_fact.subject_entity_id, new_fact.predicate, new_fact.scope], fact_from_row)?;
    rows.extend(closed_rows.collect::<Result<Vec<_>, _>>()?);
    drop(stmt);
    rows.sort_by(|a, b| {
        a.valid_from_epoch
            .cmp(&b.valid_from_epoch)
            .then(b.authority.cmp(&a.authority))
            .then(a.fact_id.cmp(&b.fact_id))
    });
    if rows.len() <= 1 {
        return Ok(());
    }

    let mut groups: Vec<(i64, Vec<FactRow>)> = Vec::new();
    for row in rows {
        if let Some((epoch, group)) = groups.last_mut() {
            if *epoch == row.valid_from_epoch {
                group.push(row);
                continue;
            }
        }
        groups.push((row.valid_from_epoch, vec![row]));
    }

    let mut predecessor: Option<String> = None;
    for gi in 0..groups.len() {
        let (_, group) = &groups[gi];
        let max_authority = group.iter().map(|r| r.authority).max().unwrap_or(i64::MIN);
        let contenders: Vec<FactRow> = group.iter().filter(|r| r.authority == max_authority).cloned().collect();
        let losers: Vec<FactRow> = group.iter().filter(|r| r.authority != max_authority).cloned().collect();

        // Exact duplicate object rows at one instant are alternative receipts
        // for the same belief. Keep one deterministic canonical row; distinct
        // objects at the same time/authority are the conflict set.
        let mut seen_objects = std::collections::HashSet::new();
        let mut winner_by_object = std::collections::HashMap::new();
        let mut winners: Vec<FactRow> = Vec::new();
        let mut duplicates: Vec<FactRow> = Vec::new();
        for row in contenders {
            let identity = object_identity_key(row.object_entity_id.as_deref(), &row.object_text);
            if seen_objects.insert(identity.clone()) {
                winner_by_object.insert(identity, row.fact_id.clone());
                winners.push(row);
            } else {
                duplicates.push(row);
            }
        }
        let conflict = winners.len() > 1;
        let zero_until = group.first().map(|r| r.valid_from.clone());
        for duplicate in &duplicates {
            if let Some(canonical) = winner_by_object.get(&object_identity_key(duplicate.object_entity_id.as_deref(), &duplicate.object_text)) {
                copy_supports_to_canonical_tx(conn, &duplicate.fact_id, canonical)?;
            }
        }
        for loser in losers.iter().chain(duplicates.iter()) {
            update_timeline_row_tx(
                conn,
                loser,
                "superseded",
                zero_until.as_deref(),
                zero_until.as_ref().and_then(|v| unix_seconds_from_iso(v)),
                None,
            )?;
        }

        let next = groups.get(gi + 1).and_then(|(_, rows)| rows.first());
        let next_until = next.map(|r| r.valid_from.clone());
        let next_epoch = next.map(|r| r.valid_from_epoch);
        let status = if conflict {
            "conflicted"
        } else if next_epoch.is_some() {
            "superseded"
        } else {
            "active"
        };
        for winner in &winners {
            update_timeline_row_tx(
                conn,
                winner,
                status,
                next_until.as_deref(),
                next_epoch,
                predecessor.as_deref(),
            )?;
        }
        predecessor = winners.first().map(|r| r.fact_id.clone()).or(predecessor);
    }
    Ok(())
}

