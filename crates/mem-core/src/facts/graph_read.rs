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

/// Authoritative conflict-group membership emitted directly by the truth layer
/// (R1): covers equal-authority/singleton/scoped slot conflicts (`slot:...`)
/// and explicit `contradicts` / mutual-`corrects` components (`edge:...`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ConflictMembership {
    pub group_id: String,
    pub branch_id: String,
}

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
    /// End of the fact's effective window (epoch seconds) when superseded —
    /// the pointwise projection needs it: a fact superseded only AFTER the
    /// query's as_of was still active AT that as_of, so multi-hop traversal
    /// must treat it as a valid chain link for a historical read.
    pub valid_until_epoch: Option<i64>,
    /// Eligible Tier-1 support passage ids, batched out of the truth
    /// readout — zero per-fact SQL loops.
    pub passage_ids: Vec<String>,
    /// Authoritative truth-layer conflict memberships (sorted & deduped).
    pub conflict_memberships: Vec<ConflictMembership>,
}

/// One grounding link between a targeted passage and the effective fact
/// whose support touches it — the typed claim evidence L1 corroboration
/// reasons over (H4): the predicate/object wording decides whether the fact
/// is even relevant to the asked claim.
#[derive(Clone, Debug)]
pub struct TargetedEvidence {
    pub passage_id: String,
    pub fact_id: String,
    pub subject_entity_id: String,
    pub object_entity_id: Option<String>,
    pub predicate: String,
    pub object_text: String,
}

/// Flatten effective facts into per-(passage, fact) targeted evidence.
pub fn targeted_evidence_for(facts: &[EffectiveFact]) -> Vec<TargetedEvidence> {
    let mut out = Vec::new();
    for fact in facts {
        for pid in &fact.passage_ids {
            out.push(TargetedEvidence {
                passage_id: pid.clone(),
                fact_id: fact.fact_id.clone(),
                subject_entity_id: fact.subject_entity_id.clone(),
                object_entity_id: fact.object_entity_id.clone(),
                predicate: fact.predicate.clone(),
                object_text: fact.object_text.clone(),
            });
        }
    }
    out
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
    let detailed = resolve_query_entities_detailed(store, query, projects, cap)?;
    let mut out: Vec<String> = Vec::new();
    for (eid, _) in detailed {
        if !out.contains(&eid) {
            out.push(eid);
        }
    }
    Ok(out)
}

/// Entity resolution retaining WHICH normalized query phrase matched each
/// entity — corroboration logic subtracts those mention tokens from the
/// query's content terms so claim relevance is judged on what remains.
pub fn resolve_query_entities_detailed(
    store: &Store,
    query: &str,
    projects: &[String],
    cap: usize,
) -> Result<Vec<(String, String)>, StoreError> {
    if projects.is_empty() || cap == 0 {
        return Ok(Vec::new());
    }
    let phrases = query_phrases(query);
    if phrases.is_empty() {
        return Ok(Vec::new());
    }
    let pmarks = projects.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let mut matched: Vec<(String, String)> = Vec::new();
    // Phrase IN lists are bounded by the query length (1/2/3-word windows of
    // a search query), far below the SQLite parameter limit in practice;
    // chunk defensively at 300 for pathological inputs.
    for chunk in phrases.chunks(300) {
        let amarks = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT DISTINCT entity_id, alias_norm FROM entity_aliases
             WHERE project IN ({pmarks}) AND alias_norm IN ({amarks})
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
            let (eid, alias_norm) = row?;
            if !matched.contains(&(eid.clone(), alias_norm.clone())) {
                matched.push((eid, alias_norm));
            }
        }
    }
    // Canonical-name fallback for entities whose alias rows are absent:
    // canonical writes always use entity_id_for(project, &canonical_norm),
    // so the deterministic primary key is computable in Rust and the lookup
    // is an O(log n) indexed PK probe — never a full-project
    // LOWER(canonical_name) scan.
    let mut pk_candidates: Vec<(String, String)> = Vec::new();
    for project in projects {
        for phrase in &phrases {
            let norm = super::normalize_entity_key(phrase);
            if !norm.is_empty() {
                let id = super::entity_id_for(project, &norm);
                if !pk_candidates.iter().any(|(i, _)| *i == id) {
                    pk_candidates.push((id, norm));
                }
            }
        }
    }
    // The entity primary key is entity_id_for(project, canonical_norm) — the
    // project is already mixed into the hash input, so a computed candidate
    // id can only collide with the wrong project through a hash collision.
    // That makes the SQL project clause semantically redundant — and worse,
    // its presence lures SQLite's planner into probing idx_entities_project
    // (project=?) instead, a scan of the ENTIRE same-project partition that
    // degrades linearly at scale once the IN list is wide. Probe the bare
    // primary key (true O(log n) point seeks) and enforce project membership
    // in Rust, keeping exact semantics at flat cost.
    let project_set: std::collections::HashSet<&str> = projects.iter().map(|p| p.as_str()).collect();
    for chunk in pk_candidates.chunks(300) {
        let imarks = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT entity_id, project FROM entities
             WHERE entity_id IN ({imarks})
             ORDER BY entity_id"
        );
        let mut stmt = store.conn.prepare(&sql)?;
        let params: Vec<&dyn rusqlite::types::ToSql> = chunk
            .iter()
            .map(|(id, _)| id as &dyn rusqlite::types::ToSql)
            .collect();
        let rows = stmt.query_map(params.as_slice(), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (eid, eproject) = row?;
            if !project_set.contains(eproject.as_str()) {
                continue;
            }
            if let Some((_, norm)) = chunk.iter().find(|(id, _)| *id == eid) {
                if !matched.iter().any(|(m, n)| *m == eid && n == norm) {
                    matched.push((eid, norm.clone()));
                }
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
) -> Result<Vec<(FactSlot, u8)>, StoreError> {
    let mut seen: HashSet<FactSlot> = HashSet::new();
    let mut ordered: Vec<(FactSlot, u8)> = Vec::new();
    if read.seeds.is_empty() {
        return Ok(ordered);
    }
    let smarks = read.seeds.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let pmarks = read.projects.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    // H5: every priority scans ONLY plausibly-active rows — in scope, valid
    // at or before as_of, never retracted — so rows the truth pipeline
    // would certainly discard cannot crowd the scan windows. Once a slot
    // key is selected, resolution still materializes the COMPLETE logical
    // slot (every row including future/scoped/retracted) so supersession,
    // dominance and correction semantics stay intact. Scan windows
    // overfetch 4x so the refill loop has candidates in reserve.
    let plausible = plausible_active_fragment(read.scope);
    let collect = |sql: String, params: Vec<Box<dyn rusqlite::types::ToSql>>, priority: u8,
                   seen: &mut HashSet<FactSlot>, ordered: &mut Vec<(FactSlot, u8)>|
     -> Result<(), StoreError> {
        let mut stmt = store.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
        })?;
        for row in rows {
            let slot = row?;
            if seen.insert(slot.clone()) {
                ordered.push((slot, priority));
            }
        }
        Ok(())
    };

    // Priority 1 — seed-to-seed connectors, scan window 64.
    {
        let sql = format!(
            "SELECT DISTINCT f.project, f.subject_entity_id, f.predicate FROM facts f
             WHERE f.project IN ({pmarks})
               AND f.subject_entity_id IN ({smarks}) AND f.object_entity_id IN ({smarks})
               {plausible}
             ORDER BY f.project ASC, f.subject_entity_id ASC, f.predicate ASC LIMIT 64"
        );
        let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        for p in read.projects { params.push(Box::new(p.clone())); }
        for s in read.seeds { params.push(Box::new(s.clone())); }
        for s in read.seeds { params.push(Box::new(s.clone())); }
        push_plausible_params(&mut params, as_of_epoch, read.scope);
        collect(sql, params, 1, &mut seen, &mut ordered)?;
    }

    // Priority 2 — facts_fts uncovered-term matches touching seeds, scan window 96.
    if !read.uncovered_terms.is_empty() {
        let needles: Vec<String> = read.uncovered_terms.iter().take(8).cloned().collect();
        let fts_q = needles.iter().map(|t| format!("\"{}\"", t.replace('"', ""))).collect::<Vec<_>>().join(" OR ");
        // U2: deterministic, insertion-order-independent scan — dedupe
        // logical slots in SQL and order by best FTS rank, recency, then
        // the slot key, so physical row order can never influence which
        // slots survive the scan window. SQLite forbids bm25() in aggregate
        // context outright ("unable to use function bm25 in the requested
        // context"), so the rank is computed per-row in an inner scan and
        // aggregated outside; the LIMIT -1 defeats subquery flattening so
        // bm25 is never hoisted into the aggregate level. Semantics are
        // exactly MIN(bm25) per slot.
        let sql = format!(
            "SELECT project, subject_entity_id, predicate FROM (
               SELECT f.project AS project, f.subject_entity_id AS subject_entity_id, f.predicate AS predicate,
                      bm25(facts_fts) AS rank, f.valid_from_epoch AS valid_from_epoch
               FROM facts_fts
               JOIN facts f ON f.fact_id = facts_fts.fact_id
               WHERE facts_fts MATCH ?1
                 AND f.project IN ({pmarks})
                 AND (f.subject_entity_id IN ({smarks}) OR f.object_entity_id IN ({smarks}))
                 {plausible}
               LIMIT -1
             )
             GROUP BY project, subject_entity_id, predicate
             ORDER BY MIN(rank) ASC, MAX(valid_from_epoch) DESC, project ASC, subject_entity_id ASC, predicate ASC
             LIMIT 96"
        );
        // Terms are pre-quoted with embedded quotes stripped, so the MATCH
        // expression is well-formed by construction — any failure is real
        // storage corruption and propagates rather than silently degrading
        // discovery recall.
        let mut stmt = store.conn.prepare(&sql)?;
        let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = vec![Box::new(fts_q)];
        for p in read.projects { params.push(Box::new(p.clone())); }
        for s in read.seeds { params.push(Box::new(s.clone())); }
        for s in read.seeds { params.push(Box::new(s.clone())); }
        push_plausible_params(&mut params, as_of_epoch, read.scope);
        let rows = stmt.query_map(params_from_iter(params.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
        })?;
        for row in rows {
            let row = row?;
            if seen.insert(row.clone()) {
                ordered.push((row, 2));
            }
        }
    }

    // Priority 3 — recent facts touching seeds, newest first, scan window 256.
    // T2: dedupe logical slots in SQL BEFORE the LIMIT — one high-churn
    // singleton slot with hundreds of historical update rows counts as ONE
    // slot instead of starving every other valid slot of the entity out of
    // the scan window. Recency orders by the slot's newest plausibly-active
    // row, ties by smallest fact id for determinism.
    {
        let sql = format!(
            "SELECT f.project, f.subject_entity_id, f.predicate FROM facts f
             WHERE f.project IN ({pmarks})
               AND (f.subject_entity_id IN ({smarks}) OR f.object_entity_id IN ({smarks}))
               {plausible}
             GROUP BY f.project, f.subject_entity_id, f.predicate
             ORDER BY MAX(f.valid_from_epoch) DESC, f.project ASC, f.subject_entity_id ASC, f.predicate ASC LIMIT 256"
        );
        let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        for p in read.projects { params.push(Box::new(p.clone())); }
        for s in read.seeds { params.push(Box::new(s.clone())); }
        for s in read.seeds { params.push(Box::new(s.clone())); }
        push_plausible_params(&mut params, as_of_epoch, read.scope);
        collect(sql, params, 3, &mut seen, &mut ordered)?;
    }
    Ok(ordered)
}

/// S3: the plausible-active SQL fragment for discovery scans, mirroring the
/// authoritative scope rule (`truth.rs`/`edges.rs`: `read_scope.is_empty()
/// || fact_scope.is_empty() || fact_scope.eq_ignore_ascii_case(read_scope)`)
/// exactly — an unscoped read sees every scope (no scope filter at all), a
/// scoped read sees unscoped facts plus ASCII-case-insensitive scope matches
/// (`COLLATE NOCASE` is exact ASCII case-insensitive comparison in SQLite).
fn plausible_active_fragment(scope: &str) -> String {
    let scope_clause = if scope.is_empty() {
        ""
    } else {
        " AND (f.scope = '' OR f.scope = ? COLLATE NOCASE)"
    };
    format!(
        "AND f.valid_from_epoch <= ?{scope_clause}
               AND NOT EXISTS (SELECT 1 FROM fact_retractions fr WHERE fr.fact_id = f.fact_id)"
    )
}

/// Params for `plausible_active_fragment`, in fragment order: the scope
/// placeholder exists only when the read is scoped.
fn push_plausible_params(params: &mut Vec<Box<dyn rusqlite::types::ToSql>>, as_of_epoch: i64, scope: &str) {
    params.push(Box::new(as_of_epoch));
    if !scope.is_empty() {
        params.push(Box::new(scope.to_string()));
    }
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
    let candidates = discover_candidate_slots(store, read, as_of_epoch)?;
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    // H5 refill: the per-priority budgets apply to slots that SURVIVE truth
    // resolution — slots discarded because their support revisions are all
    // ineligible, their joint groups are broken, or a cross-slot corrects
    // suppresses them must never crowd valid slots out of the budget.
    // Discovery order is priority order, so refilling strictly prefers
    // higher-priority candidates. Resolution always runs over the complete
    // selected slot set, so re-resolution after refilling stays exact.
    let budget = |priority: u8| match priority {
        1 => 16usize,
        2 => 24,
        _ => 24,
    };
    let mut selected: Vec<(FactSlot, u8)> = Vec::new();
    let mut selected_keys: HashSet<FactSlot> = HashSet::new();
    // S2: independent per-priority pending queues — a candidate is never
    // discarded just because its priority happened to be at budget when
    // first reached; if resolution later kills some of that priority's
    // slots, the remaining candidates of THAT priority refill the deficit
    // in order. The total cap counts selections exactly once.
    let mut pending: [std::collections::VecDeque<FactSlot>; 4] = Default::default();
    for (slot, priority) in candidates {
        pending[priority as usize].push_back(slot);
    }
    let mut facts = Vec::new();
    for _pass in 0..4 {
        // Count currently surviving slots per priority.
        let surviving: HashSet<FactSlot> = facts
            .iter()
            .map(|f: &EffectiveFact| (f.project.clone(), f.subject_entity_id.clone(), f.predicate.clone()))
            .collect();
        let mut surv_count: HashMap<u8, usize> = HashMap::new();
        for (slot, priority) in &selected {
            if surviving.contains(slot) {
                *surv_count.entry(*priority).or_insert(0) += 1;
            }
        }
        // Refill deficient priorities in priority order, popping each
        // queue in discovery order without ever skipping past candidates
        // of a momentarily-full priority.
        let mut added = 0usize;
        for p in [1u8, 2, 3] {
            while surv_count.get(&p).copied().unwrap_or(0) < budget(p) && selected.len() < 96 {
                let Some(slot) = pending[p as usize].pop_front() else { break };
                if selected_keys.contains(&slot) {
                    continue;
                }
                // The optimistic increment assumes each newly selected slot
                // survives; the next pass corrects any that resolution
                // discards, so invalid slots can never crowd out valid ones.
                selected_keys.insert(slot.clone());
                selected.push((slot, p));
                *surv_count.entry(p).or_insert(0) += 1;
                added += 1;
            }
        }
        if added == 0 {
            break;
        }
        let slot_set: HashSet<FactSlot> = selected.iter().map(|(s, _)| s.clone()).collect();
        facts = resolve_effective_facts(store, slot_set, read.scope, as_of_epoch, &eligible)?;
        // Stop early once every priority is either satisfied by surviving
        // slots or has no candidates left to refill with (or the total cap
        // is reached).
        let surviving_after: HashSet<FactSlot> = facts
            .iter()
            .map(|f: &EffectiveFact| (f.project.clone(), f.subject_entity_id.clone(), f.predicate.clone()))
            .collect();
        let mut all_done = true;
        for p in [1u8, 2, 3] {
            let cnt = selected.iter().filter(|(s, pr)| *pr == p && surviving_after.contains(s)).count();
            if cnt < budget(p) && !pending[p as usize].is_empty() && selected.len() < 96 {
                all_done = false;
                break;
            }
        }
        if all_done {
            break;
        }
    }
    Ok(facts)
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
/// Build deterministic truth-layer conflict memberships for visible conflicted
/// facts (R1): slot conflicts (`slot:project|subject|predicate`) and undirected
/// connected components of `contradicts` / `corrects` edges between visible
/// edge-contradicted facts (`edge:<min_fact_id>`).
fn build_conflict_memberships(
    visible_conflicted: &[&super::FactRow],
    temporal_conflicted: &HashSet<String>,
    edge_contradicted: &HashSet<String>,
    component_edges: &[&super::edges::FactEdgeRow],
) -> HashMap<String, Vec<ConflictMembership>> {
    let mut out: HashMap<String, Vec<ConflictMembership>> = HashMap::new();
    let visible_set: HashSet<&str> = visible_conflicted.iter().map(|f| f.fact_id.as_str()).collect();
    for fact in visible_conflicted {
        if temporal_conflicted.contains(&fact.fact_id) {
            out.entry(fact.fact_id.clone()).or_default().push(ConflictMembership {
                group_id: format!("slot:{}|{}|{}", fact.project, fact.subject_entity_id, fact.predicate),
                branch_id: fact.fact_id.clone(),
            });
        }
    }
    let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
    for edge in component_edges {
        if !matches!(edge.edge_type.as_str(), "contradicts" | "corrects") {
            continue;
        }
        let u = edge.from_fact_id.as_str();
        let v = edge.to_fact_id.as_str();
        if edge_contradicted.contains(u) && edge_contradicted.contains(v) && visible_set.contains(u) && visible_set.contains(v) {
            adj.entry(u).or_default().push(v);
            adj.entry(v).or_default().push(u);
        }
    }
    let mut sorted_nodes: Vec<&str> = adj.keys().copied().collect();
    sorted_nodes.sort_unstable();
    let mut visited: HashSet<&str> = HashSet::new();
    for start in sorted_nodes {
        if !visited.insert(start) {
            continue;
        }
        let mut comp = vec![start];
        let mut stack = vec![start];
        while let Some(cur) = stack.pop() {
            if let Some(neighbors) = adj.get(cur) {
                for &nxt in neighbors {
                    if visited.insert(nxt) {
                        comp.push(nxt);
                        stack.push(nxt);
                    }
                }
            }
        }
        if comp.len() < 2 {
            continue;
        }
        comp.sort_unstable();
        let group_id = format!("edge:{}", comp[0]);
        for fid in comp {
            out.entry(fid.to_string()).or_default().push(ConflictMembership {
                group_id: group_id.clone(),
                branch_id: fid.to_string(),
            });
        }
    }
    for memberships in out.values_mut() {
        memberships.sort();
        memberships.dedup();
    }
    out
}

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
    let mut visible_rows: Vec<(&super::FactRow, Vec<String>)> = Vec::new();
    for belief in &truth.beliefs {
        let fact = &facts[belief.fact_idx];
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
        visible_rows.push((fact, passage_ids));
    }
    let visible_conflicted: Vec<&super::FactRow> = visible_rows
        .iter()
        .filter(|(f, _)| f.status == "conflicted")
        .map(|(f, _)| *f)
        .collect();
    let mut memberships_map = build_conflict_memberships(
        &visible_conflicted,
        &truth.temporal_conflicted_facts,
        &truth.edge_contradicted_facts,
        &component_eligible.rows,
    );
    let mut out: Vec<EffectiveFact> = visible_rows
        .into_iter()
        .map(|(fact, passage_ids)| EffectiveFact {
            conflict_memberships: memberships_map.remove(&fact.fact_id).unwrap_or_default(),
            fact_id: fact.fact_id.clone(),
            project: fact.project.clone(),
            subject_entity_id: fact.subject_entity_id.clone(),
            predicate: fact.predicate.clone(),
            object_entity_id: fact.object_entity_id.clone(),
            object_text: fact.object_text.clone(),
            status: fact.status.clone(),
            valid_until_epoch: fact.valid_until_epoch,
            passage_ids,
        })
        .collect();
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
    // passages. H5: discovery scans ONLY plausibly-active rows — valid at
    // or before as_of, in scope, never retracted — so ineligible rows can
    // never crowd valid slots out of the budget. Once a slot key is
    // selected, resolution still materializes the COMPLETE slot (all rows
    // including future/scoped/retracted) or dominance and suppression
    // could not be computed. The window overfetches 4x so the refill loop
    // below can replace slots resolution still discards.
    let as_of_epoch = unix_seconds_from_iso(as_of).unwrap_or(0);
    let plausible = plausible_active_fragment(scope);
    let sql = format!(
        "SELECT DISTINCT f.project, f.subject_entity_id, f.predicate FROM facts f
         JOIN fact_supports fs ON fs.fact_id = f.fact_id
         WHERE fs.passage_id IN ({pidmarks}) AND f.project IN ({pmarks})
           {plausible}
         ORDER BY f.project, f.subject_entity_id, f.predicate
         LIMIT 256"
    );
    let mut stmt = store.conn.prepare(&sql)?;
    let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    for p in passage_ids {
        params.push(Box::new(p.clone()));
    }
    for p in projects {
        params.push(Box::new(p.clone()));
    }
    push_plausible_params(&mut params, as_of_epoch, scope);
    let rows = stmt.query_map(params_from_iter(params.iter()), |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
    })?;
    let mut candidates: Vec<FactSlot> = Vec::new();
    for row in rows {
        let slot = row?;
        if !candidates.contains(&slot) {
            candidates.push(slot);
        }
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    // Budget 64 SURVIVING slots, refilled in deterministic scan order.
    let eligible = eligible_revisions(store, projects, as_of, scope)?;
    let mut selected: Vec<FactSlot> = Vec::new();
    let mut cursor = 0usize;
    let mut effective = Vec::new();
    for _pass in 0..4 {
        let surviving: HashSet<FactSlot> = effective
            .iter()
            .map(|f: &EffectiveFact| (f.project.clone(), f.subject_entity_id.clone(), f.predicate.clone()))
            .collect();
        let surv_count = selected.iter().filter(|s| surviving.contains(*s)).count();
        let mut want = 64usize.saturating_sub(surv_count);
        let mut added = 0usize;
        while want > 0 && cursor < candidates.len() && selected.len() < 192 {
            let slot = candidates[cursor].clone();
            cursor += 1;
            if selected.contains(&slot) {
                continue;
            }
            selected.push(slot);
            want -= 1;
            added += 1;
        }
        // T4: nothing new selected — the resolution output would be
        // identical to the previous pass, so break BEFORE paying for a
        // duplicate truth resolution (matching effective_bridge_graph).
        if added == 0 {
            break;
        }
        let slot_set: HashSet<FactSlot> = selected.iter().cloned().collect();
        effective = resolve_effective_facts(store, slot_set, scope, as_of_epoch, &eligible)?;
        // Stop early once the surviving budget is satisfied or there is
        // nothing left to refill with.
        let surviving_after: HashSet<FactSlot> = effective
            .iter()
            .map(|f: &EffectiveFact| (f.project.clone(), f.subject_entity_id.clone(), f.predicate.clone()))
            .collect();
        let surv_after = selected.iter().filter(|s| surviving_after.contains(*s)).count();
        if surv_after >= 64 || cursor >= candidates.len() || selected.len() >= 192 {
            break;
        }
    }    // Emit (subject, object) pairs ONLY for surviving effective facts whose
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
    // T1: ONLY seed-touching facts may leave this function. The bridge
    // graph legitimately includes edge-closure neighbors (a depends_on-
    // linked premise fact about a DIFFERENT entity); returning them as
    // targeted evidence would let a neighbor's predicate falsely satisfy
    // L1 claim corroboration for the seed entity's query. `out` stays
    // capped, but `touching_facts` is never truncated early — every
    // seed-touching fact is collected in one pass so corroboration
    // evidence is complete for every passage that made the cap.
    let mut touching_facts: Vec<EffectiveFact> = Vec::new();
    let mut out: Vec<String> = Vec::new();
    for fact in &facts {
        let touches = seed_set.contains(fact.subject_entity_id.as_str())
            || fact.object_entity_id.as_deref().is_some_and(|o| seed_set.contains(o));
        if !touches {
            continue;
        }
        for pid in &fact.passage_ids {
            if out.len() < cap && !out.contains(pid) {
                out.push(pid.clone());
            }
        }
        touching_facts.push(fact.clone());
    }
    Ok((out, touching_facts))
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
