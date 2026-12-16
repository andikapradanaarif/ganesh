//! Deterministic lock-release barrier test (review finding A7): proves the
//! two-phase explain pipeline genuinely releases `Mutex<Store>` before
//! resolution, that a concurrent writer makes progress DURING the reader's
//! finalization, and that the reader's response is a consistent pre-mutation
//! snapshot — never a torn read across the mutation boundary.
//!
//! Choreography (deterministic via two barriers):
//!   1. Reader acquires the mutex, captures `explain_snapshot` under it,
//!      drops the guard, then signals barrier-1.
//!   2. Writer waits on barrier-1, acquires the SAME mutex — possible only if
//!      the reader truly released it — commits a grounded superseding write
//!      (the slot's object flips Paris → Berlin), releases the mutex, signals
//!      barrier-2.
//!   3. Reader waits barrier-2 and finalizes: the response MUST reflect the
//!      pre-mutation snapshot (active / Paris), because every SQL input was
//!      captured under the lock before the writer committed.
//!   4. A subsequent fresh read observes the committed mutation
//!      (superseded / Berlin) — proving the writer's commit was real.

use mem_core::citation::sha256_hex;
use mem_core::facts::{self, FactSupportInput, FactWriteSpec};
use mem_core::store::{self, Store};
use mem_core::types::ManifestEntry;
use std::sync::{Arc, Barrier, Mutex};

fn entry(revision: &str, occurred: &str) -> ManifestEntry {
    ManifestEntry {
        article_id: revision.into(), title: revision.into(), pageid: 0, revision: revision.into(),
        revision_url: String::new(), publisher: "t".into(), url: String::new(), license: "CC0".into(),
        license_url: String::new(), permission: "t".into(), retrieved: String::new(),
        bytes: 0, sha256: String::new(), file: String::new(), family: String::new(),
        effective_from: None, effective_until: None, occurred_at: Some(occurred.into()),
        author: "offlock-test".into(), source_type: "synthetic".into(), project: "alpha".into(),
        scope: String::new(), authority: 0, supersedes: None, supersede_mode: String::new(),
        claim_key: String::new(), audience: String::new(), supports: vec![],
    }
}

fn support(store: &Store, revision: &str, needle: &str) -> FactSupportInput {
    let (pid, ptext) = store::test_passage_containing(store, revision, needle).expect("passage");
    let start = ptext.find(needle).expect("needle");
    let end = start + needle.len();
    FactSupportInput {
        passage_id: pid,
        span_start: start,
        span_end: end,
        span_digest: facts::sha256_span_prefix(&ptext.as_bytes()[start..end]),
    }
}

fn city_spec(key: &str, object: &str, valid_from: &str, supports: Vec<FactSupportInput>) -> FactWriteSpec {
    FactWriteSpec {
        idempotency_key: key.into(), project: "alpha".into(), scope: String::new(),
        subject: "Alice".into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: "lives_in".into(), object_text: object.into(), object_entity: None,
        object_entity_aliases: vec![], slot_cardinality: "single".into(),
        valid_from: Some(valid_from.into()), authority: 0, extractor_id: "offlock".into(),
        tags: vec![], fact_semantics: String::new(), supports, support_groups: vec![],
    }
}

fn explain_req(fact_id: &str) -> facts::explain::ExplainRequest {
    facts::explain::ExplainRequest {
        fact_id: Some(fact_id.into()), subject: None, predicate: None, query: None,
        as_of: Some("2026-06-01".into()), scope: None, include_metrics: false,
    }
}

#[test]
fn snapshot_finalize_isolated_from_concurrent_committed_mutation() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("facts.db");
    let store = Arc::new(Mutex::new(Store::open(&db).expect("open")));

    // Grounding revision + the original Paris fact.
    {
        let mut guard = store.lock().unwrap();
        let text = "Alice lives in Paris since the spring of 2025.".to_string();
        let mut e = entry("rev-city", "2025-01-01");
        e.sha256 = sha256_hex(text.as_bytes());
        e.bytes = text.len() as u64;
        guard.import_snapshot(&e, text.as_bytes()).expect("import");
        let sup = support(&guard, "rev-city", "Alice lives in Paris");
        let receipt = facts::upsert_fact(&mut guard, &city_spec("city-paris", "Paris", "2025-02-01", vec![sup])).expect("paris write");
        assert_ne!(receipt.status, "already_present");
    }
    // Resolve the Paris fact id once for the reader.
    let paris_id = {
        let guard = store.lock().unwrap();
        let response = facts::explain::explain_fact(&guard, &["alpha".to_string()], &facts::explain::ExplainRequest {
            fact_id: None, subject: Some("Alice".into()), predicate: Some("lives_in".into()), query: None,
            as_of: Some("2026-06-01".into()), scope: None, include_metrics: false,
        }).expect("lookup explain");
        response.fact_id.clone().expect("paris fact id")
    };

    let barrier1 = Arc::new(Barrier::new(2));
    let barrier2 = Arc::new(Barrier::new(2));

    // Writer thread: waits for the reader's post-snapshot signal, then commits
    // the superseding Berlin write through the SAME mutex — acquiring it at
    // all already proves the reader released the guard.
    let writer = {
        let store = store.clone();
        let barrier1 = barrier1.clone();
        let barrier2 = barrier2.clone();
        std::thread::spawn(move || {
            barrier1.wait();
            let mut guard = store.lock().unwrap();
            let sup = support(&guard, "rev-city", "Alice lives in Paris");
            let receipt = facts::upsert_fact(&mut guard, &city_spec("city-berlin", "Berlin", "2025-09-01", vec![sup])).expect("berlin write");
            assert_eq!(receipt.status, "inserted", "the superseding write must commit fresh content");
            drop(guard);
            barrier2.wait();
        })
    };

    // Reader: snapshot under the lock, drop the guard, signal, then finalize
    // only after the writer has committed — the harshest possible interleave.
    let snapshot = {
        let guard = store.lock().unwrap();
        facts::explain::explain_snapshot(&guard, &["alpha".to_string()], &explain_req(&paris_id)).expect("snapshot")
    };
    // Guard is dropped here — the mutex is genuinely released BEFORE the
    // writer is allowed to proceed.
    barrier1.wait();
    barrier2.wait();
    let response = snapshot.finalize_response().expect("finalize");

    // The finalized response is the consistent PRE-mutation snapshot: Paris
    // is still the active belief even though Berlin is already committed.
    assert_eq!(response.status, "ok");
    assert_eq!(
        response.belief_status.as_deref(),
        Some("active"),
        "pre-mutation snapshot must report the Paris belief as active"
    );
    assert_eq!(
        response.resolution.as_ref().map(|r| r.temporal.as_str()),
        Some("in_window"),
        "pre-mutation snapshot temporal diagnosis must be in_window"
    );

    writer.join().expect("writer thread must not panic");

    // A fresh read observes the committed mutation: the Paris fact is now
    // superseded, and the slot lookup resolves to Berlin.
    let after = {
        let guard = store.lock().unwrap();
        facts::explain::explain_fact(&guard, &["alpha".to_string()], &explain_req(&paris_id)).expect("post explain")
    };
    assert_eq!(
        after.belief_status.as_deref(),
        Some("superseded"),
        "post-mutation read must report the original Paris fact superseded"
    );
    let slot_after = {
        let guard = store.lock().unwrap();
        facts::explain::explain_fact(&guard, &["alpha".to_string()], &facts::explain::ExplainRequest {
            fact_id: None, subject: Some("Alice".into()), predicate: Some("lives_in".into()), query: None,
            as_of: Some("2026-06-01".into()), scope: None, include_metrics: false,
        }).expect("slot explain")
    };
    let berlin_id = slot_after.fact_id.clone().expect("slot resolves post-mutation");
    assert_ne!(berlin_id, paris_id, "the slot must resolve to the successor fact");
    assert_eq!(slot_after.belief_status.as_deref(), Some("active"));
}
