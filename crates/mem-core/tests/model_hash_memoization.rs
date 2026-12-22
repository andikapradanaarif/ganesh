//! Q4 — after a rejected manifest fails the embedder load, `model_hash()`
//! must never re-hash 34 MB of weights from disk per call. Own process: the
//! process-wide model OnceLock must initialize to the REJECTED state, so
//! MEM_EMBEDDER_MODEL_DIR points at a broken-manifest directory before any
//! embedding touch — irreversible by design, hence the dedicated binary.

#[test]
fn rejected_model_hash_is_memoized_without_disk_reads() {
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // Build a model dir with real files but a degenerate manifest that the
    // loader refuses: the OnceLock then memoizes None for the process.
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/embedder-model");
    if !std::path::Path::new(&format!("{root}/model-int8.onnx")).exists() {
        eprintln!("embedder fixture unavailable — skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    for file in ["model-int8.onnx", "tokenizer.json", "config.json"] {
        std::fs::copy(format!("{root}/{file}"), dir.path().join(file)).unwrap();
    }
    std::fs::write(dir.path().join("mem_model.json"), r#"{"truncate_dim":1}"#).unwrap();
    // Safety: single-test binary, serialized on the lock.
    unsafe {
        std::env::set_var("MEM_EMBEDDER_MODEL_DIR", dir.path().to_str().unwrap());
    }
    assert!(!mem_core::embed::available(), "degenerate manifest rejects the load");
    // 50 consecutive calls: memoized unavailable token, zero disk hashing.
    let start = std::time::Instant::now();
    for _ in 0..50 {
        let h = mem_core::embed::model_hash();
        assert_eq!(h, "unavailable");
    }
    let elapsed = start.elapsed();
    assert!(elapsed.as_millis() < 20, "50 memoized calls took {elapsed:?} — repeated disk hashing regression");
}
