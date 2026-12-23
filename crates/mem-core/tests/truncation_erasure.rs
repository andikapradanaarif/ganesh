//! Q1 — write-side truncation-erasure guard end-to-end through the real
//! process-local embedder. Own process: the guard only inspects the LOCAL
//! model's preprocessing (override backends bypass it by design), so no
//! override may ever be installed here.

use mem_core::citation::sha256_hex;
use mem_core::facts::{sha256_span_prefix, upsert_fact, FactSupportInput, FactWriteSpec};
use mem_core::store::Store;
use mem_core::types::ManifestEntry;

fn entry(revision: &str, text: &str) -> ManifestEntry {
    ManifestEntry {
        article_id: revision.into(), title: "t".into(), pageid: 0, revision: revision.into(),
        revision_url: String::new(), publisher: "t".into(), url: String::new(), license: "CC0".into(),
        license_url: String::new(), permission: "t".into(), retrieved: String::new(),
        bytes: text.len() as u64, sha256: sha256_hex(text.as_bytes()), file: String::new(),
        family: String::new(), effective_from: None, effective_until: None,
        occurred_at: Some("2026-01-01".into()), author: "a".into(), source_type: "log".into(),
        project: "alpha".into(), scope: String::new(), authority: 0, supersedes: None,
        supersede_mode: String::new(), claim_key: String::new(), audience: String::new(), supports: vec![],
    }
}

fn spec(key: &str, object: &str, passage_id: &str, text: &str) -> FactWriteSpec {
    let needle = "Alice lives in Paris";
    let start = text.find(needle).unwrap();
    FactWriteSpec {
        idempotency_key: key.into(), project: "alpha".into(), scope: String::new(),
        subject: "Alice".into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: "enjoys".into(), object_text: object.into(), object_entity: None,
        object_entity_aliases: vec![], slot_cardinality: "multi".into(),
        valid_from: Some("2026-01-01".into()), authority: 0, extractor_id: "test".into(),
        tags: vec![], fact_semantics: String::new(),
        supports: vec![FactSupportInput {
            passage_id: passage_id.into(),
            span_start: start,
            span_end: start + needle.len(),
            span_digest: sha256_span_prefix(&text.as_bytes()[start..start + needle.len()]),
        }],
        support_groups: vec![],
    }
}

fn model_present() -> bool {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");
    if mem_brand::env_var("EMBEDDER_MODEL_DIR").is_err() {
        std::env::set_var("MEM_EMBEDDER_MODEL_DIR", format!("{root}/embedder-model"));
    }
    mem_core::embed::available()
}

#[test]
fn truncation_colliding_objects_never_merge_but_paraphrases_do() {
    if !model_present() {
        eprintln!("embedder fixture unavailable — skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("erasure.db")).unwrap();
    let text = "Alice lives in Paris. She fills her days with many hobbies and projects.";
    let e = entry("erasure-r1", text);
    store.import_snapshot(&e, text.as_bytes()).unwrap();
    store.rebuild_index().unwrap();
    let passages = mem_core::store::revision_passages(&store, "erasure-r1");
    let pid = passages[0].0.clone();
    let ptext = passages[0].2.clone();

    // Two objects sharing far more than the 384-word pre-clip prefix and
    // differing ONLY beyond the truncation horizon: their encodings collide
    // exactly, so their embeddings are identical BY ARTIFACT — cosine 1.0
    // without any semantic equivalence. Non-vacuity: verify the collapse is
    // real (the guard is the only thing preventing the merge).
    let shared: String = std::iter::repeat_n("the quick brown fox jumps over the lazy dog ", 45).collect();
    let obj_a = format!("{shared}violin sonata practice");
    let obj_b = format!("{shared}sailboat engine repair");
    assert_eq!(obj_a.split_whitespace().count(), obj_b.split_whitespace().count());
    assert!(obj_a.split_whitespace().count() > 384, "objects must exceed the pre-clip horizon");
    let probe = mem_core::embed::embed_batch(&[obj_a.clone(), obj_b.clone()]).expect("embedder active");
    let collapse = mem_core::embed::dot(&probe[0], &probe[1]);
    assert!(collapse >= 0.999, "non-vacuity: the truncated encodings genuinely collide (cosine {collapse})");

    assert_eq!(upsert_fact(&mut store, &spec("fact-a", &obj_a, &pid, &ptext)).unwrap().status, "inserted");
    // THE regression: without the erasure guard this write merges into
    // fact-a because the vectors are bit-identical.
    assert_eq!(
        upsert_fact(&mut store, &spec("fact-b", &obj_b, &pid, &ptext)).unwrap().status,
        "inserted",
        "truncation-colliding objects must NEVER merge into one durable fact"
    );

    // Control: ordinary short paraphrases still merge cleanly through the
    // vector path (cosine ~0.98 for these), proving the guard does not
    // disable legitimate semantic dedup.
    assert_eq!(upsert_fact(&mut store, &spec("fact-c", "playing violin", &pid, &ptext)).unwrap().status, "inserted");
    assert_eq!(
        upsert_fact(&mut store, &spec("fact-d", "violin playing", &pid, &ptext)).unwrap().status,
        "merged",
        "short paraphrases still merge through the healthy vector path"
    );
}
