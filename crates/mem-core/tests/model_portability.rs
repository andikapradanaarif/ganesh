//! Model-backed integration test for mem_model.json portability: a custom
//! manifest (mean pooling, MRL truncation to 128, asymmetric prefixes,
//! custom calibration) loaded through LocalEmbedder::load_from_dir drives
//! genuinely different geometry, and the full store pipeline — rebuild_index,
//! dense recall, search — works end-to-end on the truncated 128-dim vectors.
//! Skips cleanly when the fixture weights are absent (model-less CI) or when
//! the operator redirects the model dirs (disabled-paths mode).

use mem_core::citation::sha256_hex;
use mem_core::store::Store;
use mem_core::types::ManifestEntry;
use std::sync::Arc;

fn fixture_model_dir() -> Option<String> {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");
    // Honor explicit operator redirection: in disabled-paths mode the env
    // points at /nonexistent and the test must skip, never override it.
    if let Ok(v) = mem_brand::env_var("EMBEDDER_MODEL_DIR") {
        if !v.is_empty() {
            return std::path::Path::new(&v).join("model-int8.onnx").exists().then_some(v);
        }
    }
    let default = format!("{root}/embedder-model");
    std::path::Path::new(&format!("{default}/model-int8.onnx")).exists().then_some(default)
}

fn entry(revision: &str, article: &str, text: &str) -> ManifestEntry {
    ManifestEntry {
        article_id: article.into(), title: article.into(), pageid: 0, revision: revision.into(),
        revision_url: String::new(), publisher: "t".into(), url: String::new(), license: "CC0".into(),
        license_url: String::new(), permission: "t".into(), retrieved: String::new(),
        bytes: text.len() as u64, sha256: sha256_hex(text.as_bytes()), file: String::new(),
        family: String::new(), effective_from: None, effective_until: None,
        occurred_at: Some("2026-01-01".into()), author: "a".into(), source_type: "log".into(),
        project: "alpha".into(), scope: String::new(), authority: 0, supersedes: None,
        supersede_mode: String::new(), claim_key: String::new(), audience: String::new(), supports: vec![],
    }
}

#[test]
fn custom_manifest_drives_portable_geometry_and_end_to_end_dense_search() {
    let Some(model_dir) = fixture_model_dir() else {
        eprintln!("embedder fixture weights unavailable — skipping");
        return;
    };
    // Assemble an isolated model directory: symlink the heavy weights,
    // copy the small inputs, write the custom manifest.
    let dir = tempfile::tempdir().unwrap();
    let custom = dir.path().join("model");
    std::fs::create_dir_all(&custom).unwrap();
    for file in ["model-int8.onnx", "tokenizer.json", "config.json"] {
        let src = format!("{model_dir}/{file}");
        let dst = custom.join(file);
        if std::os::unix::fs::symlink(&src, &dst).is_err() {
            std::fs::copy(&src, &dst).expect("copy model file");
        }
    }
    std::fs::write(
        custom.join("mem_model.json"),
        r#"{
            "pooling": "mean",
            "truncate_dim": 128,
            "query_prefix": "query: ",
            "doc_prefix": "passage: ",
            "calibration": {
                "profile_dense_floor_strict": 0.60,
                "profile_dense_floor_broad": 0.50,
                "intent_margin_scale": 0.08,
                "intent_min_separation": 0.02
            }
        }"#,
    )
    .unwrap();
    let custom_dir = custom.to_str().unwrap().to_string();

    let embedder = mem_core::embed::load_from_dir(&custom_dir).expect("custom-manifest embedder loads");
    assert_eq!(mem_core::models::Embedder::dim(&embedder), 128, "dim reports the post-truncation width");

    // Emitted vectors: 128 wide, L2-normalized (mean pooling + MRL + norm).
    use mem_core::models::Embedder as _;
    let docs = embedder.embed_batch(&["The quick brown fox jumps over the lazy dog.".to_string()]).expect("embed");
    assert_eq!(docs[0].len(), 128, "truncated width");
    let norm: f32 = docs[0].iter().map(|x| x * x).sum::<f32>().sqrt();
    assert!((norm - 1.0).abs() < 1e-4, "L2 normalized after truncation: {norm}");

    // Mean pooling differs from CLS on the same weights.
    let cls_dir = tempfile::tempdir().unwrap();
    let cls_model = cls_dir.path().join("model");
    std::fs::create_dir_all(&cls_model).unwrap();
    for file in ["model-int8.onnx", "tokenizer.json", "config.json"] {
        let src = format!("{model_dir}/{file}");
        let dst = cls_model.join(file);
        if std::os::unix::fs::symlink(&src, &dst).is_err() {
            std::fs::copy(&src, &dst).expect("copy model file");
        }
    }
    std::fs::write(cls_model.join("mem_model.json"), r#"{"pooling":"cls"}"#).unwrap();
    let cls_embedder = mem_core::embed::load_from_dir(cls_model.to_str().unwrap()).expect("cls embedder loads");
    let cls_vec = cls_embedder.embed_batch(&["The quick brown fox jumps over the lazy dog.".to_string()]).expect("cls embed");
    let mean_full = embedder.embed_batch(&["The quick brown fox jumps over the lazy dog.".to_string()]);
    let _ = mean_full;
    // Compare first 128 dims — different pooling must yield different geometry.
    let mean128 = &docs[0];
    let cls128: Vec<f32> = cls_vec[0][..128].to_vec();
    let dot: f32 = mean128.iter().zip(cls128.iter()).map(|(a, b)| a * b).sum();
    assert!(dot < 0.999, "mean and cls pooling genuinely differ (dot {dot})");

    // Asymmetric prefixes: query-side and document-side embeddings of the
    // SAME text differ when prefixes differ.
    let q = embedder.embed_query("The quick brown fox jumps over the lazy dog.").expect("query embed");
    let d = &docs[0];
    let qd_dot: f32 = q.iter().zip(d.iter()).map(|(a, b)| a * b).sum();
    assert!(qd_dot < 0.9999, "asymmetric prefixes separate query/doc spaces (dot {qd_dot})");

    // End-to-end: install as the process backend and drive a real store.
    mem_core::models::install_embedder(Arc::new(embedder));
    let store_dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&store_dir.path().join("port.db")).unwrap();
    let e = entry("r-one", "article-one", "Alice resides in the French capital. Her apartment overlooks the river.");
    store.import_snapshot(&e, "Alice resides in the French capital. Her apartment overlooks the river.".as_bytes()).expect("import");
    let e2 = entry("r-two", "article-two", "The spreadsheet license expired last Tuesday. Renewal paperwork is tedious.");
    store.import_snapshot(&e2, "The spreadsheet license expired last Tuesday. Renewal paperwork is tedious.".as_bytes()).expect("import");
    store.rebuild_index().expect("rebuild_index works on 128-dim vectors");

    // Every stored embedding row is exactly 128 floats wide.
    let vectors = mem_core::store::test_embedding_vectors(&store);
    assert!(!vectors.is_empty(), "embeddings were written");
    assert!(
        vectors.values().all(|v| v.len() == 128),
        "every row is 128 f32 values: {:?}",
        vectors.values().map(|v| v.len()).collect::<Vec<_>>()
    );

    // Dense-inclusive search completes end-to-end on the truncated vectors.
    let resp = mem_core::search::search_full(
        &store,
        "Where does Alice live?",
        &["alpha".to_string(), "public".to_string()],
        "2026-06-01",
        3,
        "",
        &mem_core::search::RetrievalConfig::default(),
    );
    assert!(resp.is_ok(), "end-to-end search on 128-dim embeddings succeeds");
}
