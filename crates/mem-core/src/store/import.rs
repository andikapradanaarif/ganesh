use crate::citation;
use crate::segment;
use crate::types::ManifestEntry;
pub(crate) fn revision_id_invalid(revision: &str) -> bool {
    revision.contains('#') || revision.chars().any(|c| c.is_ascii_control())
}

use rusqlite::{params, Connection};
use super::*;



/// Single-passage derived-index insertion — the ONE source of truth for how a
/// passage enters `passages_fts` and `passage_entities`. Shared verbatim by
/// bulk rebuild and incremental import-time indexing (issue #228) so the two
/// paths cannot drift: same `stemmed_index_text_meta` inputs, same salient
/// entity extraction over text plus author.
/// Passage context feeding the derived indexer: the same metadata inputs
/// both indexing paths assemble — grouped because the parameter list would
/// otherwise invite argument-order drift between the two call sites.
pub(crate) struct DerivedPassage<'a> {
    pub passage_id: &'a str,
    pub title: &'a str,
    pub section: &'a str,
    pub text: &'a str,
    pub occurred: &'a str,
    pub source_type: &'a str,
    pub author: &'a str,
}

pub(crate) fn index_passage_derived(
    conn: &Connection,
    p: &DerivedPassage<'_>,
) -> Result<(), StoreError> {
    let passage_id = p.passage_id;
    let (title, section, text, occurred, source_type, author) =
        (p.title, p.section, p.text, p.occurred, p.source_type, p.author);
    let index_text = crate::search::stemmed_index_text_meta(title, section, text, occurred, source_type, author);
    conn.execute(
        "INSERT INTO passages_fts (passage_id, index_text) VALUES (?1, ?2)",
        params![passage_id, index_text],
    )?;
    // VACUUM-safe rowid mapping for indexed hydration (F5): the FTS docid is
    // captured in the same transaction as the insert, so the mapping can
    // never drift from the virtual table it indexes — and it survives
    // VACUUM INTO renumbering of the rowid-unstable passages table.
    let fts_rowid = conn.last_insert_rowid();
    conn.execute(
        "INSERT OR REPLACE INTO passage_fts_map (passage_id, fts_rowid) VALUES (?1, ?2)",
        params![passage_id, fts_rowid],
    )?;
    // Derived entity-passage graph (zero-LLM, deterministic): salient
    // proper nouns/years extracted from the passage text plus the
    // speaker/author metadata power cross-session evidence linking at
    // query time.
    let empty_q: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut ents = crate::search::salient_entities(text, &empty_q);
    for extra in crate::search::salient_entities(author, &empty_q) {
        if !ents.contains(&extra) {
            ents.push(extra);
        }
    }
    for ent in ents {
        conn.execute(
            "INSERT INTO passage_entities (entity, passage_id) VALUES (?1, ?2)",
            params![ent, passage_id],
        )?;
    }
    Ok(())
}

/// Canonical lexical derived-index rebuild (H1): drop and repopulate the
/// passage-side indexing tables — `passages_fts`, `passage_fts_map`,
/// `passage_entities` — from canonical `passages JOIN revisions JOIN sources`
/// in one pass through the same `index_passage_derived` row path the
/// incremental writer uses. Pure lexical/SQLite work: no ONNX embedding
/// calls, no `facts_fts` mutation, no `kv_meta` watermark — those belong to
/// the full `rebuild_index` flow, which composes this helper. Atomicity is
/// the caller's transaction: startup recovery and `rebuild_index` share ONE
/// implementation so the two paths can never drift.
pub(crate) fn rebuild_passage_lexical_index_tx(conn: &Connection) -> Result<usize, StoreError> {
    conn.execute_batch(
        "DROP TABLE IF EXISTS passages_fts;
         CREATE VIRTUAL TABLE passages_fts USING fts5(passage_id UNINDEXED, index_text);
         DELETE FROM passage_fts_map;
         DROP TABLE IF EXISTS passage_entities;
         CREATE TABLE passage_entities(entity TEXT NOT NULL, passage_id TEXT NOT NULL);
         CREATE INDEX idx_passage_entities_entity ON passage_entities(entity);",
    )?;
    let mut stmt = conn.prepare(
        "SELECT p.id, p.text, p.section, s.title,
                COALESCE(r.occurred_at,''), r.source_type, r.author
         FROM passages p JOIN revisions r ON p.revision = r.revision
         JOIN sources s ON r.article_id = s.article_id",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?,
            row.get::<_, String>(4)?, row.get::<_, String>(5)?, row.get::<_, String>(6)?))
    })?;
    let mut count = 0usize;
    for row in rows {
        let (id, text, section, title, occurred, stype, author) = row?;
        // Same single-passage derived indexer the incremental write path
        // uses — one implementation, zero drift.
        index_passage_derived(
            conn,
            &DerivedPassage {
                passage_id: &id,
                title: &title,
                section: &section,
                text: &text,
                occurred: &occurred,
                source_type: &stype,
                author: &author,
            },
        )?;
        count += 1;
    }
    Ok(count)
}


/// Transaction-scoped insertion core shared by `import_snapshot` and composed
/// writes (inline evidence + tier-2 record committing atomically). Validation
/// is the caller's responsibility — see `validate_import`.
/// Embedding outcome of an import (PR #229 review): the distinction is
/// load-bearing for honest write receipts. `Written` — rows committed.
/// `EmbedderUnavailable` — intentionally model-less deployment, nothing to
/// write. `Failed` — embedder present but inference returned nothing: rows
/// are missing until a manual `rebuild_index()` repair or restart, and the
/// receipt must say so instead of claiming health.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportEmbedding {
    Written,
    EmbedderUnavailable,
    Failed,
}

/// Transaction-end watermark certification (PR #229 review): the embed_dim /
/// embed_model watermarks certify the WHOLE embedding table, so they may only
/// be initialized when the transaction can prove whole-table completeness —
/// zero canonical passages missing rows and zero rows of foreign width.
/// Mid-transaction initialization is inherently unsound: a composed write
/// (inline evidence + checkpoint) imports several revisions into one commit,
/// and the first import cannot know whether a later import's embedding will
/// fail. Callers invoke this once, immediately before commit, after ALL of
/// the transaction's imports — at that point every revision of the composed
/// write is visible in the table and the count is truthful. When completeness
/// does not hold, the watermark is simply never initialized here: establishment
/// falls to validated rebuild / startup validation, exactly as documented.
pub fn certify_embedding_watermark_tx(tx: &Connection, tx_revisions: &[&str]) -> Result<(), StoreError> {
    let dim = crate::embed::model_dim();
    if dim == 0 {
        return Ok(());
    }
    let has_dim = tx
        .query_row("SELECT 1 FROM kv_meta WHERE key = 'embed_dim'", [], |_| Ok(()))
        .is_ok();
    if has_dim {
        return Ok(());
    }
    // Provenance proof (PR #229 review round 6): width and completeness can
    // never establish that pre-existing rows belong to the ACTIVE vector
    // space — a same-dimension model swap is exactly the case the watermark
    // exists to detect, and byte width is blind to it. Certification is
    // sound only when every passage in the table was written inside THIS
    // transaction by the active backend — in practice the fresh-store first
    // write. Anything with pre-existing rows of unknown provenance is left
    // to validated rebuild, never certified here.
    let placeholders = tx_revisions.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let foreign: i64 = if tx_revisions.is_empty() {
        1
    } else {
        let sql = format!("SELECT COUNT(*) FROM passages WHERE revision NOT IN ({placeholders})");
        let mut stmt = tx.prepare(&sql)?;
        let count: i64 = stmt.query_row(rusqlite::params_from_iter(tx_revisions.iter()), |r| r.get(0))?;
        count
    };
    if foreign > 0 {
        return Ok(());
    }
    let missing: i64 = tx.query_row(
        "SELECT COUNT(*) FROM passages p LEFT JOIN embeddings e ON e.passage_id = p.id WHERE e.passage_id IS NULL",
        [],
        |r| r.get(0),
    )?;
    if missing > 0 {
        return Ok(());
    }
    let malformed: i64 = tx.query_row(
        "SELECT COUNT(*) FROM embeddings WHERE length(vector) != ?1",
        params![(dim * 4) as i64],
        |r| r.get(0),
    )?;
    if malformed > 0 {
        return Ok(());
    }
    tx.execute(
        "INSERT OR REPLACE INTO kv_meta (key, value) VALUES ('embed_dim', ?1)",
        params![dim.to_string()],
    )?;
    tx.execute(
        "INSERT OR REPLACE INTO kv_meta (key, value) VALUES ('embed_model', ?1)",
        params![crate::embed::model_hash()],
    )?;
    Ok(())
}

/// Explicit typed classification of a store's derived embedding space
/// relative to the active embedder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmbeddingSpaceStatus {
    Empty,
    Matched { model: String, dim: usize },
    Unestablished { passage_rows: usize, fact_rows: usize },
    ModelMismatch { stored_model: String, stored_dim: usize, active_model: String, active_dim: usize },
    MixedWidths { active_dim: usize, mismatched_passages: usize, mismatched_facts: usize },
    MigrationInProgress {
        target_model: String,
        target_dim: usize,
        staged_passages: usize,
        total_passages: usize,
        staged_facts: usize,
        total_facts: usize,
    },
}

/// Outcome report of a safe staged embedding migration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationReport {
    pub target_model: String,
    pub target_dim: usize,
    pub staged_passages: usize,
    pub reused_staged_passages: usize,
    pub staged_facts: usize,
    pub reused_staged_facts: usize,
    pub cutover_completed: bool,
}

const MIGRATION_CHUNK: usize = 64;

fn kv_get(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM kv_meta WHERE key = ?1", params![key], |r| r.get(0)).ok()
}

fn migration_text_digest(text: &str) -> String {
    crate::citation::sha256_hex(text.as_bytes())[..16].to_string()
}

fn fact_wm_v3_model(wm: Option<&str>) -> Option<&str> {
    wm.and_then(|w| w.strip_prefix("fact-semantic-v3|"))
}

/// Reject writes into a store whose `kv_meta` explicitly certifies a DIFFERENT
/// vector space than the active embedder — including single-key mismatches on
/// `embed_dim`, `embed_model`, or `fact_embed_text = fact-semantic-v3|<model>`.
/// Absent watermarks and legacy `fact-semantic-v1|...`/`v2|...` remain permitted
/// so `round6_regression` and `write_merge` stay preserved verbatim.
pub(crate) fn check_embedding_space_for_write_tx(tx: &Connection) -> Result<(), StoreError> {
    if !crate::embed::available() {
        return Ok(());
    }
    let active_dim = crate::embed::model_dim();
    if active_dim == 0 {
        return Ok(());
    }
    let stored_dim: Option<usize> = kv_get(tx, "embed_dim").and_then(|v| v.parse().ok());
    let stored_model: Option<String> = kv_get(tx, "embed_model");
    let fact_wm: Option<String> = kv_get(tx, "fact_embed_text");
    let fact_model = fact_wm_v3_model(fact_wm.as_deref());
    let active_model = crate::embed::model_hash();
    let dim_mismatch = stored_dim.is_some_and(|d| d != active_dim);
    let model_mismatch = stored_model.as_deref().is_some_and(|m| m != active_model);
    let fact_mismatch = fact_model.is_some_and(|m| m != active_model);
    if dim_mismatch || model_mismatch || fact_mismatch {
        let reported_model = stored_model
            .or_else(|| fact_model.map(str::to_string))
            .unwrap_or_default();
        return Err(StoreError::EmbeddingSpaceMismatch {
            stored_model: reported_model,
            stored_dim: stored_dim.unwrap_or(0),
            active_model,
            active_dim,
        });
    }
    Ok(())
}

pub fn import_rows_tx(tx: &Connection, entry: &ManifestEntry, bytes: &[u8], extra: Option<(&str, &str)>) -> Result<ImportEmbedding, StoreError> {
    if revision_id_invalid(&entry.revision) {
        return Err(StoreError::InvalidRevisionId { revision: entry.revision.clone() });
    }
    if project_name_invalid(&entry.project) {
        return Err(StoreError::InvalidProjectName { project: entry.project.clone() });
    }
    check_embedding_space_for_write_tx(tx)?;
    let text = std::str::from_utf8(bytes).map_err(StoreError::Utf8)?;
    let passages = segment::segment(text);
    let actual = citation::sha256_hex(bytes);
        tx.execute(
            "INSERT INTO sources (article_id, title, publisher, url, revision_url, license, retrieved, family)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(article_id) DO NOTHING",
            params![
                entry.article_id, entry.title, entry.publisher, entry.url,
                entry.revision_url, entry.license, entry.retrieved, entry.family
            ],
        )?;
        // Canonical source metadata (PR #229 review): the sources upsert is
        // first-write-wins (ON CONFLICT DO NOTHING), so entry.title is NOT
        // necessarily the canonical title when revisions of one article carry
        // differing manifest titles. The full rebuild joins sources.title —
        // read it back inside this transaction and use it for every derived
        // input (FTS, entities, embedding context), or incremental state and
        // rebuild state diverge and search behavior would change merely
        // because a repair/startup rebuild ran.
        let canonical_title: String = tx.query_row(
            "SELECT title FROM sources WHERE article_id = ?1",
            params![entry.article_id],
            |r| r.get(0),
        )?;
        let now = crate::types::now_iso();
        // A (re)imported revision supersedes any deletion tombstone of the
        // same id: the live row is the linkage authority again. Reaching this
        // line means exactness was proven above.
        tx.execute("DELETE FROM revision_tombstones WHERE revision = ?1", params![entry.revision])?;
        tx.execute(
            "INSERT INTO revisions (revision, article_id, digest, bytes, effective_from, effective_until, occurred_at, ingested_at, author, source_type, project, scope, authority, supersedes, supersede_mode, claim_key, audience, revision_url)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
            params![
                entry.revision, entry.article_id, actual, bytes.len() as i64,
                entry.effective_from, entry.effective_until, entry.occurred_at, now,
                entry.author, entry.source_type, entry.project, entry.scope, entry.authority,
                entry.supersedes, entry.supersede_mode, entry.claim_key, entry.audience,
                entry.revision_url,
            ],
        )?;
        // The CSV column is only the write-input representation. Readers use
        // the normalized join rows written atomically with the revision.
        super::schema::sync_revision_audiences_tx(tx, &entry.revision, &entry.audience)?;
        tx.execute(
            "INSERT INTO audit_events (ts, event, revision, detail) VALUES (?1, 'import', ?2, ?3)",
            params![now, entry.revision, format!("article {} digest {}", entry.article_id, &actual[..12])],
        )?;
        if let Some((event, detail)) = extra {
            tx.execute(
                "INSERT INTO audit_events (ts, event, revision, detail) VALUES (?1, ?2, ?3, ?4)",
                params![now, event, entry.revision, detail],
            )?;
        }
        for sup in &entry.supports {
            tx.execute(
                "INSERT OR IGNORE INTO supports (claim_revision, support_revision) VALUES (?1, ?2)",
                params![entry.revision, sup],
            )?;
        }
        for p in &passages {
            let id = format!("{}#p{}", entry.revision, p.seq);
            let section = if p.section.is_empty() {
                "(lead)".to_string()
            } else {
                p.section.join(" > ")
            };
            tx.execute(
                "INSERT INTO passages (id, revision, seq, section, text) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, entry.revision, p.seq, section, p.text],
            )?;
            tx.execute(
                "INSERT INTO citations (token, passage_id) VALUES (?1, ?2)",
                params![citation::token_for(&id), id],
            )?;
            // Incremental derived indexing (issue #228): the FTS and entity
            // rows commit atomically with the passage itself, so single-record
            // writes never need the whole-database rebuild that used to stall
            // every write at scale. Same helper, same inputs as the bulk
            // rebuild — occurred_at matches the COALESCE('') the rebuild
            // query applies to the nullable column.
            index_passage_derived(
                tx,
                &DerivedPassage {
                    passage_id: &id,
                    title: &canonical_title,
                    section: &section,
                    text: &p.text,
                    occurred: entry.occurred_at.as_deref().unwrap_or(""),
                    source_type: &entry.source_type,
                    author: &entry.author,
                },
            )?;
        }
        // Dense embeddings for hybrid recall: embedded view carries the
        // metadata context header; stored verbatim text stays untouched.
        let mut embedding_outcome = ImportEmbedding::EmbedderUnavailable;
        if crate::embed::available() {
            let rendered: Vec<String> = passages
                .iter()
                .map(|p| {
                    let section = if p.section.is_empty() { "(lead)".to_string() } else { p.section.join(" > ") };
                    crate::search::rendered_context_text(
                        entry.occurred_at.as_deref().unwrap_or(""),
                        &entry.source_type,
                        &entry.author,
                        &canonical_title,
                        &section,
                        &p.text,
                    )
                })
                .collect();
            if let Some(vectors) = crate::embed::embed_batch(&rendered) {
                for (p, v) in passages.iter().zip(vectors.iter()) {
                    let id = format!("{}#p{}", entry.revision, p.seq);
                    let blob: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
                    tx.execute(
                        "INSERT OR REPLACE INTO embeddings (passage_id, vector) VALUES (?1, ?2)",
                        params![id, blob],
                    )?;
                }
                embedding_outcome = ImportEmbedding::Written;
            } else {
                // The embedder is loaded but inference returned nothing — the
                // passages commit lexically indexed yet dense-invisible until
                // repair. Truthful receipts depend on this distinction.
                embedding_outcome = ImportEmbedding::Failed;
            }
        }
        // Require-mode (PR #229 review): a transient inference failure must
        // not silently commit a dense-invisible write — fail the transaction
        // so the caller retries instead of losing the passages from dense
        // recall until manual rebuild repair.
        if embedding_outcome == ImportEmbedding::Failed
            && mem_brand::env_var("REQUIRE_EMBEDDER").ok().as_deref() == Some("1")
        {
            return Err(StoreError::SchemaMismatch {
                detail: format!(
                    "embedding inference failed for revision {} with MEM_REQUIRE_EMBEDDER=1 — write rolled back, retry or repair the embedder",
                    entry.revision
                ),
            });
        }
    Ok(embedding_outcome)
}

/// Typed tier-2 metadata carried into a correction import. Owner corrections
/// pass this so the corrected revision and its metadata row commit in the
/// same transaction — the public API exposes typed data only, never the raw
/// connection.
pub struct Tier2MetaWrite {
    pub revision: String,
    pub record_kind: String,
    pub category: String,
    pub use_when: String,
    pub check_locally: String,
    pub verification_status: String,
    pub payload_json: String,
}

impl Store {
    /// Import one snapshot. Verifies the manifest digest, segments the bytes and
    /// records revision, passages and citations in one transaction. Reimporting the
    /// same revision and bytes is idempotent; a reused revision ID with different
    /// bytes is an error.
    pub fn import_snapshot(&mut self, entry: &ManifestEntry, bytes: &[u8]) -> Result<ImportOutcome, StoreError> {
        self.import_snapshot_with_event(entry, bytes, None)
    }

    /// Import a snapshot like `import_snapshot`, additionally recording one
    /// extra audit event inside the same transaction — owner corrections use
    /// this so the correction and its audit record commit or roll back
    /// together. `extra` is (event, detail).
    pub fn import_snapshot_with_event(&mut self, entry: &ManifestEntry, bytes: &[u8], extra: Option<(&str, &str)>) -> Result<ImportOutcome, StoreError> {
        self.import_snapshot_with_tier2_meta(entry, bytes, extra, None)
    }

    /// Import exactly like `import_snapshot_with_event`, additionally writing
    /// the tier-2 metadata row INSIDE the same transaction — owner corrections
    /// use this to carry typed metadata atomically, so a crash can never commit
    /// the corrected revision without its metadata row (or vice versa). The
    /// operation is typed data in, typed result out: the raw connection never
    /// crosses the core boundary.
    pub fn import_snapshot_with_tier2_meta(
        &mut self,
        entry: &ManifestEntry,
        bytes: &[u8],
        extra: Option<(&str, &str)>,
        tier2_meta: Option<Tier2MetaWrite>,
    ) -> Result<ImportOutcome, StoreError> {
        if revision_id_invalid(&entry.revision) {
            return Err(StoreError::InvalidRevisionId { revision: entry.revision.clone() });
        }
        if project_name_invalid(&entry.project) {
            return Err(StoreError::InvalidProjectName { project: entry.project.clone() });
        }
        let actual = citation::sha256_hex(bytes);
        if actual != entry.sha256 {
            return Err(StoreError::DigestMismatch {
                article_id: entry.article_id.clone(),
                expected: entry.sha256.clone(),
                actual,
            });
        }
        if (bytes.len() as u64) != entry.bytes {
            return Err(StoreError::DigestMismatch {
                article_id: entry.article_id.clone(),
                expected: format!("{} bytes", entry.bytes),
                actual: format!("{} bytes", bytes.len()),
            });
        }

        // Lifecycle windows are lexicographically-compared strings everywhere
        // — a malformed date is silently never-visible, always-visible, or
        // mis-ordered. The import path is the system boundary: enforce real
        // calendar dates for every write, not only owner-API writes.
        for (field, value) in [
            ("effective_from", entry.effective_from.as_deref()),
            ("effective_until", entry.effective_until.as_deref()),
        ] {
            if let Some(v) = value.map(str::trim).filter(|v| !v.is_empty()) {
                if !crate::types::valid_calendar_date(v) {
                    return Err(StoreError::InvalidLifecycleDate {
                        revision: entry.revision.clone(),
                        field: field.to_string(),
                        value: v.to_string(),
                    });
                }
            }
        }

        let existing: Option<(String, i64)> = self
            .conn
            .query_row(
                "SELECT digest, bytes FROM revisions WHERE revision = ?1",
                params![entry.revision],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .ok();

        if let Some((digest, nbytes)) = existing {
            if digest != actual || nbytes != bytes.len() as i64 {
                return Err(StoreError::ReusedRevisionConflict {
                    revision: entry.revision.clone(),
                });
            }
            let count: i64 = self.conn.query_row(
                "SELECT COUNT(*) FROM passages WHERE revision = ?1",
                params![entry.revision],
                |row| row.get(0),
            )?;
            return Ok(ImportOutcome::AlreadyPresent {
                passages: count as usize,
            });
        }

        // Revision-ID immutability across deletion: a tombstoned id may be
        // reimported ONLY byte-for-byte (the late-arrival path). Tombstones
        // carry the deleted digest and byte length precisely so exactness is
        // decidable after the content itself is purged; anything else is
        // identity substitution — deterministic citation tokens would resolve
        // to different bytes — and is rejected forever. Legacy pre-hardening
        // tombstones carry no identity, exactness is unverifiable, and those
        // ids stay burned (fail-closed).
        if let Ok((tdigest, tbytes)) = self
            .conn
            .query_row(
                "SELECT digest, bytes FROM revision_tombstones WHERE revision = ?1",
                params![entry.revision],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
        {
            let exact = !tdigest.is_empty() && tdigest == actual && tbytes == bytes.len() as i64;
            if !exact {
                return Err(StoreError::ReusedRevisionConflict {
                    revision: entry.revision.clone(),
                });
            }
        }

        // Validation and idempotency live in the wrapper; insertion is the
        // transaction-scoped core shared with composed writes.
        let n = {
            let text = std::str::from_utf8(bytes).map_err(StoreError::Utf8)?;
            segment::segment(text).len()
        };
        let tx = self.conn.transaction()?;
        let _ = import_rows_tx(&tx, entry, bytes, extra)?;
        if let Some(m) = tier2_meta {
            // Typed-boundary invariant enforcement: this API is the boundary
            // future consumers use, so the metadata must be internally
            // consistent before it can atomically commit with the revision.
            if m.revision != entry.revision {
                return Err(StoreError::InvalidTier2Meta {
                    detail: format!("metadata revision {:?} does not match the imported revision {:?}", m.revision, entry.revision),
                });
            }
            if !matches!(m.record_kind.as_str(), "checkpoint" | "lesson") {
                return Err(StoreError::InvalidTier2Meta {
                    detail: format!("unsupported record_kind {:?}", m.record_kind),
                });
            }
            let payload: serde_json::Value = serde_json::from_str(&m.payload_json).map_err(|e| StoreError::InvalidTier2Meta {
                detail: format!("payload_json is not valid JSON: {e}"),
            })?;
            // Serving columns mirror the payload projection: whenever the
            // payload carries a top-level string for a serving key, the column
            // must equal it exactly. (Keys absent from the payload inherit
            // predecessor state at composition time — no constraint.)
            for (key, column) in [
                ("category", &m.category),
                ("use_when", &m.use_when),
                ("check_locally", &m.check_locally),
                ("verification_status", &m.verification_status),
            ] {
                if let Some(projected) = payload.get(key).and_then(|v| v.as_str()) {
                    if projected != column {
                        return Err(StoreError::InvalidTier2Meta {
                            detail: format!("serving column {key} {column:?} disagrees with payload projection {projected:?}"),
                        });
                    }
                }
            }
            // Columns were synced from the merged payload at composition time
            // — the serving columns, the payload projection and the re-rendered
            // passage text are one consistent typed state.
            tx.execute(
                "INSERT INTO tier2_meta (revision, record_kind, category, use_when, check_locally, verification_status, payload_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![m.revision, m.record_kind, m.category, m.use_when, m.check_locally, m.verification_status, m.payload_json],
            )?;
        }
        certify_embedding_watermark_tx(&tx, &[entry.revision.as_str()])?;
        tx.commit()?;
        self.note_content_mutation();
        Ok(ImportOutcome::Imported { passages: n })
    }

    /// Rebuild the FTS5 search index from the accepted revisions. Indexed text is the
    /// passage's heading context plus its body. The rebuild is derived state only:
    /// passage IDs and citation tokens do not change.
    pub fn rebuild_index(&self) -> Result<usize, StoreError> {
        // DDL + repopulation of the derived FTS/entity tables is one SQL
        // transaction: a crash or mid-rebuild error rolls back to the previous
        // consistent index instead of leaving half-empty search state. The
        // embedding recompute below stays outside — it is long-running ONNX
        // work, independently derived, and idempotent.
        // Failure-atomic cache invalidation (PR #229 review): the embedding
        // rebuild writes rows outside an encompassing transaction, so a
        // partial failure mutates retrieval-relevant derived state. Same-
        // connection writes do not advance PRAGMA data_version, hence the
        // local generation is the only invalidation signal — bump it BEFORE
        // the attempt (a crash/failure mid-rebuild can never leave caches
        // falsely valid) and AGAIN after completion either way (a concurrent
        // dense-cache fill mid-rebuild must not certify partial state under
        // the pre-rebuild token).
        self.note_content_mutation();
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let populate = self.rebuild_index_populate();
        let result = match populate {
            Ok(count) => {
                self.conn.execute_batch("COMMIT")?;
                match self.rebuild_embeddings() {
                    Ok(()) => Ok(count),
                    Err(e) => Err(e),
                }
            }
            Err(e) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(e)
            }
        };
        self.note_content_mutation();
        result
    }

    pub(crate) fn rebuild_index_populate(&self) -> Result<usize, StoreError> {
        let count = rebuild_passage_lexical_index_tx(&self.conn)?;
        self.conn.execute_batch(
            "DROP TABLE IF EXISTS facts_fts;
             CREATE VIRTUAL TABLE facts_fts USING fts5(fact_id UNINDEXED, index_text);",
        )?;
        crate::facts::write::rebuild_facts_fts_conn(&self.conn)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO kv_meta (key, value) VALUES ('fact_fts_format', ?1)",
            rusqlite::params![crate::facts::write::FACT_FTS_FORMAT_VERSION],
        )?;
        // Rebuild dense embeddings alongside FTS so the two stay in sync.
        // Passage text is immutable and the embedder deterministic, so rows
        // that already carry a vector are correct by construction — only
        // embed the missing ones (incremental) instead of re-computing all.
        Ok(count)
    }

    pub fn embedding_space_status(&self) -> EmbeddingSpaceStatus {
        let mig_status = kv_get(&self.conn, "embed_migration_status");
        if mig_status.as_deref() == Some("in_progress") {
            let target_model = kv_get(&self.conn, "embed_migration_target_model").unwrap_or_default();
            let target_dim: usize = kv_get(&self.conn, "embed_migration_target_dim")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let total_passages: i64 = self.conn.query_row("SELECT COUNT(*) FROM passages", [], |r| r.get(0)).unwrap_or(0);
            let total_facts: i64 = self.conn.query_row("SELECT COUNT(*) FROM facts", [], |r| r.get(0)).unwrap_or(0);
            let staged_passages: i64 = self.conn.query_row(
                "SELECT COUNT(*) FROM embedding_migration_passages m JOIN passages p ON p.id = m.passage_id WHERE m.target_model = ?1 AND m.target_dim = ?2 AND length(m.vector) = ?3",
                params![target_model, target_dim as i64, (target_dim * 4) as i64],
                |r| r.get(0),
            ).unwrap_or(0);
            let staged_facts: i64 = self.conn.query_row(
                "SELECT COUNT(*) FROM embedding_migration_facts m JOIN facts f ON f.fact_id = m.fact_id WHERE m.target_model = ?1 AND m.target_dim = ?2 AND length(m.vector) = ?3",
                params![target_model, target_dim as i64, (target_dim * 4) as i64],
                |r| r.get(0),
            ).unwrap_or(0);
            return EmbeddingSpaceStatus::MigrationInProgress {
                target_model,
                target_dim,
                staged_passages: staged_passages as usize,
                total_passages: total_passages as usize,
                staged_facts: staged_facts as usize,
                total_facts: total_facts as usize,
            };
        }
        let stored_dim: Option<usize> = kv_get(&self.conn, "embed_dim").and_then(|v| v.parse().ok());
        let stored_model: Option<String> = kv_get(&self.conn, "embed_model");
        let fact_wm: Option<String> = kv_get(&self.conn, "fact_embed_text");
        let fact_model = fact_wm_v3_model(fact_wm.as_deref());
        let active_dim = if crate::embed::available() { crate::embed::model_dim() } else { 0 };
        let active_model = if active_dim > 0 { crate::embed::model_hash() } else { String::new() };
        if active_dim > 0 {
            let dim_mismatch = stored_dim.is_some_and(|d| d != active_dim);
            let model_mismatch = stored_model.as_deref().is_some_and(|m| m != active_model);
            let fact_mismatch = fact_model.is_some_and(|m| m != active_model);
            if dim_mismatch || model_mismatch || fact_mismatch {
                let reported_model = stored_model
                    .or_else(|| fact_model.map(str::to_string))
                    .unwrap_or_default();
                return EmbeddingSpaceStatus::ModelMismatch {
                    stored_model: reported_model,
                    stored_dim: stored_dim.unwrap_or(0),
                    active_model,
                    active_dim,
                };
            }
        }
        if let (Some(sdim), Some(smodel)) = (stored_dim, stored_model) {
            if active_dim > 0 {
                let mismatched_passages: i64 = self.conn.query_row(
                    "SELECT COUNT(*) FROM embeddings WHERE length(vector) != ?1",
                    params![(active_dim * 4) as i64],
                    |r| r.get(0),
                ).unwrap_or(0);
                let mismatched_facts: i64 = self.conn.query_row(
                    "SELECT COUNT(*) FROM facts WHERE embedding IS NOT NULL AND length(embedding) != ?1",
                    params![(active_dim * 4) as i64],
                    |r| r.get(0),
                ).unwrap_or(0);
                if mismatched_passages > 0 || mismatched_facts > 0 {
                    return EmbeddingSpaceStatus::MixedWidths {
                        active_dim,
                        mismatched_passages: mismatched_passages as usize,
                        mismatched_facts: mismatched_facts as usize,
                    };
                }
            }
            return EmbeddingSpaceStatus::Matched { model: smodel, dim: sdim };
        }
        let passage_rows: i64 = self.conn.query_row("SELECT COUNT(*) FROM embeddings", [], |r| r.get(0)).unwrap_or(0);
        let fact_rows: i64 = self.conn.query_row("SELECT COUNT(*) FROM facts WHERE embedding IS NOT NULL", [], |r| r.get(0)).unwrap_or(0);
        if passage_rows == 0 && fact_rows == 0 {
            EmbeddingSpaceStatus::Empty
        } else {
            EmbeddingSpaceStatus::Unestablished {
                passage_rows: passage_rows as usize,
                fact_rows: fact_rows as usize,
            }
        }
    }

    fn space_compat_cached(&self) -> (bool, bool) {
        if !crate::embed::available() {
            return (true, true);
        }
        let active_dim = crate::embed::model_dim();
        if active_dim == 0 {
            return (true, true);
        }
        let active_model = crate::embed::model_hash();
        let token = self.storage_version_token();
        if let Some((t, d, ref m, p_ok, f_ok)) = *self.embed_space_cache.borrow() {
            if t == token && d == active_dim && m == &active_model {
                return (p_ok, f_ok);
            }
        }
        let stored_dim: Option<usize> = kv_get(&self.conn, "embed_dim").and_then(|v| v.parse().ok());
        let stored_model: Option<String> = kv_get(&self.conn, "embed_model");
        let fact_wm = kv_get(&self.conn, "fact_embed_text");
        let passage_ok = match (stored_dim, stored_model.as_deref()) {
            (Some(d), Some(m)) => d == active_dim && m == active_model,
            (Some(d), None) if d != active_dim => false,
            (None, Some(m)) if m != active_model => false,
            (Some(_), None) | (None, Some(_)) => false,
            (None, None) => {
                // Unknown/missing-watermark provenance is never trusted for a
                // non-empty table; an empty table stays allowed so caches can
                // initialize cleanly before first write.
                let has_rows: bool = self
                    .conn
                    .query_row("SELECT EXISTS(SELECT 1 FROM embeddings)", [], |r| r.get(0))
                    .unwrap_or(true);
                !has_rows
            }
        };
        let expected_fact_wm = format!("fact-semantic-v3|{active_model}");
        let fact_ok = passage_ok && match fact_wm.as_deref() {
            Some(wm) => wm == expected_fact_wm,
            None => {
                let has_fact_vecs: bool = self
                    .conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM facts WHERE embedding IS NOT NULL)",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap_or(true);
                !has_fact_vecs
            }
        };
        if (!passage_ok || !fact_ok) && !self.embed_mismatch_warned.replace(true) {
            eprintln!(
                "WARNING: store embedding space (dim={stored_dim:?}, model={stored_model:?}, fact_wm={fact_wm:?}) disagrees with active embedder (dim={active_dim}, model={active_model:?}); degrading dense scoring to lexical-only until migrate_embeddings() runs"
            );
        }
        *self.embed_space_cache.borrow_mut() = Some((token, active_dim, active_model, passage_ok, fact_ok));
        (passage_ok, fact_ok)
    }

    pub(crate) fn embedding_space_matches_active(&self) -> bool {
        self.space_compat_cached().0
    }

    pub(crate) fn fact_embedding_space_matches_active(&self) -> bool {
        self.space_compat_cached().1
    }

    /// Safe staged embedding migration: embeds all passages and facts into
    /// derived staging tables in bounded chunks without touching active
    /// `embeddings`, `facts.embedding`, or active watermarks. Supports
    /// interrupted resume (reusing valid staged rows for the same target) and
    /// swaps both tables + watermarks inside one atomic SQLite transaction.
    pub fn migrate_embeddings(&self) -> Result<MigrationReport, StoreError> {
        self.migrate_embeddings_inner(None)
    }

    pub(crate) fn migrate_embeddings_inner(&self, fail_after_chunk: Option<usize>) -> Result<MigrationReport, StoreError> {
        if !crate::embed::available() {
            return Err(StoreError::EmbeddingInferenceFailed {
                detail: "cannot migrate embeddings: no embedder is available".to_string(),
            });
        }
        let target_dim = crate::embed::model_dim();
        if target_dim == 0 {
            return Err(StoreError::EmbeddingInferenceFailed {
                detail: "cannot migrate embeddings: active embedder reported dim 0".to_string(),
            });
        }
        let target_model = crate::embed::model_hash();
        let target_bytes = (target_dim * 4) as i64;

        // Clean stale staging rows for any different target, prune orphans /
        // wrong-width debris, and record migration metadata. Active tables
        // stay 100% untouched.
        {
            let tx = self.conn.unchecked_transaction()?;
            tx.execute(
                "DELETE FROM embedding_migration_passages WHERE target_model != ?1 OR target_dim != ?2",
                params![target_model, target_dim as i64],
            )?;
            tx.execute(
                "DELETE FROM embedding_migration_facts WHERE target_model != ?1 OR target_dim != ?2",
                params![target_model, target_dim as i64],
            )?;
            tx.execute(
                "DELETE FROM embedding_migration_passages WHERE length(vector) != ?1 OR passage_id NOT IN (SELECT id FROM passages)",
                params![target_bytes],
            )?;
            tx.execute(
                "DELETE FROM embedding_migration_facts WHERE length(vector) != ?1 OR fact_id NOT IN (SELECT fact_id FROM facts)",
                params![target_bytes],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO kv_meta (key, value) VALUES ('embed_migration_target_model', ?1)",
                params![target_model],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO kv_meta (key, value) VALUES ('embed_migration_target_dim', ?1)",
                params![target_dim.to_string()],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO kv_meta (key, value) VALUES ('embed_migration_status', 'in_progress')",
                [],
            )?;
            tx.commit()?;
        }

        let all_passages: Vec<(String, String, String)> = self
            .load_passage_embed_rows()?
            .into_iter()
            .map(|(id, text)| {
                let digest = migration_text_digest(&text);
                (id, text, digest)
            })
            .collect();
        let all_facts: Vec<(String, String, String)> = self
            .load_fact_embed_rows()?
            .into_iter()
            .map(|(id, text)| {
                let digest = migration_text_digest(&text);
                (id, text, digest)
            })
            .collect();

        let mut staged_p: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT passage_id, text_digest FROM embedding_migration_passages WHERE target_model = ?1 AND target_dim = ?2 AND length(vector) = ?3",
            )?;
            let rows = stmt.query_map(params![target_model, target_dim as i64, target_bytes], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            for r in rows {
                let (id, d) = r?;
                staged_p.insert(id, d);
            }
        }
        let mut staged_f: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT fact_id, text_digest FROM embedding_migration_facts WHERE target_model = ?1 AND target_dim = ?2 AND length(vector) = ?3",
            )?;
            let rows = stmt.query_map(params![target_model, target_dim as i64, target_bytes], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            for r in rows {
                let (id, d) = r?;
                staged_f.insert(id, d);
            }
        }

        // Reuse a staged row ONLY when its content text_digest matches the
        // current rendered text; prune stale-digest staged rows before chunking.
        let mut stale_p_ids: Vec<String> = Vec::new();
        let mut missing_passages: Vec<(String, String, String)> = Vec::new();
        for (id, text, digest) in &all_passages {
            match staged_p.get(id) {
                Some(sd) if sd == digest => {}
                Some(_) => {
                    stale_p_ids.push(id.clone());
                    missing_passages.push((id.clone(), text.clone(), digest.clone()));
                }
                None => missing_passages.push((id.clone(), text.clone(), digest.clone())),
            }
        }
        let mut stale_f_ids: Vec<String> = Vec::new();
        let mut missing_facts: Vec<(String, String, String)> = Vec::new();
        for (id, text, digest) in &all_facts {
            match staged_f.get(id) {
                Some(sd) if sd == digest => {}
                Some(_) => {
                    stale_f_ids.push(id.clone());
                    missing_facts.push((id.clone(), text.clone(), digest.clone()));
                }
                None => missing_facts.push((id.clone(), text.clone(), digest.clone())),
            }
        }
        if !stale_p_ids.is_empty() || !stale_f_ids.is_empty() {
            let tx = self.conn.unchecked_transaction()?;
            for id in &stale_p_ids {
                tx.execute(
                    "DELETE FROM embedding_migration_passages WHERE target_model = ?1 AND passage_id = ?2",
                    params![target_model, id],
                )?;
            }
            for id in &stale_f_ids {
                tx.execute(
                    "DELETE FROM embedding_migration_facts WHERE target_model = ?1 AND fact_id = ?2",
                    params![target_model, id],
                )?;
            }
            tx.commit()?;
        }

        let reused_staged_passages = all_passages.len().saturating_sub(missing_passages.len());
        let reused_staged_facts = all_facts.len().saturating_sub(missing_facts.len());

        let mut chunks_committed = 0usize;
        let mut staged_passages = 0usize;
        for chunk in missing_passages.chunks(MIGRATION_CHUNK) {
            let texts: Vec<String> = chunk.iter().map(|(_, t, _)| t.clone()).collect();
            let vectors = crate::embed::embed_batch(&texts).ok_or_else(|| StoreError::EmbeddingInferenceFailed {
                detail: format!("embedder inference returned nothing for {} passage(s) during migration", texts.len()),
            })?;
            if vectors.len() != chunk.len() {
                return Err(StoreError::EmbeddingInferenceFailed {
                    detail: format!("embedder returned {} vectors for {} passage(s) during migration", vectors.len(), chunk.len()),
                });
            }
            let tx = self.conn.unchecked_transaction()?;
            for ((id, _, digest), v) in chunk.iter().zip(vectors.iter()) {
                if v.len() != target_dim || !crate::embed::is_valid_unit_vector(v) {
                    return Err(StoreError::EmbeddingInferenceFailed {
                        detail: format!("embedder emitted invalid vector (len={}, expected {target_dim}) for passage {id}", v.len()),
                    });
                }
                let blob: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
                tx.execute(
                    "INSERT OR REPLACE INTO embedding_migration_passages (target_model, target_dim, passage_id, vector, text_digest) SELECT ?1, ?2, ?3, ?4, ?5 WHERE EXISTS (SELECT 1 FROM passages WHERE id = ?3)",
                    params![target_model, target_dim as i64, id, blob, digest],
                )?;
            }
            tx.commit()?;
            staged_passages += chunk.len();
            chunks_committed += 1;
            if fail_after_chunk.is_some_and(|limit| chunks_committed >= limit) {
                return Err(StoreError::EmbeddingInferenceFailed {
                    detail: format!("simulated migration interruption after {chunks_committed} chunk(s)"),
                });
            }
        }

        let mut staged_facts = 0usize;
        for chunk in missing_facts.chunks(MIGRATION_CHUNK) {
            let texts: Vec<String> = chunk.iter().map(|(_, t, _)| t.clone()).collect();
            let vectors = crate::embed::embed_batch(&texts).ok_or_else(|| StoreError::EmbeddingInferenceFailed {
                detail: format!("embedder inference returned nothing for {} fact(s) during migration", texts.len()),
            })?;
            if vectors.len() != chunk.len() {
                return Err(StoreError::EmbeddingInferenceFailed {
                    detail: format!("embedder returned {} vectors for {} fact(s) during migration", vectors.len(), chunk.len()),
                });
            }
            let tx = self.conn.unchecked_transaction()?;
            for ((id, _, digest), v) in chunk.iter().zip(vectors.iter()) {
                if v.len() != target_dim || !crate::embed::is_valid_unit_vector(v) {
                    return Err(StoreError::EmbeddingInferenceFailed {
                        detail: format!("embedder emitted invalid vector (len={}, expected {target_dim}) for fact {id}", v.len()),
                    });
                }
                let blob: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
                tx.execute(
                    "INSERT OR REPLACE INTO embedding_migration_facts (target_model, target_dim, fact_id, vector, text_digest) SELECT ?1, ?2, ?3, ?4, ?5 WHERE EXISTS (SELECT 1 FROM facts WHERE fact_id = ?3)",
                    params![target_model, target_dim as i64, id, blob, digest],
                )?;
            }
            tx.commit()?;
            staged_facts += chunk.len();
            chunks_committed += 1;
            if fail_after_chunk.is_some_and(|limit| chunks_committed >= limit) {
                return Err(StoreError::EmbeddingInferenceFailed {
                    detail: format!("simulated migration interruption after {chunks_committed} chunk(s)"),
                });
            }
        }

        // Atomic cutover: verify 100% coverage AND revalidate live canonical
        // text_digests inside the transaction before swapping active tables.
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let cutover = (|| -> Result<(), StoreError> {
            let live_passages = self.load_passage_embed_rows()?;
            let live_facts = self.load_fact_embed_rows()?;
            let mut staged_p_digests: std::collections::HashMap<String, String> = std::collections::HashMap::new();
            {
                let mut stmt = self.conn.prepare(
                    "SELECT passage_id, text_digest FROM embedding_migration_passages
                     WHERE target_model = ?1 AND target_dim = ?2 AND length(vector) = ?3",
                )?;
                let rows = stmt.query_map(params![target_model, target_dim as i64, target_bytes], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?;
                for r in rows {
                    let (id, d) = r?;
                    staged_p_digests.insert(id, d);
                }
            }
            for (id, text) in &live_passages {
                let live_digest = migration_text_digest(text);
                match staged_p_digests.get(id) {
                    Some(sd) if sd == &live_digest => {}
                    Some(_) => {
                        return Err(StoreError::EmbeddingInferenceFailed {
                            detail: format!("migration cutover aborted: passage {id} mutated after staging (digest mismatch)"),
                        });
                    }
                    None => {
                        return Err(StoreError::EmbeddingInferenceFailed {
                            detail: format!("migration cutover incomplete: passage {id} unstaged"),
                        });
                    }
                }
            }
            let mut staged_f_digests: std::collections::HashMap<String, String> = std::collections::HashMap::new();
            {
                let mut stmt = self.conn.prepare(
                    "SELECT fact_id, text_digest FROM embedding_migration_facts
                     WHERE target_model = ?1 AND target_dim = ?2 AND length(vector) = ?3",
                )?;
                let rows = stmt.query_map(params![target_model, target_dim as i64, target_bytes], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?;
                for r in rows {
                    let (id, d) = r?;
                    staged_f_digests.insert(id, d);
                }
            }
            for (id, text) in &live_facts {
                let live_digest = migration_text_digest(text);
                match staged_f_digests.get(id) {
                    Some(sd) if sd == &live_digest => {}
                    Some(_) => {
                        return Err(StoreError::EmbeddingInferenceFailed {
                            detail: format!("migration cutover aborted: fact {id} mutated after staging (digest mismatch)"),
                        });
                    }
                    None => {
                        return Err(StoreError::EmbeddingInferenceFailed {
                            detail: format!("migration cutover incomplete: fact {id} unstaged"),
                        });
                    }
                }
            }
            self.conn.execute("DELETE FROM embeddings", [])?;
            self.conn.execute(
                "INSERT INTO embeddings (passage_id, vector)
                 SELECT m.passage_id, m.vector
                 FROM embedding_migration_passages m
                 JOIN passages p ON p.id = m.passage_id
                 WHERE m.target_model = ?1 AND m.target_dim = ?2",
                params![target_model, target_dim as i64],
            )?;
            self.conn.execute(
                "UPDATE facts SET embedding = (
                   SELECT m.vector FROM embedding_migration_facts m
                   WHERE m.fact_id = facts.fact_id AND m.target_model = ?1 AND m.target_dim = ?2
                 )",
                params![target_model, target_dim as i64],
            )?;
            let bad_p: i64 = self.conn.query_row(
                "SELECT COUNT(*) FROM passages p LEFT JOIN embeddings e ON e.passage_id = p.id WHERE e.passage_id IS NULL OR length(e.vector) != ?1",
                params![target_bytes],
                |r| r.get(0),
            )?;
            let bad_f: i64 = self.conn.query_row(
                "SELECT COUNT(*) FROM facts WHERE embedding IS NULL OR length(embedding) != ?1",
                params![target_bytes],
                |r| r.get(0),
            )?;
            if bad_p > 0 || bad_f > 0 {
                return Err(StoreError::EmbeddingInferenceFailed {
                    detail: format!("migration cutover verification failed: {bad_p} passage(s), {bad_f} fact(s) bad"),
                });
            }
            let fact_wm = format!("fact-semantic-v3|{target_model}");
            self.conn.execute("INSERT OR REPLACE INTO kv_meta (key, value) VALUES ('embed_dim', ?1)", params![target_dim.to_string()])?;
            self.conn.execute("INSERT OR REPLACE INTO kv_meta (key, value) VALUES ('embed_model', ?1)", params![target_model])?;
            self.conn.execute("INSERT OR REPLACE INTO kv_meta (key, value) VALUES ('fact_embed_text', ?1)", params![fact_wm])?;
            self.conn.execute("DELETE FROM embedding_migration_passages", [])?;
            self.conn.execute("DELETE FROM embedding_migration_facts", [])?;
            self.conn.execute(
                "DELETE FROM kv_meta WHERE key IN ('embed_migration_target_model', 'embed_migration_target_dim', 'embed_migration_status')",
                [],
            )?;
            Ok(())
        })();
        match cutover {
            Ok(()) => {
                self.conn.execute_batch("COMMIT")?;
                self.note_content_mutation();
                Ok(MigrationReport {
                    target_model,
                    target_dim,
                    staged_passages,
                    reused_staged_passages,
                    staged_facts,
                    reused_staged_facts,
                    cutover_completed: true,
                })
            }
            Err(e) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    /// Abort an in-progress staged migration: clears staging tables and
    /// `embed_migration_*` keys while leaving active `embeddings`,
    /// `facts.embedding`, and active watermarks 100% untouched.
    pub fn rollback_embedding_migration(&self) -> Result<bool, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let p_del = tx.execute("DELETE FROM embedding_migration_passages", [])?;
        let f_del = tx.execute("DELETE FROM embedding_migration_facts", [])?;
        let k_del = tx.execute(
            "DELETE FROM kv_meta WHERE key IN ('embed_migration_target_model', 'embed_migration_target_dim', 'embed_migration_status')",
            [],
        )?;
        tx.commit()?;
        let cleared = p_del + f_del + k_del > 0;
        if cleared {
            self.note_content_mutation();
        }
        Ok(cleared)
    }

    fn load_passage_embed_rows(&self) -> Result<Vec<(String, String)>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT p.id, p.text, p.section, s.title,
                    COALESCE(r.occurred_at,''), r.source_type, r.author
             FROM passages p JOIN revisions r ON p.revision = r.revision
             JOIN sources s ON r.article_id = s.article_id
             ORDER BY p.id",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?,
                row.get::<_, String>(4)?, row.get::<_, String>(5)?, row.get::<_, String>(6)?))
        })?;
        let mut v = Vec::new();
        for row in rows {
            let (id, text, section, title, occurred, stype, author) = row?;
            v.push((id, crate::search::rendered_context_text(&occurred, &stype, &author, &title, &section, &text)));
        }
        Ok(v)
    }

    fn load_fact_embed_rows(&self) -> Result<Vec<(String, String)>, StoreError> {
        let mut ids = Vec::new();
        {
            let mut stmt = self.conn.prepare("SELECT fact_id FROM facts ORDER BY fact_id")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for r in rows {
                ids.push(r?);
            }
        }
        let mut out = Vec::with_capacity(ids.len());
        for fid in ids {
            let (_, semantic) = crate::facts::index::fact_text_tx(&self.conn, &fid)?;
            out.push((fid, semantic));
        }
        Ok(out)
    }

    pub(crate) fn rebuild_embeddings(&self) -> Result<(), StoreError> {
        let embed_rows = self.load_passage_embed_rows()?;
        let fact_count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM facts", [], |r| r.get(0))
            .unwrap_or(0);
        if embed_rows.is_empty() && fact_count == 0 && crate::embed::available() {
            self.conn.execute_batch("BEGIN IMMEDIATE")?;
            let reconcile = (|| -> Result<(), StoreError> {
                let live_passages: i64 = self.conn.query_row("SELECT COUNT(*) FROM passages", [], |r| r.get(0))?;
                let live_facts: i64 = self.conn.query_row("SELECT COUNT(*) FROM facts", [], |r| r.get(0))?;
                let active_vectors: i64 = self.conn.query_row("SELECT COUNT(*) FROM embeddings", [], |r| r.get(0))?;
                let migration_in_progress = kv_get(&self.conn, "embed_migration_status").as_deref() == Some("in_progress");
                if live_passages == 0 && live_facts == 0 && active_vectors == 0 && !migration_in_progress {
                    self.conn.execute(
                        "DELETE FROM kv_meta WHERE key IN ('embed_dim', 'embed_model', 'fact_embed_text')",
                        [],
                    )?;
                }
                Ok(())
            })();
            match reconcile {
                Ok(()) => self.conn.execute_batch("COMMIT")?,
                Err(e) => {
                    let _ = self.conn.execute_batch("ROLLBACK");
                    return Err(e);
                }
            }
        }
        if crate::embed::available() && (!embed_rows.is_empty() || fact_count > 0) {
            let dim_now = crate::embed::model_dim();
            let dim_stored: Option<usize> = kv_get(&self.conn, "embed_dim").and_then(|v| v.parse().ok());
            let model_now = crate::embed::model_hash();
            let model_stored: Option<String> = kv_get(&self.conn, "embed_model");
            let fact_wm_stored: Option<String> = kv_get(&self.conn, "fact_embed_text");
            let expected_fact_wm = format!("fact-semantic-v3|{model_now}");
            // Preserve the incremental fill-missing fast path ONLY when
            // provenance is already established to the active model. Any
            // missing, partial, legacy, or mismatched watermark routes through
            // safe staged migration so unproven rows are recomputed cleanly.
            let passage_wm_ok = dim_now > 0
                && dim_stored == Some(dim_now)
                && model_stored.as_deref() == Some(model_now.as_str());
            let fact_wm_ok = fact_wm_stored.as_deref() == Some(expected_fact_wm.as_str());
            let needs_migration = dim_now > 0
                && ((!embed_rows.is_empty() && !passage_wm_ok)
                    || (fact_count > 0 && !fact_wm_ok));
            if needs_migration {
                eprintln!(
                    "embedder provenance missing or changed (dim {dim_stored:?} -> {dim_now}, model {model_stored:?} -> {model_now:?}); running safe staged migration"
                );
                self.migrate_embeddings()?;
                return Ok(());
            }
            // Fast fill-missing path for already-established active provenance.
            let stale = dim_stored != Some(dim_now) || model_stored.as_deref() != Some(model_now.as_str());
            let mut have: std::collections::HashSet<String> = std::collections::HashSet::new();
            if let Ok(mut hstmt) = self.conn.prepare("SELECT passage_id FROM embeddings WHERE length(vector) = ?1") {
                if let Ok(hrows) = hstmt.query_map(params![(dim_now * 4) as i64], |row| row.get::<_, String>(0)) {
                    for h in hrows.flatten() {
                        have.insert(h);
                    }
                }
            }
            let missing: Vec<(String, String)> = embed_rows.into_iter().filter(|(id, _)| !have.contains(id)).collect();
            let rendered: Vec<String> = missing.iter().map(|(_, r)| r.clone()).collect();
            if !rendered.is_empty() {
                match crate::embed::embed_batch(&rendered) {
                    Some(vectors) => {
                        for ((id, _), v) in missing.iter().zip(vectors.iter()) {
                            let blob: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
                            self.conn.execute(
                                "INSERT OR REPLACE INTO embeddings (passage_id, vector) VALUES (?1, ?2)",
                                params![id, blob],
                            )?;
                        }
                    }
                    None => {
                        if crate::embed::available() {
                            return Err(StoreError::EmbeddingInferenceFailed {
                                detail: format!("embedder loaded but inference returned nothing for {} passage(s)", rendered.len()),
                            });
                        }
                    }
                }
            }
            self.conn.execute(
                "DELETE FROM embeddings WHERE passage_id NOT IN (SELECT id FROM passages)",
                [],
            )?;
            if stale && dim_now > 0 {
                let still_missing: i64 = self.conn.query_row(
                    "SELECT COUNT(*) FROM passages p LEFT JOIN embeddings e ON e.passage_id = p.id WHERE e.passage_id IS NULL",
                    [], |r| r.get(0),
                ).unwrap_or(1);
                let still_malformed: i64 = self.conn.query_row(
                    "SELECT COUNT(*) FROM embeddings WHERE length(vector) != ?1",
                    params![(dim_now * 4) as i64], |r| r.get(0),
                ).unwrap_or(1);
                if still_missing == 0 && still_malformed == 0 {
                    self.conn.execute(
                        "INSERT OR REPLACE INTO kv_meta (key, value) VALUES ('embed_dim', ?1)",
                        params![dim_now.to_string()],
                    )?;
                    self.conn.execute(
                        "INSERT OR REPLACE INTO kv_meta (key, value) VALUES ('embed_model', ?1)",
                        params![model_now],
                    )?;
                }
            }
        }
        // Fact semantic text gained normalized concept tags in M3.6-B. Because
        // fact rows are durable, a same-width legacy vector would otherwise
        // survive silently; use an explicit derived-text watermark and null
        // only the derived vector column when the format changes.
        let fact_text_version = crate::embed::model_hash();
        let fact_watermark = format!("fact-semantic-v3|{fact_text_version}");
        let stored_fact_watermark: Option<String> = self
            .conn
            .query_row("SELECT value FROM kv_meta WHERE key = 'fact_embed_text'", [], |r| r.get::<_, String>(0))
            .ok();
        if stored_fact_watermark.as_deref() != Some(fact_watermark.as_str()) && crate::embed::available() {
            self.conn.execute("UPDATE facts SET embedding = NULL", [])?;
        }
        crate::facts::write::fill_missing_fact_embeddings_conn(&self.conn)?;
        if crate::embed::available() {
            let dim = crate::embed::model_dim() * 4;
            let bad: i64 = self.conn.query_row(
                "SELECT COUNT(*) FROM facts WHERE embedding IS NULL OR length(embedding) != ?1",
                [dim as i64], |r| r.get(0),
            ).unwrap_or(1);
            if bad == 0 {
                self.conn.execute(
                    "INSERT OR REPLACE INTO kv_meta (key, value) VALUES ('fact_embed_text', ?1)",
                    [fact_watermark],
                )?;
            }
        }
        Ok(())
    }
}
