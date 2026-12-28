//! Derived fact FTS index and embedding rows: canonical semantic text
//! construction, insertion/refresh/rebuild of the derived `facts_fts`
//! table, incremental embedding backfill and the format watermark. All
//! purely derived state — no durable belief content lives here.

use crate::store::StoreError;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;

use super::write::load_fact_tx;
use super::{encode_vector, fact_from_row, invalid_fact, normalize_tags, FactRow, FACT_COLUMNS};

/// Derived-FTS format watermark. `fact-fts-v2` indexes invariant fact content
/// only (tags withdrawn to per-caller visible scoring); databases written
/// before the revocation-hardening round carry tag-bearing rows and are
/// upgraded atomically on open. Purely derived state: the upgrade performs
/// zero neural inference.
pub(crate) const FACT_FTS_FORMAT_VERSION: &str = "fact-fts-v2";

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

pub(crate) fn load_fact_semantic_texts_conn(conn: &Connection) -> Result<Vec<(String, String)>, StoreError> {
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
    let mut out = Vec::with_capacity(facts.len());
    for row in facts {
        let subject = names
            .get(&row.subject_entity_id)
            .cloned()
            .unwrap_or_else(|| row.subject_entity_id.clone());
        let object_entity = row
            .object_entity_id
            .as_deref()
            .map(|id| names.get(id).cloned().unwrap_or_else(|| id.to_string()))
            .unwrap_or_default();
        let semantic = canonical_fact_semantic_text(&subject, &row.predicate, &row.object_text, &object_entity, &row.tags);
        out.push((row.fact_id, semantic));
    }
    Ok(out)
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

pub(crate) fn certify_fact_embedding_watermark_tx(conn: &Connection) -> Result<(), StoreError> {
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
