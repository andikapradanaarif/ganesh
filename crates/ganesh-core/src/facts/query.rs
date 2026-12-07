//! Read-side fact retrieval: deterministic recall over project-local entity
//! identity, derived BM25 text and optional dense vectors, followed by the
//! fail-closed temporal/support visibility filter.

use super::*;
use crate::store::{Store, StoreError};
use rusqlite::params;

fn phrase_tokens(text: &str) -> Vec<String> {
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

fn phrase_contained(haystack: &[String], needle: &[String]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

fn fts_query(terms: &[String]) -> String {
    terms
        .iter()
        .map(|t| format!("\"{}\"", t.replace('"', "")))
        .collect::<Vec<_>>()
        .join(" OR ")
}

fn load_all_facts(store: &Store) -> Result<Vec<FactRow>, StoreError> {
    // Fact visibility is deliberately support-derived rather than a second
    // fact-level audience/project policy. Recall therefore considers durable
    // rows globally; the authoritative filter below keeps exactly those with
    // a currently eligible Tier-1 support. This is what lets public or
    // explicitly shared evidence carry the derived fact — and makes loss of
    // that support withdraw it everywhere without deleting durable history.
    let sql = format!("SELECT {FACT_COLUMNS} FROM facts ORDER BY fact_id");
    let mut stmt = store.conn.prepare(&sql)?;
    let rows = stmt.query_map([], fact_from_row)?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

fn supports_by_fact(store: &Store, fact_ids: &[String]) -> Result<std::collections::HashMap<String, Vec<(String, String)>>, StoreError> {
    let mut out: std::collections::HashMap<String, Vec<(String, String)>> = std::collections::HashMap::new();
    if fact_ids.is_empty() {
        return Ok(out);
    }
    let marks = fact_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let sql = format!(
        "SELECT fs.fact_id, fs.passage_id, p.revision FROM fact_supports fs
         JOIN passages p ON p.id = fs.passage_id WHERE fs.fact_id IN ({marks})
         ORDER BY fs.fact_id, fs.passage_id"
    );
    let mut stmt = store.conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(fact_ids.iter()), |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
    })?;
    for row in rows {
        let (fact, passage, revision) = row?;
        out.entry(fact).or_default().push((passage, revision));
    }
    Ok(out)
}

fn citation_exists(store: &Store, passage_id: &str, token: &str) -> Result<bool, StoreError> {
    match store.conn.query_row(
        "SELECT 1 FROM citations WHERE passage_id = ?1 AND token = ?2",
        params![passage_id, token],
        |_| Ok(()),
    ) {
        Ok(()) => Ok(true),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn entity_names(store: &Store, ids: &[String]) -> Result<std::collections::HashMap<String, String>, StoreError> {
    let mut out = std::collections::HashMap::new();
    for id in ids {
        let name: String = store.conn.query_row(
            "SELECT canonical_name FROM entities WHERE entity_id = ?1",
            params![id],
            |row| row.get(0),
        )?;
        out.insert(id.clone(), name);
    }
    Ok(out)
}

/// Search durable facts without altering the frozen passage-retrieval
/// surface. Project containment is enforced first; support eligibility then
/// remains necessary for every returned fact, so revocation, supersession,
/// deletion, effective time and evidence scope withdraw memory fail-closed.
pub fn search_facts(
    store: &Store,
    caller_projects: &[String],
    query: &str,
    as_of: &str,
    scope: &str,
    include_archived: bool,
    top_k: usize,
) -> Result<FactSearchResponse, StoreError> {
    if !crate::types::valid_calendar_date(as_of) {
        return Err(invalid_fact(format!("as_of must be YYYY-MM-DD, got {as_of:?}")));
    }
    let as_of_epoch = unix_seconds_from_iso(as_of)
        .ok_or_else(|| invalid_fact(format!("as_of must be valid ISO chronology, got {as_of:?}")))?;
    let eligible = crate::store::eligible_revisions(store, caller_projects, as_of, scope)?;
    let facts = load_all_facts(store)?;
    let query_terms = crate::search::query_terms(query);
    let query_tokens = phrase_tokens(query);
    let mut scores: std::collections::HashMap<String, f64> = std::collections::HashMap::new();

    // Entity/alias recall. Exact contiguous token-phrase matching avoids both
    // substring false positives ("cat" in "concatenate") and any cross-project
    // alias leakage: entity rows outside caller projects are never loaded.
    let mut entity_hit_ids = std::collections::HashSet::new();
    if !caller_projects.is_empty() {
        let marks = caller_projects.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT entity_id, canonical_name FROM entities WHERE project IN ({marks})"
        );
        let mut stmt = store.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(caller_projects.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut entities: Vec<(String, String)> = rows.collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        let mut aliases: Vec<(String, String)> = Vec::new();
        let sql = format!(
            "SELECT entity_id, alias_norm FROM entity_aliases WHERE project IN ({marks})"
        );
        let mut stmt = store.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(caller_projects.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            aliases.push(row?);
        }
        drop(stmt);
        for (id, name) in entities.drain(..) {
            if phrase_contained(&query_tokens, &phrase_tokens(&name)) {
                entity_hit_ids.insert(id);
            }
        }
        for (id, alias) in aliases {
            if phrase_contained(&query_tokens, &phrase_tokens(&alias)) {
                entity_hit_ids.insert(id);
            }
        }
    }
    for fact in &facts {
        if entity_hit_ids.contains(&fact.subject_entity_id)
            || fact.object_entity_id.as_ref().is_some_and(|id| entity_hit_ids.contains(id))
        {
            *scores.entry(fact.fact_id.clone()).or_insert(0.0) += 100.0;
        }
        // Exact object-text mention is a deterministic precision feature. BM25
        // is intentionally an OR recall mechanism, so without this signal a
        // query naming one value ("event-0049") can be crowded out by dozens of
        // structurally identical facts that merely share subject/predicate.
        if phrase_contained(&query_tokens, &phrase_tokens(&fact.object_text)) {
            *scores.entry(fact.fact_id.clone()).or_insert(0.0) += 60.0;
        }
    }

    // BM25 recall over the derived fact index. FTS supplies recall only;
    // canonical visibility filtering below is authoritative.
    if !query_terms.is_empty() {
        let q = fts_query(&query_terms);
        if let Ok(mut stmt) = store.conn.prepare(
            "SELECT fact_id, bm25(facts_fts) AS score FROM facts_fts WHERE facts_fts MATCH ?1 ORDER BY score ASC, fact_id ASC LIMIT 64",
        ) {
            if let Ok(rows) = stmt.query_map(params![q], |row| Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))) {
                for (rank, row) in rows.enumerate() {
                    let (fact_id, bm) = row?;
                    *scores.entry(fact_id).or_insert(0.0) += 20.0 + (64.0 - rank as f64) / 64.0 - bm.min(0.0) * 0.001;
                }
            }
        }
    }

    // Optional dense recall. Cosine contributes ranking evidence, never
    // visibility: the support filter below is applied to every candidate.
    if let Some(qv) = crate::embed::embed_query(query) {
        let mut dense: Vec<(String, f32)> = Vec::new();
        for fact in facts.iter().filter(|f| f.staleness_tier == "hot") {
            if let Some(v) = fact.embedding.as_deref().and_then(decode_vector) {
                let sim = crate::embed::dot(&qv, &v);
                if sim > 0.15 {
                    dense.push((fact.fact_id.clone(), sim));
                }
            }
        }
        dense.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        for (rank, (fact_id, sim)) in dense.into_iter().take(24).enumerate() {
            *scores.entry(fact_id).or_insert(0.0) += sim as f64 * 8.0 + (24.0 - rank as f64) / 24.0;
        }
    }

    let mut candidates: Vec<(FactRow, f64)> = Vec::new();
    let constrain_to_mentioned_entities = !entity_hit_ids.is_empty();
    for fact in facts {
        if constrain_to_mentioned_entities
            && !entity_hit_ids.contains(&fact.subject_entity_id)
            && !fact.object_entity_id.as_ref().is_some_and(|id| entity_hit_ids.contains(id))
        {
            // A query that names a known entity is about that entity. Dense
            // recall is deliberately broad and would otherwise import
            // structurally similar facts about other people — including an
            // unrelated conflicted pair — into both the result set and its
            // conflict status.
            continue;
        }
        let Some(score) = scores.get(&fact.fact_id).copied() else { continue };
        if fact.valid_from_epoch > as_of_epoch {
            continue;
        }
        if let Some(until) = fact.valid_until_epoch {
            if as_of_epoch >= until {
                continue;
            }
        }
        let historical_valid_archived = fact.staleness_tier == "archived"
            && fact.valid_until_epoch.is_some_and(|until| as_of_epoch < until);
        if !include_archived && fact.staleness_tier != "hot" && !historical_valid_archived {
            continue;
        }
        candidates.push((fact, score));
    }

    let fact_ids: Vec<String> = candidates.iter().map(|(f, _)| f.fact_id.clone()).collect();
    let supports = supports_by_fact(store, &fact_ids)?;
    let mut names_needed = Vec::new();
    let mut visible: Vec<(FactRow, f64, Vec<String>)> = Vec::new();
    for (fact, score) in candidates {
        let mut citations = Vec::new();
        if let Some(rows) = supports.get(&fact.fact_id) {
            for (passage, revision) in rows {
                if eligible.contains_key(revision) {
                    let token = crate::citation::token_for(passage);
                    if citation_exists(store, passage, &token)? && !citations.contains(&token) {
                        citations.push(token);
                    }
                }
            }
        }
        if citations.is_empty() {
            // Fail closed: no currently eligible Tier-1 support means the
            // durable fact is invisible regardless of lexical or dense score.
            continue;
        }
        names_needed.push(fact.subject_entity_id.clone());
        visible.push((fact, score, citations));
    }
    names_needed.sort();
    names_needed.dedup();
    let names = entity_names(store, &names_needed)?;

    visible.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then(b.0.valid_from_epoch.cmp(&a.0.valid_from_epoch))
            .then(a.0.fact_id.cmp(&b.0.fact_id))
    });
    let limit = top_k.clamp(1, 50);
    visible.truncate(limit);

    let mut conflict = false;
    for i in 0..visible.len() {
        for j in i + 1..visible.len() {
            let a = &visible[i].0;
            let b = &visible[j].0;
            if a.slot_cardinality == "single"
                && b.slot_cardinality == "single"
                && a.claim_slot == b.claim_slot
                && matches!(a.status.as_str(), "active" | "conflicted")
                && matches!(b.status.as_str(), "active" | "conflicted")
                && normalize_object_text(&a.object_text) != normalize_object_text(&b.object_text)
            {
                conflict = true;
            }
        }
    }

    let hits: Vec<FactHit> = visible
        .into_iter()
        .map(|(fact, _, citations)| FactHit {
            subject: names.get(&fact.subject_entity_id).cloned().unwrap_or_default(),
            predicate: fact.predicate,
            object: fact.object_text,
            slot_cardinality: fact.slot_cardinality,
            valid_from: fact.valid_from,
            valid_until: fact.valid_until,
            status: fact.status,
            staleness_tier: fact.staleness_tier,
            scope: fact.scope,
            claim_slot: fact.claim_slot,
            fact_id: fact.fact_id,
            citations,
        })
        .collect();
    let status = if conflict {
        "conflicting_evidence"
    } else if hits.is_empty() {
        "insufficient_context"
    } else {
        "ok"
    };
    Ok(FactSearchResponse {
        status: status.to_string(),
        query: query.to_string(),
        facts: hits,
        effective_time: as_of.to_string(),
    })
}
