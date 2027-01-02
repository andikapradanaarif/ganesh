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
    // H15: honor explicitly configured env dirs — when the operator points
    // a model dir at /nonexistent the scenario must skip cleanly instead
    // of overriding the operator's configuration with the fixture default.
    let configured = |suffix: &str, dir: &str| -> bool {
        match mem_brand::env_var(suffix) {
            Ok(v) if !v.is_empty() => std::path::Path::new(&v).join("model-int8.onnx").exists(),
            _ => {
                std::env::set_var(format!("MEM_{suffix}"), format!("{root}/{dir}"));
                std::path::Path::new(&format!("{root}/{dir}/model-int8.onnx")).exists()
            }
        }
    };
    let weights = configured("EMBEDDER_MODEL_DIR", "embedder-model")
        && configured("RERANKER_MODEL_DIR", "reranker-model")
        && configured("QA_VERIFIER_MODEL_DIR", "qa-verifier-model");
    weights && mem_core::embed::available() && mem_core::rerank::available()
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
// -------------------------------------------------------------------
// S1: predicate-level claim alignment. The decoy passage is grounded by a
// real effective fact whose OBJECT text shares the claim's content words
// ("where Ben lives") while its predicate (asked_about) asserts nothing
/// about where Alice lives — object overlap must never certify L1.
// -------------------------------------------------------------------
struct DecoyFact<'a> {
    key: &'a str,
    predicate: &'a str,
    object_text: &'a str,
    object_entity: Option<&'a str>,
    passage_id: &'a str,
    passage_text: &'a str,
    needle: &'a str,
}

fn write_decoy_fact(store: &mut Store, f: &DecoyFact<'_>) {
    let spec = mem_core::facts::FactWriteSpec {
        idempotency_key: f.key.into(), project: "alpha".into(), scope: String::new(),
        subject: "Alice".into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: f.predicate.into(), object_text: f.object_text.into(),
        object_entity: f.object_entity.map(|s| s.to_string()), object_entity_aliases: vec![],
        slot_cardinality: "multi".into(), valid_from: Some("2025-01-01".into()),
        authority: 0, extractor_id: "test".into(), tags: Vec::new(), fact_semantics: String::new(),
        supports: vec![support_json(f.passage_id, f.passage_text, f.needle)],
        support_groups: vec![],
    };
    mem_core::facts::write::upsert_fact(store, &spec).expect("write fact");
}

#[test]
fn object_overlap_grounded_decoy_escalates_and_selects_truth() {
    if !configure_local_models() {
        eprintln!("models unavailable — skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("s1decoy.db")).unwrap();
    imp(&mut store, "r-answer", "answer", "Alice lives in London. She moved there in 2021.");
    imp(&mut store, "r-decoy", "decoy", "Alice asked where Ben lives. Ben lives in Paris.");
    imp(&mut store, "r-fill", "filler", "The weather report discusses rain and wind across the region.");
    imp(&mut store, "r-fill2", "filler2", "City transit authorities published the updated bus schedule for commuters.");
    imp(&mut store, "r-fill3", "filler3", "The botanical garden opened a new greenhouse for tropical orchids.");
    imp(&mut store, "r-fill4", "filler4", "Regional chess clubs organized a weekend tournament for amateur players.");
    store.rebuild_index().expect("rebuild");
    // The decoy passage is genuinely grounded — but by a claim-irrelevant
    // fact whose object text echoes the query's claim words.
    let pid_decoy = mem_core::store::first_passage_id(&store, "r-decoy").expect("pid decoy");
    write_decoy_fact(&mut store, &DecoyFact {
        key: "fact-s1", predicate: "asked_about", object_text: "where Ben lives", object_entity: None,
        passage_id: &pid_decoy, passage_text: "Alice asked where Ben lives. Ben lives in Paris.",
        needle: "Alice asked where Ben lives",
    });
    store.rebuild_index().expect("rebuild");

    let cfg = RetrievalConfig::default();
    let (resp, trace) = search_adaptive(&store, "Where does Alice live?", &projects(), "2026-06-01", 3, "", &cfg, ExecutionTier::L4).expect("search");
    // L1 must never certify on the object-overlap decoy corroboration.
    for step in &trace.steps {
        if step.tier == ExecutionTier::L1 {
            assert_ne!(
                step.outcome, mem_core::types::ExecutionOutcome::Satisfied,
                "(Alice, asked_about, 'where Ben lives') must never satisfy L1: {:?}",
                trace.steps
            );
        }
    }
    // The ladder escalates to the reranking tiers and the cross-encoder
    // prefers the genuinely answering passage.
    assert!(
        trace.steps.iter().any(|s| matches!(s.tier, ExecutionTier::L2 | ExecutionTier::L3)),
        "escalates past L1: {:?}",
        trace.steps
    );
    assert_eq!(resp.status, "ok", "strict mode answers the well-covered question: {}", resp.status);
    let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(ids.iter().any(|id| id.starts_with("r-answer#")), "selects the truthful London passage: {ids:?}");
    // The cross-encoder ranks the genuinely answering passage first — the
    // topically-adjacent decoy may appear in a wide selection but never
    // outranks the truth.
    assert!(ids.first().is_some_and(|id| id.starts_with("r-answer#")), "the truthful passage is the top-ranked selection: {ids:?}");

    // Positive control: replace the grounding with a claim-aligned fact —
    // (Alice, lives_in, London) corroborates and the answer is London.
    let dir2 = tempfile::tempdir().unwrap();
    let mut store2 = Store::open(&dir2.path().join("s1control.db")).unwrap();
    imp(&mut store2, "r-answer", "answer", "Alice lives in London. She moved there in 2021.");
    imp(&mut store2, "r-decoy", "decoy", "Alice asked where Ben lives. Ben lives in Paris.");
    imp(&mut store2, "r-fill", "filler", "The weather report discusses rain and wind across the region.");
    imp(&mut store2, "r-fill2", "filler2", "City transit authorities published the updated bus schedule for commuters.");
    imp(&mut store2, "r-fill3", "filler3", "The botanical garden opened a new greenhouse for tropical orchids.");
    imp(&mut store2, "r-fill4", "filler4", "Regional chess clubs organized a weekend tournament for amateur players.");
    store2.rebuild_index().expect("rebuild");
    let pid_answer = mem_core::store::first_passage_id(&store2, "r-answer").expect("pid answer");
    write_decoy_fact(&mut store2, &DecoyFact {
        key: "fact-s1c", predicate: "lives_in", object_text: "London", object_entity: Some("London"),
        passage_id: &pid_answer, passage_text: "Alice lives in London. She moved there in 2021.",
        needle: "Alice lives in London",
    });
    store2.rebuild_index().expect("rebuild");
    let (resp2, _trace2) = search_adaptive(&store2, "Where does Alice live?", &projects(), "2026-06-01", 3, "", &cfg, ExecutionTier::L4).expect("search control");
    assert_eq!(resp2.status, "ok", "control answers: {}", resp2.status);
    let ids2: Vec<&str> = resp2.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(ids2.iter().any(|id| id.starts_with("r-answer#")), "control selects London: {ids2:?}");
}

// -------------------------------------------------------------------
// U2: end-to-end insertion-order invariance with real models — two stores
// with identical logical content written in reverse physical order must
// produce byte-identical adaptive responses and L4 trace counters.
// -------------------------------------------------------------------
fn invariance_store(dir: &std::path::Path, reverse: bool) -> Store {
    let mut store = Store::open(dir).unwrap();
    imp(&mut store, "r-base", "baseart", "Alice and Zoe compared their music award collections over lunch at the festival.");
    imp(&mut store, "r-details", "detailart", "The registry records every medal certificate and trophy engraving in the archive.");
    store.rebuild_index().expect("rebuild");
    let pb = mem_core::store::first_passage_id(&store, "r-details").expect("pid details");
    let base_text = "The registry records every medal certificate and trophy engraving in the archive.";
    let mut keys: Vec<(String, String, String, String)> = Vec::new();
    for i in 0..110 {
        let subject = if i % 2 == 0 { "Alice" } else { "Zoe" };
        keys.push((format!("match-{i}"), subject.to_string(), format!("musicawardrel{i}"), format!("2025-{:02}-15", (i % 12) + 1)));
    }
    for i in 0..24 {
        let subject = if i % 2 == 0 { "Zoe" } else { "Alice" };
        keys.push((format!("recent-{i}"), subject.to_string(), format!("recentrel{i}"), "2026-03-01".to_string()));
    }
    if reverse {
        keys.reverse();
    }
    for (key, subject, predicate, valid_from) in &keys {
        let spec = mem_core::facts::FactWriteSpec {
            idempotency_key: key.clone(), project: "alpha".into(), scope: String::new(),
            subject: subject.clone(), subject_aliases: vec![], entity_kind: "person".into(),
            predicate: predicate.clone(), object_text: "music award collection".into(),
            object_entity: None, object_entity_aliases: vec![],
            slot_cardinality: "multi".into(), valid_from: Some(valid_from.clone()),
            authority: 0, extractor_id: "test".into(), tags: Vec::new(), fact_semantics: String::new(),
            supports: vec![support_json(&pb, base_text, "medal certificate")],
            support_groups: vec![],
        };
        mem_core::facts::write::upsert_fact(&mut store, &spec).expect("write fact");
    }
    store.rebuild_index().expect("rebuild");
    store
}

#[test]
fn l4_end_to_end_is_insertion_order_independent() {
    if !configure_local_models() {
        eprintln!("models unavailable — skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let store_fwd = invariance_store(&dir.path().join("fwd.db"), false);
    let store_rev = invariance_store(&dir.path().join("rev.db"), true);
    let query = "Compare Alice and Zoe on music awards.";
    let cfg = RetrievalConfig::default();
    // Graph-level invariance
    let graph = |store: &Store| {
        let seeds = mem_core::facts::graph_read::resolve_query_entities_indexed(store, query, &projects(), 8).expect("seeds");
        let terms: Vec<String> = vec!["music".to_string(), "award".to_string()];
        let read = mem_core::facts::graph_read::BridgeRead {
            seeds: &seeds, uncovered_terms: &terms, projects: &projects(), as_of: "2026-06-01", scope: "",
        };
        mem_core::facts::graph_read::effective_bridge_graph(store, &read)
            .expect("graph")
            .iter()
            .map(|f| (f.subject_entity_id.clone(), f.predicate.clone(), f.passage_ids.clone()))
            .collect::<Vec<_>>()
    };
    let (g_fwd, g_rev) = (graph(&store_fwd), graph(&store_rev));
    assert!(!g_fwd.is_empty(), "fixture non-vacuous");
    assert_eq!(g_fwd, g_rev, "effective bridge graph byte-identical across insertion orders");
    // End-to-end invariance
    let (resp_fwd, trace_fwd) = search_adaptive(&store_fwd, query, &projects(), "2026-06-01", 6, "", &cfg, ExecutionTier::L4).expect("fwd search");
    let (resp_rev, trace_rev) = search_adaptive(&store_rev, query, &projects(), "2026-06-01", 6, "", &cfg, ExecutionTier::L4).expect("rev search");
    // Parity invariance, end to end. (On this minimal corpus every passage
    // lands in the dense-recall pool, so bridge counters are structurally
    // zero — the non-vacuous ordering invariant is the graph assertion
    // above, which carries real crowd slots through the scan windows.)
    assert_eq!(trace_fwd.l4_candidates_found, trace_rev.l4_candidates_found, "l4_candidates_found identical");
    assert_eq!(trace_fwd.l4_passages_selected, trace_rev.l4_passages_selected, "l4_passages_selected identical");
    let pids = |r: &mem_core::types::SearchResponse| r.passages.iter().map(|p| p.passage_id.clone()).collect::<Vec<_>>();
    assert_eq!(resp_fwd.status, resp_rev.status, "status identical");
    assert_eq!(pids(&resp_fwd), pids(&resp_rev), "returned passage IDs byte-identical across insertion orders");
}

// -------------------------------------------------------------------
// U1: mirrored directional regression — 8 directional shapes x 4 fact
// coverage states (neither / decoy-only / answer-only / both). The decoy
// is always the ROLE-INVERTED claim-aligned fact: identical predicate
// alignment, wrong grammatical role. Adaptive must match legacy L3 in
// every cell of the matrix — the L1 early-exit may never certify a
// directional rivalry or an inverted-role decoy.
// -------------------------------------------------------------------
struct RoleFact<'a> {
    key: &'a str,
    subject: &'a str,
    predicate: &'a str,
    object: &'a str,
    passage_id: &'a str,
    passage_text: &'a str,
    needle: &'a str,
}

fn write_role_fact(store: &mut Store, f: &RoleFact<'_>) {
    let spec = mem_core::facts::FactWriteSpec {
        idempotency_key: f.key.into(), project: "alpha".into(), scope: String::new(),
        subject: f.subject.into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: f.predicate.into(), object_text: f.object.into(),
        object_entity: Some(f.object.to_string()), object_entity_aliases: vec![],
        slot_cardinality: "multi".into(), valid_from: Some("2025-01-01".into()),
        authority: 0, extractor_id: "test".into(), tags: Vec::new(), fact_semantics: String::new(),
        supports: vec![support_json(f.passage_id, f.passage_text, f.needle)],
        support_groups: vec![],
    };
    mem_core::facts::write::upsert_fact(store, &spec).expect("write fact");
}

#[test]
fn mirrored_directional_shapes_match_legacy_l3() {
    if !configure_local_models() {
        eprintln!("models unavailable — skipping");
        return;
    }
    let cfg = RetrievalConfig::default();
    // (shape label, query, answer (subject, predicate, object), decoy-inverted (subject, predicate, object), answer sentence, decoy sentence)
    type FactTriple = (&'static str, &'static str, &'static str);
    type ShapeRow = (&'static str, &'static str, FactTriple, FactTriple, &'static str, &'static str);
    let shapes: Vec<ShapeRow> = vec![
        ("hire-subj", "Who did Alice hire?",
            ("Alice", "hired", "Ben"), ("Ben", "hired", "Alice"),
            "Alice hired Ben as the studio engineer in March.", "Ben hired Alice as the studio engineer in March."),
        ("hire-obj", "Who hired Alice?",
            ("Ben", "hired", "Alice"), ("Alice", "hired", "Ben"),
            "Ben hired Alice as the studio engineer in March.", "Alice hired Ben as the studio engineer in March."),
        ("manage-subj", "Who does Alice manage?",
            ("Alice", "manages", "Carol"), ("Carol", "manages", "Alice"),
            "Alice manages Carol on the platform team.", "Carol manages Alice on the platform team."),
        ("manage-obj", "Who manages Alice?",
            ("Carol", "manages", "Alice"), ("Alice", "manages", "Carol"),
            "Carol manages Alice on the platform team.", "Alice manages Carol on the platform team."),
        ("report-subj", "Who does Alice report to?",
            ("Alice", "reports_to", "Dan"), ("Dan", "reports_to", "Alice"),
            "Alice reports to Dan since the reorg.", "Dan reports to Alice since the reorg."),
        ("report-obj", "Who reports to Alice?",
            ("Dan", "reports_to", "Alice"), ("Alice", "reports_to", "Dan"),
            "Dan reports to Alice since the reorg.", "Alice reports to Dan since the reorg."),
        ("location-subj", "Where does Alice live?",
            ("Alice", "lives_in", "London"), ("Ben", "lives_with", "Alice"),
            "Alice lives in London near the river.", "Ben lives with Alice in a shared flat."),
        ("founding-obj", "Who founded Acme?",
            ("Priya", "founded", "Acme"), ("Acme", "founded_by", "Priya"),
            "Priya Raman founded Acme in a small workshop.", "Acme was founded by Priya in a small workshop."),
    ];
    for coverage in ["neither", "decoy-only", "answer-only", "both"] {
        for (label, query, answer, decoy, answer_text, decoy_text) in &shapes {
            let dir = tempfile::tempdir().unwrap();
            let dbname = format!("dir-{}-{}.db", label.replace('-', ""), coverage.replace('-', ""));
            let mut store = Store::open(&dir.path().join(dbname)).unwrap();
            imp(&mut store, "r-answer", "ansart", answer_text);
            imp(&mut store, "r-decoy", "decoyart", decoy_text);
            imp(&mut store, "r-fill", "filler", "The weekly newsletter covers office plants and cafeteria menus.");
            store.rebuild_index().expect("rebuild");
            let pa = mem_core::store::first_passage_id(&store, "r-answer").expect("pid answer");
            let pd = mem_core::store::first_passage_id(&store, "r-decoy").expect("pid decoy");
            if matches!(coverage, "answer-only" | "both") {
                write_role_fact(&mut store, &RoleFact { key: &format!("fact-answer-{label}"), subject: answer.0, predicate: answer.1, object: answer.2, passage_id: &pa, passage_text: answer_text, needle: answer_text });
            }
            if matches!(coverage, "decoy-only" | "both") {
                write_role_fact(&mut store, &RoleFact { key: &format!("fact-decoy-{label}"), subject: decoy.0, predicate: decoy.1, object: decoy.2, passage_id: &pd, passage_text: decoy_text, needle: decoy_text });
            }
            store.rebuild_index().expect("rebuild");
            let cell = format!("{label}/{coverage}");
            assert_adaptive_matches_legacy_l3(&store, &cell, query, &cfg, "2026-06-01");
        }
    }
}

// -------------------------------------------------------------------
// H16: 7-case narrow strict-query adversarial suite. Every fixture pairs
// the correct answer passage with a competitive distractor so the fused
// pool is a genuine two-candidate race — ordinal retriever agreement
// alone must never certify these at L2. Adaptive must escalate to the L3
// cross-encoder and return exactly what the legacy L3 pipeline returns.
// -------------------------------------------------------------------
fn assert_adaptive_matches_legacy_l3(
    store: &Store,
    label: &str,
    query: &str,
    cfg: &RetrievalConfig,
    as_of: &str,
) {
    let legacy = mem_core::search::search_full(store, query, &projects(), as_of, 3, "", cfg).expect("legacy search");
    let (adaptive, trace) = search_adaptive(store, query, &projects(), as_of, 3, "", cfg, ExecutionTier::L4).expect("adaptive search");
    let pids = |r: &mem_core::types::SearchResponse| {
        r.passages.iter().map(|p| p.passage_id.clone()).collect::<Vec<_>>()
    };
    assert_eq!(
        adaptive.status, legacy.status,
        "{label}: adaptive status matches legacy L3 (legacy {:?} vs adaptive {:?})",
        legacy.status, adaptive.status
    );
    assert_eq!(
        pids(&adaptive), pids(&legacy),
        "{label}: adaptive passages match legacy L3 exactly (legacy {:?} vs adaptive {:?}; trace {:?})",
        pids(&legacy), pids(&adaptive), trace.steps
    );
}

#[test]
fn narrow_adversarial_seven_of_seven_match_legacy_l3() {
    if !configure_local_models() {
        eprintln!("models unavailable — skipping");
        return;
    }
    let cfg = RetrievalConfig::default();

    // Case 1: "Where does Alice live?" — correct answer vs flatmate guide.
    {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("c1.db")).unwrap();
        imp(&mut store, "c1-correct", "alice", "Alice lives in London. She moved there for work in 2021.");
        imp(&mut store, "c1-decoy", "alice-guide", "Alice's flatmate wrote a guide about the places Alice likes to visit.");
        store.rebuild_index().unwrap();
        assert_adaptive_matches_legacy_l3(&store, "case1 alice-lives", "Where does Alice live?", &cfg, "2026-06-01");
    }

    // Case 2: historical distractor — Berlin superseded by London.
    {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("c2.db")).unwrap();
        let mut e1 = entry("c2-old", "alice-hist", "Alice lives in Berlin. She has been there since 2015.");
        e1.effective_from = Some("2020-01-01".into());
        e1.effective_until = Some("2022-01-01".into());
        store.import_snapshot(&e1, "Alice lives in Berlin. She has been there since 2015.".as_bytes()).expect("import old");
        let mut e2 = entry("c2-new", "alice-now", "Alice lives in London. She relocated from Berlin in 2022.");
        e2.effective_from = Some("2022-01-01".into());
        e2.supersedes = Some("c2-old".into());
        store.import_snapshot(&e2, "Alice lives in London. She relocated from Berlin in 2022.".as_bytes()).expect("import new");
        store.rebuild_index().unwrap();
        assert_adaptive_matches_legacy_l3(&store, "case2 historical-distractor", "Where does Alice live?", &cfg, "2026-06-01");
    }

    // Case 3: "What is Alice's favorite color?" — teal vs color chatter.
    {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("c3.db")).unwrap();
        imp(&mut store, "c3-correct", "alice", "Alice's favorite color is teal. She picked it for her bike frame.");
        imp(&mut store, "c3-decoy", "colors", "Alice talked about colors with her favorite aunt over the weekend.");
        store.rebuild_index().unwrap();
        assert_adaptive_matches_legacy_l3(&store, "case3 favorite-color", "What is Alice's favorite color?", &cfg, "2026-06-01");
    }

    // Case 4: "Who founded Acme?" — founder vs founding-team chatter.
    {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("c4.db")).unwrap();
        imp(&mut store, "c4-correct", "acme", "Priya Raman founded Acme in 2015. The company started in a small workshop.");
        imp(&mut store, "c4-decoy", "acme-team", "The Acme founding team included early investors and the person who founded the original idea workshop.");
        store.rebuild_index().unwrap();
        assert_adaptive_matches_legacy_l3(&store, "case4 founded-acme", "Who founded Acme?", &cfg, "2026-06-01");
    }

    // Case 5: "Where was Alice born?" — Lisbon vs travel chatter.
    {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("c5.db")).unwrap();
        imp(&mut store, "c5-correct", "alice", "Alice was born in Lisbon. Her family moved away when she was six.");
        imp(&mut store, "c5-decoy", "alice-travel", "Alice was born into a traveling family and keeps a journal of cities she visits.");
        store.rebuild_index().unwrap();
        assert_adaptive_matches_legacy_l3(&store, "case5 born", "Where was Alice born?", &cfg, "2026-06-01");
    }

    // Case 6: "Who created Node.js?" — the canonical competitive pair.
    {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("c6.db")).unwrap();
        imp(&mut store, "c6-correct", "node", "Ryan Dahl created Node.js in 2009. Node.js is a JavaScript runtime built on the V8 engine.");
        imp(&mut store, "c6-decoy", "node-guide", "Node.js guide. Node.js is a JavaScript runtime. This guide explains Node.js modules.");
        store.rebuild_index().unwrap();
        assert_adaptive_matches_legacy_l3(&store, "case6 nodejs", "Who created Node.js?", &cfg, "2026-06-01");
    }

    // Case 7: "When did Alice graduate?" — year vs ceremony chatter.
    {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("c7.db")).unwrap();
        imp(&mut store, "c7-correct", "alice", "Alice graduated in 2018. Her degree ceremony was held in the main hall.");
        imp(&mut store, "c7-decoy", "alice-ceremony", "Alice attended the graduate ceremony where students celebrate after they graduate.");
        store.rebuild_index().unwrap();
        assert_adaptive_matches_legacy_l3(&store, "case7 graduate", "When did Alice graduate?", &cfg, "2026-06-01");
    }
}
// -------------------------------------------------------------------
// H7: late-window scoring parity — the adaptive parallel-small path and
// the legacy scoring path produce identical scores on pools of every
// shape, including a >300-word passage whose answer sits in the trailing
// window. End-to-end, adaptive L3 and legacy L3 rank identically.
// -------------------------------------------------------------------
fn long_trailing_answer_passage() -> String {
    let filler = (0..310).map(|i| format!("fillerword{i}")).collect::<Vec<_>>().join(" ");
    format!("{filler} The cathedral of Chartres was completed in 1220 according to the parish ledger.")
}

#[test]
fn late_window_scoring_parity_pool_shapes() {
    if !configure_local_models() {
        eprintln!("models unavailable — skipping");
        return;
    }
    let question = "When was the cathedral of Chartres completed?";
    let long_passage = long_trailing_answer_passage();
    assert!(long_passage.split_whitespace().count() > 300, "fixture passage exceeds the front window");
    let short: Vec<String> = (0..8).map(|i| format!("Short unrelated passage number {i} about gardening and weather.")).collect();
    for pool_size in [1usize, 2, 8, 9] {
        // Pool: the long passage plus (pool_size - 1) short distractors.
        let mut pool: Vec<String> = vec![long_passage.clone()];
        for s in short.iter().take(pool_size - 1) {
            pool.push(s.clone());
        }
        let legacy = mem_core::rerank::score_batch(question, &pool).expect("legacy scoring available with models");
        let adaptive = mem_core::rerank::score_batch_parallel_small(question, &pool).expect("adaptive scoring available with models");
        assert_eq!(legacy.len(), adaptive.len(), "pool {pool_size}: same shape");
        let argmax = |v: &[f32]| v.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).map(|(i, _)| i);
        assert_eq!(
            argmax(&adaptive), argmax(&legacy),
            "pool {pool_size}: identical top-1 ranking parity (legacy {:?} vs adaptive {:?})",
            legacy, adaptive
        );
        assert_eq!(
            argmax(&legacy), Some(0),
            "pool {pool_size}: the late-window rescue surfaces the trailing answer as top-1: {legacy:?}"
        );
        // Ranking-level parity is the contract: batch padding composition
        // differs inherently between single-session and distributed worker
        // scoring (pre-existing exact-parallel behavior), so individual
        // logits may wobble in the 1e-2 range while rankings stay exact.
        for (l, a) in legacy.iter().zip(adaptive.iter()) {
            assert!((l - a).abs() < 0.05, "pool {pool_size}: scores track closely (legacy {l} vs adaptive {a})");
        }
    }
}

#[test]
fn late_window_end_to_end_l3_parity() {
    if !configure_local_models() {
        eprintln!("models unavailable — skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("late.db")).unwrap();
    imp(&mut store, "r-long", "cathedral", &long_trailing_answer_passage());
    imp(&mut store, "r-distract", "garden", "Gardening in spring requires patience. The weather determines planting schedules for most vegetables.");
    store.rebuild_index().unwrap();
    let cfg = RetrievalConfig::default();
    let query = "When was the cathedral of Chartres completed?";
    let legacy = mem_core::search::search_full(&store, query, &projects(), "2026-06-01", 3, "", &cfg).expect("legacy");
    let (adaptive, _trace) = search_adaptive(&store, query, &projects(), "2026-06-01", 3, "", &cfg, ExecutionTier::L4).expect("adaptive");
    let pids = |r: &mem_core::types::SearchResponse| r.passages.iter().map(|p| p.passage_id.clone()).collect::<Vec<_>>();
    assert_eq!(pids(&adaptive), pids(&legacy), "adaptive L3 matches legacy L3 on trailing-window evidence");
    assert_eq!(adaptive.status, legacy.status);
}

// -------------------------------------------------------------------
// Hardening regressions exercising the real cross-encoder selection
// path — the rerank-ordered admission, reservation and Jaccard dedup
// logic that the model-less in-module harness never reaches (the
// no-reranker fallback selects by complementary marginal coverage
// with no near-duplicate suppression at all). Plans are injected
// exactly as in the in-module harness so every mechanic downstream of
// classification runs under the production models.
// -------------------------------------------------------------------

fn run_multihop_models(store: &Store, query: &str, top_k: usize, cfg: &RetrievalConfig) -> (mem_core::types::SearchResponse, mem_core::types::ExecutionTrace) {
    use mem_core::search::adaptive::AdaptiveNeed;
    use mem_core::search::plan;
    let mut driver = mem_core::search::adaptive::AdaptiveDriver::new(query, "2026-06-01", top_k, cfg, ExecutionTier::L4);
    let multihop_plan = plan::QueryPlan {
        intent: plan::QueryIntent::MultiHop,
        expanded_recall: top_k > 3,
        intent_weights: plan::IntentWeights::default(),
    };
    driver.set_query_embedding_and_plan(None, multihop_plan);
    loop {
        match driver.need() {
            AdaptiveNeed::Done => break,
            need => {
                driver.fetch_round(store, &projects(), "2026-06-01", "").expect("fetch");
                let _ = need;
                driver.evaluate_round();
            }
        }
    }
    driver.take_result().expect("adaptive result")
}

/// M6 (model-backed): same-seed, same-depth, non-conflicted near-duplicate
/// structured bridges must STILL deduplicate under the narrowed exemption —
/// they carry no independent claim — while the distinct-depth terminal
/// survives. Pre-narrowing the blanket both-structured exemption shipped
/// every structured near-duplicate, stuffing the head with redundant hop-1
/// noise.
#[test]
fn l4_m6_same_seed_near_duplicates_dedup_under_reranker() {
    if !configure_local_models() {
        eprintln!("models unavailable — skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("m6.db")).unwrap();
    // Two near-identical hop-1 statements of the SAME chain-root fact for the
    // same seed: token-Jaccard well above 0.7, same seed entity, same hop
    // depth, neither conflicted — the narrowed M6 exemption must NOT spare
    // them, so ordinary dedup keeps exactly one. The hop-2 terminal is
    // distinct-depth independent chain evidence and must survive.
    imp(&mut store, "r-m6x-dup1", "m6xdup",
        "Ottilie rehearses with the Brackenholm ensemble at the harbor hall every Friday evening through the spring season");
    imp(&mut store, "r-m6x-dup2", "m6xdup",
        "Ottilie rehearses with the Brackenholm ensemble at the harbor hall every Friday evening through the autumn season");
    imp(&mut store, "r-m6x-term", "m6xterm",
        "The Brackenholm ensemble wins the 2023 Elmridge Chamber Award in Norwood as jurors praised their precision");
    for i in 0..4 {
        imp(&mut store, &format!("r-m6x-noise-{i}"), &format!("m6xnoise{i}"),
            "The botanical garden extended its orchid exhibition through the summer months");
    }
    store.rebuild_index().expect("rebuild");
    let p1 = mem_core::store::first_passage_id(&store, "r-m6x-dup1").expect("p1");
    let p2 = mem_core::store::first_passage_id(&store, "r-m6x-dup2").expect("p2");
    let pt = mem_core::store::first_passage_id(&store, "r-m6x-term").expect("pt");
    let t1 = "Ottilie rehearses with the Brackenholm ensemble at the harbor hall every Friday evening through the spring season";
    let t2 = "Ottilie rehearses with the Brackenholm ensemble at the harbor hall every Friday evening through the autumn season";
    let tt = "The Brackenholm ensemble wins the 2023 Elmridge Chamber Award in Norwood as jurors praised their precision";
    write_role_fact(&mut store, &RoleFact { key: "fact-m6x-l1a", subject: "Ottilie", predicate: "rehearses_with", object: "Brackenholm", passage_id: &p1, passage_text: t1, needle: "Ottilie rehearses with the Brackenholm ensemble" });
    write_role_fact(&mut store, &RoleFact { key: "fact-m6x-l1b", subject: "Ottilie", predicate: "rehearses_with", object: "Brackenholm", passage_id: &p2, passage_text: t2, needle: "Ottilie rehearses with the Brackenholm ensemble" });
    write_role_fact(&mut store, &RoleFact { key: "fact-m6x-l2", subject: "Brackenholm", predicate: "won_award", object: "Elmridge Chamber Award", passage_id: &pt, passage_text: tt, needle: "The Brackenholm ensemble wins the 2023 Elmridge Chamber Award" });
    store.rebuild_index().expect("rebuild");
    let cfg = RetrievalConfig { include_abstained_passages: true, capture_funnel: true, ..RetrievalConfig::default() };
    let (resp, trace) = run_multihop_models(&store, "What award does the ensemble that Ottilie rehearses with win?", 5, &cfg);
    assert_eq!(trace.tier_executed, ExecutionTier::L4, "reaches L4: {:?}", trace.steps);
    let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
    let dup_count = [p1.as_str(), p2.as_str()].iter().filter(|pid| ids.contains(*pid)).count();
    assert!(dup_count <= 1,
        "same-seed same-depth non-conflicted near-duplicates must still deduplicate under the reranker: {ids:?}");
    assert!(ids.contains(&pt.as_str()),
        "the distinct-depth terminal — independent chain evidence — survives: {ids:?}");
}

/// M1 + M2 live scenario (model-backed): a 2-hop wh-question whose hop-2
/// answering passage ranks inside l3_top[..3] on lexical strength must
/// ACCEPT — the top-3 residence never erases truth-verified chain
/// provenance, so chain-scoped coverage sees the answering passage. This is
/// the exact live reproduction that motivated the hardening: pre-fix the
/// read abstained because the answering passage was chain-excluded.
#[test]
fn l4_m1_top3_resident_terminal_accepts_under_reranker() {
    if !configure_local_models() {
        eprintln!("models unavailable — skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("m1.db")).unwrap();
    imp(&mut store, "r-m1x-direct", "m1xdirect",
        "Otto performs with the Brassvale group at ensemble rehearsals every Monday evening");
    imp(&mut store, "r-m1x-term", "m1xterm",
        "The Brassvale group earned the Golden Horn Prize in spring, the prize every ensemble earns");
    for i in 0..4 {
        imp(&mut store, &format!("r-m1x-noise-{i}"), &format!("m1xnoise{i}"),
            "The municipal council renewed mooring permits along the northern quay in early autumn");
    }
    store.rebuild_index().expect("rebuild");
    let pd = mem_core::store::first_passage_id(&store, "r-m1x-direct").expect("pd");
    let pt = mem_core::store::first_passage_id(&store, "r-m1x-term").expect("pt");
    let td = "Otto performs with the Brassvale group at ensemble rehearsals every Monday evening";
    let tt = "The Brassvale group earned the Golden Horn Prize in spring, the prize every ensemble earns";
    write_role_fact(&mut store, &RoleFact { key: "fact-m1x-l1", subject: "Otto", predicate: "member_of", object: "Brassvale", passage_id: &pd, passage_text: td, needle: "Otto performs with the Brassvale group" });
    write_role_fact(&mut store, &RoleFact { key: "fact-m1x-l2", subject: "Brassvale", predicate: "won_award", object: "Golden Horn Prize", passage_id: &pt, passage_text: tt, needle: "The Brassvale group earned the Golden Horn Prize" });
    store.rebuild_index().expect("rebuild");
    let cfg = RetrievalConfig::default();
    for top_k in [5usize, 3] {
        let (resp, trace) = run_multihop_models(&store, "What prize did the group that Otto performs with earn?", top_k, &cfg);
        assert_eq!(trace.tier_executed, ExecutionTier::L4, "top_k {top_k} reaches L4: {:?}", trace.steps);
        assert_eq!(resp.status, "ok",
            "top_k {top_k}: hop-2 answering passage resident in l3_top[..3] must accept — provenance survives top-3 residence: {:?}", resp.status);
        let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
        assert!(ids.contains(&pt.as_str()), "top_k {top_k}: the answering terminal ships: {ids:?}");
    }
}

/// R1 Scenario B (model-backed): cross-predicate `contradicts` edge
/// (`won_award` <-> `received_prize`) under the real cross-encoder, embedder,
/// and QA verifier across top_k = 1..=5.
#[test]
fn l4_r1_cross_predicate_contradicts_under_reranker() {
    if !configure_local_models() {
        eprintln!("models unavailable — skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("r1b.db")).unwrap();
    imp(&mut store, "r-r1bx-d", "r1bxd",
        "Vespera plays cello with the Ashvale ensemble during Tuesday rehearsals");
    imp(&mut store, "r-r1bx-1", "r1bx1",
        "The Ashvale ensemble earned the 2024 Sapphire Prize in Lisbon");
    imp(&mut store, "r-r1bx-2", "r1bx2",
        "The Ashvale ensemble earned the 2024 Emerald Prize in Lisbon");
    store.rebuild_index().expect("rebuild");
    let pd = mem_core::store::first_passage_id(&store, "r-r1bx-d").expect("pd");
    let p1 = mem_core::store::first_passage_id(&store, "r-r1bx-1").expect("p1");
    let p2 = mem_core::store::first_passage_id(&store, "r-r1bx-2").expect("p2");
    let td = "Vespera plays cello with the Ashvale ensemble during Tuesday rehearsals";
    let t1 = "The Ashvale ensemble earned the 2024 Sapphire Prize in Lisbon";
    let t2 = "The Ashvale ensemble earned the 2024 Emerald Prize in Lisbon";
    let write_id = |store: &mut Store, f: &RoleFact<'_>| -> String {
        let spec = mem_core::facts::FactWriteSpec {
            idempotency_key: f.key.into(), project: "alpha".into(), scope: String::new(),
            subject: f.subject.into(), subject_aliases: vec![], entity_kind: "group".into(),
            predicate: f.predicate.into(), object_text: f.object.into(),
            object_entity: Some(f.object.to_string()), object_entity_aliases: vec![],
            slot_cardinality: "multi".into(), valid_from: Some("2025-01-01".into()),
            authority: 0, extractor_id: "test".into(), tags: Vec::new(), fact_semantics: String::new(),
            supports: vec![support_json(f.passage_id, f.passage_text, f.needle)],
            support_groups: vec![],
        };
        mem_core::facts::write::upsert_fact(store, &spec).expect("write fact").fact_id
    };
    write_id(&mut store, &RoleFact { key: "r1bx-l1", subject: "Vespera", predicate: "member_of", object: "Ashvale", passage_id: &pd, passage_text: td, needle: "Vespera plays cello with the Ashvale ensemble" });
    let f1 = write_id(&mut store, &RoleFact { key: "r1bx-f1", subject: "Ashvale", predicate: "won_award", object: "Sapphire Prize", passage_id: &p1, passage_text: t1, needle: "earned the 2024 Sapphire Prize" });
    let f2 = write_id(&mut store, &RoleFact { key: "r1bx-f2", subject: "Ashvale", predicate: "received_prize", object: "Emerald Prize", passage_id: &p2, passage_text: t2, needle: "earned the 2024 Emerald Prize" });
    mem_core::facts::edges::upsert_fact_edge(&mut store, &mem_core::facts::edges::FactEdgeSpec {
        project: "alpha".into(), from_fact_id: f1, to_fact_id: f2, edge_type: "contradicts".into(), revision: String::new(),
    }).expect("contradicts edge");
    store.rebuild_index().expect("rebuild");

    let cfg = RetrievalConfig::default();
    let q = "What prize did the ensemble that Vespera plays with earn?";
    for top_k in [1usize, 2, 3, 4, 5] {
        let (resp, _) = run_multihop_models(&store, q, top_k, &cfg);
        assert_ne!(resp.status, "ok", "top_k={top_k}: cross-predicate contradicts must NEVER return ok: {resp:?}");
        if top_k <= 2 {
            assert_eq!(resp.status, "insufficient_context", "top_k={top_k}: must fail closed: {resp:?}");
            assert!(resp.passages.is_empty());
        } else {
            let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
            assert_eq!(resp.status, "conflicting_evidence", "top_k={top_k}: must report conflicting_evidence: {resp:?}");
            assert!(ids.contains(&p1.as_str()) && ids.contains(&p2.as_str()), "top_k={top_k}: both branches ship: {ids:?}");
        }
    }
}
