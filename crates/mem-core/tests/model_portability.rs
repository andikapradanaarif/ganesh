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

/// Process-wide serialization for this binary: several tests mutate process
/// environment (`MEM_EMBED_QUERY_PREFIX` / `MEM_RERANK_PASSAGE_TOKENS`), and
/// every model load, hash read, and status line consumes that environment.
/// Rust runs tests within one binary on parallel threads, so every test here
/// serializes on one lock — correctness over wall-clock. (Cargo executes
/// test binaries sequentially, so no cross-binary locking is needed.)
fn test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[test]
fn custom_manifest_drives_portable_geometry_and_end_to_end_dense_search() {
    let _lock = test_lock();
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


// ---- Minimal protobuf wire rewriting (zero external deps) ---------------
// ONNX models are protobuf byte streams: every field is a varint tag
// (field_number << 3 | wire_type) followed by a wire-typed payload. Swapping
// two repeated embedded messages is a byte-segment permutation — length
// preserving, so no length prefix anywhere needs recomputation.

fn read_varint(buf: &[u8], mut pos: usize) -> Option<(u64, usize)> {
    let mut value: u64 = 0;
    let mut shift = 0u32;
    loop {
        let b = *buf.get(pos)?;
        pos += 1;
        value |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Some((value, pos));
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
}

struct Segment {
    start: usize,
    end: usize,
    field: u64,
    payload_start: usize,
    payload_end: usize,
}

/// Split a protobuf message into its serialized field segments. Returns None
/// on malformed wire data. Supports every proto wire type except deprecated
/// groups (which ONNX never uses).
fn scan_fields(buf: &[u8]) -> Option<Vec<Segment>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < buf.len() {
        let start = pos;
        let (tag, p) = read_varint(buf, pos)?;
        pos = p;
        let field = tag >> 3;
        let wire = tag & 7;
        let (payload_start, payload_end) = match wire {
            0 => {
                let (_, p2) = read_varint(buf, pos)?;
                (pos, p2)
            }
            1 => (pos, pos.checked_add(8)?),
            2 => {
                let (len, p2) = read_varint(buf, pos)?;
                let len = len as usize;
                (p2, p2.checked_add(len)?)
            }
            5 => (pos, pos.checked_add(4)?),
            _ => return None,
        };
        pos = payload_end;
        if pos > buf.len() {
            return None;
        }
        out.push(Segment { start, end: pos, field, payload_start, payload_end });
    }
    Some(out)
}

/// Parse the name (field 1, length-delimited string) of a ValueInfoProto.
fn value_info_name(payload: &[u8]) -> Option<Vec<u8>> {
    let segs = scan_fields(payload)?;
    let first = segs.iter().find(|s| s.field == 1)?;
    Some(payload[first.payload_start..first.payload_end].to_vec())
}

/// Swap the graph.input entries named `a` and `b` in an ONNX model byte
/// stream. ModelProto.graph is field 7; GraphProto.input is field 11
/// (onnx.proto3). Length-preserving permutation: the graph payload length is
/// unchanged, so every enclosing length prefix stays valid.
fn swap_graph_inputs(model: &[u8], a: &str, b: &str) -> Option<Vec<u8>> {
    let top = scan_fields(model)?;
    let graph_seg = top.iter().find(|s| s.field == 7)?;
    let graph = &model[graph_seg.payload_start..graph_seg.payload_end];
    let gsegs = scan_fields(graph)?;
    let inputs: Vec<usize> = gsegs
        .iter()
        .enumerate()
        .filter(|(_, s)| s.field == 11)
        .map(|(i, _)| i)
        .collect();
    // Identify the target entries by their exact declared names.
    let mut pos_a = None;
    let mut pos_b = None;
    for &idx in &inputs {
        let payload = &graph[gsegs[idx].payload_start..gsegs[idx].payload_end];
        match value_info_name(payload).as_deref() {
            Some(name) if name == a.as_bytes() => pos_a = Some(idx),
            Some(name) if name == b.as_bytes() => pos_b = Some(idx),
            _ => {}
        }
    }
    let (ia, ib) = (pos_a?, pos_b?);
    // Reassemble the graph with the two segments swapped.
    let mut order: Vec<usize> = (0..gsegs.len()).collect();
    order.swap(ia, ib);
    let mut new_graph = Vec::with_capacity(graph.len());
    for &oi in &order {
        new_graph.extend_from_slice(&graph[gsegs[oi].start..gsegs[oi].end]);
    }
    assert_eq!(new_graph.len(), graph.len(), "permutation preserves length");
    let mut out = Vec::with_capacity(model.len());
    out.extend_from_slice(&model[..graph_seg.payload_start]);
    out.extend_from_slice(&new_graph);
    out.extend_from_slice(&model[graph_seg.payload_end..]);
    assert_eq!(out.len(), model.len());
    Some(out)
}

/// Sanity: the helper round-trips through the real fixture models — the
/// original parses, both target inputs exist, and the swap is a byte-level
/// permutation (same length, different bytes).
#[test]
fn protobuf_wire_swap_helper_is_sound() {
    let _lock = test_lock();
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");
    let weights = format!("{root}/embedder-model/model-int8.onnx");
    let Ok(bytes) = std::fs::read(&weights) else {
        eprintln!("embedder fixture weights unavailable — skipping");
        return;
    };
    let swapped = swap_graph_inputs(&bytes, "attention_mask", "token_type_ids").expect("swap succeeds on the real model");
    assert_eq!(swapped.len(), bytes.len());
    assert_ne!(swapped, bytes, "the swap genuinely permutes the stream");
    // Swapping twice restores the original bytes exactly.
    let restored = swap_graph_inputs(&swapped, "attention_mask", "token_type_ids").expect("re-swap");
    assert_eq!(restored, bytes, "double swap round-trips byte-identically");
}

/// P2 regression: name-based input binding must be order-invariant. Rewrite
/// BOTH fixture models with attention_mask/token_type_ids graph-input entries
/// swapped, load original and reordered side by side, and assert exact output
/// parity — positional binding would scramble the reordered model.
#[test]
fn reordered_input_signature_yields_exact_output_parity() {
    let _lock = test_lock();
    let Some(model_dir) = fixture_model_dir() else {
        eprintln!("embedder fixture weights unavailable — skipping");
        return;
    };
    // -- Embedder parity --
    let original_bytes = std::fs::read(format!("{model_dir}/model-int8.onnx")).expect("read weights");
    let swapped_bytes = swap_graph_inputs(&original_bytes, "attention_mask", "token_type_ids").expect("swap embedder inputs");
    let (_g1, dir_orig) = assemble_model_copy(&model_dir, &["model-int8.onnx", "tokenizer.json", "config.json"]);
    let (_g2, dir_swap) = assemble_model_copy(&model_dir, &["tokenizer.json", "config.json"]);
    std::fs::write(dir_swap.join("model-int8.onnx"), &swapped_bytes).unwrap();
    let orig = mem_core::embed::load_from_dir(dir_orig.to_str().unwrap()).expect("original embedder loads");
    let swapped = mem_core::embed::load_from_dir(dir_swap.to_str().unwrap()).expect("reordered embedder loads");
    use mem_core::models::Embedder as _;
    let texts = vec![
        "Alice resides in the French capital near the river.".to_string(),
        "A much longer probe sentence with several additional clauses, padding differences, and tokens.".to_string(),
    ];
    let vo = orig.embed_batch(&texts).expect("original embeds");
    let vs = swapped.embed_batch(&texts).expect("reordered embeds");
    for (a, b) in vo.iter().zip(vs.iter()) {
        let cos: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
        assert!(cos >= 0.99999, "reordered-input embedder parity cosine {cos}");
    }

    // -- Reranker parity --
    let Some(rdir) = fixture_reranker_dir() else {
        eprintln!("reranker fixture weights unavailable — skipping reranker parity");
        return;
    };
    let rbytes = std::fs::read(format!("{rdir}/model-int8.onnx")).expect("read reranker weights");
    let rswapped = swap_graph_inputs(&rbytes, "attention_mask", "token_type_ids").expect("swap reranker inputs");
    let (_g3, rdir_orig) = assemble_model_copy(&rdir, &["model-int8.onnx", "tokenizer.json", "config.json"]);
    let (_g4, rdir_swap) = assemble_model_copy(&rdir, &["tokenizer.json", "config.json"]);
    std::fs::write(rdir_swap.join("model-int8.onnx"), &rswapped).unwrap();
    let rorig = mem_core::rerank::load_reranker_from(rdir_orig.to_str().unwrap()).expect("original reranker loads");
    let rswap = mem_core::rerank::load_reranker_from(rdir_swap.to_str().unwrap()).expect("reordered reranker loads");
    use mem_core::models::Reranker as _;
    let pairs = vec![
        "Alice lives in Paris, close to the river Seine.".to_string(),
        "Completely unrelated trivia about spreadsheet license renewals.".to_string(),
    ];
    let so = rorig.score_batch("Where does Alice live?", &pairs).expect("original scores");
    let ss = rswap.score_batch("Where does Alice live?", &pairs).expect("reordered scores");
    for (a, b) in so.iter().zip(ss.iter()) {
        assert!((a - b).abs() < 1e-4, "reordered-input reranker logit parity {a} vs {b}");
    }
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
    let _lock = test_lock();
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
    let _lock = test_lock();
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


/// P3 rejection matrix, reproduction 1: a `pooled` manifest against the
/// rank-3 token-level BGE output contradicts the model graph — the load-time
/// smoke test must refuse it.
#[test]
fn pooled_manifest_against_rank3_model_fails_load() {
    let _lock = test_lock();
    let Some(model_dir) = fixture_model_dir() else {
        eprintln!("embedder fixture weights unavailable — skipping");
        return;
    };
    let (_g, dir) = assemble_model_copy(&model_dir, &["model-int8.onnx", "tokenizer.json", "config.json"]);
    std::fs::write(dir.join("mem_model.json"), r#"{"pooling":"pooled"}"#).unwrap();
    assert!(
        mem_core::embed::load_from_dir(dir.to_str().unwrap()).is_none(),
        "pooling:pooled on a rank-3 token-level model must refuse to load"
    );
}

/// P1 regression: normalize:false asserts the GRAPH emits unit vectors. Raw
/// unnormalized BGE states (norm ~8) violate that contract — the manifest is
/// simply wrong for this model and the load must fail loudly, never degrade
/// dense recall geometry at runtime.
#[test]
fn normalize_false_against_raw_unnormalized_model_fails_load() {
    let _lock = test_lock();
    let Some(model_dir) = fixture_model_dir() else {
        eprintln!("embedder fixture weights unavailable — skipping");
        return;
    };
    let (_g, dir) = assemble_model_copy(&model_dir, &["model-int8.onnx", "tokenizer.json", "config.json"]);
    std::fs::write(dir.join("mem_model.json"), r#"{"normalize":false}"#).unwrap();
    assert!(
        mem_core::embed::load_from_dir(dir.to_str().unwrap()).is_none(),
        "normalize:false on a raw unnormalized model must refuse to load"
    );
    // Control: the same directory with normalize:true loads fine.
    std::fs::write(dir.join("mem_model.json"), r#"{"normalize":true}"#).unwrap();
    assert!(
        mem_core::embed::load_from_dir(dir.to_str().unwrap()).is_some(),
        "normalize:true control must load"
    );
}

/// P3 rejection matrix, reproductions 2+3: an out-of-bounds score_index on
/// the 1-logit MiniLM fails the load, and the rank-3 bi-encoder can never
/// serve as a cross-encoder — the reranker smoke test rejects token-level
/// output tensors at load time.
#[test]
fn reranker_load_rejects_bad_score_index_and_token_level_models() {
    let _lock = test_lock();
    let Some(rdir) = fixture_reranker_dir() else {
        eprintln!("reranker fixture weights unavailable — skipping");
        return;
    };
    let (_g, dir) = assemble_model_copy(&rdir, &["model-int8.onnx", "tokenizer.json", "config.json"]);
    std::fs::write(dir.join("mem_model.json"), r#"{"score_index":3}"#).unwrap();
    assert!(
        mem_core::rerank::load_reranker_from(dir.to_str().unwrap()).is_none(),
        "score_index 3 on a 1-logit model must refuse to load"
    );
    // Control: in-bounds score_index 0 loads fine on the 1-logit model.
    std::fs::write(dir.join("mem_model.json"), r#"{"score_index":0}"#).unwrap();
    assert!(
        mem_core::rerank::load_reranker_from(dir.to_str().unwrap()).is_some(),
        "score_index 0 control must load"
    );

    // Pointing the reranker at the BGE embedder directory: rank-3 output.
    let Some(model_dir) = fixture_model_dir() else {
        eprintln!("embedder fixture weights unavailable — skipping bi-encoder rejection");
        return;
    };
    let (_g2, ed) = assemble_model_copy(&model_dir, &["model-int8.onnx", "tokenizer.json", "config.json"]);
    assert!(
        mem_core::rerank::load_reranker_from(ed.to_str().unwrap()).is_none(),
        "a rank-3 token-level bi-encoder must never load as a reranker"
    );
}


/// P5 regression 1: a manifest query_prefix overridden by an explicitly EMPTY
/// MEM_EMBED_QUERY_PREFIX must certify a different bundle hash than leaving
/// the env unset — the empty override is a behavioral difference (queries go
/// unprefixed), so the vector-space identity differs. Env mutation is
/// process-wide, so this test serializes on a local lock and restores.
#[test]
fn explicit_empty_env_prefix_yields_distinct_bundle_hash() {
    let _lock = test_lock();
    let Some(model_dir) = fixture_model_dir() else {
        eprintln!("embedder fixture weights unavailable — skipping");
        return;
    };
    let (_g, dir) = assemble_model_copy(&model_dir, &["model-int8.onnx", "tokenizer.json", "config.json"]);
    std::fs::write(dir.join("mem_model.json"), r#"{"query_prefix":"query: "}"#).unwrap();
    let d = dir.to_str().unwrap();
    // Safety: single-threaded access under the lock; restored before unlock.
    unsafe {
        std::env::remove_var("MEM_EMBED_QUERY_PREFIX");
        std::env::remove_var("GANESH_EMBED_QUERY_PREFIX");
    }
    let unset_hash = mem_core::embed::local_model_hash_for_dir(d);
    unsafe {
        std::env::set_var("MEM_EMBED_QUERY_PREFIX", "");
    }
    let empty_override_hash = mem_core::embed::local_model_hash_for_dir(d);
    unsafe {
        std::env::remove_var("MEM_EMBED_QUERY_PREFIX");
    }
    assert_ne!(unset_hash, empty_override_hash, "explicit empty override must change the certified identity");
    // And an explicit non-empty override differs from both.
    unsafe {
        std::env::set_var("MEM_EMBED_QUERY_PREFIX", "custom: ");
    }
    let custom_hash = mem_core::embed::local_model_hash_for_dir(d);
    unsafe {
        std::env::remove_var("MEM_EMBED_QUERY_PREFIX");
    }
    assert_ne!(custom_hash, unset_hash);
    assert_ne!(custom_hash, empty_override_hash);
    // Legacy bit-identity control: absent manifest + unset env reproduces the
    // frozen a32df1e962aa hash on the real fixture directory.
    assert_eq!(
        mem_core::embed::local_model_hash_for_dir(&model_dir),
        "a32df1e962aa",
        "frozen legacy bundle hash is bit-identical"
    );
}

/// P5 regression 3: editing mem_model.json on disk AFTER load must not drift
/// the loaded instance — identity and behavior are frozen at load time.
#[test]
fn post_load_manifest_edit_does_not_drift_instance() {
    let _lock = test_lock();
    let Some(model_dir) = fixture_model_dir() else {
        eprintln!("embedder fixture weights unavailable — skipping");
        return;
    };
    let (_g, dir) = assemble_model_copy(&model_dir, &["model-int8.onnx", "tokenizer.json", "config.json"]);
    std::fs::write(dir.join("mem_model.json"), r#"{"truncate_dim":128}"#).unwrap();
    let d = dir.to_str().unwrap();
    let instance = mem_core::embed::load_from_dir(d).expect("instance loads");
    use mem_core::models::Embedder as _;
    let identity_before = instance.identity();
    let dim_before = mem_core::models::Embedder::dim(&instance);
    let vec_before = instance.embed_batch(&["stability probe".to_string()]).expect("embed before");
    // Edit the manifest on disk: truncation width and calibration both change.
    std::fs::write(dir.join("mem_model.json"), r#"{"truncate_dim":256,"calibration":{"profile_dense_floor_strict":0.99}}"#).unwrap();
    assert_eq!(instance.identity(), identity_before, "identity frozen at load time");
    assert_eq!(mem_core::models::Embedder::dim(&instance), dim_before, "dim frozen at load time");
    let vec_after = instance.embed_batch(&["stability probe".to_string()]).expect("embed after");
    assert_eq!(vec_before, vec_after, "behavior frozen at load time — bit-identical vectors");
}


/// P5 regression 2: an explicit MEM_RERANK_PASSAGE_TOKENS override changes the
/// certified artifact identity AND the effective passage budget of the loaded
/// instance. Env mutation is process-wide — serialized and restored here.
#[test]
fn rerank_passage_tokens_env_changes_identity_and_budget() {
    let _lock = test_lock();
    let Some(rdir) = fixture_reranker_dir() else {
        eprintln!("reranker fixture weights unavailable — skipping");
        return;
    };
    let (_g, dir) = assemble_model_copy(&rdir, &["model-int8.onnx", "tokenizer.json", "config.json"]);
    let d = dir.to_str().unwrap();
    // Safety: serialized on the lock; restored before unlock.
    unsafe {
        std::env::remove_var("MEM_RERANK_PASSAGE_TOKENS");
        std::env::remove_var("GANESH_RERANK_PASSAGE_TOKENS");
    }
    let manifest = mem_core::model_manifest::RerankerManifest::default();
    let baseline_hash = mem_core::rerank::artifact_hash_for_dir(d, &manifest);
    let baseline = mem_core::rerank::load_reranker_from(d).expect("baseline reranker loads");
    assert_eq!(baseline.effective_passage_tokens, manifest.passage_tokens, "no env → the manifest default budget");
    std::env::set_var("MEM_RERANK_PASSAGE_TOKENS", "1");
    let override_hash = mem_core::rerank::artifact_hash_for_dir(d, &manifest);
    let overridden = mem_core::rerank::load_reranker_from(d).expect("override reranker loads");
    std::env::remove_var("MEM_RERANK_PASSAGE_TOKENS");
    assert_ne!(baseline_hash, override_hash, "explicit budget override certifies a distinct identity");
    assert!(override_hash.contains("+pt1"), "the override is visible in the identity: {override_hash}");
    assert_eq!(overridden.effective_passage_tokens, 1, "explicit env wins over the manifest default");
}


/// Q1 regression 1: a long doc_prefix must never consume the content word
/// budget. With max_words 5 and a 7-word prefix, pre-fix encoding clipped
/// prefix+content together — the prefix ate the entire budget, all inputs
/// collapsed onto identical embeddings, and distinct durable facts merged
/// into one. Post-fix, content keeps its own 5 words and three genuinely
/// distinct Alice facts stay three separate canonical facts.
#[test]
fn doc_prefix_never_consumes_content_word_budget() {
    let _lock = test_lock();
    let Some(model_dir) = fixture_model_dir() else {
        eprintln!("embedder fixture weights unavailable — skipping");
        return;
    };
    let (_g, dir) = assemble_model_copy(&model_dir, &["model-int8.onnx", "tokenizer.json", "config.json"]);
    std::fs::write(
        dir.join("mem_model.json"),
        r#"{"doc_prefix":"Represent this document for retrieval: ","max_words":5}"#,
    )
    .unwrap();
    let instance = mem_core::embed::load_from_dir(dir.to_str().unwrap()).expect("custom-manifest embedder loads");
    mem_core::models::install_embedder(std::sync::Arc::new(instance));

    let store_dir = tempfile::tempdir().unwrap();
    let mut store = mem_core::store::Store::open(&store_dir.path().join("prefix.db")).unwrap();
    let text = "Alice lives in Paris. She fills her days with many hobbies.";
    let mut e = mem_core::types::ManifestEntry {
        article_id: "pfx-r".into(), title: "t".into(), pageid: 0, revision: "pfx-r".into(),
        revision_url: String::new(), publisher: "t".into(), url: String::new(), license: "CC0".into(),
        license_url: String::new(), permission: "t".into(), retrieved: String::new(),
        bytes: text.len() as u64, sha256: mem_core::citation::sha256_hex(text.as_bytes()), file: String::new(),
        family: String::new(), effective_from: None, effective_until: None,
        occurred_at: Some("2026-01-01".into()), author: "a".into(), source_type: "log".into(),
        project: "alpha".into(), scope: String::new(), authority: 0, supersedes: None,
        supersede_mode: String::new(), claim_key: String::new(), audience: String::new(), supports: vec![],
    };
    store.import_snapshot(&e, text.as_bytes()).unwrap();
    e.revision = "unused".into();
    store.rebuild_index().unwrap();
    let passages = mem_core::store::revision_passages(&store, "pfx-r");
    let pid = passages[0].0.clone();
    let ptext = passages[0].2.clone();
    let needle = "Alice lives in Paris";
    let start = ptext.find(needle).unwrap();
    let mk_spec = |key: &str, object: &str| mem_core::facts::FactWriteSpec {
        idempotency_key: key.into(), project: "alpha".into(), scope: String::new(),
        subject: "Alice".into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: "enjoys".into(), object_text: object.into(), object_entity: None,
        object_entity_aliases: vec![], slot_cardinality: "multi".into(),
        valid_from: Some("2026-01-01".into()), authority: 0, extractor_id: "test".into(),
        tags: vec![], fact_semantics: String::new(),
        supports: vec![mem_core::facts::FactSupportInput {
            passage_id: pid.clone(),
            span_start: start,
            span_end: start + needle.len(),
            span_digest: mem_core::facts::sha256_span_prefix(&ptext.as_bytes()[start..start + needle.len()]),
        }],
        support_groups: vec![],
    };
    let mut inserted = 0usize;
    for (key, object) in [
        ("fact-violin", "playing violin"),
        ("fact-climbing", "mountain climbing"),
        ("fact-cake", "baking chocolate cake"),
    ] {
        let status = mem_core::facts::upsert_fact(&mut store, &mk_spec(key, object)).unwrap().status;
        assert_eq!(status, "inserted", "{object} must insert as its own canonical fact, never merge");
        inserted += 1;
    }
    assert_eq!(inserted, 3, "three distinct hobbies survive as three separate facts");
}

/// Q1 regression 3: a doc_prefix huge enough to swallow the token budget
/// fails the load-time smoke test loudly instead of collapsing every input
/// onto the prefix's own embedding at runtime.
#[test]
fn budget_swallowing_doc_prefix_fails_load() {
    let _lock = test_lock();
    let Some(model_dir) = fixture_model_dir() else {
        eprintln!("embedder fixture weights unavailable — skipping");
        return;
    };
    let (_g, dir) = assemble_model_copy(&model_dir, &["model-int8.onnx", "tokenizer.json", "config.json"]);
    // ~600+ WordPiece tokens of prefix against the 512-token positional
    // budget (5 unigram words per repetition, well over 504): nothing would
    // remain for content.
    let huge = "represent this document for retrieval ".repeat(130);
    let manifest = format!(r#"{{"doc_prefix":{}}}"#, serde_json::to_string(&huge).unwrap());
    std::fs::write(dir.join("mem_model.json"), manifest).unwrap();
    assert!(
        mem_core::embed::load_from_dir(dir.to_str().unwrap()).is_none(),
        "a prefix swallowing the token budget must refuse to load"
    );
}
