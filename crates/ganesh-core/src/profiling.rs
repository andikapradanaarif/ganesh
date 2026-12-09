//! Thread-local retrieval timing instrumentation for benchmark profiling.
//!
//! The hooks are observational only: they never change candidate ordering,
//! acceptance, or response construction, and when disabled they reduce to a
//! thread-local boolean check at a small number of phase boundaries. The
//! benchmark profiler uses them to attribute wall time to the neural and
//! storage stages instead of guessing from end-to-end latency.

use std::cell::Cell;
use std::time::Instant;

#[derive(Debug, Default, Clone, Copy)]
pub struct ProfileSnapshot {
    pub fetch_fts_dense_ms: f64,
    pub rerank_base_ms: f64,
    pub rerank_late_window_ms: f64,
    pub rerank_batches: u64,
    pub rerank_candidates: u64,
    pub rerank_long_passages: u64,
    pub rerank_late_windows: u64,
    pub qa_verify_ms: f64,
    pub qa_verifier_calls: u64,
    pub facts_embed_ms: f64,
    pub facts_rerank_ms: f64,
    pub facts_rerank_candidates: u64,
}

#[derive(Debug, Clone, Copy)]
pub enum Stage {
    FetchFtsDense,
    RerankBase,
    RerankLateWindow,
    QaVerify,
    FactsEmbed,
    FactsRerank,
}

thread_local! {
    static ENABLED: Cell<bool> = const { Cell::new(false) };
    static FETCH_FTS_DENSE_MS: Cell<f64> = const { Cell::new(0.0) };
    static RERANK_BASE_MS: Cell<f64> = const { Cell::new(0.0) };
    static RERANK_LATE_WINDOW_MS: Cell<f64> = const { Cell::new(0.0) };
    static RERANK_BATCHES: Cell<u64> = const { Cell::new(0) };
    static RERANK_CANDIDATES: Cell<u64> = const { Cell::new(0) };
    static RERANK_LONG_PASSAGES: Cell<u64> = const { Cell::new(0) };
    static RERANK_LATE_WINDOWS: Cell<u64> = const { Cell::new(0) };
    static QA_VERIFY_MS: Cell<f64> = const { Cell::new(0.0) };
    static QA_VERIFIER_CALLS: Cell<u64> = const { Cell::new(0) };
    static FACTS_EMBED_MS: Cell<f64> = const { Cell::new(0.0) };
    static FACTS_RERANK_MS: Cell<f64> = const { Cell::new(0.0) };
    static FACTS_RERANK_CANDIDATES: Cell<u64> = const { Cell::new(0) };
}

fn enabled() -> bool {
    ENABLED.with(Cell::get)
}

pub fn set_enabled(value: bool) {
    ENABLED.with(|c| c.set(value));
}

pub fn reset() {
    FETCH_FTS_DENSE_MS.with(|c| c.set(0.0));
    RERANK_BASE_MS.with(|c| c.set(0.0));
    RERANK_LATE_WINDOW_MS.with(|c| c.set(0.0));
    RERANK_BATCHES.with(|c| c.set(0));
    RERANK_CANDIDATES.with(|c| c.set(0));
    RERANK_LONG_PASSAGES.with(|c| c.set(0));
    RERANK_LATE_WINDOWS.with(|c| c.set(0));
    QA_VERIFY_MS.with(|c| c.set(0.0));
    QA_VERIFIER_CALLS.with(|c| c.set(0));
    FACTS_EMBED_MS.with(|c| c.set(0.0));
    FACTS_RERANK_MS.with(|c| c.set(0.0));
    FACTS_RERANK_CANDIDATES.with(|c| c.set(0));
}

pub fn snapshot() -> ProfileSnapshot {
    ProfileSnapshot {
        fetch_fts_dense_ms: FETCH_FTS_DENSE_MS.with(Cell::get),
        rerank_base_ms: RERANK_BASE_MS.with(Cell::get),
        rerank_late_window_ms: RERANK_LATE_WINDOW_MS.with(Cell::get),
        rerank_batches: RERANK_BATCHES.with(Cell::get),
        rerank_candidates: RERANK_CANDIDATES.with(Cell::get),
        rerank_long_passages: RERANK_LONG_PASSAGES.with(Cell::get),
        rerank_late_windows: RERANK_LATE_WINDOWS.with(Cell::get),
        qa_verify_ms: QA_VERIFY_MS.with(Cell::get),
        qa_verifier_calls: QA_VERIFIER_CALLS.with(Cell::get),
        facts_embed_ms: FACTS_EMBED_MS.with(Cell::get),
        facts_rerank_ms: FACTS_RERANK_MS.with(Cell::get),
        facts_rerank_candidates: FACTS_RERANK_CANDIDATES.with(Cell::get),
    }
}

fn add(stage: Stage, elapsed_ms: f64) {
    match stage {
        Stage::FetchFtsDense => FETCH_FTS_DENSE_MS.with(|c| c.set(c.get() + elapsed_ms)),
        Stage::RerankBase => RERANK_BASE_MS.with(|c| c.set(c.get() + elapsed_ms)),
        Stage::RerankLateWindow => RERANK_LATE_WINDOW_MS.with(|c| c.set(c.get() + elapsed_ms)),
        Stage::QaVerify => QA_VERIFY_MS.with(|c| c.set(c.get() + elapsed_ms)),
        Stage::FactsEmbed => FACTS_EMBED_MS.with(|c| c.set(c.get() + elapsed_ms)),
        Stage::FactsRerank => FACTS_RERANK_MS.with(|c| c.set(c.get() + elapsed_ms)),
    }
}

pub struct StageTimer {
    stage: Stage,
    start: Instant,
}

impl Drop for StageTimer {
    fn drop(&mut self) {
        add(self.stage, self.start.elapsed().as_secs_f64() * 1000.0);
    }
}

/// Start a timer when profiling is enabled. The Option wrapper keeps hot-path
/// call sites branch-simple; Drop performs the accumulation even when the
/// measured call returns early.
pub fn timer(stage: Stage) -> Option<StageTimer> {
    enabled().then(|| StageTimer { stage, start: Instant::now() })
}

pub fn record_rerank_batch(candidates: usize) {
    if enabled() {
        RERANK_BATCHES.with(|c| c.set(c.get() + 1));
        RERANK_CANDIDATES.with(|c| c.set(c.get() + candidates as u64));
    }
}

pub fn record_rerank_long_passage() {
    if enabled() {
        RERANK_LONG_PASSAGES.with(|c| c.set(c.get() + 1));
    }
}

pub fn record_rerank_late_window() {
    if enabled() {
        RERANK_LATE_WINDOWS.with(|c| c.set(c.get() + 1));
    }
}

pub fn record_qa_verifier_call() {
    if enabled() {
        QA_VERIFIER_CALLS.with(|c| c.set(c.get() + 1));
    }
}

pub fn record_facts_rerank_candidates(candidates: usize) {
    if enabled() {
        FACTS_RERANK_CANDIDATES.with(|c| c.set(c.get() + candidates as u64));
    }
}
