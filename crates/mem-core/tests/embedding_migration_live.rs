//! PR 1C Track 5 live migration proof with REAL models: a bge-small 384d
//! store (passages + facts) upgraded in place to the winning candidate
//! embedder via `Store::migrate_embeddings`, exercising mixed-space read
//! protection before cutover, lossless rollback on abort, and post-cutover
//! parity — the exact predeclared migration acceptance shape.
//!
//! SELF-SKIPPING: the candidate embedder lives in gitignored
//! `.local/model-candidates/` which CI checkouts never carry, so the test
//! prints SKIP and passes vacuously there; the PR 1C evaluation record
//! captures the real local run. Own test binary so process-global embedder
//! overrides never race real-model unit tests.

use mem_core::citation::sha256_hex;
use mem_core::facts::{upsert_fact, FactSupportInput, FactWriteSpec};
use mem_core::models::Embedder;
use mem_core::search::{search_full, RetrievalConfig};
use mem_core::store::{
    embedding_row_count, kv_meta_get, test_dense_matrix_is_some, test_migrate_embeddings_interrupt_after,
    EmbeddingSpaceStatus, Store, StoreError,
};
use mem_core::types::ManifestEntry;
use std::sync::{Arc, Mutex};

fn test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn entry(revision: &str, article: &str, text: &str) -> ManifestEntry {
    ManifestEntry {
        article_id: article.into(),
        title: format!("{article} title"),
        pageid: 0,
        revision: revision.into(),
        revision_url: String::new(),
        publisher: "t".into(),
        url: String::new(),
        license: "CC0".into(),
        license_url: String::new(),
        permission: "t".into(),
        retrieved: String::new(),
        bytes: text.len() as u64,
        sha256: sha256_hex(text.as_bytes()),
        file: String::new(),
        family: String::new(),
        effective_from: None,
        effective_until: None,
        occurred_at: Some("2026-01-01".into()),
        author: "tester".into(),
        source_type: "log".into(),
        project: "alpha".into(),
        scope: String::new(),
        authority: 1,
        supersedes: None,
        supersede_mode: String::new(),
        claim_key: String::new(),
        audience: String::new(),
        supports: vec![],
    }
}

fn support_for(store: &Store, revision: &str, text: &str) -> FactSupportInput {
    let pid = mem_core::store::first_passage_id(store, revision).expect("passage id");
    FactSupportInput {
        passage_id: pid,
        span_start: 0,
        span_end: text.len(),
        span_digest: mem_core::facts::sha256_span_prefix(text.as_bytes()),
    }
}

fn populate(store: &mut Store, n_revs: usize) {
    for i in 0..n_revs {
        let text = format!("Alice visited harbor district {i} with notebook {i}.");
        let rev = format!("r{i:03}");
        let art = format!("a{i:03}");
        store.import_snapshot(&entry(&rev, &art, &text), text.as_bytes()).unwrap();
        let sup = support_for(store, &rev, &text);
        upsert_fact(
            store,
            &FactWriteSpec {
                idempotency_key: format!("f{i:03}"),
                project: "alpha".into(),
                scope: String::new(),
                subject: "Alice".into(),
                subject_aliases: vec![],
                entity_kind: "person".into(),
                predicate: "visited".into(),
                object_text: format!("district {i}"),
                object_entity: None,
                object_entity_aliases: vec![],
                slot_cardinality: "multi".into(),
                valid_from: Some("2026-01-01".into()),
                authority: 1,
                extractor_id: "live-migration-test".into(),
                tags: vec![],
                fact_semantics: "episode".into(),
                supports: vec![sup],
                support_groups: vec![],
            },
        )
        .unwrap();
    }
}

/// Resolve the candidate embedder directory: explicit env first, then the
/// PR 1C default winning-arm location relative to the workspace root.
fn candidate_dir() -> Option<String> {
    if let Ok(dir) = std::env::var("MEM_LIVE_MIGRATION_CANDIDATE_DIR") {
        if std::path::Path::new(&dir).is_dir() {
            return Some(dir);
        }
    }
    let default = concat!(env!("CARGO_MANIFEST_DIR"), "/../../.local/model-candidates/leaf-ir-768");
    if std::path::Path::new(default).is_dir() {
        return Some(default.to_string());
    }
    None
}

#[test]
fn live_bge_to_candidate_migration_proof() {
    let _lock = test_lock();
    let Some(cand_dir) = candidate_dir() else {
        eprintln!("SKIP: candidate embedder not present (CI checkout has no .local artifacts)");
        return;
    };
    let bge_dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/embedder-model");
    let Some(bge) = mem_core::embed::load_from_dir(bge_dir).map(Arc::new) else {
        eprintln!("SKIP: baseline embedder weights not present");
        return;
    };
    let Some(candidate) = mem_core::embed::load_from_dir(&cand_dir).map(Arc::new) else {
        panic!("candidate embedder present at {cand_dir} but failed to load — the experiment itself is broken");
    };
    let bge_id = bge.identity();
    let cand_id = candidate.identity();
    assert_ne!(bge_id, cand_id, "the migration proof requires two distinct embedding spaces");
    let bge_dim = bge.dim();
    let cand_dim = candidate.dim();

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("live-mig.db");

    // --- 1. Populate under real bge-small: passages + facts certified in the bge space ---
    mem_core::models::install_embedder(bge.clone());
    let orig_hash = {
        let mut store = Store::open(&db).unwrap();
        populate(&mut store, 70);
        store.rebuild_index().unwrap();
        assert_eq!(
            store.embedding_space_status(),
            EmbeddingSpaceStatus::Matched { model: bge_id.clone(), dim: bge_dim }
        );
        assert_eq!(embedding_row_count(&store), 70);
        store.embedding_index_hash()
    };

    // --- 2. Switch to the candidate WITHOUT migrating: mixed-space protection ---
    mem_core::models::install_embedder(candidate.clone());
    {
        let mut store = Store::open(&db).unwrap();
        match store.embedding_space_status() {
            EmbeddingSpaceStatus::ModelMismatch { stored_model, active_model, .. } => {
                assert_eq!(stored_model, bge_id);
                assert_eq!(active_model, cand_id);
            }
            other => panic!("expected ModelMismatch before migration, got {other:?}"),
        }
        // Writes are refused in the foreign space.
        let txt = "New note written while mismatched.";
        let res = store.import_snapshot(&entry("mismatch-r", "mismatch-a", txt), txt.as_bytes());
        assert!(
            matches!(res, Err(StoreError::EmbeddingSpaceMismatch { .. })),
            "import must be refused under ModelMismatch, got {res:?}"
        );
        // Zero mixed-space reads: the dense matrix refuses foreign vectors,
        // so retrieval degrades to lexical-only rather than computing
        // garbage cross-space dot products.
        assert!(!test_dense_matrix_is_some(&store), "dense matrix must refuse foreign-space vectors");
        let psearch = search_full(
            &store,
            "harbor district 5",
            &["alpha".to_string()],
            "2026-02-01",
            3,
            "",
            &RetrievalConfig::default(),
        )
        .unwrap();
        assert_ne!(psearch.status, "error", "lexical-degraded reads stay live during the migration window");

        // --- 3. Aborted migration: lossless rollback to the bge space ---
        assert!(test_migrate_embeddings_interrupt_after(&store, 1).is_err(), "interrupt hook must abort the migration");
        assert_eq!(store.embedding_index_hash(), orig_hash, "active bge vectors untouched by the aborted migration");
        assert_eq!(kv_meta_get(&store, "embed_model").as_deref(), Some(bge_id.as_str()), "cutover never happened");
        assert!(matches!(store.embedding_space_status(), EmbeddingSpaceStatus::MigrationInProgress { .. }));
        assert!(store.rollback_embedding_migration().unwrap(), "rollback completes");
    }
    mem_core::models::install_embedder(bge.clone());
    {
        let store = Store::open(&db).unwrap();
        assert_eq!(
            store.embedding_space_status(),
            EmbeddingSpaceStatus::Matched { model: bge_id.clone(), dim: bge_dim },
            "rollback restores the exact pre-migration space"
        );
        assert_eq!(store.embedding_index_hash(), orig_hash, "rollback is lossless — bit-identical vectors");
    }

    // --- 4. Full migration to the candidate embedder + post-cutover parity ---
    mem_core::models::install_embedder(candidate.clone());
    {
        let store = Store::open(&db).unwrap();
        let report = store.migrate_embeddings().unwrap();
        assert!(report.cutover_completed, "migration completes cutover: {report:?}");
        assert_eq!(
            store.embedding_space_status(),
            EmbeddingSpaceStatus::Matched { model: cand_id.clone(), dim: cand_dim },
            "post-cutover space is fully the candidate's"
        );
        assert_eq!(embedding_row_count(&store), 70, "every passage re-embedded");
        assert!(test_dense_matrix_is_some(&store), "dense matrix live again in the new space");
        // Post-cutover parity: dense retrieval is live in the candidate space
        // and answers the same probe the pre-migration store answered.
        let psearch = search_full(
            &store,
            "harbor district 5",
            &["alpha".to_string()],
            "2026-02-01",
            3,
            "",
            &RetrievalConfig::default(),
        )
        .unwrap();
        assert_ne!(psearch.status, "error");
        assert!(
            psearch.passages.iter().any(|p| p.text.contains("district 5")),
            "post-cutover dense retrieval returns the migrated evidence"
        );
    }
    eprintln!("live migration proof: bge({bge_id}, dim {bge_dim}) -> candidate({cand_id}, dim {cand_dim}) — mismatch protection, rollback, cutover and post-cutover parity all verified");
}
