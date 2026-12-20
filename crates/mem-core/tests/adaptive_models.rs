//! M4-B adaptive tier escalation against the real local ONNX models — the
//! model-dependent assertions that in-module tests cannot make: dense recall
//! actually runs, the cross-encoder actually scores, and ambiguous or
//! conflicting candidates escalate the full ladder to L3. Model-less CI
//! exits early exactly like semantic_intent.rs.

use mem_core::citation::sha256_hex;
use mem_core::search::adaptive::search_adaptive;
use mem_core::search::RetrievalConfig;
use mem_core::store::Store;
use mem_core::types::{ExecutionTier, ManifestEntry};

fn configure_local_models() -> bool {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");
    std::env::set_var("MEM_EMBEDDER_MODEL_DIR", format!("{root}/embedder-model"));
    std::env::set_var("MEM_RERANKER_MODEL_DIR", format!("{root}/reranker-model"));
    std::env::set_var("MEM_QA_VERIFIER_MODEL_DIR", format!("{root}/qa-verifier-model"));
    std::path::Path::new(&format!("{root}/embedder-model/model-int8.onnx")).exists()
        && std::path::Path::new(&format!("{root}/reranker-model/model-int8.onnx")).exists()
        && mem_core::embed::available()
        && mem_core::rerank::available()
}

fn entry(revision: &str, article: &str, text: &str) -> ManifestEntry {
    ManifestEntry {
        article_id: article.into(), title: article.into(), pageid: 0, revision: revision.into(),
        revision_url: String::new(), publisher: "t".into(), url: String::new(), license: "CC0".into(),
        license_url: String::new(), permission: "t".into(), retrieved: String::new(),
        bytes: text.len() as u64, sha256: sha256_hex(text.as_bytes()), file: String::new(),
        family: String::new(), effective_from: None, effective_until: None,
        occurred_at: Some("2026-01-01".into()), author: "a".into(), source_type: "log".into(),
        project: "alpha".into(), scope: String::new(), authority: 0, supersedes: None,
        supersede_mode: String::new(), claim_key: String::new(), audience: String::new(), supports: vec![],
    }
}

fn imp(store: &mut Store, revision: &str, article: &str, text: &str) {
    let e = entry(revision, article, text);
    store.import_snapshot(&e, text.as_bytes()).expect("import");
}

fn projects() -> Vec<String> {
    vec!["alpha".to_string(), "public".to_string()]
}

/// L3 rerank escalation: a genuine same-claim conflict across equally
/// authoritative independent revisions can never satisfy any early tier
/// (zero-conflict is an exit requirement everywhere), so the ladder climbs
/// the full L0 → L1 → L2 → L3 path, paying dense and cross-encoder
/// inference, and the terminal response surfaces the conflict exactly like
/// the legacy pipeline instead of picking a winner.
#[test]
fn conflicting_candidates_escalate_to_l3_with_rerank() {
    if !configure_local_models() {
        eprintln!("models unavailable — skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("l3conflict.db")).unwrap();
    let mut e1 = entry("r-blue", "banner-a", "The deployment banner is blue in the current release. The design team approved the palette in January.");
    e1.claim_key = "banner-color".into();
    store.import_snapshot(&e1, "The deployment banner is blue in the current release. The design team approved the palette in January.".as_bytes()).expect("import blue");
    let mut e2 = entry("r-green", "banner-b", "The deployment banner is green in the current release. The brand committee chose the new color in February.");
    e2.claim_key = "banner-color".into();
    store.import_snapshot(&e2, "The deployment banner is green in the current release. The brand committee chose the new color in February.".as_bytes()).expect("import green");
    store.rebuild_index().expect("rebuild");

    let cfg = RetrievalConfig::default();
    let (resp, trace) = search_adaptive(&store, "What color is the deployment banner in the current release?", &projects(), "2026-06-01", 3, "", &cfg, ExecutionTier::L4).expect("search");

    assert_eq!(resp.status, "conflicting_evidence", "the tie surfaces as conflict, never a winner: {}", resp.status);
    assert!(trace.rerank_used, "the cross-encoder ran on the way to L3: {trace:?}");
    assert!(trace.dense_used, "the dense retriever ran on the way to L3");
    assert!(
        trace.steps.iter().any(|s| s.tier == ExecutionTier::L3),
        "the ladder reached L3: {:?}", trace.steps
    );
    for step in &trace.steps {
        if matches!(step.tier, ExecutionTier::L0 | ExecutionTier::L1 | ExecutionTier::L2) {
            assert_ne!(
                step.outcome, mem_core::types::ExecutionOutcome::Satisfied,
                "no early tier may satisfy through a live conflict: {step:?}"
            );
        }
    }
    // Single intent at top_k 3 without multipart: L4 escalation criteria
    // never trigger, so the ladder terminates exactly at L3.
    assert_eq!(trace.tier_executed, ExecutionTier::L3, "terminates at L3: {:?}", trace.tier_executed);
}

/// Ambiguous diluted-coverage candidates: the query terms are spread across
/// distinct passages so no early tier can certify coverage or acceptance,
/// forcing escalation to the reranked tier even for a narrow read.
#[test]
fn ambiguous_low_coverage_escalates_to_l3() {
    if !configure_local_models() {
        eprintln!("models unavailable — skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("l3ambig.db")).unwrap();
    // Each passage holds only a fragment of the query's content terms;
    // nothing covers the union.
    imp(&mut store, "r-a", "frag-a", "Priya adopted a rescue greyhound in March.");
    imp(&mut store, "r-b", "frag-b", "The dog settled into the apartment quickly.");
    imp(&mut store, "r-c", "frag-c", "The kennel expanded its intake capacity this year.");
    imp(&mut store, "r-d", "noise-1", "Racing controversies led several states to ban the sport entirely.");
    imp(&mut store, "r-e", "noise-2", "Local volunteers organized a charity run benefiting animal rescues.");
    store.rebuild_index().expect("rebuild");

    let cfg = RetrievalConfig::default();
    let (resp, trace) = search_adaptive(
        &store,
        "Who adopted the rescue greyhound dog quickly into the apartment kennel household?",
        &projects(), "2026-06-01", 3, "", &cfg, ExecutionTier::L4,
    ).expect("search");

    assert!(trace.rerank_used, "cross-encoder inference ran: {trace:?}");
    assert!(trace.dense_used, "dense inference ran before the reranked tier");
    assert!(
        trace.steps.iter().any(|s| s.tier == ExecutionTier::L3),
        "reached L3: {:?}", trace.steps
    );
    // No early satisfied exit: coverage was spread too thin to certify.
    for step in &trace.steps {
        if matches!(step.tier, ExecutionTier::L0 | ExecutionTier::L1 | ExecutionTier::L2) {
            assert_ne!(step.outcome, mem_core::types::ExecutionOutcome::Satisfied, "thin coverage must not satisfy {} : {step:?}", step.tier.as_str());
        }
    }
    let _ = resp;
}

// ---------------------------------------------------------------
// K1 (F1) — the exact adversarial reviewer reproduction: a lexical
// decoy outcompeting the genuine answer must NEVER be certified by
// L1 without real entity/temporal corroboration.
// ---------------------------------------------------------------

fn support_json(passage_id: &str, text: &str, needle: &str) -> mem_core::facts::FactSupportInput {
    let start = text.find(needle).expect("needle in passage");
    mem_core::facts::FactSupportInput {
        passage_id: passage_id.into(),
        span_start: start,
        span_end: start + needle.len(),
        span_digest: mem_core::facts::sha256_span_prefix(&text.as_bytes()[start..start + needle.len()]),
    }
}

#[test]
fn adversarial_lexical_decoy_never_certifies_at_l1() {
    if !configure_local_models() {
        eprintln!("models unavailable — skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("k1adv.db")).unwrap();
    // The exact reviewer reproduction, zero entities in the fact graph.
    imp(&mut store, "r-decoy", "decoy", "Alice asked where Ben lives. Ben lives in Paris.");
    imp(&mut store, "r-answer", "answer", "Alice lives in London and spends the weekends in the countryside.");
    store.rebuild_index().expect("rebuild");

    let cfg = RetrievalConfig::default();
    let (resp, trace) = search_adaptive(&store, "Where does Alice live?", &projects(), "2026-06-01", 1, "", &cfg, ExecutionTier::L4).expect("search");
    // L1 must never certify the unchanged ambiguous lexical pool as an
    // "entity_temporal_direct_hit" — there are zero entities and zero
    // temporal anchors, so no corroboration channel exists at all.
    for step in &trace.steps {
        if step.tier == ExecutionTier::L1 {
            assert_ne!(step.reason, "entity_temporal_direct_hit", "uncorroborated L1 certification: {step:?}");
        }
    }
    // The terminal answer, if any, is the genuine evidence — the cross-
    // encoder prefers the passage that actually answers the question over
    // the topical decoy.
    if resp.status == "ok" {
        assert!(
            resp.passages.iter().all(|p| !p.text.contains("Ben lives in Paris")),
            "the decoy must never be the certified answer: {:?}",
            resp.passages.iter().map(|p| &p.text).collect::<Vec<_>>()
        );
    }
    // Control 1 — corroborated entity fact: when an effective fact genuinely
    // grounds the correct answer passage, L1 MAY terminate early — the
    // corroboration channel is what legitimizes the exit.
    let pid_answer = mem_core::store::first_passage_id(&store, "r-answer").expect("pid");
    let text_answer = "Alice lives in London and spends the weekends in the countryside.";
    let spec = mem_core::facts::FactWriteSpec {
        idempotency_key: "fact-k1".into(), project: "alpha".into(), scope: String::new(),
        subject: "Alice".into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: "lives_in".into(), object_text: "London".into(),
        object_entity: Some("London".into()), object_entity_aliases: vec![],
        slot_cardinality: "multi".into(), valid_from: Some("2025-01-01".into()),
        authority: 0, extractor_id: "test".into(), tags: Vec::new(), fact_semantics: String::new(),
        supports: vec![support_json(&pid_answer, text_answer, "Alice lives in London")],
        support_groups: vec![],
    };
    mem_core::facts::write::upsert_fact(&mut store, &spec).expect("write fact");
    store.rebuild_index().expect("rebuild");
    let (resp2, trace2) = search_adaptive(&store, "Where does Alice live?", &projects(), "2026-06-01", 1, "", &cfg, ExecutionTier::L4).expect("search2");
    // Corroborated or escalated — but never the decoy as a certified answer.
    if resp2.status == "ok" {
        assert!(
            resp2.passages.iter().all(|p| !p.text.contains("Ben lives in Paris")),
            "corroborated run never certifies the decoy either: {:?}",
            resp2.passages.iter().map(|p| &p.text).collect::<Vec<_>>()
        );
    }
    let _ = trace2;
}
