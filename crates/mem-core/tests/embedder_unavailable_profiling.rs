//! B5 regression — an unavailable embedder performs zero inference work and
//! must therefore report zero calls/batches/texts even when profiling is
//! enabled. Own process: MEM_EMBEDDER_MODEL_DIR points at a nonexistent
//! directory before any embedding touch, so the OnceLock memoizes the
//! unavailable state — irreversible by design, hence the dedicated binary.

#[test]
fn unavailable_embedder_reports_zero_counters() {
    std::env::set_var("MEM_EMBEDDER_MODEL_DIR", "/nonexistent-mem-embedder-dir-for-profiling-test");
    assert!(!mem_core::embed::available(), "nonexistent dir degrades to unavailable");
    mem_core::profiling::set_enabled(true);
    mem_core::profiling::reset();
    assert!(mem_core::embed::embed_query("any query at all").is_none());
    assert!(mem_core::embed::embed_query_batch(&["q1".to_string(), "q2".to_string()]).is_none());
    assert!(mem_core::embed::embed_batch(&["doc".to_string()]).is_none());
    let snap = mem_core::profiling::snapshot();
    assert_eq!(snap.embed_query_calls, 0, "no backend — zero query calls must be counted");
    assert_eq!(snap.embed_doc_batches, 0, "no backend — zero doc batches must be counted");
    assert_eq!(snap.embed_doc_texts, 0, "no backend — zero doc texts must be counted");
    assert_eq!(snap.embed_query_ms, 0.0);
    assert_eq!(snap.embed_doc_ms, 0.0);
    mem_core::profiling::set_enabled(false);
}

#[test]
fn empty_inputs_never_count_even_with_profiling_enabled() {
    std::env::set_var("MEM_EMBEDDER_MODEL_DIR", "/nonexistent-mem-embedder-dir-for-profiling-test");
    mem_core::profiling::set_enabled(true);
    mem_core::profiling::reset();
    let empty: Vec<String> = Vec::new();
    let _ = mem_core::embed::embed_batch(&empty);
    let _ = mem_core::embed::embed_query_batch(&empty);
    let snap = mem_core::profiling::snapshot();
    assert_eq!(snap.embed_doc_batches, 0, "empty input is zero work");
    assert_eq!(snap.embed_doc_texts, 0);
    assert_eq!(snap.embed_query_calls, 0);
    mem_core::profiling::set_enabled(false);
}
