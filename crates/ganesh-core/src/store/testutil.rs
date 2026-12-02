//! Test-support mutations: corruption simulation and fixture injection for
//! the server's resilience and migration tests. These are NOT part of the
//! operational API — they exist so integration tests can construct abnormal
//! states without raw SQL, keeping Store.conn encapsulated inside the core.
use super::*;
use rusqlite::params;

/// Insert one audit row with an explicit rowid (fixture construction).
#[doc(hidden)]
pub fn test_inject_audit_row(store: &Store, rowid: Option<i64>, ts: &str, event: &str, revision: &str, detail: &str) {
    match rowid {
        Some(id) => {
            store
                .conn
                .execute(
                    "INSERT INTO audit_events (rowid, ts, event, revision, detail) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![id, ts, event, revision, detail],
                )
                .expect("fixture audit row injection must succeed");
        }
        None => {
            store
                .conn
                .execute(
                    "INSERT INTO audit_events (ts, event, revision, detail) VALUES (?1, ?2, ?3, ?4)",
                    params![ts, event, revision, detail],
                )
                .expect("fixture audit row injection must succeed");
        }
    }
}

/// Simulate total embedding loss (crash before batch completion).
#[doc(hidden)]
pub fn test_delete_all_embeddings(store: &Store) {
    store.conn.execute("DELETE FROM embeddings", []).expect("fixture embedding deletion must succeed");
}

/// Simulate partial embedding loss of the first `limit` rows.
#[doc(hidden)]
pub fn test_delete_some_embeddings(store: &Store, limit: i64) {
    store
        .conn
        .execute("DELETE FROM embeddings WHERE rowid IN (SELECT rowid FROM embeddings LIMIT ?1)", params![limit])
        .expect("fixture partial embedding deletion must succeed");
}

/// Simulate watermark loss (store indexed before watermark bookkeeping).
#[doc(hidden)]
pub fn test_clear_embedding_watermarks(store: &Store) {
    store
        .conn
        .execute("DELETE FROM kv_meta WHERE key IN ('embed_dim', 'embed_model')", [])
        .expect("fixture watermark deletion must succeed");
}

/// Simulate a truncated embedding blob in the first row.
#[doc(hidden)]
pub fn test_truncate_first_embedding(store: &Store) {
    let affected = store
        .conn
        .execute(
            "UPDATE embeddings SET vector = substr(vector, 1, length(vector) - 4) WHERE rowid IN (SELECT rowid FROM embeddings LIMIT 1)",
            [],
        )
        .expect("fixture embedding truncation must succeed");
    assert_eq!(affected, 1, "fixture corruption must not no-op — the test is vacuous otherwise");
}

/// Simulate a pre-fix row written with raw key material in the author column.
#[doc(hidden)]
pub fn test_set_revision_author(store: &Store, revision: &str, author: &str) {
    store
        .conn
        .execute("UPDATE revisions SET author = ?1 WHERE revision = ?2", params![author, revision])
        .expect("fixture author rewrite must succeed");
}
