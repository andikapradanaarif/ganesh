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
               audience TEXT NOT NULL DEFAULT ''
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
             CREATE TABLE IF NOT EXISTS passage_entities(entity TEXT NOT NULL, passage_id TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS idx_passage_entities_entity ON passage_entities(entity);
             CREATE INDEX IF NOT EXISTS idx_revisions_article ON revisions(article_id);
             CREATE INDEX IF NOT EXISTS idx_passages_revision ON passages(revision);
             CREATE INDEX IF NOT EXISTS idx_supports_claim ON supports(claim_revision);
             CREATE INDEX IF NOT EXISTS idx_supports_support ON supports(support_revision);
             CREATE INDEX IF NOT EXISTS idx_revocations_rev_project ON revocations(revision, project);
             CREATE INDEX IF NOT EXISTS idx_tier2_meta_revision ON tier2_meta(revision);
             CREATE INDEX IF NOT EXISTS idx_usage_events_revision ON usage_events(revision);",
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
            eligibility_cache: std::cell::RefCell::new(Vec::new()),
            passage_count_cache: std::cell::RefCell::new(None),
            dense_cache: std::cell::RefCell::new(None),
        })
    }
}
