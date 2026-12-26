//! Deterministic citation-grounded entity profiles. Profiles aggregate only
//! facts whose Tier-1 support is visible to the caller at the requested
//! effective time; they copy no passage text and make no model-provider calls.
//!
//! Belief resolution is shared with fact search through
//! `resolve_visible_beliefs`: profiles load COMPLETE logical slots across all
//! scopes before dominance, so a scoped correction can never be invisible to
//! the profile while suppressing the same base belief in search.

use super::query::{entity_names, phrase_tokens};
use super::truth::temporally_visible;
use super::{object_identity_key, unix_seconds_from_iso, FactRow};
use crate::store::{Store, StoreError};
use std::collections::{HashMap, HashSet};

type ScoredProfileFact = (f64, FactRow, Vec<String>, String, usize);
/// (fact with caller-visible tags, citations, asserted_at, visible semantic
/// text when it differs from the stored embedding's durable tag union)
type DedupedProfileFact = (FactRow, Vec<String>, String, Option<String>);
/// Tuple returned by [`ProfileSnapshot::resolve_rows`]: visible entities,
/// entity-linked fact ids, display names, and the truth-resolved fact rows
/// shared verbatim by the legacy and packed presentation paths.
type ResolvedProfileRows = (Vec<EntityRow>, HashMap<String, Vec<String>>, HashMap<String, String>, Vec<DedupedProfileFact>);
type CategoryFacts = HashMap<&'static str, Vec<ScoredProfileFact>>;

/// SQLite's bound-parameter limit is 999 in modern builds; chunk well below
/// it so large entity sets never hit the ceiling regardless of build flags.
const SQL_PARAM_CHUNK: usize = 400;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct EntityProfileItem {
    #[serde(default)]
    pub fact_id: String,
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub valid_from: String,
    #[serde(default)]
    pub asserted_at: String,
    #[serde(default)]
    pub relevance_rank: usize,
    #[serde(default)]
    pub tags: Vec<String>,
    pub citations: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct EntityProfileCategory {
    pub name: String,
    pub items: Vec<EntityProfileItem>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct EntityProfile {
    pub entity: String,
    pub entity_id: String,
    pub categories: Vec<EntityProfileCategory>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct EntityProfileResponse {
    /// ok | insufficient_context
    pub status: String,
    pub query: String,
    pub entity_profiles: Vec<EntityProfile>,
    pub effective_time: String,
    /// Present exactly when the caller requested packing/gating options;
    /// omitted entirely on the wire for legacy unpacked callers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packing: Option<super::pack::ProfilePackingSummary>,
}

fn invalid_profile(detail: String) -> StoreError {
    StoreError::InvalidFact { detail }
}

fn norm_words(text: &str) -> HashSet<String> {
    super::query::content_terms(text).into_iter().collect()
}

fn negative_predicate_polarity(predicate: &str) -> bool {
    let pred = predicate.to_ascii_lowercase();
    ["not_", "has_not", "never_", "dislike", "hate", "stopped_", "avoid"]
        .iter()
        .any(|cue| pred.contains(cue))
}

fn category_for(fact: &FactRow) -> &'static str {
    let tags: HashSet<&str> = fact.tags.iter().map(String::as_str).collect();
    let pred = fact.predicate.as_str();
    let words = norm_words(&format!("{} {}", pred.replace('_', " "), fact.object_text.to_ascii_lowercase()));
    let has = |xs: &[&str]| xs.iter().any(|x| tags.contains(x));
    // Word-boundary token checks replace the old substring heuristics: "ate"
    // as a substring matches "created"/"plated", corrupting categories with
    // false food/health attributions.
    let word = |w: &str| words.contains(w);
    if has(&["travel", "residence"]) || matches!(pred, "visited" | "visited_place" | "lives_in" | "lived_in" | "moved_to" | "traveled_to") {
        "places_travel"
    } else if has(&["exercise", "hobbies", "art", "music"]) || matches!(pred, "did_activity" | "plays" | "created" | "ran" | "performed") {
        "activities_hobbies"
    } else if has(&["events"]) || pred.contains("attend") || pred.contains("event") {
        "events"
    } else if has(&["work", "career", "tools"]) || matches!(pred, "works_at" | "worked_at" | "uses_tool" | "job_title" | "role" | "current_employer" | "current_role" | "current_job_title" | "primary_role") || word("project") {
        "work_projects"
    } else if has(&["preferences", "beliefs"]) || pred.starts_with("prefer") || pred == "likes" {
        "preferences_tools"
    } else if has(&["purchases"]) || matches!(pred, "bought_item" | "bought" | "purchased" | "gifted" | "made_item") || word("bought") {
        "items_purchases"
    } else if has(&["family", "friends", "pets"]) || word("family") || word("friend") {
        "people_family"
    } else if has(&["health", "food"]) || word("ate") || word("doctor") || word("health") {
        "health_food"
    } else if has(&["plans"]) || pred.starts_with("plan") || word("goal") {
        "plans_goals"
    } else {
        "other"
    }
}

/// Chunked fact loading by entity reference. Every IN list stays below the
/// Chunked fact loading by entity reference, closed over dependency edges:
/// edge-connected premises can live in any slot of any entity, and dependency
/// truth must be identical between search and profiles. The indexed boundary
/// is preserved — rows in slots unreachable from the matched entities or
/// their edge neighborhood are never scanned, so corrupted or foreign-private
/// rows cannot fail or oracle the read. Expansion is monotone over a finite
/// graph, so the fixpoint terminates.
type Slot = (String, String, String);

pub(crate) fn load_slots(
    store: &Store,
    ids: &HashSet<String>,
    foreign: &[&String],
    edge_snapshot: &super::truth::EdgeSnapshot,
    eligible: &HashMap<String, crate::store::RevisionMeta>,
    scope: &str,
) -> Result<super::truth::ClosureResult, StoreError> {
    let mut slots = HashSet::<Slot>::new();
    let mut collect = |sql: String, args: &[&String]| -> Result<(), StoreError> {
        let mut stmt = store.conn.prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(args))?;
        while let Some(row) = rows.next()? {
            slots.insert((row.get(0)?, row.get(1)?, row.get(2)?));
        }
        Ok(())
    };
    for chunk in ids.iter().collect::<Vec<_>>().chunks(SQL_PARAM_CHUNK / 2) {
        let marks = vec!["?"; chunk.len()].join(",");
        collect(format!("SELECT DISTINCT project, subject_entity_id, predicate FROM facts
            WHERE subject_entity_id IN ({marks}) OR object_entity_id IN ({marks})"), &[chunk, chunk].concat())?;
    }
    for chunk in foreign.chunks(SQL_PARAM_CHUNK) {
        let marks = vec!["?"; chunk.len()].join(",");
        collect(format!("SELECT DISTINCT f.project, f.subject_entity_id, f.predicate
            FROM passages p JOIN fact_supports fs ON fs.passage_id = p.id
            JOIN facts f ON f.fact_id = fs.fact_id WHERE p.revision IN ({marks})"), chunk)?;
    }
    // Truth-affecting edge closure, shared with explain: depends_on outgoing,
    // corrects/contradicts bidirectional, never informational related_to.
    // Depth and breadth are bounded fail-closed.
    super::truth::expand_slots_with_edge_closure(store, slots, edge_snapshot, eligible, scope)
}

/// Subject-only, optionally predicate-bounded slot seeding for the memory
/// verbs (M4-D): timeline and diff read ONE entity's own history — at most
/// one predicate lane of it — so their seed covers exactly
/// `subject_entity_id IN (...)` (plus `AND predicate = ?` when bounded),
/// never the object-side rows entity-profile completion needs and never
/// unrelated predicates. The foreign-revision seed and the truth-affecting
/// edge closure stay identical to `load_slots`: corrections, premises and
/// contradiction endpoints load through the closure whatever predicate or
/// entity they belong to.
pub(crate) fn load_subject_slots(
    store: &Store,
    ids: &HashSet<String>,
    predicate: Option<&str>,
    foreign: &[&String],
    edge_snapshot: &super::truth::EdgeSnapshot,
    eligible: &HashMap<String, crate::store::RevisionMeta>,
    scope: &str,
) -> Result<super::truth::ClosureResult, StoreError> {
    let mut slots = HashSet::<Slot>::new();
    for chunk in ids.iter().collect::<Vec<_>>().chunks(SQL_PARAM_CHUNK / 2) {
        let marks = vec!["?"; chunk.len()].join(",");
        let mut args: Vec<String> = chunk.iter().map(|s| (*s).clone()).collect();
        let sql = match predicate {
            Some(p) => {
                args.push(p.to_string());
                format!("SELECT DISTINCT project, subject_entity_id, predicate FROM facts
                    WHERE subject_entity_id IN ({marks}) AND predicate = ?")
            }
            None => format!("SELECT DISTINCT project, subject_entity_id, predicate FROM facts
                WHERE subject_entity_id IN ({marks})"),
        };
        let mut stmt = store.conn.prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(&args))?;
        while let Some(row) = rows.next()? {
            slots.insert((row.get(0)?, row.get(1)?, row.get(2)?));
        }
    }
    for chunk in foreign.chunks(SQL_PARAM_CHUNK) {
        let marks = vec!["?"; chunk.len()].join(",");
        let mut stmt = store.conn.prepare(&format!("SELECT DISTINCT f.project, f.subject_entity_id, f.predicate
            FROM passages p JOIN fact_supports fs ON fs.passage_id = p.id
            JOIN facts f ON f.fact_id = fs.fact_id WHERE p.revision IN ({marks})"))?;
        let mut rows = stmt.query(rusqlite::params_from_iter(chunk))?;
        while let Some(row) = rows.next()? {
            slots.insert((row.get(0)?, row.get(1)?, row.get(2)?));
        }
    }
    super::truth::expand_slots_with_edge_closure(store, slots, edge_snapshot, eligible, scope)
}

#[derive(Clone)]
pub(crate) struct EntityRow {
    pub(crate) id: String,
    pub(crate) project: String,
    pub(crate) name: String,
    pub(crate) kind: String,
}

// Discover only keys first: a correction may change the object, so resolving
// just the matching rows would resurrect the value it replaced.
fn visibility_sql(caller_projects: &[String], extra_entity_ids: &[String], project_column: &str) -> Option<(String, Vec<String>)> {
    let mut clauses = Vec::new();
    let mut params = Vec::new();
    if !caller_projects.is_empty() {
        let marks = caller_projects.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        clauses.push(format!("{project_column} IN ({marks})"));
        params.extend(caller_projects.iter().cloned());
    }
    if !extra_entity_ids.is_empty() {
        let marks = extra_entity_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        clauses.push(format!("entity_id IN ({marks})"));
        params.extend(extra_entity_ids.iter().cloned());
    }
    if clauses.is_empty() {
        return None;
    }
    Some((clauses.join(" OR "), params))
}

/// Load caller-home entities plus exactly those foreign entities already
/// referenced by visibly grounded facts. The extra-ID union is derived only
/// after support visibility, so this never probes for unshared foreign entity
/// existence. IN lists are chunked against the SQLite bound-parameter limit.
pub(crate) fn load_entities(store: &Store, caller_projects: &[String], extra_entity_ids: &[String]) -> Result<Vec<EntityRow>, StoreError> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    // Chunk the extra-id list; caller projects are few in practice but are
    // chunked uniformly by the same wrapper.
    let mut chunks: Vec<Vec<String>> = vec![Vec::new()];
    for id in extra_entity_ids {
        if chunks.last().map(|c| c.len()).unwrap_or(0) >= SQL_PARAM_CHUNK / 2 {
            chunks.push(Vec::new());
        }
        chunks.last_mut().expect("non-empty chunks").push(id.clone());
    }
    for extra_chunk in chunks {
        let Some((visibility, params)) = visibility_sql(caller_projects, &extra_chunk, "project") else {
            continue;
        };
        let sql = format!("SELECT entity_id, project, canonical_name, entity_kind FROM entities WHERE {visibility} ORDER BY canonical_name");
        let mut stmt = store.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| {
            Ok(EntityRow {
                id: row.get(0)?,
                project: row.get(1)?,
                name: row.get(2)?,
                kind: row.get(3)?,
            })
        })?;
        for row in rows {
            let row = row?;
            if seen.insert(row.id.clone()) {
                out.push(row);
            }
        }
    }
    Ok(out)
}

pub(crate) fn load_aliases(store: &Store, caller_projects: &[String], extra_entity_ids: &[String]) -> Result<Vec<(String, String)>, StoreError> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut chunks: Vec<Vec<String>> = vec![Vec::new()];
    for id in extra_entity_ids {
        if chunks.last().map(|c| c.len()).unwrap_or(0) >= SQL_PARAM_CHUNK / 2 {
            chunks.push(Vec::new());
        }
        chunks.last_mut().expect("non-empty chunks").push(id.clone());
    }
    for extra_chunk in chunks {
        let Some((visibility, params)) = visibility_sql(caller_projects, &extra_chunk, "project") else {
            continue;
        };
        let sql = format!("SELECT entity_id, alias_norm FROM entity_aliases WHERE {visibility}");
        let mut stmt = store.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let row = row?;
            if seen.insert(row.clone()) {
                out.push(row);
            }
        }
    }
    Ok(out)
}

// Index only original matches. A linked child never becomes another root.
fn linked_entities(primary: &HashSet<String>, entities: &[EntityRow]) -> HashMap<String, Vec<String>> {
    let names: Vec<_> = entities.iter().map(|e| e.name.to_ascii_lowercase()).collect();
    let roots: HashMap<_, _> = entities.iter().zip(&names).filter(|(e, _)| primary.contains(&e.id))
        .map(|(e, name)| ((e.project.as_str(), name.as_str()), &e.id)).collect();
    let mut linked = HashMap::<String, Vec<String>>::new();
    for (e, name) in entities.iter().zip(&names) {
        let mut parents = HashSet::new();
        let mut link = |base: &str| {
            if let Some(&id) = roots.get(&(e.project.as_str(), base)) {
                if id != &e.id && parents.insert(id) {
                    linked.entry(id.clone()).or_default().push(e.id.clone());
                }
            }
        };
        for delim in ["'s ", "s' ", " and "] {
            for (i, _) in name.match_indices(delim) {
                link(&name[..i]);
                if delim == " and " { link(&name[i + delim.len()..]); }
            }
        }
    }
    linked
}

fn match_query_entities(
    query_tokens: &[String],
    entities: &[EntityRow],
    aliases: &[(String, String)],
) -> HashSet<String> {
    let mut ids = HashSet::new();
    for e in entities {
        if super::query::phrase_contained(query_tokens, &phrase_tokens(&e.name)) {
            ids.insert(e.id.clone());
        }
    }
    for (id, alias) in aliases {
        if super::query::phrase_contained(query_tokens, &phrase_tokens(alias)) {
            ids.insert(id.clone());
        }
    }
    let explicit_person = entities.iter().any(|e| ids.contains(&e.id) && e.kind == "person");
    let first_person = query_tokens.iter().any(|t| matches!(t.as_str(), "i" | "my" | "me" | "mine" | "we" | "our"));
    if first_person && !explicit_person {
        for e in entities {
            if e.name.eq_ignore_ascii_case("user") {
                ids.insert(e.id.clone());
            }
        }
    }
    ids
}

fn insufficient(query: &str, as_of: &str) -> EntityProfileResponse {
    EntityProfileResponse {
        status: "insufficient_context".to_string(),
        query: query.to_string(),
        entity_profiles: Vec::new(),
        effective_time: as_of.to_string(),
        packing: None,
    }
}

/// Build deterministic entity profiles under exactly the same support-derived
/// fail-closed visibility contract as fact search. `max_facts_per_entity` is a
/// hard output bound after citation-preserving near-duplicate merging.
pub fn build_entity_profiles(
    store: &Store,
    caller_projects: &[String],
    query: &str,
    as_of: &str,
    scope: &str,
    include_archived: bool,
    max_facts_per_entity: usize,
) -> Result<EntityProfileResponse, StoreError> {
    Ok(profile_snapshot(store, caller_projects, query, as_of, scope, include_archived)?.rank(max_facts_per_entity))
}

pub struct ProfileSnapshot {
    query: String,
    as_of: String,
    as_of_epoch: i64,
    scope: String,
    include_archived: bool,
    caller_projects: Vec<String>,
    facts: Vec<FactRow>,
    eligible: HashMap<String, crate::store::RevisionMeta>,
    sql: super::truth::TruthSqlSnapshot,
    edge_snapshot: super::truth::EdgeSnapshot,
    component_edges: Vec<usize>,
    closure_artifacts: super::truth::ClosureArtifacts,
    scans_after_sql: usize,
    query_tokens: Vec<String>,
    caller_entities: Vec<EntityRow>,
    caller_aliases: Vec<(String, String)>,
    /// Superset foreign rows keyed by entity id: every foreign entity
    /// referenced by any closure fact (visible or not). The off-lock half
    /// filters these to EXACTLY the visible-referenced set the historical
    /// two-stage load produced — content identical, zero SQL.
    foreign_entities: HashMap<String, EntityRow>,
    foreign_aliases: Vec<(String, String)>,
    names: HashMap<String, String>,
    fact_dense_allowed: bool,
}

/// Capture all store-dependent visibility decisions under one read lock.
pub fn profile_snapshot(
    store: &Store, caller_projects: &[String], query: &str, as_of: &str, scope: &str, include_archived: bool,
) -> Result<ProfileSnapshot, StoreError> {
    if !crate::types::valid_calendar_date(as_of) {
        return Err(invalid_profile(format!("as_of must be YYYY-MM-DD, got {as_of:?}")));
    }
    if query.trim().is_empty() {
        return Err(invalid_profile("query must be non-empty".to_string()));
    }
    let as_of_epoch = unix_seconds_from_iso(as_of)
        .ok_or_else(|| invalid_profile(format!("as_of must be valid ISO chronology, got {as_of:?}")))?;
    let eligible = crate::store::eligible_revisions(store, caller_projects, as_of, scope)?;
    let query_tokens = phrase_tokens(query);

    let foreign: Vec<_> = eligible.iter().filter(|(_, meta)| !caller_projects.contains(&meta.project))
        .map(|(id, _)| id).collect();
    let entities = load_entities(store, caller_projects, &[])?;
    let aliases = load_aliases(store, caller_projects, &[])?;
    let primary = match_query_entities(&query_tokens, &entities, &aliases);
    let linked = linked_entities(&primary, &entities);
    let mut ids = primary.clone();
    ids.extend(linked.values().flatten().cloned());
    let edge_snapshot = super::truth::EdgeSnapshot::load(store)?;
    let closure = load_slots(store, &ids, &foreign, &edge_snapshot, &eligible, scope)?;
    let closure_artifacts = super::truth::ClosureArtifacts {
        completeness: closure.completeness,
        unloaded_neighbors: closure.unloaded_neighbors,
        unloaded_causes: closure.unloaded_causes,
        measurements: closure.measurements,
    };
    let component_edges = closure.component_edges;
    let facts = closure.facts;
    // All SQL inputs captured here under the caller's lock: the truth
    // snapshot, the foreign entity/alias superset and the entity-name
    // superset. Resolution and every downstream visibility decision run
    // off-lock inside `rank` over exactly this captured state.
    let all_ids: Vec<String> = facts.iter().map(|f| f.fact_id.clone()).collect();
    let sql = super::truth::TruthSqlSnapshot::load(store, &all_ids)?;
    let scans_after_sql = store.edge_scans.get();

    // Foreign entity superset keyed by id: every foreign-project entity
    // referenced by any closure fact. The off-lock rematch filters this to
    // exactly the visible-referenced ids the historical second-stage load
    // produced, so the entity pool content is bit-identical.
    let mut foreign_ref_ids: Vec<String> = Vec::new();
    for fact in &facts {
        if !caller_projects.contains(&fact.project) {
            foreign_ref_ids.push(fact.subject_entity_id.clone());
            foreign_ref_ids.extend(fact.object_entity_id.iter().cloned());
        }
    }
    foreign_ref_ids.sort();
    foreign_ref_ids.dedup();
    let foreign_entity_rows = load_entities(store, &[], &foreign_ref_ids)?;
    let foreign_aliases_rows = load_aliases(store, &[], &foreign_ref_ids)?;
    let foreign_entities: HashMap<String, EntityRow> = foreign_entity_rows.into_iter().map(|e| (e.id.clone(), e)).collect();

    // Name superset: every subject/object entity referenced by any closure
    // fact — the row filter downstream only ever narrows this set.
    let mut names_needed: Vec<String> = Vec::new();
    for fact in &facts {
        names_needed.push(fact.subject_entity_id.clone());
        names_needed.extend(fact.object_entity_id.iter().cloned());
    }
    names_needed.sort();
    names_needed.dedup();
    let names = entity_names(store, &names_needed)?;
    let fact_dense_allowed = store.fact_embedding_space_matches_active();

    Ok(ProfileSnapshot {
        query: query.into(),
        as_of: as_of.into(),
        as_of_epoch,
        scope: scope.into(),
        include_archived,
        caller_projects: caller_projects.to_vec(),
        facts,
        eligible,
        sql,
        edge_snapshot,
        component_edges,
        closure_artifacts,
        scans_after_sql,
        query_tokens,
        caller_entities: entities,
        caller_aliases: aliases,
        foreign_entities,
        foreign_aliases: foreign_aliases_rows,
        names,
        fact_dense_allowed,
    })
}

impl ProfileSnapshot {
    /// Legacy unpacked ranking: byte-identical to the historical response,
    /// `packing` omitted. Delegates to `rank_packed` with default (inactive)
    /// options — one resolution path, two presentations.
    pub fn rank(self, max_facts_per_entity: usize) -> EntityProfileResponse {
        self.rank_packed(max_facts_per_entity, &super::pack::ProfilePackOptions::default())
    }

    /// Ranking entrypoint with packing/gating options. Inactive options take
    /// the exact legacy assembly path with `packing: None`; active options
    /// run the deterministic 3-stage packer in `facts::pack`.
    pub fn rank_packed(self, max_facts_per_entity: usize, options: &super::pack::ProfilePackOptions) -> EntityProfileResponse {
        if let Some(decision) = super::pack::presql_gate_decision(&self.query, options) {
            return super::pack::gated_pack_response(&self.query, &self.as_of, decision, options.token_budget);
        }
        let query = self.query.clone();
        let as_of = self.as_of.clone();
        let fact_dense_allowed = self.fact_dense_allowed;
        let Some((entities, linked, names, rows)) = self.resolve_rows() else {
            return insufficient(&query, &as_of);
        };
        if !options.is_active() {
            return rank_profiles_assembled(&query, &as_of, entities, linked, names, rows, max_facts_per_entity, fact_dense_allowed);
        }
        rank_profiles_packed(&query, &as_of, entities, linked, names, rows, max_facts_per_entity, options, fact_dense_allowed)
    }

    /// Off-lock truth resolution over the pre-acquired SQL snapshot, then the
    /// exact visibility/matching sequence the constructor historically ran
    /// under the lock. Shared verbatim by the legacy and packed presentations.
    fn resolve_rows(mut self) -> Option<ResolvedProfileRows> {
        let component_eligible = super::truth::EligibleEdgeSnapshot::from_component(
            &self.edge_snapshot.graph,
            &self.component_edges,
            self.edge_snapshot.scans_before(),
        );
        let truth = match super::truth::resolve_truth_from_snapshot_parts(
            &self.sql, &mut self.facts, &self.eligible, self.as_of_epoch, &self.scope,
            &component_eligible, &self.closure_artifacts, self.scans_after_sql,
        ) {
            Ok(truth) => truth,
            Err(_) => return None,
        };
        let assertion_readout = truth.readout;
        let resolved = truth.beliefs;
        let as_of_epoch = self.as_of_epoch;
        let include_archived = self.include_archived;
        let facts = std::mem::take(&mut self.facts);
        let mut visible = HashMap::new();
        let mut referenced = HashSet::new();
        for row in resolved {
            let fact = &facts[row.fact_idx];
            let dependency_inspectable = include_archived && matches!(fact.status.as_str(), "needs_recheck" | "stale_dependency");
            if !(fact.status == "active" || dependency_inspectable || (fact.status == "superseded" && fact.valid_until_epoch.is_some_and(|u| as_of_epoch < u)))
                || !temporally_visible(fact, as_of_epoch, include_archived) { continue; }
            if !self.caller_projects.contains(&fact.project) {
                referenced.insert(fact.subject_entity_id.clone());
                referenced.extend(fact.object_entity_id.iter().cloned());
            }
            visible.insert(fact.fact_id.clone(), (row.tags, row.citations, row.asserted_at));
        }
        // Replay the exact two-stage entity matching: the initial caller-only
        // match, then — only when visible foreign references exist — the
        // extension with EXACTLY the visible-referenced foreign rows, drawn
        // from the keyed superset preload (content-identical to the
        // historical second-stage SQL load).
        let mut entities = self.caller_entities.clone();
        let mut aliases = self.caller_aliases.clone();
        let mut primary = match_query_entities(&self.query_tokens, &entities, &aliases);
        let mut linked = linked_entities(&primary, &entities);
        let mut ids = primary.clone();
        ids.extend(linked.values().flatten().cloned());
        if !referenced.is_empty() {
            let extra: Vec<EntityRow> = referenced.iter().filter_map(|id| self.foreign_entities.get(id).cloned()).collect();
            let extra_aliases: Vec<(String, String)> = self
                .foreign_aliases
                .iter()
                .filter(|(id, _)| referenced.contains(id))
                .cloned()
                .collect();
            entities.extend(extra);
            aliases.extend(extra_aliases);
            primary = match_query_entities(&self.query_tokens, &entities, &aliases);
            linked = linked_entities(&primary, &entities);
            ids.clone_from(&primary);
            ids.extend(linked.values().flatten().cloned());
        }
        for child in linked.values().flatten() { primary.remove(child); }
        entities.retain(|e| primary.contains(&e.id));
        let mut rows: Vec<DedupedProfileFact> = Vec::new();
        let mut withdrawn: Vec<(usize, Vec<String>)> = Vec::new();
        for mut fact in facts {
            if !ids.contains(&fact.subject_entity_id) && !fact.object_entity_id.as_ref().is_some_and(|id| ids.contains(id)) { continue; }
            if let Some((tags, citations, asserted)) = visible.remove(&fact.fact_id) {
                // A withdrawn tag OR withdrawn object enrichment must not keep
                // pulling this fact through the stored union embedding — the
                // durable vector baked in the revoked entity name or tag. Rows
                // whose visible projection differs carry their caller-visible
                // semantic text so ranking embeds exactly what the caller may
                // see — rows whose projection is the full union reuse the
                // stored vector for free.
                let enrichment_withdrawn = assertion_readout
                    .facts
                    .get(&fact.fact_id)
                    .is_some_and(|projection| projection.object_enrichment_withdrawn);
                if tags != fact.tags || enrichment_withdrawn {
                    withdrawn.push((rows.len(), tags.clone()));
                }
                fact.tags = tags;
                rows.push((fact, citations, asserted, None));
            }
        }
        // Resolve the visible semantic texts against the preloaded names.
        // This is string construction only; the neural embedding itself
        // happens during ranking below.
        for (index, tags) in withdrawn {
            let row = &mut rows[index];
            let subject = self.names.get(&row.0.subject_entity_id).cloned().unwrap_or_default();
            let object_entity = row.0.object_entity_id.as_deref().and_then(|id| self.names.get(id)).cloned().unwrap_or_default();
            row.3 = Some(super::index::canonical_fact_semantic_text(
                &subject, &row.0.predicate, &row.0.object_text, &object_entity, &tags,
            ));
        }
        Some((entities, linked, self.names.clone(), rows))
    }
}

#[allow(clippy::too_many_arguments)]
fn rank_profiles_assembled(query: &str, as_of: &str, entities: Vec<EntityRow>, linked: HashMap<String, Vec<String>>, names: HashMap<String, String>, rows: Vec<DedupedProfileFact>, max_facts_per_entity: usize, fact_dense_allowed: bool) -> EntityProfileResponse {
    let (entities, linked, names, rows) = (entities, linked, names, rows);
    if rows.is_empty() || entities.is_empty() { return insufficient(query, as_of); }
    let qwords = norm_words(query);
    let qvec = if fact_dense_allowed { crate::embed::embed_query(query) } else { None };
    let visible_vectors = embed_visible_semantics(&rows, &qvec);
    let max_facts = max_facts_per_entity.clamp(1, 200);
    let mut profiles = Vec::new();

    for primary in &entities {
        let mut idset = HashSet::from([primary.id.as_str()]);
        idset.extend(linked.get(&primary.id).into_iter().flatten().map(String::as_str));
        let by_category = dedup_facts_for_entity(&rows, &idset);

        // Apply the caller's bound per entity, not per category. Query-relevant
        // and recent facts win globally, then presentation regroups them by
        // category and orders entries chronologically.
        let mut scored: Vec<(f64, &'static str, FactRow, Vec<String>, String)> = Vec::new();
        for (name, facts) in by_category {
            for (fact, citations, asserted_at, visible_semantic) in facts.into_values() {
                let (lexical, dense) = score_candidate(&fact, &visible_semantic, &qwords, &qvec, &visible_vectors);
                scored.push((lexical + dense, name, fact, citations, asserted_at));
            }
        }
        scored.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then(b.2.valid_from_epoch.cmp(&a.2.valid_from_epoch))
                .then(a.2.fact_id.cmp(&b.2.fact_id))
        });
        scored.truncate(max_facts);
        let mut grouped: CategoryFacts = HashMap::new();
        for (rank, (score, name, fact, citations, asserted_at)) in scored.into_iter().enumerate() {
            grouped.entry(name).or_default().push((score, fact, citations, asserted_at, rank + 1));
        }
        let mut categories = Vec::new();
        for (name, mut rows) in grouped {
            let relevance = rows.iter().map(|(score, _, _, _, _)| *score).sum::<f64>();
            rows.sort_by(|a, b| a.1.valid_from_epoch.cmp(&b.1.valid_from_epoch).then(a.1.fact_id.cmp(&b.1.fact_id)));
            let items = rows
                .into_iter()
                .map(|(_, fact, citations, asserted_at, relevance_rank)| EntityProfileItem {
                    fact_id: fact.fact_id,
                    subject: names.get(&fact.subject_entity_id).cloned().unwrap_or_else(|| fact.subject_entity_id.clone()),
                    predicate: fact.predicate,
                    object: fact.object_text,
                    valid_from: fact.valid_from,
                    asserted_at,
                    relevance_rank,
                    tags: fact.tags,
                    citations,
                })
                .collect::<Vec<_>>();
            if !items.is_empty() {
                categories.push((relevance, name, items));
            }
        }
        const ORDER: &[&str] = &[
            "places_travel", "activities_hobbies", "events", "work_projects", "preferences_tools",
            "items_purchases", "people_family", "health_food", "plans_goals", "other",
        ];
        categories.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then(ORDER.iter().position(|x| *x == a.1).unwrap_or(99).cmp(&ORDER.iter().position(|x| *x == b.1).unwrap_or(99)))
        });
        let categories = categories
            .into_iter()
            .map(|(_, name, items)| EntityProfileCategory { name: name.to_string(), items })
            .collect::<Vec<_>>();
        if !categories.is_empty() {
            profiles.push(EntityProfile {
                entity: primary.name.clone(),
                entity_id: primary.id.clone(),
                categories,
            });
        }
    }

    profiles.sort_by(|a, b| a.entity.cmp(&b.entity).then(a.entity_id.cmp(&b.entity_id)));
    let status = if profiles.is_empty() { "insufficient_context" } else { "ok" };
    EntityProfileResponse {
        status: status.to_string(),
        query: query.to_string(),
        entity_profiles: profiles,
        effective_time: as_of.to_string(),
        packing: None,
    }
}

/// Embed every withdrawn-tag visible semantic text once for the whole
/// snapshot rather than per entity: the same fact can appear in several
/// linked profiles, and inference cost must never multiply with fan-out.
fn embed_visible_semantics(rows: &[DedupedProfileFact], qvec: &Option<Vec<f32>>) -> HashMap<String, Vec<f32>> {
    let mut visible_vectors: HashMap<String, Vec<f32>> = HashMap::new();
    if qvec.is_some() {
        let texts: Vec<(&str, &str)> = rows.iter().filter_map(|r| r.3.as_deref().map(|t| (r.0.fact_id.as_str(), t))).collect();
        let batch: Vec<String> = texts.iter().map(|(_, t)| t.to_string()).collect();
        if let Some(vectors) = super::cache::cached_projected_fact_embeddings(&batch) {
            if vectors.len() == texts.len() {
                for ((fact_id, _), vector) in texts.iter().zip(vectors) {
                    visible_vectors.insert(fact_id.to_string(), vector);
                }
            }
        }
    }
    visible_vectors
}

/// The lexical/dense relevance components for one deduped fact. Lexical is
/// the query-term overlap count over predicate/object/tags; dense is the
/// embedder cosine scaled by 6.0, strictly over the caller-visible embedding
/// for withdrawn-tag rows and the stored union vector otherwise.
fn score_candidate(
    fact: &FactRow,
    visible_semantic: &Option<String>,
    qwords: &HashSet<String>,
    qvec: &Option<Vec<f32>>,
    visible_vectors: &HashMap<String, Vec<f32>>,
) -> (f64, f64) {
    let mut words = norm_words(&fact.predicate.replace('_', " "));
    words.extend(norm_words(&fact.object_text));
    words.extend(fact.tags.iter().cloned());
    let lexical = words.intersection(qwords).count() as f64;
    let dense = match visible_semantic {
        // Withdrawn-tag row: the stored union vector is never
        // consulted; only the caller-visible embedding counts.
        Some(_) => qvec
            .as_deref()
            .zip(visible_vectors.get(&fact.fact_id))
            .map(|(qv, vector)| crate::embed::dot(qv, vector).max(0.0) as f64 * 6.0)
            .unwrap_or(0.0),
        None => qvec
            .as_deref()
            .zip(fact.embedding.as_deref())
            .map(|(qv, blob)| crate::embed::dot_le_bytes(qv, blob).max(0.0) as f64 * 6.0)
            .unwrap_or(0.0),
    };
    (lexical, dense)
}

/// Citation-preserving near-duplicate merging for one entity's matched rows,
/// keyed by canonical object identity: resolved entities with identical
/// display text (Paris, France versus Paris, Texas) are different memories
/// and never merge. Episodes are countable occurrences: valid time is part of
/// episodic identity, so two different-dated visits to the same place stay
/// distinct while reinforcements of one occurrence still fold. Shared
/// verbatim by the legacy and packed presentations.
fn dedup_facts_for_entity(rows: &[DedupedProfileFact], idset: &HashSet<&str>) -> HashMap<&'static str, HashMap<String, DedupedProfileFact>> {
    let mut by_category: HashMap<&'static str, HashMap<String, DedupedProfileFact>> = HashMap::new();
    for (fact, citations, asserted_at, visible_semantic) in rows {
        let matched = idset.contains(fact.subject_entity_id.as_str())
            || fact.object_entity_id.as_deref().is_some_and(|id| idset.contains(id));
        if !matched {
            continue;
        }
        let category = category_for(fact);
        let episodic_time = if fact.semantics() == "episode" { fact.valid_from.as_str() } else { "" };
        let key = format!(
            "{}|{}|{}|{}|{}|{}",
            category,
            fact.subject_entity_id,
            if negative_predicate_polarity(&fact.predicate) { "negative" } else { "positive" },
            fact.predicate,
            object_identity_key(fact.object_entity_id.as_deref(), &fact.object_text),
            episodic_time,
        );
        let entry = by_category.entry(category).or_default();
        entry
            .entry(key)
            .and_modify(|(old, old_cites, old_asserted, old_semantic)| {
                if fact.valid_from_epoch > old.valid_from_epoch {
                    *old_semantic = visible_semantic.clone();
                    let mut merged = old_cites.clone();
                    for token in citations {
                        if !merged.contains(token) {
                            merged.push(token.clone());
                        }
                    }
                    *old = fact.clone();
                    *old_cites = merged;
                    if asserted_at.as_str() > old_asserted.as_str() {
                        *old_asserted = asserted_at.clone();
                    }
                } else {
                    for token in citations {
                        if !old_cites.contains(token) {
                            old_cites.push(token.clone());
                        }
                    }
                    if asserted_at.as_str() > old_asserted.as_str() {
                        *old_asserted = asserted_at.clone();
                    }
                }
            })
            .or_insert_with(|| (fact.clone(), citations.clone(), asserted_at.clone(), visible_semantic.clone()));
    }
    by_category
}

/// The packed presentation: per-entity deduped candidates are scored exactly
/// as in the legacy path, then handed whole to the deterministic 3-stage
/// packer — never re-resolved, never truncated mid-item.
#[allow(clippy::too_many_arguments)]
fn rank_profiles_packed(
    query: &str,
    as_of: &str,
    entities: Vec<EntityRow>,
    linked: HashMap<String, Vec<String>>,
    names: HashMap<String, String>,
    rows: Vec<DedupedProfileFact>,
    max_facts_per_entity: usize,
    options: &super::pack::ProfilePackOptions,
    fact_dense_allowed: bool,
) -> EntityProfileResponse {
    if rows.is_empty() || entities.is_empty() {
        return super::pack::pack_candidates(query, as_of, Vec::new(), max_facts_per_entity, options, false);
    }
    let qwords = norm_words(query);
    let qvec = if fact_dense_allowed { crate::embed::embed_query(query) } else { None };
    let visible_vectors = embed_visible_semantics(&rows, &qvec);
    let mut candidates: Vec<super::pack::PackItem> = Vec::new();
    for primary in &entities {
        let mut idset = HashSet::from([primary.id.as_str()]);
        idset.extend(linked.get(&primary.id).into_iter().flatten().map(String::as_str));
        let by_category = dedup_facts_for_entity(&rows, &idset);
        for (category, facts) in by_category {
            for (fact, citations, asserted_at, visible_semantic) in facts.into_values() {
                let (lexical, dense) = score_candidate(&fact, &visible_semantic, &qwords, &qvec, &visible_vectors);
                candidates.push(super::pack::PackItem {
                    entity: primary.name.clone(),
                    entity_id: primary.id.clone(),
                    category,
                    score: lexical + dense,
                    lexical,
                    dense,
                    fact_id: fact.fact_id.clone(),
                    subject: names.get(&fact.subject_entity_id).cloned().unwrap_or_else(|| fact.subject_entity_id.clone()),
                    predicate: fact.predicate.clone(),
                    object: fact.object_text.clone(),
                    valid_from: fact.valid_from.clone(),
                    valid_from_epoch: fact.valid_from_epoch,
                    asserted_at,
                    tags: fact.tags.clone(),
                    citations,
                });
            }
        }
    }
    super::pack::pack_candidates(query, as_of, candidates, max_facts_per_entity, options, qvec.is_some())
}
