//! The ONE authoritative bounded effective-truth reader for adaptive
//! retrieval (L1 targeted lookup and L4 multi-hop bridging). Every fact,
//! edge and entity read those tiers perform comes through this module, so
//! the exact M3.6-C effective-truth pipeline — project visibility, scope
//! dominance and isolation, historical pointwise valid-time projection,
//! retractions, corrects/contradicts/depends_on effects, complete
//! conjunctive support groups and edge-revision eligibility — is enforced
//! with zero duplicated truth logic. Nothing here is query-relevance aware
//! beyond slot DISCOVERY: truth is resolved over complete logical slots by
//! `facts::truth` before any visible row reaches a retriever.

use std::collections::{HashMap, HashSet};

use rusqlite::params_from_iter;

use crate::store::{eligible_revisions, Store, StoreError};

use super::truth::{
    expand_slots_with_edge_closure, resolve_truth_from_snapshot_parts, temporally_visible,
    ClosureArtifacts, EdgeSnapshot, EligibleEdgeSnapshot, FactSlot, TruthSqlSnapshot,
};
use super::unix_seconds_from_iso;

/// One effective-truth fact row as adaptive retrieval consumes it: the
/// resolved row identity plus its already-resolved, caller-eligible Tier-1
/// support passages (complete conjunctive groups only — broken joint
/// support or a revoked revision fails closed inside truth resolution).
#[derive(Debug, Clone)]
pub struct EffectiveFact {
    pub fact_id: String,
    pub project: String,
    pub subject_entity_id: String,
    pub predicate: String,
    pub object_entity_id: Option<String>,
    pub object_text: String,
    pub status: String,
    /// Eligible Tier-1 support passage ids, batched out of the truth
    /// readout — zero per-fact SQL loops.
    pub passage_ids: Vec<String>,
}

/// Contiguous 1-, 2- and 3-word lowercase phrases of the query, preserving
/// Unicode alphanumerics AND short 2-char tokens (`"jo"`, `"al"`, `"ny"`) —
/// the exact-match candidate set for indexed alias/entity lookup.
fn query_phrases(query: &str) -> Vec<String> {
    let tokens: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_ascii_lowercase())
        .collect();
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for width in 1..=3usize {
        if tokens.len() < width {
            break;
        }
        for i in 0..=(tokens.len() - width) {
            let phrase = tokens[i..i + width].join(" ");
            if seen.insert(phrase.clone()) {
                out.push(phrase);
            }
        }
    }
    out
}

/// Indexed entity resolution: exact contiguous-phrase hits against
/// `entity_aliases (project, alias_norm)` — never a table scan — plus the
/// indexed `entities` canonical-name fallback for raw-SQL fixtures without
/// alias rows. The cap applies strictly AFTER indexed matching, so
/// unrelated rows can never crowd out a true hit regardless of how many
/// entities sort before it.
pub fn resolve_query_entities_indexed(
    store: &Store,
    query: &str,
    projects: &[String],
    cap: usize,
) -> Result<Vec<String>, StoreError> {
    if projects.is_empty() || cap == 0 {
        return Ok(Vec::new());
    }
    let phrases = query_phrases(query);
    if phrases.is_empty() {
        return Ok(Vec::new());
    }
    let pmarks = projects.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let mut matched: Vec<String> = Vec::new();
    // Phrase IN lists are bounded by the query length (1/2/3-word windows of
    // a search query), far below the SQLite parameter limit in practice;
    // chunk defensively at 300 for pathological inputs.
    for chunk in phrases.chunks(300) {
        let amarks = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT DISTINCT entity_id FROM entity_aliases
             WHERE project IN ({pmarks}) AND alias_norm IN ({amarks})
             ORDER BY entity_id"
        );
        let mut stmt = store.conn.prepare(&sql)?;
        let params: Vec<&dyn rusqlite::types::ToSql> = projects
            .iter()
            .map(|p| p as &dyn rusqlite::types::ToSql)
            .chain(chunk.iter().map(|p| p as &dyn rusqlite::types::ToSql))
            .collect();
        let rows = stmt.query_map(params.as_slice(), |row| row.get::<_, String>(0))?;
        for row in rows {
            let eid = row?;
            if !matched.contains(&eid) {
                matched.push(eid);
            }
        }
    }
    // Canonical-name fallback for fixtures written without alias rows.
    let phrase_set: HashSet<String> = phrases.iter().map(|p| super::normalize_entity_key(p)).collect();
    for chunk in phrases.chunks(300) {
        let amarks = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT entity_id, canonical_name FROM entities
             WHERE project IN ({pmarks}) AND LOWER(canonical_name) IN ({amarks})
             ORDER BY entity_id"
        );
        let mut stmt = store.conn.prepare(&sql)?;
        let params: Vec<&dyn rusqlite::types::ToSql> = projects
            .iter()
            .map(|p| p as &dyn rusqlite::types::ToSql)
            .chain(chunk.iter().map(|p| p as &dyn rusqlite::types::ToSql))
            .collect();
        let rows = stmt.query_map(params.as_slice(), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (eid, name) = row?;
            // SQLite LOWER() is ASCII-only, exactly like the write-side
            // normalization — but whitespace collapsing is not, so confirm
            // the exact normalized equality in Rust.
            if phrase_set.contains(&super::normalize_entity_key(&name)) && !matched.contains(&eid) {
                matched.push(eid);
            }
        }
    }
    matched.sort();
    matched.truncate(cap);
    Ok(matched)
}

/// Inputs for one bounded effective-truth bridge read.
pub struct BridgeRead<'a> {
    /// Seed entity ids (already caller-scoped), at most 8.
    pub seeds: &'a [String],
    /// Stemmed query terms the current head passages do not cover — drives
    /// the Priority-2 `facts_fts` slot discovery so the real bridge fact
    /// survives even on high-degree speakers.
    pub uncovered_terms: &'a [String],
    pub projects: &'a [String],
    pub as_of: &'a str,
    pub scope: &'a str,
}

/// Bounded, indexed candidate-slot discovery for the seed entities:
///
/// - Priority 1: seed-to-seed connecting facts (cap 16).
/// - Priority 2: `facts_fts` matches on uncovered terms touching seeds
///   (cap 24) — the real bridge fact cannot be randomly dropped on a
///   200-fact speaker the way `ORDER BY fact_id LIMIT` dropped it.
/// - Priority 3: recent facts touching seeds, newest first (cap 24).
///
/// Discovery never filters by status or visibility: truth resolution must
/// see COMPLETE logical slots (including superseded, conflicted and scoped
/// rows) or dominance cannot be computed correctly. Caller-project
/// membership bounds the scan; visibility is the truth pipeline's job.
fn discover_candidate_slots(
    store: &Store,
    read: &BridgeRead<'_>,
    as_of_epoch: i64,
) -> Result<HashSet<FactSlot>, StoreError> {
    let mut slots: HashSet<FactSlot> = HashSet::new();
    let mut ordered: Vec<FactSlot> = Vec::new();
    let push = |slot: FactSlot, slots: &mut HashSet<FactSlot>, ordered: &mut Vec<FactSlot>| {
        if slots.insert(slot.clone()) {
            ordered.push(slot);
        }
    };
    if read.seeds.is_empty() {
        return Ok(slots);
    }
    let smarks = read.seeds.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let pmarks = read.projects.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let collect = |sql: String, params: Vec<Box<dyn rusqlite::types::ToSql>>,
                       slots: &mut HashSet<FactSlot>, ordered: &mut Vec<FactSlot>|
     -> Result<(), StoreError> {
        let mut stmt = store.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
        })?;
        for row in rows {
            let slot = row?;
            push(slot, slots, ordered);
        }
        Ok(())
    };

    // Priority 1 — seed-to-seed connectors, cap 16.
    {
        let sql = format!(
            "SELECT DISTINCT project, subject_entity_id, predicate FROM facts
             WHERE project IN ({pmarks})
               AND subject_entity_id IN ({smarks}) AND object_entity_id IN ({smarks})
             ORDER BY subject_entity_id, predicate LIMIT 16"
        );
        let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        for p in read.projects { params.push(Box::new(p.clone())); }
        for s in read.seeds { params.push(Box::new(s.clone())); }
        for s in read.seeds { params.push(Box::new(s.clone())); }
        collect(sql, params, &mut slots, &mut ordered)?;
    }

    // Priority 2 — facts_fts uncovered-term matches touching seeds, cap 24.
    if !read.uncovered_terms.is_empty() {
        let needles: Vec<String> = read.uncovered_terms.iter().take(8).cloned().collect();
        let fts_q = needles.iter().map(|t| format!("\"{}\"", t.replace('"', ""))).collect::<Vec<_>>().join(" OR ");
        let sql = format!(
            "SELECT DISTINCT f.project, f.subject_entity_id, f.predicate FROM facts_fts
             JOIN facts f ON f.fact_id = facts_fts.fact_id
             WHERE facts_fts MATCH ?1
               AND f.project IN ({pmarks})
               AND (f.subject_entity_id IN ({smarks}) OR f.object_entity_id IN ({smarks}))
             LIMIT 24"
        );
        if let Ok(mut stmt) = store.conn.prepare(&sql) {
            let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = vec![Box::new(fts_q)];
            for p in read.projects { params.push(Box::new(p.clone())); }
            for s in read.seeds { params.push(Box::new(s.clone())); }
            for s in read.seeds { params.push(Box::new(s.clone())); }
            if let Ok(rows) = stmt.query_map(params_from_iter(params.iter()), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
            }) {
                for row in rows.flatten() {
                    push(row, &mut slots, &mut ordered);
                }
            }
        }
    }

    // Priority 3 — recent facts touching seeds, newest first, cap 24 slots.
    {
        let sql = format!(
            "SELECT project, subject_entity_id, predicate FROM facts
             WHERE project IN ({pmarks})
               AND (subject_entity_id IN ({smarks}) OR object_entity_id IN ({smarks}))
             ORDER BY valid_from_epoch DESC, fact_id ASC LIMIT 64"
        );
        let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        for p in read.projects { params.push(Box::new(p.clone())); }
        for s in read.seeds { params.push(Box::new(s.clone())); }
        for s in read.seeds { params.push(Box::new(s.clone())); }
        let mut stmt = store.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
        })?;
        let mut fresh = 0usize;
        for row in rows {
            let slot = row?;
            if slots.insert(slot.clone()) {
                ordered.push(slot);
                fresh += 1;
                if fresh >= 24 {
                    break;
                }
            }
        }
    }
    let _ = as_of_epoch;
    // Hard bound: slot resolution cost is linear in slots — cap the union
    // before closure expansion so graph_read never scans the full table.
    let mut bounded: HashSet<FactSlot> = HashSet::new();
    for slot in ordered.into_iter().take(48) {
        bounded.insert(slot);
    }
    Ok(bounded)
}

/// Resolve the bounded effective-truth bridge graph for the seed entities:
/// the exact M3.6-C truth pipeline over the discovered candidate slots plus
/// their truth-affecting edge closure, returning ONLY effective visible
/// facts — active at `as_of`, superseded-later-than-`as_of`, or conflicted
/// — each with its already-resolved eligible Tier-1 support passages.
pub fn effective_bridge_graph(store: &Store, read: &BridgeRead<'_>) -> Result<Vec<EffectiveFact>, StoreError> {
    if read.seeds.is_empty() || read.projects.is_empty() {
        return Ok(Vec::new());
    }
    let as_of_epoch = unix_seconds_from_iso(read.as_of).unwrap_or(0);
    let eligible = eligible_revisions(store, read.projects, read.as_of, read.scope)?;
    let slots = discover_candidate_slots(store, read, as_of_epoch)?;
    if slots.is_empty() {
        return Ok(Vec::new());
    }
    resolve_effective_facts(store, slots, read.scope, as_of_epoch, &eligible)
}

/// The exact M3.6-C truth pipeline over a complete set of candidate logical
/// slots — shared by the bridge graph read and the grounded-passage seed
/// channel so neither can drift from production truth semantics. Edge
/// closure expansion runs over revision-eligible, scope-applicable edges (a
/// revoked/superseded/future establishing revision disables the edge), then
/// snapshot resolution enforces project visibility, scope dominance and
/// isolation, valid-time projection, retractions, corrects/contradicts
/// suppression and complete conjunctive support groups. Returns ONLY
/// retrieval-visible facts — active at `as_of`, conflicted, or superseded
/// strictly after `as_of` — each carrying its surviving eligible Tier-1
/// support passages.
fn resolve_effective_facts(
    store: &Store,
    slots: HashSet<FactSlot>,
    scope: &str,
    as_of_epoch: i64,
    eligible: &HashMap<String, crate::store::RevisionMeta>,
) -> Result<Vec<EffectiveFact>, StoreError> {
    let edge_snapshot = EdgeSnapshot::load(store)?;
    let closure = expand_slots_with_edge_closure(store, slots, &edge_snapshot, eligible, scope)?;
    let mut facts = closure.facts;
    if facts.is_empty() {
        return Ok(Vec::new());
    }
    let all_ids: Vec<String> = facts.iter().map(|f| f.fact_id.clone()).collect();
    let sql = TruthSqlSnapshot::load(store, &all_ids)?;
    let scans_after_sql = store.edge_scans.get();
    let component_eligible = EligibleEdgeSnapshot::from_component(
        &edge_snapshot.graph,
        &closure.component_edges,
        edge_snapshot.scans_before(),
    );
    let closure_artifacts = ClosureArtifacts {
        completeness: closure.completeness,
        unloaded_neighbors: closure.unloaded_neighbors,
        unloaded_causes: closure.unloaded_causes,
        measurements: closure.measurements,
    };
    let truth = resolve_truth_from_snapshot_parts(
        &sql,
        &mut facts,
        eligible,
        as_of_epoch,
        scope,
        &component_eligible,
        &closure_artifacts,
        scans_after_sql,
    )?;
    let mut out: Vec<EffectiveFact> = Vec::new();
    for belief in &truth.beliefs {
        let fact = &facts[belief.fact_idx];
        // Effective visibility for retrieval: active at as_of, conflicted
        // (a live disagreement the caller must see), or superseded only
        // AFTER this as_of (historical pointwise projection — a 2025 read
        // still sees Berlin even when 2026 Tokyo supersedes it).
        let visible_status = fact.status == "active"
            || fact.status == "conflicted"
            || (fact.status == "superseded" && fact.valid_until_epoch.is_some_and(|u| as_of_epoch < u));
        if !visible_status || !temporally_visible(fact, as_of_epoch, false) {
            continue;
        }
        let mut passage_ids: Vec<String> = Vec::new();
        if let Some(projection) = truth.readout.facts.get(&fact.fact_id) {
            for (passage, _) in &projection.backing {
                if !passage_ids.contains(passage) {
                    passage_ids.push(passage.clone());
                }
            }
        }
        if passage_ids.is_empty() {
            continue;
        }
        out.push(EffectiveFact {
            fact_id: fact.fact_id.clone(),
            project: fact.project.clone(),
            subject_entity_id: fact.subject_entity_id.clone(),
            predicate: fact.predicate.clone(),
            object_entity_id: fact.object_entity_id.clone(),
            object_text: fact.object_text.clone(),
            status: fact.status.clone(),
            passage_ids,
        });
    }
    out.sort_by(|a, b| a.fact_id.cmp(&b.fact_id));
    Ok(out)
}

/// Entities referenced by effective facts grounded in the given passages —
/// the seed channel that lets L4 pivot from what L3 already found. This is
/// NOT a raw fact_supports join: every candidate slot is resolved through
/// the exact M3.6-C truth pipeline (the same `resolve_effective_facts` the
/// bridge graph read uses), so a retracted, future-dated, wrong-scope,
/// corrected, contradicted or broken-joint-support fact NEVER leaks its
/// object entity into the L4 seed set. An entity pair is emitted only when
/// the surviving effective fact still has surviving backing support in one
/// of the input passages.
pub fn entities_grounded_in_passages(
    store: &Store,
    passage_ids: &[String],
    projects: &[String],
    as_of: &str,
    scope: &str,
) -> Result<Vec<String>, StoreError> {
    if passage_ids.is_empty() || projects.is_empty() {
        return Ok(Vec::new());
    }
    let pidmarks = passage_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let pmarks = projects.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    // Distinct candidate logical slots referenced by supports in these
    // passages — discovery only, deliberately unfiltered: truth resolution
    // must see COMPLETE slots (including retracted, superseded, scoped and
    // future rows) or dominance and suppression cannot be computed.
    let sql = format!(
        "SELECT DISTINCT f.project, f.subject_entity_id, f.predicate FROM facts f
         JOIN fact_supports fs ON fs.fact_id = f.fact_id
         WHERE fs.passage_id IN ({pidmarks}) AND f.project IN ({pmarks})
         ORDER BY f.project, f.subject_entity_id, f.predicate"
    );
    let mut stmt = store.conn.prepare(&sql)?;
    let mut params: Vec<&dyn rusqlite::types::ToSql> = Vec::new();
    for p in passage_ids {
        params.push(p as &dyn rusqlite::types::ToSql);
    }
    for p in projects {
        params.push(p as &dyn rusqlite::types::ToSql);
    }
    let rows = stmt.query_map(params.as_slice(), |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
    })?;
    let mut slots: HashSet<FactSlot> = HashSet::new();
    for row in rows {
        slots.insert(row?);
        if slots.len() >= 64 {
            break;
        }
    }
    if slots.is_empty() {
        return Ok(Vec::new());
    }
    let as_of_epoch = unix_seconds_from_iso(as_of).unwrap_or(0);
    let eligible = eligible_revisions(store, projects, as_of, scope)?;
    let effective = resolve_effective_facts(store, slots, scope, as_of_epoch, &eligible)?;
    // Emit (subject, object) pairs ONLY for surviving effective facts whose
    // surviving backing support still touches the input passages — the
    // truth readout backing already reflects complete conjunctive groups,
    // so a broken joint group or a revoked revision can never reach here.
    let pidset: HashSet<&str> = passage_ids.iter().map(String::as_str).collect();
    let mut pairs: Vec<(String, Option<String>)> = Vec::new();
    for fact in &effective {
        if !fact.passage_ids.iter().any(|p| pidset.contains(p.as_str())) {
            continue;
        }
        pairs.push((fact.subject_entity_id.clone(), fact.object_entity_id.clone()));
    }
    // Deterministic order BEFORE capping: unrelated slots can never crowd
    // out a true seed by physical row accident.
    pairs.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let mut out: Vec<String> = Vec::new();
    for (s, o) in pairs {
        if !out.contains(&s) {
            out.push(s);
        }
        if let Some(o) = o {
            if !out.contains(&o) {
                out.push(o);
            }
        }
        if out.len() >= 64 {
            break;
        }
    }
    out.truncate(64);
    Ok(out)
}

/// Caller-eligible effective-truth passages for the L1 targeted lookup:
/// resolve seed entities, resolve the bounded effective-truth graph, and
/// return the distinct eligible support passage ids of facts touching the
/// seeds — capped, deterministic, zero ad-hoc visibility SQL.
pub fn effective_targeted_passages(
    store: &Store,
    seeds: &[String],
    projects: &[String],
    as_of: &str,
    scope: &str,
    cap: usize,
) -> Result<(Vec<String>, Vec<EffectiveFact>), StoreError> {
    let read = BridgeRead { seeds, uncovered_terms: &[], projects, as_of, scope };
    let facts = effective_bridge_graph(store, &read)?;
    let seed_set: HashSet<&str> = seeds.iter().map(String::as_str).collect();
    let mut out: Vec<String> = Vec::new();
    for fact in &facts {
        let touches = seed_set.contains(fact.subject_entity_id.as_str())
            || fact.object_entity_id.as_deref().is_some_and(|o| seed_set.contains(o));
        if !touches {
            continue;
        }
        for pid in &fact.passage_ids {
            if !out.contains(pid) {
                out.push(pid.clone());
            }
            if out.len() >= cap {
                break;
            }
        }
        if out.len() >= cap {
            break;
        }
    }
    Ok((out, facts))
}

/// Eligibility map re-export for callers that hydrate passages — one
/// consistent access boundary.
pub fn eligible_for_read(
    store: &Store,
    projects: &[String],
    as_of: &str,
    scope: &str,
) -> Result<HashMap<String, crate::store::RevisionMeta>, StoreError> {
    eligible_revisions(store, projects, as_of, scope)
}
