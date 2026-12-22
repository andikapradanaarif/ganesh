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
    let calibration = mem_core::models::Embedder::calibration(&embedder);
    mem_core::models::install_embedder(Arc::new(embedder));
    // P4: the active calibration now delegates through the installed override
    // backend — the custom manifest's exact values, not the frozen defaults.
    let active = mem_core::embed::active_calibration();
    assert_eq!(active.profile_dense_floor_strict, 0.60, "override calibration strict floor");
    assert_eq!(active.profile_dense_floor_broad, 0.50, "override calibration broad floor");
    assert_eq!(active.intent_margin_scale, 0.08, "override calibration margin scale");
    assert_eq!(active.intent_min_separation, 0.02, "override calibration min separation");
    assert_eq!(calibration.profile_dense_floor_strict, 0.60, "instance calibration agrees");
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


fn fixture_reranker_dir() -> Option<String> {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");
    if let Ok(v) = mem_brand::env_var("RERANKER_MODEL_DIR") {
        if !v.is_empty() {
            return std::path::Path::new(&v).join("model-int8.onnx").exists().then_some(v);
        }
    }
    let default = format!("{root}/reranker-model");
    std::path::Path::new(&format!("{default}/model-int8.onnx")).exists().then_some(default)
}

fn assemble_model_copy(model_dir: &str, files: &[&str]) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("model");
    std::fs::create_dir_all(&target).unwrap();
    for file in files {
        let src = format!("{model_dir}/{file}");
        let dst = target.join(file);
        if std::os::unix::fs::symlink(&src, &dst).is_err() {
            std::fs::copy(&src, &dst).expect("copy model file");
        }
    }
    (dir, target)
}

/// P1 regression: two isolated load_from_dir instances certify THEIR OWN
/// directories — distinct manifests yield distinct identities, each exactly
/// the bundle hash of its own directory, never the process-default dir.
#[test]
fn isolated_instances_certify_their_own_directory_identity() {
    let Some(model_dir) = fixture_model_dir() else {
        eprintln!("embedder fixture weights unavailable — skipping");
        return;
    };
    let (_ga, dir_a) = assemble_model_copy(&model_dir, &["model-int8.onnx", "tokenizer.json", "config.json"]);
    std::fs::write(dir_a.join("mem_model.json"), r#"{"pooling":"mean","truncate_dim":128}"#).unwrap();
    let (_gb, dir_b) = assemble_model_copy(&model_dir, &["model-int8.onnx", "tokenizer.json", "config.json"]);
    std::fs::write(dir_b.join("mem_model.json"), r#"{"pooling":"cls"}"#).unwrap();

    let a = mem_core::embed::load_from_dir(dir_a.to_str().unwrap()).expect("instance A loads");
    let b = mem_core::embed::load_from_dir(dir_b.to_str().unwrap()).expect("instance B loads");
    use mem_core::models::Embedder as _;
    let id_a = a.identity();
    let id_b = b.identity();
    assert_ne!(id_a, id_b, "different manifests must certify different identities");
    assert_eq!(
        id_a,
        mem_core::embed::local_model_hash_for_dir(dir_a.to_str().unwrap()),
        "instance A identity is its own directory's bundle hash"
    );
    assert_eq!(
        id_b,
        mem_core::embed::local_model_hash_for_dir(dir_b.to_str().unwrap()),
        "instance B identity is its own directory's bundle hash"
    );
    // Never the process-default directory's identity (unless it coincidentally
    // matches, which the custom manifests preclude by construction).
    let default_hash = mem_core::embed::local_model_hash_for_dir(&model_dir);
    assert_ne!(id_a, default_hash, "isolated instance must not report the process-default hash");
    assert_ne!(id_b, default_hash, "isolated instance must not report the process-default hash");
}

/// P3 regression: a reranker directory whose weights live under a manifest
/// custom weights_file is certified active with the artifact identity —
/// never "reranker: absent" — and editing mem_model.json changes the
/// reported identity. The absent-manifest control preserves the exact
/// legacy status bytes.
#[test]
fn reranker_status_reflects_manifest_weights_file_and_edits() {
    let Some(model_dir) = fixture_reranker_dir() else {
        eprintln!("reranker fixture weights unavailable — skipping");
        return;
    };
    // Custom weights filename: NO model-int8.onnx exists in this directory.
    let (_g, custom) = assemble_model_copy(&model_dir, &["tokenizer.json", "config.json"]);
    let src_weights = format!("{model_dir}/model-int8.onnx");
    let dst_weights = custom.join("xenc-v2.onnx");
    if std::os::unix::fs::symlink(&src_weights, &dst_weights).is_err() {
        std::fs::copy(&src_weights, &dst_weights).expect("copy weights");
    }
    std::fs::write(
        custom.join("mem_model.json"),
        r#"{"weights_file":"xenc-v2.onnx","passage_tokens":256}"#,
    )
    .unwrap();
    let status = mem_core::rerank::status_summary_for_dir(custom.to_str().unwrap());
    assert!(!status.contains("absent"), "custom weights_file must not certify absent: {status}");
    assert!(status.contains("xenc-v2.onnx"), "status names the actual weights file: {status}");
    assert!(status.contains("passage_tokens=256"), "status carries manifest params: {status}");
    assert!(status.contains("+manifest-"), "artifact identity includes the manifest digest: {status}");

    // Editing the manifest changes the certification string.
    std::fs::write(
        custom.join("mem_model.json"),
        r#"{"weights_file":"xenc-v2.onnx","passage_tokens":384}"#,
    )
    .unwrap();
    let edited = mem_core::rerank::status_summary_for_dir(custom.to_str().unwrap());
    assert_ne!(status, edited, "manifest edits must change the reported identity");

    // Absent-manifest control: exact legacy byte format preserved.
    let (_g2, legacy) = assemble_model_copy(&model_dir, &["model-int8.onnx", "tokenizer.json", "config.json"]);
    let legacy_status = mem_core::rerank::status_summary_for_dir(legacy.to_str().unwrap());
    let legacy_dir = legacy.to_str().unwrap();
    assert!(
        legacy_status.starts_with(&format!("reranker: active (model {legacy_dir}/model-int8.onnx int8-onnx, sha256 ")),
        "legacy byte format preserved: {legacy_status}"
    );
    assert!(!legacy_status.contains("mem_model.json"), "no manifest suffix without a manifest");
}
