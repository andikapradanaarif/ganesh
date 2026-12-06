//! top_k=1 no-reranker selection invariant. This integration test is its own
//! process, so pointing the optional model directories at missing paths here
//! cannot pollute the certified-model unit-test process.

use ganesh_core::citation::sha256_hex;
use ganesh_core::search::{search_debug, RetrievalConfig};
use ganesh_core::store::Store;
use ganesh_core::types::ManifestEntry;

fn entry(revision: &str, article: &str) -> ManifestEntry {
    ManifestEntry {
        article_id: article.into(), title: "neutral reference".into(), pageid: 0, revision: revision.into(),
        revision_url: String::new(), publisher: "t".into(), url: String::new(), license: "CC0".into(),
        license_url: String::new(), permission: "t".into(), retrieved: String::new(),
        bytes: 0, sha256: String::new(), file: String::new(), family: String::new(),
        effective_from: None, effective_until: None, occurred_at: Some("2026-01-01".into()),
        author: "a".into(), source_type: "rfc".into(), project: "public".into(),
        scope: String::new(), authority: 0, supersedes: None,
        supersede_mode: String::new(), claim_key: String::new(), audience: String::new(), supports: vec![],
    }
}

fn imp(store: &mut Store, revision: &str, article: &str, text: &str) {
    let mut e = entry(revision, article);
    e.sha256 = sha256_hex(text.as_bytes());
    e.bytes = text.len() as u64;
    store.import_snapshot(&e, text.as_bytes()).expect("import");
}

#[test]
fn top_k_one_date_promotion_never_overselects_and_acceptance_matches_response() {
    std::env::set_var("GANESH_RERANKER_MODEL_DIR", "/definitely/missing/reranker");
    std::env::set_var("GANESH_QA_VERIFIER_MODEL_DIR", "/definitely/missing/qa");
    std::env::set_var("GANESH_EMBEDDER_MODEL_DIR", "/definitely/missing/embedder");

    let path = std::env::temp_dir().join(format!(
        "ganesh-topk1-{}-{}.db",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    let _ = std::fs::remove_file(&path);
    let mut store = Store::open(&path).expect("store");
    // The shorter undated passage wins BM25 length normalization; the dated
    // passage is the graded date-promotion winner. Before the guard, the
    // fallback pushed both even though top_k was one.
    imp(&mut store, "undated-r1", "undated-art", "zephyr start");
    imp(&mut store, "dated-r1", "dated-art", "zephyr start on 2026-01-02");
    store.rebuild_index().expect("rebuild");

    let cfg = RetrievalConfig { top_k: 1, ..RetrievalConfig::default() };
    let (response, debug) = search_debug(&store, "when did zephyr start", "public", &cfg).expect("search");
    assert!(debug.rerank_scores.is_empty(), "test must exercise the no-reranker fallback");
    assert_eq!(debug.selected.len(), 1, "top_k=1 must never select two passages: {:?}", debug.selected);
    assert_eq!(debug.selected, vec!["dated-r1#p1".to_string()], "date-promoted winner should be the sole selection");
    let response_ids: Vec<String> = response.passages.iter().map(|p| p.passage_id.clone()).collect();
    assert_eq!(response.status, "ok", "coverage-complete control should be accepted: {:?}", debug.trace);
    assert_eq!(response_ids, debug.selected, "acceptance input IDs and shipped response IDs must be identical");
    let _ = std::fs::remove_file(&path);
}
