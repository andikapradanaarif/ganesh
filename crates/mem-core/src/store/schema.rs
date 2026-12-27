use rusqlite::Connection;
use super::*;

/// Three-way startup integrity proof (H1): `passages` ↔ `passage_fts_map` ↔
/// `passages_fts` must agree exactly for the index to be trustworthy.
/// `passages.id` and `passage_fts_map.passage_id` are PRIMARY KEYs and
/// `passages_fts.rowid` is unique per row, so equal cardinality across all
/// three tables plus `NOT EXISTS(divergent row)` mathematically proves:
/// (1) zero duplicate `passage_id` in `passages_fts` — a duplicate would
/// leave some canonical passage unmapped, failing the probe or the count;
/// (2) exact set equality `passages.id == passages_fts.passage_id` — any FTS
/// row whose passage is missing canonically fails the `p.id IS NULL` arm;
/// (3) exact 1-to-1 docid bijection `passages_fts ↔ passage_fts_map`.
/// An empty FTS table trivially passes: nothing is indexed, nothing to verify.
fn fts_three_way_consistent(conn: &Connection) -> Result<bool, StoreError> {
    let passage_rows: i64 = conn.query_row("SELECT COUNT(*) FROM passages", [], |r| r.get(0))?;
    let fts_rows: i64 = conn.query_row("SELECT COUNT(*) FROM passages_fts", [], |r| r.get(0))?;
    let map_rows: i64 = conn.query_row("SELECT COUNT(*) FROM passage_fts_map", [], |r| r.get(0))?;
    if passage_rows != fts_rows || map_rows != fts_rows {
        return Ok(false);
    }
    if fts_rows == 0 {
        return Ok(true);
    }
    let divergent: i64 = conn.query_row(
        "SELECT NOT EXISTS(
             SELECT 1
             FROM passages_fts f
             LEFT JOIN passage_fts_map m ON m.passage_id = f.passage_id
             LEFT JOIN passages p ON p.id = f.passage_id
             WHERE p.id IS NULL OR m.fts_rowid IS NULL OR m.fts_rowid != f.rowid
         )",
        [],
        |r| r.get(0),
    )?;
    Ok(divergent == 1)
}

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
             CREATE TABLE IF NOT EXISTS embedding_migration_passages (
               target_model TEXT NOT NULL,
               target_dim INTEGER NOT NULL,
               passage_id TEXT NOT NULL,
               vector BLOB NOT NULL,
               text_digest TEXT NOT NULL DEFAULT '',
               PRIMARY KEY (target_model, passage_id)
             );
             CREATE TABLE IF NOT EXISTS embedding_migration_facts (
               target_model TEXT NOT NULL,
               target_dim INTEGER NOT NULL,
               fact_id TEXT NOT NULL,
               vector BLOB NOT NULL,
               text_digest TEXT NOT NULL DEFAULT '',
               PRIMARY KEY (target_model, fact_id)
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
             CREATE INDEX IF NOT EXISTS idx_mig_passages_pid ON embedding_migration_passages(passage_id);
             CREATE INDEX IF NOT EXISTS idx_mig_facts_fid ON embedding_migration_facts(fact_id);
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
             CREATE INDEX IF NOT EXISTS idx_facts_claim_identity ON facts(project, subject_entity_id, predicate, scope, slot_cardinality, valid_from_epoch);
             CREATE INDEX IF NOT EXISTS idx_facts_open_slot ON facts(project, subject_entity_id, predicate, scope, slot_cardinality, valid_from_epoch DESC, authority DESC, fact_id ASC) WHERE status IN ('active', 'conflicted') AND valid_until_epoch IS NULL;
             CREATE INDEX IF NOT EXISTS idx_facts_logical_slot ON facts(subject_entity_id, project, predicate);
             CREATE INDEX IF NOT EXISTS idx_facts_subject ON facts(subject_entity_id, status);
             CREATE INDEX IF NOT EXISTS idx_facts_object ON facts(object_entity_id);
             CREATE INDEX IF NOT EXISTS idx_fact_supports_passage ON fact_supports(passage_id);
             CREATE INDEX IF NOT EXISTS idx_revisions_supersedes ON revisions(supersedes);
             CREATE INDEX IF NOT EXISTS idx_tombstones_supersedes ON revision_tombstones(supersedes);
             CREATE TABLE IF NOT EXISTS passage_fts_map (passage_id TEXT PRIMARY KEY, fts_rowid INTEGER NOT NULL);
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
        for tbl in ["embedding_migration_passages", "embedding_migration_facts"] {
            let mut stmt = conn.prepare(&format!("PRAGMA table_info({tbl})"))?;
            let cols: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .filter_map(|r| r.ok())
                .collect();
            if !cols.is_empty() && !cols.iter().any(|c| c == "text_digest") {
                conn.execute_batch(&format!(
                    "ALTER TABLE {tbl} ADD COLUMN text_digest TEXT NOT NULL DEFAULT '';"
                ))?;
            }
        }
        // Schema-version guard: v1 stores carry every lifecycle/fact column
        // from creation. A database missing any of them predates the v1
        // schema and is rejected fail-closed — pre-launch dev stores are
        // never silently reshaped; rebuild from snapshots instead.
        let cols: Vec<String> = {
            let mut cstmt = conn.prepare("PRAGMA table_info(revisions)")?;
            cstmt
                .query_map([], |row| row.get::<_, String>(1))
                .map(|rows| rows.filter_map(|r| r.ok()).collect())
                .unwrap_or_default()
        };
        for required in ["claim_key", "revision_url"] {
            if !cols.is_empty() && !cols.iter().any(|c| c == required) {
                return Err(StoreError::SchemaMismatch {
                    detail: format!("revisions table predates the v1 schema (missing {required}); rebuild the store from snapshots"),
                });
            }
        }
        let fcols: Vec<String> = {
            let mut fstmt = conn.prepare("PRAGMA table_info(facts)")?;
            fstmt
                .query_map([], |row| row.get::<_, String>(1))
                .map(|rows| rows.filter_map(|r| r.ok()).collect())
                .unwrap_or_default()
        };
        for required in ["tags", "fact_semantics"] {
            if !fcols.is_empty() && !fcols.iter().any(|c| c == required) {
                return Err(StoreError::SchemaMismatch {
                    detail: format!("facts table predates the v1 schema (missing {required}); rebuild the store from snapshots"),
                });
            }
        }
        // The v1 facts table scopes idempotency per project; the pre-v1
        // global-UNIQUE shape is rejected rather than rebuilt in place.
        let facts_ddl: Option<String> = conn
            .query_row("SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'facts'", [], |r| r.get(0))
            .ok();
        if facts_ddl.as_deref().is_some_and(|sql| sql.contains("idempotency_key TEXT NOT NULL UNIQUE")) {
            return Err(StoreError::SchemaMismatch {
                detail: "facts table predates the v1 project-scoped idempotency schema; rebuild the store from snapshots".to_string(),
            });
        }
        {
            let mut gstmt = conn.prepare("PRAGMA table_info(fact_support_groups)")?;
            let gcols: Vec<String> = gstmt
                .query_map([], |row| row.get::<_, String>(1))?
                .filter_map(|c| c.ok())
                .collect();
            if !gcols.is_empty() && !gcols.iter().any(|c| c == "group_size") {
                return Err(StoreError::SchemaMismatch {
                    detail: "fact_support_groups table predates the v1 schema (missing group_size); rebuild the store from snapshots".to_string(),
                });
            }
        }
        let tcols: Vec<String> = {
            let mut tstmt = conn.prepare("PRAGMA table_info(revision_tombstones)")?;
            tstmt
                .query_map([], |row| row.get::<_, String>(1))
                .map(|rows| rows.filter_map(|r| r.ok()).collect())
                .unwrap_or_default()
        };
        for required in ["digest", "bytes"] {
            if !tcols.is_empty() && !tcols.iter().any(|c| c == required) {
                return Err(StoreError::SchemaMismatch {
                    detail: format!("revision_tombstones table predates the v1 schema (missing {required}); rebuild the store from snapshots"),
                });
            }
        }
        // VACUUM-safe passage→FTS-rowid mapping integrity (G1): the mapping
        // table is derived indexing state (like passage_entities), so any
        // divergence from an exact bijection with `passages_fts` is repaired
        // once, atomically, on open — zero manual rebuild. The empty-map case
        // covers pre-existing v1 stores written before the table existed;
        // count-mismatch and row-level divergence cover partial writes and
        // permuted docids left by mixed-version rebuilds. Because
        // `passage_fts_map.passage_id` is PRIMARY KEY and `passages_fts.rowid`
        // is unique per FTS row, `map_rows == fts_rows` combined with the
        // NOT-EXISTS probe mathematically proves an exact 1-to-1 bijection —
        // catching empty, partial, dangling AND permuted mappings. An empty
        // FTS table means a fresh store: nothing to verify either way.
        // `passages.rowid` is never trusted for any of this: without INTEGER
        // PRIMARY KEY, VACUUM INTO may renumber it while FTS5 docids stay
        // fixed, which is exactly why the decoupled mapping exists.
        if !fts_three_way_consistent(&conn)? {
            let passage_rows: i64 = conn.query_row("SELECT COUNT(*) FROM passages", [], |r| r.get(0))?;
            let fts_rows: i64 = conn.query_row("SELECT COUNT(*) FROM passages_fts", [], |r| r.get(0))?;
            let mut repaired = false;
            // Tier 1 — map-only repair: when canonical passages and the FTS
            // table agree in cardinality, the damage is confined to the
            // mapping (empty/partial/permuted) and the FTS table itself is
            // trustworthy — rebuilding it would be pure waste. The plain
            // INSERT (never INSERT OR REPLACE) fails immediately on a PK
            // conflict if the FTS table secretly carries duplicate
            // passage_ids — exactly the case Tier 2 exists for.
            if passage_rows == fts_rows {
                let attempt = (|| -> Result<bool, StoreError> {
                    let tx = conn.unchecked_transaction()?;
                    tx.execute_batch("DELETE FROM passage_fts_map")?;
                    match tx.execute_batch(
                        "INSERT INTO passage_fts_map (passage_id, fts_rowid)
                         SELECT passage_id, rowid FROM passages_fts;",
                    ) {
                        Ok(()) => {}
                        Err(e) => return Err(e.into()),
                    }
                    if fts_three_way_consistent(&tx)? {
                        tx.commit()?;
                        Ok(true)
                    } else {
                        Ok(false)
                    }
                })();
                match attempt {
                    Ok(true) => repaired = true,
                    _ => {
                        // Roll back whatever Tier 1 staged — duplicate FTS
                        // passage_ids or a residual divergence mean the FTS
                        // table itself cannot be trusted.
                        let _ = conn.execute_batch("ROLLBACK");
                    }
                }
            }
            // Tier 2 — canonical lexical rebuild: duplicate FTS rows, missing
            // FTS rows, orphaned deleted FTS rows (the damaged-upgrade shape
            // where canonical passages and the index disagree), or a Tier 1
            // PK conflict all converge here. Validated BEFORE commit — a
            // rebuild that cannot reach consistency is corruption this store
            // must not open over, so fail closed.
            if !repaired {
                let tx = conn.unchecked_transaction()?;
                super::import::rebuild_passage_lexical_index_tx(&tx)?;
                if !fts_three_way_consistent(&tx)? {
                    return Err(StoreError::SchemaMismatch {
                        detail: "passage lexical index rebuild failed to restore passages/passages_fts/passage_fts_map consistency".to_string(),
                    });
                }
                tx.commit()?;
            }
        }
        // Docid uniqueness enforced AFTER the integrity repair so a
        // pre-existing corrupt DB (duplicate fts_rowid entries) repairs
        // cleanly before the unique index can exist. New writes then fail
        // closed on any docid collision instead of silently double-mapping.
        conn.execute_batch(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_passage_fts_map_rowid ON passage_fts_map(fts_rowid);",
        )?;
        upgrade_fact_fts_format(&conn)?;
        Ok(Store {
            conn,
            mutation_gen: std::cell::Cell::new(0),
            edge_scans: std::cell::Cell::new(0),
            slot_lookup_queries: std::cell::Cell::new(0),
            slot_member_queries: std::cell::Cell::new(0),
            all_revision_meta_calls: std::cell::Cell::new(0),
            citation_targeted_sql_ops: std::cell::Cell::new(0),
            slot_metadata_scans: std::cell::Cell::new(0),
            eligibility_cache: std::cell::RefCell::new(Vec::new()),
            passage_count_cache: std::cell::RefCell::new(None),
            dense_cache: std::cell::RefCell::new(None),
            edge_graph_cache: std::cell::RefCell::new(None),
            embed_space_cache: std::cell::RefCell::new(None),
            embed_mismatch_warned: std::cell::Cell::new(false),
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
            "passage_entities", "fact_assertions", "fact_support_groups", "fact_edges",
            "fact_retractions", "ranking_feedback",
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


/// Stamp the derived facts-FTS format watermark. Fresh (fact-free) stores
/// are born in the current format — the write path and `rebuild_index`
/// produce only current-format rows — so the watermark is simply recorded.
/// Stores already at the version no-op. A store carrying fact rows without
/// the watermark predates the v1 format and is rejected fail-closed rather
/// than silently reshaped: rebuild from snapshots.
fn upgrade_fact_fts_format(conn: &Connection) -> Result<(), StoreError> {
    let done: Option<String> = conn.query_row(
        "SELECT value FROM kv_meta WHERE key = 'fact_fts_format'",
        [],
        |row| row.get(0),
    ).ok();
    if done.as_deref() == Some(crate::facts::write::FACT_FTS_FORMAT_VERSION) {
        return Ok(());
    }
    let fact_rows: i64 = conn.query_row("SELECT COUNT(*) FROM facts", [], |row| row.get(0))?;
    if fact_rows > 0 {
        return Err(StoreError::SchemaMismatch {
            detail: "facts index predates the v1 FTS format; rebuild the store from snapshots".to_string(),
        });
    }
    conn.execute(
        "INSERT OR REPLACE INTO kv_meta (key, value) VALUES ('fact_fts_format', ?1)",
        rusqlite::params![crate::facts::write::FACT_FTS_FORMAT_VERSION],
    )?;
    Ok(())
}
