//! Q5 — zero post-load disk drift: once the embedder and reranker are
//! loaded, moving or deleting the on-disk manifest/weights must not change
//! the certified identity or status lines by a single byte. Own process:
//! MEM_*_MODEL_DIR must point at the temp copies before the OnceLocks
//! initialize — irreversible by design, hence the dedicated binary.

fn copy_dir(src: &str, dst: &std::path::Path, files: &[&str]) {
    for file in files {
        std::fs::copy(format!("{src}/{file}"), dst.join(file)).unwrap();
    }
}

#[test]
fn post_load_file_removal_does_not_drift_identity_or_status() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");
    if !std::path::Path::new(&format!("{root}/embedder-model/model-int8.onnx")).exists()
        || !std::path::Path::new(&format!("{root}/reranker-model/model-int8.onnx")).exists()
        || !std::path::Path::new(&format!("{root}/qa-verifier-model/model-int8.onnx")).exists()
    {
        eprintln!("fixture weights unavailable — skipping");
        return;
    }
    let edir = tempfile::tempdir().unwrap();
    let rdir = tempfile::tempdir().unwrap();
    let qdir = tempfile::tempdir().unwrap();
    copy_dir(&format!("{root}/embedder-model"), edir.path(), &["model-int8.onnx", "tokenizer.json", "config.json"]);
    copy_dir(&format!("{root}/reranker-model"), rdir.path(), &["model-int8.onnx", "tokenizer.json", "config.json"]);
    copy_dir(&format!("{root}/qa-verifier-model"), qdir.path(), &["model-int8.onnx", "tokenizer.json", "config.json"]);
    // Custom weights filenames + manifests: the manifest-present status
    // variant is the one carrying certification detail.
    std::fs::rename(edir.path().join("model-int8.onnx"), edir.path().join("enc-v1.onnx")).unwrap();
    std::fs::rename(rdir.path().join("model-int8.onnx"), rdir.path().join("xenc-v1.onnx")).unwrap();
    std::fs::rename(qdir.path().join("model-int8.onnx"), qdir.path().join("qa-v1.onnx")).unwrap();
    std::fs::write(edir.path().join("mem_model.json"), r#"{"weights_file":"enc-v1.onnx"}"#).unwrap();
    std::fs::write(rdir.path().join("mem_model.json"), r#"{"weights_file":"xenc-v1.onnx"}"#).unwrap();
    std::fs::write(qdir.path().join("mem_model.json"), r#"{"weights_file":"qa-v1.onnx"}"#).unwrap();
    // Safety: single-test binary; nothing else mutates the environment.
    unsafe {
        std::env::set_var("MEM_EMBEDDER_MODEL_DIR", edir.path().to_str().unwrap());
        std::env::set_var("MEM_RERANKER_MODEL_DIR", rdir.path().to_str().unwrap());
        std::env::set_var("MEM_QA_VERIFIER_MODEL_DIR", qdir.path().to_str().unwrap());
    }
    assert!(
        mem_core::embed::available() && mem_core::rerank::available() && mem_core::qa_verify::available(),
        "all three models load from the temp copies"
    );
    let embed_status_before = mem_core::embed::status_summary();
    let rerank_status_before = mem_core::rerank::status_summary();
    let qa_status_before = mem_core::qa_verify::status_summary();
    let embed_hash_before = mem_core::embed::model_hash();
    let params_before = serde_json::to_string(&mem_core::embed::active_manifest_params()).unwrap();
    assert!(embed_status_before.contains("enc-v1.onnx"), "custom weights certified: {embed_status_before}");
    assert!(rerank_status_before.contains("xenc-v1.onnx"), "custom weights certified: {rerank_status_before}");
    assert!(qa_status_before.contains("qa-v1.onnx"), "custom weights certified: {qa_status_before}");

    // Delete the manifest AND the weights from disk — the loaded instances
    // must certify byte-identically regardless.
    std::fs::remove_file(edir.path().join("mem_model.json")).unwrap();
    std::fs::remove_file(edir.path().join("enc-v1.onnx")).unwrap();
    std::fs::remove_file(rdir.path().join("mem_model.json")).unwrap();
    std::fs::remove_file(rdir.path().join("xenc-v1.onnx")).unwrap();
    std::fs::remove_file(qdir.path().join("mem_model.json")).unwrap();
    std::fs::remove_file(qdir.path().join("qa-v1.onnx")).unwrap();

    assert_eq!(mem_core::embed::status_summary(), embed_status_before, "embedder status byte-identical after file removal");
    assert_eq!(mem_core::rerank::status_summary(), rerank_status_before, "reranker status byte-identical after file removal");
    assert_eq!(mem_core::qa_verify::status_summary(), qa_status_before, "qa-verifier status byte-identical after file removal");
    assert_eq!(mem_core::embed::model_hash(), embed_hash_before, "identity byte-identical after file removal");
    assert_eq!(
        serde_json::to_string(&mem_core::embed::active_manifest_params()).unwrap(),
        params_before,
        "manifest params byte-identical after file removal"
    );
}
