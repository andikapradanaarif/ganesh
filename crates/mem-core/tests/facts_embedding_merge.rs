use mem_core::facts::{sha256_span_prefix, upsert_fact, FactSupportInput, FactWriteSpec};
use mem_core::models::Embedder;
use mem_core::store::{test_single_fact_embedding, Store};
use mem_core::types::ManifestEntry;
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
            else { vec![0.2672612, 0.5345225, 0.8017837] } // [1,2,3]/sqrt(14): unit-length, distinct from both basis vectors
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
        support_groups: vec![],
    }
}

#[test]
fn tag_merge_embeds_post_merge_text_and_unavailable_inference_nulls_vector() {
    let _guard = MODEL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let backend = Arc::new(RecordingEmbedder { available: AtomicBool::new(true), texts: Mutex::new(Vec::new()) });
    mem_core::models::install_embedder(backend.clone());
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("facts.db")).unwrap();
    let text = "Alice lives in Paris.";
    let mut e = entry("merge-emb-r");
    e.sha256 = mem_core::citation::sha256_hex(text.as_bytes());
    e.bytes = text.len() as u64;
    store.import_snapshot(&e, text.as_bytes()).unwrap();
    let passages = mem_core::store::revision_passages(&store, "merge-emb-r");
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
    assert_eq!(test_single_fact_embedding(&store).as_deref(), Some(&[118, 214, 136, 62, 119, 214, 8, 63, 178, 65, 77, 63][..]), "stored bytes are the unit-normalized [1,2,3]/sqrt(14) vector");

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
    let passages2 = mem_core::store::revision_passages(&fresh, "merge-emb-r");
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
    let passages3 = mem_core::store::revision_passages(&merge_shape, "merge-emb-r");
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
    let _guard = MODEL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let backend = Arc::new(RecordingEmbedder { available: AtomicBool::new(true), texts: Mutex::default() });
    mem_core::models::install_embedder(backend.clone());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.db");
    let mut store = Store::open(&path).unwrap();
    let text = "Alice lives in Paris.";
    let mut e = entry("legacy");
    e.sha256 = mem_core::citation::sha256_hex(text.as_bytes());
    e.bytes = text.len() as u64;
    store.import_snapshot(&e, text.as_bytes()).unwrap();
    let passages = mem_core::store::revision_passages(&store, "legacy");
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
    let _guard = MODEL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    mem_core::models::install_embedder(Arc::new(RecordingEmbedder { available: AtomicBool::new(true), texts: Mutex::default() }));
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("tools.db")).unwrap();
    let text = "Alice lives in Paris.";
    let mut e = entry("tools");
    e.sha256 = mem_core::citation::sha256_hex(text.as_bytes());
    e.bytes = text.len() as u64;
    store.import_snapshot(&e, text.as_bytes()).unwrap();
    let passages = mem_core::store::revision_passages(&store, "tools");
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
    let result = mem_core::facts::search_facts(&store, &["alpha".into()], query, "2026-01-02", "", false, 14).unwrap();
    for item in gear {
        assert!(result.facts.iter().any(|f| f.object == item));
    }
    let profile = mem_core::facts::profile::build_entity_profiles(&store, &["alpha".into()],
        "Can you suggest some accessories that would complement my photography setup?", "2026-01-02", "", false, 2).unwrap();
    let items: Vec<_> = profile.entity_profiles[0].categories.iter().flat_map(|c| &c.items).collect();
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|item| gear.contains(&item.object.as_str()) && !item.fact_id.is_empty()));
}

#[test]
fn cold_episode_embeds_only_canonical_text_after_500_occurrences() {
    let _guard = MODEL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let backend = Arc::new(RecordingEmbedder { available: AtomicBool::new(true), texts: Mutex::default() });
    mem_core::models::install_embedder(backend.clone());
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("episodes.db")).unwrap();
    let text = "Alice lives in Paris.";
    let mut e = entry("episodes");
    e.sha256 = mem_core::citation::sha256_hex(text.as_bytes());
    e.bytes = text.len() as u64;
    store.import_snapshot(&e, text.as_bytes()).unwrap();
    let passages = mem_core::store::revision_passages(&store, "episodes");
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
    let _guard = MODEL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let backend = Arc::new(RevocationEmbedder { texts: Mutex::default() });
    mem_core::models::install_embedder(backend.clone());
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("revoke.db")).unwrap();
    let text = "Alice lives in Paris.";
    for rev in ["rev-a", "rev-b"] {
        let mut e = entry(rev);
        e.sha256 = mem_core::citation::sha256_hex(text.as_bytes());
        e.bytes = text.len() as u64;
        store.import_snapshot(&e, text.as_bytes()).unwrap();
    }
    let pa = mem_core::store::revision_passages(&store, "rev-a");
    let pb = mem_core::store::revision_passages(&store, "rev-b");
    upsert_fact(&mut store, &write_spec("rz-a", &["sports"], &pa[0].0, &pa[0].2)).unwrap();
    assert_eq!(upsert_fact(&mut store, &write_spec("rz-b", &["zebra"], &pb[0].0, &pb[0].2)).unwrap().status, "merged");

    // Control: while both revisions are eligible the union vector legitimately
    // recalls the fact for the tag query.
    let before = mem_core::facts::search_facts(&store, &["alpha".into()], "zebra", "2026-02-01", "", false, 5).unwrap();
    assert_eq!(before.facts.len(), 1, "eligible tag bridge must recall before revocation: {before:?}");

    mem_core::store::revoke(&store, "rev-b", "alpha").unwrap();
    backend.texts.lock().unwrap().clear();
    let after = mem_core::facts::search_facts(&store, &["alpha".into()], "zebra", "2026-02-01", "", false, 5).unwrap();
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

    let sports = mem_core::facts::search_facts(&store, &["alpha".into()], "sports", "2026-02-01", "", false, 5).unwrap();
    assert_eq!(sports.facts.len(), 1);
    assert_eq!(sports.facts[0].tags, vec!["sports"]);
}


// ---- Projected visible-embedding cache (E4/E10) ----

struct ProjectedCacheEmbedder {
    identity: String,
    available: AtomicBool,
    texts: Mutex<Vec<String>>,
    batches: Mutex<usize>,
}

impl Embedder for ProjectedCacheEmbedder {
    fn dim(&self) -> usize {
        3
    }

    fn embed_batch(&self, texts: &[String]) -> Option<Vec<Vec<f32>>> {
        if !self.available.load(Ordering::SeqCst) {
            return None;
        }
        *self.batches.lock().unwrap() += 1;
        self.texts.lock().unwrap().extend(texts.iter().cloned());
        Some(texts.iter().map(|text| if text.contains("zebra") { vec![1., 0., 0.] } else { vec![0., 1., 0.] }).collect())
    }

    fn embed_query(&self, query: &str) -> Option<Vec<f32>> {
        Some(if query.contains("zebra") { vec![1., 0., 0.] } else { vec![0., 0., 1.] })
    }

    fn identity(&self) -> String {
        self.identity.clone()
    }
}

fn projected_fixture(store: &mut Store, tag_a: &str, tag_b: &str, key_prefix: &str) {
    let text = "Alice lives in Paris.";
    for rev in ["pc-a", "pc-b"] {
        let mut e = entry(rev);
        e.sha256 = mem_core::citation::sha256_hex(text.as_bytes());
        e.bytes = text.len() as u64;
        store.import_snapshot(&e, text.as_bytes()).unwrap();
    }
    let pa = mem_core::store::revision_passages(store, "pc-a");
    let pb = mem_core::store::revision_passages(store, "pc-b");
    let mut sa = write_spec(&format!("{key_prefix}-a"), &[tag_a], &pa[0].0, &pa[0].2);
    sa.valid_from = Some("2026-01-01".into());
    upsert_fact(store, &sa).unwrap();
    let sb = write_spec(&format!("{key_prefix}-b"), &[tag_b], &pb[0].0, &pb[0].2);
    assert_eq!(upsert_fact(store, &sb).unwrap().status, "merged");
}

#[test]
fn projected_visible_embedding_is_computed_once_then_cached_across_queries() {
    let _guard = MODEL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let backend = Arc::new(ProjectedCacheEmbedder {
        identity: "projected-cache-v1".into(),
        available: AtomicBool::new(true),
        texts: Mutex::default(),
        batches: Mutex::default(),
    });
    mem_core::models::install_embedder(backend.clone());
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("pc.db")).unwrap();
    projected_fixture(&mut store, "cachealpha", "cachebeta", "pc");
    mem_core::store::revoke(&store, "pc-b", "alpha").unwrap();

    backend.texts.lock().unwrap().clear();
    *backend.batches.lock().unwrap() = 0;
    // (a) First post-revocation search embeds the projected visible text once:
    // the surviving tag projection only, never the withdrawn union.
    let first = mem_core::facts::search_facts(&store, &["alpha".into()], "zebra", "2026-02-01", "", false, 5).unwrap();
    let _ = first;
    let embedded: Vec<String> = backend.texts.lock().unwrap().clone();
    let projected: Vec<&String> = embedded.iter().filter(|t| t.starts_with("Alice lives in Paris")).collect();
    assert_eq!(projected.len(), 1, "exactly one projected embedding expected; saw {embedded:?}");
    assert!(projected[0].contains("cachealpha") && !projected[0].contains("cachebeta"),
        "projection must carry only visible tags: {:?}", projected[0]);

    // (b) A second identical search and a different query over the same
    // visible projection execute zero additional projected-fact embed calls.
    // (The query planner's fixed intent exemplars legitimately re-embed per
    // query through a separate path; only fact-projection texts are counted.)
    backend.texts.lock().unwrap().clear();
    let again = mem_core::facts::search_facts(&store, &["alpha".into()], "zebra", "2026-02-01", "", false, 5).unwrap();
    let different = mem_core::facts::search_facts(&store, &["alpha".into()], "where does Alice live", "2026-02-01", "", false, 5).unwrap();
    let _ = (again, different);
    let reembedded: Vec<String> = backend.texts.lock().unwrap().iter().filter(|t| t.starts_with("Alice lives in Paris")).cloned().collect();
    assert!(reembedded.is_empty(), "cached projection must be reused across queries; re-embedded: {reembedded:?}");
}

#[test]
fn projected_cache_never_reuses_vectors_across_projections_or_model_identities() {
    let _guard = MODEL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let backend = Arc::new(ProjectedCacheEmbedder {
        identity: "projected-identity-a".into(),
        available: AtomicBool::new(true),
        texts: Mutex::default(),
        batches: Mutex::default(),
    });
    mem_core::models::install_embedder(backend.clone());
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("pi.db")).unwrap();
    projected_fixture(&mut store, "idalpha", "idbeta", "pi");

    // Populate the cache with the pre-revocation projection (union of tags).
    backend.texts.lock().unwrap().clear();
    let _ = mem_core::facts::search_facts(&store, &["alpha".into()], "anything", "2026-02-01", "", false, 5).unwrap();

    mem_core::store::revoke(&store, "pc-b", "alpha").unwrap();
    backend.texts.lock().unwrap().clear();
    // (c-i) Changed visible tags are a different projection text and MUST
    // re-embed: a cache keyed on the exact semantic text cannot confuse them.
    let _ = mem_core::facts::search_facts(&store, &["alpha".into()], "anything", "2026-02-01", "", false, 5).unwrap();
    let after_revoke: Vec<String> = backend.texts.lock().unwrap().clone();
    assert!(
        after_revoke.iter().any(|t| t.contains("idalpha") && !t.contains("idbeta")),
        "post-revocation projection must be freshly embedded: {after_revoke:?}"
    );

    // (c-ii) A different model identity never reuses the cached vector even
    // for the identical projection text — while a store still certified to
    // identity-a degrades safely to lexical-only until migrated (MP7).
    let backend2 = Arc::new(ProjectedCacheEmbedder {
        identity: "projected-identity-b".into(),
        available: AtomicBool::new(true),
        texts: Mutex::default(),
        batches: Mutex::default(),
    });
    mem_core::models::install_embedder(backend2.clone());
    let _ = mem_core::facts::search_facts(&store, &["alpha".into()], "anything", "2026-02-01", "", false, 5).unwrap();
    assert!(
        backend2.texts.lock().unwrap().is_empty(),
        "mismatched certified store must degrade to lexical-only rather than scoring under identity-b"
    );
    let dir2 = tempfile::tempdir().unwrap();
    let mut store2 = Store::open(&dir2.path().join("pi2.db")).unwrap();
    projected_fixture(&mut store2, "idalpha", "idbeta", "pi");
    mem_core::store::revoke(&store2, "pc-b", "alpha").unwrap();
    backend2.texts.lock().unwrap().clear();
    let _ = mem_core::facts::search_facts(&store2, &["alpha".into()], "anything", "2026-02-01", "", false, 5).unwrap();
    let reembedded: Vec<String> = backend2.texts.lock().unwrap().iter().filter(|t| t.starts_with("Alice lives in Paris")).cloned().collect();
    assert!(
        !reembedded.is_empty(),
        "model identity change must re-embed the projection rather than reuse an incompatible vector"
    );
}

#[test]
fn failed_projected_inference_never_falls_back_to_union_vector() {
    let _guard = MODEL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let backend = Arc::new(ProjectedCacheEmbedder {
        identity: "projected-failing-v1".into(),
        available: AtomicBool::new(true),
        texts: Mutex::default(),
        batches: Mutex::default(),
    });
    mem_core::models::install_embedder(backend.clone());
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("pf.db")).unwrap();
    projected_fixture(&mut store, "failalpha", "zebra", "pf");
    mem_core::store::revoke(&store, "pc-b", "alpha").unwrap();

    // Inference fails at read time. The stored union vector embeds parallel
    // to the zebra query (both contain "zebra" -> [1,0,0]), so any fallback
    // to the union vector would recall the fact with cosine 1.0 despite the
    // total absence of lexical evidence.
    backend.available.store(false, Ordering::SeqCst);
    let out = mem_core::facts::search_facts(&store, &["alpha".into()], "zebra", "2026-02-01", "", false, 5).unwrap();
    assert_eq!(out.status, "insufficient_context", "failed projection must contribute no dense evidence, never the union vector: {out:?}");
    assert!(out.facts.is_empty());
}

#[test]
fn profile_ranking_without_withdrawn_tags_makes_zero_projected_embed_calls() {
    let _guard = MODEL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let backend = Arc::new(ProjectedCacheEmbedder {
        identity: "profile-zero-v1".into(),
        available: AtomicBool::new(true),
        texts: Mutex::default(),
        batches: Mutex::default(),
    });
    mem_core::models::install_embedder(backend.clone());
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("pz.db")).unwrap();
    // No revocation anywhere: every visible projection IS the durable union,
    // so stored embeddings are reused verbatim and embed_batch must never run
    // during ranking — including not even once with an empty batch.
    projected_fixture(&mut store, "profalpha", "profbeta", "pz");
    backend.texts.lock().unwrap().clear();
    *backend.batches.lock().unwrap() = 0;
    let snapshot = mem_core::facts::profile::profile_snapshot(
        &store, &["alpha".into()], "Alice lives in Paris", "2026-02-01", "", false,
    ).unwrap();
    let _ranked = snapshot.rank(80);
    assert_eq!(*backend.batches.lock().unwrap(), 0, "intact projections must never invoke embed_batch (not even with an empty batch)");
    let fact_embeds: Vec<String> = backend.texts.lock().unwrap().iter().filter(|t| t.starts_with("Alice lives in Paris")).cloned().collect();
    assert!(fact_embeds.is_empty(), "intact projections must reuse stored vectors with zero inference: {fact_embeds:?}");
}


/// D4 regression: revoking an object-enriching assertion must withdraw the
/// entity name from dense recall. The durable union embedding baked
/// "ZebraPlace" in at merge time; after revocation the projection carries no
/// enrichment, so the row embeds its visible text — orthogonal to the zebra
/// query — instead of reusing the stale union vector.
struct ZebraEmbedder {
    texts: Mutex<Vec<String>>,
    identity: &'static str,
}

impl Embedder for ZebraEmbedder {
    fn dim(&self) -> usize {
        3
    }

    fn embed_batch(&self, texts: &[String]) -> Option<Vec<Vec<f32>>> {
        self.texts.lock().unwrap().extend(texts.iter().cloned());
        Some(texts.iter().map(|text| {
            if text.contains("ZebraPlace") { vec![1., 0., 0.] } else { vec![0., 0., 1.] }
        }).collect())
    }

    fn embed_query(&self, _query: &str) -> Option<Vec<f32>> {
        Some(vec![1., 0., 0.])
    }

    fn identity(&self) -> String {
        self.identity.to_string()
    }
}

#[test]
fn revoked_object_enrichment_never_recalls_through_stale_union_vector() {
    let _guard = MODEL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let backend = Arc::new(ZebraEmbedder { texts: Mutex::new(Vec::new()), identity: "zebra-embedder-search-v1" });
    mem_core::models::install_embedder(backend.clone());
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("facts.db")).unwrap();

    let text1 = "Alice lives in Paris.";
    let mut e1 = entry("zebra-r1");
    e1.revision = "zebra-r1".into();
    e1.sha256 = mem_core::citation::sha256_hex(text1.as_bytes());
    e1.bytes = text1.len() as u64;
    store.import_snapshot(&e1, text1.as_bytes()).unwrap();
    let text2 = "Alice lives in Paris still.";
    let mut e2 = entry("zebra-r2");
    e2.revision = "zebra-r2".into();
    e2.occurred_at = Some("2026-01-02".into());
    e2.sha256 = mem_core::citation::sha256_hex(text2.as_bytes());
    e2.bytes = text2.len() as u64;
    store.import_snapshot(&e2, text2.as_bytes()).unwrap();

    let passages1 = mem_core::store::revision_passages(&store, "zebra-r1");
    let passages2 = mem_core::store::revision_passages(&store, "zebra-r2");
    let support_for = |passages: &[(String, String, String)], needle: &str| {
        let (pid, _, ptext) = &passages[0];
        let start = ptext.find(needle).unwrap();
        FactSupportInput {
            passage_id: pid.clone(),
            span_start: start,
            span_end: start + needle.len(),
            span_digest: sha256_span_prefix(&ptext.as_bytes()[start..start + needle.len()]),
        }
    };
    let base = FactWriteSpec {
        idempotency_key: "zebra-base".into(), project: "alpha".into(), scope: String::new(),
        subject: "Alice".into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: "lives_in".into(), object_text: "Paris".into(), object_entity: None,
        object_entity_aliases: vec![], slot_cardinality: "single".into(),
        valid_from: Some("2026-01-01".into()), authority: 0, extractor_id: "test".into(),
        tags: vec![], fact_semantics: String::new(),
        supports: vec![support_for(&passages1, "Alice lives in Paris")],
        support_groups: vec![],
    };
    let fact_id = upsert_fact(&mut store, &base).unwrap().fact_id;
    let mut enriching = base.clone();
    enriching.idempotency_key = "zebra-enrich".into();
    enriching.object_entity = Some("ZebraPlace".into());
    enriching.supports = vec![support_for(&passages2, "Alice lives in Paris")];
    let merged = upsert_fact(&mut store, &enriching).unwrap();
    assert_eq!(merged.fact_id, fact_id, "enrichment merges into the same fact");

    let projects = vec!["alpha".to_string()];
    // The query is deliberately a NON-ENTITY term: "ZebraPlace" is a
    // project-local entity whose mention would activate the
    // mentioned-entity admissibility constraint and drop the fact before
    // dense recall ever ran, making the negative assertion vacuous.
    // "mystery" names no entity, so admissibility is lexical/dense only.
    // Control: before revocation the durable semantic text carries
    // (ZebraPlace), so the query recalls the fact densely.
    let before = mem_core::facts::search_facts(&store, &projects, "mystery", "2026-01-15", "", false, 10).unwrap();
    assert!(before.facts.iter().any(|h| h.object == "Paris"), "control: dense recall fires pre-revocation: {before:?}");

    // Revoke the enriching revision: surviving evidence is the bare literal
    // write only. The stale union vector must never recall the fact again.
    mem_core::store::revoke(&store, "zebra-r2", "alpha").unwrap();
    backend.texts.lock().unwrap().clear();
    let after = mem_core::facts::search_facts(&store, &projects, "mystery", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(after.status, "insufficient_context", "zero dense recall through the stale union vector: {after:?}");

    // Non-vacuous embedding assertions: the query plan embeds intent
    // exemplars on every search, so a bare non-empty check proves nothing.
    // The ACTUAL projected fact text must have been embedded (the visible
    // projection really was re-embedded), and no embedded text may contain
    // the revoked entity name.
    let embedded: Vec<String> = backend.texts.lock().unwrap().clone();
    assert!(embedded.iter().any(|t| t.starts_with("Alice lives in Paris")),
        "projected visible fact text genuinely embedded at search time: {embedded:?}");
    assert!(embedded.iter().all(|t| !t.contains("ZebraPlace")),
        "projected visible text embedded without the revoked entity: {embedded:?}");
}

/// Same non-vacuous dense withdrawal, exercised through the entity-profile
/// read path: after revocation the profile ranking must re-embed the
/// caller-visible projected text (proving the stale union vector is not
/// reused) and that text must never carry the revoked entity.
#[test]
fn revoked_object_enrichment_never_recalled_through_profile_dense() {
    let _guard = MODEL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let backend = Arc::new(ZebraEmbedder { texts: Mutex::new(Vec::new()), identity: "zebra-embedder-profile-v1" });
    mem_core::models::install_embedder(backend.clone());
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("facts.db")).unwrap();

    let text1 = "Alice lives in Paris.";
    let mut e1 = entry("zprof-r1");
    e1.revision = "zprof-r1".into();
    e1.sha256 = mem_core::citation::sha256_hex(text1.as_bytes());
    e1.bytes = text1.len() as u64;
    store.import_snapshot(&e1, text1.as_bytes()).unwrap();
    let text2 = "Alice lives in Paris still.";
    let mut e2 = entry("zprof-r2");
    e2.revision = "zprof-r2".into();
    e2.occurred_at = Some("2026-01-02".into());
    e2.sha256 = mem_core::citation::sha256_hex(text2.as_bytes());
    e2.bytes = text2.len() as u64;
    store.import_snapshot(&e2, text2.as_bytes()).unwrap();

    let passages1 = mem_core::store::revision_passages(&store, "zprof-r1");
    let passages2 = mem_core::store::revision_passages(&store, "zprof-r2");
    let support_for = |passages: &[(String, String, String)], needle: &str| {
        let (pid, _, ptext) = &passages[0];
        let start = ptext.find(needle).unwrap();
        FactSupportInput {
            passage_id: pid.clone(),
            span_start: start,
            span_end: start + needle.len(),
            span_digest: sha256_span_prefix(&ptext.as_bytes()[start..start + needle.len()]),
        }
    };
    let base = FactWriteSpec {
        idempotency_key: "zprof-base".into(), project: "alpha".into(), scope: String::new(),
        subject: "Alice".into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: "lives_in".into(), object_text: "Paris".into(), object_entity: None,
        object_entity_aliases: vec![], slot_cardinality: "single".into(),
        valid_from: Some("2026-01-01".into()), authority: 0, extractor_id: "test".into(),
        tags: vec![], fact_semantics: String::new(),
        supports: vec![support_for(&passages1, "Alice lives in Paris")],
        support_groups: vec![],
    };
    upsert_fact(&mut store, &base).unwrap();
    let mut enriching = base.clone();
    enriching.idempotency_key = "zprof-enrich".into();
    enriching.object_entity = Some("ZebraPlace".into());
    enriching.supports = vec![support_for(&passages2, "Alice lives in Paris")];
    assert_eq!(upsert_fact(&mut store, &enriching).unwrap().status, "merged");

    let projects = vec!["alpha".to_string()];
    mem_core::store::revoke(&store, "zprof-r2", "alpha").unwrap();
    backend.texts.lock().unwrap().clear();
    let profiles = mem_core::facts::profile::build_entity_profiles(
        &store, &projects, "Alice mystery", "2026-01-15", "", false, 80).unwrap();
    assert!(!profiles.entity_profiles.is_empty(), "profile of Alice still builds post-revocation");
    let embedded: Vec<String> = backend.texts.lock().unwrap().clone();
    assert!(embedded.iter().any(|t| t.starts_with("Alice lives in Paris")),
        "profile ranking re-embedded the projected visible fact text: {embedded:?}");
    assert!(embedded.iter().all(|t| !t.contains("ZebraPlace")),
        "profile dense projection carries no revoked entity: {embedded:?}");
}

/// Dense-free embedder: both inference entry points return None, so recall
/// is purely lexical. BM25 withdrawal is tested in isolation — no dense
/// noise floor can mask or counterfeit the lexical channel.
struct NoDenseEmbedder;

impl Embedder for NoDenseEmbedder {
    fn dim(&self) -> usize {
        3
    }

    fn embed_batch(&self, _texts: &[String]) -> Option<Vec<Vec<f32>>> {
        None
    }

    fn embed_query(&self, _query: &str) -> Option<Vec<f32>> {
        None
    }

    fn identity(&self) -> String {
        "no-dense-embedder-v1".to_string()
    }
}

/// Revoking a multi-word object-enriching assertion removes the entity name
/// from BM25 recall entirely while the surviving literal fact stays
/// discoverable through its visible content. Purely lexical isolation: the
/// NoDenseEmbedder keeps dense recall out of the measurement, so the
/// pre-revocation hit is provably a facts_fts hit and the post-revocation
/// abstention is provably the FTS bypass plus visible-content scoring.
#[test]
fn multiword_object_enrichment_withdrawal_never_leaks_through_bm25() {
    let _guard = MODEL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    mem_core::models::install_embedder(Arc::new(NoDenseEmbedder));
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("facts.db")).unwrap();

    let text1 = "Alice lives in Paris.";
    let mut e1 = entry("mwnd-r1");
    e1.revision = "mwnd-r1".into();
    e1.sha256 = mem_core::citation::sha256_hex(text1.as_bytes());
    e1.bytes = text1.len() as u64;
    if mem_brand::env_var("REQUIRE_EMBEDDER").ok().as_deref() == Some("1") {
        // Require-mode contract: a revision whose embedding inference fails
        // must roll back instead of committing dense-invisible — the exact
        // inverse of the soft-degradation contract this test exercises in
        // the default configuration. Pin the require-mode behavior
        // explicitly so both contracts stay covered in their own mode.
        let err = store.import_snapshot(&e1, text1.as_bytes()).unwrap_err();
        assert!(
            matches!(
                &err,
                mem_core::store::StoreError::SchemaMismatch { detail }
                    if detail.contains("MEM_REQUIRE_EMBEDDER=1") && detail.contains("mwnd-r1")
            ),
            "unexpected require-mode error: {err:?}"
        );
        assert_eq!(mem_core::store::test_count_rows(&store, "revisions"), 0, "rolled-back import commits zero revisions");
        assert_eq!(mem_core::store::test_count_rows(&store, "passages"), 0, "rolled-back import commits zero passages");
        assert_eq!(mem_core::store::test_count_rows(&store, "embeddings"), 0, "rolled-back import commits zero embeddings");
        // Retry recovery: installing a healthy embedder must let the identical
        // write commit cleanly — the rollback leaves no partial state behind.
        mem_core::models::install_embedder(Arc::new(RecordingEmbedder {
            available: AtomicBool::new(true),
            texts: Mutex::new(vec![]),
        }));
        let outcome = store.import_snapshot(&e1, text1.as_bytes());
        assert!(
            matches!(outcome, Ok(mem_core::store::ImportOutcome::Imported { passages }) if passages > 0),
            "retry after rollback must import cleanly: {outcome:?}"
        );
        return;
    }
    store.import_snapshot(&e1, text1.as_bytes()).unwrap();
    let text2 = "Alice lives in Paris near Zebra Place.";
    let mut e2 = entry("mwnd-r2");
    e2.revision = "mwnd-r2".into();
    e2.occurred_at = Some("2026-01-05".into());
    e2.sha256 = mem_core::citation::sha256_hex(text2.as_bytes());
    e2.bytes = text2.len() as u64;
    store.import_snapshot(&e2, text2.as_bytes()).unwrap();

    let support_for = |passages: &[(String, String, String)], needle: &str| {
        let (pid, _, ptext) = &passages[0];
        let start = ptext.find(needle).unwrap();
        FactSupportInput {
            passage_id: pid.clone(),
            span_start: start,
            span_end: start + needle.len(),
            span_digest: sha256_span_prefix(&ptext.as_bytes()[start..start + needle.len()]),
        }
    };
    let passages1 = mem_core::store::revision_passages(&store, "mwnd-r1");
    let passages2 = mem_core::store::revision_passages(&store, "mwnd-r2");
    let base = FactWriteSpec {
        idempotency_key: "mwnd-base".into(), project: "alpha".into(), scope: String::new(),
        subject: "Alice".into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: "lives_in".into(), object_text: "Paris".into(), object_entity: None,
        object_entity_aliases: vec![], slot_cardinality: "single".into(),
        valid_from: Some("2026-01-01".into()), authority: 0, extractor_id: "test".into(),
        tags: vec![], fact_semantics: String::new(),
        supports: vec![support_for(&passages1, "Alice lives in Paris")],
        support_groups: vec![],
    };
    let fact_id = upsert_fact(&mut store, &base).unwrap().fact_id;
    let mut enriching = base.clone();
    enriching.idempotency_key = "mwnd-enrich".into();
    enriching.object_entity = Some("Zebra Place".into());
    enriching.supports = vec![support_for(&passages2, "Alice lives in Paris")];
    let merged = upsert_fact(&mut store, &enriching).unwrap();
    assert_eq!(merged.fact_id, fact_id, "enrichment merges into the same fact");

    let projects = vec!["alpha".to_string()];
    // Control: before revocation the multi-word entity is baked into the
    // durable FTS row, so "Zebra" hits purely through facts_fts.
    let before = mem_core::facts::search_facts(&store, &projects, "Zebra", "2026-02-01", "", false, 10).unwrap();
    assert!(before.facts.iter().any(|h| h.object == "Paris"), "control: Zebra hits before revocation: {before:?}");

    mem_core::store::revoke(&store, "mwnd-r2", "alpha").unwrap();
    let after = mem_core::facts::search_facts(&store, &projects, "Zebra", "2026-02-01", "", false, 10).unwrap();
    assert_eq!(after.status, "insufficient_context", "zero BM25 leak of revoked enrichment: {after:?}");
    let surviving = mem_core::facts::search_facts(&store, &projects, "Alice Paris", "2026-02-01", "", false, 10).unwrap();
    assert!(surviving.facts.iter().any(|h| h.object == "Paris"), "literal fact still discoverable");
}


/// P1 regression: an override backend emitting invalid (non-unit) geometry
/// must never cause distinct facts to merge. The invalid backend degrades to
/// unavailable under output validation, so semantic dedup has no vectors to
/// compare — and even the defense-in-depth guard would reject them — leaving
/// exact-text matching only: violin, mountain climbing, and chocolate cake
/// can never collapse into one fact.
struct InvalidGeometryEmbedder;
impl Embedder for InvalidGeometryEmbedder {
    fn dim(&self) -> usize {
        3
    }
    fn embed_batch(&self, texts: &[String]) -> Option<Vec<Vec<f32>>> {
        // Raw unnormalized states — the exact geometry P1 defends against.
        Some(texts.iter().map(|_| vec![9.0, 9.0, 9.0]).collect())
    }
    fn embed_query(&self, _query: &str) -> Option<Vec<f32>> {
        Some(vec![9.0, 9.0, 9.0])
    }
    fn identity(&self) -> String {
        "invalid-geometry-v1".to_string()
    }
}

#[test]
fn distinct_facts_never_merge_under_invalid_geometry_override() {
    // Require-mode makes inference failure a hard write failure BY DESIGN —
    // the graceful degradation this test proves is unreachable there, so the
    // scenario is only meaningful in the default (degrading) configuration.
    if std::env::var("MEM_REQUIRE_EMBEDDER").ok().as_deref() == Some("1")
        || std::env::var("GANESH_REQUIRE_EMBEDDER").ok().as_deref() == Some("1")
    {
        eprintln!("REQUIRE mode active — invalid geometry is a hard failure by design, skipping graceful-degradation proof");
        return;
    }
    let _guard = MODEL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    mem_core::models::install_embedder(Arc::new(InvalidGeometryEmbedder));
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("inv.db")).unwrap();
    let text = "Alice lives in Paris.";
    let mut e = entry("inv-r");
    e.sha256 = mem_core::citation::sha256_hex(text.as_bytes());
    e.bytes = text.len() as u64;
    store.import_snapshot(&e, text.as_bytes()).unwrap();
    let passages = mem_core::store::revision_passages(&store, "inv-r");

    let mut inserted = 0usize;
    for (key, predicate, object) in [
        ("fact-violin", "plays_instrument", "violin"),
        ("fact-climbing", "enjoys_hobby", "mountain climbing"),
        ("fact-cake", "likes_food", "chocolate cake"),
    ] {
        let mut spec = write_spec(key, &[], &passages[0].0, &passages[0].2);
        spec.predicate = predicate.into();
        spec.object_text = object.into();
        let status = upsert_fact(&mut store, &spec).unwrap().status;
        assert_eq!(status, "inserted", "{predicate}/{object} must insert as its own fact, never merge");
        inserted += 1;
    }
    assert_eq!(inserted, 3);
    // And exact-duplicate writes still merge — the fallback path itself is intact.
    let mut dup = write_spec("fact-violin-dup", &[], &passages[0].0, &passages[0].2);
    dup.predicate = "plays_instrument".into();
    dup.object_text = "violin".into();
    assert_eq!(upsert_fact(&mut store, &dup).unwrap().status, "merged", "exact duplicates still merge without vectors");
}
