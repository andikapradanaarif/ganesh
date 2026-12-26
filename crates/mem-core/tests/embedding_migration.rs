//! MP7 safe embedding migration, interrupted resume, atomic cutover,
//! rollback, and mixed-space protection tests using deterministic mock
//! embedders of widths 3 and 8 (own process so global embedder overrides
//! never race with real-model test binaries).

use mem_core::citation::sha256_hex;
use mem_core::facts::{profile::build_entity_profiles, query::search_facts, upsert_fact, FactSupportInput, FactWriteSpec};
use mem_core::models::Embedder;
use mem_core::store::{
    embedding_row_count, kv_meta_get, test_dense_matrix_is_some,
    test_migrate_embeddings_interrupt_after, EmbeddingSpaceStatus, Store, StoreError,
};
use mem_core::types::ManifestEntry;
use std::sync::{Arc, Mutex};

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
