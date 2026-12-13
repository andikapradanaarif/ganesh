use ganesh_core::facts::{sha256_span_prefix, upsert_fact, FactSupportInput, FactWriteSpec};
use ganesh_core::models::Embedder;
use ganesh_core::store::{test_single_fact_embedding, Store};
use ganesh_core::types::ManifestEntry;
use rusqlite::Connection;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

struct RecordingEmbedder {
    available: AtomicBool,
    texts: Mutex<Vec<String>>,
}

// The model override is process-wide in this integration test binary.
static MODEL_LOCK: Mutex<()> = Mutex::new(());

impl Embedder for RecordingEmbedder {
    fn dim(&self) -> usize {
        3
    }

    fn embed_batch(&self, texts: &[String]) -> Option<Vec<Vec<f32>>> {
        if !self.available.load(Ordering::SeqCst) {
            return None;
        }
        self.texts.lock().unwrap().extend(texts.iter().cloned());
        Some(texts.iter().map(|text| {
            if text.contains("Sony") { vec![1., 0., 0.] }
            else if text.contains("snack") { vec![0., 1., 0.] }
            else { vec![1.0, 2.0, 3.0] }
        }).collect())
    }

    fn embed_query(&self, _query: &str) -> Option<Vec<f32>> {
        Some(vec![1., 0., 0.])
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
    let _guard = MODEL_LOCK.lock().unwrap();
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

#[test]
fn legacy_duplicate_cannot_certify_an_untouched_vector() {
    let _guard = MODEL_LOCK.lock().unwrap();
    let backend = Arc::new(RecordingEmbedder { available: AtomicBool::new(true), texts: Mutex::default() });
    ganesh_core::models::install_embedder(backend.clone());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.db");
    let mut store = Store::open(&path).unwrap();
    let text = "Alice lives in Paris.";
    let mut e = entry("legacy");
    e.sha256 = ganesh_core::citation::sha256_hex(text.as_bytes());
    e.bytes = text.len() as u64;
    store.import_snapshot(&e, text.as_bytes()).unwrap();
    let passages = ganesh_core::store::revision_passages(&store, "legacy");
    let mut spec = write_spec("first", &[], &passages[0].0, &passages[0].2);
    upsert_fact(&mut store, &spec).unwrap();
    let conn = Connection::open(path).unwrap();
    assert_eq!(conn.execute("DELETE FROM kv_meta WHERE key='fact_embed_text'", []).unwrap(), 1);
    backend.texts.lock().unwrap().clear();
    spec.idempotency_key = "second".into();
    assert_eq!(upsert_fact(&mut store, &spec).unwrap().status, "merged");
    assert!(backend.texts.lock().unwrap().is_empty());
    assert_eq!(conn.query_row("SELECT count(*) FROM kv_meta WHERE key='fact_embed_text'", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
}

#[test]
fn domain_tools_survive_preference_crowding() {
    let _guard = MODEL_LOCK.lock().unwrap();
    ganesh_core::models::install_embedder(Arc::new(RecordingEmbedder { available: AtomicBool::new(true), texts: Mutex::default() }));
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("tools.db")).unwrap();
    let text = "Alice lives in Paris.";
    let mut e = entry("tools");
    e.sha256 = ganesh_core::citation::sha256_hex(text.as_bytes());
    e.bytes = text.len() as u64;
    store.import_snapshot(&e, text.as_bytes()).unwrap();
    let passages = ganesh_core::store::revision_passages(&store, "tools");
    let mut spec = write_spec("tools", &[], &passages[0].0, &passages[0].2);
    spec.subject = "User".into();
    spec.slot_cardinality = "multi".into();
    let gear = ["Sony A7R IV camera", "Sony 24-70mm f/2.8 lens"];
    for i in 0..27 {
        spec.idempotency_key = format!("item-{i}");
        spec.predicate = if i < 25 { "prefers" } else { "uses_tool" }.into();
        spec.object_text = if i < 25 { format!("can you offer some snack {i} that would suit my taste") } else { gear[i - 25].into() };
        upsert_fact(&mut store, &spec).unwrap();
    }
    let query = "Can you suggest accessories for my photography setup?";
    let result = ganesh_core::facts::search_facts(&store, &["alpha".into()], query, "2026-01-02", "", false, 14).unwrap();
    for item in gear {
        assert!(result.facts.iter().any(|f| f.object == item));
    }
    let profile = ganesh_core::facts::profile::build_entity_profiles(&store, &["alpha".into()],
        "Can you suggest some accessories that would complement my photography setup?", "2026-01-02", "", false, 2).unwrap();
    let items: Vec<_> = profile.entity_profiles[0].categories.iter().flat_map(|c| &c.items).collect();
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|item| gear.contains(&item.object.as_str()) && !item.fact_id.is_empty()));
}

#[test]
fn cold_episode_embeds_only_canonical_text_after_500_occurrences() {
    let _guard = MODEL_LOCK.lock().unwrap();
    let backend = Arc::new(RecordingEmbedder { available: AtomicBool::new(true), texts: Mutex::default() });
    ganesh_core::models::install_embedder(backend.clone());
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("episodes.db")).unwrap();
    let text = "Alice lives in Paris.";
    let mut e = entry("episodes");
    e.sha256 = ganesh_core::citation::sha256_hex(text.as_bytes());
    e.bytes = text.len() as u64;
    store.import_snapshot(&e, text.as_bytes()).unwrap();
    let passages = ganesh_core::store::revision_passages(&store, "episodes");
    let mut spec = write_spec("episode", &[], &passages[0].0, &passages[0].2);
    spec.slot_cardinality = "multi".into();
    spec.fact_semantics = "episode".into();
    spec.predicate = "visited".into();
    for i in 0..=500 {
        spec.idempotency_key = format!("visit-{i}");
        spec.valid_from = Some(format!("2026-01-01T00:{:02}:{:02}Z", i / 60, i % 60));
        spec.object_text = format!("Paris {i}");
        if i == 500 { backend.texts.lock().unwrap().clear(); }
        assert_eq!(upsert_fact(&mut store, &spec).unwrap().status, "inserted");
    }
    assert_eq!(*backend.texts.lock().unwrap(), ["Alice visited Paris 500 []"]);
}

/// Embedder whose geometry makes the withdrawn tag the ONLY dense bridge:
/// any text containing "zebra" embeds parallel to a "zebra" query, everything
/// else is orthogonal. If the stored union vector were ever reused after
/// revocation, the fact would be recalled with cosine 1.0; the caller-visible
/// recompute is orthogonal and contributes nothing.
struct RevocationEmbedder {
    texts: Mutex<Vec<String>>,
}

impl Embedder for RevocationEmbedder {
    fn dim(&self) -> usize {
        3
    }

    fn embed_batch(&self, texts: &[String]) -> Option<Vec<Vec<f32>>> {
        self.texts.lock().unwrap().extend(texts.iter().cloned());
        Some(
            texts
                .iter()
                .map(|text| if text.contains("zebra") { vec![1., 0., 0.] } else { vec![0., 1., 0.] })
                .collect(),
        )
    }

    fn embed_query(&self, query: &str) -> Option<Vec<f32>> {
        Some(if query.contains("zebra") { vec![1., 0., 0.] } else { vec![0., 0., 1.] })
    }

    fn identity(&self) -> String {
        "revocation-embedder-v1".to_string()
    }
}

#[test]
fn revoked_tag_never_pulls_fact_through_stale_dense_union_vector() {
    let _guard = MODEL_LOCK.lock().unwrap();
    let backend = Arc::new(RevocationEmbedder { texts: Mutex::default() });
    ganesh_core::models::install_embedder(backend.clone());
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("revoke.db")).unwrap();
    let text = "Alice lives in Paris.";
    for rev in ["rev-a", "rev-b"] {
        let mut e = entry(rev);
        e.sha256 = ganesh_core::citation::sha256_hex(text.as_bytes());
        e.bytes = text.len() as u64;
        store.import_snapshot(&e, text.as_bytes()).unwrap();
    }
    let pa = ganesh_core::store::revision_passages(&store, "rev-a");
    let pb = ganesh_core::store::revision_passages(&store, "rev-b");
    upsert_fact(&mut store, &write_spec("rz-a", &["sports"], &pa[0].0, &pa[0].2)).unwrap();
    assert_eq!(upsert_fact(&mut store, &write_spec("rz-b", &["zebra"], &pb[0].0, &pb[0].2)).unwrap().status, "merged");

    // Control: while both revisions are eligible the union vector legitimately
    // recalls the fact for the tag query.
    let before = ganesh_core::facts::search_facts(&store, &["alpha".into()], "zebra", "2026-02-01", "", false, 5).unwrap();
    assert_eq!(before.facts.len(), 1, "eligible tag bridge must recall before revocation: {before:?}");

    ganesh_core::store::revoke(&store, "rev-b", "alpha").unwrap();
    backend.texts.lock().unwrap().clear();
    let after = ganesh_core::facts::search_facts(&store, &["alpha".into()], "zebra", "2026-02-01", "", false, 5).unwrap();
    assert_eq!(after.status, "insufficient_context");
    assert!(after.facts.is_empty(), "revoked tag leaked through dense recall: {after:?}");
    // The stored union vector embeds parallel to the query (cosine 1.0), so
    // this empty result is impossible unless the read path recomputed the
    // caller-visible vector. Prove that recompute happened over exactly the
    // visible projection: "sports" present, "zebra" absent.
    let embedded: Vec<String> = backend.texts.lock().unwrap().clone();
    assert!(
        embedded.iter().any(|t| t.contains("sports") && !t.contains("zebra") && t.starts_with("Alice lives in Paris")),
        "read path must embed the caller-visible semantic text on the fly; saw {embedded:?}"
    );

    let sports = ganesh_core::facts::search_facts(&store, &["alpha".into()], "sports", "2026-02-01", "", false, 5).unwrap();
    assert_eq!(sports.facts.len(), 1);
    assert_eq!(sports.facts[0].tags, vec!["sports"]);
}
