use std::sync::Arc;

use mem_core::citation::sha256_hex;
use mem_core::search::{evaluate_phase, fetch_phase, search_debug, search_full, RetrievalConfig};
use mem_core::store::Store;
use mem_core::types::ManifestEntry;

struct TemporalReranker;

impl mem_core::models::Reranker for TemporalReranker {
    fn score_batch(&self, _query: &str, passages: &[String]) -> Option<Vec<f32>> {
        Some(passages.iter().map(|p| if p.contains("new-passage") { 1.0 } else { 2.0 }).collect())
    }
    fn identity(&self) -> String {
        "temporal-parity-reranker".to_string()
    }
}

fn entry(revision: &str, occurred_at: &str) -> ManifestEntry {
    ManifestEntry {
        article_id: revision.into(), title: "neutral reference".into(), pageid: 0, revision: revision.into(),
        revision_url: String::new(), publisher: "t".into(), url: String::new(), license: "CC0".into(),
        license_url: String::new(), permission: "t".into(), retrieved: String::new(),
        bytes: 0, sha256: String::new(), file: String::new(), family: String::new(),
        effective_from: None, effective_until: None, occurred_at: Some(occurred_at.into()),
        author: "a".into(), source_type: "rfc".into(), project: "public".into(),
        scope: String::new(), authority: 0, supersedes: None,
        supersede_mode: String::new(), claim_key: String::new(), audience: String::new(), supports: vec![],
    }
}

fn imp(store: &mut Store, revision: &str, occurred_at: &str, text: &str) {
    let mut e = entry(revision, occurred_at);
    e.sha256 = sha256_hex(text.as_bytes());
    e.bytes = text.len() as u64;
    store.import_snapshot(&e, text.as_bytes()).expect("import");
}

fn missing_local_models() {
    std::env::set_var("MEM_EMBEDDER_MODEL_DIR", "/definitely/missing/embedder");
    std::env::set_var("MEM_RERANKER_MODEL_DIR", "/definitely/missing/reranker");
    std::env::set_var("MEM_QA_VERIFIER_MODEL_DIR", "/definitely/missing/qa");
}

#[test]
fn search_debug_uses_request_temporal_semantics() {
    missing_local_models();
    mem_core::models::install_reranker(Arc::new(TemporalReranker));
    let now = mem_core::types::now_iso();
    let parts: Vec<i64> = now[..10].split('-').map(|p| p.parse().unwrap()).collect();
    let today = mem_core::temporal::days_from_civil(parts[0], parts[1], parts[2]);
    let (ny, nm, nd) = mem_core::temporal::civil_from_days(today - 7);
    let (oy, om, od) = mem_core::temporal::civil_from_days(today - 30);
    let new_date = format!("{ny:04}-{nm:02}-{nd:02}");
    let old_date = format!("{oy:04}-{om:02}-{od:02}");

    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("temporal.db")).unwrap();
    imp(&mut store, "old", &old_date, "zephyr happened last week old-passage");
    imp(&mut store, "new", &new_date, "zephyr happened last week new-passage");
    store.rebuild_index().unwrap();

    let cfg = RetrievalConfig { top_k: 1, ..RetrievalConfig::default() };
    let projects = vec!["public".to_string()];
    let (view, effective_cfg) = fetch_phase(&store, "what zephyr happened last week", None, &projects, &now, 1, "", &cfg).unwrap();
    let request_resp = evaluate_phase(&view.unwrap(), "what zephyr happened last week", &now, &effective_cfg);
    let (_debug_resp, debug) = search_debug(&store, "what zephyr happened last week", "public", &cfg).unwrap();

    assert_eq!(request_resp.passages.iter().map(|p| p.passage_id.as_str()).collect::<Vec<_>>(), vec!["new#p1"]);
    assert_eq!(debug.selected, vec!["new#p1".to_string()], "search_debug must use the same relative temporal window as the REST path");
}

#[test]
fn search_debug_uses_planned_candidate_limit() {
    missing_local_models();
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("planned.db")).unwrap();
    for i in 0..40 {
        imp(&mut store, &format!("r{i}"), "2026-01-01", &format!("Alice activities zephyr {i}"));
    }
    store.rebuild_index().unwrap();

    let cfg = RetrievalConfig { top_k: 10, candidate_limit: 32, ..RetrievalConfig::default() };
    let (_resp, debug) = search_debug(&store, "what activities did Alice do?", "public", &cfg).unwrap();
    assert!(debug.candidates.len() > 32, "search_debug must honor expanded intent-aware recall: {}", debug.candidates.len());
}

#[test]
fn temporal_reserve_is_preserved_across_all_wide_entry_points() {
    missing_local_models();
    let now = mem_core::types::now_iso();
    let parts: Vec<i64> = now[..10].split('-').map(|p| p.parse().unwrap()).collect();
    // Production bare-month resolution (temporal.rs): year = ry whenever
    // mon <= rm, and january (mon=1) is <= every month — so "in January"
    // ALWAYS resolves to January of the current calendar year, including
    // during January itself (the in-progress month counts as the most
    // recent occurrence). occurred_at drives only the temporal window
    // filter, not eligibility, so an in-window mid-January date is correct
    // fixture content even when it sits in the future early in January.
    let jan_year = parts[0];
    let in_date = format!("{jan_year:04}-01-15");
    let out_date = format!("{jan_year:04}-02-15");

    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("wide-temporal.db")).unwrap();
    for i in 0..15 {
        let text = format!("zephyr happened january zephyr happened january direct-{i}");
        imp(&mut store, &format!("direct{i:02}"), &out_date, &text);
    }
    imp(&mut store, "window", &in_date, "zephyr happened january in-window-passage");
    store.rebuild_index().unwrap();

    let cfg = RetrievalConfig { top_k: 14, candidate_limit: 12, ..RetrievalConfig::default() };
    let projects = vec!["public".to_string()];
    let query = "what zephyr happened in January?";
    let (view, _) = fetch_phase(&store, query, None, &projects, &now, 14, "", &cfg).unwrap();
    let view_ids: Vec<String> = view.unwrap().candidates.iter().map(|c| c.passage_id.clone()).collect();
    let window_pos = view_ids.iter().position(|p| p == "window#p1").expect("temporal reserve candidate");
    assert!(window_pos < 12, "temporal candidate must enter precise window: {view_ids:?}");

    let full = search_full(&store, query, &projects, &now, 14, "", &cfg).unwrap();
    assert!(full.passages.iter().any(|p| p.passage_id == "window#p1"), "search_full dropped temporal reserve");

    let (_resp, debug) = search_debug(&store, query, "public", &cfg).unwrap();
    let debug_pos = debug.candidates.iter().position(|p| p.0 == "window#p1").expect("debug temporal candidate");
    assert_eq!(debug_pos, window_pos, "search_debug changed temporal reserve ordering");
}
