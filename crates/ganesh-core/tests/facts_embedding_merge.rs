use ganesh_core::facts::{sha256_span_prefix, upsert_fact, FactSupportInput, FactWriteSpec};
use ganesh_core::models::Embedder;
use ganesh_core::store::{test_single_fact_embedding, Store};
use ganesh_core::types::ManifestEntry;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

struct RecordingEmbedder {
    available: AtomicBool,
    texts: Mutex<Vec<String>>,
}

impl Embedder for RecordingEmbedder {
    fn dim(&self) -> usize {
        3
    }

    fn embed_batch(&self, texts: &[String]) -> Option<Vec<Vec<f32>>> {
        if !self.available.load(Ordering::SeqCst) {
            return None;
        }
        self.texts.lock().unwrap().extend(texts.iter().cloned());
        Some(texts.iter().map(|_| vec![1.0, 2.0, 3.0]).collect())
    }

    fn embed_query(&self, _query: &str) -> Option<Vec<f32>> {
        Some(vec![1.0, 2.0, 3.0])
    }

    fn identity(&self) -> String {
        "merge-recording-embedder-v1".to_string()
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

fn write_spec(key: &str, tags: &[&str], passage_id: &str, text: &str) -> FactWriteSpec {
    let needle = "Alice lives in Paris";
    let start = text.find(needle).unwrap();
    FactWriteSpec {
        idempotency_key: key.into(), project: "alpha".into(), scope: String::new(),
        subject: "Alice".into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: "lives_in".into(), object_text: "Paris".into(), object_entity: None,
        object_entity_aliases: vec![], slot_cardinality: "single".into(),
        valid_from: Some("2026-01-01".into()), authority: 0, extractor_id: "test".into(),
        tags: tags.iter().map(|t| (*t).to_string()).collect(),
        fact_semantics: String::new(),
        supports: vec![FactSupportInput {
            passage_id: passage_id.into(),
            span_start: start,
            span_end: start + needle.len(),
            span_digest: sha256_span_prefix(&text.as_bytes()[start..start + needle.len()]),
        }],
    }
}

#[test]
fn tag_merge_embeds_post_merge_text_and_unavailable_inference_nulls_vector() {
    let backend = Arc::new(RecordingEmbedder { available: AtomicBool::new(true), texts: Mutex::new(Vec::new()) });
    ganesh_core::models::install_embedder(backend.clone());
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("facts.db")).unwrap();
    let text = "Alice lives in Paris.";
    let mut e = entry("merge-emb-r");
    e.sha256 = ganesh_core::citation::sha256_hex(text.as_bytes());
    e.bytes = text.len() as u64;
    store.import_snapshot(&e, text.as_bytes()).unwrap();
    let passages = ganesh_core::store::revision_passages(&store, "merge-emb-r");
    let (passage_id, passage_text) = (&passages[0].0, &passages[0].2);

    upsert_fact(&mut store, &write_spec("merge-base", &["exercise"], passage_id, passage_text)).unwrap();
    let first_merge = write_spec("merge-health", &["health"], passage_id, passage_text);
    assert_eq!(upsert_fact(&mut store, &first_merge).unwrap().status, "merged");
    {
        let texts = backend.texts.lock().unwrap();
        assert!(
            texts.iter().any(|text| text.contains("exercise") && text.contains("health")),
            "post-merge embedding input must contain the union of old and new tags; saw {texts:?}"
        );
    }
    assert_eq!(test_single_fact_embedding(&store).as_deref(), Some(&[0, 0, 128, 63, 0, 0, 0, 64, 0, 0, 64, 64][..]));

    let food_merge = write_spec("merge-food", &["food"], passage_id, passage_text);
    assert_eq!(upsert_fact(&mut store, &food_merge).unwrap().status, "merged");
    let merge_text = {
        let texts = backend.texts.lock().unwrap();
        texts.iter()
            .filter(|text| text.starts_with("Alice lives in Paris") && text.contains("exercise") && text.contains("food") && text.contains("health"))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(merge_text.len(), 1, "duplicate merge must embed exactly one canonical post-merge fact text; saw {merge_text:?}");

    backend.available.store(false, Ordering::SeqCst);
    let unavailable_merge = write_spec("merge-pets", &["pets"], passage_id, passage_text);
    assert_eq!(upsert_fact(&mut store, &unavailable_merge).unwrap().status, "merged");
    assert_eq!(test_single_fact_embedding(&store), None, "failed inference must retire the stale pre-merge embedding");

    backend.available.store(true, Ordering::SeqCst);
    backend.texts.lock().unwrap().clear();
    store.rebuild_index().unwrap();
    let rebuild_text = {
        let texts = backend.texts.lock().unwrap();
        texts.iter()
            .filter(|text| text.starts_with("Alice lives in Paris") && text.contains('['))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(rebuild_text.len(), 1, "rebuild must embed exactly one canonical fact text; saw {rebuild_text:?}");

    let dir2 = tempfile::tempdir().unwrap();
    let mut fresh = Store::open(&dir2.path().join("facts.db")).unwrap();
    fresh.import_snapshot(&e, text.as_bytes()).unwrap();
    let passages2 = ganesh_core::store::revision_passages(&fresh, "merge-emb-r");
    let (passage_id2, passage_text2) = (&passages2[0].0, &passages2[0].2);
    backend.texts.lock().unwrap().clear();
    upsert_fact(&mut fresh, &write_spec("fresh-all-tags", &["exercise", "food", "health", "pets"], passage_id2, passage_text2)).unwrap();
    let initial_text = {
        let texts = backend.texts.lock().unwrap();
        texts.iter()
            .filter(|text| text.starts_with("Alice lives in Paris") && text.contains('['))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(initial_text.len(), 1, "initial insert must embed exactly one canonical fact text; saw {initial_text:?}");
    assert_eq!(initial_text[0], rebuild_text[0], "initial insert and rebuild must use the identical canonical semantic string byte-for-byte");
    assert!(initial_text[0].contains("exercise") && initial_text[0].contains("food") && initial_text[0].contains("health") && initial_text[0].contains("pets"));

    let dir3 = tempfile::tempdir().unwrap();
    let mut merge_shape = Store::open(&dir3.path().join("facts.db")).unwrap();
    merge_shape.import_snapshot(&e, text.as_bytes()).unwrap();
    let passages3 = ganesh_core::store::revision_passages(&merge_shape, "merge-emb-r");
    let (passage_id3, passage_text3) = (&passages3[0].0, &passages3[0].2);
    backend.texts.lock().unwrap().clear();
    upsert_fact(&mut merge_shape, &write_spec("fresh-merge-shape", &["exercise", "food", "health"], passage_id3, passage_text3)).unwrap();
    let initial_merge_shape = {
        let texts = backend.texts.lock().unwrap();
        texts.iter()
            .filter(|text| text.starts_with("Alice lives in Paris") && text.contains('['))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(initial_merge_shape.len(), 1);
    assert_eq!(initial_merge_shape[0], merge_text[0], "initial insert and duplicate merge must use the identical canonical semantic string byte-for-byte");
}
