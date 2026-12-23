//! Q5 — honest adaptive L3 terminal reason with the cross-encoder disabled:
//! `rerank_used` is false and the satisfied reason is plain "sufficient",
//! never "reranked_sufficient". Own process: the failing reranker override
//! is process-wide and irreversible by design.

use std::sync::Arc;

use mem_core::citation::sha256_hex;
use mem_core::search::adaptive::search_adaptive;
use mem_core::search::RetrievalConfig;
use mem_core::store::Store;
use mem_core::types::{ExecutionTier, ManifestEntry};

struct FailingReranker;
impl mem_core::models::Reranker for FailingReranker {
    fn score_batch(&self, _query: &str, passages: &[String]) -> Option<Vec<f32>> {
        let _ = passages;
        None
    }
    fn identity(&self) -> String {
        "failing-reranker-v1".to_string()
    }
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

fn imp(store: &mut Store, revision: &str, article: &str, text: &str) {
    let e = entry(revision, article, text);
    store.import_snapshot(&e, text.as_bytes()).expect("import");
}

fn configure_models() -> bool {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");
    let configured = |suffix: &str, dir: &str| -> bool {
        match mem_brand::env_var(suffix) {
            Ok(v) if !v.is_empty() => std::path::Path::new(&v).join("model-int8.onnx").exists(),
            _ => {
                std::env::set_var(format!("MEM_{suffix}"), format!("{root}/{dir}"));
                std::path::Path::new(&format!("{root}/{dir}/model-int8.onnx")).exists()
            }
        }
    };
    configured("EMBEDDER_MODEL_DIR", "embedder-model") && configured("QA_VERIFIER_MODEL_DIR", "qa-verifier-model") && mem_core::embed::available()
}

#[test]
fn failing_reranker_reports_plain_sufficient_at_l3() {
    if !configure_models() {
        eprintln!("models unavailable — skipping");
        return;
    }
    mem_core::models::install_reranker(Arc::new(FailingReranker));
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("l3disabled.db")).unwrap();
    imp(&mut store, "r-a", "frag-a", "Priya adopted a rescue greyhound in March.");
    imp(&mut store, "r-b", "frag-b", "The dog settled into the apartment quickly.");
    imp(&mut store, "r-c", "frag-c", "The kennel expanded its intake capacity this year.");
    imp(&mut store, "r-d", "noise-1", "Racing controversies led several states to ban the sport entirely.");
    imp(&mut store, "r-e", "noise-2", "Local volunteers organized a charity run benefiting animal rescues.");
    store.rebuild_index().expect("rebuild");

    let cfg = RetrievalConfig::default();
    let (_resp, trace) = search_adaptive(
        &store,
        "Who adopted the rescue greyhound dog quickly into the apartment kennel household?",
        &["alpha".to_string(), "public".to_string()], "2026-06-01", 3, "", &cfg, ExecutionTier::L4,
    ).expect("search");

    eprintln!("trace: {:?}", trace.steps.iter().map(|s| format!("{}:{:?}:{}", s.tier.as_str(), s.outcome, s.reason)).collect::<Vec<_>>());
    assert!(!trace.rerank_used, "a failing cross-encoder never certifies usage: {trace:?}");
    let terminal_l3 = trace.steps.iter().find(|s| s.tier == ExecutionTier::L3 && s.outcome == mem_core::types::ExecutionOutcome::Satisfied);
    if let Some(step) = terminal_l3 {
        assert_eq!(step.reason, "sufficient", "no reranker → no 'reranked' qualifier: {step:?}");
    } else {
        panic!("scenario must terminate L3-satisfied for the reason assertion: {:?}", trace.steps);
    }
}
