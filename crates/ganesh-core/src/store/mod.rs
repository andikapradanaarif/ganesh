use rusqlite::Connection;
use std::fmt;

// Persistence submodules are crate-private: the public API is exactly the
// selective re-export list below — no wildcard, so internal helpers (and the
// raw transaction plumbing) can never leak into the crate boundary by
// accident. SQLite is an implementation detail of this module tree.
mod schema;
mod import;
mod eligibility;
mod delete;
mod owner_queries;
#[cfg(feature = "testutil")]
pub mod testutil;
#[cfg(test)]
mod tests;

// -- public typed API --------------------------------------------------------
pub use import::Tier2MetaWrite;
pub use eligibility::{
    all_revision_meta, chain_ancestors, eligibility_analysis, eligible_revisions, permitted, visible_to,
    AccessCtx, EligibilityAnalysis, RevisionMeta,
};
pub use delete::{
    delete_revision, delete_revision_with_actor, delete_source, revision_owner_project,
    source_deletion_authority,
};
pub use owner_queries::{
    audit_counts, audit_detail_by_rowid, audit_detail_for, audit_event_rows, chain_heads,
    citation_token_for_revision, distinct_scopes, embedding_integrity_counts, embedding_row_count,
    first_passage_id, fts_passage_count, kv_meta_get, list_revisions, malformed_embedding_count,
    is_tier2, redact_leaked_keys, revision_author, revision_author_rows, revision_exists,
    revision_occurred_at, revision_passages, revision_scope_raw, revision_status,
    revision_supersedes_raw, revision_timeline, revoke,
    revoke_with_actor, supports_for, tier2_meta_row, usage_event_rows, withdraw_revision, OwnerRevisionRow,
};
#[cfg(feature = "testutil")]
pub use testutil::*;

// -- crate-internal sharing ---------------------------------------------------
// Transaction plumbing and low-level helpers shared across the core crate
// (tier-2 writes compose imports inside their own transactions) — never
// public: the raw connection must not cross the crate boundary.
pub(crate) use import::import_rows_tx;
pub(crate) use eligibility::supersession_links;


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
    Utf8(std::str::Utf8Error),
}


impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Sqlite(e) => write!(f, "sqlite: {}", e.0),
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



pub struct Store {
    pub(crate) conn: Connection,
}
