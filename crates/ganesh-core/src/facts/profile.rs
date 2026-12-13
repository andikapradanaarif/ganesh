//! Deterministic citation-grounded entity profiles. Profiles aggregate only
//! facts whose Tier-1 support is visible to the caller at the requested
//! effective time; they copy no passage text and make no model-provider calls.
//!
//! Belief resolution is shared with fact search through
//! `resolve_visible_beliefs`: profiles load COMPLETE logical slots across all
//! scopes before dominance, so a scoped correction can never be invisible to
//! the profile while suppressing the same base belief in search.

use super::query::{
    assertion_time_for_supports, entity_names, logical_slot, phrase_tokens, resolve_visible_beliefs,
    temporally_visible, BeliefRow,
};
use super::{fact_from_row, load_all_facts, object_identity_key, unix_seconds_from_iso, FactRow, FACT_COLUMNS};
use crate::store::{Store, StoreError};
use std::collections::{HashMap, HashSet};

type ScoredProfileFact = (f64, FactRow, Vec<String>, String, usize);
type DedupedProfileFact = (FactRow, Vec<String>, String);
type CategoryFacts = HashMap<&'static str, Vec<ScoredProfileFact>>;

/// SQLite's bound-parameter limit is 999 in modern builds; chunk well below
/// it so large entity sets never hit the ceiling regardless of build flags.
const SQL_PARAM_CHUNK: usize = 400;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct EntityProfileItem {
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
}

fn invalid_profile(detail: String) -> StoreError {
    StoreError::InvalidFact { detail }
}

fn norm_words(text: &str) -> HashSet<String> {
    phrase_tokens(text).into_iter().collect()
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
/// SQLite bound-parameter ceiling regardless of entity-set size.
fn load_facts_for_entity_ids(store: &Store, entity_ids: &HashSet<String>) -> Result<Vec<FactRow>, StoreError> {
    if entity_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut ids: Vec<String> = entity_ids.iter().cloned().collect();
    ids.sort();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for chunk in ids.chunks(SQL_PARAM_CHUNK / 2) {
        let marks = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT {FACT_COLUMNS} FROM facts WHERE subject_entity_id IN ({marks}) OR object_entity_id IN ({marks})"
        );
        let params: Vec<String> = chunk.iter().chain(chunk.iter()).cloned().collect();
        let mut stmt = store.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), fact_from_row)?;
        for row in rows {
            let row = row?;
            if seen.insert(row.fact_id.clone()) {
                out.push(row);
            }
        }
    }
    Ok(out)
}

/// Load every fact whose subject is one of `subject_ids`, chunked. Callers
/// filter to exact logical slots afterward; the subject index keeps the scan
/// proportional to touched slots rather than the whole facts table.
fn load_facts_for_subject_ids(store: &Store, subject_ids: &[String]) -> Result<Vec<FactRow>, StoreError> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for chunk in subject_ids.chunks(SQL_PARAM_CHUNK) {
        let marks = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!("SELECT {FACT_COLUMNS} FROM facts WHERE subject_entity_id IN ({marks})");
        let mut stmt = store.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), fact_from_row)?;
        for row in rows {
            let row = row?;
            if seen.insert(row.fact_id.clone()) {
                out.push(row);
            }
        }
    }
    Ok(out)
}

#[derive(Clone)]
struct EntityRow {
    id: String,
    project: String,
    name: String,
    kind: String,
}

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
fn load_entities(store: &Store, caller_projects: &[String], extra_entity_ids: &[String]) -> Result<Vec<EntityRow>, StoreError> {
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

fn load_aliases(store: &Store, caller_projects: &[String], extra_entity_ids: &[String]) -> Result<Vec<(String, String)>, StoreError> {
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

fn linked_subentities(primary: &EntityRow, entities: &[EntityRow]) -> Vec<EntityRow> {
    let base = primary.name.to_ascii_lowercase();
    entities
        .iter()
        .filter(|candidate| {
            if candidate.id == primary.id || candidate.project != primary.project {
                return false;
            }
            let c = candidate.name.to_ascii_lowercase();
            c.starts_with(&format!("{base}'s "))
                || c.starts_with(&format!("{base}s' "))
                || c.starts_with(&format!("{base} and "))
                || c.ends_with(&format!(" and {base}"))
        })
        .cloned()
        .collect()
}

/// Match query-mentioned entities (plus first-person fallback and linked
/// subentities) against one resolved entity/alias vocabulary.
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
    let linked: HashSet<String> = entities
        .iter()
        .filter(|e| ids.contains(&e.id))
        .flat_map(|e| linked_subentities(e, entities).into_iter().map(|linked| linked.id))
        .collect();
    ids.extend(linked);
    ids
}

fn insufficient(query: &str, as_of: &str) -> EntityProfileResponse {
    EntityProfileResponse {
        status: "insufficient_context".to_string(),
        query: query.to_string(),
        entity_profiles: Vec::new(),
        effective_time: as_of.to_string(),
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

    // Entity/alias vocabulary is resolved ONCE. Foreign entity rows are only
    // unioned in when a visibly grounded fact already references them; the
    // no-existence-oracle boundary is preserved because that union is derived
    // after support visibility, never before it.
    let has_foreign_visible_revision = eligible.values().any(|meta| !caller_projects.iter().any(|p| p == &meta.project));
    let home_entities = load_entities(store, caller_projects, &[])?;
    let home_aliases = load_aliases(store, caller_projects, &[])?;

    // Step 1: match candidate entities. No match means no profile can exist;
    // return before ANY neural inference or fact scanning.
    let candidate_ids = match_query_entities(&query_tokens, &home_entities, &home_aliases);
    if candidate_ids.is_empty() && !has_foreign_visible_revision {
        return Ok(insufficient(query, as_of));
    }

    // Step 2: load COMPLETE logical slots. First find which slots the matched
    // entities participate in, then load every row of those slots across ALL
    // scopes. Scoped dominance cannot suppress an override it cannot see:
    // loading only entity-touching rows would resurrect obsolete base beliefs
    // whose scoped correction names a different object entity.
    let facts: Vec<FactRow> = if has_foreign_visible_revision {
        // Cross-project visibility is support-dependent in both directions;
        // the conservative unfiltered scan keeps that case exactly as safe as
        // fact search at the cost of scanning the whole store.
        load_all_facts(store)?
    } else {
        let touching = load_facts_for_entity_ids(store, &candidate_ids)?;
        let touched_slots: HashSet<(String, String, String)> = touching.iter().map(logical_slot).collect();
        let mut touched_subjects: Vec<String> = touched_slots.iter().map(|(_, subject, _)| subject.clone()).collect();
        touched_subjects.sort();
        touched_subjects.dedup();
        let slot_rows = load_facts_for_subject_ids(store, &touched_subjects)?;
        slot_rows
            .into_iter()
            .filter(|row| touched_slots.contains(&logical_slot(row)))
            .collect()
    };

    // Step 3: shared belief resolution over complete slots. The surviving
    // belief state is identical to what search_facts computes; only the
    // display projection differs.
    let resolved = resolve_visible_beliefs(store, &facts, &eligible, as_of_epoch, scope)?;
    let rows: Vec<&BeliefRow> = resolved
        .iter()
        .filter(|row| {
            row.fact.status == "active"
                || (row.fact.status == "superseded" && row.fact.valid_until_epoch.is_some_and(|u| as_of_epoch < u))
        })
        .filter(|row| temporally_visible(row.fact, as_of_epoch, include_archived))
        .collect();

    // Step 4: nothing resolved means no profile content exists; return before
    // neural inference.
    if rows.is_empty() && !has_foreign_visible_revision {
        return Ok(insufficient(query, as_of));
    }

    // Foreign-revision reads must widen the entity vocabulary to exactly those
    // foreign entities referenced by visibly grounded rows; same-project reads
    // already hold the complete home vocabulary.
    let mut referenced_ids = HashSet::new();
    for row in &rows {
        referenced_ids.insert(row.fact.subject_entity_id.clone());
        if let Some(id) = &row.fact.object_entity_id {
            referenced_ids.insert(id.clone());
        }
    }
    let mut referenced_ids: Vec<String> = referenced_ids.into_iter().collect();
    referenced_ids.sort();
    let (entities, aliases) = if has_foreign_visible_revision {
        (
            load_entities(store, caller_projects, &referenced_ids)?,
            load_aliases(store, caller_projects, &referenced_ids)?,
        )
    } else {
        (home_entities, home_aliases)
    };

    let mut primary_ids = match_query_entities(&query_tokens, &entities, &aliases);
    // Possessive/compound rows are sub-entities of the matched base person,
    // not independent primary profile sections. Their facts are still included
    // through `linked_subentities` below with the original fact subject as the
    // attribution boundary.
    let linked_ids: HashSet<String> = entities
        .iter()
        .filter(|e| primary_ids.contains(&e.id))
        .flat_map(|e| linked_subentities(e, &entities).into_iter().map(|linked| linked.id))
        .collect();
    primary_ids.retain(|id| !linked_ids.contains(id));

    let names_needed: Vec<String> = rows.iter().map(|row| row.fact.subject_entity_id.clone()).collect();
    let names = entity_names(store, &names_needed)?;
    let qwords = norm_words(query);
    let qvec = crate::embed::embed_query(query);
    let max_facts = max_facts_per_entity.clamp(1, 200);
    let mut profiles = Vec::new();

    for primary in entities.iter().filter(|e| primary_ids.contains(&e.id)) {
        let mut ids = vec![primary.id.clone()];
        let linked = linked_subentities(primary, &entities);
        ids.extend(linked.iter().map(|e| e.id.clone()));
        let idset: HashSet<&str> = ids.iter().map(String::as_str).collect();
        let mut by_category: HashMap<&'static str, HashMap<String, DedupedProfileFact>> = HashMap::new();
        for row in &rows {
            let fact = row.fact;
            let citations = &row.citations;
            let asserted_at = &row.asserted_at;
            let matched = idset.contains(fact.subject_entity_id.as_str())
                || fact.object_entity_id.as_deref().is_some_and(|id| idset.contains(id));
            if !matched {
                continue;
            }
            let mut projected = fact.clone();
            projected.tags.clone_from(&row.tags);
            let fact = &projected;
            let category = category_for(fact);
            // Deduplication identity uses canonical object identity: resolved
            // entities with identical display text (Paris, France versus
            // Paris, Texas) are different memories and never merge. Episodes
            // are countable occurrences: valid time is part of episodic
            // identity, so two different-dated visits to the same place stay
            // distinct while reinforcements of one occurrence still fold.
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
                .and_modify(|(old, old_cites, old_asserted)| {
                    if fact.valid_from_epoch > old.valid_from_epoch {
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
                .or_insert_with(|| (fact.clone(), citations.clone(), asserted_at.clone()));
        }

        // Apply the caller's bound per entity, not per category. Query-relevant
        // and recent facts win globally, then presentation regroups them by
        // category and orders entries chronologically.
        let mut scored: Vec<(f64, &'static str, FactRow, Vec<String>, String)> = Vec::new();
        for (name, facts) in by_category {
            for (fact, citations, asserted_at) in facts.into_values() {
                let mut words = norm_words(&fact.predicate.replace('_', " "));
                words.extend(norm_words(&fact.object_text));
                words.extend(fact.tags.iter().cloned());
                let lexical = words.intersection(&qwords).count() as f64;
                let dense = qvec
                    .as_deref()
                    .zip(fact.embedding.as_deref())
                    .map(|(qv, blob)| crate::embed::dot_le_bytes(qv, blob).max(0.0) as f64 * 2.0)
                    .unwrap_or(0.0);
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
    Ok(EntityProfileResponse {
        status: status.to_string(),
        query: query.to_string(),
        entity_profiles: profiles,
        effective_time: as_of.to_string(),
    })
}

// Referenced by tests and parity checks that need the raw assertion-time
// derivation without the full profile pipeline.
#[allow(dead_code)]
pub(crate) fn asserted_at_for_supports(
    rows: &[(String, String)],
    eligible: &HashMap<String, crate::store::RevisionMeta>,
    fallback: &str,
) -> String {
    assertion_time_for_supports(rows, eligible, fallback)
}
