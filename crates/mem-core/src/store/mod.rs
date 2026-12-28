use rusqlite::{params, Connection};
use std::fmt;

// Persistence submodules are crate-private: the public API is exactly the
// selective re-export list below — no wildcard, so internal helpers (and the
// raw transaction plumbing) can never leak into the crate boundary by
// accident. SQLite is an implementation detail of this module tree.
mod schema;
mod dense_cache;
mod passage_counts;
mod import;
mod eligibility;
mod delete;
mod owner_queries;
#[cfg(feature = "bench-support")]
pub mod benchsupport;
#[cfg(feature = "testutil")]
pub mod testutil;
#[cfg(test)]
mod tests;

// -- public typed API --------------------------------------------------------

/// Project identity is sequence-shaped across search, citations and policy.
/// Commas are reserved as the encoding separator for legacy audience lists,
/// so a comma inside one project name would make identity ambiguous.
pub fn project_name_invalid(project: &str) -> bool {
    project.contains(',')
}

pub use import::Tier2MetaWrite;
pub use schema::SnapshotStats;
pub use eligibility::{
    all_revision_meta, chain_ancestors, chain_ancestors_for, eligibility_analysis, eligible_revisions, passage_eligible_in_store, passages_eligibility_in_store, permitted, visible_to,
    EligibilityAnalysis, RevisionMeta,
};
pub use delete::{
    delete_revision, delete_revision_with_actor, delete_source, revision_owner_project,
    source_deletion_authority,
};
pub use owner_queries::{
    audit_counts, audit_detail_by_rowid, audit_detail_for, audit_event_rows, chain_heads,
    citation_token_for_revision, distinct_scopes, embedding_integrity_counts, embedding_row_count,
    first_passage_id, fact_embeddings_need_rebuild, fts_passage_count, kv_meta_get, list_revisions, malformed_embedding_count,
    is_tier2, redact_leaked_keys, revision_author, revision_author_rows, revision_exists,
    revision_occurred_at, revision_passages, revision_scope_raw, revision_status,
    revision_supersedes_raw, revision_timeline, revoke,
    revoke_with_actor, supports_for, tier2_meta_row, usage_event_rows, withdraw_revision, OwnerRevisionRow,
};
#[cfg(feature = "bench-support")]
pub use benchsupport::*;
#[cfg(feature = "testutil")]
pub use testutil::*;

// -- crate-internal sharing ---------------------------------------------------
// Transaction plumbing and low-level helpers shared across the core crate
// (tier-2 writes compose imports inside their own transactions) — never
// public: the raw connection must not cross the crate boundary.
pub(crate) use import::{
    certify_embedding_watermark_tx, check_embedding_space_for_write_tx, import_rows_tx,
    revision_id_invalid,
};
pub use import::{EmbeddingSpaceStatus, MigrationReport};
pub(crate) use eligibility::{eligible_and_superseded_revisions, filter_openable_revisions, supersession_links};


/// Opaque SQLite driver error. The encapsulation boundary is real: the type
/// deliberately hides the rusqlite representation so the persistence engine
/// is not part of the core crate's public API — downstream consumers can
/// display or propagate it, never destructure or construct it.
pub struct SqliteError(pub(crate) rusqlite::Error);

impl fmt::Debug for SqliteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

impl fmt::Display for SqliteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for SqliteError {}

#[derive(Debug)]
pub enum StoreError {
    Sqlite(SqliteError),
    /// Revision identifiers become passage-id prefixes (`revision#pN`), so
    /// separators and ASCII control characters are outside the typed identity alphabet.
    InvalidRevisionId { revision: String },
    /// Project identifiers are sequence elements; commas are reserved list separators.
    InvalidProjectName { project: String },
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
    /// Correction metadata violates the typed invariants — wrong revision,
    /// unknown record kind, malformed payload, or serving columns disagreeing
    /// with the payload projection they must mirror.
    InvalidTier2Meta { detail: String },
    /// Embedder loaded but inference returned nothing during rebuild — the
    /// table stays incomplete and the caller must not treat repair as done.
    EmbeddingInferenceFailed { detail: String },
    /// The store's certified vector space disagrees with the active embedder
    /// (dimension or model identity). Writes refuse to mix foreign vectors
    /// into a certified table until `migrate_embeddings()` runs.
    EmbeddingSpaceMismatch {
        stored_model: String,
        stored_dim: usize,
        active_model: String,
        active_dim: usize,
    },
    /// A durable fact/entity write or read violates grounding, identity,
    /// temporal or cardinality invariants. These are deterministic client
    /// validation failures, never silent no-ops.
    InvalidFact { detail: String },
    /// A fact/entity endpoint or feedback target does not exist in the
    /// caller's project — or is indistinguishable from absent. Classified
    /// at construction so HTTP adaptation never inspects message strings.
    /// The display form is byte-identical to `InvalidFact`: the wire body
    /// and any log line are unchanged by the classification.
    FactNotFoundOrIneligible { detail: String },
    /// An idempotency-key replay carries a different payload than the
    /// recorded write — a client-visible conflict, typed distinctly from
    /// malformed input so adapters can classify it without string matching.
    FactIdempotencyConflict { detail: String },
    Utf8(std::str::Utf8Error),
}


impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Sqlite(e) => write!(f, "sqlite: {}", e.0),
            StoreError::InvalidRevisionId { revision } => {
                write!(f, "invalid revision id {revision:?}: `#` and ASCII control characters are not allowed")
            }
            StoreError::InvalidProjectName { project } => {
                write!(f, "invalid project name {project:?}: commas are not allowed")
            }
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
            StoreError::InvalidTier2Meta { detail } => write!(f, "invalid tier2 metadata: {detail}"),
            StoreError::EmbeddingInferenceFailed { detail } => write!(f, "embedding inference failed: {detail}"),
            StoreError::EmbeddingSpaceMismatch { stored_model, stored_dim, active_model, active_dim } => {
                write!(
                    f,
                    "embedding space mismatch: store certified to model {stored_model:?} (dim {stored_dim}), active embedder is {active_model:?} (dim {active_dim}); run migrate_embeddings()"
                )
            }
            StoreError::InvalidFact { detail } => write!(f, "invalid fact: {detail}"),
            StoreError::FactNotFoundOrIneligible { detail } => write!(f, "invalid fact: {detail}"),
            StoreError::FactIdempotencyConflict { detail } => write!(f, "invalid fact: {detail}"),
            StoreError::Utf8(e) => write!(f, "utf8: {e}"),
        }
    }
}


impl std::error::Error for StoreError {}


// Deliberate, documented remnant of the SQLite surface: this one-way
// construction convenience exists because every internal database operation
// errors through it — removing it would mean rewriting hundreds of `?` sites
// for no encapsulation gain, since the wrapped error stays opaque (the
// pub(crate) field cannot be destructured downstream) and no rusqlite
// functionality is exposed. It does not weaken the boundary: a consumer
// determined to couple itself to the database file needs no help from this
// crate's API to do so.
impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        StoreError::Sqlite(SqliteError(e))
    }
}


#[derive(Debug, PartialEq, Eq)]
pub enum ImportOutcome {
    Imported { passages: usize },
    AlreadyPresent { passages: usize },
}



pub(crate) type EligibilityCacheKey = (u64, i64, Vec<String>, String, String);
pub(crate) type EmbedSpaceCacheEntry = ((u64, i64), usize, String, bool, bool);
pub(crate) type PassageCountCache = Option<passage_counts::RevisionPassageCounts>;
pub(crate) type EligibilityCacheEntry = (
    EligibilityCacheKey,
    std::collections::HashMap<String, RevisionMeta>,
    std::collections::HashSet<String>,
);

pub struct Store {
    pub(crate) conn: Connection,
    /// Content-mutation generation (issue #228): bumped by every write that
    /// alters retrieval-relevant state — imports, tier-2 writes, corrections,
    /// deletions, revocations, withdrawals, rebuilds. Delivery telemetry
    /// (`usage_events`) and pure audit rows deliberately do NOT bump it: they
    /// cannot affect any query result, and counting them would invalidate
    /// derived caches on every search delivery. The generation is the
    /// same-connection half of cache validity; `PRAGMA data_version` covers
    /// mutations committed through OTHER connections.
    pub(crate) mutation_gen: std::cell::Cell<u64>,
    /// Diagnostic scan counter for the fact-edge table: every
    /// `load_fact_edges` call increments it, so resolution work counters
    /// measure actual scan counts instead of assuming the single-scan
    /// discipline. Test-only observability — never read on production paths.
    pub(crate) edge_scans: std::cell::Cell<usize>,
    /// Real SQL execution counters for the closure slot machinery: per-fact
    /// slot lookups, per-slot member-id queries, and slot-metadata index
    /// builds. They count ACTUAL executions at the instrumented sites, so a
    /// regression reintroducing per-node SQL in the closure is directly
    /// observable instead of structurally invisible. Test-only
    /// observability — never read on production paths.
    pub(crate) slot_lookup_queries: std::cell::Cell<usize>,
    pub(crate) slot_member_queries: std::cell::Cell<usize>,
    /// Whole-store metadata scan counter (G8): every `all_revision_meta`
    /// call increments it, so the targeted citation path's zero-scan
    /// discipline is directly observable per store — race-free under
    /// parallel tests, unlike a process-global atomic. Test-only
    /// observability — never read on production paths.
    pub(crate) all_revision_meta_calls: std::cell::Cell<usize>,
    /// Exact SQL-operation counter for the targeted citation paths (H2/H3):
    /// incremented on every query `is_superseded_unscoped` and
    /// `TargetedSupportEval` execute, so tests assert deterministic operation
    /// bounds instead of timing shapes.
    pub(crate) citation_targeted_sql_ops: std::cell::Cell<usize>,
    pub(crate) slot_metadata_scans: std::cell::Cell<usize>,
    /// Generation-keyed dense matrix cache — see `dense_cache.rs`.
    pub(crate) dense_cache: std::cell::RefCell<Option<dense_cache::DenseMatrix>>,
    /// Token-validated fact-edge graph cache (C4/E6): one shared immutable
    /// edge-table snapshot with a prebuilt endpoint index, reused across
    /// consecutive reads until any content mutation. Structural index only —
    /// no schema, no DDL.
    pub(crate) edge_graph_cache: std::cell::RefCell<Option<std::sync::Arc<crate::facts::truth::CachedEdgeGraph>>>,
    pub(crate) eligibility_cache: std::cell::RefCell<Vec<EligibilityCacheEntry>>,
    pub(crate) passage_count_cache: std::cell::RefCell<PassageCountCache>,
    /// Token-cached certified embedding-space compatibility flags:
    /// `(token, active_dim, active_model, passages_ok, facts_ok)`.
    pub(crate) embed_space_cache: std::cell::RefCell<Option<EmbedSpaceCacheEntry>>,
    /// One-shot stderr warning guard per store when degrading dense scoring
    /// due to a certified vector-space mismatch.
    pub(crate) embed_mismatch_warned: std::cell::Cell<bool>,
}

impl Store {
    /// Record a content mutation: every store write path that changes
    /// retrieval-relevant state must call this exactly once after its commit.
    /// The call sites are the closed mutation surface of this module tree —
    /// rusqlite is encapsulated here, so no write can bypass them.
    pub(crate) fn note_content_mutation(&self) {
        self.mutation_gen.set(self.mutation_gen.get() + 1);
        self.dense_cache.borrow_mut().take();
        self.edge_graph_cache.borrow_mut().take();
        self.eligibility_cache.borrow_mut().clear();
        self.passage_count_cache.borrow_mut().take();
        self.embed_space_cache.borrow_mut().take();
    }

    /// Cache-validity token for derived read caches: the local mutation
    /// generation plus SQLite's `PRAGMA data_version`, which advances when
    /// ANY other connection commits to this database file. Together they
    /// cover same-connection writes (generation) and external writes (data
    /// version) — a hit on a matching token is always fresh. The data-version
    /// read failing closed yields a never-matching token, not a stale hit.
    /// Content hash of every passage_entities row in scan order (PR #229
    /// review): the incremental-parity proof must snapshot the entity index
    /// itself — counting FTS rows says nothing about entity content.
    pub fn entity_index_hash(&self) -> String {
        let mut stmt = match self
            .conn
            .prepare("SELECT entity, passage_id FROM passage_entities ORDER BY entity, passage_id")
        {
            Ok(s) => s,
            Err(_) => return "error".to_string(),
        };
        let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)));
        let mut acc = String::new();
        if let Ok(rows) = rows {
            for r in rows.flatten() {
                acc.push_str(&r.0);
                acc.push('|');
                acc.push_str(&r.1);
                acc.push('\n');
            }
        }
        crate::citation::sha256_hex(acc.as_bytes())
    }

    /// Content hash of all embedding blobs keyed by passage id (PR #229
    /// review): dense parity must compare actual vector bytes — row counts
    /// cannot catch wrong incremental embedding context or width divergence.
    pub fn embedding_index_hash(&self) -> String {
        let mut stmt = match self.conn.prepare("SELECT passage_id, vector FROM embeddings ORDER BY passage_id") {
            Ok(s) => s,
            Err(_) => return "error".to_string(),
        };
        let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?)));
        let mut acc: Vec<u8> = Vec::new();
        if let Ok(rows) = rows {
            for r in rows.flatten() {
                acc.extend_from_slice(r.0.as_bytes());
                acc.push(b'|');
                acc.extend_from_slice(&r.1);
                acc.push(b'\n');
            }
        }
        crate::citation::sha256_hex(&acc)
    }

    /// True when any passage of the revision lacks an embedding row (PR #229
    /// review): post-write truthfulness for receipts — actual committed state,
    /// not propagation trust. In intentionally model-less deployments every
    /// revision has the gap; callers compose that with embed::availability.
    pub fn revision_embedding_gap(&self, revision: &str) -> bool {
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM passages p WHERE p.revision = ?1
                 AND NOT EXISTS (SELECT 1 FROM embeddings e WHERE e.passage_id = p.id)",
                params![revision],
                |row| row.get::<_, i64>(0),
            )
            .map(|n| n > 0)
            .unwrap_or(true)
    }

    /// Cache-validity token for the shared edge graph: the same
    /// mutation-generation + `PRAGMA data_version` pair backing every other
    /// derived read cache — same-connection writes advance the generation,
    /// cross-connection commits advance the data version, so a matching
    /// token always means fresh.
    pub(crate) fn cache_token(&self) -> (u64, i64) {
        self.storage_version_token()
    }

    pub fn storage_version_token(&self) -> (u64, i64) {
        // Fail-closed means NEVER CACHEABLE (PR #229 review): a static -1
        // fallback would make repeated pragma failures share one token and
        // therefore match each other. A never-repeating negative sentinel
        // makes every failure token unique — nothing validates or inserts
        // against a store whose versioning cannot be observed.
        let dv: i64 = self.conn.query_row("PRAGMA data_version", [], |row| row.get(0)).unwrap_or_else(|_| {
            static SENTINEL: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(-1);
            SENTINEL.fetch_sub(1, std::sync::atomic::Ordering::Relaxed)
        });
        (self.mutation_gen.get(), dv)
    }
}
