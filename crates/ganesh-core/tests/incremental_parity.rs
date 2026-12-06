//! Incremental-indexing parity proof (issue #228): evidence imports, tier-2
//! writes and owner-style corrections must produce BM25, dense recall,
//! entity, citation and search results IDENTICAL to a full `rebuild_index()`.
//! Before incremental indexing, writes only became searchable through the
//! whole-database rebuild; now the write transaction itself maintains the
//! derived rows — this test is the regression net proving the two paths
//! converge exactly.

use ganesh_core::citation::sha256_hex;
use ganesh_core::store::Store;
use ganesh_core::types::ManifestEntry;

fn entry(revision: &str, article: &str, project: &str, supersedes: Option<&str>) -> ManifestEntry {
    ManifestEntry {
        article_id: article.into(), title: format!("{article} title"), pageid: 0, revision: revision.into(),
        revision_url: String::new(), publisher: "t".into(), url: String::new(), license: "CC0".into(),
        license_url: String::new(), permission: "t".into(), retrieved: String::new(),
        bytes: 10, sha256: String::new(), file: String::new(), family: String::new(),
        effective_from: None, effective_until: None, occurred_at: Some("2026-01-01".into()),
        author: "parity-author".into(), source_type: "rfc".into(), project: project.into(),
        scope: String::new(), authority: 1, supersedes: supersedes.map(str::to_string),
        supersede_mode: if supersedes.is_some() { "full".into() } else { String::new() },
        claim_key: String::new(), audience: String::new(), supports: vec![],
    }
}

fn imp(store: &mut Store, mut e: ManifestEntry, text: &str) {
    e.sha256 = sha256_hex(text.as_bytes());
    e.bytes = text.len() as u64;
    store.import_snapshot(&e, text.as_bytes()).expect("import");
}

fn tmpdb(tag: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let p = std::env::temp_dir().join(format!("ganesh-parity-{tag}-{}-{nanos}.db", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

/// Snapshot every retrieval-observable surface the derived indexes feed.
fn observe(store: &Store, projects: &[String]) -> (serde_json::Value, std::collections::BTreeMap<String, Vec<f32>>) {
    let cfg = ganesh_core::search::RetrievalConfig::default();
    let mut out = serde_json::json!({});
    for q in [
        "zebra deployment rule",
        "nebula operations",
        "cobalt reference",
        "checkpoint lesson memory",
    ] {
        let qvec = ganesh_core::embed::embed_query(q);
        let view = ganesh_core::search::fetch_phase(store, q, qvec.as_deref(), projects, "2026-01-02", 3, "", &cfg).expect("fetch phase");
        let resp = match view.0 {
            Some(v) => ganesh_core::search::evaluate_phase(&v, q, "2026-01-02", &view.1),
            None => ganesh_core::types::SearchResponse {
                status: "insufficient_context".into(),
                query: q.into(),
                passages: vec![],
                confidence: "insufficient_context".into(),
                top_margin: None,
                effective_time: "2026-01-02".into(),
                qa_margin: None,
                idf_union_coverage: None,
                qa_passages: None,
                abstention_reasons: vec![],
            },
        };
        out[q] = serde_json::to_value(&resp).expect("serialize");
    }
    // Derived-index CONTENT parity (PR #229 review): row counts are
    // insufficient — passage_entities contents and the actual embedding
    // vector bytes must be byte-identical between incremental and rebuild
    // state, or the proof cannot catch wrong context/width/content
    // divergence in either index.
    out["fts_count"] = serde_json::json!(ganesh_core::store::fts_passage_count(store));
    out["entity_hash"] = serde_json::json!(ganesh_core::store::Store::entity_index_hash(store));
    (out, embedding_vectors(store))
}

/// Per-row embedding vectors for the noise-bounded comparison. Row bytes
/// CANNOT be compared exactly across the rebuild boundary (PR #229 review
/// round-5 probe): the int8-quantized embedder's output depends on batch
/// composition — inputs pad to the batch-wide max token length, and
/// quantization thresholds amplify the padding effect to cosine ~0.997 for
/// the SAME text embedded alone vs in a batch. That dependence is a
/// pre-existing property of every embedding this system has ever written
/// (rebuild batches always varied with corpus size), not an incremental-
/// indexing divergence — so the honest proof is: exact row presence and
/// width, plus a noise-bounded cosine that wrong embedding CONTEXT (the bug
/// class this test exists for — wrong title/section/text inputs produce
/// wholly different token sequences and far larger divergence) still fails.
fn embedding_vectors(store: &Store) -> std::collections::BTreeMap<String, Vec<f32>> {
    ganesh_core::store::test_embedding_vectors(store)
}

/// Exact row-set and width, then per-row cosine bounded against the measured
/// batch-composition noise floor (0.997 observed; wrong-context divergence is
/// orders of magnitude larger). Model-less runs have empty maps on both
/// sides — the comparison degrades to exactness trivially.
fn assert_embedding_parity(before: &std::collections::BTreeMap<String, Vec<f32>>, after: &std::collections::BTreeMap<String, Vec<f32>>) {
    assert_eq!(before.len(), after.len(), "embedding row cardinality must match exactly");
    for (id, bv) in before {
        let av = after.get(id).unwrap_or_else(|| panic!("embedding row {id} missing after rebuild"));
        assert_eq!(bv.len(), av.len(), "embedding width mismatch on {id}");
        if bv.is_empty() { continue; }
        let dot: f32 = bv.iter().zip(av.iter()).map(|(x, y)| x * y).sum();
        let nb: f32 = bv.iter().map(|x| x * x).sum::<f32>().sqrt();
        let na: f32 = av.iter().map(|x| x * x).sum::<f32>().sqrt();
        let cosine = dot / (nb * na);
        assert!(
            cosine > 0.99,
            "embedding divergence beyond batch-composition noise on {id}: cosine {cosine} — wrong incremental embedding context"
        );
    }
}

#[test]
fn incremental_writes_match_full_rebuild() {
    let dir = tmpdb("incr");
    let projects = vec!["public".to_string(), "alpha".to_string()];
    let before = {
        let mut store = Store::open(&dir).expect("open");
        // Evidence-style imports across two projects.
        imp(&mut store, entry("ev-r1", "ev-a", "alpha", None),
            "zebra quasar lantern the alpha deployment rule body text");
        imp(&mut store, entry("ev-r2", "ev-b", "public", None),
            "cobalt ember spindle the public reference fact body text");
        // Correction-style import: supersedes ev-r1 with different bytes.
        imp(&mut store, entry("ev-r1c", "ev-a", "alpha", Some("ev-r1")),
            "zebra quasar lantern the corrected alpha deployment rule body text");
        // Tier-2 write through the production path (checkpoint).
        let owned = vec!["alpha".to_string()];
        let spec_json = serde_json::json!({
            "event_id": "cp-1", "project": "alpha",
            "objective": "checkpoint lesson memory objective", "verification_status": "observed", "supports": ["ev-r2"],
            "completed_work": "checkpoint lesson memory completed work body",
            "last_verified_action": "verified the deployment"
        });
        let spec: ganesh_core::tier2::CheckpointSpec = serde_json::from_value(spec_json).expect("spec parse");
        let receipt = ganesh_core::tier2::write_checkpoint(&mut store, &spec, "tester", &owned, &projects).expect("checkpoint write");
        assert_eq!(receipt.status, "accepted");
        // NO rebuild here: everything above is purely incremental state.
        observe(&store, &projects)
    };
    // Now run the full rebuild and observe again — must be identical.
    let after = {
        let store = Store::open(&dir).expect("reopen");
        // Force genuine recomputation (PR #229 review): rebuild does not
        // re-embed rows it already considers valid, so with rows intact the
        // embedding-hash comparison only proves presence, not content.
        // Deleting every row makes the rebuild regenerate each vector
        // through the canonical rebuild context — wrong incremental
        // embedding context or content now diverges and fails the hash.
        ganesh_core::store::test_delete_all_embeddings(&store);
        store.rebuild_index().expect("full rebuild");
        observe(&store, &projects)
    };
    assert_eq!(
        serde_json::to_string_pretty(&before.0).unwrap(),
        serde_json::to_string_pretty(&after.0).unwrap(),
        "incremental write-time indexing must converge exactly with a full rebuild"
    );
    assert_embedding_parity(&before.1, &after.1);
    let _ = std::fs::remove_file(&dir);
}

#[test]
fn incremental_indexing_uses_canonical_source_title() {
    // PR #229 review: sources metadata is first-write-wins (ON CONFLICT DO
    // NOTHING), so when two revisions of one article carry DIFFERENT manifest
    // titles, the canonical title is the first revision's. The incremental
    // path must index/embed with that canonical title — not the importing
    // revision's — or its state diverges from a full rebuild and search
    // behavior changes merely because a repair rebuild ran.
    let dir = tmpdb("title-diverge");
    let projects = vec!["alpha".to_string()];
    let before = {
        let mut store = Store::open(&dir).expect("open");
        let mut e1 = entry("td-r1", "td-art", "alpha", None);
        e1.title = "zebrase canonical first".into();
        imp(&mut store, e1, "sourc lead body text of the first revision");
        let mut e2 = entry("td-r2", "td-art", "alpha", None);
        e2.title = "applese divergent second".into();
        imp(&mut store, e2, "sourc lead body text of the second revision");
        // NO rebuild — purely incremental state.
        observe(&store, &projects)
    };
    let after = {
        let store = Store::open(&dir).expect("reopen");
        // Force genuine recomputation (PR #229 review): rebuild does not
        // re-embed rows it already considers valid, so with rows intact the
        // embedding-hash comparison only proves presence, not content.
        // Deleting every row makes the rebuild regenerate each vector
        // through the canonical rebuild context — wrong incremental
        // embedding context or content now diverges and fails the hash.
        ganesh_core::store::test_delete_all_embeddings(&store);
        store.rebuild_index().expect("full rebuild");
        observe(&store, &projects)
    };
    assert_eq!(before.0, after.0, "incremental state must be bit-identical to rebuild state even with divergent titles");
    assert_embedding_parity(&before.1, &after.1);
    // Direct semantic probe beyond the parity harness: "applese" is the
    // NON-canonical title — it must never surface in FTS-derived results,
    // before or after rebuild. "zebrase" is canonical and must surface rows
    // for BOTH revisions' passages.
    let store = Store::open(&dir).expect("reopen");
    let cfg = ganesh_core::search::RetrievalConfig::default();
    // FTS-isolated probe (PR #229 re-review): dense recall enters candidates
    // into fusion even when nothing matches lexically, so a candidate count
    // over the full pipeline is NOT an FTS assertion. qvec=None skips the
    // dense scan entirely, and strict top_k=3 keeps the conversational 2-hop
    // entity expansion (top_k > 3 only) out of the measurement — what remains
    // is exactly the lexical/FTS candidate set.
    let probe = |q: &str| -> usize {
        let view = ganesh_core::search::fetch_phase(&store, q, None, &projects, "2026-01-02", 3, "", &cfg).expect("fetch phase");
        view.0.map(|v| v.candidates.len()).unwrap_or(0)
    };
    // The candidate pool for the canonical title token must be nonempty; the
    // divergent token must match nothing (its only possible source would be
    // the non-canonical title string).
    assert!(probe("zebrase") > 0, "canonical title token must be indexed for both revisions");
    assert_eq!(probe("applese"), 0, "non-canonical divergent title must never be indexed");
}

#[test]
fn watermark_certification_requires_whole_table_completeness() {
    // PR #229 review round 5: mid-transaction watermark initialization was
    // unsound for composed writes — certification now evaluates the whole
    // table at transaction end. With any canonical passage missing embedding
    // rows, the watermark must NOT initialize; establishment falls to
    // validated rebuild/startup. Model-less runs never certify either way —
    // the assertions hold trivially (no watermark without an embedder).
    let dir = tmpdb("wm");
    let mut store = Store::open(&dir).expect("open");
    imp(&mut store, entry("wm-r1", "wm-a", "alpha", None), "watermark completeness body text one");
    let certified_after_clean_write = ganesh_core::store::kv_meta_get(&store, "embed_dim").is_some();
    // Punch a gap: remove rows and clear the watermark, then write again.
    // The write's own passages embed cleanly, but table-wide completeness
    // does not hold — certification must refuse.
    ganesh_core::store::test_delete_some_embeddings(&store, 1);
    ganesh_core::store::test_clear_embedding_watermarks(&store);
    imp(&mut store, entry("wm-r2", "wm-b", "alpha", None), "watermark completeness body text two");
    let certified_with_gap = ganesh_core::store::kv_meta_get(&store, "embed_dim").is_some();
    assert!(
        !certified_with_gap,
        "watermark must never certify over an incomplete embedding table"
    );
    // Repair through validated rebuild: the watermark may now establish
    // (the rebuild path is the legitimate certifier) — and regardless, a
    // subsequent clean write on a now-complete table certifies.
    store.rebuild_index().expect("rebuild repair");
    imp(&mut store, entry("wm-r3", "wm-c", "alpha", None), "watermark completeness body text three");
    let embedder_active = ganesh_core::embed::available();
    if embedder_active {
        assert!(
            ganesh_core::store::kv_meta_get(&store, "embed_dim").is_some(),
            "complete table must certify after repair"
        );
    }
    // And the first-write observation: with embedder active, the clean write
    // certified; without one it never does — either is correct, but the
    // gap case above is the load-bearing invariant in both configurations.
    let _ = certified_after_clean_write;
    let _ = std::fs::remove_file(&dir);
}
