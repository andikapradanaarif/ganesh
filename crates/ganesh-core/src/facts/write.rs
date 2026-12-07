//! Write-side fact and entity engine. Every mutation is transactional with
//! its grounding rows, derived FTS row, embedding and audit event; invalid or
//! ungrounded writes fail closed and roll back.

use super::*;
use crate::store::{Store, StoreError};
use rusqlite::{params, Connection};
use super::ground::validate_supports;

fn display_name(name: &str) -> String {
    name.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn validate_project(project: &str) -> Result<(), StoreError> {
    if project.trim().is_empty() || crate::store::project_name_invalid(project) {
        return Err(invalid_fact(format!("project name {project:?} is empty or contains a comma")));
    }
    Ok(())
}

fn alias_inputs(canonical: &str, aliases: &[String]) -> Result<Vec<(String, String)>, StoreError> {
    let mut out = Vec::new();
    for raw in std::iter::once(&canonical.to_string()).chain(aliases.iter()) {
        let display = display_name(raw);
        let norm = normalize_entity_key(&display);
        if norm.is_empty() {
            return Err(invalid_fact("entity names and aliases must be non-empty"));
        }
        if !out.iter().any(|(_, n)| *n == norm) {
            out.push((display, norm));
        }
    }
    Ok(out)
}

/// Resolve or create one project-local entity, registering any supplied
/// aliases atomically. Alias lookup is project-filtered unconditionally: an
/// alias in another project is invisible and can never redirect identity.
pub fn resolve_or_create_entity(
    store: &mut Store,
    project: &str,
    canonical_name: &str,
    aliases: &[String],
    entity_kind: &str,
) -> Result<String, StoreError> {
    validate_project(project)?;
    let tx = store.conn.transaction()?;
    let id = resolve_or_create_entity_tx(&tx, project, canonical_name, aliases, entity_kind)?;
    tx.commit()?;
    store.note_content_mutation();
    Ok(id)
}

pub(crate) fn resolve_or_create_entity_tx(
    conn: &Connection,
    project: &str,
    canonical_name: &str,
    aliases: &[String],
    entity_kind: &str,
) -> Result<String, StoreError> {
    validate_project(project)?;
    let display = display_name(canonical_name);
    let canonical_norm = normalize_entity_key(&display);
    if canonical_norm.is_empty() {
        return Err(invalid_fact("canonical entity name must be non-empty"));
    }
    let alias_rows = alias_inputs(&display, aliases)?;
    let kind = {
        let k = display_name(entity_kind);
        if k.is_empty() { "other".to_string() } else { k }
    };

    // Canonical-name identity is normalized in Rust because SQLite lower()
    // is ASCII-only and because trailing/case differences must not fork an
    // entity merely through UNIQUE() byte comparison.
    let mut canonical_matches = Vec::new();
    {
        let mut stmt = conn.prepare("SELECT entity_id, canonical_name FROM entities WHERE project = ?1")?;
        let rows = stmt.query_map(params![project], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (id, name) = row?;
            if normalize_entity_key(&name) == canonical_norm {
                canonical_matches.push(id);
            }
        }
    }
    canonical_matches.sort();
    canonical_matches.dedup();

    let mut alias_matches = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT entity_id FROM entity_aliases WHERE project = ?1 AND alias_norm = ?2 ORDER BY entity_id",
        )?;
        let rows = stmt.query_map(params![project, canonical_norm], |row| row.get::<_, String>(0))?;
        for row in rows {
            alias_matches.push(row?);
        }
    }

    let entity_id = if let Some(id) = canonical_matches.first() {
        id.clone()
    } else if alias_matches.len() == 1 {
        alias_matches[0].clone()
    } else if alias_matches.len() > 1 {
        return Err(invalid_fact(format!(
            "alias {display:?} is ambiguous within project {project:?}; use the canonical entity name"
        )));
    } else {
        let id = entity_id_for(project, &canonical_norm);
        let now = crate::types::now_rfc3339();
        conn.execute(
            "INSERT INTO entities (entity_id, project, canonical_name, entity_kind, first_seen_at, last_seen_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            params![id, project, display, kind, now],
        )?;
        id
    };

    let now = crate::types::now_rfc3339();
    conn.execute(
        "UPDATE entities SET last_seen_at = ?2 WHERE entity_id = ?1",
        params![entity_id, now],
    )?;
    for (_, norm) in alias_rows {
        conn.execute(
            "INSERT OR IGNORE INTO entity_aliases (entity_id, project, alias_norm) VALUES (?1, ?2, ?3)",
            params![entity_id, project, norm],
        )?;
    }
    Ok(entity_id)
}

fn support_set_tx(conn: &Connection, fact_id: &str) -> Result<Vec<(String, i64, i64, String)>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT passage_id, span_start, span_end, span_digest FROM fact_supports WHERE fact_id = ?1
         ORDER BY passage_id, span_start, span_end",
    )?;
    let rows = stmt.query_map(params![fact_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?, row.get::<_, String>(3)?))
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

fn normalized_input_supports(spec: &FactWriteSpec) -> Vec<(String, i64, i64, String)> {
    let mut v: Vec<(String, i64, i64, String)> = spec
        .supports
        .iter()
        .map(|s| (s.passage_id.clone(), s.span_start as i64, s.span_end as i64, s.span_digest.clone()))
        .collect();
    v.sort();
    v.dedup();
    v
}

fn load_fact_tx(conn: &Connection, fact_id: &str) -> Result<Option<FactRow>, StoreError> {
    let sql = format!("SELECT {FACT_COLUMNS} FROM facts WHERE fact_id = ?1");
    match conn.query_row(&sql, params![fact_id], fact_from_row) {
        Ok(row) => Ok(Some(row)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn load_fact_by_key_tx(conn: &Connection, idempotency_key: &str) -> Result<Option<FactRow>, StoreError> {
    let sql = format!("SELECT {FACT_COLUMNS} FROM facts WHERE idempotency_key = ?1");
    match conn.query_row(&sql, params![idempotency_key], fact_from_row) {
        Ok(row) => Ok(Some(row)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn same_fact_identity(row: &FactRow, spec: &FactWriteSpec, subject_id: &str, object_id: Option<&str>) -> bool {
    row.project == spec.project
        && row.scope == spec.scope
        && row.subject_entity_id == subject_id
        && row.predicate == spec.predicate
        && row.object_text == spec.object_text
        && row.object_entity_id.as_deref() == object_id
        && row.slot_cardinality == spec.slot_cardinality
        && row.valid_from == spec.valid_from.as_deref().unwrap_or(&row.valid_from)
        && row.authority == spec.authority
        && row.extractor_id == spec.extractor_id
}

pub(crate) fn fact_text_tx(conn: &Connection, fact_id: &str) -> Result<(String, String), StoreError> {
    let row = load_fact_tx(conn, fact_id)?.ok_or_else(|| invalid_fact(format!("fact {fact_id} disappeared during indexing")))?;
    let entity_name = |id: &str| -> Result<String, StoreError> {
        conn.query_row(
            "SELECT canonical_name FROM entities WHERE entity_id = ?1",
            params![id],
            |r| r.get::<_, String>(0),
        )
        .map_err(StoreError::from)
    };
    let subject = entity_name(&row.subject_entity_id)?;
    let object_entity = match row.object_entity_id.as_deref() {
        Some(id) => entity_name(id)?,
        None => String::new(),
    };
    let mut aliases = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT alias_norm FROM entity_aliases WHERE project = ?1 AND entity_id IN (?2, ?3) ORDER BY alias_norm",
        )?;
        let object_id = row.object_entity_id.clone().unwrap_or_default();
        let rows = stmt.query_map(params![row.project, row.subject_entity_id, object_id], |r| r.get::<_, String>(0))?;
        for a in rows {
            let a = a?;
            if !aliases.contains(&a) {
                aliases.push(a);
            }
        }
    }
    let lexical = format!(
        "{} {} {} {} {} {}",
        subject,
        row.predicate,
        row.object_text,
        object_entity,
        row.scope,
        aliases.join(" ")
    );
    let semantic = if object_entity.is_empty() {
        format!("{} {} {}", subject, row.predicate.replace('_', " "), row.object_text)
    } else {
        format!("{} {} {} ({})", subject, row.predicate.replace('_', " "), row.object_text, object_entity)
    };
    Ok((lexical, semantic))
}

pub(crate) fn refresh_fact_index_tx(conn: &Connection, fact_id: &str) -> Result<(), StoreError> {
    let (lexical, _) = fact_text_tx(conn, fact_id)?;
    let index_text = crate::search::stemmed_index_text("", "", &lexical);
    conn.execute("DELETE FROM facts_fts WHERE fact_id = ?1", params![fact_id])?;
    conn.execute(
        "INSERT INTO facts_fts (fact_id, index_text) VALUES (?1, ?2)",
        params![fact_id, index_text],
    )?;
    Ok(())
}

/// Rebuild the derived fact FTS table from durable rows. This function is
/// deliberately invoked only after `rebuild_index` recreates `facts_fts`;
/// it never touches the canonical facts/entities/support tables.
pub(crate) fn rebuild_facts_fts_conn(conn: &Connection) -> Result<(), StoreError> {
    let ids: Vec<String> = {
        let mut stmt = conn.prepare("SELECT fact_id FROM facts ORDER BY fact_id")?;
        let mapped = stmt.query_map([], |row| row.get::<_, String>(0))?;
        mapped.collect::<Result<Vec<_>, _>>()?
    };
    for id in ids {
        refresh_fact_index_tx(conn, &id)?;
    }
    Ok(())
}

/// Fill fact embeddings that are absent or malformed for the active width.
/// The fact row itself is durable; this writes only its derived vector column.
pub(crate) fn fill_missing_fact_embeddings_conn(conn: &Connection) -> Result<(), StoreError> {
    if !crate::embed::available() {
        return Ok(());
    }
    let dim = crate::embed::model_dim();
    if dim == 0 {
        return Ok(());
    }
    let mut work = Vec::new();
    {
        let sql = format!("SELECT {FACT_COLUMNS} FROM facts");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], fact_from_row)?;
        for row in rows {
            let row = row?;
            let missing = row.embedding.as_ref().map(|v| v.len() != dim * 4).unwrap_or(true);
            if missing {
                let (_, semantic) = fact_text_tx(conn, &row.fact_id)?;
                work.push((row.fact_id, semantic));
            }
        }
    }
    if work.is_empty() {
        return Ok(());
    }
    let rendered: Vec<String> = work.iter().map(|(_, text)| text.clone()).collect();
    let Some(vectors) = crate::embed::embed_batch(&rendered) else {
        return Err(StoreError::EmbeddingInferenceFailed {
            detail: format!("embedder loaded but inference returned nothing for {} fact(s)", rendered.len()),
        });
    };
    for ((fact_id, _), vector) in work.iter().zip(vectors.iter()) {
        conn.execute(
            "UPDATE facts SET embedding = ?2 WHERE fact_id = ?1",
            params![fact_id, encode_vector(vector)],
        )?;
    }
    Ok(())
}

fn insert_supports_tx(conn: &Connection, fact_id: &str, supports: &[FactSupportInput]) -> Result<(), StoreError> {
    for s in supports {
        conn.execute(
            "INSERT OR IGNORE INTO fact_supports (fact_id, passage_id, span_start, span_end, span_digest)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![fact_id, s.passage_id, s.span_start as i64, s.span_end as i64, s.span_digest],
        )?;
    }
    Ok(())
}

fn audit_fact_tx(conn: &Connection, fact_id: &str, event: &str, detail: &str) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO audit_events (ts, event, revision, detail) VALUES (?1, ?2, ?3, ?4)",
        params![crate::types::now_iso(), event, format!("fact:{fact_id}"), detail],
    )?;
    Ok(())
}

fn digit_signature(text: &str) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            cur.push(ch);
        } else if !cur.is_empty() {
            out.insert(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.insert(cur);
    }
    out
}

/// Dense paraphrase folding is useful for equivalent natural-language values,
/// but embedding models often place serial/numeric neighbors arbitrarily close
/// ("event-0048" versus "event-0049"). Different digit identities are different
/// values in a multi-valued memory, never near-duplicates of one another.
fn numeric_identity_differs(a: &str, b: &str) -> bool {
    digit_signature(a) != digit_signature(b)
}

fn duplicate_match(
    rows: &[FactRow],
    spec: &FactWriteSpec,
    duplicate_vector: Option<&[f32]>,
    object_vectors: Option<&[Vec<f32>]>,
) -> Option<FactRow> {
    let normalized = normalize_object_text(&spec.object_text);
    for row in rows {
        if normalize_object_text(&row.object_text) == normalized {
            return Some(row.clone());
        }
    }
    if let (Some(newv), Some(old_vectors)) = (duplicate_vector, object_vectors) {
        for (row, oldv) in rows.iter().zip(old_vectors.iter()) {
            if crate::embed::dot(newv, oldv) >= 0.92
                && !numeric_identity_differs(&row.object_text, &spec.object_text)
            {
                return Some(row.clone());
            }
        }
    }
    None
}

fn apply_belief_revision_tx(conn: &Connection, new_fact: &FactRow) -> Result<(), StoreError> {
    if new_fact.slot_cardinality != "single" {
        return Ok(());
    }
    let sql = format!(
        "SELECT {FACT_COLUMNS} FROM facts WHERE claim_slot = ?1 AND fact_id != ?2 AND status IN ('active','conflicted')
         ORDER BY valid_from_epoch DESC, authority DESC, fact_id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![new_fact.claim_slot, new_fact.fact_id], fact_from_row)?;
    let existing: Vec<FactRow> = rows.collect::<Result<Vec<_>, _>>()?;
    drop(stmt);
    if existing.is_empty() {
        return Ok(());
    }
    let max_epoch = existing.iter().map(|r| r.valid_from_epoch).max().unwrap_or(i64::MIN);
    let max_authority = existing
        .iter()
        .filter(|r| r.valid_from_epoch == max_epoch)
        .map(|r| r.authority)
        .max()
        .unwrap_or(i64::MIN);
    let newer_wins = new_fact.valid_from_epoch > max_epoch
        || (new_fact.valid_from_epoch == max_epoch && new_fact.authority > max_authority);
    if newer_wins {
        let predecessor = existing[0].fact_id.clone();
        for old in &existing {
            let next_status = if old.status == "active" { "superseded" } else { old.status.as_str() };
            conn.execute(
                "UPDATE facts SET status = ?2, valid_until = ?3, valid_until_epoch = ?4, staleness_tier = 'archived'
                 WHERE fact_id = ?1",
                params![old.fact_id, next_status, new_fact.valid_from, new_fact.valid_from_epoch],
            )?;
            audit_fact_tx(conn, &old.fact_id, "fact-superseded", &format!("superseded by {} in claim slot {}", new_fact.fact_id, new_fact.claim_slot))?;
        }
        conn.execute(
            "UPDATE facts SET supersedes_fact_id = ?2 WHERE fact_id = ?1",
            params![new_fact.fact_id, predecessor],
        )?;
        return Ok(());
    }

    if new_fact.valid_from_epoch == max_epoch && new_fact.authority == max_authority {
        let contradicts = existing
            .iter()
            .any(|old| normalize_object_text(&old.object_text) != normalize_object_text(&new_fact.object_text));
        if contradicts {
            for old in &existing {
                if normalize_object_text(&old.object_text) != normalize_object_text(&new_fact.object_text) {
                    conn.execute(
                        "UPDATE facts SET status = 'conflicted' WHERE fact_id = ?1",
                        params![old.fact_id],
                    )?;
                    audit_fact_tx(conn, &old.fact_id, "fact-conflicted", &format!("contradicted by {} in claim slot {}", new_fact.fact_id, new_fact.claim_slot))?;
                }
            }
            conn.execute(
                "UPDATE facts SET status = 'conflicted' WHERE fact_id = ?1",
                params![new_fact.fact_id],
            )?;
            audit_fact_tx(conn, &new_fact.fact_id, "fact-conflicted", &format!("contradicts concurrent evidence in claim slot {}", new_fact.claim_slot))?;
        }
        return Ok(());
    }

    // Late-arriving older or lower-authority evidence is retained as
    // queryable history but never displaces the already-known newer belief.
    let mut successors: Vec<FactRow> = existing
        .iter()
        .filter(|r| {
            r.valid_from_epoch > new_fact.valid_from_epoch
                || (r.valid_from_epoch == new_fact.valid_from_epoch && r.authority > new_fact.authority)
        })
        .cloned()
        .collect();
    successors.sort_by(|a, b| {
        a.valid_from_epoch
            .cmp(&b.valid_from_epoch)
            .then(b.authority.cmp(&a.authority))
            .then(a.fact_id.cmp(&b.fact_id))
    });
    if let Some(successor) = successors.first() {
        conn.execute(
            "UPDATE facts SET status = 'superseded', valid_until = ?2, valid_until_epoch = ?3, staleness_tier = 'archived'
             WHERE fact_id = ?1",
            params![new_fact.fact_id, successor.valid_from, successor.valid_from_epoch],
        )?;
        conn.execute(
            "UPDATE facts SET supersedes_fact_id = ?2 WHERE fact_id = ?1 AND supersedes_fact_id IS NULL",
            params![successor.fact_id, new_fact.fact_id],
        )?;
        audit_fact_tx(conn, &new_fact.fact_id, "fact-superseded", &format!("already superseded by {} in claim slot {}", successor.fact_id, new_fact.claim_slot))?;
    }
    Ok(())
}

/// Grounded durable fact upsert. The write is atomic: entity rows, fact row,
/// byte-span supports, belief-revision transitions, derived FTS row, embedding
/// and audit records commit together or not at all.
pub fn upsert_fact(store: &mut Store, spec: &FactWriteSpec) -> Result<FactWriteReceipt, StoreError> {
    validate_project(&spec.project)?;
    if spec.idempotency_key.trim().is_empty() || spec.idempotency_key.len() > 200 {
        return Err(invalid_fact("idempotency_key must be non-empty and at most 200 bytes"));
    }
    if !matches!(spec.slot_cardinality.as_str(), "single" | "multi") {
        return Err(invalid_fact(format!("slot_cardinality must be single|multi, got {:?}", spec.slot_cardinality)));
    }
    if display_name(&spec.predicate).is_empty() {
        return Err(invalid_fact("predicate must be non-empty"));
    }
    if display_name(&spec.object_text).is_empty() {
        return Err(invalid_fact("object_text must be non-empty"));
    }
    if let Some(v) = spec.valid_from.as_deref() {
        if unix_seconds_from_iso(v).is_none() {
            return Err(invalid_fact(format!("valid_from must be YYYY-MM-DD or RFC3339 UTC, got {v:?}")));
        }
    }
    let validated = validate_supports(store, spec)?;
    let valid_from = match spec.valid_from.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
        Some(v) => v.to_string(),
        None => validated
            .iter()
            .find_map(|s| s.occurred_at.clone())
            .ok_or_else(|| invalid_fact("valid_from omitted and no supporting revision carries occurred_at"))?,
    };
    let valid_from_epoch = unix_seconds_from_iso(&valid_from)
        .ok_or_else(|| invalid_fact(format!("valid_from must be valid ISO chronology, got {valid_from:?}")))?;
    let mut normalized_spec = spec.clone();
    normalized_spec.valid_from = Some(valid_from.clone());

    let duplicate_texts = [normalized_spec.object_text.clone()];
    let duplicate_vector = crate::embed::embed_batch(&duplicate_texts).and_then(|v| v.into_iter().next());
    let seed_semantic = format!("{} {} {}", normalized_spec.subject, normalized_spec.predicate.replace('_', " "), normalized_spec.object_text);
    let fact_vector = crate::embed::embed_batch(&[seed_semantic]).and_then(|v| v.into_iter().next());

    let fact_id = fact_id_for(&spec.project, &spec.idempotency_key);
    let now = crate::types::now_rfc3339();
    let tx = store.conn.transaction()?;
    let subject_id = resolve_or_create_entity_tx(
        &tx,
        &spec.project,
        &spec.subject,
        &spec.subject_aliases,
        &spec.entity_kind,
    )?;
    let object_id = match spec.object_entity.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => Some(resolve_or_create_entity_tx(&tx, &spec.project, name, &spec.object_entity_aliases, "other")?),
        None => None,
    };
    let claim_slot = format!("{}|{}|{}|{}", spec.project, subject_id, spec.predicate, spec.scope);

    if let Some(existing) = load_fact_by_key_tx(&tx, &spec.idempotency_key)? {
        let identity_matches = existing.fact_id == fact_id
            && same_fact_identity(&existing, &normalized_spec, &subject_id, object_id.as_deref())
            && support_set_tx(&tx, &existing.fact_id)? == normalized_input_supports(&normalized_spec);
        if !identity_matches {
            return Err(invalid_fact(format!(
                "idempotency_key {:?} already exists with different fact payload",
                spec.idempotency_key
            )));
        }
        return Ok(FactWriteReceipt {
            status: "already_present".to_string(),
            fact_id,
            idempotency_key: spec.idempotency_key.clone(),
            subject_entity_id: subject_id,
            object_entity_id: object_id,
            claim_slot,
        });
    }

    let sql = format!(
        "SELECT {FACT_COLUMNS} FROM facts WHERE claim_slot = ?1 AND status IN ('active','conflicted')
         ORDER BY valid_from_epoch DESC, authority DESC, fact_id ASC"
    );
    let mut stmt = tx.prepare(&sql)?;
    let rows = stmt.query_map(params![claim_slot], fact_from_row)?;
    let current: Vec<FactRow> = rows.collect::<Result<Vec<_>, _>>()?;
    drop(stmt);

    let object_vectors = duplicate_vector.as_ref().and_then(|_| {
        let texts: Vec<String> = current.iter().map(|row| row.object_text.clone()).collect();
        crate::embed::embed_batch(&texts)
    });
    if let Some(existing) = duplicate_match(&current, &normalized_spec, duplicate_vector.as_deref(), object_vectors.as_deref()) {
        insert_supports_tx(&tx, &existing.fact_id, &normalized_spec.supports)?;
        if existing.embedding.is_none() && fact_vector.is_some() {
            tx.execute(
                "UPDATE facts SET embedding = ?2 WHERE fact_id = ?1",
                params![existing.fact_id, fact_vector.as_deref().map(encode_vector)],
            )?;
        }
        tx.execute(
            "UPDATE facts SET last_confirmed_at = ?2, staleness_tier = 'hot' WHERE fact_id = ?1",
            params![existing.fact_id, now],
        )?;
        refresh_fact_index_tx(&tx, &existing.fact_id)?;
        audit_fact_tx(&tx, &existing.fact_id, "fact-merged", &format!("merged duplicate write {} into {}", spec.idempotency_key, existing.fact_id))?;
        tx.commit()?;
        store.note_content_mutation();
        return Ok(FactWriteReceipt {
            status: "merged".to_string(),
            fact_id: existing.fact_id,
            idempotency_key: spec.idempotency_key.clone(),
            subject_entity_id: subject_id,
            object_entity_id: object_id,
            claim_slot,
        });
    }

    tx.execute(
        "INSERT INTO facts (
           fact_id, idempotency_key, project, scope, subject_entity_id, predicate, object_text,
           object_entity_id, slot_cardinality, claim_slot, valid_from, valid_from_epoch,
           valid_until, valid_until_epoch, last_confirmed_at, authority, status, supersedes_fact_id,
           staleness_tier, extractor_id, created_at, embedding
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,NULL,NULL,?13,?14,'active',NULL,'hot',?15,?16,?17)",
        params![
            fact_id,
            spec.idempotency_key,
            spec.project,
            spec.scope,
            subject_id,
            spec.predicate,
            spec.object_text,
            object_id,
            spec.slot_cardinality,
            claim_slot,
            valid_from,
            valid_from_epoch,
            now,
            spec.authority,
            spec.extractor_id,
            now,
            fact_vector.as_deref().map(encode_vector),
        ],
    )?;
    insert_supports_tx(&tx, &fact_id, &normalized_spec.supports)?;
    let inserted = load_fact_tx(&tx, &fact_id)?.ok_or_else(|| invalid_fact("inserted fact could not be reloaded"))?;
    apply_belief_revision_tx(&tx, &inserted)?;
    refresh_fact_index_tx(&tx, &fact_id)?;
    audit_fact_tx(&tx, &fact_id, "fact-written", &format!("fact written in claim slot {claim_slot}"))?;
    tx.commit()?;
    store.note_content_mutation();
    Ok(FactWriteReceipt {
        status: "inserted".to_string(),
        fact_id,
        idempotency_key: spec.idempotency_key.clone(),
        subject_entity_id: subject_id,
        object_entity_id: object_id,
        claim_slot,
    })
}
