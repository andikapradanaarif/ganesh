use crate::citation;
use crate::segment;
use crate::types::{CitationOpen, ManifestEntry, SourceInfo};
use rusqlite::{params, Connection};
use std::fmt;

#[derive(Debug)]
pub enum StoreError {
    Sqlite(rusqlite::Error),
    /// Lifecycle window dates must be real calendar dates — malformed strings
    /// silently corrupt visibility ordering because windows compare lexicographically.
    InvalidLifecycleDate { revision: String, field: String, value: String },
    /// The on-disk schema predates the M2 lifecycle columns — fail loud
    /// instead of silently degrading every read to insufficient_context.
    SchemaMismatch { detail: String },
    /// Snapshot bytes do not match the digest recorded in the manifest.
    DigestMismatch { article_id: String, expected: String, actual: String },
    /// A revision identifier already exists with different bytes.
    ReusedRevisionConflict { revision: String },
    Utf8(std::str::Utf8Error),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Sqlite(e) => write!(f, "sqlite: {e}"),
            StoreError::InvalidLifecycleDate { revision, field, value } => {
                write!(f, "invalid lifecycle date for {revision}: {field} = {value:?} is not a real calendar date")
            }
            StoreError::SchemaMismatch { detail } => write!(f, "schema mismatch: {detail}"),
            StoreError::DigestMismatch { article_id, expected, actual } => {
                write!(f, "digest mismatch for {article_id}: manifest {expected}, snapshot {actual}")
            }
            StoreError::ReusedRevisionConflict { revision } => {
                write!(f, "revision {revision} already imported with different bytes")
            }
            StoreError::Utf8(e) => write!(f, "utf8: {e}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        StoreError::Sqlite(e)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ImportOutcome {
    Imported { passages: usize },
    AlreadyPresent { passages: usize },
}

/// Transaction-scoped insertion core shared by `import_snapshot` and composed
/// writes (inline evidence + tier-2 record committing atomically). Validation
/// is the caller's responsibility — see `validate_import`.
pub fn import_rows_tx(tx: &Connection, entry: &ManifestEntry, bytes: &[u8], extra: Option<(&str, &str)>) -> Result<(), StoreError> {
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
        let now = crate::types::now_iso();
        // A (re)imported revision supersedes any deletion tombstone of the
        // same id: the live row is the linkage authority again. Reaching this
        // line means exactness was proven above.
        tx.execute("DELETE FROM revision_tombstones WHERE revision = ?1", params![entry.revision])?;
        tx.execute(
            "INSERT INTO revisions (revision, article_id, digest, bytes, effective_from, effective_until, occurred_at, ingested_at, author, source_type, project, scope, authority, supersedes, supersede_mode, claim_key, audience)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
            params![
                entry.revision, entry.article_id, actual, bytes.len() as i64,
                entry.effective_from, entry.effective_until, entry.occurred_at, now,
                entry.author, entry.source_type, entry.project, entry.scope, entry.authority,
                entry.supersedes, entry.supersede_mode, entry.claim_key, entry.audience,
            ],
        )?;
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
        }
        // Dense embeddings for hybrid recall: embedded view carries the
        // metadata context header; stored verbatim text stays untouched.
        if crate::embed::available() {
            let rendered: Vec<String> = passages
                .iter()
                .map(|p| {
                    let section = if p.section.is_empty() { "(lead)".to_string() } else { p.section.join(" > ") };
                    crate::search::rendered_context_text(
                        entry.occurred_at.as_deref().unwrap_or(""),
                        &entry.source_type,
                        &entry.author,
                        &entry.title,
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
            }
        }
    Ok(())
}


pub struct Store {
    pub conn: Connection,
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
        Ok(Store { conn })
    }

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
        self.import_snapshot_with_event_hook(entry, bytes, extra, |_| Ok(()))
    }

    /// Import exactly like `import_snapshot_with_event`, additionally running
    /// `hook` INSIDE the same transaction — owner corrections use this to
    /// carry tier-2 typed metadata atomically, so a crash can never commit
    /// the corrected revision without its metadata row (or vice versa).
    /// Hook errors abort the transaction; nothing is discarded.
    pub fn import_snapshot_with_event_hook(
        &mut self,
        entry: &ManifestEntry,
        bytes: &[u8],
        extra: Option<(&str, &str)>,
        hook: impl FnOnce(&Connection) -> Result<(), StoreError>,
    ) -> Result<ImportOutcome, StoreError> {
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
        if let Some((tdigest, tbytes)) = self
            .conn
            .query_row(
                "SELECT digest, bytes FROM revision_tombstones WHERE revision = ?1",
                params![entry.revision],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .ok()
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
        import_rows_tx(&tx, entry, bytes, extra)?;
        hook(&tx)?;
        tx.commit()?;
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
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let populate = self.rebuild_index_populate();
        match populate {
            Ok(count) => {
                self.conn.execute_batch("COMMIT")?;
                self.rebuild_embeddings()?;
                Ok(count)
            }
            Err(e) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    fn rebuild_index_populate(&self) -> Result<usize, StoreError> {
        self.conn.execute_batch(
            "DROP TABLE IF EXISTS passages_fts;
             CREATE VIRTUAL TABLE passages_fts USING fts5(passage_id UNINDEXED, index_text);
             DROP TABLE IF EXISTS passage_entities;
             CREATE TABLE passage_entities(entity TEXT NOT NULL, passage_id TEXT NOT NULL);
             CREATE INDEX idx_passage_entities_entity ON passage_entities(entity);",
        )?;
        let mut stmt = self.conn.prepare(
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
            let index_text = crate::search::stemmed_index_text_meta(&title, &section, &text, &occurred, &stype, &author);
            self.conn.execute(
                "INSERT INTO passages_fts (passage_id, index_text) VALUES (?1, ?2)",
                params![id, index_text],
            )?;

            // Derived entity-passage graph (zero-LLM, deterministic): salient
            // proper nouns/years extracted from the passage text plus the
            // speaker/author metadata power cross-session evidence linking at
            // query time. Derived state only — rebuilt wholesale here.
            let empty_q: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut ents = crate::search::salient_entities(&text, &empty_q);
            for extra in crate::search::salient_entities(&author, &empty_q) {
                if !ents.contains(&extra) {
                    ents.push(extra);
                }
            }
            for ent in ents {
                self.conn.execute(
                    "INSERT INTO passage_entities (entity, passage_id) VALUES (?1, ?2)",
                    params![ent, id],
                )?;
            }
            count += 1;
        }
        // Rebuild dense embeddings alongside FTS so the two stay in sync.
        // Passage text is immutable and the embedder deterministic, so rows
        // that already carry a vector are correct by construction — only
        // embed the missing ones (incremental) instead of re-computing all.
        Ok(count)
    }

    fn rebuild_embeddings(&self) -> Result<(), StoreError> {
        let embed_rows: Vec<(String, String)> = {
            let mut stmt = self.conn.prepare(
                "SELECT p.id, p.text, p.section, s.title,
                        COALESCE(r.occurred_at,''), r.source_type, r.author
                 FROM passages p JOIN revisions r ON p.revision = r.revision
                 JOIN sources s ON r.article_id = s.article_id",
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
            v
        };
        if crate::embed::available() && !embed_rows.is_empty() {
            // Dimension-consistent embedding validity: the embedder width is
            // persisted in kv_meta; when a model swap changes it, every stored
            // vector is stale and the table is dropped so all rows re-embed.
            let dim_now = crate::embed::model_dim();
            let dim_stored: Option<usize> = self
                .conn
                .query_row("SELECT value FROM kv_meta WHERE key = 'embed_dim'", [], |r| r.get::<_, String>(0))
                .ok()
                .and_then(|v| v.parse().ok());
            let model_now = crate::embed::model_hash();
            let model_stored: Option<String> = self
                .conn
                .query_row("SELECT value FROM kv_meta WHERE key = 'embed_model'", [], |r| r.get::<_, String>(0))
                .ok();
            // Dimension alone cannot detect a same-dimension model swap —
            // validity is the pair (width, model identity).
            let stale = dim_stored != Some(dim_now) || model_stored.as_deref() != Some(model_now.as_str());
            if stale && dim_now > 0 {
                self.conn.execute("DELETE FROM embeddings", [])?;
                // The validity watermark is written ONLY after all rows are
                // present below — writing it here would let a crash mid-batch
                // leave correct-looking watermarks over partial embeddings
                // with no recovery signal.
                if dim_stored.is_some() {
                    eprintln!("embedder identity changed (dim {dim_stored:?} -> {dim_now}); re-embedding all passages");
                }
            }
            // Only well-formed rows count as present: a truncated or
            // foreign-width blob (crash debris, pre-fix corruption) is wrong
            // recall exactly as surely as a missing row, so it is re-embedded
            // rather than trusted. Completeness validation keys on this too.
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
            if let Some(vectors) = crate::embed::embed_batch(&rendered) {
                for ((id, _), v) in missing.iter().zip(vectors.iter()) {
                    let blob: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
                    self.conn.execute(
                        "INSERT OR REPLACE INTO embeddings (passage_id, vector) VALUES (?1, ?2)",
                        params![id, blob],
                    )?;
                }
            }
            // Rows whose passage no longer exists are debris from purged
            // sources; they carry no recall value and would otherwise noise
            // up completeness accounting.
            self.conn.execute(
                "DELETE FROM embeddings WHERE passage_id NOT IN (SELECT id FROM passages)",
                [],
            )?;
            if stale && dim_now > 0 {
                // Validity is asserted only now, with every row the batch
                // could produce present: correct watermarks over partial
                // embeddings must never be a state this store can represent.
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
        Ok(())
    }

    pub fn passage_count(&self) -> Result<i64, StoreError> {
        Ok(self.conn.query_row("SELECT COUNT(*) FROM passages", [], |r| r.get(0))?)
    }

    /// Resolve a citation token. Re-checks the caller's permission at open time.
    /// M1's corpus is entirely scope `public`; the seam enforces that a passage is
    /// only returned when its scope is within the caller's permitted audience.
    pub fn open_citation(&self, token: &str, caller: &str) -> Result<Option<CitationOpen>, StoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT p.id, p.revision, p.section, p.text, r.article_id,
                        s.title, s.publisher, s.url, s.revision_url, s.license
                 FROM citations c
                 JOIN passages p ON c.passage_id = p.id
                 JOIN revisions r ON p.revision = r.revision
                 JOIN sources s ON r.article_id = s.article_id
                 WHERE c.token = ?1",
                params![token],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?, row.get::<_, String>(4)?, row.get::<_, String>(5)?,
                        row.get::<_, String>(6)?, row.get::<_, String>(7)?, row.get::<_, String>(8)?,
                        row.get::<_, String>(9)?,
                    ))
                },
            )
            .ok();
        let Some((pid, revision, section, text, article_id, title, publisher, url, revision_url, license)) = row else {
            return Ok(None);
        };
        // Re-check permission at open time: the citation resolves only when the
        // caller can still see the underlying revision (visibility, revocation,
        // and — for multi-source claims — surviving support). `caller` here is
        // the caller's permitted-project list joined by commas; the server
        // resolves it strictly from credentials.
        let projects: Vec<String> = caller.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        let projects = if projects.is_empty() { vec!["public".to_string()] } else { projects };
        let metas = all_revision_meta(self);
        let mut superseded_marker = false;
        if let Some(meta) = metas.iter().find(|m| m.revision == revision) {
            if !visible_to(self, meta, &projects) {
                return Ok(None);
            }
            // Citation eligibility uses no temporal horizon: a citation is the
            // immutable audit record of what was shown while the revision was
            // served. Blocking conditions are permission/revocation (above) and
            // support failure — evaluated with the SAME grounded-support
            // decision reads use, so a citation never resolves for a claim
            // (self-supported, cyclic, or support-invalidated) that could
            // never serve in any read. Supersession of the cited revision
            // itself NEVER blocks: corrections retire the current view, not
            // the historical evidence, per the roadmap's immutable-revision
            // contract. Such citations resolve with the historical marker —
            // and the marker means ACTUAL supersession, not ineligibility
            // for any other reason.
            let analysis = eligibility_analysis(self, &projects, None, "");
            let links: Vec<String> = self
                .conn
                .prepare("SELECT support_revision FROM supports WHERE claim_revision = ?1")
                .and_then(|mut stmt| {
                    stmt.query_map(params![revision], |row| row.get::<_, String>(0))
                        .map(|rows| rows.filter_map(|x| x.ok()).collect())
                })
                .unwrap_or_default();
            // Support validation shares the read path's ONE decision: a
            // support link is valid when reader-relative grounded, exactly
            // as in search and briefs. Tier-2 publications additionally
            // validate when the publication itself is home-grounded — keyed
            // on the tier-2 revision's membership in that set, so no private
            // home-project revision ever becomes citation-validating support
            // for an unrelated claim (the confused-deputy shape the old
            // unioned grounded set permitted).
            let tier2_backed = analysis.tier2_home_supported.contains(&revision)
                && crate::store::is_tier2(self, &revision);
            let support_valid = links.is_empty()
                || links.iter().any(|sup| analysis.grounded.contains(sup))
                || tier2_backed;
            if !support_valid {
                return Ok(None);
            }
            if analysis.eligible.contains_key(&revision) {
                superseded_marker = false;
            } else if analysis.superseded.contains(&revision) {
                superseded_marker = true;
            } else {
                // Ineligible for a reason that is neither supersession nor
                // support (should not happen post-visibility check, but fail
                // closed rather than guess).
                return Ok(None);
            }
        } else if !permitted(caller, "public") {
            return Ok(None);
        }
        Ok(Some(CitationOpen {
            citation: token.to_string(),
            passage_id: pid,
            revision,
            article_id: article_id.clone(),
            section,
            text,
            source: SourceInfo { article_id, title, publisher, url, revision_url, license },
            superseded: superseded_marker,
        }))
    }
}

/// One access decision for passages, citations and derived output. M1 admits a
/// single public scope visible to every caller; the check is applied both when
/// returning passages and again when opening citations.
pub fn permitted(_caller: &str, scope: &str) -> bool {
    scope == "public"
}

// ============================ M2 lifecycle ============================

/// Caller context for one access decision. `projects` are resolved strictly
/// from credentials/policy — never from request parameters.
#[derive(Debug, Clone)]
pub struct AccessCtx {
    /// Permitted project scopes for this caller (always includes "public").
    pub projects: Vec<String>,
}

impl AccessCtx {
    pub fn public_only() -> Self {
        AccessCtx { projects: vec!["public".to_string()] }
    }
}

/// Revision metadata needed for eligibility decisions.
#[derive(Debug, Clone)]
pub struct RevisionMeta {
    pub revision: String,
    pub article_id: String,
    pub effective_from: Option<String>,
    pub effective_until: Option<String>,
    pub occurred_at: Option<String>,
    pub author: String,
    pub source_type: String,
    pub project: String,
    pub scope: String,
    pub authority: i64,
    pub supersedes: Option<String>,
    pub supersede_mode: String,
    pub claim_key: String,
    pub audience: String,
}

fn csv_contains(csv: &str, item: &str) -> bool {
    csv.split(',').map(|s| s.trim()).any(|s| s == item)
}

/// Visibility of one revision to a caller with the given permitted projects.
/// A revision is visible when any caller project grants access and no
/// revocation row blocks that granting project.
pub fn visible_to(store: &Store, meta: &RevisionMeta, projects: &[String]) -> bool {
    // Collect every distinct granting source for this caller, then require at
    // least one source without a matching revocation row. Keying the revocation
    // check to the granting source is essential: for a public revision the
    // grant comes from "public" itself, so only a (revision, "public")
    // revocation blocks it — checking each caller project instead would let
    // every credentialed caller (who always carries projects beyond the
    // granting one) bypass the revocation entirely.
    let mut sources: Vec<String> = Vec::new();
    if meta.project == "public" || csv_contains(&meta.audience, "public") {
        sources.push("public".to_string());
    }
    for p in projects {
        if meta.project == *p || csv_contains(&meta.audience, p) {
            sources.push(p.clone());
        }
    }
    sources.sort();
    sources.dedup();
    for src_project in &sources {
        // Authorization fails closed: only a clean no-rows answer means "not
        // revoked". An unexpected SQLite error is treated as revoked — an
        // authorization lookup must never fail open.
        let revoked = match store.conn.query_row(
            "SELECT 1 FROM revocations WHERE revision = ?1 AND project = ?2",
            params![meta.revision, src_project],
            |_| Ok(()),
        ) {
            Ok(()) => true,
            Err(rusqlite::Error::QueryReturnedNoRows) => false,
            Err(_) => true,
        };
        if !revoked {
            return true;
        }
    }
    false
}

/// Every revision row in the store with its lifecycle metadata.
pub fn all_revision_meta(store: &Store) -> Vec<RevisionMeta> {
    let mut stmt = match store.conn.prepare(
        "SELECT revision, article_id, effective_from, effective_until, occurred_at,
                author, source_type, project, scope, authority, supersedes, supersede_mode, claim_key, audience
         FROM revisions",
    ) {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    stmt.query_map([], |row| {
        Ok(RevisionMeta {
            revision: row.get(0)?,
            article_id: row.get(1)?,
            effective_from: row.get(2)?,
            effective_until: row.get(3)?,
            occurred_at: row.get(4)?,
            author: row.get::<_, String>(5)?,
            source_type: row.get::<_, String>(6)?,
            project: row.get::<_, String>(7)?,
            scope: row.get::<_, String>(8)?,
            authority: row.get(9)?,
            supersedes: row.get(10)?,
            supersede_mode: row.get::<_, String>(11)?,
            claim_key: row.get::<_, String>(12)?,
            audience: row.get::<_, String>(13)?,
        })
    })
    .map(|r| r.filter_map(|x| x.ok()).collect())
    .unwrap_or_default()
}

fn temporal_ok(meta: &RevisionMeta, as_of: &str) -> bool {
    if let Some(f) = &meta.effective_from {
        if !f.is_empty() && f.as_str() > as_of {
            return false;
        }
    }
    if let Some(u) = &meta.effective_until {
        if !u.is_empty() && u.as_str() < as_of {
            return false;
        }
    }
    true
}

/// Whether revision `s` actively supersedes revision `r` for a query about
/// scope `query_scope` (empty = unscoped/broad query). A scoped correction
/// retires its predecessor only inside its own scope for scoped reads; a
/// global correction (empty scope) retires it everywhere. Phase-1 semantics:
/// broad unscoped reads apply only global supersessions.
fn supersedes_in_scope(s: &RevisionMeta, query_scope: &str) -> bool {
    // Full supersession (explicit mode or a global scope-less correction)
    // retires the predecessor in every scope. A partial scoped correction
    // retires it only inside the correction's own scope for scoped reads,
    // and never for broad unscoped reads (phase-1 semantics).
    if s.supersede_mode == "full" || s.scope.is_empty() {
        return true;
    }
    !query_scope.is_empty() && s.scope.eq_ignore_ascii_case(query_scope)
}

/// Compute the eligible revision set for one read: visible to the caller,
/// inside its effective window at `as_of`, not superseded by an eligible
/// successor in scope, and — for multi-source claims — still backed by at
/// least one visible support. Computed at read time, so import order and
/// late arrivals can never revive a superseded revision.
pub fn eligible_revisions(store: &Store, projects: &[String], as_of: &str, query_scope: &str) -> std::collections::HashMap<String, RevisionMeta> {
    eligible_revisions_inner(store, projects, Some(as_of), query_scope)
}

/// Full eligibility analysis for one read horizon: the eligible set plus the
/// scope-aware superseded set and the grounded-support set. Citation opens
/// reuse this so reads and citations share ONE support-validity decision —
/// and so the `superseded` citation marker means actual supersession rather
/// than ineligibility-for-any-reason.
pub struct EligibilityAnalysis {
    pub eligible: std::collections::HashMap<String, RevisionMeta>,
    pub superseded: std::collections::HashSet<String>,
    pub grounded: std::collections::HashSet<String>,
    /// Tier-2 publication revisions whose support validated through
    /// home-project grounding rather than reader-relative grounding.
    /// Citation support-validation keys on membership here — never on the
    /// private support revisions themselves, which stay invisible.
    pub tier2_home_supported: std::collections::HashSet<String>,
}

pub fn eligibility_analysis(store: &Store, projects: &[String], as_of: Option<&str>, query_scope: &str) -> EligibilityAnalysis {
    let (eligible, superseded, grounded, tier2_home_supported) = eligibility_compute(store, projects, as_of, query_scope);
    EligibilityAnalysis { eligible, superseded, grounded, tier2_home_supported }
}

/// `as_of` of `None` skips the temporal window checks entirely (citation
/// opens): visibility, revocation, supersession and support still apply.
fn eligible_revisions_inner(store: &Store, projects: &[String], as_of: Option<&str>, query_scope: &str) -> std::collections::HashMap<String, RevisionMeta> {
    eligibility_compute(store, projects, as_of, query_scope).0
}

fn eligibility_compute(store: &Store, projects: &[String], as_of: Option<&str>, query_scope: &str) -> (std::collections::HashMap<String, RevisionMeta>, std::collections::HashSet<String>, std::collections::HashSet<String>, std::collections::HashSet<String>) {
    eligibility_compute_depth(store, projects, as_of, query_scope, 0)
}

/// Depth guard: tier-2 home-grounding nests one home-project analysis per
/// distinct home project. The nested evaluation IS the home-relative view, so
/// it must not nest again — depth 1 uses reader-relative grounding only, which
/// in home context is the same thing. One level suffices because tier-2 write
/// guards require direct supports to be tier-1 revisions.
fn eligibility_compute_depth(store: &Store, projects: &[String], as_of: Option<&str>, query_scope: &str, depth: usize) -> (std::collections::HashMap<String, RevisionMeta>, std::collections::HashSet<String>, std::collections::HashSet<String>, std::collections::HashSet<String>) {
    let temporal = |m: &RevisionMeta| as_of.map_or(true, |a| temporal_ok(m, a));
    let all = all_revision_meta(store);
    let mut base: std::collections::HashMap<String, RevisionMeta> = std::collections::HashMap::new();
    for m in &all {
        if !visible_to(store, m, projects) {
            continue;
        }
        if !temporal(m) {
            continue;
        }
        base.insert(m.revision.clone(), m.clone());
    }
    // Supersession is computed over the scope-UNFILTERED base: a narrowing
    // correction (full supersession with narrowed scope) retracts its
    // predecessor everywhere even though the successor itself serves only
    // its own scope. Scope visibility filtering happens after supersession.
    let mut scope_filtered = base.clone();
    if !query_scope.is_empty() {
        scope_filtered.retain(|_, m| m.scope.is_empty() || m.scope.eq_ignore_ascii_case(query_scope));
    }
    let mut base = scope_filtered;
    // shadow for the passes below: supersession looks at the unfiltered set
    let unfiltered = {
        let mut u = std::collections::HashMap::new();
        for m in &all {
            if visible_to(store, m, projects) && temporal(m) {
                u.insert(m.revision.clone(), m.clone());
            }
        }
        u
    };
    // Supersession pass, transitive and chain-aware with PER-LINK scope
    // testing: walk the supersedes chain backward, but crossing each link
    // requires THAT link's supersession to apply in the query scope — tested
    // against the link-authoring revision's own mode and scope. A partial
    // correction only ever replaced its predecessor inside its own scope, so
    // for out-of-scope reads the walk stops at that boundary: with
    // r1(broad) <- r2(partial,staging) <- r3(full,staging), a production
    // query keeps r1 — no revision in the chain ever governed production
    // content. Full/full/full chains propagate everywhere, so revoking an
    // intermediate correction still cannot resurrect the original. Linkage
    // comes from the revisions table (not the eligible set), so revoked or
    // invisible intermediates still propagate their chain semantics. Cycle
    // protection via visited set.
    let mut superseded: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Chain linkage draws on live revisions UNION deletion tombstones: a
    // purged intermediate's linkage survives content deletion so chains
    // cannot silently resurrect originals. Tombstone rows never become
    // visible or eligible — they only carry the walk across the gap.
    let tombstone_links: std::collections::HashMap<String, (String, String, String)> = {
        let mut map = std::collections::HashMap::new();
        if let Ok(mut stmt) = store.conn.prepare("SELECT revision, supersedes, supersede_mode, scope FROM revision_tombstones") {
            if let Ok(rows) = stmt.query_map(params![], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?))
            }) {
                for r in rows.flatten() {
                    if !r.1.is_empty() {
                        map.insert(r.0.clone(), (r.1, r.2, r.3));
                    }
                }
            }
        }
        map
    };
    let meta_of = |rev: &str| -> Option<RevisionMeta> {
        if let Some(m) = all.iter().find(|m| m.revision == rev) {
            return Some(m.clone());
        }
        tombstone_links.get(rev).map(|(target, mode, scope)| RevisionMeta {
            revision: rev.to_string(),
            article_id: String::new(),
            effective_from: None,
            effective_until: None,
            occurred_at: None,
            author: String::new(),
            source_type: String::new(),
            project: String::new(),
            scope: scope.clone(),
            authority: 0,
            supersedes: if target.is_empty() { None } else { Some(target.clone()) },
            supersede_mode: mode.clone(),
            claim_key: String::new(),
            audience: String::new(),
        })
    };
    for s in unfiltered.values() {
        let mut visited: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut link_author = s.clone();
        loop {
            let Some(target) = link_author.supersedes.clone() else { break };
            // The link propagates whenever the link-authoring revision's
            // supersession applies in this query scope. The author's liveness
            // is NOT required for intermediate links: revocation of an
            // intermediate must not resurrect its ancestors — the chain head
            // (always a live revision, since iteration starts only over the
            // unfiltered set) asserts replacement of the line, and each
            // link's own mode/scope bounds how far that reach extends.
            if !supersedes_in_scope(&link_author, query_scope) {
                break;
            }
            if !visited.insert(target.clone()) {
                break;
            }
            superseded.insert(target.clone());
            // Advance to the next link: the target's own supersedes edge,
            // tested against the target's own meta on the next iteration.
            // The intermediate need not be live for its LINK to propagate —
            // revocation of an intermediate must not resurrect its ancestors
            // — but its scope/mode still bound how far the chain reaches.
            let Some(next) = meta_of(&target) else { break };
            link_author = next;
        }
    }
    for rev in &superseded {
        base.remove(rev);
    }
    // Multi-source support pass, fail-closed with fixed-point cascade: a
    // claim revision with support links stays only while at least one support
    // itself survives in the eligible set — visible, temporally valid, inside
    // the read scope, and neither superseded nor support-invalidated. Because
    // claims can themselves support other claims, removal iterates to a fixed
    // point so chains (sup1 -> claimA -> claimB) cascade cleanly. A support
    // superseded only inside one scope still counts outside that scope,
    // because the superseded set above is already scope-aware.
    let support_links: std::collections::HashMap<String, Vec<String>> = {
        let mut map: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
        if let Ok(mut stmt) = store
            .conn
            .prepare("SELECT claim_revision, support_revision FROM supports")
        {
            if let Ok(rows) = stmt.query_map(params![], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            }) {
                for pair in rows.flatten() {
                    map.entry(pair.0).or_default().push(pair.1);
                }
            }
        }
        map
    };
    // Grounded support: "independent" support must actually bottom out in
    // evidence that stands on its own. A revision is grounded when it has no
    // support links or at least one support that is itself grounded; support
    // cycles (including self-support) never enter the grounded set, so a
    // claim leaning only on cyclic support fails closed. Computed as a
    // forward fixed point over the surviving base.
    let mut grounded: std::collections::HashSet<String> = std::collections::HashSet::new();
    loop {
        let mut progress = false;
        for rev in base.keys() {
            if grounded.contains(rev) {
                continue;
            }
            let ok = match support_links.get(rev) {
                None => true,
                Some(sups) if sups.is_empty() => true,
                Some(sups) => sups.iter().any(|sup| *sup != *rev && grounded.contains(sup)),
            };
            if ok {
                grounded.insert(rev.clone());
                progress = true;
            }
        }
        if !progress {
            break;
        }
    }
    // Tier-2 cross-project publication grounding. A published lesson lives in
    // its home project with an audience grant; its tier-1 backing evidence
    // deliberately stays private to the home project — the recipient never
    // sees the evidence, its title or its existence. Reader-relative
    // grounding would therefore invalidate every cross-project publication
    // for exactly the recipients it was published to. Instead, tier-2 records
    // ground in their HOME project context: the publication survives while
    // its backing support remains valid (visible, unrevoked, un-superseded,
    // undeleted) in the home project, and disappears everywhere — including
    // for the home reader — the moment that backing fails, because the
    // publication's evidential basis is gone. Ordinary (non-tier-2) revisions
    // keep strictly reader-relative grounding: M2 lifecycle semantics are
    // unchanged because tier2_meta is empty for every pre-M3 store.
    let tier2_home: std::collections::HashMap<String, String> = {
        let mut map = std::collections::HashMap::new();
        if depth == 0 {
            if let Ok(mut stmt) = store.conn.prepare(
                "SELECT t.revision, r.project FROM tier2_meta t JOIN revisions r ON t.revision = r.revision"
            ) {
                if let Ok(rows) = stmt.query_map(params![], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                }) {
                    for (rev, proj) in rows.flatten() {
                        map.insert(rev, proj);
                    }
                }
            }
        }
        map
    };
    // Home-grounded support sets per distinct home project, computed lazily
    // and only when a support-linked tier-2 record is even present in base.
    let mut home_grounded: std::collections::HashMap<String, std::collections::HashSet<String>> = std::collections::HashMap::new();
    if depth == 0 {
        // Homes are needed for every visible+temporal tier-2 revision with
        // support links — INCLUDING superseded ones. A recipient must be
        // able to open the historical citation to a superseded publication
        // (marked superseded) exactly while its backing evidence remains
        // valid in the home project; dropping superseded revisions here
        // would kill those citations outright.
        let homes_needed: std::collections::HashSet<String> = unfiltered
            .keys()
            .filter(|rev| tier2_home.contains_key(*rev))
            .filter(|rev| support_links.get(*rev).map_or(false, |s| !s.is_empty()))
            .map(|rev| tier2_home[rev].clone())
            .collect();
        for home in homes_needed {
            let home_projects = vec![home.clone()];
            let (_, _, hg, _) = eligibility_compute_depth(store, &home_projects, as_of, query_scope, 1);
            home_grounded.insert(home, hg);
        }
    }
    let mut tier2_home_supported: std::collections::HashSet<String> = std::collections::HashSet::new();
    base.retain(|rev, _| {
        match support_links.get(rev) {
            Some(sups) if !sups.is_empty() => {
                if sups.iter().any(|sup| grounded.contains(sup)) {
                    return true;
                }
                // Home-project grounding for tier-2 publications only.
                match tier2_home.get(rev) {
                    Some(home) => match home_grounded.get(home) {
                        Some(hg) => {
                            let ok = sups.iter().any(|sup| hg.contains(sup));
                            if ok {
                                tier2_home_supported.insert(rev.clone());
                            }
                            ok
                        }
                        None => false,
                    },
                    None => false,
                }
            }
            _ => true,
        }
    });
    // Superseded tier-2 publications never reached the retain loop above
    // (superseded revisions leave base before support validation), but their
    // historical citations must keep resolving while their backing evidence
    // remains valid in the home project. Validate them against the same
    // reader-relative-or-home-grounded support rule; revoked, deleted and
    // unsupported ones fail here exactly as live revisions do.
    if depth == 0 {
        for rev in unfiltered.keys() {
            if base.contains_key(rev) || !tier2_home.contains_key(rev) {
                continue;
            }
            let sups = match support_links.get(rev) {
                Some(s) if !s.is_empty() => s,
                _ => continue,
            };
            if sups.iter().any(|sup| grounded.contains(sup)) {
                tier2_home_supported.insert(rev.clone());
                continue;
            }
            if let Some(home) = tier2_home.get(rev) {
                if let Some(hg) = home_grounded.get(home) {
                    if sups.iter().any(|sup| hg.contains(sup)) {
                        tier2_home_supported.insert(rev.clone());
                    }
                }
            }
        }
    }
    // Grounded stays strictly reader-relative. Home-grounded private support
    // revisions are NOT unioned in: the union would let an unrelated revoked
    // non-tier-2 claim in the home project pass citation support-validation
    // for the recipient — a confused-deputy leak through the support graph.
    // Tier-2 publications validated via home-grounding are returned as their
    // own set; citation support-validation keys on the tier-2 revision's
    // membership in exactly that set, never on the private support's.
    (base, superseded, grounded, tier2_home_supported)
}

/// Whether a revision carries tier-2 metadata (checkpoint or lesson).
pub fn is_tier2(store: &Store, revision: &str) -> bool {
    store
        .conn
        .query_row("SELECT 1 FROM tier2_meta WHERE revision = ?1", params![revision], |_| Ok(()))
        .is_ok()
}

/// The tier-2 metadata row for one revision, when present.
/// (record_kind, category, use_when, check_locally, verification_status, payload_json)
pub fn tier2_meta_row(store: &Store, revision: &str) -> Option<(String, String, String, String, String, String)> {
    store
        .conn
        .query_row(
            "SELECT record_kind, category, use_when, check_locally, verification_status, payload_json FROM tier2_meta WHERE revision = ?1",
            params![revision],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
        )
        .ok()
}

/// Deletion authority keyed on OWNERSHIP, not visibility: count the
/// source's revisions whose owning project is outside the caller's project
/// set. Revocation status and audience/read grants are irrelevant — a
/// revision shared with you is not yours to destroy, and a revision you
/// withdrew is still yours to delete. Returns (total, non_owned).
pub fn source_deletion_authority(store: &Store, article_id: &str, projects: &[String]) -> (usize, usize) {
    let rows: Vec<String> = store
        .conn
        .prepare("SELECT project FROM revisions WHERE article_id = ?1")
        .and_then(|mut stmt| {
            stmt.query_map(params![article_id], |row| row.get::<_, String>(0))
                .map(|r| r.filter_map(|x| x.ok()).collect())
        })
        .unwrap_or_default();
    let total = rows.len();
    let non_owned = rows.iter().filter(|p| !projects.iter().any(|cp| cp == *p)).count();
    (total, non_owned)
}

/// Count revisions belonging to one source article (authorization use:
/// deletion requires the caller-visible subset to cover all of them).
pub fn count_source_revisions(store: &Store, article_id: &str) -> usize {
    store
        .conn
        .query_row(
            "SELECT COUNT(*) FROM revisions WHERE article_id = ?1",
            params![article_id],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0) as usize
}

/// Distinct non-empty applicability scopes present in the corpus. Used for
/// corpus-derived query-scope recognition: any scope the owner actually uses
/// is recognized, rather than a hard-coded environment list.
pub fn distinct_scopes(store: &Store) -> Vec<String> {
    store
        .conn
        .prepare("SELECT DISTINCT scope FROM revisions WHERE scope != ''")
        .and_then(|mut stmt| {
            stmt.query_map(params![], |row| row.get::<_, String>(0))
                .map(|rows| rows.filter_map(|r| r.ok()).collect())
        })
        .unwrap_or_default()
}

/// Revoke one revision's visibility for one project. Persisted in SQLite, so
/// it survives restarts and is re-checked on every read and citation open.
pub fn revoke(store: &Store, revision: &str, project: &str) -> Result<(), StoreError> {
    revoke_with_actor(store, revision, project, "")
}

/// Selective revocation with an audit detail suffix — the REST owner API
/// records the non-secret actor label and reason here. Revocation rows and
/// their audit event commit atomically.
pub fn revoke_with_actor(store: &Store, revision: &str, project: &str, actor_detail: &str) -> Result<(), StoreError> {
    let tx = store.conn.unchecked_transaction()?;
    tx.execute(
        "INSERT OR IGNORE INTO revocations (revision, project) VALUES (?1, ?2)",
        params![revision, project],
    )?;
    let detail = if actor_detail.is_empty() {
        format!("project {project}")
    } else {
        format!("project {project} — {actor_detail}")
    };
    tx.execute(
        "INSERT INTO audit_events (ts, event, revision, detail) VALUES (?1, 'revoke', ?2, ?3)",
        params![crate::types::now_iso(), revision, detail],
    )?;
    tx.commit()?;
    Ok(())
}

/// Delete one revision and its derived rows (passages, citations, embeddings)
/// under the retention policy. Returns the number of passages removed.
pub fn delete_revision(store: &Store, revision: &str) -> Result<usize, StoreError> {
    let tx = store.conn.unchecked_transaction()?;
    let n = delete_revision_rows(&tx, revision)?;
    tx.commit()?;
    Ok(n)
}

/// Canonical row deletion for one revision, no transaction management — the
/// caller owns the transaction boundary so `delete_source` can atomically
/// cover every revision plus the source row. Removes citations, embeddings,
/// passages, supports, the revision row and the audit event. Derived rows
/// (FTS, entity extraction) are deleted best-effort inside the same
/// transaction — tolerating a missing derived table — because the roadmap
/// requires deletion to cover derived copies of content, and candidate
/// materialization joins against canonical passages regardless.
fn delete_revision_rows(conn: &Connection, revision: &str) -> Result<usize, StoreError> {
    let pids: Vec<String> = {
        let mut stmt = conn.prepare("SELECT id FROM passages WHERE revision = ?1")?;
        stmt.query_map(params![revision], |row| row.get(0))
            .map(|r| r.filter_map(|x| x.ok()).collect())
            .unwrap_or_default()
    };
    let n = pids.len();
    for pid in &pids {
        conn.execute("DELETE FROM citations WHERE passage_id = ?1", params![pid])?;
        conn.execute("DELETE FROM embeddings WHERE passage_id = ?1", params![pid])?;
        let _ = conn.execute("DELETE FROM passages_fts WHERE passage_id = ?1", params![pid]);
        let _ = conn.execute("DELETE FROM passage_entities WHERE passage_id = ?1", params![pid]);
    }
    // Chain tombstone: deletion purges content but must not destroy chain
    // LINKAGE. With r1 <- r2 <- r3 (all full), purging intermediate r2 under
    // retention compliance would otherwise resurrect r1 into current reads
    // even though live head r3 still asserts replacement of the line. The
    // tombstone preserves only supersession linkage metadata — target, mode,
    // scope — never content, so chain semantics survive the purge.
    conn.execute(
        "INSERT OR REPLACE INTO revision_tombstones (revision, supersedes, supersede_mode, scope, project, digest, bytes, deleted_at)
         SELECT revision, COALESCE(supersedes,''), COALESCE(supersede_mode,''), COALESCE(scope,''), project, digest, bytes, ?2
         FROM revisions WHERE revision = ?1",
        params![revision, crate::types::now_iso()],
    )?;
    conn.execute("DELETE FROM passages WHERE revision = ?1", params![revision])?;
    // Outgoing support links (this revision's own claims) die with it, but
    // INCOMING links — dependents naming this revision as their support —
    // must survive as dangling references. The support they required no
    // longer exists in revisions/grounded, so every dependent fails closed:
    // a lesson whose last backing evidence is deleted withdraws everywhere
    // instead of silently losing its grounding requirement.
    conn.execute("DELETE FROM supports WHERE claim_revision = ?1", params![revision])?;
    // Tier-2 typed metadata is content: purged with the revision, same
    // transaction — a deleted lesson must leave no typed residue behind.
    conn.execute("DELETE FROM tier2_meta WHERE revision = ?1", params![revision])?;
    // Usage-ledger rows keep their shape (deliveries and outcomes are
    // historical fact needed for honest value auditing) but user-supplied
    // free-text notes are content and purged with the source — same
    // retention contract as tombstones: linkage survives, content does not.
    conn.execute("UPDATE usage_events SET detail = '[purged]' WHERE revision = ?1 AND detail != ''", params![revision])?;
    conn.execute("DELETE FROM revisions WHERE revision = ?1", params![revision])?;
    conn.execute(
        "INSERT INTO audit_events (ts, event, revision, detail) VALUES (?1, 'delete', ?2, ?3)",
        params![crate::types::now_iso(), revision, format!("{n} passages removed")],
    )?;
    Ok(n)
}

/// The revision visibility scope label used by citations. Passages inherit
/// the project of their revision.
pub fn revision_project(store: &Store, revision: &str) -> String {
    store
        .conn
        .query_row(
            "SELECT project FROM revisions WHERE revision = ?1",
            params![revision],
            |row| row.get(0),
        )
        .unwrap_or_else(|_| "public".to_string())
}

// ---------------------------------------------------------------------------
// M2 phase 2 — owner inspection, correction, withdrawal and source deletion
// ---------------------------------------------------------------------------

/// One revision row as presented to the owner API, with computed lifecycle status.
#[derive(Debug, Clone, serde::Serialize)]
pub struct OwnerRevisionRow {
    pub revision: String,
    pub article_id: String,
    pub title: String,
    pub author: String,
    pub source_type: String,
    pub project: String,
    pub scope: String,
    pub authority: i64,
    pub occurred_at: String,
    pub effective_from: String,
    pub effective_until: String,
    pub ingested_at: String,
    pub audience: String,
    pub supersedes: String,
    pub superseded_by: String,
    pub status: String,
    pub passages: usize,
    pub claim_key: String,
}

/// Compute the current successor of a revision chain: the revision that
/// transitively supersedes `revision`, or empty when `revision` is current.
pub fn current_successor(store: &Store, revision: &str) -> String {
    // Linear fast path: exactly one reachable head means no branching. When
    // branches exist this returns EMPTY rather than an arbitrary branch —
    // callers must use chain_heads and require the owner to choose. The prior
    // single-row query hid whichever branch SQLite didn't happen to return
    // first, in exactly the cases where conflict resolution matters most.
    let heads = chain_heads(store, revision);
    if heads.len() == 1 {
        heads.into_iter().next().unwrap_or_default()
    } else {
        String::new()
    }
}

/// All terminal chain heads reachable from `revision`, cycle-protected.
/// Traversal uses the SAME live-plus-tombstone linkage model as
/// chain_ancestors: a purged intermediate must not make the chain look
/// terminal — after r1 <- r2 <- r3 with r2 deleted, live-only traversal would
/// find r1 headless and let the owner correct it as if current, branching
/// against the lineage live head r3 already continues. Terminal nodes are
/// nevertheless correction targets, so only LIVE terminal heads are returned;
/// tombstone-dead-ended lineages yield no head at all. Empty when the
/// revision itself is terminal (or unknown).
pub fn chain_heads(store: &Store, revision: &str) -> std::collections::BTreeSet<String> {
    // Backward links (child -> supersedes target) from live rows UNION
    // deletion tombstones, inverted into forward adjacency (parent -> children).
    let links = supersession_links(store);
    let mut forward: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
    for (child, parent) in &links {
        forward.entry(parent.clone()).or_default().push(child.clone());
    }
    let mut terminals: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut stack = vec![revision.to_string()];
    while let Some(cur) = stack.pop() {
        if !seen.insert(cur.clone()) {
            continue;
        }
        match forward.get(&cur) {
            Some(succs) if !succs.is_empty() => {
                for s in succs {
                    stack.push(s.clone());
                }
            }
            _ => {
                if cur != revision {
                    terminals.insert(cur);
                }
            }
        }
    }
    // Only live revisions are correction targets — a tombstoned terminal is
    // a deliberately destroyed dead end, not a head the owner can build on.
    terminals
        .into_iter()
        .filter(|t| {
            store
                .conn
                .query_row("SELECT 1 FROM revisions WHERE revision = ?1", params![t], |_| Ok(()))
                .is_ok()
        })
        .collect()
}

/// Lifecycle status of one revision for the owner view.
pub fn revision_status(store: &Store, revision: &str) -> String {
    let gone: bool = store
        .conn
        .query_row("SELECT 1 FROM revisions WHERE revision = ?1", params![revision], |_| Ok(()))
        .is_err();
    if gone {
        return "deleted".to_string();
    }
    let revoked_count: i64 = store
        .conn
        .query_row(
            "SELECT COUNT(*) FROM revocations WHERE revision = ?1",
            params![revision],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let withdrawn: bool = store
        .conn
        .query_row(
            "SELECT 1 FROM audit_events WHERE revision = ?1 AND event = 'withdraw'",
            params![revision],
            |_| Ok(()),
        )
        .is_ok();
    if withdrawn {
        return "withdrawn".to_string();
    }
    // Superseded means something supersedes THIS revision — direct-successor
    // existence, not a terminal-head lookup: with branching histories the
    // terminal-head set can be ambiguous (several heads) while the revision
    // is unambiguously superseded by each of its branches.
    let has_successor: bool = store
        .conn
        .query_row(
            "SELECT 1 FROM revisions WHERE supersedes = ?1 LIMIT 1",
            params![revision],
            |_| Ok(()),
        )
        .is_ok();
    if has_successor {
        return "superseded".to_string();
    }
    if revoked_count > 0 {
        return "revoked".to_string();
    }
    "current".to_string()
}

/// List revisions visible to the given projects, with optional filters.
pub fn list_revisions(
    store: &Store,
    projects: &[String],
    project: &str,
    scope: &str,
    status: &str,
    source_type: &str,
) -> Vec<OwnerRevisionRow> {
    let metas = all_revision_meta(store);
    let mut out = Vec::new();
    for m in metas {
        if !visible_to(store, &m, projects) {
            continue;
        }
        if !project.is_empty() && m.project != project {
            continue;
        }
        if !scope.is_empty() && m.scope != scope {
            continue;
        }
        if !source_type.is_empty() && m.source_type != source_type {
            continue;
        }
        let st = revision_status(store, &m.revision);
        if !status.is_empty() && st != status {
            continue;
        }
        let title: String = store
            .conn
            .query_row(
                "SELECT title FROM sources WHERE article_id = ?1",
                params![m.article_id],
                |row| row.get(0),
            )
            .unwrap_or_default();
        let passages: usize = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM passages WHERE revision = ?1",
                params![m.revision],
                |row| row.get::<_, i64>(0),
            )
            .unwrap_or(0) as usize;
        out.push(OwnerRevisionRow {
            revision: m.revision.clone(),
            article_id: m.article_id.clone(),
            title,
            author: m.author.clone(),
            source_type: m.source_type.clone(),
            project: m.project.clone(),
            scope: m.scope.clone(),
            authority: m.authority,
            occurred_at: m.occurred_at.clone().unwrap_or_default(),
            effective_from: m.effective_from.clone().unwrap_or_default(),
            effective_until: m.effective_until.clone().unwrap_or_default(),
            ingested_at: String::new(),
            audience: m.audience.clone(),
            supersedes: m.supersedes.clone().unwrap_or_default(),
            claim_key: m.claim_key.clone(),
            superseded_by: {
                // Linear chains display their single terminal head exactly as
                // before; branched histories must not hide a branch, so every
                // terminal head is shown.
                chain_heads(store, &m.revision).into_iter().collect::<Vec<_>>().join(",")
            },
            status: st,
            passages,
        });
    }
    out.sort_by(|a, b| a.revision.cmp(&b.revision));
    out
}

/// Audit timeline for one revision (and passages derived from it), newest last.
pub fn revision_timeline(store: &Store, revision: &str) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    if let Ok(mut stmt) = store
        .conn
        .prepare("SELECT ts, event, detail FROM audit_events WHERE revision = ?1 ORDER BY id")
    {
        if let Ok(rows) = stmt.query_map(params![revision], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
        }) {
            for r in rows.flatten() {
                out.push(r);
            }
        }
    }
    out
}

/// Verbatim passage texts of one revision (owner inspection).
pub fn revision_passages(store: &Store, revision: &str) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    if let Ok(mut stmt) = store
        .conn
        .prepare("SELECT id, section, text FROM passages WHERE revision = ?1 ORDER BY id")
    {
        if let Ok(rows) = stmt.query_map(params![revision], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
        }) {
            for r in rows.flatten() {
                out.push(r);
            }
        }
    }
    out
}

/// Withdraw a revision everywhere: revocation rows for every project plus the
/// public sphere, audit-recorded as a distinct owner withdrawal. Reads (current
/// and as-of) stop surfacing it immediately — and because revocation is
/// absolute, the withdrawn revision is hidden from reads, citations, and the
/// owner detail/timeline APIs alike. Retention deletion via ownership remains
/// available as the compliance escape hatch.
pub fn withdraw_revision(store: &Store, revision: &str, actor_detail: &str) -> Result<(), StoreError> {
    let mut projects: Vec<String> = vec!["public".to_string()];
    if let Ok(mut stmt) = store.conn.prepare("SELECT DISTINCT project FROM revisions") {
        if let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) {
            for p in rows.flatten() {
                if !projects.contains(&p) {
                    projects.push(p);
                }
            }
        }
    }
    let aud: String = store
        .conn
        .query_row(
            "SELECT audience FROM revisions WHERE revision = ?1",
            params![revision],
            |row| row.get(0),
        )
        .unwrap_or_default();
    for a in aud.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if !projects.iter().any(|p| p == a) {
            projects.push(a.to_string());
        }
    }
    let tx = store.conn.unchecked_transaction()?;
    for p in &projects {
        tx.execute(
            "INSERT OR IGNORE INTO revocations (revision, project) VALUES (?1, ?2)",
            params![revision, p],
        )?;
    }
    // The roadmap's timeline requires WHO and WHY, not only what: the audit
    // detail carries the non-secret installation actor and the owner's
    // reason exactly as corrections and selective revocations do.
    tx.execute(
        "INSERT INTO audit_events (ts, event, revision, detail) VALUES (?1, 'withdraw', ?2, ?3)",
        params![
            crate::types::now_iso(),
            revision,
            format!("{actor_detail} — withdrawal across {} projects", projects.len())
        ],
    )?;
    tx.commit()?;
    Ok(())
}

/// Delete an entire source: every revision of the article with all derived
/// rows (passages, FTS, embeddings, citations), then the source row itself.
/// Returns (revisions removed, passages removed).
pub fn delete_source(store: &Store, article_id: &str, actor_detail: &str) -> Result<(usize, usize), StoreError> {
    let revs: Vec<String> = {
        let mut stmt = store.conn.prepare("SELECT revision FROM revisions WHERE article_id = ?1")?;
        stmt.query_map(params![article_id], |row| row.get(0))
            .map(|r| r.filter_map(|x| x.ok()).collect())
            .unwrap_or_default()
    };
    // One transaction across the whole source: a failure on revision 3 of 5
    // must not leave a half-deleted source. Per-revision transactions would
    // re-create the same corruption class one level up.
    let tx = store.conn.unchecked_transaction()?;
    let mut total_passages = 0usize;
    let nrevs = revs.len();
    for rev in &revs {
        total_passages += delete_revision_rows(&tx, rev)?;
    }
    tx.execute("DELETE FROM sources WHERE article_id = ?1", params![article_id])?;
    tx.execute(
        "INSERT INTO audit_events (ts, event, revision, detail) VALUES (?1, 'delete-source', ?2, ?3)",
        params![
            crate::types::now_iso(),
            article_id,
            format!("{actor_detail} — {nrevs} revisions, {total_passages} passages purged")
        ],
    )?;
    tx.commit()?;
    Ok((nrevs, total_passages))
}

/// Whether a revision row exists (owner correction ordinal allocation).
pub fn revision_exists(store: &Store, revision: &str) -> bool {
    store
        .conn
        .query_row("SELECT 1 FROM revisions WHERE revision = ?1", params![revision], |_| Ok(()))
        .is_ok()
}

/// Supersession links from FULL revision metadata: live rows union deletion
/// tombstones. Lineage is pure ancestry — scope, liveness, revocation and
/// visibility are irrelevant to it. Conflict detection keys on this because
/// the retrieval pool is truncated and often lacks the intermediate links
/// needed to prove ancestry.
fn supersession_links(store: &Store) -> std::collections::HashMap<String, String> {
    let mut links: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for m in all_revision_meta(store) {
        if let Some(target) = m.supersedes.as_deref().filter(|t| !t.is_empty()) {
            links.insert(m.revision.clone(), target.to_string());
        }
    }
    if let Ok(mut stmt) = store.conn.prepare("SELECT revision, supersedes FROM revision_tombstones") {
        if let Ok(rows) = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))) {
            for (rev, target) in rows.flatten() {
                if !target.is_empty() {
                    // Live rows win where both exist — the live row is the
                    // authority — but tombstones fill the gaps deletion left.
                    links.entry(rev).or_insert(target);
                }
            }
        }
    }
    links
}

/// Chain lineage: map every known revision to the set of ALL its transitive
/// supersession ancestors, walking live revisions UNION deletion tombstones
/// with cycle protection. True lineal ancestry — not root-only grouping —
/// because correction histories can BRANCH: two independent corrections of
/// one revision share an ancestor yet neither descends from the other, and
/// they may assert incompatible positions. Root-collapse would treat them as
/// one position and suppress exactly the unresolved dispute conflict
/// detection exists to expose; pairwise ancestry keeps branches conflicting
/// while linear chains (one member descending from the other, even through
/// ineligible or purged intermediates) never do.
pub fn chain_ancestors(store: &Store) -> std::collections::HashMap<String, std::collections::HashSet<String>> {
    let links = supersession_links(store);
    let mut out: std::collections::HashMap<String, std::collections::HashSet<String>> = std::collections::HashMap::new();
    for start in links.keys() {
        // Walk the supersedes chain, collecting every reachable ancestor.
        // The visited set doubles as cycle protection: a cyclic link ends
        // the walk instead of looping. Chains in correction histories are
        // short, so an unmemoized walk per revision is cheap and — more
        // importantly — obviously correct.
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut cur = start.clone();
        while let Some(next) = links.get(&cur).cloned() {
            if !seen.insert(next.clone()) {
                break;
            }
            cur = next;
        }
        out.insert(start.clone(), seen);
    }
    out
}

/// Append one audit event (owner API corrections/annotations).
pub fn insert_audit(store: &Store, event: &str, revision: &str, detail: &str) {
    store
        .conn
        .execute(
            "INSERT INTO audit_events (ts, event, revision, detail) VALUES (?1, ?2, ?3, ?4)",
            params![crate::types::now_iso(), event, revision, detail],
        )
        .ok();
}


#[cfg(test)]
mod isolation_tests {
    use super::*;
    use crate::types::ManifestEntry;

    fn entry(revision: &str, article: &str, project: &str, supersedes: Option<&str>) -> ManifestEntry {
        ManifestEntry {
            article_id: article.into(), title: article.into(), pageid: 0, revision: revision.into(),
            revision_url: String::new(), publisher: "t".into(), url: String::new(), license: "CC0".into(),
            license_url: String::new(), permission: "t".into(), retrieved: String::new(),
            bytes: 10, sha256: String::new(), file: String::new(), family: String::new(),
            effective_from: None, effective_until: None, occurred_at: Some("2026-01-01".into()),
            author: "a".into(), source_type: "rfc".into(), project: project.into(),
            scope: String::new(), authority: 0, supersedes: supersedes.map(String::from),
            supersede_mode: if supersedes.is_some() { "full".into() } else { String::new() },
            claim_key: String::new(), audience: String::new(), supports: vec![],
        }
    }
    fn imp(store: &mut Store, mut e: ManifestEntry, text: &str) {
        e.sha256 = crate::citation::sha256_hex(text.as_bytes());
        e.bytes = text.len() as u64;
        store.import_snapshot(&e, text.as_bytes()).expect("import");
    }

    fn mem_store() -> Store {
        let path = std::env::temp_dir().join(format!("ganesh-isotest-{}-{}.db", std::process::id(), uuid_simple()));
        let _ = std::fs::remove_file(&path);
        Store::open(&path).expect("mem")
    }
    fn uuid_simple() -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64
    }

    #[test]
    fn transitive_supersession_survives_intermediate_revocation() {
        let mut store = mem_store();
        imp(&mut store, entry("r1", "a", "alpha", None), "v1 text");
        imp(&mut store, entry("r2", "a", "alpha", Some("r1")), "v2 text");
        imp(&mut store, entry("r3", "a", "alpha", Some("r2")), "v3 text");
        let projects = vec!["alpha".to_string()];
        let elig = eligible_revisions(&store, &projects, "", "");
        assert!(elig.contains_key("r3") && !elig.contains_key("r1") && !elig.contains_key("r2"), "head only before revoke");
        revoke(&store, "r2", "alpha").expect("revoke");
        let elig = eligible_revisions(&store, &projects, "", "");
        assert!(elig.contains_key("r3"), "r3 still live");
        assert!(!elig.contains_key("r1"), "r1 must NOT resurrect after intermediate revocation");
    }

    #[test]
    fn partial_intermediate_chain_stops_at_scope_boundary() {
        // r1 broad unscoped; r2 PARTIAL staging correction; r3 full correction
        // scoped staging (the owner-UI default path). Production reads must
        // keep r1: r2 only ever replaced r1 within staging, so the chain can
        // never reach production content.
        let mut store = mem_store();
        imp(&mut store, entry("r1", "a", "alpha", None), "manual approval everywhere");
        let mut e2 = entry("r2", "a", "alpha", Some("r1"));
        e2.supersede_mode = "partial".into();
        e2.scope = "staging".into();
        imp(&mut store, e2, "staging correction");
        let mut e3 = entry("r3", "a", "alpha", Some("r2"));
        e3.scope = "staging".into();
        imp(&mut store, e3, "staging correction v2");
        let projects = vec!["alpha".to_string()];
        let prod = eligible_revisions(&store, &projects, "", "production");
        assert!(prod.contains_key("r1"), "production must keep r1 — partial intermediate never governed it");
        let staging = eligible_revisions(&store, &projects, "", "staging");
        assert!(staging.contains_key("r3") && !staging.contains_key("r1") && !staging.contains_key("r2"),
            "staging reads see only the chain head r3, got {:?}", staging.keys().collect::<Vec<_>>());
    }

    #[test]
    fn revoked_intermediate_full_chain_still_retires_original() {
        // r1 <- r2(full) <- r3(full), then r2 revoked: r1 must stay retired.
        let mut store = mem_store();
        imp(&mut store, entry("r1", "a", "alpha", None), "v1");
        imp(&mut store, entry("r2", "a", "alpha", Some("r1")), "v2");
        imp(&mut store, entry("r3", "a", "alpha", Some("r2")), "v3");
        revoke(&store, "r2", "alpha").expect("revoke");
        let projects = vec!["alpha".to_string()];
        let elig = eligible_revisions(&store, &projects, "", "");
        assert!(elig.contains_key("r3"), "r3 live");
        assert!(!elig.contains_key("r1"), "r1 must NOT resurrect after intermediate revocation");
    }

    #[test]
    fn deleted_intermediate_tombstone_keeps_original_retired() {
        // r1 <- r2 <- r3 (all full); purging intermediate r2 must NOT
        // resurrect r1 — the tombstone preserves linkage so live head r3
        // still retires the line.
        let mut store = mem_store();
        imp(&mut store, entry("r1", "a", "alpha", None), "v1");
        imp(&mut store, entry("r2", "a", "alpha", Some("r1")), "v2");
        imp(&mut store, entry("r3", "a", "alpha", Some("r2")), "v3");
        delete_revision(&store, "r2").expect("purge r2");
        let projects = vec!["alpha".to_string()];
        let elig = eligible_revisions(&store, &projects, "", "");
        assert!(elig.contains_key("r3"), "r3 live");
        assert!(!elig.contains_key("r1"), "r1 must NOT resurrect after intermediate purge");
        // and the tombstone must not itself become visible/eligible
        assert!(!elig.contains_key("r2"), "tombstone is linkage, never a candidate");
    }

    #[test]
    fn superseded_citation_opens_with_marker() {
        // Genuine end-to-end citation behavior: citation rows are created at
        // import; opening a citation to a superseded revision must resolve
        // (supersession never blocks) with the historical marker set.
        let mut store = mem_store();
        imp(&mut store, entry("r1", "a", "alpha", None), "version one text passage");
        imp(&mut store, entry("r2", "a", "alpha", Some("r1")), "version two text passage");
        // find the citation token for an r1 passage
        let token: Option<String> = store.conn.query_row(
            "SELECT c.token FROM citations c JOIN passages p ON c.passage_id = p.id WHERE p.revision = 'r1' LIMIT 1",
            params![], |row| row.get(0),
        ).ok();
        let token = token.expect("citation rows are created at import");
        let opened = store.open_citation(&token, "alpha").expect("open");
        let opened = opened.expect("superseded citation must still resolve");
        assert!(opened.superseded, "superseded marker must be set");
        assert_eq!(opened.revision, "r1");
    }

    #[test]
    fn deletion_authority_ignores_revocation_and_grants() {
        // Withdrawn (revoked everywhere) revisions remain deletable by their
        // owner: authority keys on ownership, so revocation does not deadlock
        // retention compliance.
        let mut store = mem_store();
        imp(&mut store, entry("r1", "alpha-art", "alpha", None), "alpha content");
        revoke(&store, "r1", "alpha").expect("revoke");
        let owners = vec!["alpha".to_string()];
        let (total, non_owned) = source_deletion_authority(&store, "alpha-art", &owners);
        assert_eq!((total, non_owned), (1, 0), "owner keeps deletion authority over withdrawn material");
        // A beta caller — even one the source was shared with via audience —
        // has no deletion authority over alpha's revision.
        let beta = vec!["beta".to_string()];
        let (_, non_owned_beta) = source_deletion_authority(&store, "alpha-art", &beta);
        assert_eq!(non_owned_beta, 1, "recipient of shared material must not be able to delete it");
    }

    #[test]
    fn self_support_never_grounds() {
        let mut store = mem_store();
        let mut e = entry("c1", "a", "alpha", None);
        e.supports = vec!["c1".to_string()];
        imp(&mut store, e, "self support claim");
        let projects = vec!["alpha".to_string()];
        let elig = eligible_revisions(&store, &projects, "", "");
        assert!(!elig.contains_key("c1"), "self-support must fail closed");
    }

    #[test]
    fn chain_ancestors_follow_full_and_partial_and_tombstone_links() {
        let mut store = mem_store();
        // The reviewer's exact shape: broad r1, partial-staging r2, full r3.
        let mut e2 = entry("chain-r2", "a", "alpha", Some("chain-r1"));
        e2.supersede_mode = "partial".into();
        e2.scope = "staging".into();
        imp(&mut store, entry("chain-r1", "a", "alpha", None), "v1");
        imp(&mut store, e2, "v2");
        imp(&mut store, entry("chain-r3", "a", "alpha", Some("chain-r2")), "v3");
        let anc = chain_ancestors(&store);
        assert!(anc["chain-r3"].contains("chain-r2") && anc["chain-r3"].contains("chain-r1"), "transitive closure reaches the root");
        assert!(anc["chain-r2"].contains("chain-r1") && !anc["chain-r2"].contains("chain-r3"), "ancestry is directional");
        assert!(anc.get("chain-r1").is_none(), "the root itself has no ancestors");

        // Deleting the intermediate must not break lineage — tombstones carry it.
        delete_revision(&store, "chain-r2").expect("delete intermediate");
        let anc = chain_ancestors(&store);
        assert!(anc["chain-r3"].contains("chain-r1"), "tombstone linkage preserves transitive ancestry across deletion");
        assert!(anc["chain-r3"].contains("chain-r2"), "the purged intermediate remains visible to lineage");

        // Unchained revisions simply have no entry — callers default to empty.
        imp(&mut store, entry("solo-r1", "b", "alpha", None), "solo");
        let anc = chain_ancestors(&store);
        assert!(anc.get("solo-r1").is_none(), "unchained revisions have no lineage");
    }

    #[test]
    fn chain_ancestors_branching_corrections_share_ancestor_but_not_each_other() {
        let mut store = mem_store();
        // Branching history: r2 and r3 are INDEPENDENT corrections of r1 —
        // neither descends from the other. This is the shape root-only
        // grouping collapsed into one false-negative position.
        imp(&mut store, entry("branch-r1", "a", "alpha", None), "v1");
        imp(&mut store, entry("branch-r2", "a", "alpha", Some("branch-r1")), "v2");
        imp(&mut store, entry("branch-r3", "a", "alpha", Some("branch-r1")), "v3");
        let anc = chain_ancestors(&store);
        assert!(anc["branch-r2"].contains("branch-r1"), "r2 descends from r1");
        assert!(anc["branch-r3"].contains("branch-r1"), "r3 descends from r1");
        assert!(!anc["branch-r2"].contains("branch-r3"), "branches are NOT lineally related — r2 does not descend from r3");
        assert!(!anc["branch-r3"].contains("branch-r2"), "branches are NOT lineally related — r3 does not descend from r2");
    }
}
