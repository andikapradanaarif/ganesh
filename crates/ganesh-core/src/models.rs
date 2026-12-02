//! Neural model trait seams — the plugging point for M3 Phase 2
//! cascade/parallel sessions and M4 SaaS remote GPU workers.
//!
//! The local INT8 ONNX backends implement these traits; every existing
//! module-level function keeps working unchanged as a thin dispatcher over
//! the lazily-initialized local instance, so no caller changes. Alternative
//! backends (remote workers, cascades) implement the same traits without
//! forking ganesh-core.

/// Dense bi-encoder: batch embedding plus query embedding with the model's
/// hidden width. `None` means the backend is unavailable — callers treat it
/// as the dense-recall-disabled state exactly as today.
pub trait Embedder: Send + Sync {
    /// Hidden width of the model output (0 when unknown/unavailable).
    fn dim(&self) -> usize;
    /// One L2-normalized vector per input text, or None when unavailable.
    fn embed_batch(&self, texts: &[String]) -> Option<Vec<Vec<f32>>>;
    /// Query embedding under the backend's asymmetric-retrieval convention.
    fn embed_query(&self, query: &str) -> Option<Vec<f32>>;
}

/// Cross-encoder reranker: one relevance score per (query, passage) pair.
pub trait Reranker: Send + Sync {
    /// Batch scoring, or None when the backend is unavailable.
    fn score_batch(&self, query: &str, passages: &[String]) -> Option<Vec<f32>>;
}

/// Extractive QA verifier: span-and-margin verdict for a question/passage
/// pair, or None when the backend is unavailable.
pub trait QaVerifier: Send + Sync {
    fn verify_pair(&self, question: &str, passage: &str) -> Option<crate::qa_verify::QaVerdict>;
}
