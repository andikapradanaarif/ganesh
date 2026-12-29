//! F4 regression: typed dense-execution status on the retrieval funnel.
//! Separate process because embedder overrides are process-global. Seeds a
//! store under one embedding identity, then searches under a DIFFERENT
//! identity — the dense scan must report `ModelMismatch` (never `Executed`),
//! with `dense_ran` honestly false, while a same-identity control reports
//! `Executed` with `dense_ran` true.

use std::sync::Arc;

use mem_core::citation::sha256_hex;
use mem_core::search::{search_debug, DenseExecution, RetrievalConfig};
use mem_core::store::Store;
use mem_core::types::ManifestEntry;

struct TaggedEmbedder {
    id: String,
}

impl mem_core::models::Embedder for TaggedEmbedder {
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
        self.id.clone()
    }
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

#[test]
fn model_mismatch_reports_typed_status_and_honest_dense_ran() {
    // Seed and embed the store under model-alpha.
    mem_core::models::install_embedder(Arc::new(TaggedEmbedder { id: "model-alpha".to_string() }));
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("mismatch.db")).unwrap();
    let text = "Zephyr alloy hardness measured 42 units in the annealed state. The lattice structure remained stable.";
    let e = entry("rev-a", text);
    store.import_snapshot(&e, text.as_bytes()).expect("import");
    store.rebuild_index().expect("rebuild");

    let cfg = RetrievalConfig::default();
    // Control: same identity — the scan genuinely executes.
    let (_resp, dbg) = search_debug(&store, "Zephyr alloy hardness", "tester", &cfg).expect("search");
    let funnel = dbg.funnel.expect("funnel captured");
    assert_eq!(funnel.dense_execution, DenseExecution::Executed, "same-identity control must execute: {:?}", funnel.dense_execution);
    assert!(funnel.dense_ran, "dense_ran is exactly synchronized with Executed");
    assert!(!funnel.dense_ids.is_empty(), "control scan finds the embedded passage");

    // Swap the backend identity BEFORE any migration: the store still
    // certifies model-alpha's vector space, so the dense scan must refuse to
    // run — and say exactly why.
    mem_core::models::install_embedder(Arc::new(TaggedEmbedder { id: "model-beta".to_string() }));
    let (_resp2, dbg2) = search_debug(&store, "Zephyr alloy hardness", "tester", &cfg).expect("search");
    let funnel2 = dbg2.funnel.expect("funnel captured");
    assert_eq!(
        funnel2.dense_execution,
        DenseExecution::ModelMismatch,
        "post-swap scan must report the mismatch, not a silent skip: {:?}",
        funnel2.dense_execution
    );
    assert!(!funnel2.dense_ran, "a mismatched store never scanned anything — dense_ran must be false");
    assert!(funnel2.dense_ids.is_empty(), "no dense neighbors can come from a scan that never ran");
}
