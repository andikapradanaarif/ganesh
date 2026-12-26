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


/// Simulate corruption/operator damage to the support-link table.
#[doc(hidden)]
pub fn test_drop_supports_table(store: &Store) {
    store
        .conn
        .execute("DROP TABLE supports", [])
        .expect("fixture supports-table drop must succeed");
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

/// Deterministic mid-migration interruption hook: commits at most `chunks`
/// staging chunks and returns `EmbeddingInferenceFailed` before cutover,
/// leaving the active vector space untouched for rollback/resume tests.
#[doc(hidden)]
pub fn test_migrate_embeddings_interrupt_after(store: &Store, chunks: usize) -> Result<MigrationReport, StoreError> {
    store.migrate_embeddings_inner(Some(chunks))
}

/// Probe whether `Store::dense_matrix()` exposes vectors for the active embedder.
#[doc(hidden)]
pub fn test_dense_matrix_is_some(store: &Store) -> bool {
    store.dense_matrix().is_some()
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

/// Mutate a fact's stored tags directly for stale-digest migration tests.
#[doc(hidden)]
pub fn test_set_fact_tags(store: &Store, fact_id: &str, tags: &str) {
    let affected = store
        .conn
        .execute("UPDATE facts SET tags = ?1 WHERE fact_id = ?2", params![tags, fact_id])
        .expect("fixture fact tag rewrite must succeed");
    assert_eq!(affected, 1, "fixture fact tag rewrite must match one row");
}

/// Set one `kv_meta` key directly for partial-watermark migration tests.
#[doc(hidden)]
pub fn test_set_kv_meta(store: &Store, key: &str, value: &str) {
    store
        .conn
        .execute("INSERT OR REPLACE INTO kv_meta (key, value) VALUES (?1, ?2)", params![key, value])
        .expect("fixture kv_meta set must succeed");
}

/// Delete one `kv_meta` key directly for partial-watermark migration tests.
#[doc(hidden)]
pub fn test_delete_kv_meta(store: &Store, key: &str) {
    store
        .conn
        .execute("DELETE FROM kv_meta WHERE key = ?1", params![key])
        .expect("fixture kv_meta delete must succeed");
}

/// Readback of every embedding row as (passage_id, f32 vector) for the
/// Locate the passage containing `needle` inside one revision — benchmark
/// Install a failing trigger simulating an interrupted/corrupted write at the
/// storage layer — the operational recovery test's fault-injection hook.
#[doc(hidden)]
pub fn test_create_fail_trigger(store: &Store, name: &str, table: &str) {
    store
        .conn
        .execute(
            &format!("CREATE TRIGGER {name} BEFORE INSERT ON {table} BEGIN SELECT RAISE(FAIL, 'injected failure'); END"),
            [],
        )
        .expect("fixture trigger creation must succeed");
}

/// Remove a fault-injection trigger.
#[doc(hidden)]
pub fn test_drop_trigger(store: &Store, name: &str) {
    store
        .conn
        .execute(&format!("DROP TRIGGER IF EXISTS {name}"), [])
        .expect("fixture trigger drop must succeed");
}

/// Run a WAL checkpoint — the backup-preparation step of the recovery
/// runbook, exercised exactly as operations performs it.
#[doc(hidden)]
pub fn test_wal_checkpoint_truncate(store: &Store) {
    store
        .conn
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .expect("wal checkpoint must succeed");
}
