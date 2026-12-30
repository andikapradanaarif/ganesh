//! Thread-local retrieval timing instrumentation for benchmark profiling.
//!
//! The hooks are observational only: they never change candidate ordering,
//! acceptance, or response construction, and when disabled they reduce to a
//! thread-local boolean check at a small number of phase boundaries. The
//! benchmark profiler uses them to attribute wall time to the neural and
//! storage stages instead of guessing from end-to-end latency.

use std::cell::Cell;
use std::time::Instant;

#[derive(Debug, Default, Clone, Copy, serde::Serialize)]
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
    pub embed_query_ms: f64,
    pub embed_query_calls: u64,
    pub embed_doc_ms: f64,
    pub embed_doc_batches: u64,
    pub embed_doc_texts: u64,
    pub eligibility_ms: f64,
    pub lexical_bm25_ms: f64,
    pub dense_scan_ms: f64,
    pub fusion_ms: f64,
    pub graph_expand_ms: f64,
    pub selection_ms: f64,
    /// End-to-end acceptance decision time. QA verification is a nested part
    /// of acceptance on strict reads and is also reported separately in
    /// `qa_verify_ms`, so the two fields are intentionally not additive.
    pub acceptance_ms: f64,
    /// Total genuine inference pairs across every rerank stage — fast cascade
    /// stage-1 pairs plus precise cross-encoder pairs, whether in the front
    /// window or a late-window micro-batch. Invariant:
    /// `rerank_scored_pairs == rerank_fast_pairs + rerank_precise_pairs`.
    /// Synthetic backfill rows are NEVER inference and stay excluded.
    pub rerank_scored_pairs: u64,
    pub rerank_fast_pairs: u64,
    pub rerank_precise_pairs: u64,
    /// The late-window SUBSET of the genuine inference pairs above — never
    /// added to `rerank_scored_pairs` again, purely observational.
    pub rerank_late_window_pairs: u64,
    pub rerank_backfill_rows: u64,
    pub qa_windows_scored: u64,
}

#[derive(Debug, Clone, Copy)]
pub enum Stage {
    FetchFtsDense,
    RerankBase,
    RerankLateWindow,
    QaVerify,
    FactsEmbed,
    FactsRerank,
    EmbedQuery,
    EmbedDoc,
    Eligibility,
    LexicalBm25,
    DenseScan,
    Fusion,
    GraphExpand,
    Selection,
    Acceptance,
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
    static EMBED_QUERY_MS: Cell<f64> = const { Cell::new(0.0) };
    static EMBED_QUERY_CALLS: Cell<u64> = const { Cell::new(0) };
    static EMBED_DOC_MS: Cell<f64> = const { Cell::new(0.0) };
    static EMBED_DOC_BATCHES: Cell<u64> = const { Cell::new(0) };
    static EMBED_DOC_TEXTS: Cell<u64> = const { Cell::new(0) };
    static ELIGIBILITY_MS: Cell<f64> = const { Cell::new(0.0) };
    static LEXICAL_BM25_MS: Cell<f64> = const { Cell::new(0.0) };
    static DENSE_SCAN_MS: Cell<f64> = const { Cell::new(0.0) };
    static FUSION_MS: Cell<f64> = const { Cell::new(0.0) };
    static GRAPH_EXPAND_MS: Cell<f64> = const { Cell::new(0.0) };
    static SELECTION_MS: Cell<f64> = const { Cell::new(0.0) };
    static ACCEPTANCE_MS: Cell<f64> = const { Cell::new(0.0) };
    static RERANK_SCORED_PAIRS: Cell<u64> = const { Cell::new(0) };
    static RERANK_FAST_PAIRS: Cell<u64> = const { Cell::new(0) };
    static RERANK_PRECISE_PAIRS: Cell<u64> = const { Cell::new(0) };
    static RERANK_LATE_WINDOW_PAIRS: Cell<u64> = const { Cell::new(0) };
    static RERANK_BACKFILL_ROWS: Cell<u64> = const { Cell::new(0) };
    static QA_WINDOWS_SCORED: Cell<u64> = const { Cell::new(0) };
}

pub fn enabled() -> bool {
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
    EMBED_QUERY_MS.with(|c| c.set(0.0));
    EMBED_QUERY_CALLS.with(|c| c.set(0));
    EMBED_DOC_MS.with(|c| c.set(0.0));
    EMBED_DOC_BATCHES.with(|c| c.set(0));
    EMBED_DOC_TEXTS.with(|c| c.set(0));
    ELIGIBILITY_MS.with(|c| c.set(0.0));
    LEXICAL_BM25_MS.with(|c| c.set(0.0));
    DENSE_SCAN_MS.with(|c| c.set(0.0));
    FUSION_MS.with(|c| c.set(0.0));
    GRAPH_EXPAND_MS.with(|c| c.set(0.0));
    SELECTION_MS.with(|c| c.set(0.0));
    ACCEPTANCE_MS.with(|c| c.set(0.0));
    RERANK_SCORED_PAIRS.with(|c| c.set(0));
    RERANK_FAST_PAIRS.with(|c| c.set(0));
    RERANK_PRECISE_PAIRS.with(|c| c.set(0));
    RERANK_LATE_WINDOW_PAIRS.with(|c| c.set(0));
    RERANK_BACKFILL_ROWS.with(|c| c.set(0));
    QA_WINDOWS_SCORED.with(|c| c.set(0));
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
        embed_query_ms: EMBED_QUERY_MS.with(Cell::get),
        embed_query_calls: EMBED_QUERY_CALLS.with(Cell::get),
        embed_doc_ms: EMBED_DOC_MS.with(Cell::get),
        embed_doc_batches: EMBED_DOC_BATCHES.with(Cell::get),
        embed_doc_texts: EMBED_DOC_TEXTS.with(Cell::get),
        eligibility_ms: ELIGIBILITY_MS.with(Cell::get),
        lexical_bm25_ms: LEXICAL_BM25_MS.with(Cell::get),
        dense_scan_ms: DENSE_SCAN_MS.with(Cell::get),
        fusion_ms: FUSION_MS.with(Cell::get),
        graph_expand_ms: GRAPH_EXPAND_MS.with(Cell::get),
        selection_ms: SELECTION_MS.with(Cell::get),
        acceptance_ms: ACCEPTANCE_MS.with(Cell::get),
        rerank_scored_pairs: RERANK_SCORED_PAIRS.with(Cell::get),
        rerank_fast_pairs: RERANK_FAST_PAIRS.with(Cell::get),
        rerank_precise_pairs: RERANK_PRECISE_PAIRS.with(Cell::get),
        rerank_late_window_pairs: RERANK_LATE_WINDOW_PAIRS.with(Cell::get),
        rerank_backfill_rows: RERANK_BACKFILL_ROWS.with(Cell::get),
        qa_windows_scored: QA_WINDOWS_SCORED.with(Cell::get),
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
        Stage::EmbedQuery => EMBED_QUERY_MS.with(|c| c.set(c.get() + elapsed_ms)),
        Stage::EmbedDoc => EMBED_DOC_MS.with(|c| c.set(c.get() + elapsed_ms)),
        Stage::Eligibility => ELIGIBILITY_MS.with(|c| c.set(c.get() + elapsed_ms)),
        Stage::LexicalBm25 => LEXICAL_BM25_MS.with(|c| c.set(c.get() + elapsed_ms)),
        Stage::DenseScan => DENSE_SCAN_MS.with(|c| c.set(c.get() + elapsed_ms)),
        Stage::Fusion => FUSION_MS.with(|c| c.set(c.get() + elapsed_ms)),
        Stage::GraphExpand => GRAPH_EXPAND_MS.with(|c| c.set(c.get() + elapsed_ms)),
        Stage::Selection => SELECTION_MS.with(|c| c.set(c.get() + elapsed_ms)),
        Stage::Acceptance => ACCEPTANCE_MS.with(|c| c.set(c.get() + elapsed_ms)),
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

pub fn record_embed_query_call() {
    if enabled() {
        EMBED_QUERY_CALLS.with(|c| c.set(c.get() + 1));
    }
}

pub fn record_embed_doc_batch(texts: usize) {
    if enabled() && texts > 0 {
        EMBED_DOC_BATCHES.with(|c| c.set(c.get() + 1));
        EMBED_DOC_TEXTS.with(|c| c.set(c.get() + texts as u64));
    }
}

pub fn record_rerank_scored_pairs(pairs: usize) {
    if enabled() {
        RERANK_SCORED_PAIRS.with(|c| c.set(c.get() + pairs as u64));
    }
}

/// Record one execution boundary: fast/precise/late-window inference pairs
/// plus synthetic backfill rows, each in its own counter; the aggregate
/// `rerank_scored_pairs` gains exactly the genuine inference pairs
/// (`fast + precise + late`) so it stays an honest cost measure.
/// Record one genuine rerank inference batch at its execution boundary.
/// The two dimensions are strictly orthogonal with zero double counting:
///
/// - **Model work** — `fast_pairs`/`precise_pairs` count every genuine ONNX
///   pair exactly once, whether it ran in the front window or a late-window
///   micro-batch; `rerank_scored_pairs` accumulates `fast + precise` only,
///   so the invariant `rerank_scored_pairs == rerank_fast_pairs +
///   rerank_precise_pairs` holds at every snapshot.
/// - **Window work** — `late_window_pairs` tracks the SUBSET of those
///   inference pairs spent on late windows. It is never added to scored
///   pairs again.
/// - **Backfill work** — rows that received no inference at all.
pub fn record_rerank_execution(fast_pairs: usize, precise_pairs: usize, late_window_pairs: usize, backfill_rows: usize) {
    if enabled() {
        RERANK_FAST_PAIRS.with(|c| c.set(c.get() + fast_pairs as u64));
        RERANK_PRECISE_PAIRS.with(|c| c.set(c.get() + precise_pairs as u64));
        RERANK_LATE_WINDOW_PAIRS.with(|c| c.set(c.get() + late_window_pairs as u64));
        RERANK_BACKFILL_ROWS.with(|c| c.set(c.get() + backfill_rows as u64));
        RERANK_SCORED_PAIRS.with(|c| c.set(c.get() + (fast_pairs + precise_pairs) as u64));
    }
}

pub fn record_qa_window_scored() {
    if enabled() {
        QA_WINDOWS_SCORED.with(|c| c.set(c.get() + 1));
    }
}

#[cfg(target_os = "linux")]
pub fn peak_rss_kib() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status.lines().find_map(|line| {
        line.strip_prefix("VmHWM:")?.split_whitespace().next()?.parse::<u64>().ok()
    })
}

#[cfg(target_os = "macos")]
pub fn peak_rss_kib() -> Option<u64> {
    #[repr(C)]
    struct Timeval {
        tv_sec: i64,
        tv_usec: i32,
    }

    #[repr(C)]
    struct Rusage {
        ru_utime: Timeval,
        ru_stime: Timeval,
        ru_maxrss: i64,
        _ru_ixrss: i64,
        _ru_idrss: i64,
        _ru_isrss: i64,
        _ru_minflt: i64,
        _ru_majflt: i64,
        _ru_nswap: i64,
        _ru_inblock: i64,
        _ru_oublock: i64,
        _ru_msgsnd: i64,
        _ru_msgrcv: i64,
        _ru_nsignals: i64,
        _ru_nvcsw: i64,
        _ru_nivcsw: i64,
    }

    extern "C" {
        fn getrusage(who: i32, usage: *mut Rusage) -> i32;
    }

    let mut usage = std::mem::MaybeUninit::<Rusage>::uninit();
    if unsafe { getrusage(0, usage.as_mut_ptr()) } != 0 {
        return None;
    }
    let usage = unsafe { usage.assume_init() };
    (usage.ru_maxrss > 0).then_some(usage.ru_maxrss as u64 / 1024)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn peak_rss_kib() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn disabled_profiling_leaves_counters_zero() {
        super::set_enabled(false);
        super::reset();
        super::record_embed_query_call();
        super::record_embed_doc_batch(4);
        super::record_rerank_scored_pairs(9);
        super::record_qa_window_scored();
        let snap = super::snapshot();
        assert_eq!(snap.embed_query_calls, 0);
        assert_eq!(snap.embed_doc_batches, 0);
        assert_eq!(snap.embed_doc_texts, 0);
        assert_eq!(snap.rerank_scored_pairs, 0);
        assert_eq!(snap.qa_windows_scored, 0);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn peak_rss_is_present_and_in_kib_units() {
        let kib = super::peak_rss_kib().expect("unix peak rss");
        assert!((1_024..=100_000_000).contains(&kib), "implausible peak RSS KiB: {kib}");
    }
}
