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

/// Readback of every embedding row as (passage_id, f32 vector) for the
/// noise-bounded parity comparison — see incremental_parity.rs for why row
/// bytes cannot be compared exactly across differently-composed batches.
pub fn test_embedding_vectors(store: &Store) -> std::collections::BTreeMap<String, Vec<f32>> {
    let mut stmt = store.conn.prepare("SELECT passage_id, vector FROM embeddings ORDER BY passage_id").expect("prepare");
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))).expect("query");
    let mut out = std::collections::BTreeMap::new();
    for r in rows {
        let (id, blob) = r.expect("row");
        let v: Vec<f32> = blob.chunks(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
        out.insert(id, v);
    }
    out
}

/// Count FTS rows matching a raw token — redaction regression probes assert
/// the bearer material is gone from the derived index, not just canonical rows.
pub fn test_fts_match_count(store: &Store, token: &str) -> i64 {
    store
        .conn
        .query_row(
            "SELECT COUNT(*) FROM passages_fts WHERE instr(index_text, ?1) > 0",
            params![token],
            |r| r.get(0),
        )
        .unwrap_or(0)
}

/// Read the single durable fact embedding in small fixture stores.
#[doc(hidden)]
pub fn test_single_fact_embedding(store: &Store) -> Option<Vec<u8>> {
    store
        .conn
        .query_row("SELECT embedding FROM facts", [], |r| r.get::<_, Option<Vec<u8>>>(0))
        .expect("fixture fact embedding read must succeed")
}

/// Locate the passage containing `needle` inside one revision — benchmark
/// support construction without raw SQL in the harness.
#[doc(hidden)]
pub fn test_passage_containing(store: &Store, revision: &str, needle: &str) -> Option<(String, String)> {
    let mut stmt = store
        .conn
        .prepare("SELECT id, text FROM passages WHERE revision = ?1 AND instr(text, ?2) > 0 ORDER BY seq LIMIT 1")
        .expect("passage lookup prepare must succeed");
    stmt.query_row(params![revision, needle], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .ok()
}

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

/// Count rows in one table — fixture state verification without raw SQL in
/// integration tests. Restricted to the small fixed vocabulary of durable
/// tables the recovery test audits.
#[doc(hidden)]
pub fn test_count_rows(store: &Store, table: &str) -> i64 {
    assert!(
        matches!(table, "facts" | "fact_assertions" | "fact_support_groups" | "fact_supports" | "fact_edges" | "audit_events" | "passages" | "revisions"),
        "test_count_rows vocabulary guard: {table}"
    );
    store
        .conn
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
        .expect("fixture row count must succeed")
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
