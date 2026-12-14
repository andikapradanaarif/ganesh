//! Write-side fact and entity engine. Every mutation is transactional with
//! its grounding rows, derived FTS row, embedding and audit event; invalid or
//! ungrounded writes fail closed and roll back.

use super::*;
use crate::store::{Store, StoreError};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex};
use super::ground::validate_supports;
use super::timeline::apply_belief_revision_tx;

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
    let (id, _) = resolve_or_create_entity_tx(&tx, project, canonical_name, aliases, entity_kind)?;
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
) -> Result<(String, bool), StoreError> {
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
    let expected_id = entity_id_for(project, &canonical_norm);
    let direct: Option<String> = conn.query_row(
        "SELECT canonical_name FROM entities WHERE entity_id = ?1 AND project = ?2",
        params![expected_id, project], |r| r.get(0),
    ).optional()?;
    if direct.is_some_and(|name| normalize_entity_key(&name) == canonical_norm) {
        canonical_matches.push(expected_id);
    } else {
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
    } else {
        // Zero or several prior entities may carry this canonical string as
        // an alias. Since there is no exact canonical owner, silently picking
        // one of several alias owners would corrupt attribution. Creating the
        // exact canonical entity is the deterministic non-merging resolution;
        // future writes then hit the exact-canonical branch above.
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
    let mut aliases_changed = false;
    for (_, norm) in alias_rows {
        let changed = conn.execute(
            "INSERT OR IGNORE INTO entity_aliases (entity_id, project, alias_norm) VALUES (?1, ?2, ?3)",
            params![entity_id, project, norm],
        )?;
        if changed > 0 {
            aliases_changed = true;
        }
    }
    Ok((entity_id, aliases_changed))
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

/// Canonical span union across the write's whole support structure —
/// `fact_supports` stores this full union for backward compatibility, so the
/// idempotency subset check must compare against the same union, not only the
/// legacy `supports` field.
fn normalized_flattened_supports(spec: &FactWriteSpec) -> Vec<(String, i64, i64, String)> {
    let mut v: Vec<(String, i64, i64, String)> = flattened_supports(spec)
        .into_iter()
        .map(|s| (s.passage_id, s.span_start as i64, s.span_end as i64, s.span_digest))
        .collect();
    v.sort();
    v.dedup();
    v
}

fn supports_subset(stored: &[(String, i64, i64, String)], requested: &[(String, i64, i64, String)]) -> bool {
    requested.iter().all(|support| stored.contains(support))
}

fn sorted_norm_aliases(values: &[String]) -> Vec<String> {
    let mut out: Vec<String> = values.iter().map(|v| normalize_entity_key(v)).filter(|v| !v.is_empty()).collect();
    out.sort();
    out.dedup();
    out
}

/// Canonical replay payload. Idempotency covers every meaningful write input
/// — including aliases and entity kind — while entity IDs remain derived
/// implementation details. Supports are sorted byte-span tuples, never text.
fn fact_payload_hash(spec: &FactWriteSpec) -> String {
    let supports: Vec<serde_json::Value> = normalized_input_supports(spec)
        .into_iter()
        .map(|(passage_id, start, end, digest)| serde_json::json!([passage_id, start, end, digest]))
        .collect();
    let mut payload = serde_json::json!({
        "project": spec.project,
        "scope": spec.scope,
        "subject": normalize_entity_key(&spec.subject),
        "subject_aliases": sorted_norm_aliases(&spec.subject_aliases),
        "entity_kind": display_name(&spec.entity_kind),
        "predicate": spec.predicate,
        "object_text": spec.object_text,
        "object_entity": spec.object_entity.as_deref().map(normalize_entity_key),
        "object_entity_aliases": sorted_norm_aliases(&spec.object_entity_aliases),
        "slot_cardinality": spec.slot_cardinality,
        "valid_from": spec.valid_from,
        "authority": spec.authority,
        "extractor_id": spec.extractor_id,
        "supports": supports,
    });
    // Empty tags are the pre-M3.6-B write shape. Omitting them preserves
    // replay compatibility for existing idempotency receipts; non-empty tags
    // become part of payload identity only when they carry new information.
    let tags = normalize_tags(&spec.tags);
    if !tags.is_empty() {
        payload["tags"] = serde_json::json!(tags);
    }
    // fact_semantics participates in payload identity only when it carries
    // information beyond the cardinality default, so legacy omitted-field
    // replays hash identically to their original writes.
    let semantics = normalize_fact_semantics(&spec.fact_semantics, &spec.slot_cardinality);
    if semantics != default_fact_semantics(&spec.slot_cardinality) {
        payload["fact_semantics"] = serde_json::json!(semantics);
    }
    // Conjunctive support structure participates in payload identity only
    // when present: legacy group-free replays hash identically to their
    // original writes. Normalization sorts each conjunction and the outer
    // disjunction so logically identical evidence replays byte-identically.
    if !spec.support_groups.is_empty() {
        let mut groups: Vec<serde_json::Value> = spec
            .support_groups
            .iter()
            .map(|group| {
                let mut spans: Vec<serde_json::Value> = group
                    .iter()
                    .map(|s| serde_json::json!([s.passage_id, s.span_start, s.span_end, s.span_digest]))
                    .collect();
                spans.sort_by_key(|a| a.to_string());
                serde_json::json!(spans)
            })
            .collect();
        groups.sort_by_key(|a| a.to_string());
        payload["support_groups"] = serde_json::json!(groups);
    }
    crate::citation::sha256_hex(payload.to_string().as_bytes())
}

fn load_fact_key_mapping_tx(conn: &Connection, project: &str, key: &str) -> Result<Option<(String, String)>, StoreError> {
    match conn.query_row(
        "SELECT fact_id, payload_hash FROM fact_idempotency_keys WHERE project = ?1 AND idempotency_key = ?2",
        params![project, key],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    ) {
        Ok(row) => Ok(Some(row)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn insert_fact_key_mapping_tx(conn: &Connection, project: &str, key: &str, fact_id: &str, payload_hash: &str) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO fact_idempotency_keys (project, idempotency_key, fact_id, payload_hash, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![project, key, fact_id, payload_hash, crate::types::now_rfc3339()],
    )?;
    Ok(())
}

fn load_fact_tx(conn: &Connection, fact_id: &str) -> Result<Option<FactRow>, StoreError> {
    let sql = format!("SELECT {FACT_COLUMNS} FROM facts WHERE fact_id = ?1");
    match conn.query_row(&sql, params![fact_id], fact_from_row) {
        Ok(row) => Ok(Some(row)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn load_fact_by_key_tx(conn: &Connection, project: &str, idempotency_key: &str) -> Result<Option<FactRow>, StoreError> {
    let sql = format!("SELECT {FACT_COLUMNS} FROM facts WHERE project = ?1 AND idempotency_key = ?2");
    match conn.query_row(&sql, params![project, idempotency_key], fact_from_row) {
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
        && row.tags == normalize_tags(&spec.tags)
        && row.semantics() == normalize_fact_semantics(&spec.fact_semantics, &spec.slot_cardinality)
}

pub(crate) fn canonical_fact_semantic_text(
    subject: &str,
    predicate: &str,
    object_text: &str,
    object_entity: &str,
    tags: &[String],
) -> String {
    let tags = normalize_tags(tags).join(" ");
    let redundant_object_entity = !object_entity.is_empty() && object_entity.eq_ignore_ascii_case(object_text);
    if object_entity.is_empty() || redundant_object_entity {
        format!("{} {} {} [{}]", subject, predicate.replace('_', " "), object_text, tags)
    } else {
        format!("{} {} {} ({}) [{}]", subject, predicate.replace('_', " "), object_text, object_entity, tags)
    }
}

/// Pure canonical text construction: the byte-identical output of the
/// per-fact SQL path, parameterized so bulk rebuilds can supply preloaded
/// entity names and aliases without per-fact roundtrips.
fn fact_text_parts(
    row: &FactRow,
    subject: &str,
    object_entity: &str,
    aliases: &[String],
) -> (String, String) {
    // Tags are deliberately excluded from the durable FTS row: they are
    // revision-scoped provenance, not invariant fact content. A revoked
    // contributing revision must withdraw its tag from retrieval as well as
    // display, and lexical tag recall is scored per-caller over the visible
    // projection in search instead. The dense semantic text keeps the full
    // durable union; reads recompute the visible vector only for rows whose
    // visible tags actually differ.
    let lexical = format!(
        "{} {} {} {} {} {}",
        subject,
        row.predicate,
        row.object_text,
        object_entity,
        row.scope,
        aliases.join(" ")
    );
    let semantic = canonical_fact_semantic_text(subject, &row.predicate, &row.object_text, object_entity, &row.tags);
    (lexical, semantic)
}

pub(crate) fn fact_text_tx(conn: &Connection, fact_id: &str) -> Result<(String, String), StoreError> {
    let row = load_fact_tx(conn, fact_id)?.ok_or_else(|| invalid_fact(format!("fact {fact_id} disappeared during indexing")))?;
    // Legacy or partially migrated rows can reference entity ids that no
    // longer exist; a derived index must degrade (falling back to the raw
    // id), never fail — otherwise the open-time format upgrade would make
    // such stores unopenable. The bulk rebuild path applies the same
    // fallback, keeping both byte-identical.
    let entity_name = |id: &str| -> Result<String, StoreError> {
        Ok(conn
            .query_row(
                "SELECT canonical_name FROM entities WHERE entity_id = ?1",
                params![id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .unwrap_or_else(|| id.to_string()))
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
    Ok(fact_text_parts(&row, &subject, &object_entity, &aliases))
}

/// Pure insertion for rows known not to exist in `facts_fts` yet: new fact
/// writes and full rebuilds after the table is recreated. FTS5 deletion cost
/// scales with indexed content, so routing insertion-only callers away from
/// the delete+insert refresh keeps bulk rebuilds linear in fact count.
pub(crate) fn insert_fact_index_tx(conn: &Connection, fact_id: &str) -> Result<(), StoreError> {
    let (lexical, _) = fact_text_tx(conn, fact_id)?;
    let index_text = crate::search::stemmed_index_text("", "", &lexical);
    conn.execute(
        "INSERT INTO facts_fts (fact_id, index_text) VALUES (?1, ?2)",
        params![fact_id, index_text],
    )?;
    Ok(())
}

pub(crate) fn refresh_fact_index_tx(conn: &Connection, fact_id: &str) -> Result<(), StoreError> {
    conn.execute("DELETE FROM facts_fts WHERE fact_id = ?1", params![fact_id])?;
    insert_fact_index_tx(conn, fact_id)
}

/// Rebuild the derived fact FTS table from durable rows. This function is
/// deliberately invoked only after `rebuild_index` recreates `facts_fts`;
/// it never touches the canonical facts/entities/support tables.
pub(crate) fn rebuild_facts_fts_conn(conn: &Connection) -> Result<(), StoreError> {
    // Bulk-load every input once. The per-fact indexing path issues several
    // small queries per row, which is invisible on single writes but dominates
    // a full rebuild; here one pass over each table keeps rebuilds linear in
    // fact count with a small constant.
    let facts: Vec<FactRow> = {
        let sql = format!("SELECT {FACT_COLUMNS} FROM facts ORDER BY fact_id");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], fact_from_row)?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    let mut names: HashMap<String, String> = HashMap::new();
    {
        let mut stmt = conn.prepare("SELECT entity_id, canonical_name FROM entities")?;
        let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
        for row in rows {
            let (id, name) = row?;
            names.insert(id, name);
        }
    }
    let mut aliases_by_entity: HashMap<(String, String), Vec<String>> = HashMap::new();
    {
        let mut stmt = conn.prepare("SELECT project, entity_id, alias_norm FROM entity_aliases ORDER BY alias_norm")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
        })?;
        for row in rows {
            let (project, entity_id, alias) = row?;
            aliases_by_entity.entry((project, entity_id)).or_default().push(alias);
        }
    }
    for row in &facts {
        let subject = names
            .get(&row.subject_entity_id)
            .cloned()
            .unwrap_or_else(|| row.subject_entity_id.clone());
        let object_entity = row.object_entity_id.as_deref().and_then(|id| names.get(id)).cloned().unwrap_or_default();
        let mut aliases = aliases_by_entity
            .get(&(row.project.clone(), row.subject_entity_id.clone()))
            .cloned()
            .unwrap_or_default();
        if let Some(object_id) = row.object_entity_id.as_deref() {
            for alias in aliases_by_entity
                .get(&(row.project.clone(), object_id.to_string()))
                .cloned()
                .unwrap_or_default()
            {
                if !aliases.contains(&alias) {
                    aliases.push(alias);
                }
            }
        }
        aliases.sort();
        aliases.dedup();
        let (lexical, _) = fact_text_parts(row, &subject, &object_entity, &aliases);
        let index_text = crate::search::stemmed_index_text("", "", &lexical);
        conn.execute(
            "INSERT INTO facts_fts (fact_id, index_text) VALUES (?1, ?2)",
            params![row.fact_id, index_text],
        )?;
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

fn insert_supports_tx(conn: &Connection, fact_id: &str, spec: &FactWriteSpec) -> Result<(), StoreError> {
    for s in &flattened_supports(spec) {
        for tag in &spec.tags {
            conn.execute(
                "INSERT OR IGNORE INTO fact_revision_tags (fact_id, revision, tag) SELECT ?1, revision, ?2 FROM passages WHERE id = ?3",
                params![fact_id, tag, s.passage_id],
            )?;
        }
        conn.execute(
            "INSERT OR IGNORE INTO fact_supports (fact_id, passage_id, span_start, span_end, span_digest)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![fact_id, s.passage_id, s.span_start as i64, s.span_end as i64, s.span_digest],
        )?;
    }
    Ok(())
}

fn merge_duplicate_into_fact_tx(
    conn: &Connection,
    existing: &FactRow,
    normalized_spec: &FactWriteSpec,
    object_id: Option<&str>,
    payload_hash: &str,
    now: &str,
    aliases_changed: bool,
) -> Result<(Option<String>, bool), StoreError> {
    // On the first tagged merge into a legacy store, preserve its original
    // tags on the pre-existing supports, not on the newly added revision.
    if !existing.tags.is_empty() && !conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM fact_revision_tags WHERE fact_id = ?1)", [&existing.fact_id], |r| r.get::<_, bool>(0),
    )? {
        for tag in &existing.tags {
            conn.execute("INSERT OR IGNORE INTO fact_revision_tags SELECT fs.fact_id, p.revision, ?2
                FROM fact_supports fs JOIN passages p ON p.id = fs.passage_id WHERE fs.fact_id = ?1",
                params![existing.fact_id, tag])?;
        }
    }
    // Assertion-layer evidence preservation (E9): before the first
    // assertion-carrying merge into a legacy fact, its pre-merge durable
    // state is captured as a synthesized legacy assertion with independent
    // single-span groups. The incoming write then adds its own immutable
    // assertion — merge folds must never discard temporal evidence.
    if !conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM fact_assertions WHERE fact_id = ?1)", [&existing.fact_id], |r| r.get::<_, bool>(0),
    )? {
        backfill_legacy_assertion_tx(conn, existing, now)?;
    }
    insert_supports_tx(conn, &existing.fact_id, normalized_spec)?;
    // A grounded merge is fresh eligible evidence for this exact fact: it
    // lifts any active owner retraction (the reversal path the retraction
    // audit record anticipates), atomically inside the same transaction.
    super::feedback::clear_retraction_tx(conn, &existing.fact_id)?;
    let merge_valid_from_epoch = unix_seconds_from_iso(normalized_spec.valid_from.as_deref().unwrap_or(""))
        .ok_or_else(|| invalid_fact("merged write missing normalized valid_from"))?;
    insert_assertion_tx(
        conn,
        &existing.fact_id,
        &assertion_id_for(&normalized_spec.project, &normalized_spec.idempotency_key),
        &existing.claim_slot,
        &existing.subject_entity_id,
        normalized_spec,
        object_id,
        normalized_spec.valid_from.as_deref().unwrap_or(""),
        merge_valid_from_epoch,
        now,
    )?;
    let mut merged_tags = existing.tags.clone();
    for tag in &normalized_spec.tags {
        if !merged_tags.contains(tag) {
            merged_tags.push(tag.clone());
        }
    }
    merged_tags = normalize_tags(&merged_tags);
    let mut metadata_changed = merged_tags != existing.tags;
    if merged_tags != existing.tags {
        conn.execute(
            "UPDATE facts SET tags = ?2 WHERE fact_id = ?1",
            params![existing.fact_id, tags_blob(&merged_tags)],
        )?;
    }
    // Merge-time enrichment is one-way metadata completion: a previously
    // unresolved object can gain its resolved entity, but an existing resolved
    // object is never overwritten by a duplicate fold.
    let mut object_linked = false;
    let post_merge_object_id = match (existing.object_entity_id.as_deref(), object_id) {
        (None, Some(incoming)) => {
            conn.execute(
                "UPDATE facts SET object_entity_id = ?2 WHERE fact_id = ?1",
                params![existing.fact_id, incoming],
            )?;
            metadata_changed = true;
            object_linked = true;
            Some(incoming.to_string())
        }
        (Some(existing_id), _) => Some(existing_id.to_string()),
        (None, None) => None,
    };
    // Entity kind is monotonic metadata: a specific incoming kind upgrades the
    // generic `other` bucket, but specific kinds are never overwritten sideways.
    if normalized_spec.entity_kind != "other" {
        conn.execute(
            "UPDATE entities SET entity_kind = ?2 WHERE entity_id = ?1 AND entity_kind = 'other'",
            params![existing.subject_entity_id, normalized_spec.entity_kind],
        )?;
    }
    // Tags and object identity participate in the derived semantic string, so
    // either change invalidates the old vector. Missing embeddings are repaired
    // from the canonical post-merge row as well, never by stamping the incoming
    // pre-merge vector onto a row whose tags/object metadata may differ.
    let mut regenerated = false;
    if metadata_changed || existing.embedding.is_none() {
        let (_, merged_semantic) = fact_text_tx(conn, &existing.fact_id)?;
        let replacement = crate::embed::embed_batch(&[merged_semantic]).and_then(|mut vectors| {
            if vectors.len() == 1 { vectors.pop() } else { None }
        });
        if let Some(vector) = replacement {
            regenerated = true;
            conn.execute(
                "UPDATE facts SET embedding = ?2 WHERE fact_id = ?1",
                params![existing.fact_id, encode_vector(&vector)],
            )?;
        } else {
            conn.execute(
                "UPDATE facts SET embedding = NULL WHERE fact_id = ?1",
                params![existing.fact_id],
            )?;
        }
    }
    // Closed historical intervals remain archived even when independent
    // evidence arrives later: the merge reinforces the historical belief, it
    // does not reopen or extend its valid-time interval. Open beliefs keep the
    // existing reconfirmation semantics and become hot again.
    if existing.valid_until_epoch.is_none() {
        conn.execute(
            "UPDATE facts SET last_confirmed_at = ?2, staleness_tier = 'hot' WHERE fact_id = ?1",
            params![existing.fact_id, now],
        )?;
    } else {
        conn.execute(
            "UPDATE facts SET last_confirmed_at = ?2 WHERE fact_id = ?1",
            params![existing.fact_id, now],
        )?;
    }
    // The derived FTS row carries only invariant fact content: subject and
    // object entity display names (immutable per entity) plus their alias
    // vocabulary. Tags, supports, reconfirmation timestamps and entity kinds
    // never participate, so a duplicate merge that only adds evidence or
    // provenance leaves the indexed text byte-identical and rewriting the
    // FTS row would be pure churn. Refresh only when the lexical inputs
    // actually changed: a freshly linked object entity or a newly registered
    // alias on either side.
    if object_linked || aliases_changed {
        refresh_fact_index_tx(conn, &existing.fact_id)?;
    }
    insert_fact_key_mapping_tx(conn, &normalized_spec.project, &normalized_spec.idempotency_key, &existing.fact_id, payload_hash)?;
    audit_fact_tx(
        conn,
        &existing.fact_id,
        "fact-merged",
        &format!("merged duplicate write {} into {}", normalized_spec.idempotency_key, existing.fact_id),
    )?;
    Ok((post_merge_object_id, regenerated))
}


fn certify_fact_embedding_watermark_tx(conn: &Connection) -> Result<(), StoreError> {
    if !crate::embed::available() {
        return Ok(());
    }
    let active_dim = crate::embed::model_dim();
    if active_dim == 0 {
        return Ok(());
    }
    let active_model = crate::embed::model_hash();
    let expected = format!("fact-semantic-v3|{active_model}");
    let existing: Option<String> = conn.query_row(
        "SELECT value FROM kv_meta WHERE key = 'fact_embed_text'",
        [],
        |row| row.get(0),
    ).ok();
    match existing.as_deref() {
        // Already certified for this exact vector space and semantic format:
        // O(1) fast path, no table scan on the hot write path.
        Some(wm) if wm == expected => return Ok(()),
        // A stale v1/v2 watermark certifies rows the incremental writer cannot
        // vouch for. Never overwrite it here — the derived-index rebuild is
        // the only path allowed to regenerate every row and re-certify.
        Some(_) => return Ok(()),
        None => {}
    }
    // The incremental path may only certify a store whose ENTIRE fact table
    // is the row just written in this transaction. For any larger pre-existing
    // table, one new valid embedding says nothing about the semantic format of
    // the other rows, so certification stays with rebuild_index.
    let total: i64 = conn.query_row("SELECT COUNT(*) FROM facts", [], |row| row.get(0))?;
    if total != 1 {
        return Ok(());
    }
    let bad: i64 = conn.query_row(
        "SELECT COUNT(*) FROM facts WHERE embedding IS NULL OR length(embedding) != ?1",
        params![(active_dim * 4) as i64],
        |row| row.get(0),
    )?;
    if bad == 0 {
        conn.execute(
            "INSERT OR REPLACE INTO kv_meta (key, value) VALUES ('fact_embed_text', ?1)",
            params![expected],
        )?;
        conn.execute("INSERT OR IGNORE INTO kv_meta (key, value) VALUES ('embed_dim', ?1)", params![active_dim.to_string()])?;
        conn.execute("INSERT OR IGNORE INTO kv_meta (key, value) VALUES ('embed_model', ?1)", params![active_model])?;
    }
    Ok(())
}

pub(crate) fn audit_fact_tx(conn: &Connection, fact_id: &str, event: &str, detail: &str) -> Result<(), StoreError> {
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
    object_id: Option<&str>,
    valid_from_epoch: i64,
    vectors: &[Vec<f32>],
    indices: &HashMap<&str, usize>,
) -> Option<FactRow> {
    let normalized = normalize_object_text(&spec.object_text);
    let semantics = normalize_fact_semantics(&spec.fact_semantics, &spec.slot_cardinality);
    let compatible = |row: &FactRow| {
        // Resolved object identity is stronger than lexical or dense object
        // similarity. Two explicitly different entities must never collapse
        // into one memory merely because their display text is identical.
        if let (Some(a), Some(b)) = (row.object_entity_id.as_deref(), object_id) {
            if a != b {
                return false;
            }
        }
        // Semantics define what a "duplicate" is. Episodes are countable
        // occurrences of an event: only evidence about the SAME occurrence
        // (same valid time) folds into one row, while different dates remain
        // distinct countable episodes. Memberships are durable traits,
        // preferences and roles: cross-date reinforcement merges into the
        // open row. State slots keep the singleton contract: same-instant
        // merge plus later-date reconfirmation without swallowing an earlier
        // onset.
        // Semantics boundaries are absolute: an episode is never the same
        // memory as a membership even when they share a valid instant, and
        // insertion order must not decide which one absorbs the other.
        if semantics != row.semantics() { return false; }
        if row.valid_from_epoch == valid_from_epoch { return true; }
        row.valid_until_epoch.is_none() && match (semantics, row.semantics()) {
            ("membership", "membership") => true,
            // Singleton reconfirmation merges only into an unambiguous active
            // row. Agreeing with one side of an open conflict must instead
            // insert a new valid-time boundary, letting the timeline close
            // the conflict at that instant rather than reinforcing it forever.
            ("state", "state") => row.status == "active" && valid_from_epoch > row.valid_from_epoch,
            _ => false,
        }
    };
    for row in rows {
        if compatible(row) && normalize_object_text(&row.object_text) == normalized {
            return Some(row.clone());
        }
    }
    if let Some(newv) = vectors.first() {
        for row in rows {
            let oldv = &vectors[indices[row.object_text.as_str()]];
            if compatible(row)
                && crate::embed::dot(newv, oldv) >= 0.92
                && !numeric_identity_differs(&row.object_text, &spec.object_text)
            {
                return Some(row.clone());
            }
        }
    }
    None
}

/// Bounded thread-safe object-text embedding cache. Consolidation writes in
/// one entity slot share a small object vocabulary, but the write path embeds
/// candidate object texts on every write; caching by (model, object_text)
/// collapses the resulting O(N^2) inference storm to one inference per
/// distinct object text per process. Entries are exact model outputs, so
/// duplicate-matching semantics are bit-for-bit unchanged.
#[derive(Default)]
pub(super) struct ObjectEmbeddingCache {
    pub(super) entries: HashMap<(String, String), Vec<f32>>,
    fifo: VecDeque<(String, String)>,
}

impl ObjectEmbeddingCache {
    fn insert(&mut self, key: (String, String), vector: Vec<f32>) {
        // Another writer may have filled this miss during inference.
        if self.entries.contains_key(&key) { return; }
        if self.entries.len() == OBJECT_EMBEDDING_CACHE_CAP {
            self.entries.remove(&self.fifo.pop_front().expect("full FIFO"));
        }
        self.fifo.push_back(key.clone());
        self.entries.insert(key, vector);
    }
}

static OBJECT_CACHE: LazyLock<Mutex<ObjectEmbeddingCache>> = LazyLock::new(Default::default);

/// Separate bounded FIFO cache for caller-visible projected fact semantic
/// embeddings. Projections are keyed by their exact semantic text, which
/// already contains the visible tag projection, so entries survive any
/// number of unrelated revocations while a projection change (or a model
/// identity change, via the key prefix) can never reuse an incompatible
/// vector. The cache is deliberately distinct from the write-path object
/// cache: projected read-side texts share little vocabulary with write-side
/// object candidates, and one pool must not evict the other.
static PROJECTED_FACT_CACHE: LazyLock<Mutex<ObjectEmbeddingCache>> = LazyLock::new(Default::default);

/// Embed caller-visible fact semantic texts with cross-query reuse. The
/// model-and-format key (`<model>|fact-semantic-v3`) matches the durable
/// embedding watermark format, so a model swap invalidates projections
/// exactly as it invalidates stored vectors. Returns None when inference is
/// unavailable or fails — callers treat that as "no dense evidence" and must
/// never fall back to the stale durable union vector. Empty input returns an
/// empty vector without invoking inference (so `embed_batch` is never called
/// with an empty slice).
pub(crate) fn cached_projected_fact_embeddings(texts: &[String]) -> Option<Vec<Vec<f32>>> {
    cached_object_embeddings(
        &PROJECTED_FACT_CACHE,
        format!("{}|fact-semantic-v3", crate::embed::model_hash()),
        texts,
        crate::embed::embed_batch,
    )
}

pub(crate) const OBJECT_EMBEDDING_CACHE_CAP: usize = 8192;

/// Derived-FTS format watermark. `fact-fts-v2` indexes invariant fact content
/// only (tags withdrawn to per-caller visible scoring); databases written
/// before the revocation-hardening round carry tag-bearing rows and are
/// upgraded atomically on open. Purely derived state: the upgrade performs
/// zero neural inference.
pub(crate) const FACT_FTS_FORMAT_VERSION: &str = "fact-fts-v2";

/// Embed object texts with cross-write reuse. Cache misses are embedded in
/// one deduplicated batch and inserted; the returned vectors match the input
/// order exactly. Returns None when the embedder is unavailable or inference
/// fails, exactly like a direct embed_batch call.
pub(super) fn cached_object_embeddings(
    cache: &Mutex<ObjectEmbeddingCache>, model: String, texts: &[String],
    embed: impl FnOnce(&[String]) -> Option<Vec<Vec<f32>>>,
) -> Option<Vec<Vec<f32>>> {
    if texts.is_empty() {
        return Some(Vec::new());
    }
    if model.is_empty() {
        return None;
    }
    let mut vectors: Vec<Option<Vec<f32>>> = vec![None; texts.len()];
    let mut misses: Vec<String> = Vec::new();
    {
        let cache = cache.lock().ok()?;
        let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for (i, text) in texts.iter().enumerate() {
            if let Some(v) = cache.entries.get(&(model.clone(), text.clone())) {
                vectors[i] = Some(v.clone());
            } else if seen.insert(text.as_str()) {
                misses.push(text.clone());
            }
        }
    }
    if !misses.is_empty() {
        let embedded = embed(&misses)?;
        if embedded.len() != misses.len() {
            return None;
        }
        // Never cache malformed vectors: empty output or a width mismatch
        // against the active model is an inference failure, not a cacheable
        // result. Returning None degrades the caller exactly like unavailable
        // inference; crucially, callers must never substitute the durable
        // union vector for a failed projected embedding.
        let dim = crate::embed::model_dim();
        if embedded.iter().any(|v| v.is_empty() || (dim > 0 && v.len() != dim)) {
            return None;
        }
        let mut cache = cache.lock().ok()?;
        let mut miss_map = HashMap::new();
        for (text, vector) in misses.iter().zip(embedded) {
            cache.insert((model.clone(), text.clone()), vector.clone());
            miss_map.insert(text.clone(), vector);
        }
        for (i, text) in texts.iter().enumerate() {
            if vectors[i].is_none() {
                vectors[i] = miss_map.get(text).cloned();
            }
        }
    }
    vectors.into_iter().collect::<Option<Vec<_>>>()
}

/// Deterministic assertion identity: one accepted write is exactly one
/// assertion, so the idempotency key that already deduplicates the write also
/// names its evidence record. Replays short-circuit as `already_present`
/// before reaching assertion insertion, keeping the rows immutable.
pub(crate) fn assertion_id_for(project: &str, idempotency_key: &str) -> String {
    let input = format!("ganesh-assertion-v1|{project}|{idempotency_key}");
    format!("asrt-{}", &crate::citation::sha256_hex(input.as_bytes())[..24])
}

/// Deterministic identity of the synthesized assertion representing a
/// pre-M3.6-C fact row's durable state. Backfilled exactly once — at the
/// first assertion-carrying merge into a legacy fact — so stores upgraded in
/// place keep their pre-existing evidence visible under the exact same
/// independent-corroboration semantics they were written with.
pub(crate) fn legacy_assertion_id_for(fact_id: &str) -> String {
    let input = format!("ganesh-assertion-legacy-v1|{fact_id}");
    format!("asrt-{}", &crate::citation::sha256_hex(input.as_bytes())[..24])
}

/// Canonical conjunctive support structure of a write. Explicit groups are
/// conjunctions inside the outer disjunction; every plain `supports` span not
/// already inside an explicit group keeps the legacy independent-corroboration
/// meaning as its own single-span group.
pub(crate) fn effective_support_groups(spec: &FactWriteSpec) -> Vec<Vec<FactSupportInput>> {
    let mut groups: Vec<Vec<FactSupportInput>> = Vec::new();
    // Spans may legitimately appear in SEVERAL joint groups ((A AND B) OR
    // (A AND C) shares A), so dedup is local to each group. The cross-group
    // set exists only to keep plain `supports` entries already inside an
    // explicit group from degenerating the joint requirement into an
    // independent single-span disjunct.
    let mut in_explicit_groups: std::collections::HashSet<(String, usize, usize, String)> = std::collections::HashSet::new();
    for group in &spec.support_groups {
        let mut deduped: Vec<FactSupportInput> = Vec::new();
        let mut local: std::collections::HashSet<(String, usize, usize, String)> = std::collections::HashSet::new();
        for span in group {
            let key = (span.passage_id.clone(), span.span_start, span.span_end, span.span_digest.clone());
            in_explicit_groups.insert(key.clone());
            if local.insert(key) {
                deduped.push(span.clone());
            }
        }
        groups.push(deduped);
    }
    for span in &spec.supports {
        let key = (span.passage_id.clone(), span.span_start, span.span_end, span.span_digest.clone());
        if in_explicit_groups.insert(key) {
            groups.push(vec![span.clone()]);
        }
    }
    if spec.support_groups.is_empty() {
        // Legacy shape: order is irrelevant because every span is independent,
        // but a stable order keeps receipts deterministic.
        return spec.supports.iter().cloned().map(|s| vec![s]).collect();
    }
    groups
}

/// Flattened union of every span in the write's support structure — the
/// backward-compatible `fact_supports` population and the validation input.
pub(crate) fn flattened_supports(spec: &FactWriteSpec) -> Vec<FactSupportInput> {
    let mut out: Vec<FactSupportInput> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for span in effective_support_groups(spec).into_iter().flatten() {
        let key = (span.passage_id.clone(), span.span_start, span.span_end, span.span_digest.clone());
        if seen.insert(key) {
            out.push(span);
        }
    }
    out
}

/// Insert the immutable assertion row for one accepted write plus its
/// conjunctive support-group rows. Called for BOTH inserted and merged writes:
/// a duplicate fold still contributes its exact temporal evidence
/// (`valid_from`, `valid_from_epoch`, `authority`, `tags`, object identity) as
/// a new assertion on the merged target — merging must never discard it.
/// Entity IDs and claim slot are derived server-side, never caller-controlled.
#[allow(clippy::too_many_arguments)]
pub(crate) fn insert_assertion_tx(
    conn: &Connection,
    fact_id: &str,
    assertion_id: &str,
    claim_slot: &str,
    subject_entity_id: &str,
    normalized_spec: &FactWriteSpec,
    object_id: Option<&str>,
    valid_from: &str,
    valid_from_epoch: i64,
    now: &str,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT OR IGNORE INTO fact_assertions (
           assertion_id, fact_id, project, scope, claim_slot, subject_entity_id, predicate,
           object_text, object_entity_id, slot_cardinality, fact_semantics, valid_from,
           valid_from_epoch, authority, tags, extractor_id, created_at
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)",
        params![
            assertion_id,
            fact_id,
            normalized_spec.project,
            normalized_spec.scope,
            claim_slot,
            subject_entity_id,
            normalized_spec.predicate,
            normalized_spec.object_text,
            object_id,
            normalized_spec.slot_cardinality,
            normalize_fact_semantics(&normalized_spec.fact_semantics, &normalized_spec.slot_cardinality),
            valid_from,
            valid_from_epoch,
            normalized_spec.authority,
            tags_blob(&normalized_spec.tags),
            normalized_spec.extractor_id,
            now,
        ],
    )?;
    insert_assertion_groups_tx(conn, assertion_id, &effective_support_groups(normalized_spec))
}

pub(crate) fn insert_assertion_groups_tx(
    conn: &Connection,
    assertion_id: &str,
    groups: &[Vec<FactSupportInput>],
) -> Result<(), StoreError> {
    for (index, group) in groups.iter().enumerate() {
        let group_id = format!("{assertion_id}-g{index}");
        for span in group {
            conn.execute(
                "INSERT OR IGNORE INTO fact_support_groups (group_id, assertion_id, passage_id, span_start, span_end, span_digest, group_size)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![group_id, assertion_id, span.passage_id, span.span_start as i64, span.span_end as i64, span.span_digest, group.len() as i64],
            )?;
        }
    }
    Ok(())
}

/// E9 provenance boundary for legacy facts: the FIRST assertion-carrying
/// merge into a pre-M3.6-C fact synthesizes a durable assertion capturing the
/// fact's pre-merge state (valid time, authority, tags, object identity) with
/// every pre-existing `fact_supports` span as an independent single-span
/// group — exactly the legacy union semantics, so upgrading a store never
/// silently withdraws or strengthens existing evidence. Entity registration
/// (`entities`, `entity_aliases`) is durable project-level application
/// identity and is NOT assertion-derived; only belief content (tags, object
/// enrichment, valid time, supports) flows through assertion provenance.
pub(crate) fn backfill_legacy_assertion_tx(conn: &Connection, existing: &FactRow, now: &str) -> Result<(), StoreError> {
    // Revision-aware provenance preservation: legacy spans carry their
    // source revision, and provenance-era stores track per-revision tags in
    // fact_revision_tags. When that table has rows, each revision with
    // surviving spans becomes its own deterministic legacy assertion
    // carrying ONLY that revision's tags — a withdrawn or revoked revision
    // can never graft its tags onto surviving revisions. Pre-provenance
    // stores (zero tag rows) keep the single synthesized union assertion:
    // their legacy semantics genuinely were the undifferentiated union.
    let mut span_stmt = conn.prepare(
        "SELECT fs.passage_id, fs.span_start, fs.span_end, fs.span_digest, p.revision
         FROM fact_supports fs JOIN passages p ON p.id = fs.passage_id
         WHERE fs.fact_id = ?1 ORDER BY p.revision, fs.passage_id",
    )?;
    let span_rows = span_stmt.query_map(params![existing.fact_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?, row.get::<_, String>(3)?, row.get::<_, String>(4)?))
    })?;
    let spans: Vec<(String, i64, i64, String, String)> = span_rows.collect::<Result<Vec<_>, _>>()?;
    let mut tag_stmt = conn.prepare(
        "SELECT revision, tag FROM fact_revision_tags WHERE fact_id = ?1 ORDER BY revision, tag",
    )?;
    let tag_rows = tag_stmt.query_map(params![existing.fact_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let revision_tags: Vec<(String, String)> = tag_rows.collect::<Result<Vec<_>, _>>()?;

    let insert_assertion = |assertion_id: &str, tags: &[String]| -> Result<usize, StoreError> {
        Ok(conn.execute(
            "INSERT OR IGNORE INTO fact_assertions (
               assertion_id, fact_id, project, scope, claim_slot, subject_entity_id, predicate,
               object_text, object_entity_id, slot_cardinality, fact_semantics, valid_from,
               valid_from_epoch, authority, tags, extractor_id, created_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)",
            params![
                assertion_id,
                existing.fact_id,
                existing.project,
                existing.scope,
                existing.claim_slot,
                existing.subject_entity_id,
                existing.predicate,
                existing.object_text,
                existing.object_entity_id,
                existing.slot_cardinality,
                existing.semantics(),
                existing.valid_from,
                existing.valid_from_epoch,
                existing.authority,
                tags_blob(tags),
                existing.extractor_id,
                now,
            ],
        )?)
    };
    let group_of = |passage_id: String, span_start: i64, span_end: i64, span_digest: String| {
        vec![FactSupportInput {
            passage_id,
            span_start: span_start as usize,
            span_end: span_end as usize,
            span_digest,
        }]
    };

    if revision_tags.is_empty() {
        let assertion_id = legacy_assertion_id_for(&existing.fact_id);
        if insert_assertion(&assertion_id, &existing.tags)? == 0 {
            return Ok(());
        }
        let groups: Vec<Vec<FactSupportInput>> = spans
            .into_iter()
            .map(|(passage_id, span_start, span_end, span_digest, _)| group_of(passage_id, span_start, span_end, span_digest))
            .collect();
        return insert_assertion_groups_tx(conn, &assertion_id, &groups);
    }

    let mut tags_by_revision: std::collections::HashMap<&str, Vec<String>> = std::collections::HashMap::new();
    for (revision, tag) in &revision_tags {
        tags_by_revision.entry(revision.as_str()).or_default().push(tag.clone());
    }
    let mut by_revision: std::collections::BTreeMap<String, Vec<(String, i64, i64, String)>> = std::collections::BTreeMap::new();
    for (passage_id, span_start, span_end, span_digest, revision) in spans {
        by_revision.entry(revision).or_default().push((passage_id, span_start, span_end, span_digest));
    }
    for (revision, rev_spans) in by_revision {
        let input = format!("ganesh-assertion-legacy-v1|{}|{}", existing.fact_id, revision);
        let assertion_id = format!("asrt-{}", &crate::citation::sha256_hex(input.as_bytes())[..24]);
        let tags = tags_by_revision.get(revision.as_str()).cloned().unwrap_or_default();
        if insert_assertion(&assertion_id, &tags)? == 0 {
            continue;
        }
        let groups: Vec<Vec<FactSupportInput>> = rev_spans
            .into_iter()
            .map(|(passage_id, span_start, span_end, span_digest)| group_of(passage_id, span_start, span_end, span_digest))
            .collect();
        insert_assertion_groups_tx(conn, &assertion_id, &groups)?;
    }
    Ok(())
}

/// Grounded durable fact upsert. The write is atomic: entity rows, fact row,
/// byte-span supports, belief-revision transitions, derived FTS row, embedding
/// and audit records commit together or not at all.
pub fn upsert_fact(store: &mut Store, spec: &FactWriteSpec) -> Result<FactWriteReceipt, StoreError> {
    // Support validation is read-only over immutable passage/revision rows
    // the write transaction never mutates, so running it before the
    // transaction cannot observe a different truth than validating inside.
    let validated = validate_supports(store, spec)?;
    let tx = store.conn.transaction()?;
    let (receipt, content_changed) = upsert_fact_tx(&tx, spec, &validated, WriteTarget::Upsert)?;
    tx.commit()?;
    // Exact idempotent replays change no durable belief or index state, so
    // they must not invalidate read caches: the mutation generation only
    // advances when content actually changed.
    if content_changed {
        store.note_content_mutation();
    }
    Ok(receipt)
}

/// Internal write targeting mode. Ordinary writes upsert into whatever row
/// the identity/duplicate resolution selects; belief confirmation instead
/// pins the exact target fact, so confirming can never silently mutate a
/// different same-name fact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WriteTarget<'a> {
    Upsert,
    ConfirmExisting(&'a str),
}

/// Transaction-aware fact upsert: every grounding row, derived FTS row,
/// entity resolution, embedding write and audit record lands inside the
/// CALLER's transaction, so composite write paths (belief feedback with its
/// lineage edge and audit event) commit atomically or not at all. Embedding
/// inference inside the transaction is pure computation — it writes nothing
/// outside the transaction, so a rollback never leaves partial SQLite state.
/// `validated` must come from `validate_supports` on the same store before
/// the transaction opened.
pub(crate) fn upsert_fact_tx(tx: &Connection, spec: &FactWriteSpec, validated: &[super::ground::ValidatedSupport], target: WriteTarget<'_>) -> Result<(FactWriteReceipt, bool), StoreError> {
    validate_project(&spec.project)?;
    if spec.idempotency_key.trim().is_empty() || spec.idempotency_key.len() > 200 {
        return Err(invalid_fact("idempotency_key must be non-empty and at most 200 bytes"));
    }
    if !matches!(spec.slot_cardinality.as_str(), "single" | "multi") {
        return Err(invalid_fact(format!("slot_cardinality must be single|multi, got {:?}", spec.slot_cardinality)));
    }
    if !matches!((spec.slot_cardinality.as_str(), spec.fact_semantics.as_str()),
        ("single", "" | "state") | ("multi", "" | "membership" | "episode")) {
        return Err(invalid_fact(format!("incompatible fact_semantics {:?} for {}", spec.fact_semantics, spec.slot_cardinality)));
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
    normalized_spec.tags = normalize_tags(&normalized_spec.tags);
    // Canonicalize the stored semantics once: the cardinality default is the
    // explicit durable form, so readers never re-derive it per row and legacy
    // empty writes remain bit-identical through the normalization fallback.
    if normalized_spec.fact_semantics.is_empty() {
        normalized_spec.fact_semantics = default_fact_semantics(&normalized_spec.slot_cardinality).to_string();
    }
    let payload_hash = fact_payload_hash(&normalized_spec);
    let input_supports = normalized_flattened_supports(&normalized_spec);

    let fact_id = fact_id_for(&spec.project, &spec.idempotency_key);
    let now = crate::types::now_rfc3339();
    let (subject_id, subject_aliases_added) = resolve_or_create_entity_tx(
        tx,
        &spec.project,
        &spec.subject,
        &spec.subject_aliases,
        &spec.entity_kind,
    )?;
    let (object_id, object_aliases_added) = match spec.object_entity.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => {
            let (id, added) = resolve_or_create_entity_tx(tx, &spec.project, name, &spec.object_entity_aliases, "other")?;
            (Some(id), added)
        }
        None => (None, false),
    };
    let aliases_changed = subject_aliases_added || object_aliases_added;
    let claim_slot = format!("{}|{}|{}|{}", spec.project, subject_id, spec.predicate, spec.scope);

    // Idempotency fast paths run before ANY neural inference: a replay of an
    // already-recorded write is pure SQL. This ordering is what makes capture
    // retries and cache replays cost zero ONNX calls per duplicate.
    if let Some((mapped_fact_id, expected_hash)) = load_fact_key_mapping_tx(tx, &spec.project, &spec.idempotency_key)? {
        let stored_supports = support_set_tx(tx, &mapped_fact_id)?;
        if expected_hash != payload_hash || !supports_subset(&stored_supports, &input_supports) {
            return Err(invalid_fact(format!(
                "idempotency_key {:?} already exists with different fact payload",
                spec.idempotency_key
            )));
        }
        return Ok((FactWriteReceipt {
            status: "already_present".to_string(),
            fact_id: mapped_fact_id,
            idempotency_key: spec.idempotency_key.clone(),
            subject_entity_id: subject_id,
            object_entity_id: object_id,
            claim_slot,
        }, false));
    }
    // Compatibility with rows written before the separate receipt table
    // existed: exact original writes may still be looked up from facts itself.
    // The subset check is deliberate — later duplicate folds may have added
    // supports without making the original replay a different write.
    if let Some(existing) = load_fact_by_key_tx(tx, &spec.project, &spec.idempotency_key)? {
        let stored_supports = support_set_tx(tx, &existing.fact_id)?;
        let identity_matches = existing.fact_id == fact_id
            && same_fact_identity(&existing, &normalized_spec, &subject_id, object_id.as_deref())
            && supports_subset(&stored_supports, &input_supports);
        if !identity_matches {
            return Err(invalid_fact(format!(
                "idempotency_key {:?} already exists with different fact payload",
                spec.idempotency_key
            )));
        }
        insert_fact_key_mapping_tx(tx, &spec.project, &spec.idempotency_key, &existing.fact_id, &payload_hash)?;
        return Ok((FactWriteReceipt {
            status: "already_present".to_string(),
            fact_id: existing.fact_id,
            idempotency_key: spec.idempotency_key.clone(),
            subject_entity_id: subject_id,
            object_entity_id: object_id,
            claim_slot,
        }, false));
    }

    // Targeted confirmation: bypass lexical/dense duplicate resolution
    // entirely and merge directly into the pinned target fact. Identity is
    // exact here — a same-object-text fact resolved to a different entity
    // (Paris, Texas versus Paris, France) can never absorb the confirmation.
    if let WriteTarget::ConfirmExisting(target_fact_id) = target {
        let existing = load_fact_tx(tx, target_fact_id)?
            .ok_or_else(|| invalid_fact(format!("confirm target {target_fact_id} does not exist")))?;
        let compatible = existing.project == spec.project
            && existing.subject_entity_id == subject_id
            && existing.predicate == spec.predicate
            && existing.object_text == normalized_spec.object_text
            && existing.semantics() == normalized_spec.fact_semantics;
        if !compatible {
            return Err(invalid_fact(format!(
                "confirm target {target_fact_id} is incompatible with the confirmation payload"
            )));
        }
        let (merged_object_id, regenerated) = merge_duplicate_into_fact_tx(
            tx,
            &existing,
            &normalized_spec,
            object_id.as_deref(),
            &payload_hash,
            &now,
            aliases_changed,
        )?;
        if regenerated { certify_fact_embedding_watermark_tx(tx)?; }
        return Ok((FactWriteReceipt {
            status: "merged".to_string(),
            fact_id: existing.fact_id,
            idempotency_key: spec.idempotency_key.clone(),
            subject_entity_id: subject_id,
            object_entity_id: merged_object_id,
            claim_slot,
        }, true));
    }

    let current = if normalized_spec.fact_semantics == "episode" {
        Vec::new()
    } else {
        let sql = format!(
            "SELECT {FACT_COLUMNS} FROM facts WHERE claim_slot = ?1 AND slot_cardinality = ?2 AND status IN ('active','conflicted') AND valid_until_epoch IS NULL
             ORDER BY valid_from_epoch DESC, authority DESC, fact_id ASC"
        );
        let mut stmt = tx.prepare(&sql)?;
        let rows = stmt.query_map(params![claim_slot, normalized_spec.slot_cardinality], fact_from_row)?;
        rows.collect::<Result<Vec<_>, _>>()?
    };

    // A same-valid-time duplicate takes precedence over any open same-object
    // row. This matters after a value returns (Paris in January, Berlin in
    // February, Paris again in March): evidence explicitly valid in January
    // reinforces the closed January interval rather than being misattributed
    // to the currently open March interval. Closed rows are included because
    // historical beliefs can be reinforced after supersession. Zero-length
    // rows are authority/duplicate losers, never canonical merge targets;
    // ordering mirrors timeline canonicalization so legacy databases converge
    // on the surviving winner.
    let same_time_sql = format!(
        "SELECT {FACT_COLUMNS} FROM facts WHERE claim_slot = ?1 AND valid_from_epoch = ?2 AND slot_cardinality = ?3
         ORDER BY authority DESC, fact_id ASC"
    );
    let mut stmt = tx.prepare(&same_time_sql)?;
    let rows = stmt.query_map(params![claim_slot, valid_from_epoch, normalized_spec.slot_cardinality], fact_from_row)?;
    let same_time: Vec<FactRow> = rows.collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|row| row.valid_until_epoch != Some(row.valid_from_epoch))
        .collect();
    drop(stmt);

    // Exact lexical duplicate matching is deterministic and needs no neural
    // inference at all. Dense object vectors are computed only when the
    // lexical pass fails, and only over the deduplicated candidate texts not
    // already cached from earlier writes.
    let find_duplicate = |vectors: &[Vec<f32>], indices: &HashMap<&str, usize>| {
        [&same_time, &current].into_iter().find_map(|rows| {
            duplicate_match(rows, &normalized_spec, object_id.as_deref(), valid_from_epoch, vectors, indices)
        })
    };
    let mut duplicate_target = find_duplicate(&[], &HashMap::new());
    if duplicate_target.is_none() && !(same_time.is_empty() && current.is_empty()) {
        // Unique-text collection is index-mapped rather than linearly scanned:
        // a large multi slot otherwise pays O(N^2) string comparisons per
        // write on top of the inference cost the cache already removed.
        let mut all_texts: Vec<String> = vec![normalized_spec.object_text.clone()];
        let mut index_of: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        index_of.insert(normalized_spec.object_text.as_str(), 0);
        for row in same_time.iter().chain(current.iter()) {
            if index_of.contains_key(row.object_text.as_str()) {
                continue;
            }
            index_of.insert(row.object_text.as_str(), all_texts.len());
            all_texts.push(row.object_text.clone());
        }
        if let Some(vectors) = cached_object_embeddings(
            &OBJECT_CACHE, crate::embed::model_hash(), &all_texts, crate::embed::embed_batch,
        ) {
            duplicate_target = find_duplicate(&vectors, &index_of);
        }
    }
    if let Some(existing) = duplicate_target {
        let (merged_object_id, regenerated) = merge_duplicate_into_fact_tx(
            tx,
            &existing,
            &normalized_spec,
            object_id.as_deref(),
            &payload_hash,
            &now,
            aliases_changed,
        )?;
        if regenerated { certify_fact_embedding_watermark_tx(tx)?; }
        return Ok((FactWriteReceipt {
            status: "merged".to_string(),
            fact_id: existing.fact_id,
            idempotency_key: spec.idempotency_key.clone(),
            subject_entity_id: subject_id,
            object_entity_id: merged_object_id,
            claim_slot,
        }, true));
    }

    // The fact embedding is deferred until insertion is certain: merge folds
    // recompute from canonical post-merge text and never consume this vector,
    // so computing it earlier would be pure waste on the duplicate hot path.
    let canonical_subject: String = tx.query_row(
        "SELECT canonical_name FROM entities WHERE entity_id = ?1",
        params![subject_id],
        |r| r.get(0),
    )?;
    let canonical_object_entity = match object_id.as_deref() {
        Some(id) => tx.query_row(
            "SELECT canonical_name FROM entities WHERE entity_id = ?1",
            params![id],
            |r| r.get::<_, String>(0),
        )?,
        None => String::new(),
    };
    let initial_semantic = canonical_fact_semantic_text(
        &canonical_subject,
        &spec.predicate,
        &spec.object_text,
        &canonical_object_entity,
        &normalized_spec.tags,
    );
    let fact_vector = crate::embed::embed_batch(&[initial_semantic]).and_then(|v| v.into_iter().next());

    tx.execute(
        "INSERT INTO facts (
           fact_id, idempotency_key, project, scope, subject_entity_id, predicate, object_text,
           object_entity_id, slot_cardinality, claim_slot, valid_from, valid_from_epoch,
           valid_until, valid_until_epoch, last_confirmed_at, authority, status, supersedes_fact_id,
           staleness_tier, extractor_id, created_at, embedding, tags, fact_semantics
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,NULL,NULL,?13,?14,'active',NULL,'hot',?15,?16,?17,?18,?19)",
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
            tags_blob(&normalized_spec.tags),
            normalized_spec.fact_semantics,
        ],
    )?;
    insert_fact_key_mapping_tx(tx, &spec.project, &spec.idempotency_key, &fact_id, &payload_hash)?;
    insert_supports_tx(tx, &fact_id, &normalized_spec)?;
    insert_assertion_tx(
        tx,
        &fact_id,
        &assertion_id_for(&spec.project, &spec.idempotency_key),
        &claim_slot,
        &subject_id,
        &normalized_spec,
        object_id.as_deref(),
        &valid_from,
        valid_from_epoch,
        &now,
    )?;
    let inserted = load_fact_tx(tx, &fact_id)?.ok_or_else(|| invalid_fact("inserted fact could not be reloaded"))?;
    apply_belief_revision_tx(tx, &inserted)?;
    insert_fact_index_tx(tx, &fact_id)?;
    audit_fact_tx(tx, &fact_id, "fact-written", &format!("fact written in claim slot {claim_slot}"))?;
    if fact_vector.is_some() { certify_fact_embedding_watermark_tx(tx)?; }
    Ok((FactWriteReceipt {
        status: "inserted".to_string(),
        fact_id,
        idempotency_key: spec.idempotency_key.clone(),
        subject_entity_id: subject_id,
        object_entity_id: object_id,
        claim_slot,
    }, true))
}
