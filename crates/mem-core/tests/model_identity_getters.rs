//! B2/B5 regression — load-time identity getters agree with the status
//! lines under env-override identities. Own process: the model OnceLocks
//! must initialize with MEM_RERANK_PASSAGE_TOKENS=512 and
//! MEM_QA_UNANSWERABLE_THRESHOLD=0.2 in effect, so the env is set before any
//! model touch — irreversible by design, hence the dedicated binary.

fn weights_present() -> bool {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");
    std::path::Path::new(&format!("{root}/reranker-model/model-int8.onnx")).exists()
        && std::path::Path::new(&format!("{root}/qa-verifier-model/model-int8.onnx")).exists()
}

fn configure() -> bool {
    if !weights_present() {
        return false;
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");
        std::env::set_var("MEM_RERANKER_MODEL_DIR", format!("{root}/reranker-model"));
        std::env::set_var("MEM_QA_VERIFIER_MODEL_DIR", format!("{root}/qa-verifier-model"));
        std::env::set_var("MEM_RERANK_PASSAGE_TOKENS", "512");
        std::env::set_var("MEM_QA_UNANSWERABLE_THRESHOLD", "0.2");
    });
    true
}

#[test]
fn reranker_hash_matches_status_and_effective_tokens_override() {
    if !configure() {
        eprintln!("reranker weights absent — skipping");
        return;
    }
    assert!(mem_core::rerank::available(), "certified reranker loads");
    let hash = mem_core::rerank::model_hash();
    let status = mem_core::rerank::status_summary();
    assert!(status.contains(&hash), "status line `{status}` embeds the same identity hash `{hash}`");
    let params = mem_core::rerank::active_manifest_params();
    assert_eq!(
        params.get("effective_passage_tokens").and_then(|v| v.as_u64()),
        Some(512),
        "MEM_RERANK_PASSAGE_TOKENS=512 reflected in active manifest params: {params}"
    );
    // Repeated calls are memoized immutable state — stable identity.
    assert_eq!(mem_core::rerank::model_hash(), hash);
}

#[test]
fn qa_hash_matches_status_under_threshold_override() {
    if !configure() {
        eprintln!("qa verifier weights absent — skipping");
        return;
    }
    assert!(mem_core::qa_verify::available(), "certified QA verifier loads");
    let hash = mem_core::qa_verify::model_hash();
    let status = mem_core::qa_verify::status_summary();
    assert!(status.contains(&hash), "status line `{status}` embeds the same bundle hash `{hash}`");
    let params = mem_core::qa_verify::active_manifest_params();
    assert!(params.get("calibration").is_some(), "manifest params expose calibration block: {params}");
    assert!(params.get("present").is_some(), "manifest presence reported: {params}");
    assert_eq!(mem_core::qa_verify::model_hash(), hash);
}
