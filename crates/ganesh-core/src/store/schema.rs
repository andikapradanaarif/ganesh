use rusqlite::Connection;
use super::*;

impl Store {
    pub fn open(path: &std::path::Path) -> Result<Store, StoreError> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS sources (
               article_id TEXT PRIMARY KEY,
               title TEXT NOT NULL,
               publisher TEXT NOT NULL,
               url TEXT NOT NULL,
               revision_url TEXT NOT NULL,
               license TEXT NOT NULL,
               retrieved TEXT NOT NULL,
               family TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS revisions (
               revision TEXT PRIMARY KEY,
               article_id TEXT NOT NULL REFERENCES sources(article_id),
               digest TEXT NOT NULL,
               bytes INTEGER NOT NULL,
               effective_from TEXT,
               effective_until TEXT,
               occurred_at TEXT,
               ingested_at TEXT NOT NULL DEFAULT '',
               author TEXT NOT NULL DEFAULT '',
               source_type TEXT NOT NULL DEFAULT 'wiki',
               project TEXT NOT NULL DEFAULT 'public',
               scope TEXT NOT NULL DEFAULT '',
               authority INTEGER NOT NULL DEFAULT 0,
               supersedes TEXT,
               supersede_mode TEXT NOT NULL DEFAULT '',
               claim_key TEXT NOT NULL DEFAULT '',
               audience TEXT NOT NULL DEFAULT '',
               revision_url TEXT NOT NULL DEFAULT ''
             );
             CREATE TABLE IF NOT EXISTS audit_events (
               id INTEGER PRIMARY KEY AUTOINCREMENT,
               ts TEXT NOT NULL,
               event TEXT NOT NULL,
               revision TEXT NOT NULL,
               detail TEXT NOT NULL DEFAULT ''
             );
             CREATE TABLE IF NOT EXISTS revocations (
               revision TEXT NOT NULL,
               project TEXT NOT NULL,
               PRIMARY KEY (revision, project)
             );
             CREATE TABLE IF NOT EXISTS supports (
               claim_revision TEXT NOT NULL,
               support_revision TEXT NOT NULL,
               PRIMARY KEY (claim_revision, support_revision)
             );
             CREATE TABLE IF NOT EXISTS kv_meta (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS embeddings (
               passage_id TEXT PRIMARY KEY REFERENCES passages(id),
               vector BLOB NOT NULL
             );
             CREATE TABLE IF NOT EXISTS passages (
               id TEXT PRIMARY KEY,
               revision TEXT NOT NULL REFERENCES revisions(revision),
               seq INTEGER NOT NULL,
               section TEXT NOT NULL,
               text TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS citations (
               token TEXT PRIMARY KEY,
               passage_id TEXT NOT NULL REFERENCES passages(id)
             );
             CREATE TABLE IF NOT EXISTS revision_tombstones (
               revision TEXT PRIMARY KEY,
               supersedes TEXT,
               supersede_mode TEXT NOT NULL DEFAULT '',
               scope TEXT NOT NULL DEFAULT '',
               project TEXT NOT NULL DEFAULT '',
               digest TEXT NOT NULL DEFAULT '',
               bytes INTEGER NOT NULL DEFAULT 0,
               deleted_at TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS idempotency_events (
               project TEXT NOT NULL,
               event_id TEXT NOT NULL,
               payload_hash TEXT NOT NULL,
               revision TEXT NOT NULL,
               created_at TEXT NOT NULL,
               PRIMARY KEY (project, event_id)
             );
             CREATE TABLE IF NOT EXISTS tier2_meta (
               revision TEXT PRIMARY KEY,
               record_kind TEXT NOT NULL,
               category TEXT NOT NULL,
               use_when TEXT NOT NULL,
               check_locally TEXT NOT NULL,
               verification_status TEXT NOT NULL,
               payload_json TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS usage_events (
               id INTEGER PRIMARY KEY AUTOINCREMENT,
               ts TEXT NOT NULL,
               event_type TEXT NOT NULL,
               revision TEXT NOT NULL,
               project TEXT NOT NULL,
               actor TEXT NOT NULL,
               detail TEXT NOT NULL DEFAULT ''
             );
             CREATE TABLE IF NOT EXISTS revision_audiences (
               revision TEXT NOT NULL REFERENCES revisions(revision),
               project TEXT NOT NULL,
               PRIMARY KEY (revision, project)
             );
             CREATE TABLE IF NOT EXISTS entities (
               entity_id TEXT PRIMARY KEY,
               project TEXT NOT NULL,
               canonical_name TEXT NOT NULL,
               entity_kind TEXT NOT NULL DEFAULT 'other',
               first_seen_at TEXT NOT NULL DEFAULT '',
               last_seen_at TEXT NOT NULL DEFAULT '',
               UNIQUE(project, canonical_name)
             );
             CREATE TABLE IF NOT EXISTS entity_aliases (
               entity_id TEXT NOT NULL REFERENCES entities(entity_id),
               project TEXT NOT NULL,
               alias_norm TEXT NOT NULL,
               PRIMARY KEY (project, alias_norm, entity_id)
             );
             CREATE TABLE IF NOT EXISTS facts (
               fact_id TEXT PRIMARY KEY,
               idempotency_key TEXT NOT NULL,
               project TEXT NOT NULL,
               scope TEXT NOT NULL DEFAULT '',
               subject_entity_id TEXT NOT NULL REFERENCES entities(entity_id),
               predicate TEXT NOT NULL,
               object_text TEXT NOT NULL,
               object_entity_id TEXT REFERENCES entities(entity_id),
               slot_cardinality TEXT NOT NULL DEFAULT 'multi',
               claim_slot TEXT NOT NULL,
               valid_from TEXT NOT NULL,
               valid_from_epoch INTEGER NOT NULL,
               valid_until TEXT,
               valid_until_epoch INTEGER,
               last_confirmed_at TEXT NOT NULL,
               authority INTEGER NOT NULL DEFAULT 0,
               status TEXT NOT NULL DEFAULT 'active',
               supersedes_fact_id TEXT REFERENCES facts(fact_id),
               staleness_tier TEXT NOT NULL DEFAULT 'hot',
               extractor_id TEXT NOT NULL DEFAULT 'manual',
               created_at TEXT NOT NULL,
               embedding BLOB,
               tags TEXT NOT NULL DEFAULT '',
               fact_semantics TEXT NOT NULL DEFAULT '',
               UNIQUE(project, idempotency_key)
             );
             CREATE TABLE IF NOT EXISTS fact_idempotency_keys (
               project TEXT NOT NULL,
               idempotency_key TEXT NOT NULL,
               fact_id TEXT NOT NULL REFERENCES facts(fact_id),
               payload_hash TEXT NOT NULL,
               created_at TEXT NOT NULL,
               PRIMARY KEY (project, idempotency_key)
             );
             CREATE TABLE IF NOT EXISTS fact_supports (
               fact_id TEXT NOT NULL REFERENCES facts(fact_id),
               passage_id TEXT NOT NULL REFERENCES passages(id),
               span_start INTEGER NOT NULL,
               span_end INTEGER NOT NULL,
               span_digest TEXT NOT NULL,
               PRIMARY KEY (fact_id, passage_id, span_start, span_end)
             );",
        )?;

        // SQLite cannot drop a column-level UNIQUE constraint in place. Facts
        // are new in M3.5-B, but stores created by an early revision of this
        // branch may already carry the global-idempotency shape; rebuild that
        // table once into project-scoped uniqueness while preserving every
        // durable row. Dependent fact_supports rows reference the table by
        // name, so the standard rename/copy/rename migration retains them.
        let facts_ddl: Option<String> = conn
            .query_row("SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'facts'", [], |r| r.get(0))
            .ok();
        if facts_ddl.as_deref().is_some_and(|sql| sql.contains("idempotency_key TEXT NOT NULL UNIQUE")) {
            let foreign_keys_were_on: bool = conn.query_row("PRAGMA foreign_keys", [], |r| r.get::<_, i64>(0))? != 0;
            conn.execute_batch("PRAGMA foreign_keys=OFF")?;
            let migration = conn.execute_batch(
                "BEGIN IMMEDIATE;
                 DROP TABLE IF EXISTS facts_new;
                 CREATE TABLE facts_new (
                   fact_id TEXT PRIMARY KEY,
                   idempotency_key TEXT NOT NULL,
                   project TEXT NOT NULL,
                   scope TEXT NOT NULL DEFAULT '',
                   subject_entity_id TEXT NOT NULL REFERENCES entities(entity_id),
                   predicate TEXT NOT NULL,
                   object_text TEXT NOT NULL,
                   object_entity_id TEXT REFERENCES entities(entity_id),
                   slot_cardinality TEXT NOT NULL DEFAULT 'multi',
                   claim_slot TEXT NOT NULL,
                   valid_from TEXT NOT NULL,
                   valid_from_epoch INTEGER NOT NULL,
                   valid_until TEXT,
                   valid_until_epoch INTEGER,
                   last_confirmed_at TEXT NOT NULL,
                   authority INTEGER NOT NULL DEFAULT 0,
                   status TEXT NOT NULL DEFAULT 'active',
                   supersedes_fact_id TEXT REFERENCES facts(fact_id),
                   staleness_tier TEXT NOT NULL DEFAULT 'hot',
                   extractor_id TEXT NOT NULL DEFAULT 'manual',
                   created_at TEXT NOT NULL,
                   embedding BLOB,
               tags TEXT NOT NULL DEFAULT '',
                   UNIQUE(project, idempotency_key)
                 );
                 INSERT INTO facts_new (
                   fact_id, idempotency_key, project, scope, subject_entity_id, predicate, object_text,
                   object_entity_id, slot_cardinality, claim_slot, valid_from, valid_from_epoch,
                   valid_until, valid_until_epoch, last_confirmed_at, authority, status, supersedes_fact_id,
                   staleness_tier, extractor_id, created_at, embedding
                 ) SELECT fact_id, idempotency_key, project, scope, subject_entity_id, predicate, object_text,
                   object_entity_id, slot_cardinality, claim_slot, valid_from, valid_from_epoch,
                   valid_until, valid_until_epoch, last_confirmed_at, authority, status, supersedes_fact_id,
                   staleness_tier, extractor_id, created_at, embedding FROM facts;
                 DROP TABLE facts;
                 ALTER TABLE facts_new RENAME TO facts;
                 COMMIT;",
            );
            if let Err(err) = migration {
                let _ = conn.execute_batch("ROLLBACK");
                conn.execute_batch(if foreign_keys_were_on { "PRAGMA foreign_keys=ON" } else { "PRAGMA foreign_keys=OFF" })?;
                return Err(err.into());
            }
            conn.execute_batch(if foreign_keys_were_on { "PRAGMA foreign_keys=ON" } else { "PRAGMA foreign_keys=OFF" })?;
        }
        // Derived retrieval state and hot-path indexes are created up front so
        // incremental write-time indexing (issue #228) always has its target
        // tables ready — the write transaction cannot fail halfway through
        // derived indexing because a table was missing. `rebuild_index` still
        // drops and recreates the FTS/entity tables wholesale for bulk repair;
        // these IF NOT EXISTS statements are inert whenever it has run. The
        // plain-column indexes are pure query-planning state: every consumer
        // either orders explicitly or reduces rows into order-invariant sets,
        // so results are bit-identical — only the scan cost changes.
        conn.execute_batch(
            "CREATE VIRTUAL TABLE IF NOT EXISTS passages_fts USING fts5(passage_id UNINDEXED, index_text);
             CREATE VIRTUAL TABLE IF NOT EXISTS facts_fts USING fts5(fact_id UNINDEXED, index_text);
             CREATE TABLE IF NOT EXISTS passage_entities(entity TEXT NOT NULL, passage_id TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS idx_passage_entities_entity ON passage_entities(entity);
             CREATE INDEX IF NOT EXISTS idx_revisions_article ON revisions(article_id);
             CREATE INDEX IF NOT EXISTS idx_passages_revision ON passages(revision);
             CREATE INDEX IF NOT EXISTS idx_supports_claim ON supports(claim_revision);
             CREATE INDEX IF NOT EXISTS idx_supports_support ON supports(support_revision);
             CREATE INDEX IF NOT EXISTS idx_revocations_rev_project ON revocations(revision, project);
             CREATE INDEX IF NOT EXISTS idx_tier2_meta_revision ON tier2_meta(revision);
             CREATE INDEX IF NOT EXISTS idx_usage_events_revision ON usage_events(revision);
             CREATE INDEX IF NOT EXISTS idx_revision_audiences_project ON revision_audiences(project, revision);
             CREATE INDEX IF NOT EXISTS idx_entities_project ON entities(project, canonical_name);
             CREATE INDEX IF NOT EXISTS idx_entity_aliases_lookup ON entity_aliases(project, alias_norm);
             CREATE INDEX IF NOT EXISTS idx_facts_project_hot ON facts(project, staleness_tier, status);
             CREATE INDEX IF NOT EXISTS idx_facts_slot ON facts(claim_slot, status, valid_from_epoch);
             CREATE TABLE IF NOT EXISTS fact_revision_tags (
               fact_id TEXT NOT NULL REFERENCES facts(fact_id),
               revision TEXT NOT NULL,
               tag TEXT NOT NULL,
               PRIMARY KEY (fact_id, revision, tag)
             );
             CREATE INDEX IF NOT EXISTS idx_fact_revision_tags_fact ON fact_revision_tags(fact_id);
             CREATE INDEX IF NOT EXISTS idx_facts_slot_card ON facts(claim_slot, slot_cardinality, valid_from_epoch);
             CREATE INDEX IF NOT EXISTS idx_facts_logical_slot ON facts(subject_entity_id, project, predicate);
             CREATE INDEX IF NOT EXISTS idx_facts_subject ON facts(subject_entity_id, status);
             CREATE INDEX IF NOT EXISTS idx_facts_object ON facts(object_entity_id);
             CREATE INDEX IF NOT EXISTS idx_fact_supports_passage ON fact_supports(passage_id);
             CREATE TABLE IF NOT EXISTS fact_assertions (
               assertion_id TEXT PRIMARY KEY,
               fact_id TEXT NOT NULL REFERENCES facts(fact_id),
               project TEXT NOT NULL,
               scope TEXT NOT NULL DEFAULT '',
               claim_slot TEXT NOT NULL,
               subject_entity_id TEXT NOT NULL,
               predicate TEXT NOT NULL,
               object_text TEXT NOT NULL,
               object_entity_id TEXT,
               slot_cardinality TEXT NOT NULL,
               fact_semantics TEXT NOT NULL,
               valid_from TEXT NOT NULL,
               valid_from_epoch INTEGER NOT NULL,
               authority INTEGER NOT NULL,
               tags TEXT NOT NULL DEFAULT '',
               extractor_id TEXT NOT NULL,
               created_at TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_assertions_subject ON fact_assertions(subject_entity_id, project, predicate);
             CREATE INDEX IF NOT EXISTS idx_assertions_fact ON fact_assertions(fact_id);
             CREATE TABLE IF NOT EXISTS fact_support_groups (
               group_id TEXT NOT NULL,
               assertion_id TEXT NOT NULL REFERENCES fact_assertions(assertion_id),
               passage_id TEXT NOT NULL REFERENCES passages(id),
               span_start INTEGER NOT NULL,
               span_end INTEGER NOT NULL,
               span_digest TEXT NOT NULL,
               group_size INTEGER NOT NULL DEFAULT 1,
               PRIMARY KEY (group_id, passage_id, span_start, span_end)
             );
             CREATE INDEX IF NOT EXISTS idx_fact_support_groups_assertion ON fact_support_groups(assertion_id);
             CREATE INDEX IF NOT EXISTS idx_fact_support_groups_passage ON fact_support_groups(passage_id);
             CREATE TABLE IF NOT EXISTS fact_edges (
               edge_id TEXT PRIMARY KEY,
               project TEXT NOT NULL,
               from_fact_id TEXT NOT NULL REFERENCES facts(fact_id),
               to_fact_id TEXT NOT NULL REFERENCES facts(fact_id),
               edge_type TEXT NOT NULL,
               revision TEXT NOT NULL DEFAULT '',
               created_at TEXT NOT NULL,
               UNIQUE(project, from_fact_id, to_fact_id, edge_type)
             );
             CREATE INDEX IF NOT EXISTS idx_fact_edges_from ON fact_edges(from_fact_id);
             CREATE INDEX IF NOT EXISTS idx_fact_edges_to ON fact_edges(to_fact_id);
             CREATE INDEX IF NOT EXISTS idx_fact_edges_project_type ON fact_edges(project, edge_type);
             CREATE TABLE IF NOT EXISTS ranking_feedback (
               id INTEGER PRIMARY KEY AUTOINCREMENT,
               project TEXT NOT NULL,
               target_kind TEXT NOT NULL,
               target_id TEXT NOT NULL,
               signal TEXT NOT NULL,
               scope TEXT NOT NULL DEFAULT '',
               actor TEXT NOT NULL,
               created_at TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_ranking_feedback_target ON ranking_feedback(project, target_kind, target_id);
             CREATE TABLE IF NOT EXISTS fact_retractions (
               fact_id TEXT NOT NULL REFERENCES facts(fact_id),
               project TEXT NOT NULL,
               retracted_at TEXT NOT NULL,
               actor TEXT NOT NULL,
               reason TEXT NOT NULL DEFAULT '',
               PRIMARY KEY (fact_id, project)
             );",
        )?;
        // Schema-version guard: a pre-M2 revisions table lacks the lifecycle
        // columns and would otherwise silently degrade every read.
        let cols: Vec<String> = {
            let mut cstmt = conn.prepare("PRAGMA table_info(revisions)")?;
            cstmt
                .query_map([], |row| row.get::<_, String>(1))
                .map(|rows| rows.filter_map(|r| r.ok()).collect())
                .unwrap_or_default()
        };
        if !cols.is_empty() && !cols.iter().any(|c| c == "claim_key") {
            return Err(StoreError::SchemaMismatch {
                detail: "revisions table predates the M2 lifecycle schema; rebuild the store from snapshots".to_string(),
            });
        }
        // Additive M3.5-B migration: revision-specific citation URLs are
        // mutable manifest metadata carried per revision, unlike the source
        // row's first-write fallback. Existing databases gain the column in
        // place; fresh databases already have it in the CREATE TABLE above.
        if !cols.is_empty() && !cols.iter().any(|c| c == "revision_url") {
            conn.execute("ALTER TABLE revisions ADD COLUMN revision_url TEXT NOT NULL DEFAULT ''", [])?;
        }
        // Additive M3.6-B migration: durable facts carry a small normalized
        // semantic concept vocabulary used by derived FTS/embeddings. Existing
        // databases gain an empty-tag column in place; canonical rows are never
        // rewritten by the migration itself.
        let fcols: Vec<String> = {
            let mut fstmt = conn.prepare("PRAGMA table_info(facts)")?;
            fstmt
                .query_map([], |row| row.get::<_, String>(1))
                .map(|rows| rows.filter_map(|r| r.ok()).collect())
                .unwrap_or_default()
        };
        if !fcols.is_empty() && !fcols.iter().any(|c| c == "tags") {
            conn.execute("ALTER TABLE facts ADD COLUMN tags TEXT NOT NULL DEFAULT ''", [])?;
        }
        // Additive M3.6-B episodic/membership migration: rows written before
        // fact_semantics existed carry ''. Readers normalize '' to the
        // cardinality-derived default (state for single, membership for
        // multi), preserving the pre-existing write contract exactly.
        if !fcols.is_empty() && !fcols.iter().any(|c| c == "fact_semantics") {
            conn.execute("ALTER TABLE facts ADD COLUMN fact_semantics TEXT NOT NULL DEFAULT ''", [])?;
        }
        // Additive M3.6-C hardening migration: conjunctive support groups
        // record their write-time cardinality so a compliance purge (or any
        // partial row loss) can never leave a shrunken group looking
        // complete — completeness requires ALL originally written spans.
        {
            let mut gstmt = conn.prepare("PRAGMA table_info(fact_support_groups)")?;
            let gcols: Vec<String> = gstmt
                .query_map([], |row| row.get::<_, String>(1))?
                .filter_map(|c| c.ok())
                .collect();
            if !gcols.is_empty() && !gcols.iter().any(|c| c == "group_size") {
                conn.execute("ALTER TABLE fact_support_groups ADD COLUMN group_size INTEGER NOT NULL DEFAULT 1", [])?;
                // Backfill exact write-time cardinalities: unmolested stores
                // still carry every row of each group, so the true size is
                // the row count per group. (M3.6-C predates any release, so
                // this migration exists for development stores only.)
                conn.execute(
                    "UPDATE fact_support_groups SET group_size = (SELECT COUNT(*) FROM fact_support_groups g2 WHERE g2.group_id = fact_support_groups.group_id)",
                    [],
                )?;
            }
        }
        // Normalize legacy CSV audiences into the join table on every open.
        // INSERT OR IGNORE makes the backfill idempotent; the CSV column
        // remains only the write-input compatibility representation.
        backfill_revision_audiences(&conn)?;
        repair_pre_m36b_multi_timelines(&conn)?;
        upgrade_fact_fts_format(&conn)?;
        // Tombstone-identity migration: pre-hardening tombstones carry no
        // digest/byte-length, so reimport exactness is unverifiable for them
        // and those ids stay burned (fail-closed). All later deletions record
        // identity and permit exact late-arrival reimport only.
        let tcols: Vec<String> = {
            let mut tstmt = conn.prepare("PRAGMA table_info(revision_tombstones)")?;
            tstmt
                .query_map([], |row| row.get::<_, String>(1))
                .map(|rows| rows.filter_map(|r| r.ok()).collect())
                .unwrap_or_default()
        };
        // Each column independently: a crash or failure between the two ALTERs
        // must not leave the second permanently skipped because the first
        // already exists.
        if !tcols.is_empty() && !tcols.iter().any(|c| c == "digest") {
            conn.execute("ALTER TABLE revision_tombstones ADD COLUMN digest TEXT NOT NULL DEFAULT ''", [])?;
        }
        if !tcols.is_empty() && !tcols.iter().any(|c| c == "bytes") {
            conn.execute("ALTER TABLE revision_tombstones ADD COLUMN bytes INTEGER NOT NULL DEFAULT 0", [])?;
        }
        Ok(Store {
            conn,
            mutation_gen: std::cell::Cell::new(0),
            edge_scans: std::cell::Cell::new(0),
            slot_lookup_queries: std::cell::Cell::new(0),
            slot_member_queries: std::cell::Cell::new(0),
            slot_metadata_scans: std::cell::Cell::new(0),
            eligibility_cache: std::cell::RefCell::new(Vec::new()),
            passage_count_cache: std::cell::RefCell::new(None),
            dense_cache: std::cell::RefCell::new(None),
            edge_graph_cache: std::cell::RefCell::new(None),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotStats {
    pub revisions: usize,
    pub passages: usize,
    pub facts: usize,
}

impl Store {
    pub fn snapshot_database(src: &std::path::Path, dst: &std::path::Path) -> Result<(), StoreError> {
        if dst.exists() {
            return Err(StoreError::SchemaMismatch { detail: format!("snapshot destination already exists: {}", dst.display()) });
        }
        let target = dst.to_str().ok_or_else(|| StoreError::SchemaMismatch { detail: format!("snapshot path is not utf-8: {}", dst.display()) })?;
        let escaped = target.replace('\'', "''");
        let conn = Connection::open(src)?;
        conn.execute_batch(&format!("VACUUM INTO '{escaped}'"))?;
        Ok(())
    }

    pub fn validate_snapshot(path: &std::path::Path) -> Result<SnapshotStats, StoreError> {
        if !path.is_file() {
            return Err(StoreError::SchemaMismatch { detail: format!("snapshot is not a file: {}", path.display()) });
        }
        let conn = Connection::open(path)?;
        let integrity: Vec<String> = {
            let mut stmt = conn.prepare("PRAGMA integrity_check")?;
            let rows = stmt.query_map([], |row| row.get(0))?.collect::<Result<_, _>>()?;
            rows
        };
        if integrity.len() != 1 || integrity[0] != "ok" {
            return Err(StoreError::SchemaMismatch { detail: format!("sqlite integrity_check failed for {}: {}", path.display(), integrity.join("; ")) });
        }
        for table in [
            "sources", "revisions", "audit_events", "revocations", "supports", "kv_meta",
            "embeddings", "passages", "citations", "revision_tombstones", "idempotency_events",
            "tier2_meta", "usage_events", "revision_audiences", "entities", "entity_aliases",
            "facts", "fact_idempotency_keys", "fact_supports", "passages_fts", "facts_fts",
            "passage_entities",
        ] {
            let exists: i64 = conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                params![table],
                |row| row.get(0),
            )?;
            if exists == 0 {
                return Err(StoreError::SchemaMismatch { detail: format!("snapshot {} is missing required table {table}", path.display()) });
            }
        }
        let revisions: i64 = conn.query_row("SELECT COUNT(*) FROM revisions", [], |row| row.get(0))?;
        let passages: i64 = conn.query_row("SELECT COUNT(*) FROM passages", [], |row| row.get(0))?;
        let facts: i64 = conn.query_row("SELECT COUNT(*) FROM facts", [], |row| row.get(0))?;
        if revisions == 0 || passages == 0 {
            return Err(StoreError::SchemaMismatch { detail: format!("snapshot {} has no populated corpus rows", path.display()) });
        }
        Ok(SnapshotStats { revisions: revisions as usize, passages: passages as usize, facts: facts as usize })
    }
}


/// Write the normalized audience grants for one revision inside the caller's
/// transaction. `audience_csv` remains the transport/write-input encoding;
/// eligibility readers never parse it and use only these rows.
pub(crate) fn sync_revision_audiences_tx(
    conn: &Connection,
    revision: &str,
    audience_csv: &str,
) -> Result<(), StoreError> {
    for project in audience_csv.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        conn.execute(
            "INSERT OR IGNORE INTO revision_audiences (revision, project) VALUES (?1, ?2)",
            rusqlite::params![revision, project],
        )?;
    }
    Ok(())
}


/// Idempotent repair for the pre-PR-#246 cardinality bug that applied
/// singleton belief-revision transitions to episodic multi rows. Corrupted
/// multi rows are restored as active open episodes. Rows that were already
/// active and carry an explicit closed valid_until interval are legitimate
/// episodic history and are deliberately preserved. Cross-cardinality
/// duplicate folds from those databases cannot be split retroactively without
/// re-extraction; this migration repairs timeline state only.
fn repair_pre_m36b_multi_timelines(conn: &Connection) -> Result<(), StoreError> {
    let done: Option<String> = conn.query_row(
        "SELECT value FROM kv_meta WHERE key = 'multi_timeline_repaired_v1'",
        [],
        |row| row.get(0),
    ).ok();
    if done.as_deref() == Some("1") {
        return Ok(());
    }
    // The migration is atomic: any failure partway through rolls back every
    // row repair and audit write, so a crash cannot leave a half-repaired
    // timeline with the completion marker unset (which would re-corrupt on
    // the next open) or set (which would never heal).
    conn.execute_batch("SAVEPOINT repair_multi_timelines")?;
    let result = repair_pre_m36b_multi_timelines_inner(conn);
    match result {
        Ok(()) => {
            conn.execute_batch("RELEASE repair_multi_timelines")?;
            Ok(())
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK TO repair_multi_timelines");
            let _ = conn.execute_batch("RELEASE repair_multi_timelines");
            Err(e)
        }
    }
}

fn repair_pre_m36b_multi_timelines_inner(conn: &Connection) -> Result<(), StoreError> {
    let affected_slots: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT claim_slot FROM facts WHERE slot_cardinality = 'multi'
             AND (status IN ('conflicted','superseded') OR supersedes_fact_id IS NOT NULL)"
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    let changed = conn.execute(
        "UPDATE facts SET status = 'active', supersedes_fact_id = NULL,
            valid_until = NULL, valid_until_epoch = NULL, staleness_tier = 'hot'
         WHERE slot_cardinality = 'multi'
           AND (status IN ('conflicted','superseded') OR supersedes_fact_id IS NOT NULL)",
        [],
    )?;
    if changed > 0 {
        conn.execute(
            "INSERT INTO audit_events (ts, event, revision, detail) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![crate::types::now_iso(), "fact-timeline-repaired", "facts:multi", format!("repaired {changed} pre-M3.6-B corrupted multi rows")],
        )?;
    }
    // Recompute singleton siblings in contaminated slots. A single call is
    // sufficient because apply_belief_revision_tx reloads the complete slot.
    for slot in affected_slots {
        let single_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM facts WHERE claim_slot = ?1 AND slot_cardinality = 'single'",
            rusqlite::params![slot],
            |row| row.get(0),
        )?;
        if single_count == 1 {
            // apply_belief_revision_tx returns early for a lone single row
            // (rows.len() <= 1), so a singleton contaminated by the old
            // cross-cardinality bug would never heal through recomputation.
            // A lone row has no competitors: active/open is the only correct
            // state for it.
            let healed = conn.execute(
                "UPDATE facts SET status = 'active', valid_until = NULL, valid_until_epoch = NULL,
                    supersedes_fact_id = NULL, staleness_tier = 'hot'
                 WHERE claim_slot = ?1 AND slot_cardinality = 'single'
                   AND (status IN ('conflicted','superseded') OR supersedes_fact_id IS NOT NULL)",
                rusqlite::params![slot],
            )?;
            if healed > 0 {
                conn.execute(
                    "INSERT INTO audit_events (ts, event, revision, detail) VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![crate::types::now_iso(), "fact-timeline-repaired", format!("facts:{}", slot), format!("repaired {healed} lone contaminated singleton rows")],
                )?;
            }
            continue;
        }
        let sql = format!("SELECT {} FROM facts WHERE claim_slot = ?1 AND slot_cardinality = 'single' ORDER BY valid_from_epoch, fact_id LIMIT 1", crate::facts::FACT_COLUMNS);
        let row = conn.query_row(&sql, rusqlite::params![slot], crate::facts::fact_from_row).ok();
        if let Some(row) = row {
            crate::facts::timeline::apply_belief_revision_tx(conn, &row)?;
        }
    }
    conn.execute(
        "INSERT OR REPLACE INTO kv_meta (key, value) VALUES ('multi_timeline_repaired_v1', '1')",
        [],
    )?;
    Ok(())
}

/// Atomic, idempotent upgrade of the derived facts FTS format. Stores written
/// before `fact-fts-v2` carry rows whose indexed text baked in the durable
/// tag union, so a revoked tag keeps matching lexically until the next manual
/// rebuild. Because the table is derived state, the upgrade is a pure SQL
/// rebuild with zero neural inference; it runs once on open, inside a
/// savepoint, and records completion in kv_meta so a crash can never leave a
/// half-upgraded index behind the completion marker.
fn upgrade_fact_fts_format(conn: &Connection) -> Result<(), StoreError> {
    let done: Option<String> = conn.query_row(
        "SELECT value FROM kv_meta WHERE key = 'fact_fts_format'",
        [],
        |row| row.get(0),
    ).ok();
    if done.as_deref() == Some(crate::facts::write::FACT_FTS_FORMAT_VERSION) {
        return Ok(());
    }
    conn.execute_batch("SAVEPOINT upgrade_fact_fts_format")?;
    let result = upgrade_fact_fts_format_inner(conn);
    match result {
        Ok(()) => {
            conn.execute_batch("RELEASE upgrade_fact_fts_format")?;
            Ok(())
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK TO upgrade_fact_fts_format");
            let _ = conn.execute_batch("RELEASE upgrade_fact_fts_format");
            Err(e)
        }
    }
}

fn upgrade_fact_fts_format_inner(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch("
        DROP TABLE IF EXISTS facts_fts;
        CREATE VIRTUAL TABLE facts_fts USING fts5(fact_id UNINDEXED, index_text);
    ")?;
    crate::facts::write::rebuild_facts_fts_conn(conn)?;
    conn.execute(
        "INSERT OR REPLACE INTO kv_meta (key, value) VALUES ('fact_fts_format', ?1)",
        rusqlite::params![crate::facts::write::FACT_FTS_FORMAT_VERSION],
    )?;
    Ok(())
}

/// Idempotent upgrade backfill for databases written before the normalized
/// audience table existed. Rows are derived exclusively from live revisions;
/// deletion purges join rows with the revision, so tombstones never recreate
/// grants.
fn backfill_revision_audiences(conn: &Connection) -> Result<(), StoreError> {
    let mut stmt = conn.prepare("SELECT revision, audience FROM revisions")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (revision, audience) = row?;
        sync_revision_audiences_tx(conn, &revision, &audience)?;
    }
    Ok(())
}
