//! B7 regression — legacy zero-candidate recall on a non-empty eligible
//! corpus must still report real eligibility counts when capture is on.
//! Own process: MEM_EMBEDDER_MODEL_DIR points at a nonexistent directory so
//! the dense arm contributes nothing and a lexically empty query genuinely
//! produces zero candidates — irreversible OnceLock state, hence the
//! dedicated binary.

use mem_core::citation::sha256_hex;
use mem_core::search::{search_debug_full, RetrievalConfig};
use mem_core::store::Store;
use mem_core::types::ManifestEntry;

fn entry(revision: &str, text: &str) -> ManifestEntry {
    ManifestEntry {
        article_id: revision.into(), title: "neutral reference".into(), pageid: 0, revision: revision.into(),
        revision_url: String::new(), publisher: "t".into(), url: String::new(), license: "CC0".into(),
        license_url: String::new(), permission: "t".into(), retrieved: String::new(),
        bytes: text.len() as u64, sha256: sha256_hex(text.as_bytes()), file: String::new(), family: String::new(),
        effective_from: None, effective_until: None, occurred_at: Some("2026-01-01".into()),
        author: "a".into(), source_type: "rfc".into(), project: "public".into(),
        scope: String::new(), authority: 0, supersedes: None,
        supersede_mode: String::new(), claim_key: String::new(), audience: String::new(), supports: vec![],
    }
}

#[test]
fn legacy_empty_recall_reports_eligible_counts_when_capture_on() {
    std::env::set_var("MEM_EMBEDDER_MODEL_DIR", "/nonexistent-mem-embedder-dir-for-empty-recall-test");
    assert!(!mem_core::embed::available(), "embedder unavailable — dense arm contributes nothing");
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("empty.db")).unwrap();
    for (rev, text) in [
        ("rev-a", "Zephyr alloy hardness measured 42 units in the annealed state."),
        ("rev-b", "Zephyr alloy density is 7.8 grams per cubic centimeter."),
    ] {
        let e = entry(rev, text);
        store.import_snapshot(&e, text.as_bytes()).expect("import");
    }
    store.rebuild_index().expect("rebuild");
    let cfg = RetrievalConfig { top_k: 3, capture_funnel: true, ..RetrievalConfig::default() };
    let projects = vec!["public".to_string()];
    let (resp, debug) = search_debug_full(&store, "zxqvkw frobnicate unexistential", &projects, "2026-06-15", 3, "", &cfg).expect("debug read");
    assert!(resp.passages.is_empty(), "garbage query delivers nothing");
    let funnel = debug.funnel.expect("capture funnel present on empty recall");
    assert!(funnel.pool_ids.is_empty() && funnel.lexical_ids.is_empty(), "nothing recalled");
    assert_eq!(funnel.eligible_revisions, 2, "real eligibility counts, not zeros");
    assert!(funnel.eligible_passages >= 2, "passage counts populated: {}", funnel.eligible_passages);
}

#[test]
fn adaptive_empty_recall_reports_eligible_counts_when_capture_on() {
    std::env::set_var("MEM_EMBEDDER_MODEL_DIR", "/nonexistent-mem-embedder-dir-for-empty-recall-test");
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("empty-adaptive.db")).unwrap();
    for (rev, text) in [
        ("rev-a", "Zephyr alloy hardness measured 42 units in the annealed state."),
        ("rev-b", "Zephyr alloy density is 7.8 grams per cubic centimeter."),
    ] {
        let e = entry(rev, text);
        store.import_snapshot(&e, text.as_bytes()).expect("import");
    }
    store.rebuild_index().expect("rebuild");
    let cfg = RetrievalConfig { top_k: 3, capture_funnel: true, ..RetrievalConfig::default() };
    let projects = vec!["public".to_string()];
    let out = mem_core::search::adaptive::search_adaptive_with_debug(
        &store,
        "zxqvkw frobnicate unexistential",
        &projects,
        "2026-06-15",
        3,
        "",
        &cfg,
        mem_core::types::ExecutionTier::L4,
    )
    .expect("adaptive read");
    let Some((_resp, _trace, debug)) = out else {
        panic!("terminating debug present even when every tier misses");
    };
    let funnel = debug.funnel.expect("capture funnel present on empty adaptive recall");
    assert!(funnel.pool_ids.is_empty(), "nothing recalled: {:?}", funnel.pool_ids);
    assert_eq!(funnel.eligible_revisions, 2, "real eligibility counts, not zeros");
    assert!(funnel.eligible_passages >= 2, "passage counts populated: {}", funnel.eligible_passages);
}
