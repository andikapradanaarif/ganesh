//! Read-side fact retrieval: deterministic recall over project-local entity
//! identity, derived BM25 text and optional dense vectors, followed by the
//! fail-closed temporal/support visibility filter.
//!
//! Visibility is determined before recall truncation. BM25 and dense candidate
//! limits are performance devices only; a private or otherwise ineligible fact
//! must never consume a recall slot that belongs to caller-visible evidence.

use super::truth::temporally_visible;
use super::*;
use crate::store::{Store, StoreError};
use rusqlite::params;
use std::collections::{HashMap, HashSet};

/// Minimum cosine similarity for dense recall evidence. Dense cosine
/// contributes ranking evidence, never visibility: a low score can only
/// weaken ordering, and the withdraw-safe visible-vector recompute (not this
/// threshold) is what keeps a revoked tag from pulling a fact. Frozen at 0.15
/// with the `4512cf1` retrieval baseline; raising it is a retrieval-policy
/// change that requires a paired evaluation. (Measured noise-floor data —
/// unrelated pairs cosine 0.40-0.52, genuine matches 0.77-0.81 — is recorded
/// in the e206d6d commit message for that future paired experiment.)
pub(crate) const DENSE_RECALL_MIN_SIM: f32 = 0.15;



pub(crate) fn phrase_tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            cur.push(ch.to_ascii_lowercase());
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

pub(crate) fn phrase_contained(haystack: &[String], needle: &[String]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

// Conversational framing words aren't part of the frozen corpus stoplist.
pub(super) fn content_terms(text: &str) -> Vec<String> {
    crate::search::query_terms(text).into_iter()
        .filter(|term| !matches!(term.as_str(), "you" | "some" | "would" | "my"))
        .collect()
}

fn fts_query(terms: &[String]) -> String {
    terms
        .iter()
        .map(|t| format!("\"{}\"", t.replace('"', "")))
        .collect::<Vec<_>>()
        .join(" OR ")
}


pub(crate) fn load_all_facts(store: &Store) -> Result<Vec<FactRow>, StoreError> {
    // Fact visibility is deliberately support-derived rather than a second
    // fact-level audience/project policy. Recall therefore starts from durable
    // rows globally, but the authoritative support filter is evaluated before
    // any BM25/dense truncation below.
    let sql = format!("SELECT {FACT_COLUMNS} FROM facts ORDER BY fact_id");
    let mut stmt = store.conn.prepare(&sql)?;
    let rows = stmt.query_map([], fact_from_row)?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

pub(crate) fn existing_citation_keys(store: &Store, passage_ids: &[String]) -> Result<HashSet<(String, String)>, StoreError> {
    let mut out = HashSet::new();
    if passage_ids.is_empty() {
        return Ok(out);
    }
    for chunk in passage_ids.chunks(500) {
        let marks = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT passage_id, token FROM citations WHERE passage_id IN ({marks})"
        );
        let mut stmt = store.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            out.insert(row?);
        }
    }
    Ok(out)
}

pub(crate) fn entity_names(store: &Store, ids: &[String]) -> Result<HashMap<String, String>, StoreError> {
    let mut unique: Vec<String> = ids.to_vec();
    unique.sort();
    unique.dedup();
    let mut out = HashMap::new();
    for chunk in unique.chunks(500) {
        let marks = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!("SELECT entity_id, canonical_name FROM entities WHERE entity_id IN ({marks})");
        let mut stmt = store.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (id, name) = row?;
            out.insert(id, name);
        }
    }
    for id in &unique {
        if !out.contains_key(id) {
            return Err(invalid_fact(format!("entity {id} referenced by fact is missing")));
        }
    }
    Ok(out)
}


fn preference_profile_fact(fact: &FactRow) -> bool {
    let predicate = fact.predicate.replace('_', " ").to_ascii_lowercase();
    let object = fact.object_text.to_ascii_lowercase();
    const PROFILE_CUES: &[&str] = &[
        "preference", "prefer", "favorite", "favourite", "hobby", "hobbies", "interest",
        "trait", "personality", "career", "job", "occupation", "goal", "aspiration",
        "value", "values", "belief", "like", "love", "enjoy", "passion", "talent", "skill",
    ];
    PROFILE_CUES.iter().any(|cue| predicate.contains(cue) || object.contains(cue))
}

/// Search durable facts without altering the frozen passage-retrieval
/// surface. Project containment is enforced first; support eligibility then
/// remains necessary for every returned fact, so revocation, supersession,
/// deletion, effective time and evidence scope withdraw memory fail-closed.
/// Owned, store-independent snapshot of every input the fact-search ranking
/// pipeline needs. Constructed under the store lock (SQL, eligibility,
/// lexical/BM25 recall and entity-name preload only); `rank` then performs
/// all neural inference — query embedding, cached projected visible-tag
/// embeddings and MiniLM reranking — with no store access at all, so the
/// server can run the expensive half outside `Mutex<Store>`.
pub struct FactSearchSnapshot {
    query: String,
    as_of: String,
    scope: String,
    as_of_epoch: i64,
    include_archived: bool,
    caller_projects: Vec<String>,
    facts: Vec<FactRow>,
    eligible: HashMap<String, crate::store::RevisionMeta>,
    sql: super::truth::TruthSqlSnapshot,
    edge_snapshot: super::truth::EdgeSnapshot,
    scans_after_sql: usize,
    query_terms: HashSet<String>,
    query_tokens: Vec<String>,
    entity_hit_ids: HashSet<String>,
    secondary_entity_hit_ids: HashSet<String>,
    fts_rows: Vec<(String, f64)>,
    names: HashMap<String, String>,
    aliases: HashMap<String, Vec<String>>,
    fact_bias: HashMap<String, f64>,
    fact_dense_allowed: bool,
}

/// Owned projection of one belief-resolved visible row: index into
/// `snapshot.facts` plus the caller-visible tags, citations and assertion
/// time that belief resolution produced.
struct OwnedVisibleRow {
    fact_idx: usize,
    tags: Vec<String>,
    citations: Vec<String>,
    asserted_at: String,
    object_enrichment_withdrawn: bool,
}

pub fn search_facts(
    store: &Store,
    caller_projects: &[String],
    query: &str,
    as_of: &str,
    scope: &str,
    include_archived: bool,
    top_k: usize,
) -> Result<FactSearchResponse, StoreError> {
    fact_search_snapshot(store, caller_projects, query, as_of, scope, include_archived)?.rank(top_k)
}

/// Capture every SQL/lexical input fact ranking needs, under the caller's
/// store lock. No neural inference happens here.
pub fn fact_search_snapshot(
    store: &Store,
    caller_projects: &[String],
    query: &str,
    as_of: &str,
    scope: &str,
    include_archived: bool,
) -> Result<FactSearchSnapshot, StoreError> {
    if !crate::types::valid_calendar_date(as_of) {
        return Err(invalid_fact(format!("as_of must be YYYY-MM-DD, got {as_of:?}")));
    }
    let as_of_epoch = unix_seconds_from_iso(as_of)
        .ok_or_else(|| invalid_fact(format!("as_of must be valid ISO chronology, got {as_of:?}")))?;
    let eligible = crate::store::eligible_revisions(store, caller_projects, as_of, scope)?;
    let facts = load_all_facts(store)?;
    let query_terms = content_terms(query);
    let query_tokens = phrase_tokens(query);

    // Entity/alias recall. Exact contiguous token-phrase matching avoids both
    // substring false positives ("cat" in "concatenate") and any cross-project
    // alias leakage: entity rows outside caller projects are never loaded.
    let mut entity_hit_ids = HashSet::new();
    let mut secondary_entity_hit_ids = HashSet::new();
    if !caller_projects.is_empty() {
        let marks = caller_projects.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!("SELECT entity_id, project, canonical_name, entity_kind FROM entities WHERE project IN ({marks})");
        let mut stmt = store.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(caller_projects.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?))
        })?;
        let entities: Vec<(String, String, String, String)> = rows.collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        let mut aliases: Vec<(String, String)> = Vec::new();
        let sql = format!("SELECT entity_id, alias_norm FROM entity_aliases WHERE project IN ({marks})");
        let mut stmt = store.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(caller_projects.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            aliases.push(row?);
        }
        drop(stmt);
        for (id, _project, name, _) in &entities {
            if phrase_contained(&query_tokens, &phrase_tokens(name)) {
                entity_hit_ids.insert(id.clone());
            }
        }
        for (id, alias) in aliases {
            if phrase_contained(&query_tokens, &phrase_tokens(&alias)) {
                entity_hit_ids.insert(id);
            }
        }

        // First-person conversational queries refer to the user profile when
        // no explicit person is named. Entity identity remains project-local;
        // this only adds ranking/precision evidence for caller-visible rows.
        let first_person = query_tokens.iter().any(|t| matches!(t.as_str(), "i"|"my"|"me"|"mine"|"we"|"our"));
        let explicit_person = entities.iter().any(|(id, _, _, kind)| entity_hit_ids.contains(id) && kind == "person" && !id.is_empty());
        if first_person && !explicit_person {
            for (id, _project, name, _) in &entities {
                if name.eq_ignore_ascii_case("user") {
                    entity_hit_ids.insert(id.clone());
                }
            }
        }

        // Project-local possessive and compound sub-entities are linked at a
        // lower score than the primary entity. The check is token/contiguous-
        // text based and never crosses caller-project boundaries.
        for (base_id, base_project, base_name, _) in &entities {
            if !entity_hit_ids.contains(base_id) {
                continue;
            }
            let base = base_name.to_ascii_lowercase();
            for (candidate_id, candidate_project, candidate_name, _) in &entities {
                if candidate_id == base_id || candidate_project != base_project || entity_hit_ids.contains(candidate_id) {
                    continue;
                }
                let candidate = candidate_name.to_ascii_lowercase();
                let possessive = candidate.starts_with(&format!("{base}'s "))
                    || candidate.starts_with(&format!("{base}s' "));
                let compound = candidate.starts_with(&format!("{base} and "))
                    || candidate.ends_with(&format!(" and {base}"));
                if possessive || compound {
                    secondary_entity_hit_ids.insert(candidate_id.clone());
                }
            }
        }
    }

    // Establish the valid belief state before lexical/dense recall. This first
    // pass intentionally ignores query relevance: if a scoped correction is
    // the dominant member of a slot, the older base belief must be suppressed
    // even when the correction itself does not match the query string. Valid
    // time and support eligibility are part of belief truth; display staleness
    // is applied later. In particular an archived correction is not deleted or
    // retracted, so it still prevents an older hot duplicate from resurrecting
    // an obsolete belief in a scoped read. Belief resolution is shared with
    // entity profiles through `resolve_visible_beliefs` so both read paths
    // can never disagree about what is currently true.
    let edge_snapshot = super::truth::EdgeSnapshot::load(store)?;
    let all_ids: Vec<String> = facts.iter().map(|f| f.fact_id.clone()).collect();
    let sql = super::truth::TruthSqlSnapshot::load(store, &all_ids)?;
    let scans_after_sql = store.edge_scans.get();

    // Raw BM25 recall rows in their exact emitted order, captured unfiltered:
    // the admissibility filter depends on post-resolution belief state, so it
    // is applied inside `rank` — ordered iteration over the same rows yields
    // the identical first-64-admissible scoring sequence.
    let mut fts_rows: Vec<(String, f64)> = Vec::new();
    if !query_terms.is_empty() {
        let q = fts_query(&query_terms);
        let mut stmt = store.conn.prepare(
            "SELECT fact_id, bm25(facts_fts) AS score FROM facts_fts WHERE facts_fts MATCH ?1 ORDER BY score ASC, fact_id ASC",
        )?;
        let rows = stmt.query_map(params![q], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
        })?;
        for row in rows {
            fts_rows.push(row?);
        }
    }

    // Superset entity-name and alias preload: every subject/object entity id
    // referenced by the loaded fact rows. Resolution only ever narrows the id
    // set the ranking half consults (admissible rows, alert subjects and
    // withdrawn-enrichment rows are all subsets of the loaded facts), so the
    // off-lock half observes exactly the same lookup results with zero SQL.
    let mut ids_needed: Vec<String> = Vec::new();
    for fact in &facts {
        ids_needed.push(fact.subject_entity_id.clone());
        ids_needed.extend(fact.object_entity_id.iter().cloned());
    }
    ids_needed.sort();
    ids_needed.dedup();
    let names = entity_names(store, &ids_needed)?;
    let mut aliases: HashMap<String, Vec<String>> = HashMap::new();
    for chunk in ids_needed.chunks(500) {
        let marks = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!("SELECT entity_id, alias_norm FROM entity_aliases WHERE entity_id IN ({marks})");
        let mut stmt = store.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (id, alias) = row?;
            aliases.entry(id).or_default().push(alias);
        }
    }
    let fact_bias = super::feedback::fact_biases(store, caller_projects, scope)?;
    let fact_dense_allowed = store.fact_embedding_space_matches_active();
    Ok(FactSearchSnapshot {
        query: query.to_string(),
        as_of: as_of.to_string(),
        scope: scope.to_string(),
        as_of_epoch,
        include_archived,
        caller_projects: caller_projects.to_vec(),
        facts,
        eligible,
        sql,
        edge_snapshot,
        scans_after_sql,
        query_terms: query_terms.iter().cloned().collect(),
        query_tokens,
        entity_hit_ids,
        secondary_entity_hit_ids,
        fts_rows,
        names,
        aliases,
        fact_bias,
        fact_dense_allowed,
    })
}

impl FactSearchSnapshot {
    /// Neural ranking half: query embedding, cached projected visible-tag
    /// dense embeddings and MiniLM reranking. Performs no store access, so it
    /// is safe to run outside the store mutex (or off the async executor
    /// entirely).
    pub fn rank(self, top_k: usize) -> Result<FactSearchResponse, StoreError> {
        self.rank_with_options(top_k, false)
    }

    /// Ranking with the M4-C opt-in aggregation surface. Default callers use
    /// `rank` — zero aggregation work, byte-identical response.
    pub fn rank_with_options(mut self, top_k: usize, include_aggregations: bool) -> Result<FactSearchResponse, StoreError> {
    // Off-lock truth resolution over the pre-acquired SQL snapshot — pure
    // in-memory computation, bit-identical to the historical under-lock
    // pipeline, followed by the same admissibility and lexical scoring the
    // constructor used to perform under the lock.
    let as_of_epoch = self.as_of_epoch;
    let scope_owned = self.scope.clone();
    let edge_view = self.edge_snapshot.eligible(&self.eligible);
    let truth = super::truth::resolve_truth_from_snapshot_parts(
        &self.sql, &mut self.facts, &self.eligible, as_of_epoch, &self.scope, &edge_view,
        &super::truth::ClosureArtifacts::complete(), self.scans_after_sql,
    )?;
    let truth_completeness = truth.completeness;
    let assertion_readout = truth.readout;
    let alert_pairs = truth.alert_pairs;
    let belief_rows = truth.beliefs;
    let recheck_causes = truth.recheck_causes;
    let include_archived = self.include_archived;
    let query_terms: HashSet<String> = self.query_terms.iter().cloned().collect();
    let facts_owned = std::mem::take(&mut self.facts);
    let facts = &facts_owned;

    // Display admissibility is narrower than belief-state admissibility: it
    // applies staleness and, for caller-home projects only, the project-local
    // entity constraint. Entity IDs and aliases are deliberately project-local,
    // so they are a precision constraint only where the caller owns that
    // identity namespace. They must never be a hard visibility constraint for
    // a foreign-project fact whose Tier-1 support was explicitly shared and is
    // already caller-visible; otherwise an unrelated same-name local entity
    // (or alias) can hide legitimate cross-project memory. Foreign-project
    // entity matches remain ranking evidence through normal fact text recall,
    // never an authorization decision.
    let constrain_to_mentioned_entities = !self.entity_hit_ids.is_empty();
    let query_content_terms: HashSet<String> = self.query.to_ascii_lowercase().split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| w.len() >= 3).map(str::to_string).collect();
    let mut admissible_set = HashSet::new();
    for row in &belief_rows {
        let fact = &facts[row.fact_idx];
        if !temporally_visible(fact, as_of_epoch, include_archived) {
            continue;
        }
        if matches!(fact.status.as_str(), "needs_recheck" | "stale_dependency" | "retracted") && !include_archived {
            continue;
        }
        let caller_home_fact = self.caller_projects.iter().any(|project| project == &fact.project);
        let entity_matched = self.entity_hit_ids.contains(&fact.subject_entity_id)
            || fact.object_entity_id.as_ref().is_some_and(|id| self.entity_hit_ids.contains(id))
            || self.secondary_entity_hit_ids.contains(&fact.subject_entity_id)
            || fact.object_entity_id.as_ref().is_some_and(|id| self.secondary_entity_hit_ids.contains(id));
        // Entity identity remains a precision filter only when the fact text
        // itself has no lexical overlap with the query. The object-text rescue
        // keeps values such as "olive oil at Costco" discoverable even when no
        // object entity row exists; unrelated same-subject facts do not crowd
        // out the asked slot.
        let object_lc = fact.object_text.to_ascii_lowercase();
        let object_overlap = query_content_terms.iter().any(|t| object_lc.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| w == t));
        if constrain_to_mentioned_entities && caller_home_fact && !entity_matched && !object_overlap {
            continue;
        }
        admissible_set.insert(fact.fact_id.clone());
    }
    let admissible = &admissible_set;

    let mut scores: HashMap<String, f64> = HashMap::new();
    for fact in facts {
        if !admissible.contains(&fact.fact_id) {
            continue;
        }
        if self.entity_hit_ids.contains(&fact.subject_entity_id)
            || fact.object_entity_id.as_ref().is_some_and(|id| self.entity_hit_ids.contains(id))
        {
            *scores.entry(fact.fact_id.clone()).or_insert(0.0) += 100.0;
        } else if self.secondary_entity_hit_ids.contains(&fact.subject_entity_id)
            || fact.object_entity_id.as_ref().is_some_and(|id| self.secondary_entity_hit_ids.contains(id))
        {
            *scores.entry(fact.fact_id.clone()).or_insert(0.0) += 50.0;
        }
        // Exact object-text mention is a deterministic precision feature. BM25
        // is intentionally an OR recall mechanism, so without this signal a
        // query naming one value can be crowded out by structurally identical
        // facts that merely share subject/predicate.
        if phrase_contained(&self.query_tokens, &phrase_tokens(&fact.object_text)) {
            *scores.entry(fact.fact_id.clone()).or_insert(0.0) += 60.0;
        }
    }

    // Caller-visible tag recall. Tags are revision-scoped provenance rather
    // than invariant fact content, so they are scored here over the visible
    // projection produced by belief resolution — never baked into the durable
    // FTS row. A revoked contributing revision withdraws its tag from lexical
    // retrieval exactly as it withdraws it from display. Compound tags match
    // both as wholes and as stemmed parts, symmetric with stemmed query terms.
    if !query_terms.is_empty() {
        for row in &belief_rows {
            let fact = &facts[row.fact_idx];
            if !admissible.contains(&fact.fact_id) || row.tags.is_empty() {
                continue;
            }
            let matched_tags = row
                .tags
                .iter()
                .filter(|tag| {
                    let mut tokens: Vec<&str> = tag.split('_').collect();
                    tokens.push(tag.as_str());
                    tokens.iter().any(|token| {
                        let stemmed = crate::search::stem_token(token);
                        query_terms.contains(&stemmed)
                    })
                })
                .count();
            if matched_tags > 0 {
                *scores.entry(fact.fact_id.clone()).or_insert(0.0) += 20.0 + matched_tags as f64 * 4.0;
            }
        }
    }

    // BM25 recall over the pre-loaded ordered FTS rows: the admissibility
    // filter is exactly the historical one — the first 64 admissible matches
    // in emitted order score identically. A withdrawn object enrichment
    // leaves the revoked entity name baked into the durable FTS row: that
    // stale hit must never recall the fact, so withdrawn rows are excluded
    // here and scored against projected content below instead.
    if !query_terms.is_empty() {
        let mut rank = 0usize;
        for (fact_id, bm) in &self.fts_rows {
            if !admissible.contains(fact_id) {
                continue;
            }
            if assertion_readout
                .facts
                .get(fact_id)
                .is_some_and(|projection| projection.object_enrichment_withdrawn)
            {
                continue;
            }
            *scores.entry(fact_id.clone()).or_insert(0.0) +=
                20.0 + (64.0 - rank as f64) / 64.0 - bm.min(0.0) * 0.001;
            rank += 1;
            if rank == 64 {
                break;
            }
        }
    }

    // Withdrawn-enrichment rows were excluded from stale facts_fts recall
    // above. Score them lexically against exactly their caller-visible
    // projected content — subject display name, predicate, object text,
    // projected object-entity display name, scope and visible aliases — so
    // the surviving literal fact stays discoverable through the evidence
    // that actually grounds it while the revoked entity name pulls nothing.
    if !query_terms.is_empty() {
        let withdrawn: Vec<&FactRow> = belief_rows
            .iter()
            .filter(|row| admissible.contains(&facts[row.fact_idx].fact_id))
            .map(|row| &facts[row.fact_idx])
            .filter(|fact| {
                assertion_readout
                    .facts
                    .get(&fact.fact_id)
                    .is_some_and(|projection| projection.object_enrichment_withdrawn)
            })
            .collect();
        for fact in withdrawn {
            let mut content: Vec<String> = vec![
                self.names.get(&fact.subject_entity_id).cloned().unwrap_or_default(),
                fact.predicate.replace('_', " "),
                fact.object_text.clone(),
                fact.scope.clone(),
            ];
            if let Some(id) = fact.object_entity_id.as_deref() {
                content.push(self.names.get(id).cloned().unwrap_or_default());
            }
            for id in std::iter::once(&fact.subject_entity_id).chain(fact.object_entity_id.iter()) {
                content.extend(self.aliases.get(id).cloned().unwrap_or_default());
            }
            let stems: HashSet<String> = content
                .iter()
                .flat_map(|piece| phrase_tokens(piece))
                .map(|token| crate::search::stem_token(&token))
                .collect();
            let matched = query_terms.iter().filter(|term| stems.contains(*term)).count();
            if matched > 0 {
                *scores.entry(fact.fact_id.clone()).or_insert(0.0) += 20.0 + matched as f64 * 2.0;
            }
        }
    }

    let rows: Vec<OwnedVisibleRow> = belief_rows
        .iter()
        .map(|row| OwnedVisibleRow {
            fact_idx: row.fact_idx,
            tags: row.tags.clone(),
            citations: row.citations.clone(),
            asserted_at: row.asserted_at.clone(),
            object_enrichment_withdrawn: assertion_readout
                .facts
                .get(&facts[row.fact_idx].fact_id)
                .is_some_and(|projection| projection.object_enrichment_withdrawn),
        })
        .collect();

    let query = self.query.as_str();
    let entity_hit_ids = &self.entity_hit_ids;
    let secondary_entity_hit_ids = &self.secondary_entity_hit_ids;
    let scope = scope_owned.as_str();

    // Optional dense recall. Cosine contributes ranking evidence, never
    // visibility. The dense shortlist is likewise drawn only after the support
    // eligibility filter, so private dense neighbors cannot crowd out visible
    // facts before take(24).
    let facts_embed_timer = crate::profiling::timer(crate::profiling::Stage::FactsEmbed);
    let facts_qv = if self.fact_dense_allowed {
        crate::embed::embed_query(query)
    } else {
        None
    };
    drop(facts_embed_timer);
    let fact_plan = crate::search::plan::plan_query_with_embedding(query, top_k, facts_qv.as_deref());
    let mut dense = Vec::new();
    if let Some(qv) = facts_qv.as_deref() {
        // The durable embedding is computed over the durable union of tags.
        // It is reusable verbatim only when the caller-visible projection is
        // that same union — the overwhelmingly common case. When a revoked or
        // hidden revision withdraws a contributed tag, the stored vector would
        // leak the withdrawn tag into dense retrieval, so the caller-visible
        // semantic text is embedded on the fly instead. Unavailable inference
        // simply contributes no dense evidence for those rows.
        let mut needs_visible_vector: Vec<(&FactRow, Vec<String>)> = Vec::new();
        for row in &rows {
            let fact = &facts[row.fact_idx];
            if !admissible.contains(&fact.fact_id) || fact.staleness_tier != "hot" {
                continue;
            }
            // The durable union embedding is reusable only when the visible
            // projection IS the durable union — same tags AND same object
            // enrichment. A withdrawn enrichment (revoked object-entity
            // assertion) leaves the revoked entity's name baked into the
            // stored vector, so the row embeds its projected text instead.
            if row.tags == fact.tags && !row.object_enrichment_withdrawn {
                if let Some(blob) = fact.embedding.as_deref() {
                    let sim = crate::embed::dot_le_bytes(qv, blob);
                    if sim > DENSE_RECALL_MIN_SIM {
                        dense.push((fact.fact_id.clone(), sim));
                    }
                }
            } else {
                needs_visible_vector.push((fact, row.tags.clone()));
            }
        }
        if !needs_visible_vector.is_empty() {
            let names = &self.names;
            let texts: Vec<String> = needs_visible_vector
                .iter()
                .map(|(fact, tags)| {
                    let subject = names.get(&fact.subject_entity_id).cloned().unwrap_or_default();
                    let object_entity = fact
                        .object_entity_id
                        .as_deref()
                        .and_then(|id| names.get(id))
                        .cloned()
                        .unwrap_or_default();
                    super::index::canonical_fact_semantic_text(&subject, &fact.predicate, &fact.object_text, &object_entity, tags)
                })
                .collect();
            if let Some(vectors) = super::cache::cached_projected_fact_embeddings(&texts) {
                if vectors.len() == needs_visible_vector.len() {
                    for ((fact, _), vector) in needs_visible_vector.iter().zip(vectors.iter()) {
                        let sim = crate::embed::dot(qv, vector);
                        if sim > DENSE_RECALL_MIN_SIM {
                            dense.push((fact.fact_id.clone(), sim));
                        }
                    }
                }
            }
        }
        dense.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        for (rank, (fact_id, sim)) in dense.iter().take(24).enumerate() {
            *scores.entry(fact_id.clone()).or_insert(0.0) += *sim as f64 * 18.0 + (24.0 - rank as f64) / 6.0;
        }
    }

    // Intent-conditioned routing is a soft ordering signal only. It runs after
    // visibility/belief-state admissibility has been fixed and before the
    // top-20 neural shortlist, so it can diversify which visible facts reach
    // MiniLM but can never resurrect hidden, stale, unsupported or superseded
    // rows. The constants are deliberately modest relative to entity (+100),
    // exact-object (+60), lexical (roughly +20) and CE (20x) evidence.
    if fact_plan.intent == crate::search::plan::QueryIntent::PreferenceInference && !entity_hit_ids.is_empty() {
        for fact in facts.iter().filter(|f| admissible.contains(&f.fact_id)) {
            let entity_matched = entity_hit_ids.contains(&fact.subject_entity_id)
                || fact.object_entity_id.as_ref().is_some_and(|id| entity_hit_ids.contains(id))
                || secondary_entity_hit_ids.contains(&fact.subject_entity_id)
                || fact.object_entity_id.as_ref().is_some_and(|id| secondary_entity_hit_ids.contains(id));
            if entity_matched && preference_profile_fact(fact) {
                *scores.entry(fact.fact_id.clone()).or_insert(0.0) += 4.0;
            }
        }
    }
    if fact_plan.intent == crate::search::plan::QueryIntent::CurrentState {
        for fact in facts.iter().filter(|f| admissible.contains(&f.fact_id)) {
            if fact.status == "active" && fact.slot_cardinality == "single" {
                *scores.entry(fact.fact_id.clone()).or_insert(0.0) += 4.0;
            }
        }
    }

    let mut visible = Vec::new();
    #[derive(Default)]
    struct Slot {
        first: Option<String>,
        distinct: bool,
        recalled: bool,
    }
    // Evaluate every eligible mate, including archived and non-recalled
    // contradictions, before the display or neural shortlist is truncated.
    // Four-column slot identity: unscoped reads distinguish scope exactly
    // (cross-scope leakage prevention); scoped reads intentionally merge
    // scopes because a scoped correction overlays the unscoped base belief.
    let mut slots = HashMap::<(&str, &str, &str, &str), Slot>::new();
    for row in &rows {
        let fact = &facts[row.fact_idx];
        let score = scores.get(&fact.fact_id);
        if let Some(score) = score {
            visible.push((fact, *score, row));
        }
        if fact.slot_cardinality != "single" || !matches!(fact.status.as_str(), "active" | "conflicted") {
            continue;
        }
        let key = (
            fact.project.as_str(),
            fact.subject_entity_id.as_str(),
            fact.predicate.as_str(),
            super::aggregate::read_scope_lane(scope, &fact.scope),
        );
        let slot = slots.entry(key).or_default();
        let identity = object_identity_key(fact.object_entity_id.as_deref(), &fact.object_text);
        slot.recalled |= score.is_some();
        if let Some(first) = &slot.first {
            slot.distinct |= first != &identity;
        } else {
            slot.first = Some(identity);
        }
    }
    let conflict = slots.values().any(|slot| slot.recalled && slot.distinct)
        || visible.iter().any(|(fact, _, _)| fact.status == "conflicted");

    let mut ranked_len = visible.len();
    if crate::rerank::available() && !visible.is_empty() {
        // Choose the top scored candidates before neural reranking. The row
        // order at this point is fact_id order, not relevance order.
        visible.sort_by(|a, b| {
            b.1.total_cmp(&a.1)
                .then(b.0.valid_from_epoch.cmp(&a.0.valid_from_epoch))
                .then(a.0.fact_id.cmp(&b.0.fact_id))
        });
        let top_n = visible.len().min(20);
        // Keep 14 combined-score leaders and fill six slots with the best
        // remaining dense matches. Backfill from combined order if needed.
        let mut next = 14;
        for (id, _) in dense.iter().take(24) {
            if next >= top_n { break; }
            if let Some(pos) = visible[next..].iter().position(|v| &v.0.fact_id == id) {
                visible[next..=next + pos].rotate_right(1);
                next += 1;
            }
        }
        let names = &self.names;
        let ranked: Vec<(usize, String)> = visible
            .iter()
            .take(top_n)
            .enumerate()
            .map(|(i, (fact, _, row))| {
                let subject_name = names.get(&fact.subject_entity_id).cloned().unwrap_or_else(|| fact.subject_entity_id.clone());
                let text = format!("{} {} {} [{}] ({})", subject_name, fact.predicate.replace('_', " "), fact.object_text, row.tags.join(" "), fact.valid_from);
                (i, text)
            })
            .collect();
        let passages: Vec<String> = ranked.iter().map(|(_, t)| t.clone()).collect();
        crate::profiling::record_facts_rerank_candidates(passages.len());
        let facts_rerank_timer = crate::profiling::timer(crate::profiling::Stage::FactsRerank);
        let scores_ce_opt = crate::rerank::score_batch_facts(query, &passages);
        drop(facts_rerank_timer);
        if let Some(scores_ce) = scores_ce_opt.filter(|scores| scores.len() == top_n) {
            // MiniLM logits can be negative. Unscored candidates are only
            // backfill; an implicit zero logit must not beat the shortlist.
            ranked_len = top_n;
            for ((i, _), ce) in ranked.iter().zip(scores_ce.iter()) {
                if let Some(row) = visible.get_mut(*i) {
                    row.1 += (*ce as f64) * 20.0;
                }
            }
        }
    }

    // Ranking feedback is a strictly bounded tie-breaker: it shifts the final
    // ordering score by at most +/-4.5 among facts that belief resolution
    // already admitted. It can never resurrect a revoked, hidden, superseded
    // or ungrounded row (admissibility was fixed before scoring), never hide
    // a conflict (conflict detection ran on pre-feedback rows) and never
    // alter the truth content of a hit.
    for (fact, score, _) in visible.iter_mut() {
        if let Some(bias) = self.fact_bias.get(&fact.fact_id) {
            *score += bias;
        }
    }

    visible[..ranked_len].sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then(b.0.valid_from_epoch.cmp(&a.0.valid_from_epoch))
            .then(a.0.fact_id.cmp(&b.0.fact_id))
    });

    // M4-C pre-display-cap operand capture: the aggregation surface describes
    // every query-matched surviving effective fact — NEVER the raw facts table,
    // and never only the top_k display slice. Membership is EXACT with respect
    // to lexical recall: the BM25 ranking cap (rank == 64) limits score
    // contributions only, never aggregation membership — every admissible,
    // non-withdrawn FTS hit enters the candidate set, so 65 or 128 matching
    // episodes aggregate (and honestly truncate) instead of silently dropping
    // episodes beyond the ranking cap. Citations come from the visible
    // projection exactly as displayed; ungrounded rows drop out in assembly.
    let aggregations = if include_aggregations {
        let names = &self.names;
        // Exact lexical membership independent of the ranking caps: every
        // admissible non-withdrawn fts_rows hit is query-matched, whether or
        // not its rank survived the score-capped loop above.
        let mut matched_ids: std::collections::HashSet<&str> = scores.keys().map(String::as_str).collect();
        for (fact_id, _) in &self.fts_rows {
            if !admissible.contains(fact_id) {
                continue;
            }
            if assertion_readout
                .facts
                .get(fact_id)
                .is_some_and(|projection| projection.object_enrichment_withdrawn)
            {
                continue;
            }
            matched_ids.insert(fact_id.as_str());
        }
        let mut candidates: Vec<super::aggregate::OperandRef> = Vec::new();
        for row in &rows {
            let fact = &facts[row.fact_idx];
            if !matched_ids.contains(fact.fact_id.as_str()) {
                continue;
            }
            // A single-cardinality fact whose slot holds distinct object
            // values fails closed in aggregations exactly like the
            // response-level conflicting_evidence status — even when the
            // conflicting mate itself was not recalled by this query.
            let slot_conflicted = if fact.slot_cardinality == "single" {
                let key = (
                    fact.project.as_str(),
                    fact.subject_entity_id.as_str(),
                    fact.predicate.as_str(),
                    super::aggregate::read_scope_lane(scope, &fact.scope),
                );
                slots.get(&key).is_some_and(|s| s.distinct)
            } else {
                false
            };
            // Surviving-assertion object projection (S1): the operand text
            // is what the SURVIVING evidence grounds, never the write-time
            // merged text — so a legacy row merged from milliwatts and
            // megawatts projects megawatts exactly once the milliwatt
            // assertion is revoked, and while both survive it fails closed.
            let projection = assertion_readout.facts.get(&fact.fact_id);
            let projected_text = projection.and_then(|p| p.projected_object_text.as_deref());
            let ambiguous_measurement = projection.is_some_and(|p| p.measurement_ambiguous);
            candidates.push(super::aggregate::OperandRef {
                fact_id: fact.fact_id.as_str(),
                project: fact.project.as_str(),
                subject_entity_id: fact.subject_entity_id.as_str(),
                subject: names.get(&fact.subject_entity_id).map(String::as_str).unwrap_or(""),
                predicate: fact.predicate.as_str(),
                object_text: projected_text.unwrap_or(fact.object_text.as_str()),
                fact_semantics: fact.semantics(),
                status: fact.status.as_str(),
                valid_from: fact.valid_from.as_str(),
                scope: fact.scope.as_str(),
                slot_conflicted,
                ambiguous_measurement,
                citations: &row.citations,
            });
        }
        // Dense-recall overflow, group-scoped: the dense ranking cap (24)
        // never limits membership directly — but a same-group row visible
        // ONLY beyond the cap proves recall cut inside that logical group,
        // so its operand set may be incomplete and the group fails closed.
        // Unrelated dense neighbors in groups of their own are correctly
        // ignored (DENSE_RECALL_MIN_SIM pulls loosely related rows). The
        // present-group and id-index sets are built ONLY when overflow
        // rows can exist at all — zero allocation on lexical-only reads.
        let mut recall_overflow_groups: std::collections::HashSet<super::aggregate::GroupKey> = std::collections::HashSet::new();
        if dense.len() > 24 {
            let present_groups: std::collections::HashSet<super::aggregate::GroupKey> = candidates
                .iter()
                .map(|c| (c.project, c.subject_entity_id, super::aggregate::read_scope_lane(scope, c.scope), c.predicate, c.fact_semantics))
                .collect();
            let fact_by_id: std::collections::HashMap<&str, &crate::facts::FactRow> =
                facts.iter().map(|f| (f.fact_id.as_str(), f)).collect();
            for (fact_id, _) in dense.iter().skip(24) {
                if matched_ids.contains(fact_id.as_str()) {
                    continue;
                }
                if !admissible.contains(fact_id) {
                    continue;
                }
                if let Some(fact) = fact_by_id.get(fact_id.as_str()) {
                    let identity = super::aggregate::group_key(
                        &fact.project, &fact.subject_entity_id, scope, &fact.scope, &fact.predicate, fact.semantics(),
                    );
                    if present_groups.contains(&identity) {
                        recall_overflow_groups.insert(identity);
                    }
                }
            }
        }
        // Component-local degradation accounting: logical groups touched by
        // ANY degraded belief row — whether or not that row matched this
        // query — fail closed, while healthy disconnected groups keep their
        // exact summaries even when an unrelated subgraph exhausted the
        // truth-resolution budget.
        let mut degraded_groups: std::collections::HashSet<super::aggregate::GroupKey> = std::collections::HashSet::new();
        for row in &rows {
            let fact = &facts[row.fact_idx];
            if matches!(fact.status.as_str(), "needs_recheck" | "stale_dependency") || recheck_causes.contains_key(&fact.fact_id) {
                degraded_groups.insert(super::aggregate::group_key(
                    &fact.project, &fact.subject_entity_id, scope, &fact.scope, &fact.predicate, fact.semantics(),
                ));
            }
        }
        Some(super::aggregate::build_aggregation_report(candidates, truth_completeness, scope, &recall_overflow_groups, &degraded_groups))
    } else {
        None
    };

    let limit = top_k.clamp(1, 50);
    visible.truncate(limit);
    let names = &self.names;

    let hits: Vec<FactHit> = visible
        .into_iter()
        .map(|(fact, _, row)| FactHit {
            subject: names.get(&fact.subject_entity_id).cloned().unwrap_or_default(),
            predicate: fact.predicate.clone(),
            object: fact.object_text.clone(),
            slot_cardinality: fact.slot_cardinality.clone(),
            valid_from: fact.valid_from.clone(),
            asserted_at: row.asserted_at.clone(),
            valid_until: fact.valid_until.clone(),
            status: fact.status.clone(),
            staleness_tier: fact.staleness_tier.clone(),
            scope: fact.scope.clone(),
            claim_slot: fact.claim_slot.clone(),
            tags: row.tags.clone(),
            fact_id: fact.fact_id.clone(),
            citations: row.citations.clone(),
        })
        .collect();
    let status = if conflict {
        "conflicting_evidence"
    } else if hits.is_empty() {
        "insufficient_context"
    } else {
        "ok"
    };

    let alerts = super::alerts::match_stale_premise_alerts(
        &alert_pairs,
        query,
        &self.entity_hit_ids,
        &self.secondary_entity_hit_ids,
        &self.names,
    );

    Ok(FactSearchResponse {
        status: status.to_string(),
        query: query.to_string(),
        facts: hits,
        effective_time: self.as_of.clone(),
        stale_premise_alerts: alerts,
        aggregations,
    })
    }
}
