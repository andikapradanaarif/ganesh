//! Memory-native verbs (`timeline`, `diff`): deterministic truth-native
//! read surfaces built strictly over the single authoritative M3.6-C truth
//! pipeline — `resolve_truth_from_snapshot_parts` over complete logical
//! slots with edge closure, `eligible_revisions` visibility and the
//! `AssertionReadout` projection. NEVER raw `facts` SQL at emission time,
//! NEVER a second truth resolver. Both verbs use the exact
//! snapshot-under-lock / resolve-off-lock split shared with `query.rs` and
//! `explain.rs`: every SQL input is captured inside the snapshot, and the
//! `resolve` half performs zero store access.

use std::collections::{HashMap, HashSet};

use crate::store::StoreError;

use super::truth;
use super::{invalid_fact, normalize_entity_key, object_identity_key, unix_seconds_from_iso, FactRow};

/// One chronological timeline entry: a surviving grounded belief row with
/// its resolved valid-time interval, healed surviving object text and
/// caller-openable citations.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct TimelineEntry {
    pub fact_id: String,
    pub project: String,
    pub subject_entity_id: String,
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub fact_semantics: String,
    pub slot_cardinality: String,
    pub status: String,
    pub valid_from: String,
    pub valid_until: Option<String>,
    pub scope: String,
    pub citations: Vec<String>,
    pub supersedes_fact_id: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct MemoryTimelineResponse {
    pub status: String,
    pub subject: String,
    pub effective_time: String,
    pub scope: String,
    pub total_entries: usize,
    pub truncated: bool,
    pub entries: Vec<TimelineEntry>,
}

/// One side of a diff record: an effective belief as it stood at one point
/// in time, carrying only citations openable at `until`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct DiffFact {
    pub fact_id: String,
    pub project: String,
    pub subject_entity_id: String,
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub fact_semantics: String,
    pub slot_cardinality: String,
    pub status: String,
    pub valid_from: String,
    pub valid_until: Option<String>,
    pub scope: String,
    pub citations: Vec<String>,
    /// True when zero caller-openable citations remain at `until` — the
    /// belief is reported for temporal completeness but its evidence was
    /// revoked or deleted since. Never emits a dead token.
    pub evidence_withdrawn: bool,
    /// removal classification, present only inside the `removed` bucket:
    /// revoked_or_deleted | retracted | superseded | expired
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removal_reason: Option<String>,
}

/// A single-cardinality before/after transition: value updates,
/// supersessions, conflicts opening and conflicts resolving all surface as
/// one paired record.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct DiffTransition {
    pub project: String,
    pub subject_entity_id: String,
    pub subject: String,
    pub predicate: String,
    pub scope: String,
    pub before: Vec<DiffFact>,
    pub after: Vec<DiffFact>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct MemoryDiffResponse {
    pub status: String,
    pub since: String,
    pub until: String,
    pub scope: String,
    pub total_changes: usize,
    pub truncated: bool,
    pub updated: Vec<DiffTransition>,
    pub added: Vec<DiffFact>,
    pub removed: Vec<DiffFact>,
}

/// Subject entity resolution inside caller projects: canonical name or
/// alias, normalized exact match. Project-local identity is preserved —
/// two distinct project-local entities with the same name both match and
/// are never merged.
fn resolve_subject_entities(
    entities: &[super::profile::EntityRow],
    aliases: &[(String, String)],
    subject: &str,
) -> HashSet<String> {
    let needle = normalize_entity_key(subject);
    let mut out = HashSet::new();
    for e in entities {
        if normalize_entity_key(&e.name) == needle {
            out.insert(e.id.clone());
        }
    }
    for (id, alias) in aliases {
        if normalize_entity_key(alias) == needle {
            out.insert(id.clone());
        }
    }
    out
}

/// Citations derived from the assertion readout backing pairs — the exact
/// derivation `resolve_visible_beliefs` performs, factored so timeline and
/// diff presentation share it byte-for-byte. Backing is already restricted
/// to complete groups of currently eligible assertions by the projection,
/// so every token here is caller-openable at the resolution's as_of.
fn citations_from_backing(backing: &[(String, String)]) -> Vec<String> {
    let mut citations = Vec::new();
    for (passage, _) in backing {
        let token = crate::citation::token_for(passage);
        if !citations.contains(&token) {
            citations.push(token);
        }
    }
    citations
}

fn backing_fact_ids(coalesced: &HashMap<String, Vec<String>>, fact_id: &str) -> Vec<String> {
    coalesced
        .get(fact_id)
        .cloned()
        .unwrap_or_else(|| vec![fact_id.to_string()])
}

fn backing_fact_refs(ids: &[String]) -> Vec<&str> {
    ids.iter().map(String::as_str).collect()
}

/// One singleton valid-time interval candidate before scoped-overlay
/// resolution. `entry` carries the displayable fact projection; the epoch
/// fields are the interval algebra inputs. `status_kind` distinguishes the
/// resolved containing reign from completed history independently of the
/// lifecycle-style status a future closure may have given the row.
struct SingletonIntervalCandidate {
    entry: TimelineEntry,
    valid_from_epoch: i64,
    valid_until_epoch: Option<i64>,
    /// Valid-time onset of the continuous truth reign this candidate belongs
    /// to. Dominance uses this rather than an authority-step boundary, exactly
    /// matching `truth::dominance_key` at every point inside the reign.
    dominance_epoch: i64,
    /// Opening epoch of the continuous truth reign, used only as the bounded
    /// citation-evidence fallback when a resumed segment has no assertion at
    /// its own clipping boundary.
    reign_start_epoch: i64,
    authority: i64,
    object_key: String,
    exact_scope: bool,
    status_kind: &'static str,
}

#[allow(clippy::too_many_arguments)]
fn singleton_interval_candidate(
    mut entry: TimelineEntry,
    valid_from: String,
    valid_from_epoch: i64,
    valid_until: Option<String>,
    valid_until_epoch: Option<i64>,
    dominance_epoch: i64,
    reign_start_epoch: i64,
    authority: i64,
    object_key: String,
    exact_scope: bool,
    status_kind: &'static str,
) -> SingletonIntervalCandidate {
    entry.valid_from = valid_from;
    entry.valid_until = valid_until;
    SingletonIntervalCandidate {
        entry,
        valid_from_epoch,
        valid_until_epoch,
        dominance_epoch,
        reign_start_epoch,
        authority,
        object_key,
        exact_scope,
        status_kind,
    }
}

/// Rejoin adjacent authority sub-steps of one continuous reign for direct
/// lane emission. Scoped reads deliberately keep the sub-steps until
/// `merge_scoped_slot_candidates` can evaluate their pointwise dominance.
fn coalesce_direct_step_candidates(
    candidates: Vec<SingletonIntervalCandidate>,
) -> Vec<SingletonIntervalCandidate> {
    let mut out: Vec<SingletonIntervalCandidate> = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        if let Some(previous) = out.last_mut() {
            if previous.entry.fact_id == candidate.entry.fact_id
                && previous.entry.scope == candidate.entry.scope
                && previous.reign_start_epoch == candidate.reign_start_epoch
                && previous.dominance_epoch == candidate.dominance_epoch
                && previous.valid_until_epoch == Some(candidate.valid_from_epoch)
            {
                previous.valid_until_epoch = candidate.valid_until_epoch;
                previous.entry.valid_until = candidate.entry.valid_until.clone();
                previous.authority = candidate.authority;
                continue;
            }
        }
        out.push(candidate);
    }
    out
}

fn candidate_active_at(candidate: &SingletonIntervalCandidate, epoch: i64) -> bool {
    candidate.valid_from_epoch <= epoch
        && candidate.valid_until_epoch.is_none_or(|until| epoch < until)
}

/// Resolve overlap-free scoped singleton history for one logical slot. The
/// dominance tuple is exactly the beliefs-channel tuple — valid-time onset,
/// authority, then scope specificity — evaluated pointwise over every epoch
/// boundary rather than only at as_of, so base rows close where scoped
/// overlays begin and never overlap them in windowed reads.
/// Returns `(start_epoch, end_epoch, citation_start_epoch, entry)` where
/// `citation_start_epoch` equals `candidate.valid_from_epoch` so a resumed
/// continuation segment (e.g. a base row resuming after a shorter override
/// expires at `as_of`, F8 seed 3885) retains its own pre-override evidence
/// while still excluding any assertion at or after `end_epoch` (F2).
fn merge_scoped_slot_candidates(
    candidates: &[SingletonIntervalCandidate],
    as_of_epoch: i64,
) -> Vec<(i64, Option<i64>, i64, TimelineEntry)> {
    let mut boundaries: Vec<i64> = Vec::new();
    let mut displays: HashMap<i64, String> = HashMap::new();
    for candidate in candidates {
        if candidate.valid_from_epoch > as_of_epoch {
            continue;
        }
        boundaries.push(candidate.valid_from_epoch);
        displays.entry(candidate.valid_from_epoch)
            .and_modify(|cur| {
                if candidate.entry.valid_from < *cur {
                    *cur = candidate.entry.valid_from.clone();
                }
            })
            .or_insert_with(|| candidate.entry.valid_from.clone());
        if let (Some(until_epoch), Some(until)) = (candidate.valid_until_epoch, candidate.entry.valid_until.clone()) {
            // Include `until_epoch == as_of_epoch`: half-open intervals
            // `[valid_from, valid_until)` expire AT `valid_until`, so a
            // candidate closing at `as_of` must not stretch past `as_of` as
            // active (caught by F8 soak seed 3885).
            if until_epoch <= as_of_epoch {
                boundaries.push(until_epoch);
                displays.entry(until_epoch)
                    .and_modify(|cur| {
                        if until < *cur {
                            *cur = until.clone();
                        }
                    })
                    .or_insert(until);
            }
        }
    }
    boundaries.sort_unstable();
    boundaries.dedup();
    if boundaries.is_empty() {
        return Vec::new();
    }
    let mut ranges: Vec<(i64, Option<i64>)> = boundaries
        .windows(2)
        .map(|w| (w[0], Some(w[1])))
        .collect();
    let last = *boundaries.last().expect("non-empty boundaries");
    if candidates.iter().any(|candidate| candidate_active_at(candidate, last)) {
        ranges.push((last, None));
    }

    struct WonSegment {
        start: i64,
        end: Option<i64>,
        winners: Vec<usize>,
        conflicted: bool,
    }
    let mut segments: Vec<WonSegment> = Vec::new();
    for (start, end) in ranges {
        let probe = start;
        let active: Vec<usize> = candidates
            .iter()
            .enumerate()
            .filter(|(_, candidate)| candidate_active_at(candidate, probe))
            .map(|(index, _)| index)
            .collect();
        if active.is_empty() {
            continue;
        }
        let dominance = |index: usize| {
            let candidate = &candidates[index];
            (candidate.dominance_epoch, candidate.authority, u8::from(candidate.exact_scope))
        };
        let best = active.iter().map(|&index| dominance(index)).max().expect("active segment");
        let mut winners: Vec<usize> = active
            .into_iter()
            .filter(|&index| dominance(index) == best)
            .collect();
        winners.sort_unstable();
        let distinct_objects: HashSet<&str> = winners
            .iter()
            .map(|&index| candidates[index].object_key.as_str())
            .collect();
        let conflicted = distinct_objects.len() > 1
            || winners.iter().any(|&index| candidates[index].status_kind == "conflicted");
        if let Some(previous) = segments.last_mut() {
            if previous.winners.len() == 1
                && winners.len() == 1
                && previous.end == Some(start)
                && candidates[previous.winners[0]].entry.fact_id == candidates[winners[0]].entry.fact_id
                && candidates[previous.winners[0]].entry.scope == candidates[winners[0]].entry.scope
            {
                // Use the latest sub-step as the representative of the
                // coalesced continuous winner. The emitted valid_from still
                // comes from the segment opening, but future closure/status
                // must come from the step that actually reaches as_of.
                previous.winners[0] = winners[0];
                previous.end = end;
                previous.conflicted |= conflicted;
                continue;
            }
        }
        segments.push(WonSegment { start, end, winners, conflicted });
    }

    let mut out = Vec::new();
    for segment in &segments {
        let covers_as_of = segment.start <= as_of_epoch
            && segment.end.is_none_or(|end| as_of_epoch < end);
        let Some(valid_from) = displays.get(&segment.start).cloned() else { continue };
        for &winner in &segment.winners {
            let candidate = &candidates[winner];
            let mut entry = candidate.entry.clone();
            entry.valid_from = valid_from.clone();
            let end_epoch = if covers_as_of {
                let has_scheduled_future_successor = segment.end.is_none()
                    && candidate.valid_until_epoch.is_some_and(|u| u > as_of_epoch);
                if has_scheduled_future_successor {
                    entry.valid_until = candidate.entry.valid_until.clone();
                    entry.status = if matches!(candidate.entry.status.as_str(), "stale_dependency" | "needs_recheck") {
                        candidate.entry.status.clone()
                    } else if segment.conflicted {
                        "conflicted".to_string()
                    } else if candidate.entry.status == "superseded" {
                        "superseded".to_string()
                    } else {
                        "active".to_string()
                    };
                    candidate.valid_until_epoch
                } else {
                    entry.valid_until = None;
                    entry.status = if matches!(candidate.entry.status.as_str(), "stale_dependency" | "needs_recheck") {
                        candidate.entry.status.clone()
                    } else if segment.conflicted {
                        "conflicted".to_string()
                    } else {
                        "active".to_string()
                    };
                    None
                }
            } else {
                entry.valid_until = segment.end.and_then(|end| displays.get(&end).cloned());
                entry.status = "superseded".to_string();
                segment.end
            };
            out.push((segment.start, end_epoch, candidate.reign_start_epoch, entry));
        }
    }
    out
}

/// Timeline emission admissibility over one resolved fact: caller-home
/// project, never retracted/unsupported, never future, never wrong-scope.
/// Groundedness (non-empty citations) is checked by the caller because it
/// depends on the readout.
fn timeline_row_admissible(fact: &FactRow, caller_projects: &[String], scope: &str, as_of_epoch: i64) -> bool {
    if !caller_projects.iter().any(|p| p == &fact.project) {
        return false;
    }
    if matches!(fact.status.as_str(), "retracted" | "unsupported") {
        return false;
    }
    if fact.valid_from_epoch > as_of_epoch {
        return false;
    }
    if !scope.is_empty() && !fact.scope.is_empty() && !fact.scope.eq_ignore_ascii_case(scope) {
        return false;
    }
    true
}

/// `[from, to]` window overlap: entries whose `[valid_from, valid_until)`
/// overlaps the window. Open-ended state rows overlap any `from`; episodes
/// are point events that must start inside the window.
fn window_overlaps(
    valid_from_epoch: i64,
    valid_until_epoch: Option<i64>,
    is_episode: bool,
    from_epoch: Option<i64>,
    to_epoch: Option<i64>,
) -> bool {
    // Calendar `to` is inclusive of the entire calendar day: a midnight
    // epoch bounds the day it opens, so an entry starting at any time OF
    // that day still overlaps the window. Overflow can never reject.
    if let Some(end_excl) = to_epoch.and_then(|t| t.checked_add(86_400)) {
        if valid_from_epoch >= end_excl {
            return false;
        }
    }
    if let Some(f) = from_epoch {
        match valid_until_epoch {
            Some(u) => {
                if u <= f {
                    return false;
                }
            }
            None => {
                if is_episode && valid_from_epoch < f {
                    return false;
                }
            }
        }
    }
    true
}

fn valid_date_or_err(value: &str, field: &str) -> Result<i64, StoreError> {
    if !crate::types::valid_calendar_date(value) {
        return Err(invalid_fact(format!("{field} must be YYYY-MM-DD, got {value:?}")));
    }
    unix_seconds_from_iso(value)
        .ok_or_else(|| invalid_fact(format!("{field} must be valid ISO chronology, got {value:?}")))
}

/// Snapshot of every SQL input timeline resolution needs, captured under
/// the caller's store lock. Resolution runs off-lock in `.resolve()`.
pub struct MemoryTimelineSnapshot {
    subject: String,
    predicate: Option<String>,
    scope: String,

    as_of: String,
    as_of_epoch: i64,
    from_epoch: Option<i64>,
    to_epoch: Option<i64>,
    limit: usize,
    caller_projects: Vec<String>,
    /// Crate-visible for the materialization-bounds regression tests: how
    /// many rows the seed actually loaded is the entire point of the test.
    pub(crate) facts: Vec<FactRow>,
    eligible: HashMap<String, crate::store::RevisionMeta>,
    sql: truth::TruthSqlSnapshot,
    edge_snapshot: truth::EdgeSnapshot,
    component_edges: Vec<usize>,
    closure_artifacts: truth::ClosureArtifacts,
    scans_after_sql: usize,
    names: HashMap<String, String>,
    subject_entity_ids: HashSet<String>,
    openable_revisions: HashSet<String>,
}

/// Capture the timeline inputs under the store lock: subject entity
/// resolution (canonical name or alias inside the caller projects), the
/// complete logical slots of every matched entity with truth-affecting edge
/// closure, plus the truth SQL snapshot. Zero resolution happens here.
/// Timeline verb inputs — bundled exactly as `explain.rs` bundles
/// `ExplainRequest`, keeping the snapshot arity flat.
pub struct MemoryTimelineRequest {
    pub subject: String,
    pub predicate: Option<String>,
    pub scope: String,
    pub from: Option<String>,
    pub to: Option<String>,
    pub as_of: String,
    pub limit: usize,
}

pub fn memory_timeline_snapshot(
    store: &crate::store::Store,
    caller_projects: &[String],
    req: &MemoryTimelineRequest,
) -> Result<MemoryTimelineSnapshot, StoreError> {
    let subject = req.subject.as_str();
    let scope = req.scope.as_str();
    let as_of = req.as_of.as_str();
    let limit = req.limit;
    if subject.trim().is_empty() {
        return Err(invalid_fact("subject must be non-empty"));
    }
    if !(1..=200).contains(&limit) {
        return Err(invalid_fact(format!("limit must be within 1..=200, got {limit}")));
    }
    let as_of_epoch = valid_date_or_err(as_of, "as_of")?;
    let from_epoch = req.from.as_deref().map(|f| valid_date_or_err(f, "from")).transpose()?;
    let to_epoch = req.to.as_deref().map(|t| valid_date_or_err(t, "to")).transpose()?;
    if let (Some(f), Some(t)) = (from_epoch, to_epoch) {
        if f > t {
            return Err(invalid_fact("from must be <= to"));
        }
    }
    let predicate = req.predicate.as_deref().map(str::trim).filter(|p| !p.is_empty()).map(str::to_string);
    let eligible = crate::store::eligible_revisions(store, caller_projects, as_of, scope)?;
    let entities = super::profile::load_entities(store, caller_projects, &[])?;
    let aliases = super::profile::load_aliases(store, caller_projects, &[])?;
    let ids = resolve_subject_entities(&entities, &aliases, subject);
    let foreign: Vec<_> = eligible
        .iter()
        .filter(|(_, meta)| !caller_projects.contains(&meta.project))
        .map(|(id, _)| id)
        .collect();
    let edge_snapshot = truth::EdgeSnapshot::load(store)?;
    let (facts, component_edges, closure_artifacts) = if ids.is_empty() {
        (Vec::new(), Vec::new(), truth::ClosureArtifacts::complete())
    } else {
        let closure = super::profile::load_subject_slots(store, &ids, predicate.as_deref(), &foreign, &edge_snapshot, &eligible, scope)?;
        let artifacts = truth::ClosureArtifacts {
            completeness: closure.completeness,
            unloaded_neighbors: closure.unloaded_neighbors,
            unloaded_causes: closure.unloaded_causes,
            measurements: closure.measurements,
        };
        (closure.facts, closure.component_edges, artifacts)
    };
    let all_ids: Vec<String> = facts.iter().map(|f| f.fact_id.clone()).collect();
    let sql = truth::TruthSqlSnapshot::load(store, &all_ids)?;
    let scans_after_sql = store.edge_scans.get();
    let mut names_needed: Vec<String> = Vec::new();
    for fact in &facts {
        names_needed.push(fact.subject_entity_id.clone());
        names_needed.extend(fact.object_entity_id.iter().cloned());
    }
    names_needed.sort();
    names_needed.dedup();
    let names = super::query::entity_names(store, &names_needed)?;
    let candidate_revisions: HashSet<String> = sql
        .support_groups
        .values()
        .flatten()
        .map(|(_, _, revision, _)| revision.clone())
        .collect();
    let openable_revisions = crate::store::filter_openable_revisions(store, &candidate_revisions, caller_projects)?;
    Ok(MemoryTimelineSnapshot {
        subject: subject.to_string(),
        predicate,
        scope: scope.to_string(),
        as_of: as_of.to_string(),
        as_of_epoch,
        from_epoch,
        to_epoch,
        limit,
        caller_projects: caller_projects.to_vec(),
        facts,
        eligible,
        sql,
        edge_snapshot,
        component_edges,
        closure_artifacts,
        scans_after_sql,
        names,
        subject_entity_ids: ids,
        openable_revisions,
    })
}

impl MemoryTimelineSnapshot {
    /// Off-lock resolution: the exact truth pipeline over the pre-acquired
    /// snapshot, then deterministic chronological emission. Performs zero
    /// store access.
    pub fn resolve(mut self) -> Result<MemoryTimelineResponse, StoreError> {
        let empty = |subject: &str, as_of: &str, scope: &str| MemoryTimelineResponse {
            status: "ok".to_string(),
            subject: subject.to_string(),
            effective_time: as_of.to_string(),
            scope: scope.to_string(),
            total_entries: 0,
            truncated: false,
            entries: vec![],
        };
        if self.subject_entity_ids.is_empty() {
            return Ok(empty(&self.subject, &self.as_of, &self.scope));
        }
        let component_eligible = truth::EligibleEdgeSnapshot::from_component(
            &self.edge_snapshot.graph,
            &self.component_edges,
            self.edge_snapshot.scans_before(),
        );
        let truth = truth::resolve_truth_from_snapshot_parts(
            &self.sql,
            &mut self.facts,
            &self.eligible,
            self.as_of_epoch,
            &self.scope,
            &component_eligible,
            &self.closure_artifacts,
            self.scans_after_sql,
        )?;
        let readout = &truth.readout;
        let predicate_filter = self.predicate.as_deref();
        let mut entries: Vec<(i64, TimelineEntry)> = Vec::new();
        let mut singleton_slots: std::collections::BTreeMap<(String, String, String), Vec<SingletonIntervalCandidate>> = std::collections::BTreeMap::new();
        for fact in &self.facts {
            // Edge closure loads OTHER entities' facts as truth inputs
            // (corrections, premises, contradiction endpoints) — they shape
            // resolution but are never this subject's timeline entries.
            if !self.subject_entity_ids.contains(&fact.subject_entity_id) {
                continue;
            }
            if let Some(p) = predicate_filter {
                if fact.predicate != p {
                    continue;
                }
            }
            if !timeline_row_admissible(fact, &self.caller_projects, &self.scope, self.as_of_epoch) {
                continue;
            }
            if truth.corrected_facts.contains(&fact.fact_id) {
                continue;
            }
            if !readout.facts.contains_key(&fact.fact_id) {
                continue;
            }
            let subject_name = self.names.get(&fact.subject_entity_id).cloned().unwrap_or_default();
            let make_entry = |status: String, valid_from: String, valid_until: Option<String>, supersedes_fact_id: Option<String>, citations: Vec<String>| TimelineEntry {
                fact_id: fact.fact_id.clone(),
                project: fact.project.clone(),
                subject_entity_id: fact.subject_entity_id.clone(),
                subject: subject_name.clone(),
                predicate: fact.predicate.clone(),
                object: fact.object_text.clone(),
                fact_semantics: fact.fact_semantics.clone(),
                slot_cardinality: fact.slot_cardinality.clone(),
                status,
                valid_from,
                valid_until,
                scope: fact.scope.clone(),
                citations,
                supersedes_fact_id,
            };
            if fact.slot_cardinality == "single" {
                // Only truth-grounded facts may participate in interval
                // resolution; citation openability is checked strictly AFTER
                // scoped-overlay merging so an unopenable override still
                // closes the interval it supersedes and clipped intervals
                // cite only evidence inside their final bounds.
                if !readout.facts.get(&fact.fact_id).is_some_and(|p| !p.backing.is_empty()) {
                    continue;
                }
                let mut candidates = Vec::new();
                if let Some(reigns) = truth.singleton_historical_reigns.get(&fact.fact_id) {
                    for reign in reigns {
                        if reign.valid_until_epoch == Some(reign.valid_from_epoch) {
                            continue;
                        }
                        let object_key = object_identity_key(fact.object_entity_id.as_deref(), &fact.object_text);
                        let exact_scope = !fact.scope.is_empty() && fact.scope.eq_ignore_ascii_case(&self.scope);
                        let steps = if reign.authority_steps.is_empty() {
                            vec![(reign.valid_from.clone(), reign.valid_from_epoch, reign.authority)]
                        } else {
                            reign.authority_steps.clone()
                        };
                        for (step_index, (step_from, step_from_epoch, step_authority)) in steps.iter().enumerate() {
                            let (step_until, step_until_epoch) = if step_index + 1 < steps.len() {
                                (Some(steps[step_index + 1].0.clone()), Some(steps[step_index + 1].1))
                            } else {
                                (reign.valid_until.clone(), reign.valid_until_epoch)
                            };
                            candidates.push(singleton_interval_candidate(
                                make_entry(
                                    "superseded".to_string(),
                                    step_from.clone(),
                                    step_until.clone(),
                                    reign.predecessor.clone(),
                                    Vec::new(),
                                ),
                                step_from.clone(),
                                *step_from_epoch,
                                step_until,
                                step_until_epoch,
                                reign.valid_from_epoch,
                                reign.valid_from_epoch,
                                *step_authority,
                                object_key.clone(),
                                exact_scope,
                                "superseded",
                            ));
                        }
                    }
                }
                let collapsed = fact.valid_until_epoch == Some(fact.valid_from_epoch);
                if !collapsed {
                    let supersedes_fact_id = match truth.singleton_active_predecessors.get(&fact.fact_id) {
                        Some(recomputed) => recomputed.clone(),
                        None => fact.supersedes_fact_id.clone(),
                    };
                    let object_key = object_identity_key(fact.object_entity_id.as_deref(), &fact.object_text);
                    let exact_scope = !fact.scope.is_empty() && fact.scope.eq_ignore_ascii_case(&self.scope);
                    let status_kind = if fact.status == "conflicted" { "conflicted" } else { "active" };
                    let steps = truth
                        .singleton_active_authority_steps
                        .get(&fact.fact_id)
                        .filter(|steps| !steps.is_empty())
                        .cloned()
                        .unwrap_or_else(|| vec![(fact.valid_from.clone(), fact.valid_from_epoch, fact.authority)]);
                    for (step_index, (step_from, step_from_epoch, step_authority)) in steps.iter().enumerate() {
                        let (step_until, step_until_epoch) = if step_index + 1 < steps.len() {
                            (Some(steps[step_index + 1].0.clone()), Some(steps[step_index + 1].1))
                        } else {
                            (fact.valid_until.clone(), fact.valid_until_epoch)
                        };
                        candidates.push(singleton_interval_candidate(
                            make_entry(
                                fact.status.clone(),
                                step_from.clone(),
                                step_until.clone(),
                                supersedes_fact_id.clone(),
                                Vec::new(),
                            ),
                            step_from.clone(),
                            *step_from_epoch,
                            step_until,
                            step_until_epoch,
                            fact.valid_from_epoch,
                            fact.valid_from_epoch,
                            *step_authority,
                            object_key.clone(),
                            exact_scope,
                            status_kind,
                        ));
                    }
                }
                if !candidates.is_empty() {
                    singleton_slots
                        .entry((fact.project.clone(), fact.subject_entity_id.clone(), fact.predicate.clone()))
                        .or_default()
                        .extend(candidates);
                }
                continue;
            }
            // Zero-length rows are write-time authority/duplicate artifacts
            // that never represented a belief held over any interval — they
            // are not timeline entries.
            if fact.valid_until_epoch == Some(fact.valid_from_epoch) {
                continue;
            }
            let is_episode = fact.fact_semantics == "episode";
            if !window_overlaps(fact.valid_from_epoch, fact.valid_until_epoch, is_episode, self.from_epoch, self.to_epoch) {
                continue;
            }
            let backing_ids = backing_fact_ids(&truth.singleton_coalesced_facts, &fact.fact_id);
            let backing_refs = backing_fact_refs(&backing_ids);
            let backing = truth::complete_openable_backing(
                &self.sql,
                &backing_refs,
                self.as_of_epoch,
                None,
                |rev| self.eligible.contains_key(rev) && self.openable_revisions.contains(rev),
            );
            let citations = citations_from_backing(&backing);
            if citations.is_empty() {
                continue;
            }
            entries.push((
                fact.valid_from_epoch,
                make_entry(
                    fact.status.clone(),
                    fact.valid_from.clone(),
                    fact.valid_until.clone(),
                    fact.supersedes_fact_id.clone(),
                    citations,
                ),
            ));
        }

        for (_slot, candidates) in singleton_slots {
            let finalized: Vec<(i64, Option<i64>, i64, TimelineEntry)> = if self.scope.is_empty() {
                coalesce_direct_step_candidates(candidates)
                    .into_iter()
                    .filter(|candidate| candidate.valid_until_epoch != Some(candidate.valid_from_epoch))
                    .map(|candidate| (candidate.valid_from_epoch, candidate.valid_until_epoch, candidate.reign_start_epoch, candidate.entry))
                    .collect()
            } else {
                merge_scoped_slot_candidates(&candidates, self.as_of_epoch)
            };
            for (start_epoch, end_epoch, reign_start_epoch, mut entry) in finalized {
                if end_epoch == Some(start_epoch) {
                    continue;
                }
                let is_episode = entry.fact_semantics == "episode";
                if !window_overlaps(start_epoch, end_epoch, is_episode, self.from_epoch, self.to_epoch) {
                    continue;
                }
                let backing_ids = backing_fact_ids(&truth.singleton_coalesced_facts, &entry.fact_id);
                let backing_refs = backing_fact_refs(&backing_ids);
                let backing = truth::complete_openable_backing(
                    &self.sql,
                    &backing_refs,
                    self.as_of_epoch,
                    Some((start_epoch, end_epoch)),
                    |rev| self.eligible.contains_key(rev) && self.openable_revisions.contains(rev),
                );
                let backing = if backing.is_empty() && reign_start_epoch < start_epoch {
                    truth::complete_openable_backing(
                        &self.sql,
                        &backing_refs,
                        self.as_of_epoch,
                        Some((reign_start_epoch, end_epoch)),
                        |rev| self.eligible.contains_key(rev) && self.openable_revisions.contains(rev),
                    )
                } else {
                    backing
                };
                let citations = citations_from_backing(&backing);
                if citations.is_empty() {
                    continue;
                }
                entry.citations = citations;
                entries.push((start_epoch, entry));
            }
        }
        entries.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then(a.1.project.cmp(&b.1.project))
                .then(a.1.subject_entity_id.cmp(&b.1.subject_entity_id))
                .then(a.1.scope.cmp(&b.1.scope))
                .then(a.1.predicate.cmp(&b.1.predicate))
                .then(a.1.fact_id.cmp(&b.1.fact_id))
        });
        let total_entries = entries.len();
        let truncated = total_entries > self.limit;
        let entries: Vec<TimelineEntry> = entries.into_iter().take(self.limit).map(|(_, e)| e).collect();
        Ok(MemoryTimelineResponse {
            status: "ok".to_string(),
            subject: self.subject.clone(),
            effective_time: self.as_of.clone(),
            scope: self.scope.clone(),
            total_entries,
            truncated,
            entries,
        })
    }
}

/// Snapshot of every SQL input diff resolution needs: the fact load-out
/// covering BOTH time points (union-eligibility closure), both revision
/// eligibility maps, and the shared truth SQL snapshot. Both resolutions
/// run off-lock in `.resolve()`.
pub struct MemoryDiffSnapshot {
    since: String,
    until: String,
    since_epoch: i64,
    until_epoch: i64,
    scope: String,
    subject: Option<String>,
    predicate: Option<String>,
    limit: usize,
    facts: Vec<FactRow>,
    eligible_since: HashMap<String, crate::store::RevisionMeta>,
    eligible_until: HashMap<String, crate::store::RevisionMeta>,
    superseded_until: HashSet<String>,
    openable_revisions: HashSet<String>,
    sql: truth::TruthSqlSnapshot,
    edge_snapshot: truth::EdgeSnapshot,
    closure_artifacts: truth::ClosureArtifacts,
    scans_after_sql: usize,
    names: HashMap<String, String>,
    subject_entity_ids: HashSet<String>,
}

/// Capture the diff inputs under the store lock. With a `subject` filter
/// the load-out is the subject entities' complete logical slots with edge
/// closure (exactly like timeline); without one it is the full fact table
/// with a complete closure by construction — the same two load shapes
/// `facts/search` and `facts/profile` already use, never a third resolver.
/// Diff verb inputs — same bundling convention as the timeline verb.
pub struct MemoryDiffRequest {
    pub since: String,
    pub until: String,
    pub subject: Option<String>,
    pub predicate: Option<String>,
    pub scope: String,
    pub limit: usize,
}

pub fn memory_diff_snapshot(
    store: &crate::store::Store,
    caller_projects: &[String],
    req: &MemoryDiffRequest,
) -> Result<MemoryDiffSnapshot, StoreError> {
    let since = req.since.as_str();
    let until = req.until.as_str();
    let scope = req.scope.as_str();
    let limit = req.limit;
    if !(1..=200).contains(&limit) {
        return Err(invalid_fact(format!("limit must be within 1..=200, got {limit}")));
    }
    let since_epoch = valid_date_or_err(since, "since")?;
    let until_epoch = valid_date_or_err(until, "until")?;
    if since_epoch > until_epoch {
        return Err(invalid_fact("since must be <= until"));
    }
    let subject = req.subject.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let predicate = req.predicate.as_deref().map(str::trim).filter(|p| !p.is_empty()).map(str::to_string);
    // Both eligibility maps are captured up front: grounding, visibility
    // and the citation-openability invariant are all evaluated against the
    // exact revision state of their own point in time.
    let eligible_since = crate::store::eligible_revisions(store, caller_projects, since, scope)?;
    let (eligible_until, superseded_until) = crate::store::eligible_and_superseded_revisions(store, caller_projects, until, scope)?;
    let entities = super::profile::load_entities(store, caller_projects, &[])?;
    let aliases = super::profile::load_aliases(store, caller_projects, &[])?;
    let subject_entity_ids = match subject.as_deref() {
        Some(s) => resolve_subject_entities(&entities, &aliases, s),
        None => HashSet::new(),
    };
    let edge_snapshot = truth::EdgeSnapshot::load(store)?;
    let (facts, closure_artifacts) = if subject.is_some() {
        if subject_entity_ids.is_empty() {
            (Vec::new(), truth::ClosureArtifacts::complete())
        } else {
            // Union-eligibility closure expansion: the load-out must cover
            // truth inputs of BOTH time points, so expansion sees every
            // edge either one can see. Per-time-point resolution then
            // filters edge validity with its own eligibility map — broader
            // loading is strictly safer, never wider in emission.
            let mut union_eligible = eligible_since.clone();
            for (id, meta) in &eligible_until {
                union_eligible.entry(id.clone()).or_insert_with(|| meta.clone());
            }
            let foreign: Vec<_> = union_eligible
                .iter()
                .filter(|(_, meta)| !caller_projects.contains(&meta.project))
                .map(|(id, _)| id)
                .collect();
            let closure = super::profile::load_subject_slots(store, &subject_entity_ids, predicate.as_deref(), &foreign, &edge_snapshot, &union_eligible, scope)?;
            let artifacts = truth::ClosureArtifacts {
                completeness: closure.completeness,
                unloaded_neighbors: closure.unloaded_neighbors,
                unloaded_causes: closure.unloaded_causes,
                measurements: closure.measurements,
            };
            (closure.facts, artifacts)
        }
    } else {
        (super::query::load_all_facts(store)?, truth::ClosureArtifacts::complete())
    };
    let all_ids: Vec<String> = facts.iter().map(|f| f.fact_id.clone()).collect();
    let sql = truth::TruthSqlSnapshot::load(store, &all_ids)?;
    let scans_after_sql = store.edge_scans.get();
    let mut names_needed: Vec<String> = Vec::new();
    for fact in &facts {
        names_needed.push(fact.subject_entity_id.clone());
        names_needed.extend(fact.object_entity_id.iter().cloned());
    }
    names_needed.sort();
    names_needed.dedup();
    let names = super::query::entity_names(store, &names_needed)?;
    let candidate_revisions: HashSet<String> = sql
        .support_groups
        .values()
        .flatten()
        .map(|(_, _, revision, _)| revision.clone())
        .collect();
    let openable_revisions = crate::store::filter_openable_revisions(store, &candidate_revisions, caller_projects)?;
    Ok(MemoryDiffSnapshot {
        since: since.to_string(),
        until: until.to_string(),
        since_epoch,
        until_epoch,
        scope: scope.to_string(),
        subject,
        predicate,
        limit,
        facts,
        eligible_since,
        eligible_until,
        superseded_until,
        openable_revisions,
        sql,
        edge_snapshot,
        closure_artifacts,
        scans_after_sql,
        names,
        subject_entity_ids,
    })
}

/// The resolved effective belief set at one point in time: fact rows
/// valid-time-contained, grounded with eligible citations, non-retracted
/// and scope-filtered exactly as `resolve_visible_beliefs` computes them,
/// plus the caller's subject/predicate emission filters. Keyed by fact_id.
struct EffectiveAt {
    /// fact_id → (fact index in the resolution vector, status, object key)
    rows: HashMap<String, EffectiveRow>,
}

#[derive(Clone)]
struct EffectiveRow {
    fact_idx: usize,
    object_key: String,
    status: String,
}

fn effective_set_at(
    facts: &[FactRow],
    truth_beliefs: &[truth::EffectiveBelief],
    subject_ids: Option<&HashSet<String>>,
    predicate: Option<&str>,
) -> EffectiveAt {
    let mut rows = HashMap::new();
    for belief in truth_beliefs {
        let fact = &facts[belief.fact_idx];
        if fact.status == "retracted" {
            continue;
        }
        if let Some(ids) = subject_ids {
            if !ids.contains(&fact.subject_entity_id) {
                continue;
            }
        }
        if let Some(p) = predicate {
            if fact.predicate != p {
                continue;
            }
        }
        rows.insert(
            fact.fact_id.clone(),
            EffectiveRow {
                fact_idx: belief.fact_idx,
                object_key: object_identity_key(fact.object_entity_id.as_deref(), &fact.object_text),
                status: fact.status.clone(),
            },
        );
    }
    EffectiveAt { rows }
}

impl MemoryDiffSnapshot {
    /// Off-lock dual resolution: the exact truth pipeline at `since` and at
    /// `until` over the shared pre-acquired snapshot, then deterministic
    /// bucketed diffing. Performs zero store access.
    pub fn resolve(mut self) -> Result<MemoryDiffResponse, StoreError> {
        let empty = MemoryDiffResponse {
            status: "ok".to_string(),
            since: self.since.clone(),
            until: self.until.clone(),
            scope: self.scope.clone(),
            total_changes: 0,
            truncated: false,
            updated: vec![],
            added: vec![],
            removed: vec![],
        };
        if self.facts.is_empty() {
            return Ok(empty);
        }
        // One edge view per time point — validity filtering is a function of
        // that point's revision eligibility. The full-graph view is used for
        // both: edges not incident to loaded facts can never affect them, so
        // this is the same result component narrowing computes, and it stays
        // correct under union-eligibility loading.
        let subject_filter = if self.subject.is_some() { Some(&self.subject_entity_ids) } else { None };

        // Resolution mutates rows in place (statuses, healed object text,
        // reopened intervals) as a function of the as_of and eligibility it
        // is given — so each time point resolves over its OWN pristine copy
        // of the snapshot rows, never over the other resolution's output.
        let mut since_input = self.facts.clone();
        let edge_since = self.edge_snapshot.eligible(&self.eligible_since);
        let truth_since = truth::resolve_truth_from_snapshot_parts(
            &self.sql,
            &mut since_input,
            &self.eligible_since,
            self.since_epoch,
            &self.scope,
            &edge_since,
            &self.closure_artifacts,
            self.scans_after_sql,
        )?;
        let since_facts: Vec<FactRow> = since_input;
        let beliefs_since = truth_since.beliefs.clone();

        let edge_until = self.edge_snapshot.eligible(&self.eligible_until);
        let truth_until = truth::resolve_truth_from_snapshot_parts(
            &self.sql,
            &mut self.facts,
            &self.eligible_until,
            self.until_epoch,
            &self.scope,
            &edge_until,
            &self.closure_artifacts,
            self.scans_after_sql,
        )?;
        let until_facts = &self.facts;
        let until_facts_by_id: HashMap<&str, &FactRow> = until_facts.iter().map(|f| (f.fact_id.as_str(), f)).collect();
        let eff_since = effective_set_at(&since_facts, &beliefs_since, subject_filter, self.predicate.as_deref());
        let eff_until = effective_set_at(until_facts, &truth_until.beliefs, subject_filter, self.predicate.as_deref());

        // Single-cardinality slot pairing. The lane key is exactly the
        // `read_scope_lane` identity facts/search and aggregations use, so
        // PROD/prod stay distinct on unscoped reads and scoped reads compare
        // inside their own lane.
        let lane = |fact: &FactRow| {
            (
                fact.project.clone(),
                fact.subject_entity_id.clone(),
                super::aggregate::read_scope_lane(&self.scope, &fact.scope).to_string(),
                fact.predicate.clone(),
            )
        };
        let mut slots_since: HashMap<_, Vec<String>> = HashMap::new();
        let mut slots_until: HashMap<_, Vec<String>> = HashMap::new();
        for (fid, row) in &eff_since.rows {
            let fact = &since_facts[row.fact_idx];
            if fact.slot_cardinality == "single" {
                slots_since.entry(lane(fact)).or_default().push(fid.clone());
            }
        }
        for (fid, row) in &eff_until.rows {
            let fact = &until_facts[row.fact_idx];
            if fact.slot_cardinality == "single" {
                slots_until.entry(lane(fact)).or_default().push(fid.clone());
            }
        }

        let make_diff_fact = |fact: &FactRow, removal_reason: Option<String>, horizon_epoch: i64, require_since_eligible: bool, coalesced: &HashMap<String, Vec<String>>| -> DiffFact {
            let interval = (fact.slot_cardinality == "single")
                .then_some((fact.valid_from_epoch, fact.valid_until_epoch));
            let backing_ids = backing_fact_ids(coalesced, &fact.fact_id);
            let backing_refs = backing_fact_refs(&backing_ids);
            let openable_backing = truth::complete_openable_backing(
                &self.sql,
                &backing_refs,
                horizon_epoch,
                interval,
                |rev| {
                    (!require_since_eligible || self.eligible_since.contains_key(rev))
                        && self.eligible_until.contains_key(rev)
                        && self.openable_revisions.contains(rev)
                },
            );
            let citations = citations_from_backing(&openable_backing);
            DiffFact {
                fact_id: fact.fact_id.clone(),
                project: fact.project.clone(),
                subject_entity_id: fact.subject_entity_id.clone(),
                subject: self.names.get(&fact.subject_entity_id).cloned().unwrap_or_default(),
                predicate: fact.predicate.clone(),
                object: fact.object_text.clone(),
                fact_semantics: fact.fact_semantics.clone(),
                slot_cardinality: fact.slot_cardinality.clone(),
                status: fact.status.clone(),
                valid_from: fact.valid_from.clone(),
                valid_until: fact.valid_until.clone(),
                scope: fact.scope.clone(),
                evidence_withdrawn: citations.is_empty(),
                citations,
                removal_reason,
            }
        };

        let mut updated: Vec<DiffTransition> = Vec::new();
        let mut compared_singleton_slots: HashSet<(String, String, String, String)> = HashSet::new();
        for (slot, since_ids) in &slots_since {
            let Some(until_ids) = slots_until.get(slot) else { continue };
            let set_since: HashSet<(String, String)> = since_ids
                .iter()
                .map(|fid| {
                    let row = &eff_since.rows[fid];
                    (row.object_key.clone(), row.status.clone())
                })
                .collect();
            let set_until: HashSet<(String, String)> = until_ids
                .iter()
                .map(|fid| {
                    let row = &eff_until.rows[fid];
                    (row.object_key.clone(), row.status.clone())
                })
                .collect();
            compared_singleton_slots.insert(slot.clone());
            if set_since == set_until {
                continue;
            }
            let mut before: Vec<DiffFact> = since_ids
                .iter()
                .map(|fid| {
                    let row = &eff_since.rows[fid];
                    let fact = &since_facts[row.fact_idx];
                    make_diff_fact(fact, None, self.since_epoch, true, &truth_since.singleton_coalesced_facts)
                })
                .collect();
            before.sort_by(|a, b| a.fact_id.cmp(&b.fact_id));
            let mut after: Vec<DiffFact> = until_ids
                .iter()
                .map(|fid| {
                    let row = &eff_until.rows[fid];
                    let fact = &until_facts[row.fact_idx];
                    make_diff_fact(fact, None, self.until_epoch, false, &truth_until.singleton_coalesced_facts)
                })
                .collect();
            after.sort_by(|a, b| a.fact_id.cmp(&b.fact_id));
            let first = &since_facts[eff_since.rows[&since_ids[0]].fact_idx];
            updated.push(DiffTransition {
                project: slot.0.clone(),
                subject_entity_id: slot.1.clone(),
                subject: self.names.get(&slot.1).cloned().unwrap_or_else(|| first.subject_entity_id.clone()),
                predicate: slot.3.clone(),
                scope: slot.2.clone(),
                before,
                after,
            });
        }

        // Multi-cardinality in-place transitions: the same durable row can
        // change effective truth across the window without any slot
        // succession — a premise supersession degrading it to
        // stale_dependency, a correction lifting, a conflict opening or
        // resolving underneath it. Presence in both effective sets with a
        // changed (object identity, status) pair is a genuine before→after
        // transition of exactly that row.
        let mut multi_updated: Vec<DiffTransition> = Vec::new();
        for (fid, before_row) in &eff_since.rows {
            let before_fact = &since_facts[before_row.fact_idx];
            if before_fact.slot_cardinality != "multi" {
                continue;
            }
            let Some(after_row) = eff_until.rows.get(fid) else { continue };
            if before_row.object_key == after_row.object_key && before_row.status == after_row.status {
                continue;
            }
            let after_fact = &until_facts[after_row.fact_idx];
            multi_updated.push(DiffTransition {
                project: before_fact.project.clone(),
                subject_entity_id: before_fact.subject_entity_id.clone(),
                subject: self.names.get(&before_fact.subject_entity_id).cloned().unwrap_or_else(|| before_fact.subject_entity_id.clone()),
                predicate: before_fact.predicate.clone(),
                scope: super::aggregate::read_scope_lane(&self.scope, &before_fact.scope).to_string(),
                before: vec![make_diff_fact(before_fact, None, self.since_epoch, true, &truth_since.singleton_coalesced_facts)],
                after: vec![make_diff_fact(after_fact, None, self.until_epoch, false, &truth_until.singleton_coalesced_facts)],
            });
        }
        updated.extend(multi_updated);

        // Added/removed by fact-id presence, excluding rows already captured
        // inside single-slot transitions. Multi rows in an in-place
        // transition are present in both sets, so they are excluded here by
        // construction.
        let in_transition = |fact: &FactRow| {
            fact.slot_cardinality == "single" && compared_singleton_slots.contains(&lane(fact))
        };
        let mut added: Vec<DiffFact> = Vec::new();
        for (fid, row) in &eff_until.rows {
            if eff_since.rows.contains_key(fid) {
                continue;
            }
            let fact = &until_facts[row.fact_idx];
            if in_transition(fact) {
                continue;
            }
            added.push(make_diff_fact(fact, None, self.until_epoch, false, &truth_until.singleton_coalesced_facts));
        }
        let mut removed: Vec<DiffFact> = Vec::new();
        for (fid, row) in &eff_since.rows {
            if eff_until.rows.contains_key(fid) {
                continue;
            }
            let fact = &since_facts[row.fact_idx];
            if in_transition(fact) {
                continue;
            }
            // Removal classification in the spec's priority order: evidence
            // revocation/deletion first (the row carries zero until-eligible
            // backing), then retraction, then supersession, with natural
            // valid-time expiry as the fallback.
            let until_backing_ids = backing_fact_ids(&truth_until.singleton_coalesced_facts, &fact.fact_id);
            let until_backing_refs = backing_fact_refs(&until_backing_ids);
            let until_backing_empty = truth::complete_openable_backing(
                &self.sql,
                &until_backing_refs,
                self.until_epoch,
                None,
                |rev| self.eligible_until.contains_key(rev) && self.openable_revisions.contains(rev),
            )
            .is_empty();
            let until_status = until_facts_by_id
                .get(fact.fact_id.as_str())
                .map(|f| f.status.as_str())
                .unwrap_or("");
            // Retraction precedes evidence-revocation in classification:
            // the owner's withdrawal is the operative cause even when it
            // also zeroes the row's until-eligible backing — otherwise every
            // retraction would masquerade as "revoked_or_deleted".
            let reason = if truth_until.readout.retractions.contains(&fact.fact_id) || until_status == "retracted" {
                "retracted"
            } else if until_backing_empty {
                // Classify loss per previously complete `since` support group:
                // only the spans that actually disappeared between `since` and
                // `until` explain why that group broke. A surviving sibling
                // span with no expiry must never mask the expired span that
                // broke the conjunction as "revoked_or_deleted".
                let naturally_expired = |rev: &str| {
                    self.eligible_since
                        .get(rev)
                        .and_then(|m| m.effective_until.as_deref())
                        .is_some_and(|u| u <= self.until.as_str())
                };
                let mut group_causes: Vec<&str> = Vec::new();
                let since_group_ids = backing_fact_ids(&truth_since.singleton_coalesced_facts, &fact.fact_id);
                let since_group_refs = backing_fact_refs(&since_group_ids);
                for group_revs in truth::complete_support_groups(
                    &self.sql,
                    &since_group_refs,
                    self.since_epoch,
                    |rev| self.eligible_since.contains_key(rev),
                ) {
                    let lost: Vec<String> = group_revs
                        .into_iter()
                        .filter(|rev| !self.eligible_until.contains_key(rev.as_str()) || !self.openable_revisions.contains(rev.as_str()))
                        .collect();
                    if lost.is_empty() {
                        continue;
                    }
                    let cause = if lost.iter().all(|rev| naturally_expired(rev.as_str())) {
                        "expired"
                    } else if lost.iter().all(|rev| naturally_expired(rev.as_str()) || self.superseded_until.contains(rev.as_str())) {
                        "superseded"
                    } else {
                        "revoked_or_deleted"
                    };
                    group_causes.push(cause);
                }
                if !group_causes.is_empty() && group_causes.iter().all(|c| *c == "expired") {
                    "expired"
                } else if !group_causes.is_empty() && group_causes.iter().all(|c| matches!(*c, "expired" | "superseded")) {
                    "superseded"
                } else {
                    "revoked_or_deleted"
                }
            } else if until_status == "superseded" {
                "superseded"
            } else {
                "expired"
            };
            removed.push(make_diff_fact(fact, Some(reason.to_string()), self.since_epoch, true, &truth_since.singleton_coalesced_facts));
        }

        let sort_key = |a: &DiffFact, b: &DiffFact| {
            (&a.project, &a.subject, &a.predicate, &a.scope, &a.valid_from, &a.fact_id)
                .cmp(&(&b.project, &b.subject, &b.predicate, &b.scope, &b.valid_from, &b.fact_id))
        };
        added.sort_by(sort_key);
        removed.sort_by(sort_key);
        updated.sort_by(|a, b| {
            (&a.project, &a.subject, &a.predicate, &a.scope, a.before.first().map(|f| f.fact_id.as_str()).unwrap_or(""))
                .cmp(&(&b.project, &b.subject, &b.predicate, &b.scope, b.before.first().map(|f| f.fact_id.as_str()).unwrap_or("")))
        });

        let total_changes = updated.len() + added.len() + removed.len();
        // The limit caps total emitted items across buckets in the fixed
        // deterministic order updated → added → removed.
        let mut remaining = self.limit;
        let take_updated = updated.len().min(remaining);
        updated.truncate(take_updated);
        remaining -= take_updated;
        let take_added = added.len().min(remaining);
        added.truncate(take_added);
        remaining -= take_added;
        let take_removed = removed.len().min(remaining);
        removed.truncate(take_removed);
        let truncated = total_changes > self.limit;

        Ok(MemoryDiffResponse {
            status: "ok".to_string(),
            since: self.since.clone(),
            until: self.until.clone(),
            scope: self.scope.clone(),
            total_changes,
            truncated,
            updated,
            added,
            removed,
        })
    }
}
