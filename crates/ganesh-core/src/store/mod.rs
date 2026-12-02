use rusqlite::Connection;
use std::fmt;

pub mod schema;
pub mod import;
pub mod eligibility;
pub mod delete;
pub mod owner_queries;
#[cfg(feature = "testutil")]
pub mod testutil;
#[cfg(test)]
mod tests;

pub use import::*;
pub use eligibility::*;
pub use delete::*;
pub use owner_queries::*;
#[cfg(feature = "testutil")]
pub use testutil::*;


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
            StoreError::Utf8(e) => write!(f, "utf8: {e}"),
        }
    }
}


impl std::error::Error for StoreError {}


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
