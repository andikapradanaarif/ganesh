//! Neural model trait seams — the plugging point for M3 Phase 2
//! cascade/parallel sessions and M4 SaaS remote GPU workers.
//!
//! The local INT8 ONNX backends implement these traits; every existing
//! module-level function keeps working unchanged as a thin dispatcher over
//! the lazily-initialized local instance, so no caller changes. Alternative
//! backends (remote workers, cascades) implement the same traits without
//! forking mem-core, then install them through the registry below — every
//! production inference call consults the registry, so an installed backend
//! genuinely drives retrieval without touching core.
//!
//! Deliberate seam shape, documented for the M4 design: the synchronous
//! `Option`-returning contract treats backend failure as graceful degradation
//! (None = unavailable, exactly like a missing local model — retrieval falls
//! back to lexical recall rather than failing the request). A remote backend
//! owns its latency budget, batching, authentication and transient-retry
//! policy inside its implementation. Backend identity/dimension consistency
//! with the store watermark (`embed_dim`/`embed_model`) is a deployment
//! concern the M4 design must address explicitly. Status/certification
//! functions describe the ACTIVE backend: with an override installed they
//! report the override's identity, never the local artifact.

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
    /// Stable backend identity for watermarking and certification. The store
    /// keys embedding validity on (width, identity): dimension alone cannot
    /// detect a same-dimension backend swap into a different vector space.
    /// The local model hashes its input-affecting bundle (config, weights,
    /// tokenizer); a remote backend must supply an identity that changes
    /// whenever its vector space changes (model version, endpoint build).
    fn identity(&self) -> String;
    /// Retrieval calibration constants of this backend. Local backends carry
    /// their manifest's calibration; foreign backends default to the frozen
    /// bge-small constants (the only calibration a foreign vector space can
    /// be held to without its own probe pass).
    fn calibration(&self) -> crate::model_manifest::EmbedderCalibration {
        crate::model_manifest::EmbedderCalibration::default()
    }
}

/// Execution metadata of one rerank scoring call — observational only, never
/// feeds back into scoring. `fast_pairs` counts cheap first-stage cascade
/// inference, `precise_pairs` counts genuine cross-encoder forward passes,
/// `backfill_rows` counts rows whose returned score is a synthetic floor
/// value rather than model output, and `wide_precise_window` certifies the
/// precise window only when the wide cascade genuinely floored rows. The sum
/// `fast_pairs + precise_pairs` is the honest inference cost of the call.
#[derive(Debug, Clone, Default)]
pub struct RerankExecution {
    pub scores: Vec<f32>,
    pub fast_pairs: usize,
    pub precise_pairs: usize,
    pub backfill_rows: usize,
    pub wide_precise_window: Option<usize>,
}

/// Cross-encoder reranker: one relevance score per (query, passage) pair.
pub trait Reranker: Send + Sync {
    /// Batch scoring, or None when the backend is unavailable.
    fn score_batch(&self, query: &str, passages: &[String]) -> Option<Vec<f32>>;
    /// Traced batch scoring with execution metadata. The default
    /// implementation treats every row as precisely scored — exactly what a
    /// plain exact backend does — so existing mock and remote backends need
    /// no changes; cascade backends override this to report their real
    /// stage split.
    fn score_batch_traced(&self, query: &str, passages: &[String]) -> Option<RerankExecution> {
        let scores = self.score_batch(query, passages)?;
        let n = scores.len();
        Some(RerankExecution { scores, fast_pairs: 0, precise_pairs: n, backfill_rows: 0, wide_precise_window: None })
    }
    /// Stable backend identity for report certification — the status line must
    /// never certify a local artifact while inference routes elsewhere.
    fn identity(&self) -> String;
}

/// Extractive QA verifier: span-and-margin verdict for a question/passage
/// pair, or None when the backend is unavailable.
pub trait QaVerifier: Send + Sync {
    fn verify_pair(&self, question: &str, passage: &str) -> Option<crate::qa_verify::QaVerdict>;
    /// Stable backend identity for report certification.
    fn identity(&self) -> String;
    /// Calibration constants of this backend (frozen SQuAD 2.0 defaults for
    /// foreign/override backends without a manifest).
    fn calibration(&self) -> crate::model_manifest::QaCalibration {
        crate::model_manifest::QaCalibration::default()
    }
}

use std::sync::{Arc, RwLock};

// Process-wide backend registry — the actual plugging point. Alternative
// backends (remote GPU workers, cascades) are installed once at process
// startup; every production inference call in the retrieval pipeline
// consults the override first and falls back to the lazily-initialized local
// INT8 model when none is installed. Poison-tolerant access: a panic in an
// installer thread must never take retrieval down.
static EMBEDDER_OVERRIDE: RwLock<Option<Arc<dyn Embedder>>> = RwLock::new(None);
static RERANKER_OVERRIDE: RwLock<Option<Arc<dyn Reranker>>> = RwLock::new(None);
static VERIFIER_OVERRIDE: RwLock<Option<Arc<dyn QaVerifier>>> = RwLock::new(None);

fn read_lock<T: ?Sized>(lock: &RwLock<Option<Arc<T>>>) -> Option<Arc<T>> {
    lock.read().unwrap_or_else(|e| e.into_inner()).clone()
}

fn write_lock<T: ?Sized>(lock: &RwLock<Option<Arc<T>>>, backend: Arc<T>) {
    *lock.write().unwrap_or_else(|e| e.into_inner()) = Some(backend);
}

/// Install the process-wide embedder backend. After installation every
/// production path — dense query embedding in search, batch embedding at
/// import/rebuild — routes through this backend instead of the local model.
pub fn install_embedder(backend: Arc<dyn Embedder>) {
    write_lock(&EMBEDDER_OVERRIDE, backend);
}

/// Install the process-wide reranker backend (selection-stage scoring).
pub fn install_reranker(backend: Arc<dyn Reranker>) {
    write_lock(&RERANKER_OVERRIDE, backend);
}

/// Install the process-wide QA verifier backend (acceptance verification).
pub fn install_qa_verifier(backend: Arc<dyn QaVerifier>) {
    write_lock(&VERIFIER_OVERRIDE, backend);
}

pub fn embedder_override() -> Option<Arc<dyn Embedder>> {
    read_lock(&EMBEDDER_OVERRIDE)
}

pub fn reranker_override() -> Option<Arc<dyn Reranker>> {
    read_lock(&RERANKER_OVERRIDE)
}

pub fn verifier_override() -> Option<Arc<dyn QaVerifier>> {
    read_lock(&VERIFIER_OVERRIDE)
}
