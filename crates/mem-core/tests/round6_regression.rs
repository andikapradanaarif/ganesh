//! Round-6 regression proofs (PR #229 review): inference-failure rebuild
//! errors, watermark provenance refusal, redaction derived-state purge.
//! One comprehensive test fn per concern — the embedder override is
//! process-global, so each file phase-installs backends in sequence.

use mem_core::citation::sha256_hex;
use mem_core::models::Embedder;
use mem_core::store::Store;
use mem_core::types::ManifestEntry;
use std::sync::Arc;

/// Deterministic mock backend: vectors keyed on input text so any input
/// change (e.g. redacted author) changes the vector. `fail` simulates a
/// loaded-but-broken backend — inference returns None.
struct Mock {
    name: String,
    fail: bool,
    embedded: std::sync::Mutex<Vec<String>>,
}

impl Embedder for Mock {
    fn dim(&self) -> usize { 384 }
    fn embed_batch(&self, texts: &[String]) -> Option<Vec<Vec<f32>>> {
        if self.fail {
            return None;
        }
        self.embedded.lock().unwrap().extend(texts.iter().cloned());
        Some(texts.iter().map(|t| {
            let h = sha256_hex(t.as_bytes());
            let mut v = vec![0f32; 384];
            for (i, b) in h.bytes().take(96).enumerate() {
                v[i] = (b as f32) / 255.0;
            }
            // Unit-normalize: production geometry validation only accepts
            // finite unit vectors; determinism and per-text distinctness are
            // preserved exactly.
            let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            if norm > 0.0 {
                for x in v.iter_mut() {
                    *x /= norm;
                }
            }
            v
        }).collect())
    }
    fn embed_query(&self, query: &str) -> Option<Vec<f32>> {
        self.embed_batch(&[query.to_string()]).map(|v| v.into_iter().next().unwrap())
    }
    fn identity(&self) -> String { self.name.clone() }
}

fn entry(revision: &str, article: &str, author: &str) -> ManifestEntry {
    ManifestEntry {
        article_id: article.into(), title: format!("{article} title"), pageid: 0, revision: revision.into(),
        revision_url: String::new(), publisher: "t".into(), url: String::new(), license: "CC0".into(),
        license_url: String::new(), permission: "t".into(), retrieved: String::new(),
        bytes: 10, sha256: String::new(), file: String::new(), family: String::new(),
        effective_from: None, effective_until: None, occurred_at: Some("2026-01-01".into()),
        author: author.into(), source_type: "rfc".into(), project: "alpha".into(),
        scope: String::new(), authority: 1, supersedes: None,
        supersede_mode: String::new(), claim_key: String::new(), audience: String::new(), supports: vec![],
    }
}

fn imp(store: &mut Store, mut e: ManifestEntry, text: &str) {
    e.sha256 = sha256_hex(text.as_bytes());
    e.bytes = text.len() as u64;
    store.import_snapshot(&e, text.as_bytes()).expect("import");
}

fn tmpdb(tag: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let p = std::env::temp_dir().join(format!("mem-r6-{tag}-{}-{nanos}.db", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

#[test]
fn inference_failure_rebuild_errors_and_provenance_refusal_and_redaction_purge() {
    // ---- 1. inference failure during rebuild is a loud StoreError ----
    let dir = tmpdb("fail");
    {
        let mut store = Store::open(&dir).expect("open");
        imp(&mut store, entry("f-r1", "f-a", "author"), "failure probe body text");
    }
    mem_core::models::install_embedder(Arc::new(Mock {
        name: "model-fail".into(),
        fail: true,
        embedded: std::sync::Mutex::new(vec![]),
    }));
    {
        let store = Store::open(&dir).expect("reopen");
        // Rows exist (embedded by the pre-override real-or-none state) — force
        // full recompute need: clear watermarks + delete rows so rebuild must
        // re-embed, then fail.
        mem_core::store::test_clear_embedding_watermarks(&store);
        mem_core::store::test_delete_all_embeddings(&store);
        let outcome = store.rebuild_index();
        assert!(
            matches!(outcome, Err(mem_core::store::StoreError::EmbeddingInferenceFailed { .. })),
            "inference failure with loaded embedder must error, got: {outcome:?}"
        );
        // And no validity watermark may exist over the never-embedded rows.
        assert!(
            mem_core::store::kv_meta_get(&store, "embed_dim").is_none(),
            "watermark must never certify rows that were never embedded"
        );
    }
    let _ = std::fs::remove_file(&dir);

    // ---- 2. watermark provenance refusal: model-A rows never certify as model-B ----
    let dir = tmpdb("prov");
    mem_core::models::install_embedder(Arc::new(Mock {
        name: "model-a".into(),
        fail: false,
        embedded: std::sync::Mutex::new(vec![]),
    }));
    {
        let mut store = Store::open(&dir).expect("open");
        imp(&mut store, entry("p-r1", "p-a", "author"), "provenance probe first revision body");
        // Fresh-store first write legitimately certifies as model-a.
        assert_eq!(mem_core::store::kv_meta_get(&store, "embed_model").as_deref(), Some("model-a"));
        // Simulate pre-watermark/unknown-provenance state.
        mem_core::store::test_clear_embedding_watermarks(&store);
    }
    mem_core::models::install_embedder(Arc::new(Mock {
        name: "model-b".into(),
        fail: false,
        embedded: std::sync::Mutex::new(vec![]),
    }));
    {
        let mut store = Store::open(&dir).expect("reopen");
        imp(&mut store, entry("p-r2", "p-b", "author"), "provenance probe second revision body");
        // r1's vectors are still model-a rows of unknowable-to-the-transaction
        // provenance — certification must REFUSE even though the table is
        // complete and widths match.
        let wm = mem_core::store::kv_meta_get(&store, "embed_model");
        assert!(
            wm.as_deref() != Some("model-b"),
            "mixed-provenance table must never certify as model-b, got: {wm:?}"
        );
    }
    let _ = std::fs::remove_file(&dir);

    // ---- 3. redaction purges bearer material from FTS AND regenerates embeddings ----
    let dir = tmpdb("redact");
    let recording = Arc::new(Mock {
        name: "model-rec".into(),
        fail: false,
        embedded: std::sync::Mutex::new(vec![]),
    });
    mem_core::models::install_embedder(recording.clone());
    {
        let mut store = Store::open(&dir).expect("open");
        imp(&mut store, entry("x-r1", "x-a", "qzxkeytoken"), "redaction probe body text keyless");
        // Sanity: the bearer key is searchable through derived FTS before remediation.
        let before: i64 = mem_core::store::test_fts_match_count(&store, "qzxkeytoken");
        assert!(before > 0, "precondition: key present in FTS");
        let baseline_calls = recording.embedded.lock().unwrap().len();
        let redacted = mem_core::store::redact_leaked_keys(&store, &[("qzxkeytoken".to_string(), "redacted-key".to_string())]).expect("redact");
        assert!(redacted > 0);
        store.rebuild_index().expect("post-redaction rebuild");
        let after: i64 = mem_core::store::test_fts_match_count(&store, "qzxkeytoken");
        assert_eq!(after, 0, "redacted bearer token must not remain in the derived FTS index");
        let reembedded = recording.embedded.lock().unwrap().len() - baseline_calls;
        assert!(
            reembedded > 0,
            "passages of redacted revisions must be re-embedded — stale key-derived vectors must not persist"
        );
        // And the regenerated vectors derive from redacted input: no embedding
        // input recorded after the redaction point may contain the raw key.
        let recorded = recording.embedded.lock().unwrap();
        assert!(
            !recorded[baseline_calls..].iter().any(|t| t.contains("qzxkeytoken")),
            "regenerated embedding inputs must be redaction-clean"
        );
    }
    let _ = std::fs::remove_file(&dir);
}
