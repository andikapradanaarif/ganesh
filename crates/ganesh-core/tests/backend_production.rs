//! Production-path coherence for the backend registry — finding-1 evidence.
//! Own process (integration binary): the env vars and overrides installed
//! here cannot pollute any other test binary. Single comprehensive test so
//! nothing in this process touches a model loader before the env vars bite.

use ganesh_core::citation::sha256_hex;
use ganesh_core::store::{embedding_row_count, kv_meta_get, malformed_embedding_count, Store};
use ganesh_core::types::ManifestEntry;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

struct MockEmbedder;
impl ganesh_core::models::Embedder for MockEmbedder {
    fn dim(&self) -> usize {
        3
    }
    fn embed_batch(&self, texts: &[String]) -> Option<Vec<Vec<f32>>> {
        Some(texts.iter().map(|_| vec![0.5773503, 0.5773503, 0.5773503]).collect())
    }
    fn embed_query(&self, _query: &str) -> Option<Vec<f32>> {
        Some(vec![0.5773503, 0.5773503, 0.5773503])
    }
    fn identity(&self) -> String {
        "mock-remote-v1".to_string()
    }
}

struct MockReranker {
    calls: AtomicUsize,
}
impl ganesh_core::models::Reranker for MockReranker {
    fn score_batch(&self, _query: &str, passages: &[String]) -> Option<Vec<f32>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Some(vec![42.0; passages.len()])
    }
    fn identity(&self) -> String {
        "mock-reranker-v1".to_string()
    }
}

struct MockQaVerifier;
impl ganesh_core::models::QaVerifier for MockQaVerifier {
    fn verify_pair(&self, _question: &str, _passage: &str) -> Option<ganesh_core::qa_verify::QaVerdict> {
        None
    }
    fn identity(&self) -> String {
        "mock-qa-v1".to_string()
    }
}


fn entry(revision: &str, text: &str) -> ManifestEntry {
    ManifestEntry {
        article_id: format!("art-{revision}"),
        title: format!("t-{revision}"),
        pageid: 0,
        revision: revision.to_string(),
        revision_url: String::new(),
        publisher: "test".into(),
        url: String::new(),
        license: String::new(),
        license_url: String::new(),
        permission: String::new(),
        retrieved: String::new(),
        bytes: text.len() as u64,
        sha256: sha256_hex(text.as_bytes()),
        file: String::new(),
        family: String::new(),
        effective_from: None,
        effective_until: None,
        occurred_at: None,
        author: String::new(),
        source_type: "wiki".into(),
        project: "public".to_string(),  // search_debug evaluates the public project
        scope: String::new(),
        authority: 0,
        supersedes: None,
        supersede_mode: String::new(),
        claim_key: String::new(),
        audience: String::new(),
        supports: vec![],
    }
}

#[test]
fn remote_only_deployment_embeds_recalls_reranks_and_watermarks_coherently() {
    // Remote-only deployment shape: NO local weights anywhere. The env vars
    // must be set before anything in this process triggers a model load.
    std::env::set_var("GANESH_EMBEDDER_MODEL_DIR", "/nonexistent/embedder");
    std::env::set_var("GANESH_RERANKER_MODEL_DIR", "/nonexistent/reranker");
    assert!(!ganesh_core::embed::available(), "pre-install: no local weights means unavailable");

    let reranker = Arc::new(MockReranker { calls: AtomicUsize::new(0) });
    ganesh_core::models::install_embedder(Arc::new(MockEmbedder));
    ganesh_core::models::install_reranker(reranker.clone());

    // 1. Availability and identity describe the ACTIVE backend.
    assert!(ganesh_core::embed::available(), "override installed means the production path can embed");
    assert!(ganesh_core::rerank::available(), "override installed means selection can rerank");
    assert_eq!(ganesh_core::embed::model_dim(), 3, "dimension is the active backend's");
    assert_eq!(ganesh_core::embed::model_hash(), "mock-remote-v1", "identity is the active backend's");

    // 2. Import produces override-written embedding rows with no local model.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("t.db");
    let mut store = Store::open(&db).expect("open");
    let text = "zebra xylophone quokka harmonic telescope".to_string();
    let e = entry("r1", &text);
    store.import_snapshot(&e, text.as_bytes()).expect("import");
    assert!(embedding_row_count(&store) > 0, "import must embed through the override with no local model present");

    // 3. Validity bookkeeping accepts override rows at the override width.
    store.rebuild_index().expect("rebuild");
    assert_eq!(kv_meta_get(&store, "embed_dim").as_deref(), Some("3"), "watermark records the active backend width");
    assert_eq!(kv_meta_get(&store, "embed_model").as_deref(), Some("mock-remote-v1"), "watermark records the active backend identity");
    assert_eq!(malformed_embedding_count(&store, 3 * 4), 0, "override rows are well-formed at the override width");

    // 4. Dense recall works through the override: the query shares NO lexical
    //    terms with the document, so any candidate can only be dense-sourced.
    //    Identical mock vectors give every passage maximal cosine similarity.
    let cfg = ganesh_core::search::RetrievalConfig::default();
    let (_resp, debug) = ganesh_core::search::search_debug(&store, "alpha beta gamma", "test", &cfg).expect("search");
    assert!(
        debug.candidates.iter().any(|(pid, _)| pid.starts_with("r1#p")),
        "lexically-disjoint query can only recall via dense override embeddings: {:?}",
        debug.candidates
    );

    // 5. Selection invokes the override reranker with no local model present.
    assert!(
        debug.rerank_scores.iter().any(|(_, s)| (*s - 42.0).abs() < f32::EPSILON),
        "rerank scores must come from the override backend: {:?}",
        debug.rerank_scores
    );
    assert!(reranker.calls.load(Ordering::SeqCst) > 0, "the override reranker itself was invoked");

    // 6. Certification lines report the ACTIVE backend, never the absent local
    //    artifact — a future regression here means bench evidence certifies
    //    models that did not drive retrieval.
    ganesh_core::models::install_qa_verifier(Arc::new(MockQaVerifier));
    let rstatus = ganesh_core::rerank::status_summary();
    assert!(
        rstatus.contains("override backend") && rstatus.contains("mock-reranker-v1"),
        "reranker certification must name the active override: {rstatus}"
    );
    let qstatus = ganesh_core::qa_verify::status_summary();
    assert!(
        qstatus.contains("override backend") && qstatus.contains("mock-qa-v1"),
        "qa-verifier certification must name the active override: {qstatus}"
    );
}
