//! Wide parallel-rerank profiling aggregation: worker threads inside
//! `std::thread::scope` must NOT carry the profiling burden — every counter
//! and timer is recorded at the calling-thread boundary in
//! `merge_late_window_scores_cap`. Model-less CI skips cleanly; the certified
//! gate (MEM_REQUIRE_*=1 with real weights) exercises the assertions.

fn real_models_available() -> bool {
    if mem_brand::env_var("RERANKER_MODEL_DIR").is_err() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");
        std::env::set_var("MEM_RERANKER_MODEL_DIR", format!("{root}/reranker-model"));
        std::env::set_var("MEM_QA_VERIFIER_MODEL_DIR", format!("{root}/qa-verifier-model"));
    }
    mem_core::rerank::available()
}

#[test]
fn wide_parallel_rerank_aggregates_pairs_on_the_calling_thread() {
    if !real_models_available() {
        eprintln!("reranker weights absent — skipping parallel profiling test");
        return;
    }
    mem_core::profiling::set_enabled(true);
    mem_core::profiling::reset();
    // > 8 passages triggers the parallel wide path when the workers exist.
    let passages: Vec<String> = (0..12)
        .map(|i| format!("Passage number {i} about zephyr alloys and their measured hardness properties in various states."))
        .collect();
    let scores = mem_core::rerank::score_batch_wide("What is the hardness of the zephyr alloy?", &passages).expect("wide scoring with real model");
    assert_eq!(scores.len(), passages.len());
    let snap = mem_core::profiling::snapshot();
    assert!(
        snap.rerank_scored_pairs >= passages.len() as u64,
        "every scored (query, passage) pair lands on the CALLING thread even when workers execute the ONNX runs: {}",
        snap.rerank_scored_pairs
    );
    assert!(snap.rerank_base_ms > 0.0, "base timing recorded on the calling thread");
    assert!(snap.rerank_batches >= 1);
    mem_core::profiling::set_enabled(false);
}

#[test]
fn qa_verifier_windows_are_counted_when_enabled() {
    if mem_brand::env_var("QA_VERIFIER_MODEL_DIR").is_err() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");
        std::env::set_var("MEM_QA_VERIFIER_MODEL_DIR", format!("{root}/qa-verifier-model"));
    }
    if !mem_core::qa_verify::available() {
        eprintln!("qa verifier weights absent — skipping window counting test");
        return;
    }
    mem_core::profiling::set_enabled(true);
    mem_core::profiling::reset();
    let verdict = mem_core::qa_verify::verify_pair("Where does Alice live?", "Alice lives in Paris, the French capital.");
    assert!(verdict.is_some(), "real QA verifier returns a verdict");
    let snap = mem_core::profiling::snapshot();
    assert!(snap.qa_windows_scored >= 1, "at least one ONNX sliding-window forward pass counted: {}", snap.qa_windows_scored);
    // Disabled mode must not count: reset then re-run with profiling off.
    mem_core::profiling::set_enabled(false);
    mem_core::profiling::reset();
    let _ = mem_core::qa_verify::verify_pair("Where does Alice live?", "Alice lives in Paris, the French capital.");
    assert_eq!(mem_core::profiling::snapshot().qa_windows_scored, 0, "disabled profiling counts nothing");
}
