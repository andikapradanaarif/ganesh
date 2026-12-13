//! Isolated process-wide reranker override proof for fact retrieval. The
//! integration-test process boundary prevents the mock from contaminating the
//! library unit tests.

use std::sync::{Arc, Mutex};

use ganesh_core::citation::sha256_hex;
use ganesh_core::facts::{search_facts, sha256_span_prefix, upsert_fact, FactSupportInput, FactWriteSpec};
use ganesh_core::store::Store;
use ganesh_core::types::ManifestEntry;

#[derive(Default)]
struct CaptureReranker {
    inputs: Mutex<Vec<String>>,
}

impl ganesh_core::models::Reranker for CaptureReranker {
    fn score_batch(&self, _query: &str, passages: &[String]) -> Option<Vec<f32>> {
        self.inputs.lock().unwrap().extend(passages.iter().cloned());
        Some(vec![0.0; passages.len()])
    }
    fn identity(&self) -> String {
        "capture-fact-reranker".to_string()
    }
}

fn entry(revision: &str) -> ManifestEntry {
    ManifestEntry {
        article_id: revision.into(), title: revision.into(), pageid: 0, revision: revision.into(),
        revision_url: String::new(), publisher: "t".into(), url: String::new(), license: "CC0".into(),
        license_url: String::new(), permission: "t".into(), retrieved: String::new(),
        bytes: 0, sha256: String::new(), file: String::new(), family: String::new(),
        effective_from: None, effective_until: None, occurred_at: Some("2026-01-01".into()),
        author: "a".into(), source_type: "rfc".into(), project: "alpha".into(),
        scope: String::new(), authority: 0, supersedes: None, supersede_mode: String::new(),
        claim_key: String::new(), audience: String::new(), supports: vec![],
    }
}

fn import_one(store: &mut Store, revision: &str, text: &str) {
    let mut e = entry(revision);
    e.sha256 = sha256_hex(text.as_bytes());
    e.bytes = text.len() as u64;
    store.import_snapshot(&e, text.as_bytes()).unwrap();
}

fn fact(key: &str, revision: &str, object: &str) -> FactWriteSpec {
    let text = format!("Alice uses {object}.");
    let passage_id = format!("{revision}#p1");
    let start = text.find(object).unwrap();
    FactWriteSpec {
        idempotency_key: key.into(), project: "alpha".into(), scope: String::new(),
        subject: "Alice".into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: "uses".into(), object_text: object.into(), object_entity: None,
        object_entity_aliases: vec![], slot_cardinality: "multi".into(),
        valid_from: Some("2026-01-01".into()), authority: 0, extractor_id: "test".into(),
        tags: Vec::new(),
        fact_semantics: String::new(),
        supports: vec![FactSupportInput {
            passage_id,
            span_start: start,
            span_end: start + object.len(),
            span_digest: sha256_span_prefix(&text.as_bytes()[start..start + object.len()]),
        }],
        support_groups: vec![],
    }
}

#[test]
fn fact_rerank_uses_top_scored_candidates_and_canonical_entity_names() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("facts.db")).unwrap();

    // k1 hashes after all 32 filler keys in fact_id order. Its object is the
    // only exact query match, so score ordering must put it inside the top 20
    // even though raw fact_id ordering would exclude it as row 33.
    let low_keys = [
        "k19","k30","k40","k48","k79","k85","k91","k122","k150","k166","k167","k197",
        "k198","k208","k216","k244","k246","k249","k251","k257","k267","k278","k297","k306",
        "k331","k334","k340","k341","k347","k352","k364","k366",
    ];
    for (i, key) in low_keys.iter().enumerate() {
        let object = format!("noise{i}");
        let rev = format!("r{i}");
        let text = format!("Alice uses {object}.");
        import_one(&mut store, &rev, &text);
        upsert_fact(&mut store, &fact(key, &rev, &object)).unwrap();
    }
    import_one(&mut store, "rtarget", "Alice uses zzztokentarget.");
    upsert_fact(&mut store, &fact("k1", "rtarget", "zzztokentarget")).unwrap();

    let mock = Arc::new(CaptureReranker::default());
    ganesh_core::models::install_reranker(mock.clone());
    let projects = vec!["alpha".to_string()];
    let out = search_facts(&store, &projects, "What zzztokentarget does Alice use?", "2026-01-15", "", false, 5).unwrap();
    assert_eq!(out.status, "ok");

    let inputs = mock.inputs.lock().unwrap();
    assert_eq!(inputs.len(), 20, "reranker must receive exactly the top-20 scored fact candidates");
    assert!(inputs[0].contains("zzztokentarget"), "highest-scored fact must be present despite its late fact_id; inputs: {:?}", &inputs[..3]);
    assert!(inputs.iter().all(|s| s.starts_with("Alice uses ")), "reranker inputs must use canonical subject names, not opaque entity ids: {:?}", &inputs[..3]);
    assert!(!inputs.iter().any(|s| s.starts_with("ent-")), "opaque entity id leaked into reranker input");
}
