//! Retrieval-funnel observability integration tests. Separate process: the
//! backend overrides are process-global, so the deterministic mock reranker
//! installed here cannot pollute the library unit tests.

use std::sync::Arc;

use mem_core::citation::sha256_hex;
use mem_core::search::adaptive::search_adaptive;
use mem_core::search::{search_debug_full, search_full, RetrievalConfig};
use mem_core::store::Store;
use mem_core::types::ManifestEntry;

struct MockEmbedder;
impl mem_core::models::Embedder for MockEmbedder {
    fn dim(&self) -> usize {
        3
    }
    fn embed_batch(&self, texts: &[String]) -> Option<Vec<Vec<f32>>> {
        Some(texts.iter().map(|_| vec![0.6, 0.48, 0.64]).collect())
    }
    fn embed_query(&self, _query: &str) -> Option<Vec<f32>> {
        Some(vec![0.6, 0.48, 0.64])
    }
    fn identity(&self) -> String {
        "mock-embedder-funnel".to_string()
    }
}

struct DeterministicReranker;
impl mem_core::models::Reranker for DeterministicReranker {
    fn score_batch(&self, query: &str, passages: &[String]) -> Option<Vec<f32>> {
        let terms: Vec<&str> = query.split_whitespace().collect();
        Some(
            passages
                .iter()
                .map(|p| {
                    let hits = terms.iter().filter(|t| p.to_lowercase().contains(&t.to_lowercase())).count();
                    hits as f32 * 2.0 - (p.len() % 7) as f32 * 0.01
                })
                .collect(),
        )
    }
    fn identity(&self) -> String {
        "deterministic-funnel-reranker".to_string()
    }
}

fn install_mocks() {
    mem_core::models::install_embedder(Arc::new(MockEmbedder));
    mem_core::models::install_reranker(Arc::new(DeterministicReranker));
}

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

fn imp(store: &mut Store, revision: &str, text: &str) {
    let e = entry(revision, text);
    store.import_snapshot(&e, text.as_bytes()).expect("import");
}

fn fixture_store(name: &str) -> (tempfile::TempDir, Store) {
    install_mocks();
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join(name)).unwrap();
    imp(&mut store, "rev-a", "Zephyr alloy hardness measured 42 units in the annealed state. The lattice structure remained stable.");
    imp(&mut store, "rev-b", "Zephyr alloy density is 7.8 grams per cubic centimeter. Forging temperature stays below 900 degrees.");
    imp(&mut store, "rev-c", "Unrelated passage about maritime navigation and compass bearings across the atlantic.");
    imp(&mut store, "rev-d", "Zephyr alloy corrosion resistance improves with chromium content. Hardness and density both matter.");
    store.rebuild_index().expect("rebuild");
    (dir, store)
}

fn as_of() -> String {
    "2026-06-01".to_string()
}

fn projects() -> Vec<String> {
    vec!["public".to_string()]
}

#[test]
fn capture_off_and_on_produce_byte_identical_legacy_responses() {
    let (_dir, store) = fixture_store("parity-legacy.db");
    let base = RetrievalConfig { top_k: 3, capture_funnel: false, ..RetrievalConfig::default() };
    let capture = RetrievalConfig { capture_funnel: true, ..base.clone() };
    let query = "What is the hardness of the zephyr alloy?";
    let off = search_full(&store, query, &projects(), &as_of(), 3, "", &base).expect("off read");
    let on = search_full(&store, query, &projects(), &as_of(), 3, "", &capture).expect("on read");
    let off_bytes = serde_json::to_vec(&off).expect("serialize off");
    let on_bytes = serde_json::to_vec(&on).expect("serialize on");
    assert_eq!(off_bytes, on_bytes, "capture_funnel must not change any response byte");
    assert!(!off.passages.is_empty(), "fixture must answer the query or the parity test is vacuous");
}

#[test]
fn capture_off_leaves_view_funnel_none() {
    let (_dir, store) = fixture_store("none.db");
    let cfg = RetrievalConfig { top_k: 3, capture_funnel: false, ..RetrievalConfig::default() };
    let terms = mem_core::search::query_terms("zephyr alloy hardness");
    let view = mem_core::search::CorpusView::fetch(&store, &terms, None, &cfg, &projects(), &as_of(), "").expect("fetch").expect("view");
    assert!(view.funnel.is_none(), "capture_funnel=false must leave the funnel absent");
    let cfg_on = RetrievalConfig { capture_funnel: true, ..cfg };
    let view_on = mem_core::search::CorpusView::fetch(&store, &terms, None, &cfg_on, &projects(), &as_of(), "").expect("fetch").expect("view");
    assert!(view_on.funnel.is_some(), "capture_funnel=true populates the funnel");
}

#[test]
fn capture_off_and_on_produce_byte_identical_adaptive_responses() {
    let (_dir, store) = fixture_store("parity-adaptive.db");
    let query = "What is the hardness of the zephyr alloy?";
    for tier in [
        mem_core::types::ExecutionTier::L0,
        mem_core::types::ExecutionTier::L1,
        mem_core::types::ExecutionTier::L2,
        mem_core::types::ExecutionTier::L3,
        mem_core::types::ExecutionTier::L4,
    ] {
        let off_cfg = RetrievalConfig { top_k: 3, capture_funnel: false, ..RetrievalConfig::default() };
        let on_cfg = RetrievalConfig { capture_funnel: true, ..off_cfg.clone() };
        let off = search_adaptive(&store, query, &projects(), &as_of(), 3, "", &off_cfg, tier).expect("adaptive off");
        let on = search_adaptive(&store, query, &projects(), &as_of(), 3, "", &on_cfg, tier).expect("adaptive on");
        let off_bytes = serde_json::to_vec(&off.0).expect("serialize off");
        let on_bytes = serde_json::to_vec(&on.0).expect("serialize on");
        assert_eq!(off_bytes, on_bytes, "adaptive {tier:?} capture must not change response bytes");
    }
}

#[test]
fn legacy_funnel_is_internally_consistent_end_to_end() {
    let (_dir, store) = fixture_store("e2e-legacy.db");
    let cfg = RetrievalConfig { top_k: 3, capture_funnel: true, ..RetrievalConfig::default() };
    let (_resp, debug) = search_debug_full(&store, "What is the hardness of the zephyr alloy?", &projects(), &as_of(), 3, "", &cfg).expect("debug read");
    let funnel = debug.funnel.clone().expect("debug capture populates funnel");
    assert_eq!(funnel.eligible_revisions, 4, "four public revisions are eligible");
    assert!(funnel.eligible_passages >= 4, "passage count covers every imported passage");
    assert!(!funnel.lexical_ids.is_empty(), "BM25 hits recorded");
    assert!(!funnel.dense_ids.is_empty(), "dense winners recorded with the mock embedder");
    assert!(!funnel.fused_pre_truncate_ids.is_empty(), "fusion input recorded before truncation");
    assert!(!funnel.pool_ids.is_empty(), "evaluation pool recorded");
    assert!(funnel.fused_pre_truncate_ids.len() >= funnel.pool_ids.len(), "truncation can only shrink the pool");
    for pid in &funnel.pool_ids {
        assert!(funnel.fused_pre_truncate_ids.contains(pid), "pool id {pid} must come from the fused list");
    }
    assert!(funnel.rerank_ran, "mock reranker scoring is recorded");
    assert!(!funnel.reranked_ids.is_empty(), "rerank order recorded");
    assert!(!funnel.selected_ids.is_empty(), "selection recorded");
    assert!(!funnel.delivered_ids.is_empty(), "delivery recorded");
    for pid in &funnel.delivered_ids {
        assert!(funnel.selected_ids.contains(pid), "delivered {pid} is a subset of selection");
    }
    assert_eq!(funnel.delivered_ids.len(), debug.selected.len().min(3).min(funnel.delivered_ids.len()), "delivery never exceeds selection");
    assert!(funnel.subject_filtered_ids.len() <= funnel.pool_ids.len(), "subject filtering only removes candidates");
}

#[test]
fn adaptive_capture_carries_debug_with_funnel() {
    let (_dir, store) = fixture_store("e2e-adaptive.db");
    let cfg = RetrievalConfig { top_k: 3, capture_funnel: true, ..RetrievalConfig::default() };
    let out = mem_core::search::adaptive::search_adaptive_with_debug(
        &store,
        "What is the hardness of the zephyr alloy?",
        &projects(),
        &as_of(),
        3,
        "",
        &cfg,
        mem_core::types::ExecutionTier::L4,
    )
    .expect("adaptive read")
    .expect("terminating debug present");
    let (resp, _trace, debug) = out;
    let funnel = debug.funnel.expect("adaptive debug carries the funnel");
    assert!(funnel.eligible_revisions > 0);
    assert_eq!(funnel.l1_targeted_ids.len(), funnel.l1_targeted_ids.iter().collect::<std::collections::HashSet<_>>().len(), "l1 ids deduplicated");
    if !resp.passages.is_empty() {
        assert!(!funnel.delivered_ids.is_empty(), "answered adaptive reads record delivery");
    }
}

#[test]
fn profiling_populates_stage_counters_only_when_enabled() {
    let (_dir, store) = fixture_store("profiling.db");
    let cfg = RetrievalConfig { top_k: 3, capture_funnel: false, ..RetrievalConfig::default() };
    let query = "What is the hardness of the zephyr alloy?";

    mem_core::profiling::set_enabled(false);
    mem_core::profiling::reset();
    let _ = search_full(&store, query, &projects(), &as_of(), 3, "", &cfg).expect("disabled read");
    let off = mem_core::profiling::snapshot();
    assert_eq!(off.embed_query_calls, 0, "disabled profiling records nothing");
    assert_eq!(off.rerank_scored_pairs, 0);
    assert_eq!(off.lexical_bm25_ms, 0.0);
    assert_eq!(off.fusion_ms, 0.0);

    mem_core::profiling::set_enabled(true);
    mem_core::profiling::reset();
    let _ = search_full(&store, query, &projects(), &as_of(), 3, "", &cfg).expect("enabled read");
    let on = mem_core::profiling::snapshot();
    assert!(on.embed_query_calls >= 1, "query embedding counted: {}", on.embed_query_calls);
    assert!(on.embed_query_ms > 0.0, "query embedding timed");
    assert!(on.eligibility_ms >= 0.0);
    assert!(on.lexical_bm25_ms > 0.0, "lexical stage timed");
    assert!(on.dense_scan_ms >= 0.0);
    assert!(on.fusion_ms > 0.0, "fusion stage timed");
    assert!(on.selection_ms > 0.0, "selection stage timed");
    assert!(on.acceptance_ms > 0.0, "acceptance stage timed");
    assert!(on.rerank_scored_pairs >= 3, "rerank pairs counted at the calling-thread boundary: {}", on.rerank_scored_pairs);
    mem_core::profiling::set_enabled(false);
}

/// B4 regression — the precise-window certificate exists ONLY when the wide
/// cascade genuinely ran. An override reranker defines its own scoring
/// semantics (every pair scored exactly), so even a wide top_k>3 read with
/// more candidates than the window must report no window.
#[test]
fn override_reranker_wide_read_reports_no_precise_window() {
    let (_dir, store) = fixture_store("wide-window.db");
    let cfg = RetrievalConfig { top_k: 6, capture_funnel: true, ..RetrievalConfig::default() };
    let (_resp, debug) = search_debug_full(&store, "What is the hardness and density of the zephyr alloy?", &projects(), &as_of(), 6, "", &cfg).expect("wide debug read");
    let funnel = debug.funnel.expect("funnel captured");
    assert!(funnel.rerank_ran, "override reranker still scores candidates");
    assert_eq!(funnel.wide_precise_window, None, "override backend never runs the wide cascade — no window certificate");
}
