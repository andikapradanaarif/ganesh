//! F4 regression: typed dense-execution status on the retrieval funnel.
//! Separate process because embedder overrides are process-global. Seeds a
//! store under one embedding identity, then searches under a DIFFERENT
//! identity — the dense scan must report `ModelMismatch` (never `Executed`),
//! with `dense_ran` honestly false, while a same-identity control reports
//! `Executed` with `dense_ran` true.

use std::sync::Arc;

use mem_core::citation::sha256_hex;
use mem_core::search::adaptive::search_adaptive_with_debug;
use mem_core::search::{search_debug, DenseExecution, RetrievalConfig};
use mem_core::store::Store;
use mem_core::types::{ExecutionTier, ManifestEntry};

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

/// Embedder whose document embedding works but whose QUERY embedding always
/// fails — the genuine inference-failure shape: backend available, no vector.
struct QueryFailingEmbedder {
    id: String,
}

impl mem_core::models::Embedder for QueryFailingEmbedder {
    fn dim(&self) -> usize {
        3
    }
    fn embed_batch(&self, texts: &[String]) -> Option<Vec<Vec<f32>>> {
        Some(texts.iter().map(|_| vec![0.6, 0.48, 0.64]).collect())
    }
    fn embed_query(&self, _query: &str) -> Option<Vec<f32>> {
        None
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

fn entry_in_project(revision: &str, text: &str, project: &str) -> ManifestEntry {
    let mut e = entry(revision, text);
    e.project = project.into();
    e
}

fn import(store: &mut Store, revision: &str, text: &str) {
    let e = entry(revision, text);
    store.import_snapshot(&e, text.as_bytes()).expect("import");
}

fn import_project(store: &mut Store, revision: &str, text: &str, project: &str) {
    let e = entry_in_project(revision, text, project);
    store.import_snapshot(&e, text.as_bytes()).expect("import");
}

/// Terms guaranteed to miss the FTS index in every fixture below — real
/// alphabetic tokens, never stopwords, so recall genuinely RUNS and comes
/// back empty rather than short-circuiting on empty terms.
const ZERO_LEXICAL_QUERY: &str = "flibberty gibbet wuzzle zanzebra";

/// Ground a structured fact about `subject` with its support span inside
/// `pid` — the targeted-rescue channel's only evidence path.
fn write_fact(store: &mut Store, key: &str, subject: &str, object: &str, pid: &str, text: &str, needle: &str) {
    let start = text.find(needle).expect("needle in passage");
    let spec = mem_core::facts::FactWriteSpec {
        idempotency_key: key.into(), project: "public".into(), scope: String::new(),
        subject: subject.into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: "noted_detail".into(), object_text: object.into(),
        object_entity: None, object_entity_aliases: vec![],
        slot_cardinality: "multi".into(), valid_from: Some("2025-01-01".into()),
        authority: 0, extractor_id: "test".into(), tags: Vec::new(), fact_semantics: String::new(),
        supports: vec![mem_core::facts::FactSupportInput {
            passage_id: pid.into(),
            span_start: start,
            span_end: start + needle.len(),
            span_digest: mem_core::facts::sha256_span_prefix(&text.as_bytes()[start..start + needle.len()]),
        }],
        support_groups: vec![],
    };
    mem_core::facts::write::upsert_fact(store, &spec).expect("write fact");
}

#[test]
fn model_mismatch_reports_typed_status_and_honest_dense_ran() {
    // The real model must NEVER load in this process: the unavailable-model
    // memoization is irreversible, so pointing at a nonexistent directory up
    // front makes "no override installed" honestly mean EmbedderUnavailable.
    // Every embedding phase below runs through tagged overrides regardless.
    std::env::set_var("MEM_EMBEDDER_MODEL_DIR", "/nonexistent-mem-embedder-dir-for-dense-execution-test");

    // The Executed-empty store is seeded HERE, before any override install:
    // with no backend available the rebuild writes zero embedding rows and
    // no watermark, so the space vacuously matches ANY later embedder while
    // the matrix stays honestly empty — the scan executes over zero rows.
    let dir_ex = tempfile::tempdir().unwrap();
    let mut store_ex = Store::open(&dir_ex.path().join("ex.db")).unwrap();
    import_project(&mut store_ex, "rev-open", "Public ferry timetable notes and passenger advisory postings.", "public");
    store_ex.rebuild_index().expect("rebuild without a backend writes no embeddings");

    // ---- F12 phase 1: EmbedderUnavailable on empty recall -----------------
    // No override installed yet, real model absent: the backend is genuinely
    // unavailable. A zero-lexical-hit query produces empty recall, and the
    // preserved funnel must carry the typed truth plus real eligibility
    // counts — in BOTH the legacy and the adaptive pipeline.
    let projects = vec!["public".to_string()];
    {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("unavailable.db")).unwrap();
        import(&mut store, "rev-u", "Ordinary archival notes about the harbor festival and its ledger.");
        store.rebuild_index().expect("rebuild");
        assert!(!mem_core::embed::available(), "no override + absent model must be unavailable");

        let cfg = RetrievalConfig::default();
        let (_r, dbg) = search_debug(&store, ZERO_LEXICAL_QUERY, "tester", &cfg).expect("legacy search");
        let funnel = dbg.funnel.expect("legacy empty recall still yields a funnel");
        assert_eq!(
            funnel.dense_execution,
            DenseExecution::EmbedderUnavailable,
            "empty recall must preserve the unavailable status, not a default shell: {:?}",
            funnel.dense_execution
        );
        assert!(!funnel.dense_ran);
        assert!(funnel.eligible_revisions > 0, "real eligibility counts ride the preserved funnel");
        assert!(funnel.eligible_passages > 0);

        let cfg_ad = RetrievalConfig { capture_funnel: true, ..Default::default() };
        let out = search_adaptive_with_debug(&store, ZERO_LEXICAL_QUERY, &projects, "2026-06-01", 3, "", &cfg_ad, ExecutionTier::L4)
            .expect("adaptive search")
            .expect("adaptive terminating debug present");
        let (_resp, _trace, debug) = out;
        let af = debug.funnel.expect("adaptive empty recall still yields a funnel");
        assert_eq!(
            af.dense_execution,
            DenseExecution::EmbedderUnavailable,
            "adaptive empty recall preserves the hybrid round's typed status: {:?}",
            af.dense_execution
        );
        assert!(!af.dense_ran);
        assert!(af.eligible_revisions > 0, "adaptive empty funnel carries real eligibility counts");
    }

    // ---- F12 phase 4: Executed scan finding zero eligible candidates -------
    // The store was seeded before any backend existed: zero embedding rows,
    // no watermark — so the space VACUOUSLY matches the active embedder and
    // the matrix is an honest empty set. The scan genuinely RUNS over zero
    // rows and yields nothing. Empty recall must report `Executed` with
    // `dense_ran` honestly TRUE: an executed empty scan is evidence, not a
    // skip.
    mem_core::models::install_embedder(Arc::new(TaggedEmbedder { id: "model-delta".to_string() }));

    let cfg_ex = RetrievalConfig::default();
    let (_r5, dbg5) = search_debug(&store_ex, ZERO_LEXICAL_QUERY, "tester", &cfg_ex).expect("legacy executed-empty search");
    let f5 = dbg5.funnel.expect("legacy executed-empty funnel present");
    assert_eq!(
        f5.dense_execution,
        DenseExecution::Executed,
        "the scan genuinely ran and found nothing eligible — Executed, not a skip: {:?}",
        f5.dense_execution
    );
    assert!(f5.dense_ran, "dense_ran is exactly synchronized with Executed even when recall is empty");
    assert!(f5.dense_ids.is_empty(), "no eligible rows means no dense neighbors");

    let cfg_ad_ex = RetrievalConfig { capture_funnel: true, ..Default::default() };
    let out_ex = search_adaptive_with_debug(&store_ex, ZERO_LEXICAL_QUERY, &projects, "2026-06-01", 3, "", &cfg_ad_ex, ExecutionTier::L4)
        .expect("adaptive executed-empty search")
        .expect("adaptive executed-empty terminating debug present");
    let (_resp_ex, _trace_ex, debug_ex) = out_ex;
    let af_ex = debug_ex.funnel.expect("adaptive executed-empty funnel present");
    assert_eq!(
        af_ex.dense_execution,
        DenseExecution::Executed,
        "adaptive empty recall preserves the executed truth: {:?}",
        af_ex.dense_execution
    );
    assert!(af_ex.dense_ran);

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

    // ---- F12 phase 2: ModelMismatch on EMPTY recall ------------------------
    // Same mismatched store (still model-beta over model-alpha vectors), but
    // a zero-lexical-hit query: recall comes back completely empty, and the
    // preserved funnel must STILL report the mismatch — never regressing to
    // a default `NotRequested` shell. Both pipelines.
    let cfg = RetrievalConfig::default();
    let (_r3, dbg3) = search_debug(&store, ZERO_LEXICAL_QUERY, "tester", &cfg).expect("legacy empty search");
    let f3 = dbg3.funnel.expect("legacy empty-recall funnel present");
    assert_eq!(
        f3.dense_execution,
        DenseExecution::ModelMismatch,
        "legacy empty recall preserves the mismatch truth: {:?}",
        f3.dense_execution
    );
    assert!(!f3.dense_ran, "mismatch means nothing scanned — dense_ran false even on empty recall");
    assert!(f3.eligible_revisions > 0, "the corpus is real; only recall was empty");

    let cfg_ad = RetrievalConfig { capture_funnel: true, ..Default::default() };
    let out_mm = search_adaptive_with_debug(&store, ZERO_LEXICAL_QUERY, &projects, "2026-06-01", 3, "", &cfg_ad, ExecutionTier::L4)
        .expect("adaptive mismatch search")
        .expect("adaptive terminating debug present");
    let (_resp_mm, _trace_mm, debug_mm) = out_mm;
    let af_mm = debug_mm.funnel.expect("adaptive empty-recall funnel present");
    assert_eq!(
        af_mm.dense_execution,
        DenseExecution::ModelMismatch,
        "adaptive empty recall preserves HybridView's actual mismatch status: {:?}",
        af_mm.dense_execution
    );
    assert!(!af_mm.dense_ran);

    // ---- F12 phase 3: QueryEmbeddingFailed on empty recall -----------------
    // Backend available, query embedding genuinely fails: the funnel's
    // `NotRequested` inside fetch must be upgraded to the honest failure
    // status — including on the empty-recall path. Both pipelines.
    mem_core::models::install_embedder(Arc::new(QueryFailingEmbedder { id: "model-gamma".to_string() }));
    let dir_qf = tempfile::tempdir().unwrap();
    let mut store_qf = Store::open(&dir_qf.path().join("qf.db")).unwrap();
    import(&mut store_qf, "rev-qf", "Routine minutes of the ferry cooperative and its maintenance schedule.");
    store_qf.rebuild_index().expect("rebuild");

    let (_r4, dbg4) = search_debug(&store_qf, ZERO_LEXICAL_QUERY, "tester", &cfg).expect("legacy qf search");
    let f4 = dbg4.funnel.expect("legacy qf funnel present");
    assert_eq!(
        f4.dense_execution,
        DenseExecution::QueryEmbeddingFailed,
        "failed query embedding on empty recall must surface as inference failure: {:?}",
        f4.dense_execution
    );
    assert!(!f4.dense_ran);

    let out_qf = search_adaptive_with_debug(&store_qf, ZERO_LEXICAL_QUERY, &projects, "2026-06-01", 3, "", &cfg_ad, ExecutionTier::L4)
        .expect("adaptive qf search")
        .expect("adaptive qf terminating debug present");
    let (_resp_qf, _trace_qf, debug_qf) = out_qf;
    let af_qf = debug_qf.funnel.expect("adaptive qf funnel present");
    assert_eq!(
        af_qf.dense_execution,
        DenseExecution::QueryEmbeddingFailed,
        "adaptive empty recall upgrades the hybrid round's failure exactly like the non-empty path: {:?}",
        af_qf.dense_execution
    );
    assert!(!af_qf.dense_ran);

    // ---- F14: targeted rescue inherits the hybrid round's dense truth ------
    // A passage with ZERO lexical overlap with the query, reachable only
    // through the structured fact graph: the hybrid fetch comes back empty
    // (reporting ModelMismatch — the store was embedded under a different
    // model), targeted evidence rescues the round, and the rescue view must
    // carry that typed truth forward instead of regressing to NotRequested.
    mem_core::models::install_embedder(Arc::new(TaggedEmbedder { id: "model-f14-alpha".to_string() }));
    let dir_f14 = tempfile::tempdir().unwrap();
    let mut store_f14 = Store::open(&dir_f14.path().join("f14.db")).unwrap();
    let prize_text = "She won the Pacific Chamber Prize in Portland. The ceremony took place in June.";
    import(&mut store_f14, "rev-prize", prize_text);
    store_f14.rebuild_index().expect("rebuild embeds under f14-alpha");
    let rows = mem_core::store::revision_passages(&store_f14, "rev-prize");
    let (prize_pid, _section, prize_ptext) = rows.into_iter().next().expect("prize passage");
    write_fact(&mut store_f14, "f-f14", "Alice", "Pacific Chamber Prize", &prize_pid, &prize_ptext, "Pacific Chamber Prize");
    // Swap the embedding identity BEFORE any migration: the dense scan must
    // refuse the mismatched space during the hybrid round.
    mem_core::models::install_embedder(Arc::new(TaggedEmbedder { id: "model-f14-beta".to_string() }));

    for top_k in [3usize, 6] {
        let cfg_f14 = RetrievalConfig { capture_funnel: true, top_k, ..Default::default() };
        let out = search_adaptive_with_debug(
            &store_f14,
            "Which trophy did Alice receive?",
            &projects,
            "2026-06-01",
            top_k,
            "",
            &cfg_f14,
            ExecutionTier::L4,
        )
        .expect("f14 search")
        .expect("f14 terminating debug present");
        let (_resp, trace, debug) = out;
        let funnel = debug.funnel.unwrap_or_else(|| panic!("top_k={top_k}: funnel present — steps: {:?}", trace.steps));
        assert!(
            !funnel.l1_targeted_ids.is_empty(),
            "top_k={top_k}: targeted resolution found the fact-grounded passage: {:?}",
            funnel.l1_targeted_ids
        );
        assert!(
            funnel.pool_ids.iter().any(|p| p == &prize_pid),
            "top_k={top_k}: the rescue passage reached the pool: {:?}",
            funnel.pool_ids
        );
        assert_eq!(
            funnel.dense_execution,
            DenseExecution::ModelMismatch,
            "top_k={top_k}: the rescue must inherit the hybrid round's mismatch truth, never a NotRequested shell: {:?}",
            funnel.dense_execution
        );
        assert!(!funnel.dense_ran, "top_k={top_k}: a mismatched scan never ran — dense_ran false");
    }
}
