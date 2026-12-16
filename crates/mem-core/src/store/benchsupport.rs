//! Read-only fixture inspection helpers for the benchmark harness
//! (`mem-bench` feature `bench-support`): observation-only queries over
//! durable state — never a mutation, corruption or injection. Kept
//! deliberately separate from the `testutil` corruption-injection helpers so
//! the benchmark can depend on inspection without pulling fault-injection
//! surface into its build.
use super::*;
use rusqlite::params;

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

/// Count rows in one table — fixture state verification without raw SQL in
/// integration tests. Restricted to the small fixed vocabulary of durable
/// Count rows in one table — fixture state verification without raw SQL in
/// integration tests. Restricted to the small fixed vocabulary of durable
/// tables the recovery test audits.
#[doc(hidden)]
pub fn test_count_rows(store: &Store, table: &str) -> i64 {
    assert!(
        matches!(table, "facts" | "fact_assertions" | "fact_support_groups" | "fact_supports" | "fact_edges" | "audit_events" | "passages" | "revisions" | "embeddings"),
        "test_count_rows vocabulary guard: {table}"
    );
    store
        .conn
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
        .expect("fixture row count must succeed")
}
