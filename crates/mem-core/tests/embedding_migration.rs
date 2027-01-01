//! MP7 safe embedding migration, interrupted resume, atomic cutover,
//! rollback, and mixed-space protection tests using deterministic mock
//! embedders of widths 3 and 8 (own process so global embedder overrides
//! never race with real-model test binaries).

use mem_core::citation::sha256_hex;
use mem_core::facts::{profile::build_entity_profiles, query::search_facts, upsert_fact, FactSupportInput, FactWriteSpec};
use mem_core::model_manifest::QaCalibration;
use mem_core::models::{Embedder, QaVerifier};
use mem_core::qa_verify::QaVerdict;
use mem_core::search::{search, search_full, RetrievalConfig};
use mem_core::store::{
    embedding_row_count, kv_meta_get, test_delete_kv_meta, test_dense_matrix_is_some,
    test_migrate_embeddings_interrupt_after, test_set_fact_tags, test_set_kv_meta,
    test_set_revision_author, test_truncate_first_embedding, EmbeddingSpaceStatus, Store,
    StoreError,
};
use mem_core::types::ManifestEntry;
use std::sync::{Arc, Mutex};

fn test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

struct MockEmbedder {
    id: String,
    dim: usize,
    seed: u8,
    calls: Mutex<usize>,
    query_calls: Mutex<usize>,
    embedded_texts: Mutex<Vec<String>>,
}

impl MockEmbedder {
    fn new(id: &str, dim: usize, seed: u8) -> Arc<Self> {
        Arc::new(Self {
            id: id.to_string(),
            dim,
            seed,
            calls: Mutex::new(0),
            query_calls: Mutex::new(0),
            embedded_texts: Mutex::new(Vec::new()),
        })
    }

    fn vector_for(&self, text: &str) -> Vec<f32> {
        let mut h_in = Vec::with_capacity(1 + text.len());
        h_in.push(self.seed);
        h_in.extend_from_slice(text.as_bytes());
        let hex = sha256_hex(&h_in);
        let bytes = hex.as_bytes();
        let mut v = vec![0.0f32; self.dim];
        for (i, slot) in v.iter_mut().enumerate() {
            let b = bytes[i % bytes.len()] as f32;
            *slot = (b - 64.0) / 64.0 + (i as f32) * 0.01;
        }
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        for x in &mut v {
            *x /= norm;
        }
        v
    }

    fn total_embedded(&self) -> usize {
        self.embedded_texts.lock().unwrap().len()
    }

    fn total_query_calls(&self) -> usize {
        *self.query_calls.lock().unwrap()
    }
}

impl Embedder for MockEmbedder {
    fn dim(&self) -> usize {
        self.dim
    }

    fn embed_batch(&self, texts: &[String]) -> Option<Vec<Vec<f32>>> {
        *self.calls.lock().unwrap() += 1;
        self.embedded_texts.lock().unwrap().extend(texts.iter().cloned());
        Some(texts.iter().map(|t| self.vector_for(t)).collect())
    }

    fn embed_query(&self, query: &str) -> Option<Vec<f32>> {
        *self.query_calls.lock().unwrap() += 1;
        Some(self.vector_for(query))
    }

    fn identity(&self) -> String {
        self.id.clone()
    }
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
    let end = text.len();
    FactSupportInput {
        passage_id: pid,
        span_start: 0,
        span_end: end,
        span_digest: mem_core::facts::sha256_span_prefix(text.as_bytes()),
    }
}

fn count_table_rows(db: &std::path::Path, table: &str) -> i64 {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0)).unwrap()
}

fn import_one_passage(store: &mut Store, revision: &str, article: &str, text: &str) {
    store.import_snapshot(&entry(revision, article, text), text.as_bytes()).unwrap();
    store.rebuild_index().unwrap();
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
                extractor_id: "mp7-test".into(),
                tags: vec![],
                fact_semantics: "episode".into(),
                supports: vec![sup],
                support_groups: vec![],
            },
        )
        .unwrap();
    }
}

#[test]
fn mp7_migration_resume_rollback_cutover_and_mixed_space_guards() {
    let _lock = test_lock();
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("mig.db");

    // --- 1. Populate certified Model A (dim 3) with 70 passages (>1 chunk of 64) ---
    let model_a = MockEmbedder::new("model-a", 3, 1);
    mem_core::models::install_embedder(model_a.clone());
    let orig_passage_hash = {
        let mut store = Store::open(&db).unwrap();
        populate(&mut store, 70);
        store.rebuild_index().unwrap();
        assert_eq!(
            store.embedding_space_status(),
            EmbeddingSpaceStatus::Matched { model: "model-a".into(), dim: 3 }
        );
        assert_eq!(embedding_row_count(&store), 70);
        store.embedding_index_hash()
    };

    // --- 2. Same-dim Model B (dim 3): mixed-space detection & write refusal ---
    let model_b = MockEmbedder::new("model-b", 3, 2);
    mem_core::models::install_embedder(model_b.clone());
    {
        let mut store = Store::open(&db).unwrap();
        assert_eq!(
            store.embedding_space_status(),
            EmbeddingSpaceStatus::ModelMismatch {
                stored_model: "model-a".into(),
                stored_dim: 3,
                active_model: "model-b".into(),
                active_dim: 3,
            }
        );

        // Write refusal on passage import.
        let txt = "New note while mismatched.";
        let res = store.import_snapshot(&entry("mismatch-r", "mismatch-a", txt), txt.as_bytes());
        assert!(
            matches!(res, Err(StoreError::EmbeddingSpaceMismatch { stored_dim: 3, active_dim: 3, .. })),
            "expected EmbeddingSpaceMismatch on import, got {res:?}"
        );

        // Write refusal on fact upsert.
        let existing_txt = "Alice visited harbor district 0 with notebook 0.";
        let sup = support_for(&store, "r000", existing_txt);
        let fres = upsert_fact(
            &mut store,
            &FactWriteSpec {
                idempotency_key: "mismatch-fact".into(),
                project: "alpha".into(),
                scope: String::new(),
                subject: "Alice".into(),
                subject_aliases: vec![],
                entity_kind: "person".into(),
                predicate: "likes".into(),
                object_text: "tea".into(),
                object_entity: None,
                object_entity_aliases: vec![],
                slot_cardinality: "multi".into(),
                valid_from: Some("2026-01-01".into()),
                authority: 1,
                extractor_id: "mp7-test".into(),
                tags: vec![],
                fact_semantics: "membership".into(),
                supports: vec![sup],
                support_groups: vec![],
            },
        );
        assert!(
            matches!(fres, Err(StoreError::EmbeddingSpaceMismatch { .. })),
            "expected EmbeddingSpaceMismatch on fact upsert, got {fres:?}"
        );

        // Read paths degrade safely to lexical-only (no crash, zero foreign dot products).
        assert!(
            !test_dense_matrix_is_some(&store),
            "passage dense_matrix must refuse foreign-space vectors under ModelMismatch"
        );
        let projects = vec!["alpha".to_string()];
        let fsearch = search_facts(&store, &projects, "harbor district 5", "2026-02-01", "", true, 10).unwrap();
        assert_eq!(fsearch.status, "ok");
        let prof = build_entity_profiles(&store, &projects, "Alice harbor district", "2026-02-01", "", true, 20).unwrap();
        assert!(!prof.entity_profiles.is_empty());
        assert_eq!(
            model_b.total_query_calls(),
            0,
            "fact search and profile ranking must not embed queries against a foreign-certified space"
        );
        // Passage search uses active-model intent centroids in its own space,
        // while dense_matrix() above guarantees zero foreign-space dot products.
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
        let psearch_pub = search(&store, "harbor district 5", "mp7-test", &RetrievalConfig::default()).unwrap();
        assert_ne!(psearch_pub.status, "error");

        // --- 3. Interrupted migration (after chunk 1 of 64) + rollback ---
        let err = test_migrate_embeddings_interrupt_after(&store, 1);
        assert!(err.is_err(), "interruption hook must return Err");
        assert_eq!(store.embedding_index_hash(), orig_passage_hash, "active Model A vectors untouched on interrupt");
        assert_eq!(kv_meta_get(&store, "embed_model").as_deref(), Some("model-a"));
        assert_eq!(kv_meta_get(&store, "embed_dim").as_deref(), Some("3"));
        assert_eq!(
            store.embedding_space_status(),
            EmbeddingSpaceStatus::MigrationInProgress {
                target_model: "model-b".into(),
                target_dim: 3,
                staged_passages: 64,
                total_passages: 70,
                staged_facts: 0,
                total_facts: 70,
            }
        );

        // Rollback clears staging and restores Matched under Model A.
        assert!(store.rollback_embedding_migration().unwrap());
        mem_core::models::install_embedder(model_a.clone());
        assert_eq!(
            store.embedding_space_status(),
            EmbeddingSpaceStatus::Matched { model: "model-a".into(), dim: 3 }
        );
        assert_eq!(store.embedding_index_hash(), orig_passage_hash);
    }

    // --- 4. Interrupted migration + reopen + resume (reuses chunk 1!) ---
    let model_b_fresh = MockEmbedder::new("model-b", 3, 2);
    mem_core::models::install_embedder(model_b_fresh.clone());
    {
        let store = Store::open(&db).unwrap();
        assert!(test_migrate_embeddings_interrupt_after(&store, 1).is_err());
        assert_eq!(model_b_fresh.total_embedded(), 64, "only chunk 1 embedded before interrupt");
    }
    let model_b_resume = MockEmbedder::new("model-b", 3, 2);
    mem_core::models::install_embedder(model_b_resume.clone());
    let migrated_b_hash = {
        let store = Store::open(&db).unwrap();
        let report = store.migrate_embeddings().unwrap();
        assert!(report.cutover_completed);
        assert_eq!(report.target_model, "model-b");
        assert_eq!(report.target_dim, 3);
        assert_eq!(report.reused_staged_passages, 64, "staged chunk 1 reused without re-embedding");
        assert_eq!(report.staged_passages, 6, "only remaining 6 passages embedded");
        assert_eq!(report.reused_staged_facts, 0);
        assert_eq!(report.staged_facts, 70);
        assert_eq!(model_b_resume.total_embedded(), 76, "6 remaining passages + 70 facts only");
        assert_eq!(
            store.embedding_space_status(),
            EmbeddingSpaceStatus::Matched { model: "model-b".into(), dim: 3 }
        );
        assert_ne!(store.embedding_index_hash(), orig_passage_hash);
        assert_eq!(kv_meta_get(&store, "embed_model").as_deref(), Some("model-b"));
        assert_eq!(kv_meta_get(&store, "fact_embed_text").as_deref(), Some("fact-semantic-v3|model-b"));
        assert!(kv_meta_get(&store, "embed_migration_status").is_none());
        store.embedding_index_hash()
    };

    // --- 5. Dim increase (3 -> 8) and dim decrease (8 -> 3) ---
    let model_c8 = MockEmbedder::new("model-c8", 8, 3);
    mem_core::models::install_embedder(model_c8.clone());
    {
        let store = Store::open(&db).unwrap();
        let r = store.migrate_embeddings().unwrap();
        assert!(r.cutover_completed);
        assert_eq!(r.target_dim, 8);
        assert_eq!(
            store.embedding_space_status(),
            EmbeddingSpaceStatus::Matched { model: "model-c8".into(), dim: 8 }
        );
        let (p_ok, f_ok) = mem_core::store::embedding_integrity_counts(&store, 8);
        assert_eq!((p_ok, f_ok), (0, 0), "zero malformed passage/fact embeddings after 3->8 cutover");
    }

    // Dim decrease (8 -> 3) back to Model B matches Model B's exact hash.
    let model_b_back = MockEmbedder::new("model-b", 3, 2);
    mem_core::models::install_embedder(model_b_back);
    {
        let store = Store::open(&db).unwrap();
        let r = store.migrate_embeddings().unwrap();
        assert!(r.cutover_completed);
        assert_eq!(r.target_dim, 3);
        assert_eq!(store.embedding_index_hash(), migrated_b_hash, "8->3 back to Model B is bit-identical");
        assert_eq!(
            store.embedding_space_status(),
            EmbeddingSpaceStatus::Matched { model: "model-b".into(), dim: 3 }
        );
    }
}

struct FailingEmbedder {
    id: String,
    dim: usize,
}

impl Embedder for FailingEmbedder {
    fn dim(&self) -> usize {
        self.dim
    }
    fn embed_batch(&self, _texts: &[String]) -> Option<Vec<Vec<f32>>> {
        None
    }
    fn embed_query(&self, _query: &str) -> Option<Vec<f32>> {
        None
    }
    fn identity(&self) -> String {
        self.id.clone()
    }
}

#[test]
fn a2_stale_digest_reembeds_modified_staged_passage_and_fact() {
    let _lock = test_lock();
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("digest.db");

    let model_a = MockEmbedder::new("digest-a", 3, 10);
    mem_core::models::install_embedder(model_a);
    let fact_id = {
        let mut store = Store::open(&db).unwrap();
        populate(&mut store, 70);
        store.rebuild_index().unwrap();
        let fsearch = search_facts(&store, &["alpha".into()], "district 0", "2026-02-01", "", true, 10).unwrap();
        fsearch
            .facts
            .iter()
            .find(|f| f.object == "district 0")
            .unwrap()
            .fact_id
            .clone()
    };

    // Interrupt after chunk 3: chunks 1 & 2 stage all 70 passages (64 + 6), chunk 3 stages 64 facts.
    let model_b1 = MockEmbedder::new("digest-b", 3, 11);
    mem_core::models::install_embedder(model_b1);
    {
        let store = Store::open(&db).unwrap();
        assert!(test_migrate_embeddings_interrupt_after(&store, 3).is_err());
        // Mutate one staged passage's author (redaction) and one staged fact's tags.
        test_set_revision_author(&store, "r000", "redacted-author");
        test_set_fact_tags(&store, &fact_id, "mutated-tag");
    }

    // Resume: 69 passages + 63 facts reused; modified passage r000#p1 + modified fact + 6 unstaged facts re-embedded.
    let model_b2 = MockEmbedder::new("digest-b", 3, 11);
    mem_core::models::install_embedder(model_b2.clone());
    {
        let store = Store::open(&db).unwrap();
        let report = store.migrate_embeddings().unwrap();
        assert!(report.cutover_completed);
        assert_eq!(report.reused_staged_passages, 69, "unmodified 69 staged passages reused");
        assert_eq!(report.staged_passages, 1, "author-redacted staged passage must be re-embedded");
        assert_eq!(report.reused_staged_facts, 63, "unmodified 63 staged facts reused");
        assert_eq!(report.staged_facts, 7, "tag-mutated staged fact + 6 remaining facts embedded");
        assert_eq!(model_b2.total_embedded(), 8);
    }
}

#[test]
fn a5_and_a7_status_variants_partial_watermarks_and_rebuild_rollback() {
    let _lock = test_lock();
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("status.db");

    // Empty
    let model_a = MockEmbedder::new("st-a", 3, 21);
    mem_core::models::install_embedder(model_a);
    let orig_hash = {
        let mut store = Store::open(&db).unwrap();
        assert_eq!(store.embedding_space_status(), EmbeddingSpaceStatus::Empty);

        populate(&mut store, 3);
        store.rebuild_index().unwrap();
        let h = store.embedding_index_hash();

        // Single-key embed_dim-only mismatch.
        test_delete_kv_meta(&store, "embed_model");
        test_set_kv_meta(&store, "embed_dim", "8");
        assert!(matches!(
            store.embedding_space_status(),
            EmbeddingSpaceStatus::ModelMismatch { stored_dim: 8, .. }
        ));
        let txt = "dim-only check";
        assert!(matches!(
            store.import_snapshot(&entry("dim-r", "dim-a", txt), txt.as_bytes()),
            Err(StoreError::EmbeddingSpaceMismatch { stored_dim: 8, .. })
        ));

        // Single-key embed_model-only mismatch.
        test_delete_kv_meta(&store, "embed_dim");
        test_set_kv_meta(&store, "embed_model", "foreign-only");
        assert!(matches!(
            store.embedding_space_status(),
            EmbeddingSpaceStatus::ModelMismatch { .. }
        ));

        // Single-key fact_embed_text v3 mismatch.
        test_delete_kv_meta(&store, "embed_model");
        test_set_kv_meta(&store, "fact_embed_text", "fact-semantic-v3|other-model");
        assert!(matches!(
            store.embedding_space_status(),
            EmbeddingSpaceStatus::ModelMismatch { .. }
        ));

        // Legacy fact-semantic-v2|<other> stays tolerated (no false ModelMismatch).
        test_set_kv_meta(&store, "fact_embed_text", "fact-semantic-v2|legacy-model");
        assert!(matches!(
            store.embedding_space_status(),
            EmbeddingSpaceStatus::Unestablished { .. }
        ));

        // Unestablished (rows exist, no watermarks).
        test_delete_kv_meta(&store, "fact_embed_text");
        assert_eq!(
            store.embedding_space_status(),
            EmbeddingSpaceStatus::Unestablished { passage_rows: 3, fact_rows: 3 }
        );

        // MixedWidths (watermarks match active, one blob truncated).
        test_set_kv_meta(&store, "embed_dim", "3");
        test_set_kv_meta(&store, "embed_model", "st-a");
        test_set_kv_meta(&store, "fact_embed_text", "fact-semantic-v3|st-a");
        test_truncate_first_embedding(&store);
        assert_eq!(
            store.embedding_space_status(),
            EmbeddingSpaceStatus::MixedWidths {
                active_dim: 3,
                mismatched_passages: 1,
                mismatched_facts: 0,
            }
        );

        // Restore clean Model A before testing rebuild_index() transition rollback.
        store.rebuild_index().unwrap();
        h
    };

    // Certified transition through rebuild_index() with failing embedder keeps Model A untouched.
    let failing = Arc::new(FailingEmbedder { id: "st-fail".into(), dim: 8 });
    mem_core::models::install_embedder(failing);
    {
        let store = Store::open(&db).unwrap();
        let res = store.rebuild_index();
        assert!(res.is_err(), "failing transition must return Err");
        assert_eq!(store.embedding_index_hash(), orig_hash, "Model A active vectors stay untouched");
        assert_eq!(kv_meta_get(&store, "embed_model").as_deref(), Some("st-a"));
        assert_eq!(kv_meta_get(&store, "embed_dim").as_deref(), Some("3"));

        // Single-key fact_embed_text v3 transition through rebuild_index() also rolls back cleanly.
        test_delete_kv_meta(&store, "embed_model");
        test_delete_kv_meta(&store, "embed_dim");
        test_set_kv_meta(&store, "fact_embed_text", "fact-semantic-v3|other-model");
        let fres = store.rebuild_index();
        assert!(fres.is_err(), "failing fact-v3 transition must return Err");
        assert_eq!(store.embedding_index_hash(), orig_hash, "active vectors untouched on fact-v3 failure");
        assert_eq!(
            kv_meta_get(&store, "fact_embed_text").as_deref(),
            Some("fact-semantic-v3|other-model")
        );
    }
}

struct CalibratedMockQa {
    margin: f32,
    cal: QaCalibration,
    calls: Mutex<usize>,
}

impl QaVerifier for CalibratedMockQa {
    fn verify_pair(&self, _question: &str, _passage: &str) -> Option<QaVerdict> {
        *self.calls.lock().unwrap() += 1;
        Some(QaVerdict {
            margin: self.margin,
            span: "Paris".into(),
            null_score: 0.0,
            best_span_score: self.margin,
        })
    }
    fn identity(&self) -> String {
        "cal-mock-qa".into()
    }
    fn calibration(&self) -> QaCalibration {
        self.cal
    }
}

#[test]
fn a6_and_a7_qa_calibration_wiring_and_env_overrides() {
    let _lock = test_lock();
    mem_core::models::install_embedder(MockEmbedder::new("qa-cal-emb", 3, 31));
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("qa.db")).unwrap();
    let t1 = "Alice lives in Paris near the Seine river museum.";
    let t2 = "Alice lives in Paris beside a sunny botanical garden.";
    store.import_snapshot(&entry("qr1", "qa1", t1), t1.as_bytes()).unwrap();
    store.import_snapshot(&entry("qr2", "qa2", t2), t2.as_bytes()).unwrap();
    store.rebuild_index().unwrap();
    let projects = vec!["alpha".to_string()];

    // Ensure clean env before testing.
    unsafe {
        std::env::remove_var("MEM_SUPPORTED_MARGIN");
        std::env::remove_var("MEM_QA_EARLY_EXIT");
        std::env::remove_var("MEM_QA_EARLY_EXIT_MARGIN");
    }

    // High supported_margin -> uncertain; high early_exit_margin -> verifies both passages.
    let qa_strict = Arc::new(CalibratedMockQa {
        margin: 3.0,
        cal: QaCalibration {
            unanswerable_threshold: 0.0,
            supported_margin: 4.0,
            early_exit_margin: Some(5.0),
        },
        calls: Mutex::new(0),
    });
    mem_core::models::install_qa_verifier(qa_strict.clone());
    let r1 = search_full(&store, "Where does Alice live?", &projects, "2026-02-01", 3, "", &RetrievalConfig::default()).unwrap();
    assert_eq!(r1.confidence, "uncertain", "margin 3.0 < calibrated supported_margin 4.0");
    assert_eq!(*qa_strict.calls.lock().unwrap(), 2, "must not early-exit below early_exit_margin 5.0");

    // Low supported_margin -> supported; early_exit_margin=2.0 -> stops after passage 1.
    let qa_fast = Arc::new(CalibratedMockQa {
        margin: 3.0,
        cal: QaCalibration {
            unanswerable_threshold: 0.0,
            supported_margin: 0.5,
            early_exit_margin: Some(2.0),
        },
        calls: Mutex::new(0),
    });
    mem_core::models::install_qa_verifier(qa_fast.clone());
    let r2 = search_full(&store, "Where does Alice live?", &projects, "2026-02-01", 3, "", &RetrievalConfig::default()).unwrap();
    assert_eq!(r2.confidence, "supported", "margin 3.0 >= calibrated supported_margin 0.5");
    assert_eq!(*qa_fast.calls.lock().unwrap(), 1, "early_exit_margin 2.0 must exit after first confident hit");

    // MEM_SUPPORTED_MARGIN overrides manifest calibration.
    unsafe { std::env::set_var("MEM_SUPPORTED_MARGIN", "5.0"); }
    let r3 = search_full(&store, "Where does Alice live?", &projects, "2026-02-01", 3, "", &RetrievalConfig::default()).unwrap();
    unsafe { std::env::remove_var("MEM_SUPPORTED_MARGIN"); }
    assert_eq!(r3.confidence, "uncertain", "MEM_SUPPORTED_MARGIN must override QaManifest calibration");

    // MEM_QA_EARLY_EXIT=0 disables early exit even when QaManifest sets early_exit_margin.
    *qa_fast.calls.lock().unwrap() = 0;
    unsafe { std::env::set_var("MEM_QA_EARLY_EXIT", "0"); }
    let _ = search_full(&store, "Where does Alice live?", &projects, "2026-02-01", 3, "", &RetrievalConfig::default()).unwrap();
    unsafe { std::env::remove_var("MEM_QA_EARLY_EXIT"); }
    assert_eq!(*qa_fast.calls.lock().unwrap(), 2, "MEM_QA_EARLY_EXIT=0 must disable manifest early exit");
}

#[test]
fn f1_unestablished_provenance_disables_dense_and_reembeds_on_rebuild() {
    let _lock = test_lock();
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("unest.db");

    // Populate with Model A (dim 3), then clear watermarks -> Unestablished.
    let model_a = MockEmbedder::new("unest-a", 3, 41);
    mem_core::models::install_embedder(model_a);
    let model_a_hash = {
        let mut store = Store::open(&db).unwrap();
        populate(&mut store, 4);
        store.rebuild_index().unwrap();
        let h = store.embedding_index_hash();
        mem_core::store::test_clear_embedding_watermarks(&store);
        test_delete_kv_meta(&store, "fact_embed_text");
        h
    };

    // Fresh Model B reference hash on identical content.
    let ref_dir = tempfile::tempdir().unwrap();
    let model_b_ref = MockEmbedder::new("unest-b", 3, 42);
    mem_core::models::install_embedder(model_b_ref);
    let expected_b_hash = {
        let mut ref_store = Store::open(&ref_dir.path().join("ref.db")).unwrap();
        populate(&mut ref_store, 4);
        ref_store.rebuild_index().unwrap();
        ref_store.embedding_index_hash()
    };
    assert_ne!(expected_b_hash, model_a_hash);

    // Open unestablished store under same-dim Model B: dense disabled before
    // rebuild, then rebuild_index() recomputes EVERY row under Model B.
    let model_b = MockEmbedder::new("unest-b", 3, 42);
    mem_core::models::install_embedder(model_b.clone());
    let store = Store::open(&db).unwrap();
    assert!(matches!(
        store.embedding_space_status(),
        EmbeddingSpaceStatus::Unestablished { passage_rows: 4, fact_rows: 4 }
    ));
    assert!(
        !test_dense_matrix_is_some(&store),
        "Unestablished non-empty store must refuse dense scoring before rebuild"
    );
    store.rebuild_index().unwrap();
    assert_eq!(model_b.total_embedded(), 8, "all 4 passages + 4 facts must be re-embedded under Model B");
    assert_eq!(store.embedding_index_hash(), expected_b_hash, "hash matches fresh Model B, not Model A");
    assert_eq!(
        store.embedding_space_status(),
        EmbeddingSpaceStatus::Matched { model: "unest-b".into(), dim: 3 }
    );
}


#[test]
fn f6_deleted_revisions_and_sources_purge_staged_embedding_rows() {
    let _lock = test_lock();
    for use_source_delete in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(if use_source_delete { "source.db" } else { "revision.db" });
        let text = "Alice keeps a staged migration deletion regression note.";
        let model_a = MockEmbedder::new("f6-a", 3, 61);
        mem_core::models::install_embedder(model_a);
        {
            let mut store = Store::open(&db).unwrap();
            import_one_passage(&mut store, "f6-r1", "f6-a1", text);
            assert_eq!(count_table_rows(&db, "embeddings"), 1);
        }

        let model_b = MockEmbedder::new("f6-b", 3, 62);
        mem_core::models::install_embedder(model_b);
        {
            let store = Store::open(&db).unwrap();
            assert!(test_migrate_embeddings_interrupt_after(&store, 1).is_err());
        }
        assert_eq!(count_table_rows(&db, "embedding_migration_passages"), 1, "test must start with a staged row");

        {
            let store = Store::open(&db).unwrap();
            if use_source_delete {
                mem_core::store::delete_source(&store, "f6-a1", "f6 regression").unwrap();
            } else {
                mem_core::store::delete_revision(&store, "f6-r1").unwrap();
            }
        }

        let reopened = Store::open(&db).unwrap();
        assert_eq!(count_table_rows(&db, "passages"), 0);
        assert_eq!(count_table_rows(&db, "embeddings"), 0);
        assert_eq!(
            count_table_rows(&db, "embedding_migration_passages"),
            0,
            "staged pre-delete vectors must be purged atomically (source_delete={use_source_delete})"
        );
        drop(reopened);
    }
}

#[test]
fn f9_empty_store_reconciles_stale_watermarks_and_accepts_active_model() {
    let _lock = test_lock();
    for (model_id, dim, seed) in [("empty-b3", 3usize, 71u8), ("empty-b8", 8usize, 72u8)] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(format!("empty-{dim}.db"));
        let text = "Alice keeps an empty-store watermark regression note.";
        let model_a = MockEmbedder::new("empty-a", 3, 70);
        mem_core::models::install_embedder(model_a);
        {
            let mut store = Store::open(&db).unwrap();
            import_one_passage(&mut store, "empty-r1", "empty-a1", text);
            assert_eq!(
                store.embedding_space_status(),
                EmbeddingSpaceStatus::Matched { model: "empty-a".into(), dim: 3 }
            );
            mem_core::store::delete_revision(&store, "empty-r1").unwrap();
            assert_eq!(count_table_rows(&db, "passages"), 0);
            assert_eq!(count_table_rows(&db, "embeddings"), 0);
        }

        let model_b = MockEmbedder::new(model_id, dim, seed);
        mem_core::models::install_embedder(model_b);
        {
            let mut store = Store::open(&db).unwrap();
            store.rebuild_index().unwrap();
            assert_eq!(
                store.embedding_space_status(),
                EmbeddingSpaceStatus::Empty,
                "empty store must clear stale Model A watermarks under {model_id} dim {dim}"
            );
            let new_text = format!("Alice accepts a fresh memory under {model_id}.");
            store
                .import_snapshot(&entry("empty-r2", "empty-a2", &new_text), new_text.as_bytes())
                .unwrap();
            store.rebuild_index().unwrap();
            assert_eq!(
                store.embedding_space_status(),
                EmbeddingSpaceStatus::Matched { model: model_id.into(), dim },
                "new writes certify the active model after empty-store reconciliation"
            );
            assert_eq!(embedding_row_count(&store), 1);
        }
    }
}

#[test]
fn g2_interrupted_migration_empty_store_reconciles_and_accepts_active_model() {
    let _lock = test_lock();
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("g2-empty.db");
    let text = "Alice keeps an interrupted migration deletion regression note.";
    let model_a = MockEmbedder::new("g2-a", 3, 80);
    mem_core::models::install_embedder(model_a);
    {
        let mut store = Store::open(&db).unwrap();
        import_one_passage(&mut store, "g2-r1", "g2-a1", text);
        assert_eq!(
            store.embedding_space_status(),
            EmbeddingSpaceStatus::Matched { model: "g2-a".into(), dim: 3 }
        );
    }

    let model_b = MockEmbedder::new("g2-b", 3, 81);
    mem_core::models::install_embedder(model_b.clone());
    {
        let store = Store::open(&db).unwrap();
        assert!(test_migrate_embeddings_interrupt_after(&store, 1).is_err());
        assert!(matches!(
            store.embedding_space_status(),
            EmbeddingSpaceStatus::MigrationInProgress { .. }
        ));
        mem_core::store::delete_revision(&store, "g2-r1").unwrap();
    }

    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute(
            "INSERT INTO embedding_migration_passages (target_model, target_dim, passage_id, vector, text_digest) VALUES ('g2-b', 3, 'orphan-passage', ?1, 'orphan')",
            rusqlite::params![vec![0u8; 12]],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO embedding_migration_facts (target_model, target_dim, fact_id, vector, text_digest) VALUES ('g2-b', 3, 'orphan-fact', ?1, 'orphan')",
            rusqlite::params![vec![0u8; 12]],
        )
        .unwrap();
    }
    assert_eq!(count_table_rows(&db, "passages"), 0);
    assert_eq!(count_table_rows(&db, "facts"), 0);
    assert_eq!(count_table_rows(&db, "embeddings"), 0);
    assert_eq!(count_table_rows(&db, "embedding_migration_passages"), 1);
    assert_eq!(count_table_rows(&db, "embedding_migration_facts"), 1);
    assert_eq!(kv_meta_get(&Store::open(&db).unwrap(), "embed_migration_status").as_deref(), Some("in_progress"));

    {
        let mut store = Store::open(&db).unwrap();
        store.rebuild_index().unwrap();
        assert_eq!(
            store.embedding_space_status(),
            EmbeddingSpaceStatus::Empty,
            "empty store must reconcile even when the interrupted migration targeted the active model"
        );
        assert_eq!(count_table_rows(&db, "embedding_migration_passages"), 0);
        assert_eq!(count_table_rows(&db, "embedding_migration_facts"), 0);
        assert!(kv_meta_get(&store, "embed_dim").is_none());
        assert!(kv_meta_get(&store, "embed_model").is_none());
        assert!(kv_meta_get(&store, "fact_embed_text").is_none());
        assert!(kv_meta_get(&store, "embed_migration_target_model").is_none());
        assert!(kv_meta_get(&store, "embed_migration_target_dim").is_none());
        assert!(kv_meta_get(&store, "embed_migration_status").is_none());

        let new_text = "Alice accepts a fresh memory after interrupted empty-store reconciliation.";
        store
            .import_snapshot(&entry("g2-r2", "g2-a2", new_text), new_text.as_bytes())
            .unwrap();
        store.rebuild_index().unwrap();
        assert_eq!(
            store.embedding_space_status(),
            EmbeddingSpaceStatus::Matched { model: "g2-b".into(), dim: 3 },
            "new writes certify Model B after reconciliation"
        );
        assert_eq!(embedding_row_count(&store), 1);
        assert_eq!(model_b.total_embedded(), 2, "one interrupted staged embedding plus the fresh passage");
    }
}


/// F1 upgrade regression: an artifact directory whose tokenizer.json CARRIES
/// baked-in padding/truncation — byte-for-byte unchanged across the software
/// upgrade — MUST invalidate watermarks written by pre-H1 code (which hashed
/// the bundle WITHOUT the tokenizer_stripped_v1 preprocessing tag), and the
/// sanctioned migration path must re-embed BOTH the passage and durable-fact
/// embedding tables into the new certified identity — bit-matching a store
/// born under the new identity.
///
/// Every artifact byte is written ONCE and never mutated: the only thing
/// that changes is the software's identity computation. The pre-H1 legacy
/// hash is replicated byte-exactly in the test (filename-framed SHA-256 over
/// config.json, model-int8.onnx, tokenizer.json — no preprocessing tag), so
/// the assertion `h_current != h_legacy_pre_h1` FAILS if the H1 versioning
/// tag is ever removed from production code. Mock embedders keyed to those
/// hashes stand in for the ONNX inference side (own test process, so
/// overrides never race).
#[test]
fn f1_tokenizer_strip_upgrade_invalidates_and_migrates_both_tables() {
    let _lock = test_lock();
    let dir = tempfile::tempdir().unwrap();

    // --- 1. Synthetic artifact dir, written ONCE and never mutated: baked-in
    // padding/truncation exactly as real-world LEAF-IR-style exports ship ---
    let model_dir = dir.path().join("model");
    std::fs::create_dir_all(&model_dir).unwrap();
    std::fs::write(model_dir.join("config.json"), br#"{"architectures":["BertModel"]}"#).unwrap();
    std::fs::write(model_dir.join("model-int8.onnx"), b"\x3a\x00").unwrap();
    std::fs::write(
        model_dir.join("tokenizer.json"),
        r#"{"padding":{"strategy":{"Fixed":128},"direction":"Right","pad_to_multiple_of":null,"pad_id":0,"pad_type_id":0,"pad_token":"[PAD]"},"truncation":{"direction":"Right","max_length":128,"strategy":"LongestFirst","stride":0},"version":"1.0"}"#,
    )
    .unwrap();

    // --- 2. Replicate the exact pre-H1 legacy bundle hash: filename-framed
    // SHA-256 over [config.json, model-int8.onnx, tokenizer.json], no
    // preprocessing tag. This is what the store was watermarked with before
    // the upgrade, over THESE EXACT BYTES. ---
    let h_legacy_pre_h1 = {
        use sha2::Digest;
        let mut h = sha2::Sha256::new();
        for name in ["config.json", "model-int8.onnx", "tokenizer.json"] {
            h.update(name.as_bytes());
            h.update(std::fs::read(model_dir.join(name)).unwrap());
        }
        format!("{:x}", h.finalize())[..12].to_string()
    };
    let h_old = h_legacy_pre_h1;

    // --- 3. The SAME untouched directory under post-H1 production code ---
    let h_new = mem_core::embed::local_model_hash_for_dir(model_dir.to_str().unwrap());
    assert_ne!(h_new, "error");
    assert_ne!(h_new, "missing");
    assert_ne!(
        h_old, h_new,
        "post-H1 identity must differ from the pre-H1 legacy hash over identical bytes — if this fails, the tokenizer_stripped_v1 versioning tag was removed or neutered"
    );

    // --- 4. Populate a store certified under the PRE-H1 legacy identity ---
    let db = dir.path().join("upgrade.db");
    let mock_old = MockEmbedder::new(&h_old, 3, 1);
    mem_core::models::install_embedder(mock_old.clone());
    {
        let mut store = Store::open(&db).unwrap();
        populate(&mut store, 12);
        store.rebuild_index().unwrap();
        assert_eq!(
            store.embedding_space_status(),
            EmbeddingSpaceStatus::Matched { model: h_old.clone(), dim: 3 }
        );
        assert_eq!(embedding_row_count(&store), 12);
    }

    // --- 5. Reopen under the upgraded SOFTWARE identity (artifact bytes
    // untouched — only the identity computation changed) ---
    // A different seed models the genuinely different vector space the
    // stripped preprocessing produces.
    let mock_new = MockEmbedder::new(&h_new, 3, 2);
    mem_core::models::install_embedder(mock_new.clone());
    {
        let store = Store::open(&db).unwrap();
        assert_eq!(
            store.embedding_space_status(),
            EmbeddingSpaceStatus::ModelMismatch {
                stored_model: h_old.clone(),
                stored_dim: 3,
                active_model: h_new.clone(),
                active_dim: 3,
            }
        );
        assert!(
            !test_dense_matrix_is_some(&store),
            "rebuild/read paths must refuse to certify or serve stale pre-upgrade vectors"
        );

        // --- 6. Sanctioned migration re-embeds BOTH tables ---
        let report = store.migrate_embeddings().unwrap();
        assert!(report.cutover_completed);
        assert_eq!(report.target_model, h_new);
        assert_eq!(report.staged_passages, 12);
        assert_eq!(report.staged_facts, 12);
        assert_eq!(
            store.embedding_space_status(),
            EmbeddingSpaceStatus::Matched { model: h_new.clone(), dim: 3 }
        );
        assert_eq!(kv_meta_get(&store, "embed_model").as_deref(), Some(h_new.as_str()));
        assert!(
            kv_meta_get(&store, "fact_embed_text")
                .unwrap_or_default()
                .contains(&h_new),
            "fact table watermark must carry the upgraded identity"
        );
    }

    // --- 7. Fresh-import parity: a store born under the upgraded identity
    // must be bit-identical in BOTH embedding tables ---
    let db_ref = dir.path().join("reference.db");
    let mock_ref = MockEmbedder::new(&h_new, 3, 2);
    mem_core::models::install_embedder(mock_ref);
    let mut ref_store = Store::open(&db_ref).unwrap();
    populate(&mut ref_store, 12);
    ref_store.rebuild_index().unwrap();
    let ref_hash = ref_store.embedding_index_hash();
    drop(ref_store);

    let migrated_hash = {
        let store = Store::open(&db).unwrap();
        store.embedding_index_hash()
    };
    assert_eq!(
        migrated_hash, ref_hash,
        "migrated passage embedding table must be bit-identical to a fresh import"
    );

    // Per-row parity across both tables, verified through raw SQL so no
    // production accessor can mask a mismatch.
    fn rows(db: &std::path::Path, table: &str, idcol: &str) -> std::collections::BTreeMap<String, Vec<u8>> {
        let conn = rusqlite::Connection::open(db).unwrap();
        let mut stmt = conn.prepare(&format!("SELECT {idcol}, vector FROM {table}")).unwrap();
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))).unwrap();
        rows.map(|r| r.unwrap()).collect()
    }
    let mig_p = rows(&db, "embeddings", "passage_id");
    let ref_p = rows(&db_ref, "embeddings", "passage_id");
    assert_eq!(mig_p.len(), 12);
    assert_eq!(mig_p, ref_p, "every migrated passage vector must equal the fresh-import vector");
    // Durable fact vectors live in facts.embedding (keyed by fact_id).
    fn fact_rows(db: &std::path::Path) -> std::collections::BTreeMap<String, Vec<u8>> {
        let conn = rusqlite::Connection::open(db).unwrap();
        let mut stmt = conn.prepare("SELECT fact_id, embedding FROM facts WHERE embedding IS NOT NULL").unwrap();
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))).unwrap();
        rows.map(|r| r.unwrap()).collect()
    }
    let mig_f = fact_rows(&db);
    let ref_f = fact_rows(&db_ref);
    assert_eq!(mig_f.len(), 12, "fact embedding table fully migrated");
    assert_eq!(mig_f, ref_f, "every migrated fact vector must equal the fresh-import vector");
    // Same passage/fact id sets, exactly.
    assert_eq!(
        mig_p.keys().collect::<Vec<_>>(),
        ref_p.keys().collect::<Vec<_>>(),
        "exact passage_id set parity"
    );
    assert_eq!(
        mig_f.keys().collect::<Vec<_>>(),
        ref_f.keys().collect::<Vec<_>>(),
        "exact fact_id set parity"
    );
}
