//! Deterministic citation-grounded entity profiles. Profiles aggregate only
//! facts whose Tier-1 support is visible to the caller at the requested
//! effective time; they copy no passage text and make no model-provider calls.

use super::query::{
    dominance_key, entity_names, existing_citation_keys, logical_slot, phrase_tokens,
    assertion_time_for_supports, supports_by_fact, temporally_visible, valid_time_contains,
};
use super::{fact_from_row, load_all_facts, unix_seconds_from_iso, FactRow, FACT_COLUMNS};
use crate::store::{Store, StoreError};
use std::collections::{HashMap, HashSet};

type ScoredProfileFact = (f64, FactRow, Vec<String>, String, usize);
type DedupedProfileFact = (FactRow, Vec<String>, String);
type CategoryFacts = HashMap<&'static str, Vec<ScoredProfileFact>>;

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
    let text = format!("{} {}", pred.replace('_', " "), fact.object_text.to_ascii_lowercase());
    let has = |xs: &[&str]| xs.iter().any(|x| tags.contains(x));
    if has(&["travel", "residence"]) || matches!(pred, "visited" | "lives_in" | "moved_to") {
        "places_travel"
    } else if has(&["exercise", "hobbies", "art", "music"]) || matches!(pred, "did_activity" | "plays" | "created") {
        "activities_hobbies"
    } else if has(&["events"]) || pred.contains("attend") || pred.contains("event") {
        "events"
    } else if has(&["work", "career", "tools"]) || matches!(pred, "works_at" | "uses_tool") || text.contains("project") {
        "work_projects"
    } else if has(&["preferences", "beliefs"]) || pred.starts_with("prefer") || pred == "likes" {
        "preferences_tools"
    } else if has(&["purchases"]) || matches!(pred, "bought_item" | "gifted" | "made_item") || text.contains("bought") {
        "items_purchases"
    } else if has(&["family", "friends", "pets"]) || text.contains("family") || text.contains("friend") {
        "people_family"
    } else if has(&["health", "food"]) || text.contains("ate") || text.contains("doctor") || text.contains("health") {
        "health_food"
    } else if has(&["plans"]) || pred.starts_with("plan") || text.contains("goal") {
        "plans_goals"
    } else {
        "other"
    }
}


fn load_facts_for_entity_ids(store: &Store, entity_ids: &HashSet<String>) -> Result<Vec<FactRow>, StoreError> {
    if entity_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut ids: Vec<String> = entity_ids.iter().cloned().collect();
    ids.sort();
    let marks = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let sql = format!(
        "SELECT {FACT_COLUMNS} FROM facts WHERE subject_entity_id IN ({marks}) OR object_entity_id IN ({marks})"
    );
    let params: Vec<String> = ids.iter().chain(ids.iter()).cloned().collect();
    let mut stmt = store.conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), fact_from_row)?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

fn visible_facts(
    store: &Store,
    caller_projects: &[String],
    as_of_epoch: i64,
    as_of: &str,
    scope: &str,
    include_archived: bool,
    candidate_entity_ids: Option<&HashSet<String>>,
) -> Result<Vec<(FactRow, Vec<String>, String)>, StoreError> {
    let eligible = crate::store::eligible_revisions(store, caller_projects, as_of, scope)?;
    let facts: Vec<FactRow> = match candidate_entity_ids {
        Some(ids) => load_facts_for_entity_ids(store, ids)?,
        None => load_all_facts(store)?,
    };
    let all_ids: Vec<String> = facts.iter().map(|f| f.fact_id.clone()).collect();
    let support_rows = supports_by_fact(store, &all_ids)?;
    let support_passage_ids: Vec<String> = support_rows
        .values()
        .flatten()
        .map(|(passage, _)| passage.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let citation_keys = existing_citation_keys(store, &support_passage_ids)?;
    let mut valid_rows = Vec::new();
    for fact in facts {
        if !scope.is_empty() && !fact.scope.is_empty() && !fact.scope.eq_ignore_ascii_case(scope) {
            continue;
        }
        if !valid_time_contains(&fact, as_of_epoch) {
            continue;
        }
        let mut citations = Vec::new();
        let mut assertion_rows = Vec::new();
        if let Some(rows) = support_rows.get(&fact.fact_id) {
            for (passage, revision) in rows {
                if eligible.contains_key(revision) {
                    assertion_rows.push((passage.clone(), revision.clone()));
                    let token = crate::citation::token_for(passage);
                    if citation_keys.contains(&(passage.clone(), token.clone())) && !citations.contains(&token) {
                        citations.push(token);
                    }
                }
            }
        }
        if citations.is_empty() {
            continue;
        }
        let asserted_at = assertion_time_for_supports(&assertion_rows, &eligible, &fact.valid_from);
        valid_rows.push((fact, citations, asserted_at));
    }

    // Scoped overlays dominate base beliefs exactly as in fact search.
    if !scope.is_empty() {
        let mut overlay_best: HashMap<(String, String, String), (i64, i64, i64)> = HashMap::new();
        for (fact, _, _) in &valid_rows {
            if fact.slot_cardinality != "single" {
                continue;
            }
            let dominance = dominance_key(fact, scope);
            overlay_best
                .entry(logical_slot(fact))
                .and_modify(|old| {
                    if dominance > *old {
                        *old = dominance;
                    }
                })
                .or_insert(dominance);
        }
        valid_rows.retain(|(fact, _, _)| {
            fact.slot_cardinality != "single"
                || overlay_best
                    .get(&logical_slot(fact))
                    .is_none_or(|best| dominance_key(fact, scope) == *best)
        });
    }
    // Belief-state resolution deliberately happens before display staleness:
    // an archived scoped correction can still suppress the older base belief.
    // Profiles then expose only active, display-visible rows.
    valid_rows.retain(|(fact, _, _)| {
        (fact.status == "active"
            || (fact.status == "superseded" && fact.valid_until_epoch.is_some_and(|u| as_of_epoch < u)))
            && temporally_visible(fact, as_of_epoch, include_archived)
    });
    Ok(valid_rows)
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
/// existence.
fn load_entities(store: &Store, caller_projects: &[String], extra_entity_ids: &[String]) -> Result<Vec<EntityRow>, StoreError> {
    let Some((visibility, params)) = visibility_sql(caller_projects, extra_entity_ids, "project") else {
        return Ok(Vec::new());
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
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

fn load_aliases(store: &Store, caller_projects: &[String], extra_entity_ids: &[String]) -> Result<Vec<(String, String)>, StoreError> {
    let Some((visibility, params)) = visibility_sql(caller_projects, extra_entity_ids, "project") else {
        return Ok(Vec::new());
    };
    let sql = format!("SELECT entity_id, alias_norm FROM entity_aliases WHERE {visibility}");
    let mut stmt = store.conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    rows.collect::<Result<Vec<_>, _>>().map_err(StoreError::from)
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
    // Visibility is established before entity metadata is loaded. Foreign
    // entity rows are unioned in only when a fact whose citations are already
    // visible references them, preserving the no-existence-oracle boundary.
    // Same-project profiles can be narrowed before the expensive support and
    // citation-key scans: match only caller-home entity metadata, then scan
    // just facts touching those IDs. Explicitly shared foreign revisions make
    // entity visibility itself support-dependent, so that cross-project case
    // deliberately keeps the conservative unfiltered visibility pass.
    let eligible_preview = crate::store::eligible_revisions(store, caller_projects, as_of, scope)?;
    let has_foreign_visible_revision = eligible_preview.values().any(|meta| !caller_projects.iter().any(|p| p == &meta.project));
    let candidate_ids = if has_foreign_visible_revision {
        None
    } else {
        let home_entities = load_entities(store, caller_projects, &[])?;
        let home_aliases = load_aliases(store, caller_projects, &[])?;
        let query_tokens = phrase_tokens(query);
        let mut ids = HashSet::new();
        for e in &home_entities {
            if crate::facts::query::phrase_contained(&query_tokens, &phrase_tokens(&e.name)) {
                ids.insert(e.id.clone());
            }
        }
        for (id, alias) in &home_aliases {
            if crate::facts::query::phrase_contained(&query_tokens, &phrase_tokens(alias)) {
                ids.insert(id.clone());
            }
        }
        let explicit_person = home_entities.iter().any(|e| ids.contains(&e.id) && e.kind == "person");
        let first_person = query_tokens.iter().any(|t| matches!(t.as_str(), "i"|"my"|"me"|"mine"|"we"|"our"));
        if first_person && !explicit_person {
            for e in &home_entities {
                if e.name.eq_ignore_ascii_case("user") {
                    ids.insert(e.id.clone());
                }
            }
        }
        let linked: HashSet<String> = home_entities
            .iter()
            .filter(|e| ids.contains(&e.id))
            .flat_map(|e| linked_subentities(e, &home_entities).into_iter().map(|linked| linked.id))
            .collect();
        ids.extend(linked);
        Some(ids)
    };
    let rows = visible_facts(store, caller_projects, as_of_epoch, as_of, scope, include_archived, candidate_ids.as_ref())?;
    let mut referenced_ids = HashSet::new();
    for (fact, _, _) in &rows {
        referenced_ids.insert(fact.subject_entity_id.clone());
        if let Some(id) = &fact.object_entity_id {
            referenced_ids.insert(id.clone());
        }
    }
    let mut referenced_ids: Vec<String> = referenced_ids.into_iter().collect();
    referenced_ids.sort();
    let entities = load_entities(store, caller_projects, &referenced_ids)?;
    let aliases = load_aliases(store, caller_projects, &referenced_ids)?;
    let query_tokens = phrase_tokens(query);
    let mut primary_ids = HashSet::new();
    for e in &entities {
        if crate::facts::query::phrase_contained(&query_tokens, &phrase_tokens(&e.name)) {
            primary_ids.insert(e.id.clone());
        }
    }
    for (id, alias) in aliases {
        if crate::facts::query::phrase_contained(&query_tokens, &phrase_tokens(&alias)) {
            primary_ids.insert(id);
        }
    }
    let explicit_person = entities.iter().any(|e| primary_ids.contains(&e.id) && e.kind == "person");
    let first_person = query_tokens.iter().any(|t| matches!(t.as_str(), "i"|"my"|"me"|"mine"|"we"|"our"));
    if first_person && !explicit_person {
        for e in &entities {
            if e.name.eq_ignore_ascii_case("user") {
                primary_ids.insert(e.id.clone());
            }
        }
    }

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

    let names_needed: Vec<String> = rows.iter().map(|(f, _, _)| f.subject_entity_id.clone()).collect();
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
        for (fact, citations, asserted_at) in &rows {
            let matched = idset.contains(fact.subject_entity_id.as_str())
                || fact.object_entity_id.as_deref().is_some_and(|id| idset.contains(id));
            if !matched {
                continue;
            }
            let category = category_for(fact);
            let key = format!(
                "{}|{}|{}|{}|{}",
                category,
                fact.subject_entity_id,
                if negative_predicate_polarity(&fact.predicate) { "negative" } else { "positive" },
                fact.predicate,
                super::normalize_object_text(&fact.object_text),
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
                        if asserted_at.as_str() > old_asserted.as_str() { *old_asserted = asserted_at.clone(); }
                    } else {
                        for token in citations {
                            if !old_cites.contains(token) {
                                old_cites.push(token.clone());
                            }
                        }
                        if asserted_at.as_str() > old_asserted.as_str() { *old_asserted = asserted_at.clone(); }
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
                let dense = qvec.as_deref()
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
