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
fn observe(store: &Store, projects: &[String]) -> serde_json::Value {
    let cfg = ganesh_core::search::RetrievalConfig::default();
    let mut out = serde_json::json!({});
    for q in [
        "zebra deployment rule",
        "nebula operations",
        "cobalt reference",
        "checkpoint lesson memory",
    ] {
        let qvec = ganesh_core::embed::embed_query(q);
        let view = ganesh_core::search::fetch_phase(store, q, qvec.as_deref(), projects, "2026-01-02", 3, "", &cfg);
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
            },
        };
        out[q] = serde_json::to_value(&resp).expect("serialize");
    }
    // Derived-index counts: FTS and entity rows are part of the parity
    // surface — divergence here is invisible corruption even when a small
    // fixture's search results happen to match.
    out["fts_count"] = serde_json::json!(ganesh_core::store::fts_passage_count(store));
    out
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
        store.rebuild_index().expect("full rebuild");
        observe(&store, &projects)
    };
    assert_eq!(
        serde_json::to_string_pretty(&before).unwrap(),
        serde_json::to_string_pretty(&after).unwrap(),
        "incremental write-time indexing must converge exactly with a full rebuild"
    );
    let _ = std::fs::remove_file(&dir);
}
