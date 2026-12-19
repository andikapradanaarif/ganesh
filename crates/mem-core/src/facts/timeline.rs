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
    stmt: &mut rusqlite::Statement<'_>,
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
    // Skip unchanged rows entirely: an UPDATE writing the values the row
    // already carries is a byte-for-byte no-op semantically, but SQLite
    // still rewrites the page, fires triggers and grows the WAL — and in a
    // full-slot recomputation every row is re-visited on every write, so
    // executing it unconditionally cost n(n+1)/2-1 physical row updates for
    // n chronological inserts where only ~2n rows ever change.
    if !changed {
        return Ok(());
    }
    stmt.execute(params![row.fact_id, status, valid_until, valid_until_epoch, tier, supersedes])?;
    let event = if status == "conflicted" { "fact-conflicted" } else if valid_until_epoch.is_some() { "fact-superseded" } else { "fact-timeline-repaired" };
    audit_fact_tx(conn, &row.fact_id, event, &format!("timeline repaired in claim slot {}", row.claim_slot))?;
    Ok(())
}

const TIMELINE_UPDATE_SQL: &str = "UPDATE facts SET status = ?2, valid_until = ?3, valid_until_epoch = ?4, staleness_tier = ?5, supersedes_fact_id = ?6
         WHERE fact_id = ?1";

/// O(1) chronological-append fast path: when the new fact is strictly the
/// latest write in a canonically maintained slot, the full recomputation's
/// only observable effects are (a) closing the currently open winner rows at
/// the new fact's valid_from and (b) pointing the new fact's supersedes at
/// the canonical predecessor winner. Every earlier row is already in its
/// terminal recomputed state, so loading and rewriting the entire history is
/// pure waste — quadratic in slot length across a sequential write series.
///
/// The slot is known canonical because every write passes through this
/// function: any deviation from the exact expected shape (first row in the
/// slot, same-epoch tie, out-of-order insertion, mixed or empty open sets)
/// falls through to the full recomputation, which converges any shape back
/// to canonical form. Returns Ok(true) when the fast path applied.
fn try_chronological_append_tx(
    conn: &Connection,
    update_stmt: &mut rusqlite::Statement<'_>,
    new_fact: &FactRow,
) -> Result<bool, StoreError> {
    // The fast path models a fresh active write; anything else is the full
    // recomputation's job.
    if new_fact.status != "active" || new_fact.valid_until_epoch.is_some() {
        return Ok(false);
    }
    // `ORDER BY valid_from_epoch DESC LIMIT 1` rather than `MAX()`: the
    // `fact_id != ?5` predicate is not part of `idx_facts_claim_identity`'s
    // column sequence, so SQLite cannot apply its single-seek MAX
    // optimization and scanned every closed row in the slot — O(N) per
    // append, reintroducing the quadratic write shape the fast path exists
    // to eliminate. The descending walk uses the index backward and stops
    // after at most two rows (the newest row overall, or the newest other
    // row when the newest row is the new fact itself).
    let max_other: Option<i64> = match conn.query_row(
        "SELECT valid_from_epoch FROM facts WHERE project = ?1 AND subject_entity_id = ?2 AND predicate = ?3 AND scope = ?4 AND slot_cardinality = 'single' AND fact_id != ?5 ORDER BY valid_from_epoch DESC LIMIT 1",
        params![new_fact.project, new_fact.subject_entity_id, new_fact.predicate, new_fact.scope, new_fact.fact_id],
        |r| r.get(0),
    ) {
        Ok(v) => Some(v),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(e) => return Err(e.into()),
    };
    let Some(max_other) = max_other else {
        // First row in the slot — nothing to close (the full path's
        // rows.len() <= 1 early return covers this identically, but falling
        // through keeps one semantic owner of the trivial case).
        return Ok(false);
    };
    if max_other >= new_fact.valid_from_epoch {
        // Same-epoch tie or out-of-order historical insertion: group
        // collapse, conflict resolution and interval repair are exactly
        // what the full recomputation exists for.
        return Ok(false);
    }
    let open_sql = format!(
        "SELECT {FACT_COLUMNS} FROM facts WHERE project = ?1 AND subject_entity_id = ?2 AND predicate = ?3 AND scope = ?4 AND slot_cardinality = 'single'
         AND status IN ('active','conflicted') AND valid_until_epoch IS NULL AND fact_id != ?5"
    );
    let mut q = conn.prepare(&open_sql)?;
    let mut open_rows: Vec<FactRow> = q
        .query_map(params![new_fact.project, new_fact.subject_entity_id, new_fact.predicate, new_fact.scope, new_fact.fact_id], fact_from_row)?
        .collect::<Result<Vec<_>, _>>()?;
    drop(q);
    if open_rows.is_empty() {
        // No open predecessors despite earlier rows — a non-canonical shape
        // only the full recomputation can repair.
        return Ok(false);
    }
    if open_rows.iter().any(|r| r.valid_from_epoch != max_other) {
        // Open rows at mixed epochs are impossible in canonical form — the
        // slot needs full repair.
        return Ok(false);
    }
    // Canonical-form guards, all cheap and all impossible states for a slot
    // maintained by this machinery: the open winners of the newest epoch
    // group always share one authority (lower-authority contenders close at
    // their own epoch), share one status (a group's winners are uniformly
    // active or uniformly conflicted), and hold pairwise distinct object
    // identities (same-object duplicates fold onto one canonical row). Any
    // violation means the slot carries legacy or externally mutated state
    // only the full recomputation may interpret.
    let first = &open_rows[0];
    if open_rows.iter().any(|r| r.authority != first.authority || r.status != first.status) {
        return Ok(false);
    }
    let mut seen_objects = std::collections::HashSet::new();
    if open_rows.iter().any(|r| !seen_objects.insert(object_identity_key(r.object_entity_id.as_deref(), &r.object_text))) {
        return Ok(false);
    }
    // Canonical predecessor winner: in the full recomputation the newest
    // group's winners are ordered by descending authority then ascending
    // fact id, and the successor inherits winners.first(). The closing
    // iteration below walks the SAME ordering, so multi-winner conflict
    // groups close in a deterministic sequence and emit byte-identical
    // `audit_events` rows in the same order the full recomputation would —
    // unsorted SQLite result order is arbitrary and differed across the two
    // paths for exactly that shape (G3).
    open_rows.sort_by(|a, b| b.authority.cmp(&a.authority).then(a.fact_id.cmp(&b.fact_id)));
    let canonical = open_rows[0].fact_id.clone();
    for row in &open_rows {
        let status = if row.status == "conflicted" { "conflicted" } else { "superseded" };
        update_timeline_row_tx(
            conn,
            update_stmt,
            row,
            status,
            Some(&new_fact.valid_from),
            Some(new_fact.valid_from_epoch),
            row.supersedes_fact_id.as_deref(),
        )?;
    }
    update_timeline_row_tx(conn, update_stmt, new_fact, "active", None, None, Some(&canonical))?;
    Ok(true)
}

#[cfg(test)]
thread_local! {
    static TIMELINE_FORCE_FULL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Test-only escape hatch for the differential equivalence suite: force the
/// full-slot recomputation even where the fast path would apply. Thread-local
/// so parallel tests never contaminate each other; absent entirely in
/// non-test builds.
#[cfg(test)]
pub(crate) fn set_timeline_force_full(force: bool) {
    TIMELINE_FORCE_FULL.with(|c| c.set(force));
}

/// Recompute the complete valid-time chain for one single-valued claim slot.
/// Insertion order must never create overlapping intervals: a late middle-
/// dated write caps its predecessor and is capped by its successor, while an
/// already closed conflict keeps the first successor's timestamp forever.
pub(crate) fn apply_belief_revision_tx(conn: &Connection, new_fact: &FactRow) -> Result<(), StoreError> {
    if new_fact.slot_cardinality != "single" {
        return Ok(());
    }
    // One prepared UPDATE statement serves every row rewrite in the slot —
    // re-preparing per row cost a parse+planner round trip per update.
    let mut update_stmt = conn.prepare(TIMELINE_UPDATE_SQL)?;
    #[cfg(test)]
    let fast_allowed = !TIMELINE_FORCE_FULL.with(|c| c.get());
    #[cfg(not(test))]
    let fast_allowed = true;
    if fast_allowed && try_chronological_append_tx(conn, &mut update_stmt, new_fact)? {
        return Ok(());
    }
    apply_belief_revision_full_tx(conn, &mut update_stmt, new_fact)
}

/// The exact full-slot recomputation: correct for every input shape, and the
/// convergence target the chronological-append fast path is differentially
/// tested against.
fn apply_belief_revision_full_tx(conn: &Connection, update_stmt: &mut rusqlite::Statement<'_>, new_fact: &FactRow) -> Result<(), StoreError> {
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
                update_stmt,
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
                update_stmt,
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

