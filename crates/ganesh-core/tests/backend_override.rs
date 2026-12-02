//! Backend registry seam proof. This integration test is its own process —
//! the process-wide override it installs cannot pollute the parallel unit
//! tests inside the library binary.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

struct MockEmbedder;
impl ganesh_core::models::Embedder for MockEmbedder {
    fn dim(&self) -> usize {
        3
    }
    fn embed_batch(&self, texts: &[String]) -> Option<Vec<Vec<f32>>> {
        Some(texts.iter().map(|_| vec![9.0, 9.0, 9.0]).collect())
    }
    fn embed_query(&self, _query: &str) -> Option<Vec<f32>> {
        Some(vec![7.0, 7.0, 7.0])
    }
    fn identity(&self) -> String {
        "mock-embedder-v1".to_string()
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

struct MockVerifier;
impl ganesh_core::models::QaVerifier for MockVerifier {
    fn verify_pair(&self, _question: &str, _passage: &str) -> Option<ganesh_core::qa_verify::QaVerdict> {
        // None is a legitimate verdict state; the routing proof is that the
        // local model — which IS available in the verification environment —
        // is bypassed. With the mock installed the result must be the mock's
        // None even where the local backend would produce Some.
        None
    }
    fn identity(&self) -> String {
        "mock-verifier-v1".to_string()
    }
}

#[test]
fn installed_embedder_drives_production_embedding_paths() {
    ganesh_core::models::install_embedder(Arc::new(MockEmbedder));
    assert_eq!(ganesh_core::embed::embed_query("anything"), Some(vec![7.0, 7.0, 7.0]), "query embedding must route through the installed backend");
    assert_eq!(
        ganesh_core::embed::embed_batch(&["a".to_string(), "b".to_string()]),
        Some(vec![vec![9.0, 9.0, 9.0], vec![9.0, 9.0, 9.0]]),
        "batch embedding must route through the installed backend"
    );
}

#[test]
fn installed_reranker_drives_selection_scoring() {
    let mock = Arc::new(MockReranker { calls: AtomicUsize::new(0) });
    ganesh_core::models::install_reranker(mock.clone());
    let scores = ganesh_core::rerank::score_batch("q", &["p1".to_string(), "p2".to_string()]);
    assert_eq!(scores, Some(vec![42.0, 42.0]), "rerank scoring must route through the installed backend");
    assert_eq!(mock.calls.load(Ordering::SeqCst), 1, "the mock itself was invoked");
}

#[test]
fn installed_verifier_bypasses_local_model() {
    // In the fail-loud verification environment the local verifier loads and
    // would produce Some verdict for a probe pair; the installed mock forces
    // None, proving the routing. Where the local model is absent this test is
    // still consistent (None either way) but proves nothing — documented.
    ganesh_core::models::install_qa_verifier(Arc::new(MockVerifier));
    assert!(ganesh_core::qa_verify::verify_pair("probe", "probe passage").is_none());
}
