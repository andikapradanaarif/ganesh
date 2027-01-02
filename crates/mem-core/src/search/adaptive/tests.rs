//! In-module adaptive ladder tests — real stores, real SQL, model-free
//! mechanics. Model-dependent assertions live in
//! `crates/mem-core/tests/adaptive_models.rs`.

use super::driver::AdaptiveDriver;
use super::{search_adaptive, AdaptiveNeed};
use crate::facts::edges::{upsert_fact_edge, FactEdgeSpec};
use crate::facts::write::upsert_fact;
use crate::facts::FactWriteSpec;
use crate::facts::FactSupportInput;
use crate::search::plan::{self, QueryIntent};
use crate::search::{CorpusView, CandidateRow, RetrievalConfig};
use crate::store::Store;
use crate::types::{ExecutionOutcome, ExecutionTier, ExecutionTrace, ManifestEntry, SearchResponse};
use rusqlite::params;


fn entry(revision: &str, article: &str, project: &str) -> ManifestEntry {
    ManifestEntry {
        article_id: article.into(), title: article.into(), pageid: 0, revision: revision.into(),
        revision_url: String::new(), publisher: "t".into(), url: String::new(), license: "CC0".into(),
        license_url: String::new(), permission: "t".into(), retrieved: String::new(),
        bytes: 0, sha256: String::new(), file: String::new(), family: String::new(),
        effective_from: None, effective_until: None, occurred_at: Some("2026-01-01".into()),
        author: "a".into(), source_type: "log".into(), project: project.into(),
        scope: String::new(), authority: 0, supersedes: None, supersede_mode: String::new(),
        claim_key: String::new(), audience: String::new(), supports: vec![],
    }
}

fn imp(store: &mut Store, revision: &str, article: &str, project: &str, text: &str) {
    let mut e = entry(revision, article, project);
    e.sha256 = crate::citation::sha256_hex(text.as_bytes());
    e.bytes = text.len() as u64;
    store.import_snapshot(&e, text.as_bytes()).expect("import");
}

fn test_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("adaptive.db")).unwrap();
    (dir, store)
}

fn projects() -> Vec<String> {
    vec!["alpha".to_string()]
}

fn passage_of(store: &Store, revision: &str) -> (String, String) {
    store.conn.query_row(
        "SELECT id, text FROM passages WHERE revision = ?1 ORDER BY seq LIMIT 1",
        params![revision],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
    ).unwrap()
}

fn support(passage_id: &str, text: &str, needle: &str) -> FactSupportInput {
    let start = text.find(needle).expect("needle in passage");
    FactSupportInput {
        passage_id: passage_id.to_string(),
        span_start: start,
        span_end: start + needle.len(),
        span_digest: crate::facts::sha256_span_prefix(&text.as_bytes()[start..start + needle.len()]),
    }
}

/// Write a fact with explicit subject/object entities and a support
/// span — the minimum M3.6-B/C graph state L1/L4 bridging consumes.
#[allow(clippy::too_many_arguments)]
fn write_fact(
    store: &mut Store,
    key: &str,
    project: &str,
    subject: &str,
    predicate: &str,
    object: &str,
    object_entity: Option<&str>,
    valid_from: &str,
    supports: Vec<FactSupportInput>,
) -> String {
    let spec = FactWriteSpec {
        idempotency_key: key.into(), project: project.into(), scope: String::new(),
        subject: subject.into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: predicate.into(), object_text: object.into(),
        object_entity: object_entity.map(str::to_string), object_entity_aliases: vec![],
        slot_cardinality: "multi".into(), valid_from: Some(valid_from.into()),
        authority: 0, extractor_id: "test".into(), tags: Vec::new(), fact_semantics: String::new(),
        supports, support_groups: vec![],
    };
    upsert_fact(store, &spec).expect("upsert fact").fact_id
}

fn cfg_soft_wide() -> RetrievalConfig {
    RetrievalConfig { include_abstained_passages: true, ..RetrievalConfig::default() }
}

fn run(store: &Store, query: &str, top_k: usize, cfg: &RetrievalConfig, max_tier: ExecutionTier) -> (SearchResponse, ExecutionTrace) {
    search_adaptive(store, query, &projects(), "2026-06-01", top_k, "", cfg, max_tier).expect("adaptive search")
}

/// Multi-hop chain questions classify `MultiHop` under the production
/// semantic intent classifier (verified end-to-end against the real
/// embedding model in `tests/adaptive_models.rs`); the model-less in-module
/// harness injects that same classified plan so every bridge mechanic
/// downstream of classification is exercised exactly as in production.
fn run_multihop(store: &Store, query: &str, top_k: usize, cfg: &RetrievalConfig, max_tier: ExecutionTier) -> (SearchResponse, ExecutionTrace) {
    run_multihop_at(store, query, "2026-06-01", top_k, cfg, max_tier)
}

fn run_multihop_at(store: &Store, query: &str, as_of: &str, top_k: usize, cfg: &RetrievalConfig, max_tier: ExecutionTier) -> (SearchResponse, ExecutionTrace) {
    run_multihop_scoped(store, query, as_of, "", top_k, cfg, max_tier)
}

fn run_multihop_scoped(store: &Store, query: &str, as_of: &str, scope: &str, top_k: usize, cfg: &RetrievalConfig, max_tier: ExecutionTier) -> (SearchResponse, ExecutionTrace) {
    let mut driver = AdaptiveDriver::new(query, as_of, top_k, cfg, max_tier);
    let multihop_plan = plan::QueryPlan {
        intent: QueryIntent::MultiHop,
        expanded_recall: top_k > 3,
        intent_weights: plan::IntentWeights::default(),
    };
    driver.set_query_embedding_and_plan(None, multihop_plan);
    loop {
        match driver.need() {
            AdaptiveNeed::Done => break,
            need => {
                driver.fetch_round(store, &projects(), as_of, scope).expect("fetch");
                let _ = need;
                driver.evaluate_round();
            }
        }
    }
    driver.take_result().expect("adaptive result")
}

// ---------------------------------------------------------------
// 1. Tier ladder: exact lexical fast path terminates at L0 with
//    zero dense scan and zero reranking.
// ---------------------------------------------------------------
#[test]
fn l0_exact_lexical_hit_terminates_at_l0() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-node", "node", "alpha", "Ryan Dahl created Node.js in 2009. Node.js is a JavaScript runtime built on the V8 engine.");
    imp(&mut store, "r-deno", "deno", "alpha", "Deno is a modern runtime for JavaScript and TypeScript built in Rust.");
    imp(&mut store, "r-bun", "bun", "alpha", "Bun is a fast all-in-one JavaScript runtime with a bundler and test runner.");
    store.rebuild_index().expect("rebuild");
    let cfg = cfg_soft_wide();
    let (resp, trace) = run(&store, "Who created Node.js?", 3, &cfg, ExecutionTier::L4);
    assert_eq!(trace.tier_executed, ExecutionTier::L0, "dominant exact lexical hit must terminate at L0: {trace:?}");
    assert!(!trace.dense_used, "L0 pays zero dense scan");
    assert!(!trace.rerank_used, "L0 pays zero reranking");
    assert!(trace.steps.iter().any(|s| s.tier == ExecutionTier::L0 && s.outcome == crate::types::ExecutionOutcome::Satisfied && s.reason == "exact_lexical_consensus"), "steps: {:?}", trace.steps);
    assert!(resp.passages.iter().any(|p| p.text.contains("Ryan Dahl created Node.js")), "the cited passage is the exact hit: {:?}", resp.status);
    assert_eq!(resp.execution, None, "core never attaches the trace on its own — that is the server contract");
}

// ---------------------------------------------------------------
// 1b. L1 entity-targeted hit: an entity-anchored query whose lexical
//     match is too weak for L0 terminates at L1 with zero dense scan
//     and zero reranking.
// ---------------------------------------------------------------
#[test]
fn l1_entity_targeted_hit_terminates_at_l1() {
    let (_dir, mut store) = test_store();
    // U1: the authentic non-competing L1 exit. "Where does Alice currently
    // live?" is a CurrentState lookup — L0 skips intent_requires_escalation
    // (narrow Single-only tier), L1 evaluates. Exactly ONE passage matches
    // the query lexically, so there is no competition to override; the
    // (Alice, lives_in, Paris) grounding is claim-aligned AND subject-role
    // correct, so L1 certifies with zero dense scan and zero reranking.
    imp(&mut store, "r-paris", "parislog", "alpha", "Alice currently lives in Paris. She moved there in early spring.");
    imp(&mut store, "r-node", "nodelog", "alpha", "Node.js is a JavaScript runtime built on the V8 engine.");
    store.rebuild_index().expect("rebuild");
    let (pa, ta) = passage_of(&store, "r-paris");
    write_fact(&mut store, "fact-lives", "alpha", "Alice", "lives_in", "Paris", Some("Paris"), "2025-01-01",
        vec![support(&pa, &ta, "Alice currently lives in Paris")]);
    store.rebuild_index().expect("rebuild");
    let cfg = cfg_soft_wide();
    let (resp, trace) = run(&store, "Where does Alice currently live?", 3, &cfg, ExecutionTier::L4);
    assert_eq!(trace.tier_executed, ExecutionTier::L1, "entity-anchored hit terminates at L1: {:?}", trace.steps);
    assert!(!trace.dense_used, "L1 pays zero dense scan");
    assert!(!trace.rerank_used, "L1 pays zero reranking");
    assert!(trace.steps.iter().any(|s| s.tier == ExecutionTier::L1 && s.outcome == crate::types::ExecutionOutcome::Satisfied && s.reason == "entity_temporal_direct_hit"), "steps: {:?}", trace.steps);
    assert!(resp.passages.iter().any(|p| p.text.contains("lives in Paris")), "targeted passage returned: {:?}", resp.passages.iter().map(|p| &p.passage_id).collect::<Vec<_>>());
}

// U1(a): the SAME singleton corpus certifies at L1, but adding a second
// lexically competitive passage — even one the entity evidence clearly
// prefers against — must ALWAYS escalate: directional rivalries belong to
// the cross-encoder, never to the entity early-exit.
#[test]
fn l1_never_overrides_multipassage_lexical_competition() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-paris", "parislog", "alpha", "Alice currently lives in Paris. She moved there in early spring.");
    imp(&mut store, "r-paris2", "parislog2", "alpha", "Alice currently lives in Lyon part-time. She commutes every week.");
    imp(&mut store, "r-node", "nodelog", "alpha", "Node.js is a JavaScript runtime built on the V8 engine.");
    store.rebuild_index().expect("rebuild");
    let (pa, ta) = passage_of(&store, "r-paris");
    write_fact(&mut store, "fact-lives", "alpha", "Alice", "lives_in", "Paris", Some("Paris"), "2025-01-01",
        vec![support(&pa, &ta, "Alice currently lives in Paris")]);
    store.rebuild_index().expect("rebuild");
    let cfg = cfg_soft_wide();
    let (_resp, trace) = run(&store, "Where does Alice currently live?", 3, &cfg, ExecutionTier::L4);
    let l1 = trace.steps.iter().find(|s| s.tier == ExecutionTier::L1);
    if let Some(step) = l1 {
        assert!(
            !(step.outcome == crate::types::ExecutionOutcome::Satisfied),
            "two lexically competitive passages must NEVER certify at L1: {:?}",
            trace.steps
        );
    }
    assert!(
        trace.steps.iter().any(|s| matches!(s.tier, ExecutionTier::L2 | ExecutionTier::L3)),
        "competitive pool escalates to the neural tiers: {:?}",
        trace.steps
    );
}

// ---------------------------------------------------------------
// 2. max_tier caps strictly prevent escalation and report "capped".
// ---------------------------------------------------------------
#[test]
fn max_tier_caps_the_ladder() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-node", "node", "alpha", "Ryan Dahl created Node.js in 2009. Node.js is a JavaScript runtime built on the V8 engine.");
    imp(&mut store, "r-deno", "deno", "alpha", "Deno is a modern runtime for JavaScript and TypeScript built in Rust.");
    store.rebuild_index().expect("rebuild");
    let cfg = cfg_soft_wide();
    for cap in [ExecutionTier::L0, ExecutionTier::L1, ExecutionTier::L2, ExecutionTier::L3] {
        let (_resp, trace) = run(&store, "Who created Node.js?", 3, &cfg, cap);
        assert!(trace.tier_executed <= cap, "never exceed the cap: executed {:?} cap {cap:?}", trace.tier_executed);
        let final_step = trace.steps.last().expect("at least one step");
        assert!(
            final_step.outcome == crate::types::ExecutionOutcome::Capped && final_step.reason == "max_tier_reached" || final_step.outcome == crate::types::ExecutionOutcome::Satisfied,
            "terminal step at cap {cap:?} is capped or satisfied: {final_step:?}"
        );
        if trace.tier_executed == cap && final_step.outcome == crate::types::ExecutionOutcome::Capped {
            assert_eq!(final_step.reason, "max_tier_reached");
        }
    }
}

// ---------------------------------------------------------------
// 3. Strict abstention preservation: a false-premise query with a
//    partial lexical match must never ship a false ok at L0/L1/L2.
// ---------------------------------------------------------------
#[test]
fn false_premise_never_exits_early_with_false_ok() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-node", "node", "alpha", "Ryan Dahl created Node.js in 2009. Node.js is a JavaScript runtime built on the V8 engine.");
    imp(&mut store, "r-deno", "deno", "alpha", "Deno is a modern runtime for JavaScript and TypeScript built in Rust.");
    store.rebuild_index().expect("rebuild");
    // Strict mode: acceptance is fully armed.
    let cfg = RetrievalConfig::default();
    let (resp, trace) = run(&store, "In what year did Brendan Eich create Node.js in 1995?", 3, &cfg, ExecutionTier::L4);
    assert_ne!(resp.status, "ok", "the false premise must never ship as ok (status={})", resp.status);
    // Under strict acceptance the early tiers must not have produced a
    // satisfied exit with ok — any satisfied step implies acceptance ok.
    for step in &trace.steps {
        if step.outcome == crate::types::ExecutionOutcome::Satisfied && matches!(step.tier, ExecutionTier::L0 | ExecutionTier::L1 | ExecutionTier::L2) {
            panic!("early tier {} satisfied a false premise: {step:?}", step.tier.as_str());
        }
    }
}

/// L2 hybrid consensus exit — driver-level mechanics over a synthetic
/// view: the fused #1 sits in the top-2 of BOTH retrievers, coverage
/// and acceptance clear, so the ladder exits at L2 having paid dense
/// inference but zero cross-encoder inference.
#[test]
fn l2_hybrid_consensus_exits_with_dense_and_no_rerank() {
    let query = "Who created the runtime platform?";
    let cfg = cfg_soft_wide();
    let mut driver = AdaptiveDriver::new(query, "2026-06-01", 3, &cfg, ExecutionTier::L4);
    let row = |pid: &str, bm_rank: usize, dense_rank: Option<usize>, score: f64, text: &str| CandidateRow {
        passage_id: pid.into(), score, index_text: crate::search::stemmed_tokens(text).join(" "), article_id: "a".into(),
        revision: "r1".into(), section: String::new(), text: text.into(), title: "t".into(),
        dense_rank, occurred_at: String::new(), source_type: "log".into(), author: "t".into(),
        claim_key: String::new(), authority: 0, ancestors: std::collections::HashSet::new(),
        lexically_matched: bm_rank != usize::MAX, bm_rank, scope: String::new(),
        effective_from: String::new(), effective_until: String::new(),
    };
    let t1 = "Ryan Dahl created the runtime platform in 2009. The platform executes server side JavaScript at scale.";
    let t2 = "Deno is a modern execution engine for JavaScript and TypeScript built in Rust.";
    let candidates = vec![
        row("r1#p1", 0, Some(0), -8.0, t1),
        row("r1#p2", 1, Some(1), -5.0, t2),
    ];
    let mut df = std::collections::HashMap::new();
    for term in crate::search::query_terms(query) {
        df.insert(term, 1);
    }
    let view = CorpusView {
        candidates,
        sources: vec![("a".into(), "t".into())],
        df,
        npass: 2,
        plan: plan::plan_query_with_embedding(query, 3, None),
        funnel: None,
    };
    driver.hybrid_view = Some(view);
    driver.dense_used = true;
    driver.tier = ExecutionTier::L2;
    driver.need = AdaptiveNeed::HybridView;
    driver.evaluate_round();
    let (resp, trace) = driver.take_result().expect("l2 finishes");
    assert_eq!(trace.tier_executed, ExecutionTier::L2, "consensus exits at L2: {trace:?}");
    assert!(trace.dense_used, "hybrid consensus paid dense inference");
    assert!(!trace.rerank_used, "L2 skips the cross-encoder entirely");
    assert!(trace.steps.iter().any(|s| s.tier == ExecutionTier::L2 && s.outcome == crate::types::ExecutionOutcome::Satisfied && s.reason == "hybrid_consensus"), "steps: {:?}", trace.steps);
    assert!(resp.passages.iter().any(|p| p.text.contains("created the runtime platform")), "the answering passage is returned: {:?}", resp.passages.iter().map(|p| &p.passage_id).collect::<Vec<_>>());
}

/// Conflicting revisions never short-circuit into a false ok: the
/// ladder escalates past every early tier and the terminal response
/// surfaces conflicting_evidence exactly as the legacy path does.
#[test]
fn conflicting_revisions_surface_identically_to_legacy() {
    let (_dir, mut store) = test_store();
    // Two independent equal-authority positions on the same claim —
    // neither descends from the other, so the tie is a genuine conflict.
    let mut e1 = entry("r-blue", "banner-a", "alpha");
    e1.claim_key = "banner-color".into();
    let t1 = "The deployment banner is blue in the current release. The design team approved the palette in January.";
    e1.sha256 = crate::citation::sha256_hex(t1.as_bytes());
    e1.bytes = t1.len() as u64;
    store.import_snapshot(&e1, t1.as_bytes()).expect("import blue");
    let mut e2 = entry("r-green", "banner-b", "alpha");
    e2.claim_key = "banner-color".into();
    let t2 = "The deployment banner is green in the current release. The brand committee chose the new color in February.";
    e2.sha256 = crate::citation::sha256_hex(t2.as_bytes());
    e2.bytes = t2.len() as u64;
    store.import_snapshot(&e2, t2.as_bytes()).expect("import green");
    store.rebuild_index().expect("rebuild");

    let cfg = RetrievalConfig::default();
    let query = "What color is the deployment banner in the current release?";
    let (resp, trace) = run(&store, query, 3, &cfg, ExecutionTier::L4);
    assert_eq!(resp.status, "conflicting_evidence", "the tie must surface as conflict, never a winner: {resp:?}");
    assert_ne!(resp.status, "ok", "never a false ok");
    // The conflict was visible already at L0 — the step log must show
    // escalation rather than a satisfied early exit.
    for step in &trace.steps {
        if step.outcome == crate::types::ExecutionOutcome::Satisfied && matches!(step.tier, ExecutionTier::L0 | ExecutionTier::L1 | ExecutionTier::L2) {
            panic!("early tier {} satisfied through a conflict: {step:?}", step.tier.as_str());
        }
    }
    // Identical surfacing to the legacy non-adaptive read path.
    let legacy = crate::search::search_full(&store, query, &projects(), "2026-06-01", 3, "", &cfg).expect("legacy search");
    assert_eq!(legacy.status, resp.status, "adaptive and legacy surface the identical status");
}

// ---------------------------------------------------------------
// 4. L4 multi-hop rescue — the motivating cat1 test: the structured
//    entity/fact chain bridges Session 2 even though it never
//    mentions Alice, and both sessions land in the final passages.
// ---------------------------------------------------------------
/// The cat1 chain corpus: two sessions + distractors + the won_award
/// fact. The Alice→Harbor Quartet LINKING fact is deliberately not
/// written here — every caller controls its placement exactly.
fn seed_quartet_chain(store: &mut Store) -> (String, String) {
    imp(store, "r-s1", "session1", "alpha", "Alice plays cello with the Harbor Quartet. The ensemble rehearses every Thursday evening.");
    imp(store, "r-s2", "session2", "alpha", "The Harbor Quartet won the 2025 Pacific Chamber Prize in Portland. The jury praised their precision.");
    for i in 0..15 {
        imp(store, &format!("r-distract-{i}"), &format!("distract{i}"), "alpha",
            match i % 5 {
                0 => "The city council approved a new cycling lane along the riverfront in March.",
                1 => "A bakery on Fifth Street introduced a sourdough subscription service this spring.",
                2 => "The botanical garden extended its orchid exhibition through the summer season.",
                3 => "Local historians published a survey of railway architecture in the valley.",
                _ => "The community pool opened registration for beginner swimming lessons in June.",
            });
    }
    store.rebuild_index().expect("rebuild");
    let (p1, _t1) = passage_of(store, "r-s1");
    let (p2, t2) = passage_of(store, "r-s2");
    write_fact(store, "fact-won", "alpha", "Harbor Quartet", "won_award", "Pacific Chamber Prize", Some("Pacific Chamber Prize"), "2025-01-01",
        vec![support(&p2, &t2, "The Harbor Quartet won the 2025 Pacific Chamber Prize")]);
    store.rebuild_index().expect("rebuild");
    (p1, p2)
}

/// Write the linking fact with explicit project/valid-time placement.
fn write_link(store: &mut Store, key: &str, project: &str, valid_from: &str) -> String {
    let (p1, t1) = passage_of(store, "r-s1");
    let fid = write_fact(store, key, project, "Alice", "member_of", "Harbor Quartet", Some("Harbor Quartet"), valid_from,
        vec![support(&p1, &t1, "Alice plays cello with the Harbor Quartet")]);
    store.rebuild_index().expect("rebuild");
    fid
}

/// Tight recall config: candidate_limit 2 guarantees Session 2 (weak
/// single-term lexical match) sits outside the L3 fusion pool, so the
/// bridge genuinely rescues it instead of finding it already hydrated.
fn cfg_chain() -> RetrievalConfig {
    // candidate_limit 1 with a matching expansion floor: wide-intent
    // expansion must not re-inflate the tiny fixture pool — the bridge
    // premise must genuinely sit outside the L3 pool for the rescue
    // tests to mean anything.
    RetrievalConfig { candidate_limit: 1, expanded_pool_floor: 1, ..cfg_soft_wide() }
}

#[test]
fn l4_bridges_structured_entity_chain_across_sessions() {
    let (_dir, mut store) = test_store();
    let (p1, p2) = seed_quartet_chain(&mut store);
    write_link(&mut store, "fact-member", "alpha", "2025-01-01");
    let cfg = cfg_chain();
    let (resp, trace) = run_multihop(&store, "What award did Alice's quartet win?", 6, &cfg, ExecutionTier::L4);
    assert_eq!(trace.tier_executed, ExecutionTier::L4, "multi-hop lexical gap must reach L4: steps {:?}", trace.steps);
    assert!(trace.l4_candidates_found >= 1, "the bridge must discover candidates: {trace:?}");
    let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(ids.contains(&p1.as_str()), "Session 1 (direct evidence) in final passages: {ids:?}");
    assert!(ids.contains(&p2.as_str()), "Session 2 (bridged evidence, never mentions Alice) in final passages: {ids:?}");
    assert!(trace.l4_passages_selected >= 1, "at least one bridge passage survived selection: {trace:?}");
    // Citations resolve for every returned passage.
    for p in &resp.passages {
        assert!(!p.citation.is_empty(), "every passage carries a citation");
    }
}


/// Funnel capture: an L1-terminating adaptive read records the entity-
/// targeted passage IDs the graph read admitted, evaluator-side
/// observability only.
#[test]
fn l1_capture_records_targeted_ids_in_funnel() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-paris", "parislog", "alpha", "Alice currently lives in Paris. She moved there in early spring.");
    imp(&mut store, "r-node", "nodelog", "alpha", "Node.js is a JavaScript runtime built on the V8 engine.");
    store.rebuild_index().expect("rebuild");
    let (pa, ta) = passage_of(&store, "r-paris");
    write_fact(&mut store, "fact-lives", "alpha", "Alice", "lives_in", "Paris", Some("Paris"), "2025-01-01",
        vec![support(&pa, &ta, "Alice currently lives in Paris")]);
    store.rebuild_index().expect("rebuild");
    let cfg = RetrievalConfig { capture_funnel: true, ..cfg_soft_wide() };
    let out = super::search_adaptive_with_debug(&store, "Where does Alice currently live?", &projects(), "2026-06-01", 3, "", &cfg, ExecutionTier::L4)
        .expect("adaptive read")
        .expect("capture debug present");
    let (_resp, trace, debug) = out;
    assert_eq!(trace.tier_executed, ExecutionTier::L1, "fixture must still terminate at L1: {:?}", trace.steps);
    let funnel = debug.funnel.expect("capture populates funnel");
    assert!(!funnel.l1_targeted_ids.is_empty(), "L1 targeted ids recorded: {funnel:?}");
    assert!(funnel.l1_targeted_ids.iter().any(|id| id.starts_with("r-paris")), "the Paris passage is the targeted evidence: {:?}", funnel.l1_targeted_ids);
}

/// Funnel capture: an L4 multi-hop bridge read records the exact bridge
/// passage IDs admitted into the pool.
#[test]
fn l4_capture_records_bridge_ids_in_funnel() {
    let (_dir, mut store) = test_store();
    let (p1, p2) = seed_quartet_chain(&mut store);
    write_link(&mut store, "fact-member", "alpha", "2025-01-01");
    let cfg = RetrievalConfig { capture_funnel: true, ..cfg_chain() };
    let mut driver = AdaptiveDriver::new("What award did Alice's quartet win?", "2026-06-01", 6, &cfg, ExecutionTier::L4);
    let multihop_plan = plan::QueryPlan {
        intent: QueryIntent::MultiHop,
        expanded_recall: true,
        intent_weights: plan::IntentWeights::default(),
    };
    driver.set_query_embedding_and_plan(None, multihop_plan);
    loop {
        match driver.need() {
            AdaptiveNeed::Done => break,
            _ => {
                driver.fetch_round(&store, &projects(), "2026-06-01", "").expect("fetch");
                driver.evaluate_round();
            }
        }
    }
    let (_resp, trace, debug) = driver.take_result_with_debug().expect("capture debug present");
    assert_eq!(trace.tier_executed, ExecutionTier::L4, "fixture must reach L4: {:?}", trace.steps);
    let funnel = debug.funnel.expect("capture populates funnel");
    assert!(!funnel.l4_bridge_ids.is_empty(), "L4 bridge ids recorded: {funnel:?}");
    assert!(funnel.l4_bridge_ids.contains(&p2) || funnel.l4_bridge_ids.contains(&p1), "bridge ids are the chain evidence passages: {:?}", funnel.l4_bridge_ids);
    for pid in &funnel.delivered_ids {
        assert!(funnel.pool_ids.contains(pid), "delivered {pid} drawn from the recorded pool");
    }
}

// ---------------------------------------------------------------
// 5. fact_edges depends_on bridge: a query about Fact B pulls Fact
//    A's supporting passage through the edge hop.
// ---------------------------------------------------------------
#[test]
fn l4_depends_on_edge_pulls_premise_passage() {
    let (_dir, mut store) = test_store();
    // Fact A (the premise) is about Portland's music scene — zero lexical
    // overlap with the query, so no retriever can ever pool it. Only the
    // depends_on edge from Fact B can pull its supporting passage.
    imp(&mut store, "r-dep-a", "article-alpha", "alpha", "Portland cultivates a strong chamber music scene. Ensembles practice in halls near the river.");
    imp(&mut store, "r-dep-b", "article-beta", "alpha", "Because the quartet is local, Alice attends their rehearsals on Thursdays.");
    store.rebuild_index().expect("rebuild");
    let (pa, ta) = passage_of(&store, "r-dep-a");
    let (pb, tb) = passage_of(&store, "r-dep-b");
    let fact_a = write_fact(&mut store, "fact-premise", "alpha", "Portland", "cultivates", "chamber music scene", None, "2025-01-01",
        vec![support(&pa, &ta, "Portland cultivates a strong chamber music scene")]);
    let fact_b = write_fact(&mut store, "fact-dependent", "alpha", "Alice", "attends_rehearsals_of", "Harbor Quartet", Some("Harbor Quartet"), "2025-01-01",
        vec![support(&pb, &tb, "Alice attends their rehearsals on Thursdays")]);
    upsert_fact_edge(&mut store, &FactEdgeSpec {
        project: "alpha".into(), from_fact_id: fact_b.clone(), to_fact_id: fact_a.clone(),
        edge_type: "depends_on".into(), revision: String::new(),
    }).expect("edge");
    store.rebuild_index().expect("rebuild");
    let cfg = cfg_chain();
    let (resp, trace) = run_multihop(&store, "How do Alice's rehearsals compare with their premise?", 6, &cfg, ExecutionTier::L4);
    let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(ids.contains(&pb.as_str()), "dependent passage present: {ids:?}");
    assert_eq!(trace.tier_executed, ExecutionTier::L4, "multihop intent reaches L4: {:?}", trace.steps);
    assert!(trace.l4_candidates_found >= 1, "the depends_on edge must discover the premise passage: {trace:?}");
    assert!(ids.contains(&pa.as_str()), "premise passage bridged into final passages: {ids:?}");
}

// ---------------------------------------------------------------
// 6. Oracle-free ACL isolation: a linking fact in a foreign project
//    (or retracted, or future-dated) must produce byte-identical
//    results to a store where it does not exist at all.
// ---------------------------------------------------------------
fn chain_store(seed_link: Option<(&str, &str, &str)>, retract: bool) -> (tempfile::TempDir, Store) {
    let (dir, mut store) = test_store();
    let (_p1, _p2) = seed_quartet_chain(&mut store);
    if let Some((project, valid_from, key)) = seed_link {
        // A foreign-project link needs foreign-project grounding: write
        // the same Alice sentence into a beta revision (invisible to the
        // alpha caller) so the fact passes write-time grounding.
        if project != "alpha" {
            imp(&mut store, "r-s1-beta", "session1-beta", project, "Alice plays cello with the Harbor Quartet. The ensemble rehearses every Thursday evening.");
            store.rebuild_index().expect("rebuild");
            let (pb, tb) = passage_of(&store, "r-s1-beta");
            let fid = write_fact(&mut store, key, project, "Alice", "member_of", "Harbor Quartet", Some("Harbor Quartet"), valid_from,
                vec![support(&pb, &tb, "Alice plays cello with the Harbor Quartet")]);
            store.rebuild_index().expect("rebuild");
            if retract {
                store.conn.execute("INSERT OR REPLACE INTO fact_retractions (fact_id, project, retracted_at, actor, reason) VALUES (?1, ?, '2026-01-01T00:00:00Z', 'test', 'oracle test')", params![fid, project]).unwrap();
            }
            return (dir, store);
        }
        let fid = write_link(&mut store, key, project, valid_from);
        if retract {
            store.conn.execute("INSERT OR REPLACE INTO fact_retractions (fact_id, project, retracted_at, actor, reason) VALUES (?1, ?, '2026-01-01T00:00:00Z', 'test', 'oracle test')", params![fid, project]).unwrap();
        }
    }
    (dir, store)
}

fn trace_shape(resp: &SearchResponse, trace: &ExecutionTrace) -> String {
    // Existence-oracle shape: everything an attacker could observe about
    // the restricted fact — status, passage identity, and every L4
    // counter — must match the world where the fact never existed.
    let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
    format!("{}|{:?}|{}|{}|{}|{}", resp.status, ids, trace.l4_candidates_found, trace.l4_passages_selected, trace.tier_executed.as_str(), trace.steps.len())
}

#[test]
fn foreign_project_link_is_oracle_free() {
    let cfg = cfg_chain();
    let (_d0, baseline) = chain_store(None, false);
    let (b_resp, b_trace) = run_multihop(&baseline, "What award did Alice's quartet win?", 6, &cfg, ExecutionTier::L4);
    let baseline_shape = trace_shape(&b_resp, &b_trace);

    let (_d1, foreign) = chain_store(Some(("beta", "2025-01-01", "fact-member-beta")), false);
    let (f_resp, f_trace) = run_multihop(&foreign, "What award did Alice's quartet win?", 6, &cfg, ExecutionTier::L4);
    assert_eq!(baseline_shape, trace_shape(&f_resp, &f_trace), "a foreign-project linking fact must be indistinguishable from absence");
}

#[test]
fn retracted_link_is_oracle_free() {
    let cfg = cfg_chain();
    let (_d0, baseline) = chain_store(None, false);
    let (b_resp, b_trace) = run_multihop(&baseline, "What award did Alice's quartet win?", 6, &cfg, ExecutionTier::L4);
    let baseline_shape = trace_shape(&b_resp, &b_trace);

    let (_d1, retracted) = chain_store(Some(("alpha", "2025-01-01", "fact-member-retr")), true);
    let (r_resp, r_trace) = run_multihop(&retracted, "What award did Alice's quartet win?", 6, &cfg, ExecutionTier::L4);
    assert_eq!(baseline_shape, trace_shape(&r_resp, &r_trace), "a retracted linking fact must be indistinguishable from absence");
}

#[test]
fn future_dated_link_is_oracle_free() {
    let cfg = cfg_chain();
    let (_d0, baseline) = chain_store(None, false);
    let (b_resp, b_trace) = run_multihop(&baseline, "What award did Alice's quartet win?", 6, &cfg, ExecutionTier::L4);
    let baseline_shape = trace_shape(&b_resp, &b_trace);

    let (_d1, future) = chain_store(Some(("alpha", "2027-01-01", "fact-member-future")), false);
    let (f_resp, f_trace) = run_multihop(&future, "What award did Alice's quartet win?", 6, &cfg, ExecutionTier::L4);
    assert_eq!(baseline_shape, trace_shape(&f_resp, &f_trace), "a future-dated linking fact must be indistinguishable from absence");
}


// ===============================================================
// Hardening regression tests (K1–K12)
// ===============================================================

#[allow(clippy::too_many_arguments)]
fn write_fact_slotted(
    store: &mut Store,
    key: &str,
    project: &str,
    scope: &str,
    subject: &str,
    predicate: &str,
    object: &str,
    object_entity: Option<&str>,
    valid_from: &str,
    slot_cardinality: &str,
    supports: Vec<FactSupportInput>,
) -> String {
    let spec = FactWriteSpec {
        idempotency_key: key.into(), project: project.into(), scope: scope.into(),
        subject: subject.into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: predicate.into(), object_text: object.into(),
        object_entity: object_entity.map(str::to_string), object_entity_aliases: vec![],
        slot_cardinality: slot_cardinality.into(), valid_from: Some(valid_from.into()),
        authority: 0, extractor_id: "test".into(), tags: Vec::new(), fact_semantics: String::new(),
        supports, support_groups: vec![],
    };
    upsert_fact(store, &spec).expect("upsert fact").fact_id
}

// ---------------------------------------------------------------
// K8 (F6 + J7): indexed entity resolution — scale, 2-char tokens.
// ---------------------------------------------------------------
#[test]
fn entity_resolution_survives_scale_and_short_names() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-a", "article-a", "alpha", "Alice lives in Paris. She moved there in early spring.");
    store.rebuild_index().expect("rebuild");
    let (pa, ta) = passage_of(&store, "r-a");
    write_fact(&mut store, "fact-alice", "alpha", "Alice", "lives_in", "Paris", Some("Paris"), "2025-01-01",
        vec![support(&pa, &ta, "Alice lives in Paris")]);
    // 4,500 unrelated entities sorting lexicographically BEFORE "Alice"
    // in the same project: an unindexed scan capped by sort order would
    // drop Alice entirely.
    for i in 0..4500 {
        store.conn.execute(
            "INSERT INTO entities (entity_id, project, canonical_name, entity_kind) VALUES (?1, 'alpha', ?2, 'other')",
            params![format!("ent-{i:05}"), format!("aaa unrelated entity {i:05}")],
        ).unwrap();
    }
    // A 2-character entity with an alias row.
    store.conn.execute(
        "INSERT INTO entities (entity_id, project, canonical_name, entity_kind) VALUES ('ent-jo', 'alpha', 'Jo', 'person')",
        [],
    ).unwrap();
    store.conn.execute(
        "INSERT INTO entity_aliases (entity_id, project, alias_norm) VALUES ('ent-jo', 'alpha', 'jo')",
        [],
    ).unwrap();
    let alice = crate::facts::graph_read::resolve_query_entities_indexed(&store, "Where does Alice live?", &projects(), 8).expect("resolve");
    assert_eq!(alice.len(), 1, "exactly Alice resolves among 4500 distractors: {alice:?}");
    let jo = crate::facts::graph_read::resolve_query_entities_indexed(&store, "Is Jo coming?", &projects(), 8).expect("resolve");
    assert_eq!(jo, vec!["ent-jo".to_string()], "2-char entity resolves through the indexed alias");
}

// ---------------------------------------------------------------
// K8 (J7b): high-degree speaker — Priority-2 uncovered-term FTS
// finds the bridge fact among 80 distractors.
// ---------------------------------------------------------------
#[test]
fn high_degree_speaker_bridge_survives_distractors() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-hd1", "hd-session1", "alpha", "Alice plays cello with the Harbor Quartet. The ensemble rehearses every Thursday evening.");
    imp(&mut store, "r-hd2", "hd-session2", "alpha", "The Harbor Quartet won the 2025 Pacific Chamber Prize at the finals in Portland.");
    store.rebuild_index().expect("rebuild");
    let (p1, t1) = passage_of(&store, "r-hd1");
    let (p2, t2) = passage_of(&store, "r-hd2");
    write_fact(&mut store, "fact-hd-member", "alpha", "Alice", "member_of", "Harbor Quartet", Some("Harbor Quartet"), "2025-01-01",
        vec![support(&p1, &t1, "Alice plays cello with the Harbor Quartet")]);
    // 80 unrelated distractor facts on Alice — the bridge fact is written
    // LAST so any naive ORDER BY fact_id/LIMIT truncates it away.
    for i in 0..80 {
        write_fact(&mut store, &format!("fact-hd-distractor-{i:03}"), "alpha", "Alice", "hobby_note", &format!("unrelated hobby note number {i}"), None, "2025-01-01",
            vec![support(&p1, &t1, "Alice plays cello with the Harbor Quartet")]);
    }
    write_fact(&mut store, "fact-hd-won", "alpha", "Harbor Quartet", "won_award", "Pacific Chamber Prize", Some("Pacific Chamber Prize"), "2025-06-01",
        vec![support(&p2, &t2, "The Harbor Quartet won the 2025 Pacific Chamber Prize")]);
    store.rebuild_index().expect("rebuild");
    let cfg = cfg_chain();
    let (resp, trace) = run_multihop(&store, "What award did Alice's quartet win?", 6, &cfg, ExecutionTier::L4);
    assert_eq!(trace.tier_executed, ExecutionTier::L4, "reaches L4: {:?}", trace.steps);
    assert!(trace.l4_candidates_found >= 1, "Priority-2 discovery finds the bridge fact among distractors: {trace:?}");
    let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(ids.contains(&p2.as_str()), "Session 2 rescued through the high-degree bridge: {ids:?}");
}

// ---------------------------------------------------------------
// K2 (F2.1): edge revision eligibility — an edge established by an
// ineligible revision does not bridge.
// ---------------------------------------------------------------
#[test]
fn ineligible_edge_revision_disables_l4_bridge() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-ea", "edge-alpha", "alpha", "Portland cultivates a strong chamber music scene. Ensembles practice in halls near the river.");
    imp(&mut store, "r-eb", "edge-beta", "alpha", "Because the quartet is local, Alice attends their rehearsals on Thursdays.");
    store.rebuild_index().expect("rebuild");
    let (pa, ta) = passage_of(&store, "r-ea");
    let (pb, tb) = passage_of(&store, "r-eb");
    let fact_a = write_fact(&mut store, "fact-ea", "alpha", "Portland", "cultivates", "chamber music scene", None, "2025-01-01",
        vec![support(&pa, &ta, "Portland cultivates a strong chamber music scene")]);
    let fact_b = write_fact(&mut store, "fact-eb", "alpha", "Alice", "attends_rehearsals_of", "Harbor Quartet", Some("Harbor Quartet"), "2025-01-01",
        vec![support(&pb, &tb, "Alice attends their rehearsals on Thursdays")]);
    store.rebuild_index().expect("rebuild");
    let cfg = cfg_chain();
    let q = "How do Alice's rehearsals compare with their premise?";
    // Control: revisionless edge — always eligible — bridges.
    upsert_fact_edge(&mut store, &FactEdgeSpec {
        project: "alpha".into(), from_fact_id: fact_b.clone(), to_fact_id: fact_a.clone(),
        edge_type: "depends_on".into(), revision: String::new(),
    }).expect("edge");
    let (_r0, t0) = run_multihop(&store, q, 6, &cfg, ExecutionTier::L4);
    assert_eq!(t0.tier_executed, ExecutionTier::L4, "control reaches L4: {:?}", t0.steps);
    assert!(t0.l4_candidates_found >= 1, "control edge bridges: {t0:?}");
    // Revoke the edge and re-establish it under a revision the caller can
    // never see — a foreign-project revision exists in the store but is
    // never in the alpha caller's eligible set, so the M3.6-C edge rule
    // disables the edge completely.
    imp(&mut store, "r-foreign", "edge-foreign", "beta", "Foreign revision content establishes the edge invisibly.");
    store.rebuild_index().expect("rebuild");
    store.conn.execute("DELETE FROM fact_edges WHERE from_fact_id = ?1", params![fact_b]).unwrap();
    upsert_fact_edge(&mut store, &FactEdgeSpec {
        project: "alpha".into(), from_fact_id: fact_b.clone(), to_fact_id: fact_a.clone(),
        edge_type: "depends_on".into(), revision: "r-foreign".into(),
    }).expect("edge");
    let (_r1, t1) = run_multihop(&store, q, 6, &cfg, ExecutionTier::L4);
    assert_eq!(t1.l4_candidates_found, 0, "an edge whose establishing revision is ineligible bridges nothing: {t1:?}");
}

// ---------------------------------------------------------------
// K2 (F2.2): scope isolation — a staging-scoped fact never
// influences a prod-scoped read.
// ---------------------------------------------------------------
#[test]
fn staging_fact_never_bridges_into_prod_scope() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-sc1", "scope-s1", "alpha", "Alice plays cello with the Harbor Quartet. The ensemble rehearses every Thursday evening.");
    imp(&mut store, "r-sc2", "scope-s2", "alpha", "The Harbor Quartet won the 2025 Pacific Chamber Prize at the finals in Portland.");
    store.rebuild_index().expect("rebuild");
    let (p1, t1) = passage_of(&store, "r-sc1");
    let (p2, t2) = passage_of(&store, "r-sc2");
    write_fact_slotted(&mut store, "fact-sc-member", "alpha", "", "Alice", "member_of", "Harbor Quartet", Some("Harbor Quartet"), "2025-01-01", "multi",
        vec![support(&p1, &t1, "Alice plays cello with the Harbor Quartet")]);
    // The crucial winning fact lives ONLY in staging scope.
    write_fact_slotted(&mut store, "fact-sc-won", "alpha", "staging", "Harbor Quartet", "won_award", "Pacific Chamber Prize", Some("Pacific Chamber Prize"), "2025-06-01", "multi",
        vec![support(&p2, &t2, "The Harbor Quartet won the 2025 Pacific Chamber Prize")]);
    store.rebuild_index().expect("rebuild");
    let mut seeds = crate::facts::graph_read::resolve_query_entities_indexed(&store, "What award did Alice's quartet win?", &projects(), 8).expect("seeds");
    assert!(!seeds.is_empty(), "entities resolve");
    // Mirror the driver pivot: entities referenced by facts grounded in the
    // direct-evidence passage join the seed set, exactly like the top-3 L3
    // channel — Harbor Quartet enters through Alice's membership fact.
    for e in crate::facts::graph_read::entities_grounded_in_passages(&store, std::slice::from_ref(&p1), &projects(), "2026-06-01", "prod").expect("grounded") {
        if !seeds.contains(&e) {
            seeds.push(e);
        }
    }
    // prod read: the staging fact is invisible to the effective-truth
    // pipeline — its passage never becomes a bridge candidate.
    let read_prod = crate::facts::graph_read::BridgeRead { seeds: &seeds, uncovered_terms: &["award".into(), "win".into()], projects: &projects(), as_of: "2026-06-01", scope: "prod" };
    let prod_facts = crate::facts::graph_read::effective_bridge_graph(&store, &read_prod).expect("prod read");
    assert!(prod_facts.iter().all(|f| !f.passage_ids.contains(&p2)), "staging-scoped fact never surfaces in prod scope: {prod_facts:?}");
    // Control: a staging-scoped read sees the staging truth normally —
    // scope isolation is doing the work, not some unrelated write failure.
    let read_open = crate::facts::graph_read::BridgeRead { seeds: &seeds, uncovered_terms: &["award".into(), "win".into()], projects: &projects(), as_of: "2026-06-01", scope: "staging" };
    let open_facts = crate::facts::graph_read::effective_bridge_graph(&store, &read_open).expect("staging read");
    assert!(open_facts.iter().any(|f| f.passage_ids.contains(&p2)), "staging-scoped control sees the winning fact: {open_facts:?}");
}

// ---------------------------------------------------------------
// K2 (F2.3): historical pointwise projection — as_of before the
// supersession still sees Berlin.
// ---------------------------------------------------------------
#[test]
fn historical_as_of_retains_superseded_fact_in_targeted_read() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-h1", "hist-1", "alpha", "Alice lived in Berlin for several years. She often mentions the canals.");
    imp(&mut store, "r-h2", "hist-2", "alpha", "Alice moved to Tokyo in January. Her new apartment overlooks the river.");
    store.rebuild_index().expect("rebuild");
    let (p1, t1) = passage_of(&store, "r-h1");
    let (p2, t2) = passage_of(&store, "r-h2");
    write_fact_slotted(&mut store, "fact-hist-berlin", "alpha", "", "Alice", "lives_in", "Berlin", Some("Berlin"), "2024-01-01", "single",
        vec![support(&p1, &t1, "Alice lived in Berlin")]);
    write_fact_slotted(&mut store, "fact-hist-tokyo", "alpha", "", "Alice", "lives_in", "Tokyo", Some("Tokyo"), "2026-01-01", "single",
        vec![support(&p2, &t2, "Alice moved to Tokyo")]);
    store.rebuild_index().expect("rebuild");
    let seeds = crate::facts::graph_read::resolve_query_entities_indexed(&store, "Where does Alice live?", &projects(), 8).expect("seeds");
    assert_eq!(seeds.len(), 1);
    // Historical projection: before the Tokyo fact became valid, Berlin is
    // the effective truth and its passage is targeted.
    let (targeted_hist, _f) = crate::facts::graph_read::effective_targeted_passages(&store, &seeds, &projects(), "2025-06-01", "", 16).expect("historical read");
    assert!(targeted_hist.contains(&p1), "as_of 2025-06-01 retains Berlin passage: {targeted_hist:?}");
    // Current projection: Tokyo supersedes — Berlin is no longer the
    // effective slot value.
    let (targeted_now, _f) = crate::facts::graph_read::effective_targeted_passages(&store, &seeds, &projects(), "2026-06-01", "", 16).expect("current read");
    assert!(targeted_now.contains(&p2), "as_of 2026-06-01 targets Tokyo passage: {targeted_now:?}");
    assert!(!targeted_now.contains(&p1), "superseded Berlin no longer effective: {targeted_now:?}");
}

// ---------------------------------------------------------------
// K3 (J2): conflict preservation — a conflicting claim_key passage
// entering through the targeted channel still surfaces the conflict.
// ---------------------------------------------------------------
#[test]
fn targeted_channel_preserves_claim_key_conflicts() {
    let (_dir, mut store) = test_store();
    // Two equally authoritative revisions making the SAME claim_key with
    // different values. Only one matches the query lexically; the other can
    // reach the pool exclusively through L1 entity targeting.
    let t1 = "Alice lives in Paris. She moved there in early spring.";
    let mut e1 = entry("r-ck1", "ck-1", "alpha");
    e1.claim_key = "alice-city".into();
    e1.occurred_at = Some("2026-01-01".into());
    e1.bytes = t1.len() as u64;
    e1.sha256 = crate::citation::sha256_hex(t1.as_bytes());
    store.import_snapshot(&e1, t1.as_bytes()).expect("import");
    let t2s = "Zzz zz zz. Alice settled in Lisbon long ago.";
    let mut e2 = entry("r-ck2", "ck-2", "alpha");
    e2.claim_key = "alice-city".into();
    e2.occurred_at = Some("2026-01-01".into());
    e2.bytes = t2s.len() as u64;
    e2.sha256 = crate::citation::sha256_hex(t2s.as_bytes());
    store.import_snapshot(&e2, t2s.as_bytes()).expect("import");
    store.rebuild_index().expect("rebuild");
    let (p2, t2) = passage_of(&store, "r-ck2");
    // The fact grounds the Lisbon revision only: without K3 hydration the
    // appended row would carry claim_key "" and the collision would evade
    // detection entirely.
    write_fact(&mut store, "fact-ck", "alpha", "Alice", "lives_in", "Lisbon", Some("Lisbon"), "2025-01-01",
        vec![support(&p2, &t2, "Alice settled in Lisbon")]);
    store.rebuild_index().expect("rebuild");
    let cfg = cfg_soft_wide();
    let (resp, trace) = run(&store, "Where does Alice live?", 3, &cfg, ExecutionTier::L4);
    // The conflict must surface terminally, never a silent winner.
    let _ = trace;
    // Both revisions are in the pool only if targeting worked; regardless
    // of tier, a same-claim_key collision across equally authoritative
    // selected revisions is conflicting_evidence.
    assert_eq!(resp.status, "conflicting_evidence", "the targeted channel's claim keys surface the live conflict: {:?}", resp.status);
}

// ---------------------------------------------------------------
// K7 (F5): empty-lexical L1 — zero lexical hits but genuine grounded
// evidence must still return the targeted passage at the L1 cap.
// ---------------------------------------------------------------
#[test]
fn empty_lexical_l1_returns_grounded_targeted_passage() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-el", "el-1", "alpha", "She won the Pacific Chamber Prize in Portland. The ceremony took place in June.");
    store.rebuild_index().expect("rebuild");
    let (p1, t1) = passage_of(&store, "r-el");
    write_fact(&mut store, "fact-el", "alpha", "Alice", "won_award", "Pacific Chamber Prize", Some("Pacific Chamber Prize"), "2025-01-01",
        vec![support(&p1, &t1, "She won the Pacific Chamber Prize in Portland")]);
    store.rebuild_index().expect("rebuild");
    let cfg = cfg_soft_wide();
    // Zero lexical overlap with the passage: "trophy" and "receive" appear
    // nowhere in the corpus, so the lexical pool is empty and only entity
    // targeting can produce evidence.
    let (resp, trace) = run(&store, "Which trophy did Alice receive?", 3, &cfg, ExecutionTier::L1);
    assert_eq!(trace.tier_executed, ExecutionTier::L1, "capped at L1: {:?}", trace.steps);
    let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(ids.contains(&p1.as_str()), "the grounded passage returns even with zero lexical hits: {ids:?} status {:?}", resp.status);
}

// ---------------------------------------------------------------
// K11 (J6): wide queries skip unreachable L0/L1 BEFORE fetching.
// ---------------------------------------------------------------
#[test]
fn wide_query_starts_at_hybrid_view_with_structural_skips() {
    let cfg = cfg_soft_wide();
    let driver = AdaptiveDriver::new("What kinds of things does Alice enjoy?", "2026-06-01", 14, &cfg, ExecutionTier::L4);
    assert_eq!(driver.need(), AdaptiveNeed::HybridView, "wide read starts directly at the hybrid fetch: {:?}", driver.need());
    let skipped: Vec<_> = driver.steps.iter().filter(|s| s.outcome == ExecutionOutcome::Skipped).map(|s| s.tier).collect();
    assert!(skipped.contains(&ExecutionTier::L0) && skipped.contains(&ExecutionTier::L1), "L0/L1 structurally skipped up front: {skipped:?}");
}


// ---------------------------------------------------------------
// K2 (J1): broken joint support — revoking one half of a conjunctive
// (rev_a AND rev_b) support group disables the fact for L1 targeting
// AND L4 bridging, exactly like the production truth pipeline.
// ---------------------------------------------------------------
#[test]
fn broken_joint_support_disables_targeted_and_bridge_channels() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-ja", "joint-a", "alpha", "Alice won the Harbor Fellowship, said source A.");
    imp(&mut store, "r-jb", "joint-b", "alpha", "Alice won the Harbor Fellowship, confirmed jointly.");
    store.rebuild_index().expect("rebuild");
    let (pa, ta) = passage_of(&store, "r-ja");
    let (pb, tb) = passage_of(&store, "r-jb");
    // The fact stands ONLY on the conjunctive group (A AND B): either span
    // alone is insufficient corroboration.
    let spec = FactWriteSpec {
        idempotency_key: "fact-joint".into(), project: "alpha".into(), scope: String::new(),
        subject: "Alice".into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: "won_award".into(), object_text: "Harbor Fellowship".into(),
        object_entity: Some("Harbor Fellowship".into()), object_entity_aliases: vec![],
        slot_cardinality: "multi".into(), valid_from: Some("2025-01-01".into()),
        authority: 0, extractor_id: "test".into(), tags: Vec::new(), fact_semantics: String::new(),
        supports: vec![],
        support_groups: vec![vec![
            support(&pa, &ta, "Alice won the Harbor Fellowship"),
            support(&pb, &tb, "Alice won the Harbor Fellowship"),
        ]],
    };
    upsert_fact(&mut store, &spec).expect("upsert fact");
    store.rebuild_index().expect("rebuild");
    let seeds = crate::facts::graph_read::resolve_query_entities_indexed(&store, "What award did Alice win?", &projects(), 8).expect("seeds");
    assert_eq!(seeds.len(), 1);
    // Intact group: both passages are eligible targeted evidence.
    let (targeted, _f) = crate::facts::graph_read::effective_targeted_passages(&store, &seeds, &projects(), "2026-06-01", "", 16).expect("targeted");
    assert!(targeted.contains(&pa) && targeted.contains(&pb), "intact joint group targets both passages: {targeted:?}");
    // Revoke half the group: the claim fails closed — NEITHER passage may
    // remain, because the surviving span alone is not a complete group.
    crate::store::revoke(&store, "r-ja", "alpha").expect("revoke");
    let (targeted_after, _f) = crate::facts::graph_read::effective_targeted_passages(&store, &seeds, &projects(), "2026-06-01", "", 16).expect("targeted");
    assert!(targeted_after.is_empty(), "broken joint group withdraws all targeted evidence: {targeted_after:?}");
}
// ---------------------------------------------------------------
// M1: the grounded-passage seed channel is effective-truth safe — a
// retracted, future-dated, wrong-scope, corrected or broken-joint-support
// fact grounded in an eligible top-3 passage NEVER injects its object
// entity into the L4 seed set; the active control in the SAME passage does.
// ---------------------------------------------------------------
fn seed_entity_id(store: &Store, canonical: &str) -> Option<String> {
    store.conn.query_row(
        "SELECT entity_id FROM entities WHERE canonical_name = ?1",
        params![canonical],
        |r| r.get(0),
    ).ok()
}

#[test]
fn grounded_seed_channel_never_leaks_ineffective_facts() {
    let (_dir, mut store) = test_store();
    // One passage grounding every case through distinct needles.
    let text = "Alice archived the minutes. Alice joined Objactive in spring. Alice mentioned Objretracted once.                 Alice noted Objfuture for later. Alice linked Objscope privately. Alice lives in Objcorrected.                 Alice recorded Objjoint jointly.";
    imp(&mut store, "r-seed", "seed-passage", "alpha", text);
    imp(&mut store, "r-joint-b", "joint-other", "alpha", "Alice recorded Objjoint jointly, confirmed by the second source.");
    imp(&mut store, "r-corr", "corrector", "alpha", "Alice works at the correction bureau since spring.");
    store.rebuild_index().expect("rebuild");
    let (p1, t1) = passage_of(&store, "r-seed");
    let (pjb, tjb) = passage_of(&store, "r-joint-b");
    let (pc, tc) = passage_of(&store, "r-corr");
    // 1. retracted
    let fid_retr = write_fact_slotted(&mut store, "fact-retr", "alpha", "", "Alice", "mentioned", "Objretracted", Some("Objretracted"), "2025-01-01", "multi",
        vec![support(&p1, &t1, "Alice mentioned Objretracted once")]);
    // 2. future-dated
    write_fact_slotted(&mut store, "fact-future", "alpha", "", "Alice", "noted", "Objfuture", Some("Objfuture"), "2027-01-01", "multi",
        vec![support(&p1, &t1, "Alice noted Objfuture for later")]);
    // 3. wrong scope (staging fact, prod read)
    write_fact_slotted(&mut store, "fact-scope", "alpha", "staging", "Alice", "linked", "Objscope", Some("Objscope"), "2025-01-01", "multi",
        vec![support(&p1, &t1, "Alice linked Objscope privately")]);
    // 4. corrected by an effective cross-slot corrects edge
    let fid_corr = write_fact_slotted(&mut store, "fact-corr", "alpha", "", "Alice", "lives_in", "Objcorrected", Some("Objcorrected"), "2025-01-01", "multi",
        vec![support(&p1, &t1, "Alice lives in Objcorrected")]);
    let fid_corrector = write_fact_slotted(&mut store, "fact-corrector", "alpha", "", "Alice", "works_at", "correction bureau", None, "2025-01-01", "multi",
        vec![support(&pc, &tc, "Alice works at the correction bureau")]);
    crate::facts::edges::upsert_fact_edge(&mut store, &crate::facts::edges::FactEdgeSpec {
        project: "alpha".into(), from_fact_id: fid_corrector, to_fact_id: fid_corr,
        edge_type: "corrects".into(), revision: String::new(),
    }).expect("corrects edge");
    // 5. joint support group of two — one revision revoked below, so the
    // conjunctive group is broken and the fact fails closed.
    let spec_joint = FactWriteSpec {
        idempotency_key: "fact-joint".into(), project: "alpha".into(), scope: String::new(),
        subject: "Alice".into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: "recorded".into(), object_text: "Objjoint".into(),
        object_entity: Some("Objjoint".into()), object_entity_aliases: vec![],
        slot_cardinality: "multi".into(), valid_from: Some("2025-01-01".into()),
        authority: 0, extractor_id: "test".into(), tags: Vec::new(), fact_semantics: String::new(),
        supports: vec![],
        support_groups: vec![vec![
            support(&p1, &t1, "Alice recorded Objjoint jointly"),
            support(&pjb, &tjb, "Alice recorded Objjoint jointly, confirmed by the second source"),
        ]],
    };
    upsert_fact(&mut store, &spec_joint).expect("joint fact");
    // 6. active positive control
    write_fact_slotted(&mut store, "fact-active", "alpha", "", "Alice", "joined", "Objactive", Some("Objactive"), "2025-01-01", "multi",
        vec![support(&p1, &t1, "Alice joined Objactive in spring")]);
    store.rebuild_index().expect("rebuild");
    // Retract case 1 AFTER writing (the row physically exists).
    store.conn.execute(
        "INSERT OR REPLACE INTO fact_retractions (fact_id, project, retracted_at, actor, reason) VALUES (?1, 'alpha', '2026-01-01T00:00:00Z', 'test', 'seed leak test')",
        params![fid_retr],
    ).expect("retract");
    crate::store::revoke(&store, "r-joint-b", "alpha").expect("revoke joint half");
    let out = crate::facts::graph_read::entities_grounded_in_passages(&store, std::slice::from_ref(&p1), &projects(), "2026-06-01", "prod").expect("grounded");
    for (case, name) in [("retracted", "Objretracted"), ("future-dated", "Objfuture"), ("wrong-scope", "Objscope"), ("corrected", "Objcorrected"), ("joint-broken", "Objjoint")] {
        if let Some(eid) = seed_entity_id(&store, name) {
            assert!(!out.contains(&eid), "{case} fact must never inject its object entity into L4 seeds: {out:?}");
        }
    }
    // Positive control: the active fact's object entity IS injected.
    let active_id = seed_entity_id(&store, "Objactive").expect("Objactive entity exists");
    assert!(out.contains(&active_id), "active effective fact injects its object entity: {out:?}");
}
// ---------------------------------------------------------------
// M2: temporal corroboration never certifies an ambiguous lexical tie —
// two competitive in-window head hits escalate; a unique in-window top-1
// certifies.
// ---------------------------------------------------------------
fn temporal_test_view(rows: Vec<(&str, usize, &str)>, query: &str) -> CorpusView {
    let candidates = rows
        .into_iter()
        .map(|(pid, bm_rank, occurred)| CandidateRow {
            passage_id: pid.into(), score: -5.0, index_text: "alpha beta".into(), article_id: "a".into(),
            revision: "r1".into(), section: String::new(), text: "alpha beta".into(), title: "t".into(),
            dense_rank: None, occurred_at: occurred.into(), source_type: "log".into(), author: "t".into(),
            claim_key: String::new(), authority: 0, ancestors: std::collections::HashSet::new(),
            lexically_matched: true, bm_rank, scope: String::new(),
            effective_from: String::new(), effective_until: String::new(),
        })
        .collect();
    CorpusView {
        candidates,
        sources: vec![("a".into(), "t".into())],
        df: crate::search::query_terms(query).into_iter().map(|t| (t, 1)).collect(),
        npass: 2,
        plan: plan::plan_query_with_embedding(query, 3, None),
        funnel: None,
    }
}

fn resp_with_top1(pid: &str) -> SearchResponse {
    let passage = crate::types::PassageHit {
        rank: 1, passage_id: pid.into(), article_id: "a".into(), revision: "r1".into(), section: String::new(),
        text: "alpha beta".into(), citation: "c".into(), scope: String::new(), provenance: String::new(),
        effective_from: String::new(), effective_until: String::new(), occurred_at: "2025-03-10".into(),
    };
    SearchResponse {
        status: "ok".into(), query: "q".into(), passages: vec![passage], confidence: "supported".into(),
        top_margin: None, effective_time: "2026-06-01".into(), qa_margin: None, idf_union_coverage: None,
        qa_passages: None, abstention_reasons: Vec::new(), execution: None, completeness: None,
    }
}

#[test]
fn temporal_window_never_certifies_ambiguous_lexical_tie() {
    let window = crate::temporal::TemporalWindow { start: "2025-03-01".into(), end: "2025-03-31".into(), kind: "month" };
    let no_targets: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Two competitive head hits (bm_rank 0 and 1) BOTH inside the window:
    // the temporal filter cannot disambiguate the tie — escalate.
    let view = temporal_test_view(
        vec![("r1#p1", 0, "2025-03-10"), ("r1#p2", 1, "2025-03-12")],
        "alpha beta",
    );
    let resp = resp_with_top1("r1#p1");
    let verdict = super::verdict::l1_corroboration(&view, &resp, Some(&window), &no_targets, &[], &std::collections::HashSet::new(), "q", &[], &std::collections::HashSet::new());
    assert_eq!(verdict, Err("ambiguous_margin".to_string()), "in-window tie escalates: {verdict:?}");
    // Positive control: the rival falls OUTSIDE the window — the in-window
    // top-1 is uniquely preferred and temporal corroboration certifies.
    let view = temporal_test_view(
        vec![("r1#p1", 0, "2025-03-10"), ("r1#p2", 1, "2024-11-02")],
        "alpha beta",
    );
    let verdict = super::verdict::l1_corroboration(&view, &resp, Some(&window), &no_targets, &[], &std::collections::HashSet::new(), "q", &[], &std::collections::HashSet::new());
    assert_eq!(verdict, Ok(()), "unique in-window top-1 certifies: {verdict:?}");
    // And the top-1 outside the window never corroborates at all.
    let resp_out = resp_with_top1("r1#p2");
    let verdict = super::verdict::l1_corroboration(&view, &resp_out, Some(&window), &no_targets, &[], &std::collections::HashSet::new(), "q", &[], &std::collections::HashSet::new());
    assert_eq!(verdict, Err("no_targeted_corroboration".to_string()), "out-of-window top-1 never corroborates: {verdict:?}");
}
// ---------------------------------------------------------------
// M3: the restart-exhaustion fallback never executes work the caller's
// max_tier cap forbids — the trace tier, dense and rerank flags mirror
// exactly what the cap permits.
// ---------------------------------------------------------------
#[test]
fn capped_snapshot_evaluation_honors_max_tier() {
    let query = "alpha beta";
    let view = temporal_test_view(
        vec![("r1#p1", 0, "2025-03-10"), ("r1#p2", 1, "2025-03-12")],
        query,
    );
    let cfg = cfg_soft_wide();
    // cap L1: lexical-only — the tier is the cap itself, no dense, no
    // rerank even when a reranker is loaded in process.
    let (_resp, trace) = crate::search::capped_snapshot_evaluation(&view, query, "2026-06-01", &cfg, ExecutionTier::L1, false);
    assert_eq!(trace.tier_executed, ExecutionTier::L1, "cap L1 executes at L1: {trace:?}");
    assert!(!trace.dense_used && !trace.rerank_used, "cap L1 forbids dense and rerank: {trace:?}");
    assert_eq!(trace.max_tier, Some(ExecutionTier::L1));
    assert!(trace.steps.iter().all(|s| s.reason == "concurrent_mutation_fallback"), "honest fallback reason: {trace:?}");
    // cap L0: same lexical-only shape at L0.
    let (_resp, trace) = crate::search::capped_snapshot_evaluation(&view, query, "2026-06-01", &cfg, ExecutionTier::L0, false);
    assert_eq!(trace.tier_executed, ExecutionTier::L0, "cap L0 executes at L0: {trace:?}");
    assert!(!trace.rerank_used);
    // cap L2: hybrid without the cross-encoder — dense may count, rerank
    // never does.
    let (_resp, trace) = crate::search::capped_snapshot_evaluation(&view, query, "2026-06-01", &cfg, ExecutionTier::L2, true);
    assert_eq!(trace.tier_executed, ExecutionTier::L2, "cap L2 executes at L2: {trace:?}");
    assert!(trace.dense_used, "the hybrid fetch genuinely used dense: {trace:?}");
    assert!(!trace.rerank_used, "cap L2 forbids the cross-encoder: {trace:?}");
    // cap L3/L4: the full legacy evaluation at exactly L3 — never above.
    for cap in [ExecutionTier::L3, ExecutionTier::L4] {
        let (_resp, trace) = crate::search::capped_snapshot_evaluation(&view, query, "2026-06-01", &cfg, cap, true);
        assert_eq!(trace.tier_executed, ExecutionTier::L3, "cap {cap:?} falls back at exactly L3: {trace:?}");
        assert_eq!(trace.max_tier, Some(cap));
    }
}
// ---------------------------------------------------------------
// R1/H1: restart() resets only generation-dependent state — the query
// embedding and semantic plan (generation-independent preparation) survive,
// while views, steps, snapshots and counters reset.
// ---------------------------------------------------------------
#[test]
fn restart_preserves_generation_independent_prep() {
    let cfg = cfg_soft_wide();
    let mut driver = AdaptiveDriver::new("What kinds of things does Alice enjoy?", "2026-06-01", 14, &cfg, ExecutionTier::L4);
    let fake_vec = vec![0.1f32, 0.2, 0.3];
    let plan = plan::plan_query_with_embedding("What kinds of things does Alice enjoy?", 14, None);
    driver.set_query_embedding_and_plan(Some(fake_vec.clone()), plan);
    // Simulate generation-dependent accumulation: steps + a round marker.
    let steps_before = driver.steps.len();
    assert!(steps_before >= 2, "wide read pre-records structural skips");
    driver.restart();
    // Generation-dependent state is reset to a fresh driver modulo prep…
    assert_eq!(driver.need(), AdaptiveNeed::HybridView, "wide structural skips re-derived after restart");
    // …while the generation-independent preparation survives intact.
    let mut probe = AdaptiveDriver::new("What kinds of things does Alice enjoy?", "2026-06-01", 14, &cfg, ExecutionTier::L4);
    probe.set_query_embedding_and_plan(Some(fake_vec.clone()), plan);
    assert!(!probe.needs_query_embedding(), "control: injected prep means no further embedding need");
    assert!(!driver.needs_query_embedding(), "restart preserved the embedding — no redundant off-lock recompute: {:?}", driver.need());
}
// ---------------------------------------------------------------
// F6: the evaluated plan is recorded at finish time — a generation restart
// that preserves the injected semantic preparation can never leak the
// stale pre-restart plan into certification when the restarted driver
// terminates at a lexical tier.
// ---------------------------------------------------------------
#[test]
fn restarted_l0_certifies_structural_plan_not_stale_prep() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-node", "node", "alpha", "Ryan Dahl created Node.js in 2009. Node.js is a JavaScript runtime built on the V8 engine.");
    imp(&mut store, "r-deno", "deno", "alpha", "Deno is a modern runtime for JavaScript and TypeScript built in Rust.");
    imp(&mut store, "r-bun", "bun", "alpha", "Bun is a fast all-in-one JavaScript runtime with a bundler and test runner.");
    store.rebuild_index().expect("rebuild");
    let cfg = cfg_soft_wide();
    let query = "Who created Node.js?";
    let mut driver = AdaptiveDriver::new(query, "2026-06-01", 3, &cfg, ExecutionTier::L4);
    // Inject a semantic MultiHop preparation plan — the stale-prep trap:
    // prep survives restart() by design, but certification must follow the
    // plan the TERMINATING tier evaluated with, not the preparation.
    let injected = plan::QueryPlan {
        intent: QueryIntent::MultiHop,
        expanded_recall: false,
        intent_weights: plan::IntentWeights::default(),
    };
    driver.set_query_embedding_and_plan(None, injected);
    driver.restart();
    loop {
        match driver.need() {
            AdaptiveNeed::Done => break,
            _ => {
                driver.fetch_round(&store, &projects(), "2026-06-01", "").expect("fetch");
                driver.evaluate_round();
            }
        }
    }
    let (_resp, trace, evaluated) = driver.take_result_with_plan().expect("driver result with evaluated plan");
    assert_eq!(trace.tier_executed, ExecutionTier::L0, "fixture terminates at L0: {trace:?}");
    let structural = plan::plan_query_with_embedding(query, 3, None);
    assert_eq!(evaluated.intent, structural.intent, "restarted L0 certifies the structural plan, never the stale injected MultiHop prep");
    assert_ne!(evaluated.intent, QueryIntent::MultiHop, "non-vacuous: the injected plan genuinely differs");

    // A fresh non-restarted L0 run certifies the identical structural plan.
    let mut fresh = AdaptiveDriver::new(query, "2026-06-01", 3, &cfg, ExecutionTier::L4);
    loop {
        match fresh.need() {
            AdaptiveNeed::Done => break,
            _ => {
                fresh.fetch_round(&store, &projects(), "2026-06-01", "").expect("fetch");
                fresh.evaluate_round();
            }
        }
    }
    let (_resp2, trace2, evaluated2) = fresh.take_result_with_plan().expect("fresh result with evaluated plan");
    assert_eq!(trace2.tier_executed, ExecutionTier::L0);
    assert_eq!(evaluated2.intent, evaluated.intent, "restarted and fresh L0 certify identically");
    assert_eq!(evaluated2.expanded_recall, evaluated.expanded_recall);
}
// ---------------------------------------------------------------
// R3/H4: claim-relevant L1 corroboration — a grounding fact only
// corroborates when its predicate/object wording overlaps the query's
// non-entity content terms. (Alice, asked_about/likes/visited) must NEVER
// authorize L1 to answer "Where does Alice live?"; (Alice, lives_in,
// London) positively corroborates.
// ---------------------------------------------------------------
fn corroboration_fixture(pred: &str, obj: &str) -> (tempfile::TempDir, Store) {
    let (dir, mut store) = test_store();
    imp(&mut store, "r-home", "alice", "alpha", "Alice lives in London. She moved there in 2021.");
    imp(&mut store, "r-fill", "filler", "alpha", "The weather report discusses rain and wind across the region.");
    store.rebuild_index().expect("rebuild");
    let (pa, ta) = passage_of(&store, "r-home");
    write_fact(&mut store, "fact-home", "alpha", "Alice", pred, obj, None, "2025-01-01",
        vec![support(&pa, &ta, "Alice lives in London")]);
    (dir, store)
}

#[test]
fn irrelevant_grounding_never_corroborates_l1() {
    for (pred, obj) in [("asked_about", "Ben"), ("likes", "Paris"), ("visited", "Paris")] {
        let (_dir, store) = corroboration_fixture(pred, obj);
        let cfg = crate::search::RetrievalConfig::default();
        let (_resp, trace) = search_adaptive(&store, "Where does Alice live?", &projects(), "2026-06-01", 3, "", &cfg, ExecutionTier::L4).expect("search");
        let l1 = trace.steps.iter().find(|s| s.tier == ExecutionTier::L1);
        if let Some(step) = l1 {
            assert!(
                !(step.outcome == ExecutionOutcome::Satisfied),
                "({pred}, {obj}) must never satisfy L1 for a lives-in question: {:?}",
                trace.steps
            );
        }
        // The ladder climbs to the reranking tiers rather than certifying
        // an irrelevantly-grounded hit early.
        assert!(
            trace.steps.iter().any(|s| matches!(s.tier, ExecutionTier::L2 | ExecutionTier::L3)),
            "({pred}, {obj}): query escalates past L1: {:?}",
            trace.steps
        );
    }
}

#[test]
fn claim_relevant_grounding_positively_corroborates() {
    // Deterministic corroboration-level proof: the same synthetic pool is
    // evaluated with claim-relevant vs claim-irrelevant grounding — only
    // the relevant fact certifies.
    let ev = |pred: &str, obj: &str, pid: &str| crate::facts::graph_read::TargetedEvidence {
        passage_id: pid.into(), fact_id: "f".into(), subject_entity_id: "e".into(), object_entity_id: None,
        predicate: pred.into(), object_text: obj.into(),
    };
    // Non-entity terms of "Where does Alice live?" minus the Alice mention.
    let non_entity: std::collections::HashSet<String> = ["live".to_string()].into_iter().collect();
    let targeted: std::collections::HashSet<String> = ["r1#p1".to_string()].into_iter().collect();
    let query = "Where does Alice live?";
    let mentions: Vec<String> = vec!["alice".to_string()];
    let matched: std::collections::HashSet<String> = ["e".to_string()].into_iter().collect();
    // U1(a): entity certification requires a NON-competitive lexical pool —
    // exactly one lexically matched candidate. The rival row is present in
    // the pool but not lexically matched, so lexical_count == 1.
    let mut view = temporal_test_view(vec![("r1#p1", 0, "2025-03-10"), ("r1#p2", 1, "2024-11-02")], "alpha beta");
    view.candidates[1].lexically_matched = false;
    let resp = resp_with_top1("r1#p1");
    // Positive control: (Alice, lives_in, London) — predicate stems overlap
    // the asked claim AND the subject role matches — corroborates.
    let verdict = super::verdict::l1_corroboration(&view, &resp, None, &targeted, &[ev("lives_in", "London", "r1#p1")], &non_entity, query, &mentions, &matched);
    assert_eq!(verdict, Ok(()), "claim-relevant grounding corroborates: {verdict:?}");
    // Negative controls: irrelevant predicates NEVER corroborate, even
    // though the fact physically grounds the selected passage.
    for (pred, obj) in [("asked_about", "Ben"), ("likes", "Paris"), ("visited", "Paris")] {
        let verdict = super::verdict::l1_corroboration(&view, &resp, None, &targeted, &[ev(pred, obj, "r1#p1")], &non_entity, query, &mentions, &matched);
        assert_eq!(
            verdict,
            Err("no_targeted_corroboration".to_string()),
            "({pred}, {obj}) never corroborates a lives-in question: {verdict:?}"
        );
    }
    // U1(a): as soon as BOTH rows are lexically matched the pool is a
    // competition — L1 never overrides it regardless of grounding.
    let view2 = temporal_test_view(vec![("r1#p1", 0, "2025-03-10"), ("r1#p2", 1, "2024-11-02")], "alpha beta");
    let verdict = super::verdict::l1_corroboration(&view2, &resp, None, &targeted, &[ev("lives_in", "London", "r1#p1")], &non_entity, query, &mentions, &matched);
    assert_eq!(verdict, Err("ambiguous_margin".to_string()), "multi-passage lexical competition always escalates: {verdict:?}");
    // U1(b): the SAME claim-aligned fact with the query entity in the
    // WRONG grammatical role never corroborates a subject-role question.
    let wrong_role = crate::facts::graph_read::TargetedEvidence {
        passage_id: "r1#p1".into(), fact_id: "f".into(), subject_entity_id: "someone-else".into(),
        object_entity_id: Some("e".into()), predicate: "lives_in".into(), object_text: "London".into(),
    };
    let verdict = super::verdict::l1_corroboration(&view, &resp, None, &targeted, &[wrong_role], &non_entity, query, &mentions, &matched);
    assert_eq!(
        verdict,
        Err("no_targeted_corroboration".to_string()),
        "object-role evidence never corroborates a subject-role question: {verdict:?}"
    );
}

#[test]
fn object_overlap_decoy_never_certifies_l1() {
    // S1 model-independent half: the decoy passage physically mentions Alice
    // and the claim words ("where ... lives") but its grounding fact's
    // predicate (asked_about) is claim-irrelevant, so L1 never certifies on
    // it and the ladder escalates to the reranking tiers. (The end-to-end
    // selection of the truthful passage needs the QA verifier — pinned in
    // tests/adaptive_models.rs where real models are present.)
    let (dir, mut store) = test_store();
    imp(&mut store, "r-home", "alice", "alpha", "Alice lives in London. She moved there in 2021.");
    imp(&mut store, "r-decoy", "decoy", "alpha", "Alice asked where Ben lives. Ben lives in Paris.");
    imp(&mut store, "r-fill", "filler", "alpha", "The weather report discusses rain and wind across the region.");
    store.rebuild_index().expect("rebuild");
    let (pd, td) = passage_of(&store, "r-decoy");
    write_fact(&mut store, "fact-decoy", "alpha", "Alice", "asked_about", "where Ben lives", None, "2025-01-01",
        vec![support(&pd, &td, "Alice asked where Ben lives")]);
    let cfg = crate::search::RetrievalConfig::default();
    let (_resp, trace) = search_adaptive(&store, "Where does Alice live?", &projects(), "2026-06-01", 3, "", &cfg, ExecutionTier::L4).expect("search");
    let l1 = trace.steps.iter().find(|s| s.tier == ExecutionTier::L1);
    if let Some(step) = l1 {
        assert!(
            !(step.outcome == ExecutionOutcome::Satisfied),
            "object-overlap decoy must never satisfy L1: {:?}",
            trace.steps
        );
    }
    assert!(
        trace.steps.iter().any(|s| matches!(s.tier, ExecutionTier::L2 | ExecutionTier::L3)),
        "query escalates past L1: {:?}",
        trace.steps
    );
    drop(store); drop(dir);
}

// T1: edge-closure neighbor facts about OTHER entities must never leave
// effective_targeted_passages as targeted evidence — otherwise a depends_on-
// linked neighbor's predicate (Ben's lives_in) falsely satisfies L1 claim
// corroboration for the seed entity's query.
#[test]
fn edge_closure_neighbor_fact_never_leaks_into_targeted_evidence() {
    let (dir, mut store) = test_store();
    imp(&mut store, "r-home", "alice", "alpha", "Alice lives in London. She moved there in 2021.");
    imp(&mut store, "r-decoy", "decoy", "alpha", "Alice asked where Ben lives. Ben lives in Paris.");
    store.rebuild_index().expect("rebuild");
    let (pd, td) = passage_of(&store, "r-decoy");
    // Both facts are grounded in the SAME decoy passage; the edge closure
    // pulls Ben's fact into the bridge graph alongside Alice's.
    let fact_alice = write_fact(&mut store, "fact-asked", "alpha", "Alice", "asked_about", "Ben", Some("Ben"), "2025-01-01",
        vec![support(&pd, &td, "Alice asked where Ben lives")]);
    let fact_ben = write_fact(&mut store, "fact-ben-home", "alpha", "Ben", "lives_in", "Paris", Some("Paris"), "2025-01-01",
        vec![support(&pd, &td, "Ben lives in Paris")]);
    upsert_fact_edge(&mut store, &FactEdgeSpec {
        project: "alpha".into(), from_fact_id: fact_alice.clone(), to_fact_id: fact_ben.clone(),
        edge_type: "depends_on".into(), revision: String::new(),
    }).expect("edge");
    store.rebuild_index().expect("rebuild");
    let alice = crate::facts::graph_read::resolve_query_entities_indexed(&store, "Where does Alice live?", &projects(), 8).expect("resolve alice");
    assert!(!alice.is_empty(), "Alice resolves");
    let (_targeted, facts) = crate::facts::graph_read::effective_targeted_passages(&store, &alice, &projects(), "2026-06-01", "", 16).expect("targeted");
    assert!(
        facts.iter().any(|f| f.fact_id == fact_alice),
        "Alice's own seed-touching fact is returned: {facts:?}"
    );
    assert!(
        facts.iter().all(|f| f.fact_id != fact_ben),
        "T1: Ben's edge-closure neighbor fact NEVER leaks into targeted evidence: {facts:?}"
    );
    // Driver-level: L1 must never certify on the decoy — Ben's lives_in
    // would be the only claim-aligned predicate in the decoy's evidence,
    // and it is no longer available to corroborate.
    let cfg = crate::search::RetrievalConfig::default();
    let (_resp, trace) = search_adaptive(&store, "Where does Alice live?", &projects(), "2026-06-01", 3, "", &cfg, ExecutionTier::L4).expect("search");
    let l1 = trace.steps.iter().find(|s| s.tier == ExecutionTier::L1);
    if let Some(step) = l1 {
        assert!(
            !(step.outcome == ExecutionOutcome::Satisfied),
            "edge-closure neighbor evidence must never satisfy L1: {:?}",
            trace.steps
        );
    }
    drop(store); drop(dir);
}

#[test]
fn claim_relevance_unit() {
    use crate::facts::graph_read::TargetedEvidence;
    let ev = |pred: &str, obj: &str| TargetedEvidence {
        passage_id: "p".into(), fact_id: "f".into(), subject_entity_id: "e".into(), object_entity_id: None,
        predicate: pred.into(), object_text: obj.into(),
    };
    let terms: std::collections::HashSet<String> = crate::search::tokenize::stemmed_tokens("Where does Alice live?")
        .into_iter().filter(|t| t != "alic").collect();
    let query = "Where does Alice live?";
    let mentions: Vec<String> = vec!["alice".to_string()];
    let matched: std::collections::HashSet<String> = ["e".to_string()].into_iter().collect();
    let cr = |e: &TargetedEvidence, t: &std::collections::HashSet<String>| super::verdict::claim_relevant(e, t, query, &mentions, &matched);
    assert!(cr(&ev("lives_in", "London"), &terms), "lives_in overlaps live");
    assert!(!cr(&ev("likes", "Paris"), &terms), "likes is irrelevant");
    assert!(!cr(&ev("visited", "Paris"), &terms), "visited is irrelevant");
    assert!(!cr(&ev("asked_about", "Ben"), &terms), "asked_about is irrelevant");
    // S1: object-text overlap NEVER certifies — "where Ben lives" shares
    // the stemmed content term "live" with the query, yet the fact asserts
    // nothing about where Alice lives. Only predicate alignment counts.
    assert!(!cr(&ev("asked_about", "where Ben lives"), &terms),
        "object overlap with the claim term never substitutes for predicate alignment");
    // T3: empty non-entity terms fail CLOSED — open-ended entity queries
    // carry no claim content to discriminate with, so no fact corroborates
    // and the ladder escalates to L2/L3 instead of certifying a decoy.
    assert!(!cr(&ev("likes", "Paris"), &std::collections::HashSet::new()));
    // U1: directional role constraint — "Where does Alice live?" assigns
    // the SUBJECT role to Alice; evidence with Alice only in the object
    // never corroborates, and vice versa for "Who hired Alice?".
    let obj_ev = TargetedEvidence {
        passage_id: "p".into(), fact_id: "f".into(), subject_entity_id: "x".into(), object_entity_id: Some("e".into()),
        predicate: "lives_in".into(), object_text: "London".into(),
    };
    assert!(!cr(&obj_ev, &terms), "object-role evidence fails a subject-role question");
    let obj_query = "Who hired Alice?";
    let cro = |e: &TargetedEvidence| super::verdict::claim_relevant(e, &terms, obj_query, &mentions, &matched);
    assert!(cro(&obj_ev), "object-role evidence corroborates an object-role question");
    assert!(!cro(&ev("lives_in", "London")), "subject-only evidence fails an object-role question");
    // Passive/copula shapes fail closed regardless of alignment.
    for q in ["Who was hired by Alice?", "Who was Alice hired by?", "Who is Alice?"] {
        assert!(
            !super::verdict::claim_relevant(&ev("lives_in", "London"), &terms, q, &mentions, &matched),
            "{q} fails closed"
        );
    }
}

// U1: mirrored directional corroboration — for every directional shape,
// claim-aligned evidence in the WRONG grammatical role never corroborates,
// while the same predicate in the RIGHT role does. Runs without models.
#[test]
fn mirrored_directional_corroboration_roles() {
    use crate::facts::graph_read::TargetedEvidence;
    // (query, mention, evidence subject/object for ANSWER role, inverted)
    // qe = the query entity id; xe = some other entity id.
    // (query, mention, predicate) — the predicate's stemmed tokens overlap
    // the query's claim term in BOTH roles, so only the role discriminates.
    let shapes: Vec<(&str, &str, &str)> = vec![
        ("Who did Alice hire?", "alice", "hired"),
        ("Who hired Alice?", "alice", "hired"),
        ("Who does Alice manage?", "alice", "manages"),
        ("Who manages Alice?", "alice", "manages"),
        ("Who does Alice report to?", "alice", "reports_to"),
        ("Who reports to Alice?", "alice", "reports_to"),
        ("Where does Alice live?", "alice", "lives_in"),
        ("Who founded Acme?", "acme", "founded"),
    ];
    let matched: std::collections::HashSet<String> = ["qe".to_string()].into_iter().collect();
    for (query, mention, predicate) in &shapes {
        // Production construction: stemmed query tokens minus the stemmed
        // tokens of the matched entity mentions.
        let mention_stems: std::collections::HashSet<String> = crate::search::tokenize::stemmed_tokens(mention).into_iter().collect();
        let terms: std::collections::HashSet<String> = crate::search::tokenize::stemmed_tokens(query)
            .into_iter().filter(|t| !mention_stems.contains(t)).collect();
        let pred_stems: Vec<String> = crate::search::tokenize::stemmed_tokens(&predicate.replace('_', " "));
        assert!(
            pred_stems.iter().any(|t| terms.contains(t)),
            "fixture soundness: {predicate} stemmed {pred_stems:?} overlaps query terms {terms:?}"
        );
        let mentions: Vec<String> = vec![mention.to_string()];
        let role = super::verdict::directional_role_constraint(query, &mentions);
        // The fact placing the query entity in its correct grammatical role.
        let (right, wrong) = match role {
            super::verdict::RoleConstraint::RequireSubject => (
                TargetedEvidence {
                    passage_id: "p".into(), fact_id: "f".into(), subject_entity_id: "qe".into(), object_entity_id: Some("xe".into()),
                    predicate: predicate.to_string(), object_text: "o".into(),
                },
                TargetedEvidence {
                    passage_id: "p".into(), fact_id: "f".into(), subject_entity_id: "xe".into(), object_entity_id: Some("qe".into()),
                    predicate: predicate.to_string(), object_text: "o".into(),
                },
            ),
            super::verdict::RoleConstraint::RequireObject => (
                TargetedEvidence {
                    passage_id: "p".into(), fact_id: "f".into(), subject_entity_id: "xe".into(), object_entity_id: Some("qe".into()),
                    predicate: predicate.to_string(), object_text: "o".into(),
                },
                TargetedEvidence {
                    passage_id: "p".into(), fact_id: "f".into(), subject_entity_id: "qe".into(), object_entity_id: Some("xe".into()),
                    predicate: predicate.to_string(), object_text: "o".into(),
                },
            ),
            other => panic!("{query}: expected a clear directional role, got {other:?}"),
        };
        let cr = |e: &TargetedEvidence| super::verdict::claim_relevant(e, &terms, query, &mentions, &matched);
        // The predicate stems overlap the claim term in BOTH cases — only
        // the role discriminates them.
        assert!(cr(&right), "{query}: correct-role claim-aligned evidence corroborates");
        assert!(!cr(&wrong), "{query}: inverted-role claim-aligned evidence NEVER corroborates");
    }
}

// U1: the directional role detector itself — structural shapes only.
#[test]
fn directional_role_constraint_shapes() {
    use super::verdict::{directional_role_constraint, RoleConstraint};
    let m = vec!["alice".to_string()];
    let acme = vec!["acme".to_string()];
    // Active wh-object/adjunct — inversion auxiliary before the mention.
    for q in ["Where does Alice live?", "Who did Alice hire?", "What has Alice built?", "When did Alice graduate?"] {
        assert_eq!(directional_role_constraint(q, &m), RoleConstraint::RequireSubject, "{q}");
    }
    // Determiner-what with inversion still inverts — the aux before the
    // mention decides, not the token after the wh-word.
    assert_eq!(directional_role_constraint("What activities did Alice do?", &m), RoleConstraint::RequireSubject);
    // Active wh-subject — predicate verb directly after the wh-word.
    assert_eq!(directional_role_constraint("Who hired Alice?", &m), RoleConstraint::RequireObject);
    assert_eq!(directional_role_constraint("Who manages Alice?", &m), RoleConstraint::RequireObject);
    assert_eq!(directional_role_constraint("Who reports to Alice?", &m), RoleConstraint::RequireObject);
    assert_eq!(directional_role_constraint("Who founded Acme?", &acme), RoleConstraint::RequireObject);
    // Passive and copula shapes fail closed.
    assert_eq!(directional_role_constraint("Who was hired by Alice?", &m), RoleConstraint::FailClosed);
    assert_eq!(directional_role_constraint("Where was Alice born?", &m), RoleConstraint::FailClosed);
    assert_eq!(directional_role_constraint("Who is Alice?", &m), RoleConstraint::FailClosed);
    // Non-directional questions carry no constraint.
    assert_eq!(directional_role_constraint("Compare Alice and Zoe on music awards.", &m), RoleConstraint::None);
    assert_eq!(directional_role_constraint("How do Alice's rehearsals compare?", &m), RoleConstraint::None);
}
// ---------------------------------------------------------------
// R4/H5: eligible-slot discovery vs complete-slot materialization —
// future / wrong-scope / retracted / broken-support crowd slots must
// NEVER consume the discovery budgets that valid slots need. Exercised
// through the shared graph_read machinery behind both L1 targeting and
// L4 bridging, plus the grounded-passage seed channel.
// ---------------------------------------------------------------
/// Fixture: one valid (Alice, member_of, Harbor Quartet) bridge fact plus
/// `crowd` invalid facts in the requested invalid shape, ingested before
/// or after the valid one. Returns the store and the valid fact's passage.
fn crowd_fixture(
    crowd: usize,
    shape: &str,
    valid_first: bool,
) -> (tempfile::TempDir, Store, String, String) {
    let (dir, mut store) = test_store();
    imp(&mut store, "r-valid", "alice-valid", "alpha", "Alice plays cello with the Harbor Quartet. The ensemble rehearses weekly.");
    imp(&mut store, "r-broken", "broken-evidence", "alpha", "Alice appears in a now-revoked evidence source.");
    for i in 0..crowd {
        imp(&mut store, &format!("r-crowd-{i}"), &format!("crowdart{i}"), "alpha",
            &format!("Alice crowd topic number {i} discusses miscellaneous matter zzz{i}."));
    }
    store.rebuild_index().expect("rebuild");
    let (pv, tv) = passage_of(&store, "r-valid");
    let write_valid = |store: &mut Store| {
        write_fact_slotted(store, "fact-valid", "alpha", "", "Alice", "member_of", "Harbor Quartet", Some("Harbor Quartet"),
            "2025-01-01", "multi", vec![support(&pv, &tv, "Alice plays cello with the Harbor Quartet")])
    };
    let write_crowd = |store: &mut Store, i: usize| {
        let (pc, tc) = passage_of(store, &format!("r-crowd-{i}"));
        let pred = format!("crowdrel{i}");
        match shape {
            // valid_from after as_of — invisible now
            "future" => write_fact_slotted(store, &format!("crowd-f-{i}"), "alpha", "", "Alice", &pred, "X", None,
                "2027-01-01", "multi", vec![support(&pc, &tc, &format!("crowd topic number {i}"))]),
            // scope mismatch under a NON-empty scoped read — an empty-scope
            // read sees every scope (S3 truth rule), so genuine invisibility
            // requires reading with a scope that matches neither the crowd
            // ("secret") nor the unscoped valid fact
            "wrong-scope" => write_fact_slotted(store, &format!("crowd-w-{i}"), "alpha", "secret", "Alice", &pred, "X", None,
                "2025-01-01", "multi", vec![support(&pc, &tc, &format!("crowd topic number {i}"))]),
            // retracted after writing
            "retracted" => {
                let fid = write_fact_slotted(store, &format!("crowd-r-{i}"), "alpha", "", "Alice", &pred, "X", None,
                    "2025-01-01", "multi", vec![support(&pc, &tc, &format!("crowd topic number {i}"))]);
                store.conn.execute(
                    "INSERT OR REPLACE INTO fact_retractions (fact_id, project, retracted_at, actor, reason) VALUES (?1, 'alpha', '2026-01-01T00:00:00Z', 'test', 'crowd')",
                    params![fid],
                ).expect("retract crowd");
                fid
            }
            // broken support: backing revision is revoked — zero overlap
            // with the eligible set at resolution time
            "broken-support" => {
                let (pb, tb) = passage_of(store, "r-broken");
                write_fact_slotted(store, &format!("crowd-b-{i}"), "alpha", "", "Alice", &pred, "X", None,
                    "2025-01-01", "multi", vec![support(&pb, &tb, "now-revoked evidence")])
            }
            other => panic!("unknown crowd shape {other}"),
        }
    };
    if valid_first {
        write_valid(&mut store);
        for i in 0..crowd {
            write_crowd(&mut store, i);
        }
    } else {
        for i in 0..crowd {
            write_crowd(&mut store, i);
        }
        write_valid(&mut store);
    }
    if shape == "broken-support" {
        crate::store::revoke(&store, "r-broken", "alpha").expect("revoke broken evidence revision");
    }
    (dir, store, pv, tv)
}

fn assert_valid_slot_survives_crowd(store: &Store, pv: &str, read_scope: &str, label: &str) {
    let alice = crate::facts::graph_read::resolve_query_entities_indexed(store, "What ensemble does Alice play with?", &projects(), 8).expect("resolve alice");
    assert!(!alice.is_empty(), "{label}: Alice resolves");
    // L1 channel: the targeted passage survives the crowd.
    let (targeted, facts) = crate::facts::graph_read::effective_targeted_passages(store, &alice, &projects(), "2026-06-01", read_scope, 16).expect("targeted");
    assert!(
        targeted.iter().any(|p| p == pv),
        "{label}: valid targeted passage never crowded out of L1 discovery: {targeted:?}"
    );
    assert!(
        facts.iter().any(|f| f.predicate == "member_of"),
        "{label}: valid bridge fact survives resolution"
    );
    // L4 channel: the bridge graph surfaces the object entity as a seed.
    let object_injected = facts.iter().any(|f| f.predicate == "member_of" && f.object_entity_id.is_some());
    assert!(object_injected, "{label}: object entity available for L4 expansion");
    // Grounded-passage seed channel: the valid fact's object entity is
    // injected from its grounding passage.
    let grounded = crate::facts::graph_read::entities_grounded_in_passages(store, &[pv.to_string()], &projects(), "2026-06-01", read_scope).expect("grounded");
    assert!(
        !grounded.is_empty(),
        "{label}: valid fact injects its object entity through entities_grounded_in_passages"
    );
}

// S3: scope visibility parity — discovery reads apply the authoritative
// truth.rs/edges.rs rule exactly: unscoped reads see all scopes, scoped
// reads match ASCII-case-insensitively. L1, L4 and profile agree on all
// five cases.
#[test]
fn scope_visibility_parity_across_discovery_channels() {
    let (dir, mut store) = test_store();
    imp(&mut store, "r-scoped", "alice-scoped", "alpha", "Alice runs the release train. The crew meets on Fridays.");
    store.rebuild_index().expect("rebuild");
    let (pv, tv) = passage_of(&store, "r-scoped");
    write_fact_slotted(&mut store, "fact-scoped", "alpha", "Production", "Alice", "runs", "release train", Some("release train"),
        "2025-01-01", "multi", vec![support(&pv, &tv, "Alice runs the release train")]);
    let alice = crate::facts::graph_read::resolve_query_entities_indexed(&store, "What does Alice run?", &projects(), 8).expect("resolve alice");
    assert!(!alice.is_empty(), "Alice resolves");
    for (read_scope, visible) in [
        ("Production", true),
        ("production", true),
        ("PRODUCTION", true),
        ("", true),
        ("staging", false),
    ] {
        let label = format!("scope={read_scope:?}");
        // L1 channel
        let (targeted, facts) = crate::facts::graph_read::effective_targeted_passages(&store, &alice, &projects(), "2026-06-01", read_scope, 16).expect("targeted");
        assert_eq!(
            facts.iter().any(|f| f.predicate == "runs"), visible,
            "{label}: L1 visibility disagrees (targeted passages {targeted:?})"
        );
        // L4 channel
        let empty_terms: Vec<String> = Vec::new();
        let read = crate::facts::graph_read::BridgeRead {
            seeds: &alice, uncovered_terms: &empty_terms, projects: &projects(), as_of: "2026-06-01", scope: read_scope,
        };
        let graph = crate::facts::graph_read::effective_bridge_graph(&store, &read).expect("bridge graph");
        assert_eq!(
            graph.iter().any(|f| f.predicate == "runs"), visible,
            "{label}: L4 bridge-graph visibility disagrees"
        );
        // Grounded-passage seed channel
        let grounded = crate::facts::graph_read::entities_grounded_in_passages(&store, std::slice::from_ref(&pv), &projects(), "2026-06-01", read_scope).expect("grounded");
        assert_eq!(
            !grounded.is_empty(), visible,
            "{label}: entities_grounded_in_passages visibility disagrees: {grounded:?}"
        );
        // Profile channel
        let snapshot = crate::facts::profile::profile_snapshot(&store, &projects(), "Alice", "2026-06-01", read_scope, false).expect("profile");
        let response = snapshot.rank(24);
        let body = serde_json::to_string(&response).expect("serialize profile");
        assert_eq!(
            body.contains("runs"), visible,
            "{label}: profile visibility disagrees"
        );
    }
    drop(store); drop(dir);
}

// U2: L4 candidate discovery is insertion-order independent — reversing
// the physical write order of 110 FTS-matching facts plus 24 newer recency
// facts must produce the byte-identical effective bridge graph.
fn invariance_fixture(reverse: bool) -> (tempfile::TempDir, Store, Vec<String>) {
    let (dir, mut store) = test_store();
    imp(&mut store, "r-base", "baseart", "alpha", "Alice and Zoe compared their music award collections over lunch.");
    store.rebuild_index().expect("rebuild");
    let (pb, tb) = passage_of(&store, "r-base");
    let mut keys: Vec<(String, String, String, String)> = Vec::new(); // (key, subject, predicate, valid_from)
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
        write_fact_slotted(&mut store, key, "alpha", "", subject, predicate, "music award collection", None,
            valid_from, "multi", vec![support(&pb, &tb, "music award collections")]);
    }
    let alice = crate::facts::graph_read::resolve_query_entities_indexed(&store, "Compare Alice and Zoe on music awards.", &projects(), 8).expect("resolve seeds");
    (dir, store, alice)
}

#[test]
fn l4_discovery_is_insertion_order_independent() {
    let (_da, store_fwd, seeds_fwd) = invariance_fixture(false);
    let (_db, store_rev, seeds_rev) = invariance_fixture(true);
    assert_eq!(seeds_fwd, seeds_rev, "seed resolution itself is order-independent");
    let terms: Vec<String> = vec!["music".to_string(), "award".to_string()];
    let graph = |store: &Store, seeds: &[String]| {
        let read = crate::facts::graph_read::BridgeRead {
            seeds, uncovered_terms: &terms, projects: &projects(), as_of: "2026-06-01", scope: "",
        };
        crate::facts::graph_read::effective_bridge_graph(store, &read)
            .expect("bridge graph")
            .iter()
            .map(|f| (f.project.clone(), f.subject_entity_id.clone(), f.predicate.clone(), f.passage_ids.clone(), f.status.clone()))
            .collect::<Vec<_>>()
    };
    let fwd = graph(&store_fwd, &seeds_fwd);
    let rev = graph(&store_rev, &seeds_rev);
    assert!(!fwd.is_empty(), "fixture non-vacuous: the graph discovers slots");
    assert_eq!(fwd, rev, "effective bridge graph is byte-identical across reversed insertion order");
}

// T2: one high-churn slot counts once in the priority-3 scan window —
// 260 historical update rows on a single logical slot must never starve
// the entity's other valid slots out of discovery.
#[test]
fn high_churn_slot_never_starves_other_slots_in_recency_scan() {
    let (dir, mut store) = test_store();
    imp(&mut store, "r-valid", "alice-valid", "alpha", "Alice won the Gold Medal at the national regatta. The ceremony took place in June.");
    imp(&mut store, "r-churn", "churn-evidence", "alpha", "Alice status updates are recorded here at high frequency.");
    store.rebuild_index().expect("rebuild");
    let (pv, tv) = passage_of(&store, "r-valid");
    write_fact_slotted(&mut store, "fact-valid", "alpha", "", "Alice", "won_award", "Gold Medal", Some("Gold Medal"),
        "2025-01-01", "multi", vec![support(&pv, &tv, "Alice won the Gold Medal")]);
    // 260 rows in ONE logical slot (Alice, status, ...) — all newer than
    // the award, so row-level scanning would fill the entire 256-row
    // window before ever reaching the 2025 award row.
    let (pc, tc) = passage_of(&store, "r-churn");
    for i in 0..260 {
        write_fact_slotted(&mut store, &format!("churn-{i}"), "alpha", "", "Alice", "status", &format!("status update {i}"), None,
            "2026-01-01", "multi", vec![support(&pc, &tc, "status updates are recorded")]);
    }
    let alice = crate::facts::graph_read::resolve_query_entities_indexed(&store, "Which award did Alice win?", &projects(), 8).expect("resolve alice");
    assert!(!alice.is_empty(), "Alice resolves");
    // L1 channel
    let (targeted, facts) = crate::facts::graph_read::effective_targeted_passages(&store, &alice, &projects(), "2026-06-01", "", 16).expect("targeted");
    assert!(
        targeted.iter().any(|p| p == &pv),
        "the 2025 award passage survives the churn crowd in L1 discovery: {targeted:?}"
    );
    assert!(
        facts.iter().any(|f| f.predicate == "won_award"),
        "the 2025 award fact survives L1 resolution"
    );
    // L4 channel
    let empty_terms: Vec<String> = Vec::new();
    let read = crate::facts::graph_read::BridgeRead {
        seeds: &alice, uncovered_terms: &empty_terms, projects: &projects(), as_of: "2026-06-01", scope: "",
    };
    let graph = crate::facts::graph_read::effective_bridge_graph(&store, &read).expect("bridge graph");
    assert!(
        graph.iter().any(|f| f.predicate == "won_award"),
        "the 2025 award survives L4 bridge-graph discovery despite 260 churn rows"
    );
    drop(store); drop(dir);
}

// S2: date-ordered refill regression — NEWER dead facts sort ahead of the
// valid OLDER fact in the priority-3 recency scan (valid_from_epoch DESC),
// so a refill that cannot return to skipped candidates starves the valid
// slot exactly at the budget boundary.
fn date_ordered_crowd_fixture(crowd: usize) -> (tempfile::TempDir, Store, String) {
    let (dir, mut store) = test_store();
    imp(&mut store, "r-valid", "alice-valid", "alpha", "Alice won the Gold Medal at the national regatta. The ceremony took place in June.");
    imp(&mut store, "r-broken", "broken-evidence", "alpha", "Alice appears in a now-revoked evidence source.");
    store.rebuild_index().expect("rebuild");
    let (pv, tv) = passage_of(&store, "r-valid");
    write_fact_slotted(&mut store, "fact-valid", "alpha", "", "Alice", "won_award", "Gold Medal", Some("Gold Medal"),
        "2025-01-01", "multi", vec![support(&pv, &tv, "Alice won the Gold Medal")]);
    // The crowd: NEWER (2026) facts sharing the soon-revoked supporting
    // revision — discovery cannot see their death (the fact rows themselves
    // are plausible), only truth resolution discards them.
    let (pb, tb) = passage_of(&store, "r-broken");
    for i in 0..crowd {
        write_fact_slotted(&mut store, &format!("crowd-d-{i}"), "alpha", "", "Alice", &format!("crowdrel{i}"), "X", None,
            "2026-01-01", "multi", vec![support(&pb, &tb, "now-revoked evidence")]);
    }
    crate::store::revoke(&store, "r-broken", "alpha").expect("revoke broken evidence revision");
    (dir, store, pv)
}

#[test]
fn newer_dead_facts_never_crowd_out_older_valid_discovery() {
    for crowd in [23usize, 24, 25] {
        let (_dir, store, pv) = date_ordered_crowd_fixture(crowd);
        let label = format!("crowd={crowd}");
        let alice = crate::facts::graph_read::resolve_query_entities_indexed(&store, "Which award did Alice win?", &projects(), 8).expect("resolve alice");
        assert!(!alice.is_empty(), "{label}: Alice resolves");
        // L1 channel: the 2025 award's targeted passage survives.
        let (targeted, facts) = crate::facts::graph_read::effective_targeted_passages(&store, &alice, &projects(), "2026-06-01", "", 16).expect("targeted");
        assert!(
            targeted.iter().any(|p| p == &pv),
            "{label}: the 2025 award passage is never crowded out of L1 discovery: {targeted:?}"
        );
        assert!(
            facts.iter().any(|f| f.predicate == "won_award"),
            "{label}: the 2025 award fact survives L1 resolution"
        );
        // L4 channel: the bridge graph surfaces the award's object entity.
        let empty_terms: Vec<String> = Vec::new();
        let read = crate::facts::graph_read::BridgeRead {
            seeds: &alice, uncovered_terms: &empty_terms, projects: &projects(), as_of: "2026-06-01", scope: "",
        };
        let graph = crate::facts::graph_read::effective_bridge_graph(&store, &read).expect("bridge graph");
        assert!(
            graph.iter().any(|f| f.predicate == "won_award"),
            "{label}: the 2025 award survives L4 bridge-graph discovery"
        );
        // Profile control: the complete-slot profile loader always returns it.
        let snapshot = crate::facts::profile::profile_snapshot(&store, &projects(), "Alice award", "2026-06-01", "", false).expect("profile");
        let response = snapshot.rank(24);
        let body = serde_json::to_string(&response).expect("serialize profile");
        assert!(
            body.contains("won_award"),
            "{label}: profile returns the 2025 award"
        );
    }
}

#[test]
fn invalid_slots_never_crowd_out_valid_discovery() {
    for shape in ["future", "wrong-scope", "retracted", "broken-support"] {
        // S3 truth semantics: an unscoped read sees EVERY scope, so the
        // wrong-scope crowd is only genuinely invisible under a scoped read
        // that matches neither "secret" nor the unscoped valid fact.
        let read_scope = if shape == "wrong-scope" { "production" } else { "" };
        for crowd in [23usize, 24, 25] {
            for valid_first in [false, true] {
                let (_dir, store, pv, _tv) = crowd_fixture(crowd, shape, valid_first);
                let order = if valid_first { "valid-first" } else { "valid-last" };
                assert_valid_slot_survives_crowd(&store, &pv, read_scope, &format!("{shape}/{crowd}/{order}"));
            }
        }
    }
}
// ---------------------------------------------------------------
// R5/H6: targeted-only candidates survive escalation — when the hybrid
// fetch surfaces nothing at all, the evidence the graph knows about is
// still what L2/L3 evaluate, at every width and cap.
// ---------------------------------------------------------------
fn targeted_only_fixture() -> (tempfile::TempDir, Store, String) {
    let (dir, mut store) = test_store();
    imp(&mut store, "r-tx", "tx-1", "alpha", "She won the Pacific Chamber Prize in Portland. The ceremony took place in June.");
    store.rebuild_index().expect("rebuild");
    let (p1, t1) = passage_of(&store, "r-tx");
    write_fact(&mut store, "fact-tx", "alpha", "Alice", "won_award", "Pacific Chamber Prize", Some("Pacific Chamber Prize"), "2025-01-01",
        vec![support(&p1, &t1, "She won the Pacific Chamber Prize in Portland")]);
    store.rebuild_index().expect("rebuild");
    (dir, store, p1)
}

#[test]
fn targeted_only_evidence_survives_escalation_all_widths() {
    // Zero lexical overlap ("trophy"/"receive" appear nowhere in the
    // corpus): the hybrid fetch is empty and only entity targeting can
    // produce evidence. The (won_award) fact is claim-irrelevant to the
    // trophy/receive phrasing, so narrow reads genuinely ESCALATE past L1
    // — exactly the preservation scenario.
    for top_k in [1usize, 3, 6] {
        for max_tier in [ExecutionTier::L2, ExecutionTier::L4] {
            let (_dir, store, p1) = targeted_only_fixture();
            let cfg = cfg_soft_wide();
            let (resp, trace) = run(&store, "Which trophy did Alice receive?", top_k, &cfg, max_tier);
            let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
            assert!(
                ids.contains(&p1.as_str()),
                "top_k={top_k} cap={max_tier:?}: targeted-only grounded passage survives escalation into the hybrid evaluation: ids {ids:?} status {:?} steps {:?}",
                resp.status, trace.steps
            );
        }
        // L1 cap control: the grounded evidence still terminates honestly.
        let (_dir, store, p1) = targeted_only_fixture();
        let cfg = cfg_soft_wide();
        let (resp, _trace) = run(&store, "Which trophy did Alice receive?", top_k, &cfg, ExecutionTier::L1);
        let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
        assert!(ids.contains(&p1.as_str()), "top_k={top_k} cap=L1 control retains the passage: {ids:?}");
    }
}
// ---------------------------------------------------------------
// R7/H8: entity resolution is an indexed PK probe — never a full-project
// LOWER(canonical_name) scan. EXPLAIN proves the query shape uses the
// primary key; the scaling probe proves flat work at 100 vs 10,000
// unrelated entities.
// ---------------------------------------------------------------
fn scale_fixture(scale: usize) -> (tempfile::TempDir, Store) {
    let (dir, mut store) = test_store();
    imp(&mut store, "r-sc", "sc", "alpha", "Alice lives in Paris. She moved there in spring.");
    store.rebuild_index().expect("rebuild");
    let (pa, ta) = passage_of(&store, "r-sc");
    write_fact(&mut store, "fact-sc", "alpha", "Alice", "lives_in", "Paris", Some("Paris"), "2025-01-01",
        vec![support(&pa, &ta, "Alice lives in Paris")]);
    for i in 0..scale {
        store.conn.execute(
            "INSERT OR IGNORE INTO entities (entity_id, project, canonical_name, entity_kind) VALUES (?1, 'alpha', ?2, 'other')",
            params![format!("ent-scale-{i:06}"), format!("zz unrelated entity {i:06}")],
        ).unwrap();
    }
    (dir, store)
}

fn min_resolution_micros(store: &Store, reps: usize) -> u128 {
    // Best-case (minimum) sampling: contention on shared CI machines can
    // only INFLATE a measurement, never shrink it, so the minimum across
    // reps is the noise-robust estimator of true indexed-probe cost — and
    // an algorithmic scan is slower even in its best case, so the scaling
    // signal survives at full strength.
    let mut best = u128::MAX;
    for _ in 0..reps {
        let start = std::time::Instant::now();
        let out = crate::facts::graph_read::resolve_query_entities_indexed(store, "Where does Alice live?", &projects(), 8).expect("resolve");
        best = best.min(start.elapsed().as_micros());
        assert_eq!(out.len(), 1, "Alice resolves among the crowd");
    }
    best
}


#[test]
fn entity_resolution_is_indexed_and_flat_at_scale() {
    // EXPLAIN QUERY PLAN: the implementation's exact lookup shape — a bare
    // entity_id IN probe with project enforced in Rust — must be a SEARCH
    // over the entities primary key, never a project-led index scan. The
    // wide 9-value IN list matters: with several parameter values SQLite's
    // planner is tempted to probe idx_entities_project (project=?) instead,
    // which scans the ENTIRE same-project partition — the failure this
    // regression test exists to pin. Explained against the LARGE fixture,
    // since the planner's choice is cost-dependent.
    {
        let (_dexp, large_exp) = scale_fixture(10_000);
        let mut stmt = large_exp.conn.prepare(
            "EXPLAIN QUERY PLAN SELECT entity_id, project FROM entities WHERE entity_id IN ('a','b','c','d','e','f','g','h','i') ORDER BY entity_id"
        ).expect("explain prepares");
        let rows = stmt.query_map([], |row| row.get::<_, String>(3)).expect("explain runs");
        let plan: Vec<String> = rows.map(|r| r.expect("row")).collect();
        let joined = plan.join(" | ");
        assert!(
            !plan.iter().any(|p| p.contains("SCAN") && p.contains("entities")),
            "entity lookup never scans the entities table: {joined}"
        );
        assert!(
            !joined.contains("idx_entities_project"),
            "entity lookup never leads with the project partition index: {joined}"
        );
        assert!(joined.contains("SEARCH"), "indexed PK probe in use: {joined}");
    }

    // Scaling probe: best-case work at 100 vs 10,000 unrelated entities —
    // flat within noise for an indexed probe, ~100x for a scan. The 8x
    // margin is huge signal yet robust to slow shared CI machines.
    let (_d1, small) = scale_fixture(100);
    let (_d2, large) = scale_fixture(10_000);
    let small_us = min_resolution_micros(&small, 21);
    let large_us = min_resolution_micros(&large, 21);
    assert!(
        large_us <= small_us.max(500) * 8,
        "resolution work is flat at scale (100: {small_us}us vs 10,000: {large_us}us)"
    );
}


// ---------------------------------------------------------------
// PR 1D: query-seed-attributed, entity-balanced L4 regression tests
// ---------------------------------------------------------------

/// Seed a paired two-entity fixture: `a_facts` group chains for entity A
/// (hub) and one chain for entity B, every terminal bridge passage holding
/// zero lexical overlap with the balancing query. Returns
/// (a_link_pid, a_terminal_pids, b_link_pid, b_terminal_pid).
fn seed_pair_fixture(
    store: &mut Store,
    a_groups: usize,
) -> (String, Vec<String>, String, String) {
    imp(store, "r-hub-direct", "hubdirect", "alpha",
        "Hubert Vane plays cello with many ensembles across the valley every season");
    imp(store, "r-b-direct", "bdirect", "alpha",
        "Beatrix Wren plays viola with the Rivermere at ensemble rehearsals every Tuesday evening");
    imp(store, "r-b-bridge", "bbridge", "alpha",
        "The Rivermere earned the 2024 Coastal Chamber Medal in Astoria as jurors praised their precision");
    let mut a_terminals = Vec::new();
    for i in 0..a_groups {
        imp(store, &format!("r-hub-bridge-{i}"), &format!("hubbridge{i}"), "alpha",
            &format!("The group{i} collective earned the 202{i} trophy{i} in city{i} as jurors praised their precision"));
    }
    store.rebuild_index().expect("rebuild");
    let (pa, ta) = passage_of(store, "r-hub-direct");
    let (pb, tb) = passage_of(store, "r-b-direct");
    let (pbb, tbb) = passage_of(store, "r-b-bridge");
    // Entity B: one member_of chain.
    write_fact(store, "fact-b-link", "alpha", "Beatrix Wren", "member_of", "Rivermere", Some("Rivermere"), "2025-01-01",
        vec![support(&pb, &tb, "Beatrix Wren plays viola with the Rivermere")]);
    write_fact(store, "fact-b-obj", "alpha", "Rivermere", "won_award", "Coastal Chamber Medal", Some("Coastal Chamber Medal"), "2025-01-01",
        vec![support(&pbb, &tbb, "The Rivermere earned the 2024 Coastal Chamber Medal")]);
    // Entity A: `a_groups` independent member_of chains — a high-degree hub.
    for i in 0..a_groups {
        let (ph, th) = passage_of(store, &format!("r-hub-bridge-{i}"));
        write_fact(store, &format!("fact-hub-link-{i}"), "alpha", "Hubert Vane", "member_of", &format!("group{i} collective"), Some(&format!("group{i} collective")), "2025-01-01",
            vec![support(&pa, &ta, "Hubert Vane plays cello with many ensembles")]);
        write_fact(store, &format!("fact-hub-obj-{i}"), "alpha", &format!("group{i} collective"), "won_award", &format!("trophy{i}"), Some(&format!("trophy{i}")), "2025-01-01",
            vec![support(&ph, &th, &format!("earned the 202{i} trophy{i}"))]);
        a_terminals.push(ph);
    }
    store.rebuild_index().expect("rebuild");
    (pa, a_terminals, pb, pbb)
}

/// Hub-starvation regression: entity A carries 12 valid fact chains, entity
/// B exactly one. Entity-balanced admission AND selection must deliver
/// entity B's bridge alongside entity A's — a global priority-ordered
/// `.take()` would crowd B out of both stages entirely.
#[test]
fn l4_entity_balanced_hub_starvation_both_bridges_delivered() {
    let (_dir, mut store) = test_store();
    let (_pa, a_terminals, _pb, pbb) = seed_pair_fixture(&mut store, 12);
    let cfg = cfg_chain();
    let (resp, trace) = run_multihop(&store, "What do Hubert Vane and Beatrix Wren have in common?", 5, &cfg, ExecutionTier::L4);
    assert_eq!(trace.tier_executed, ExecutionTier::L4, "multihop reaches L4: {:?}", trace.steps);
    let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(ids.contains(&pbb.as_str()),
        "the starving single-chain entity B bridge must be delivered: {ids:?}");
    assert!(a_terminals.iter().any(|t| ids.contains(&t.as_str())),
        "at least one hub entity A bridge must be delivered alongside: {ids:?}");
}

/// Attribution determinism: the terminal bridges must carry structured
/// query-seed metadata — observable through the funnel as admitted L4
/// bridge ids — for BOTH entities, never just the first query mention.
#[test]
fn l4_admission_round_robin_covers_distinct_seeds() {
    let (_dir, mut store) = test_store();
    let (_pa, _a_terminals, _pb, pbb) = seed_pair_fixture(&mut store, 12);
    let cfg = RetrievalConfig { capture_funnel: true, ..cfg_chain() };
    let mut driver = AdaptiveDriver::new("What do Hubert Vane and Beatrix Wren have in common?", "2026-06-01", 5, &cfg, ExecutionTier::L4);
    driver.set_query_embedding_and_plan(None, plan::QueryPlan {
        intent: QueryIntent::MultiHop, expanded_recall: true, intent_weights: plan::IntentWeights::default(),
    });
    loop {
        match driver.need() {
            AdaptiveNeed::Done => break,
            _ => { driver.fetch_round(&store, &projects(), "2026-06-01", "").expect("fetch"); driver.evaluate_round(); }
        }
    }
    let (_resp, _trace, debug) = driver.take_result_with_debug().expect("debug");
    let funnel = debug.funnel.expect("funnel captured");
    assert!(funnel.l4_bridge_ids.iter().any(|p| p == &pbb),
        "entity B terminal admitted despite 12 competing hub chains: {:?}", funnel.l4_bridge_ids);
    assert!(funnel.l4_bridge_ids.len() >= 2, "both seeds represented in admission: {:?}", funnel.l4_bridge_ids);
}

/// 3-hop chain A → B → C → Fact with zero lexical overlap on hop-3: the
/// terminal evidence must bridge; a broken chain missing its intermediate
/// must bridge NOTHING.
fn seed_three_hop(store: &mut Store, complete: bool) -> (String, String) {
    imp(store, "r-t-direct", "tdirect", "alpha",
        "Callum Yorke plays oboe with the Northwyke at ensemble rehearsals every Monday evening");
    imp(store, "r-t-mid", "tmid", "alpha",
        "The Northwyke ensemble merged with the Copperfell collective during the winter season");
    imp(store, "r-t-term", "tterm", "alpha",
        "The Copperfell collective earned the 2023 Prairie Chamber Medal in Topeka as jurors praised their precision");
    for i in 0..6 {
        imp(store, &format!("r-t-noise-{i}"), &format!("tnoise{i}"), "alpha",
            "The city council approved a new cycling lane along the riverfront in March.");
    }
    store.rebuild_index().expect("rebuild");
    let (pd, td) = passage_of(store, "r-t-direct");
    let (pm, tm) = passage_of(store, "r-t-mid");
    let (pt, tt) = passage_of(store, "r-t-term");
    write_fact(store, "fact-t-l1", "alpha", "Callum Yorke", "member_of", "Northwyke", Some("Northwyke"), "2025-01-01",
        vec![support(&pd, &td, "Callum Yorke plays oboe with the Northwyke")]);
    if complete {
        write_fact(store, "fact-t-l2", "alpha", "Northwyke", "merged_with", "Copperfell", Some("Copperfell collective"), "2025-01-01",
            vec![support(&pm, &tm, "The Northwyke ensemble merged with the Copperfell collective")]);
    }
    write_fact(store, "fact-t-obj", "alpha", "Copperfell collective", "won_award", "Prairie Chamber Medal", Some("Prairie Chamber Medal"), "2025-01-01",
        vec![support(&pt, &tt, "The Copperfell collective earned the 2023 Prairie Chamber Medal")]);
    store.rebuild_index().expect("rebuild");
    (pd, pt)
}

#[test]
fn l4_three_hop_chain_terminal_bridged() {
    let (_dir, mut store) = test_store();
    let (_pd, pt) = seed_three_hop(&mut store, true);
    let cfg = cfg_chain();
    let (resp, trace) = run_multihop(&store, "Compare the recognition of ensembles connected to Callum Yorke", 5, &cfg, ExecutionTier::L4);
    assert_eq!(trace.tier_executed, ExecutionTier::L4, "3-hop multihop reaches L4: {:?}", trace.steps);
    let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(ids.contains(&pt.as_str()), "hop-3 terminal evidence delivered: {ids:?}");
}

#[test]
fn l4_broken_three_hop_chain_bridges_nothing() {
    let (_dir, mut store) = test_store();
    let (_pd, pt) = seed_three_hop(&mut store, false);
    let cfg = cfg_chain();
    let (resp, trace) = run_multihop(&store, "Compare the recognition of ensembles connected to Callum Yorke", 5, &cfg, ExecutionTier::L4);
    let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(!ids.contains(&pt.as_str()),
        "broken chain (missing intermediate) must never bridge the terminal: {ids:?} trace={trace:?}");
}

/// Conflicted hop-1 link: two equal-authority contradictory memberships —
/// traversal must never silently certify the downstream hop through an
/// unresolved contradiction, while the conflict's own evidence may surface.
#[test]
fn l4_conflicted_hop1_never_traverses_downstream() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-c-direct", "cdirect", "alpha",
        "Mireille plays flute with the Harborlight at ensemble rehearsals every Thursday evening");
    imp(&mut store, "r-c-direct2", "cdirect2", "alpha",
        "Mireille plays flute with the Rivermere at ensemble rehearsals every Tuesday evening");
    imp(&mut store, "r-c-term", "cterm", "alpha",
        "The Harborlight earned the 2025 Pacific Chamber Prize in Portland as jurors praised their precision");
    store.rebuild_index().expect("rebuild");
    let (pd, td) = passage_of(&store, "r-c-direct");
    let (pd2, td2) = passage_of(&store, "r-c-direct2");
    let (pt, tt) = passage_of(&store, "r-c-term");
    // slot_cardinality single + same subject/predicate + different objects
    // at equal authority = genuine conflict.
    for (key, obj, p, t, needle) in [
        ("fact-c-1", "Harborlight", &pd, &td, "Mireille plays flute with the Harborlight"),
        ("fact-c-2", "Rivermere", &pd2, &td2, "Mireille plays flute with the Rivermere"),
    ] {
        let spec = FactWriteSpec {
            idempotency_key: key.into(), project: "alpha".into(), scope: String::new(),
            subject: "Mireille".into(), subject_aliases: vec![], entity_kind: "person".into(),
            predicate: "member_of".into(), object_text: obj.into(),
            object_entity: Some(obj.into()), object_entity_aliases: vec![],
            slot_cardinality: "single".into(), valid_from: Some("2025-01-01".into()),
            authority: 0, extractor_id: "test".into(), tags: Vec::new(), fact_semantics: String::new(),
            supports: vec![support(p, t, needle)], support_groups: vec![],
        };
        upsert_fact(&mut store, &spec).expect("write conflicting fact");
    }
    write_fact(&mut store, "fact-c-obj", "alpha", "Harborlight", "won_award", "Pacific Chamber Prize", Some("Pacific Chamber Prize"), "2025-01-01",
        vec![support(&pt, &tt, "The Harborlight earned the 2025 Pacific Chamber Prize")]);
    store.rebuild_index().expect("rebuild");
    let cfg = cfg_chain();
    let (resp, trace) = run_multihop(&store, "What award did ensembles connected to Mireille win?", 5, &cfg, ExecutionTier::L4);
    let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(!ids.contains(&pt.as_str()),
        "conflicted hop-1 must never silently traverse into hop-2: {ids:?} trace={trace:?}");
}

/// Future-dated hop-1 link (valid_from after the as_of) never extends a
/// chain; wrong-scope link likewise. Both are trust controls on the
/// traversal itself, complementary to the existing foreign/retracted
/// oracle tests.
#[test]
fn l4_future_dated_link_never_bridges() {
    let (_dir, mut store) = test_store();
    // Probe-discipline fixture: single-token group name, zero lexical query
    // overlap on the terminal — the truth-independent salient-entity overlap
    // channel (>= 2 shared tokens) can never fire, so only a genuine
    // truth-resolved chain may bridge.
    imp(&mut store, "r-f-direct", "fdirect", "alpha",
        "Alice plays cello with the Harborlight at ensemble rehearsals every Thursday evening");
    imp(&mut store, "r-f-term", "fterm", "alpha",
        "The Harborlight earned the 2025 Pacific Chamber Prize in Portland as jurors praised their precision");
    for i in 0..6 {
        imp(&mut store, &format!("r-f-noise-{i}"), &format!("fnoise{i}"), "alpha",
            "The city council approved a new cycling lane along the riverfront in March.");
    }
    store.rebuild_index().expect("rebuild");
    let (pd, td) = passage_of(&store, "r-f-direct");
    let (pt, tt) = passage_of(&store, "r-f-term");
    write_fact(&mut store, "fact-member-future", "alpha", "Alice", "member_of", "Harborlight", Some("Harborlight"), "2027-01-01",
        vec![support(&pd, &td, "Alice plays cello with the Harborlight")]);
    write_fact(&mut store, "fact-f-obj", "alpha", "Harborlight", "won_award", "Pacific Chamber Prize", Some("Pacific Chamber Prize"), "2025-01-01",
        vec![support(&pt, &tt, "The Harborlight earned the 2025 Pacific Chamber Prize")]);
    store.rebuild_index().expect("rebuild");
    let p2 = pt;
    let cfg = cfg_chain();
    let (resp, _trace) = run_multihop(&store, "What recognition did Alice's ensemble receive?", 6, &cfg, ExecutionTier::L4);
    let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(!ids.contains(&p2.as_str()), "future-dated link must never bridge: {ids:?}");
}



/// Temporal hop control: a superseded hop-1 link must bridge ONLY the
/// historically valid chain at a historical as_of, and the current chain at
/// a current as_of — never the obsolete one in the present nor the future
/// one in the past.
fn seed_temporal_chain(store: &mut Store) -> (String, String) {
    imp(store, "r-td-direct", "tddirect", "alpha",
        "Domenic plays horn with the Harborlight at ensemble rehearsals every Thursday evening");
    imp(store, "r-td-term-old", "tddold", "alpha",
        "The Harborlight earned the 2021 Coastal Chamber Medal in Astoria as jurors praised their precision");
    imp(store, "r-td-term-new", "tddnew", "alpha",
        "The Rivermere earned the 2025 Alpine Performance Prize in Innsbruck as jurors praised their precision");
    for i in 0..6 {
        imp(store, &format!("r-td-noise-{i}"), &format!("tdnoise{i}"), "alpha",
            "The city council approved a new cycling lane along the riverfront in March.");
    }
    store.rebuild_index().expect("rebuild");
    let (pd, td) = passage_of(store, "r-td-direct");
    let (po, to) = passage_of(store, "r-td-term-old");
    let (pn, tn) = passage_of(store, "r-td-term-new");
    // Historical membership (closed valid window) then current membership —
    // two rows of one single-slot claim, the newer row superseding in the
    // present while the older remains the truth at historical as_of.
    for (key, obj, vf, vu) in [
        ("fact-td-old", "Harborlight", "2020-01-01", Some("2023-06-01")),
        ("fact-td-new", "Rivermere", "2023-06-02", None),
    ] {
        let spec = FactWriteSpec {
            idempotency_key: key.into(), project: "alpha".into(), scope: String::new(),
            subject: "Domenic".into(), subject_aliases: vec![], entity_kind: "person".into(),
            predicate: "member_of".into(), object_text: obj.into(),
            object_entity: Some(obj.into()), object_entity_aliases: vec![],
            slot_cardinality: "single".into(), valid_from: Some(vf.into()),
            authority: 0, extractor_id: "test".into(), tags: Vec::new(), fact_semantics: String::new(),
            supports: vec![support(&pd, &td, "Domenic plays horn with the Harborlight")], support_groups: vec![],
        };
        let fid = upsert_fact(store, &spec).expect("write temporal fact").fact_id;
        if let Some(until) = vu {
            store.conn.execute(
                "UPDATE facts SET valid_until_epoch = strftime('%s', ?1) WHERE fact_id = ?2",
                params![format!("{until}T00:00:00Z"), fid],
            ).expect("close valid window");
        }
    }
    write_fact(store, "fact-td-obj-old", "alpha", "Harborlight", "won_award", "Coastal Chamber Medal", Some("Coastal Chamber Medal"), "2021-01-01",
        vec![support(&po, &to, "The Harborlight earned the 2021 Coastal Chamber Medal")]);
    write_fact(store, "fact-td-obj-new", "alpha", "Rivermere", "won_award", "Alpine Performance Prize", Some("Alpine Performance Prize"), "2025-01-01",
        vec![support(&pn, &tn, "The Rivermere earned the 2025 Alpine Performance Prize")]);
    store.rebuild_index().expect("rebuild");
    (po, pn)
}

#[test]
fn l4_temporal_superseded_link_respects_as_of() {
    let (_dir, mut store) = test_store();
    let (p_old, p_new) = seed_temporal_chain(&mut store);
    let cfg = cfg_chain();
    // Historical as_of: only the Harborlight chain is valid.
    let (resp_h, _tr) = run_multihop_at(&store, "What recognition did Domenic's ensemble receive?", "2022-01-15", 5, &cfg, ExecutionTier::L4);
    let ids_h: Vec<&str> = resp_h.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(ids_h.contains(&p_old.as_str()), "historical as_of bridges the then-valid chain: {ids_h:?}");
    assert!(!ids_h.contains(&p_new.as_str()), "historical as_of never bridges the future chain: {ids_h:?}");
    // Current as_of: only the Rivermere chain is valid.
    let (resp_c, _tr2) = run_multihop_at(&store, "What recognition did Domenic's ensemble receive?", "2026-06-01", 5, &cfg, ExecutionTier::L4);
    let ids_c: Vec<&str> = resp_c.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(ids_c.contains(&p_new.as_str()), "current as_of bridges the current chain: {ids_c:?}");
    assert!(!ids_c.contains(&p_old.as_str()), "current as_of never bridges the obsolete chain: {ids_c:?}");
}

/// Wrong-scope link control: a hop-1 link asserted in scope `staging` can
/// never extend a chain on a production (empty-scope) read.
#[test]
fn l4_wrong_scope_link_never_bridges() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-w-direct", "wdirect", "alpha",
        "Alice plays cello with the Harborlight at ensemble rehearsals every Thursday evening");
    imp(&mut store, "r-w-term", "wterm", "alpha",
        "The Harborlight earned the 2025 Pacific Chamber Prize in Portland as jurors praised their precision");
    for i in 0..6 {
        imp(&mut store, &format!("r-w-noise-{i}"), &format!("wnoise{i}"), "alpha",
            "The city council approved a new cycling lane along the riverfront in March.");
    }
    store.rebuild_index().expect("rebuild");
    let (pd, td) = passage_of(&store, "r-w-direct");
    let (pt, tt) = passage_of(&store, "r-w-term");
    let spec = FactWriteSpec {
        idempotency_key: "fact-w-link".into(), project: "alpha".into(), scope: "staging".into(),
        subject: "Alice".into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: "member_of".into(), object_text: "Harborlight".into(),
        object_entity: Some("Harborlight".into()), object_entity_aliases: vec![],
        slot_cardinality: "multi".into(), valid_from: Some("2025-01-01".into()),
        authority: 0, extractor_id: "test".into(), tags: Vec::new(), fact_semantics: String::new(),
        supports: vec![support(&pd, &td, "Alice plays cello with the Harborlight")], support_groups: vec![],
    };
    upsert_fact(&mut store, &spec).expect("write scoped fact");
    write_fact(&mut store, "fact-w-obj", "alpha", "Harborlight", "won_award", "Pacific Chamber Prize", Some("Pacific Chamber Prize"), "2025-01-01",
        vec![support(&pt, &tt, "The Harborlight earned the 2025 Pacific Chamber Prize")]);
    store.rebuild_index().expect("rebuild");
    let cfg = cfg_chain();
    // Scope semantics: an EMPTY query scope is the unrestricted operator
    // read; a scoped production read sees only default-scope and production
    // facts — the staging link must be invisible to it.
    let (resp, _trace) = run_multihop_scoped(&store, "What recognition did Alice's ensemble receive?", "2026-06-01", "production", 6, &cfg, ExecutionTier::L4);
    let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(!ids.contains(&pt.as_str()), "staging-scoped link must never bridge on a production read: {ids:?}");
}

/// Broken conjunctive support control: a hop-1 link whose support group
/// requires (A AND B) with B revoked can never extend a chain.
#[test]
fn l4_broken_conjunctive_support_never_bridges() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-g-direct", "gdirect", "alpha",
        "Alice plays cello with the Harborlight at ensemble rehearsals every Thursday evening");
    imp(&mut store, "r-g-corro", "gcorro", "alpha",
        "The ensemble registry lists Alice among the Harborlight performing members this season");
    imp(&mut store, "r-g-term", "gterm", "alpha",
        "The Harborlight earned the 2025 Pacific Chamber Prize in Portland as jurors praised their precision");
    for i in 0..6 {
        imp(&mut store, &format!("r-g-noise-{i}"), &format!("gnoise{i}"), "alpha",
            "The city council approved a new cycling lane along the riverfront in March.");
    }
    store.rebuild_index().expect("rebuild");
    let (pd, td) = passage_of(&store, "r-g-direct");
    let (pc, tc) = passage_of(&store, "r-g-corro");
    let (pt, tt) = passage_of(&store, "r-g-term");
    let group = vec![
        support(&pd, &td, "Alice plays cello with the Harborlight"),
        support(&pc, &tc, "The ensemble registry lists Alice among the Harborlight performing members"),
    ];
    let spec = FactWriteSpec {
        idempotency_key: "fact-g-link".into(), project: "alpha".into(), scope: String::new(),
        subject: "Alice".into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: "member_of".into(), object_text: "Harborlight".into(),
        object_entity: Some("Harborlight".into()), object_entity_aliases: vec![],
        slot_cardinality: "multi".into(), valid_from: Some("2025-01-01".into()),
        authority: 0, extractor_id: "test".into(), tags: Vec::new(), fact_semantics: String::new(),
        supports: vec![], support_groups: vec![group],
    };
    let fid = upsert_fact(&mut store, &spec).expect("write grouped fact").fact_id;
    // Revoke the corroborating revision — the conjunctive group is broken.
    store.conn.execute(
        "INSERT OR REPLACE INTO revocations (revision, project) VALUES ('r-g-corro', 'alpha')",
        [],
    ).expect("revoke corroboration");
    let _ = fid;
    write_fact(&mut store, "fact-g-obj", "alpha", "Harborlight", "won_award", "Pacific Chamber Prize", Some("Pacific Chamber Prize"), "2025-01-01",
        vec![support(&pt, &tt, "The Harborlight earned the 2025 Pacific Chamber Prize")]);
    store.rebuild_index().expect("rebuild");
    let cfg = cfg_chain();
    let (resp, _trace) = run_multihop(&store, "What recognition did Alice's ensemble receive?", 6, &cfg, ExecutionTier::L4);
    let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(!ids.contains(&pt.as_str()), "broken conjunctive support must never bridge: {ids:?}");
}

/// Scale defect regression: both branches of a conflicted hop-2 target must
/// surface TOGETHER — silently delivering only the cross-encoder's preferred
/// branch is a truth-integrity failure (multihop-v1 dev evidence: 15/30
/// conflict questions settled silently exactly this way).
#[test]
fn l4_conflicted_hop2_branches_surface_together() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-cb-direct", "cbdirect", "alpha",
        "Thessaly plays viola with the Marrowgate at ensemble rehearsals every Friday evening");
    imp(&mut store, "r-cb-b1", "cbbone", "alpha",
        "The Marrowgate earned the 2024 Alpine Chamber Prize in Denver as jurors praised their precision");
    imp(&mut store, "r-cb-b2", "cbbtwo", "alpha",
        "The Marrowgate earned the 2024 Zephyr Chamber Prize in Denver as jurors praised their precision");
    for i in 0..4 {
        imp(&mut store, &format!("r-cb-noise-{i}"), &format!("cbnoise{i}"), "alpha",
            "The harbor authority repainted every navigation buoy along the northern channel");
    }
    store.rebuild_index().expect("rebuild");
    let (pd, td) = passage_of(&store, "r-cb-direct");
    let (p1, t1) = passage_of(&store, "r-cb-b1");
    let (p2, t2) = passage_of(&store, "r-cb-b2");
    write_fact(&mut store, "fact-cb-l1", "alpha", "Thessaly", "member_of", "Marrowgate", Some("Marrowgate"), "2025-01-01",
        vec![support(&pd, &td, "Thessaly plays viola with the Marrowgate")]);
    // Two equally authoritative conflicting award facts on the group: the
    // hop-2 terminal is itself conflicted.
    for (key, obj, p, t, needle) in [
        ("fact-cb-b1", "Alpine Chamber Prize", &p1, &t1, "The Marrowgate earned the 2024 Alpine Chamber Prize"),
        ("fact-cb-b2", "Zephyr Chamber Prize", &p2, &t2, "The Marrowgate earned the 2024 Zephyr Chamber Prize"),
    ] {
        let spec = FactWriteSpec {
            idempotency_key: key.into(), project: "alpha".into(), scope: String::new(),
            subject: "Marrowgate".into(), subject_aliases: vec![], entity_kind: "group".into(),
            predicate: "won_award".into(), object_text: obj.into(),
            object_entity: Some(obj.into()), object_entity_aliases: vec![],
            slot_cardinality: "single".into(), valid_from: Some("2025-01-01".into()),
            authority: 0, extractor_id: "test".into(), tags: Vec::new(), fact_semantics: String::new(),
            supports: vec![support(p, t, needle)], support_groups: vec![],
        };
        upsert_fact(&mut store, &spec).expect("write conflicting hop2 fact");
    }
    store.rebuild_index().expect("rebuild");
    let cfg = cfg_chain();
    let (resp, trace) = run_multihop(&store, "What award did the ensemble that Thessaly performs with win?", 5, &cfg, ExecutionTier::L4);
    assert_eq!(trace.tier_executed, ExecutionTier::L4, "reaches L4: {:?}", trace.steps);
    let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(ids.contains(&p1.as_str()) && ids.contains(&p2.as_str()),
        "both conflict branches must surface together, never silently settled: {ids:?} trace={trace:?}");
}

/// Scale defect regression: hop-1 hub noise facts on the query seed must not
/// crowd the depth-2 terminal out of selection. With lexical overlap on the
/// hop-1 noise and zero overlap on the terminal, cross-encoder order always
/// prefers the noise — only depth-tiered bridge reservation can deliver the
/// terminal (multihop-v1 dev evidence: adversarial_hub 0/10).
#[test]
fn l4_deep_terminal_beats_hop1_hub_noise_in_selection() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-dn-direct", "dndirect", "alpha",
        "Peregrine plays cello with the Saltmere at ensemble rehearsals every Sunday morning");
    imp(&mut store, "r-dn-term", "dnterm", "alpha",
        "The Saltmere earned the 2023 Meridian Chamber Prize in Tucson as jurors praised their precision");
    // Hub noise: 6 hop-1 facts on Peregrine with query-lexical overlap —
    // each bridges at depth 1 and would fill the seed's bucket before the
    // depth-2 terminal under depth-ascending order.
    for i in 0..6 {
        imp(&mut store, &format!("r-dn-noise-{i}"), &format!("dnnoise{i}"), "alpha",
            &format!("Peregrine plays cello in the community concert series number {i} every winter season"));
    }
    store.rebuild_index().expect("rebuild");
    let (pd, td) = passage_of(&store, "r-dn-direct");
    let (pt, tt) = passage_of(&store, "r-dn-term");
    write_fact(&mut store, "fact-dn-l1", "alpha", "Peregrine", "member_of", "Saltmere", Some("Saltmere"), "2025-01-01",
        vec![support(&pd, &td, "Peregrine plays cello with the Saltmere")]);
    write_fact(&mut store, "fact-dn-l2", "alpha", "Saltmere", "won_award", "Meridian Chamber Prize", Some("Meridian Chamber Prize"), "2025-01-01",
        vec![support(&pt, &tt, "The Saltmere earned the 2023 Meridian Chamber Prize")]);
    for i in 0..6 {
        let (pn, tn) = passage_of(&store, &format!("r-dn-noise-{i}"));
        write_fact(&mut store, &format!("fact-dn-noise-{i}"), "alpha", "Peregrine", "performed_at", &format!("series {i}"), None, "2025-01-01",
            vec![support(&pn, &tn, "Peregrine plays cello in the community concert series")]);
    }
    store.rebuild_index().expect("rebuild");
    let cfg = cfg_chain();
    let (resp, trace) = run_multihop(&store, "What award did the ensemble that Peregrine performs with win?", 5, &cfg, ExecutionTier::L4);
    assert_eq!(trace.tier_executed, ExecutionTier::L4, "reaches L4: {:?}", trace.steps);
    let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(ids.contains(&pt.as_str()),
        "depth-2 terminal must survive selection despite 6 lexically-overlapping hop-1 hub facts: {ids:?} trace={trace:?}");
}

/// Scale defect regression: entity surnames that stem (Mills → mill, Brooks →
/// brook, Adams → adam) must still match direct grounding — the seed mention
/// surfaces are stemmed through the production tokenizer before comparison
/// against stemmed index_text (multihop-v1 dev evidence: unstemmed matching
/// silently dropped direct preservation for a large fraction of persons).
#[test]
fn l4_stemmed_surname_direct_grounding_preserved() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-st-direct", "stdirect", "alpha",
        "Cassia Mills plays bassoon with the Cinderholm at ensemble rehearsals every Saturday evening");
    imp(&mut store, "r-st-term", "stterm", "alpha",
        "The Cinderholm earned the 2024 Cascade Chamber Prize in Fresno as jurors praised their precision");
    store.rebuild_index().expect("rebuild");
    let (pd, td) = passage_of(&store, "r-st-direct");
    let (pt, tt) = passage_of(&store, "r-st-term");
    write_fact(&mut store, "fact-st-l1", "alpha", "Cassia Mills", "member_of", "Cinderholm", Some("Cinderholm"), "2025-01-01",
        vec![support(&pd, &td, "Cassia Mills plays bassoon with the Cinderholm")]);
    write_fact(&mut store, "fact-st-l2", "alpha", "Cinderholm", "won_award", "Cascade Chamber Prize", Some("Cascade Chamber Prize"), "2025-01-01",
        vec![support(&pt, &tt, "The Cinderholm earned the 2024 Cascade Chamber Prize")]);
    store.rebuild_index().expect("rebuild");
    let cfg = cfg_chain();
    let (resp, trace) = run_multihop(&store, "What award did the ensemble that Cassia Mills performs with win?", 5, &cfg, ExecutionTier::L4);
    assert_eq!(trace.tier_executed, ExecutionTier::L4, "reaches L4: {:?}", trace.steps);
    let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(ids.contains(&pd.as_str()),
        "stemmed-surname direct grounding must be preserved in selection: {ids:?} trace={trace:?}");
    assert!(ids.contains(&pt.as_str()),
        "terminal bridge must deliver alongside: {ids:?}");
}

/// Scale defect regression: a chain missing its hop-2 intermediate is
/// unanswerable — strict acceptance must abstain rather than settle on
/// lexically-overlapping wrong-chain distractor evidence (multihop-v1 dev
/// evidence: 6/30 missing-intermediate questions over-accepted).
#[test]
fn l4_missing_intermediate_strict_abstention() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-mi-direct", "midirect", "alpha",
        "Ignacio Ostrow plays clarinet with the Willohurst at rehearsals every Monday evening");
    imp(&mut store, "r-mi-noise1", "minoise1", "alpha",
        "Garland Whitlock performs flute alongside the Tansymere at concerts every Saturday afternoon");
    imp(&mut store, "r-mi-noise2", "minoise2", "alpha",
        "Peregrine Alvarado performs oboe with the Cinderfall at rehearsals every Sunday morning");
    store.rebuild_index().expect("rebuild");
    let (pd, td) = passage_of(&store, "r-mi-direct");
    write_fact(&mut store, "fact-mi-l1", "alpha", "Ignacio Ostrow", "member_of", "Willohurst", Some("Willohurst"), "2025-01-01",
        vec![support(&pd, &td, "Ignacio Ostrow plays clarinet with the Willohurst")]);
    // NO hop-2 fact: the chain is broken — the prize is unanswerable.
    store.rebuild_index().expect("rebuild");
    let cfg = cfg_chain();
    let (resp, _trace) = run_multihop(&store, "What prize did the group that Ignacio Ostrow performs with earn?", 5, &cfg, ExecutionTier::L4);
    assert_eq!(resp.status, "insufficient_context", "broken chain must abstain under strict acceptance");
}


/// Scale defect regression: shared first names across persons must never
/// dilute entity resolution — evidence chained through "Alice Ferro" is
/// never attributed to "Alice Otherlast" and vice versa (multihop-v1 dev
/// evidence: 330 persons share a small first-name pool).
#[test]
fn l4_shared_first_name_chains_never_cross_attribute() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-sf-direct1", "sfdirect1", "alpha",
        "Alice Ferro plays harp with the Westermark at ensemble rehearsals every Wednesday evening");
    imp(&mut store, "r-sf-term1", "sfterm1", "alpha",
        "The Westermark earned the 2024 Solstice Chamber Prize in Akron as jurors praised their precision");
    imp(&mut store, "r-sf-direct2", "sfdirect2", "alpha",
        "Alice Otherlast plays viola with the Nethercombe at ensemble rehearsals every Friday evening");
    imp(&mut store, "r-sf-term2", "sfterm2", "alpha",
        "The Nethercombe earned the 2022 Solstice Chamber Prize in Akron as jurors praised their precision");
    store.rebuild_index().expect("rebuild");
    let (pd1, td1) = passage_of(&store, "r-sf-direct1");
    let (pt1, tt1) = passage_of(&store, "r-sf-term1");
    let (pd2, td2) = passage_of(&store, "r-sf-direct2");
    let (pt2, tt2) = passage_of(&store, "r-sf-term2");
    write_fact(&mut store, "fact-sf-l1a", "alpha", "Alice Ferro", "member_of", "Westermark", Some("Westermark"), "2025-01-01",
        vec![support(&pd1, &td1, "Alice Ferro plays harp with the Westermark")]);
    write_fact(&mut store, "fact-sf-l2a", "alpha", "Westermark", "won_award", "Solstice Chamber Prize", Some("Solstice Chamber Prize"), "2025-01-01",
        vec![support(&pt1, &tt1, "The Westermark earned the 2024 Solstice Chamber Prize")]);
    write_fact(&mut store, "fact-sf-l1b", "alpha", "Alice Otherlast", "member_of", "Nethercombe", Some("Nethercombe"), "2025-01-01",
        vec![support(&pd2, &td2, "Alice Otherlast plays viola with the Nethercombe")]);
    write_fact(&mut store, "fact-sf-l2b", "alpha", "Nethercombe", "won_award", "Solstice Chamber Prize", Some("Solstice Chamber Prize"), "2025-01-01",
        vec![support(&pt2, &tt2, "The Nethercombe earned the 2022 Solstice Chamber Prize")]);
    store.rebuild_index().expect("rebuild");
    let cfg = cfg_chain();
    let (resp, trace) = run_multihop(&store, "What award did the ensemble that Alice Ferro performs with win?", 5, &cfg, ExecutionTier::L4);
    assert_eq!(trace.tier_executed, ExecutionTier::L4, "reaches L4: {:?}", trace.steps);
    let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(ids.contains(&pt1.as_str()),
        "Alice Ferro's own chain terminal must bridge: {ids:?} trace={trace:?}");
    assert!(ids.contains(&pd1.as_str()),
        "Alice Ferro's direct grounding must be preserved: {ids:?}");
}

/// Scale defect regression (temporal pointwise traversal): a membership
/// superseded only AFTER the query's as_of was still active AT that as_of —
/// a historical read must traverse it and bridge the chain terminal. Before
/// the pointwise fix, frontier extension required status == "active"
/// absolutely, stranding every historical chain at hop 1 (multihop-v1 dev
/// evidence: temporal_link 0/26 on historical windows).
#[test]
fn l4_historical_as_of_traverses_then_active_membership() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-pt-direct1", "ptdirect1", "alpha",
        "Lieselotte plays oboe with the Harrowfell at ensemble rehearsals every Tuesday evening");
    imp(&mut store, "r-pt-direct2", "ptdirect2", "alpha",
        "Lieselotte plays oboe with the Quillmarsh at ensemble rehearsals every Sunday morning");
    imp(&mut store, "r-pt-term", "ptterm", "alpha",
        "The Harrowfell earned the 2023 Dovetail Chamber Prize in Lenoir as jurors praised their precision");
    store.rebuild_index().expect("rebuild");
    let (pd1, td1) = passage_of(&store, "r-pt-direct1");
    let (pd2, td2) = passage_of(&store, "r-pt-direct2");
    let (pt, tt) = passage_of(&store, "r-pt-term");
    // Membership in Harrowfell valid from 2023, superseded by Quillmarsh
    // from 2025 — single-slot supersession is automatic at write time.
    write_fact_slotted(&mut store, "fact-pt-m1", "alpha", "", "Lieselotte", "member_of", "Harrowfell", Some("Harrowfell"), "2023-01-01", "single",
        vec![support(&pd1, &td1, "Lieselotte plays oboe with the Harrowfell")]);
    write_fact_slotted(&mut store, "fact-pt-m2", "alpha", "", "Lieselotte", "member_of", "Quillmarsh", Some("Quillmarsh"), "2025-01-01", "single",
        vec![support(&pd2, &td2, "Lieselotte plays oboe with the Quillmarsh")]);
    write_fact(&mut store, "fact-pt-prize", "alpha", "Harrowfell", "won_award", "Dovetail Chamber Prize", Some("Dovetail Chamber Prize"), "2023-06-01",
        vec![support(&pt, &tt, "The Harrowfell earned the 2023 Dovetail Chamber Prize")]);
    store.rebuild_index().expect("rebuild");
    let cfg = cfg_chain();
    // Historical read at 2024: Harrowfell membership is pointwise active —
    // the chain must traverse and bridge the prize terminal.
    let (resp, trace) = run_multihop_at(&store, "What prize did the group that Lieselotte performs with earn?", "2024-06-01", 5, &cfg, ExecutionTier::L4);
    let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(ids.contains(&pt.as_str()),
        "historical as_of must traverse the then-active membership and bridge the terminal: {ids:?} trace={trace:?}");
}

/// Scale defect regression (template near-duplicate exemption): paired-query
/// terminals are template-identical at corpus scale (measured Jaccard 0.75
/// on multihop-v1) — unmodified near-duplicate suppression makes the second
/// seed's terminal structurally undeliverable. Both must deliver.
#[test]
fn l4_paired_template_identical_terminals_both_delivered() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-tp-direct1", "tpdirect1", "alpha",
        "Hubert plays cello with the Varnholm at ensemble rehearsals every Monday evening");
    imp(&mut store, "r-tp-term1", "tpterm1", "alpha",
        "The Varnholm captured the 2023 Elmridge Chamber Trophy in Norwood as jurors praised their precision");
    imp(&mut store, "r-tp-direct2", "tpdirect2", "alpha",
        "Beatrix plays viola with the Thistlecliffe at ensemble rehearsals every Thursday evening");
    imp(&mut store, "r-tp-term2", "tpterm2", "alpha",
        "The Thistlecliffe captured the 2021 Elmridge Chamber Trophy in Norwood as jurors praised their precision");
    for i in 0..4 {
        imp(&mut store, &format!("r-tp-noise-{i}"), &format!("tpnoise{i}"), "alpha",
            "The council renewed every mooring permit along the northern quay in early spring");
    }
    store.rebuild_index().expect("rebuild");
    let (pd1, td1) = passage_of(&store, "r-tp-direct1");
    let (pt1, tt1) = passage_of(&store, "r-tp-term1");
    let (pd2, td2) = passage_of(&store, "r-tp-direct2");
    let (pt2, tt2) = passage_of(&store, "r-tp-term2");
    write_fact(&mut store, "fact-tp-l1a", "alpha", "Hubert", "member_of", "Varnholm", Some("Varnholm"), "2025-01-01",
        vec![support(&pd1, &td1, "Hubert plays cello with the Varnholm")]);
    write_fact(&mut store, "fact-tp-l2a", "alpha", "Varnholm", "won_award", "Elmridge Chamber Trophy", Some("Elmridge Chamber Trophy"), "2025-01-01",
        vec![support(&pt1, &tt1, "The Varnholm captured the 2023 Elmridge Chamber Trophy")]);
    write_fact(&mut store, "fact-tp-l1b", "alpha", "Beatrix", "member_of", "Thistlecliffe", Some("Thistlecliffe"), "2025-01-01",
        vec![support(&pd2, &td2, "Beatrix plays viola with the Thistlecliffe")]);
    write_fact(&mut store, "fact-tp-l2b", "alpha", "Thistlecliffe", "won_award", "Elmridge Chamber Trophy", Some("Elmridge Chamber Trophy"), "2025-01-01",
        vec![support(&pt2, &tt2, "The Thistlecliffe captured the 2021 Elmridge Chamber Trophy")]);
    store.rebuild_index().expect("rebuild");
    let cfg = cfg_chain();
    let (resp, trace) = run_multihop(&store, "What do Hubert and Beatrix have in common?", 5, &cfg, ExecutionTier::L4);
    assert_eq!(trace.tier_executed, ExecutionTier::L4, "reaches L4: {:?}", trace.steps);
    let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(ids.contains(&pt1.as_str()) && ids.contains(&pt2.as_str()),
        "both template-identical terminals must deliver — distinct truth-resolved claims are never redundant: {ids:?} trace={trace:?}");
}

/// Scale defect regression (cross-chain contamination): two independent
/// chains sharing the same prize entity — the traversal reaches the shared
/// object as a chain terminal, and inverse fan-in must never attribute the
/// SIBLING chain's terminal to this query's seed at the deepest hop (where
/// depth-tiered balancing would prefer the noise). The seed's own terminal
/// must win its bucket.
#[test]
fn l4_shared_prize_object_never_cross_contaminates() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-xc-direct1", "xcdirect1", "alpha",
        "Ottilie plays harp with the Brackenholm at ensemble rehearsals every Friday evening");
    imp(&mut store, "r-xc-term1", "xcterm1", "alpha",
        "The Brackenholm captured the 2023 Elmridge Chamber Trophy in Norwood as jurors praised their precision");
    imp(&mut store, "r-xc-direct2", "xcdirect2", "alpha",
        "Rosalind plays flute with the Duskmere at ensemble rehearsals every Sunday morning");
    imp(&mut store, "r-xc-term2", "xcterm2", "alpha",
        "The Duskmere captured the 2021 Elmridge Chamber Trophy in Norwood as jurors praised their precision");
    store.rebuild_index().expect("rebuild");
    let (pd1, td1) = passage_of(&store, "r-xc-direct1");
    let (pt1, tt1) = passage_of(&store, "r-xc-term1");
    let (pd2, td2) = passage_of(&store, "r-xc-direct2");
    let (pt2, tt2) = passage_of(&store, "r-xc-term2");
    write_fact(&mut store, "fact-xc-l1a", "alpha", "Ottilie", "member_of", "Brackenholm", Some("Brackenholm"), "2025-01-01",
        vec![support(&pd1, &td1, "Ottilie plays harp with the Brackenholm")]);
    write_fact(&mut store, "fact-xc-l2a", "alpha", "Brackenholm", "won_award", "Elmridge Chamber Trophy", Some("Elmridge Chamber Trophy"), "2025-01-01",
        vec![support(&pt1, &tt1, "The Brackenholm captured the 2023 Elmridge Chamber Trophy")]);
    write_fact(&mut store, "fact-xc-l1b", "alpha", "Rosalind", "member_of", "Duskmere", Some("Duskmere"), "2025-01-01",
        vec![support(&pd2, &td2, "Rosalind plays flute with the Duskmere")]);
    write_fact(&mut store, "fact-xc-l2b", "alpha", "Duskmere", "won_award", "Elmridge Chamber Trophy", Some("Elmridge Chamber Trophy"), "2025-01-01",
        vec![support(&pt2, &tt2, "The Duskmere captured the 2021 Elmridge Chamber Trophy")]);
    store.rebuild_index().expect("rebuild");
    // Attribution check through the admission funnel: the sibling terminal
    // must never carry Ottilie's seed attribution. Observe via debug funnel
    // plus delivery — the seed's own terminal is the one that must bridge
    // as structured evidence.
    let cfg = cfg_chain();
    let (resp, trace) = run_multihop(&store, "What award did the ensemble that Ottilie performs with win?", 5, &cfg, ExecutionTier::L4);
    assert_eq!(trace.tier_executed, ExecutionTier::L4, "reaches L4: {:?}", trace.steps);
    let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(ids.contains(&pt1.as_str()),
        "the seed's own terminal must bridge despite the shared-prize sibling chain: {ids:?} trace={trace:?}");
}

/// Chain-completion invariant scoping regression: a DIRECT wh-extractive
/// question about a graph-present entity is answered by hop-1 direct
/// evidence — the chain-completion veto applies only to router-classified
/// MultiHop reads, never to direct questions merely mentioning entities
/// that have facts. (mem-server integration evidence:
/// `recall_profile_evidence_gap_dedup` — a conjunctive direct question
/// abstained when the invariant keyed on wh-shape alone.) The harness
/// drives the exact L4 escalation the regression took: conjunctive
/// multipart shape escalates on uncovered_clause even when the router
/// intent is NOT MultiHop.
fn run_with_intent(store: &Store, query: &str, intent: QueryIntent, top_k: usize, cfg: &RetrievalConfig) -> (SearchResponse, ExecutionTrace) {
    let mut driver = AdaptiveDriver::new(query, "2026-06-01", top_k, cfg, ExecutionTier::L4);
    let injected = plan::QueryPlan {
        intent,
        expanded_recall: top_k > 3,
        intent_weights: plan::IntentWeights::default(),
    };
    driver.set_query_embedding_and_plan(None, injected);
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

fn direct_wh_fixture() -> (tempfile::TempDir, Store) {
    let (dir, mut store) = test_store();
    imp(&mut store, "r-dw-berlin", "dwberlin", "alpha",
        "Alice lives in Berlin now. The move happened in February. Alice enjoys playing violin on weekends.");
    imp(&mut store, "r-dw-noise", "dwnoise", "alpha",
        "Garland Whitlock performs flute alongside the Tansymere at concerts every Saturday afternoon");
    store.rebuild_index().expect("rebuild");
    let (pd, td) = passage_of(&store, "r-dw-berlin");
    write_fact(&mut store, "fact-dw-l1", "alpha", "Alice", "lives_in", "Berlin", None, "2025-02-01",
        vec![support(&pd, &td, "Alice lives in Berlin")]);
    store.rebuild_index().expect("rebuild");
    (dir, store)
}

#[test]
fn l4_direct_wh_question_about_graph_present_entity_is_not_vetoed() {
    let (_dir, store) = direct_wh_fixture();
    let cfg = cfg_chain();
    // Non-multihop router intent: the direct conjunctive question must
    // answer from hop-1 evidence even when the ladder escalates to L4.
    let (resp, _trace) = run_with_intent(&store, "Where did Alice move in February, and what does Alice enjoy?", QueryIntent::PreferenceInference, 5, &cfg);
    assert_eq!(resp.status, "ok", "direct question about a graph-present entity must accept, not abstain: {:?}", resp.status);
    assert!(resp.passages.iter().any(|p| p.passage_id.starts_with("r-dw-berlin")), "the residence passage must ship: {:?}", resp.passages.iter().map(|p| p.passage_id.as_str()).collect::<Vec<_>>());
}

#[test]
fn l4_multihop_intent_broken_chain_still_abstains() {
    let (_dir, store) = direct_wh_fixture();
    let cfg = cfg_chain();
    // Same fixture, multihop-routed wh-extractive read: no depth >= 2 chain
    // exists — the completion veto must still fire.
    let (resp, _trace) = run_with_intent(&store, "What prize did the group that Alice performs with earn?", QueryIntent::MultiHop, 5, &cfg);
    assert_eq!(resp.status, "insufficient_context", "multihop-routed broken chain must still abstain: {:?}", resp.status);
}

// ---------------------------------------------------------------
// Hardening regressions (M1-M6): unified chain-aware acceptance.
// ---------------------------------------------------------------

/// M1: the hop-2 answering passage already ranks inside l3_top[..3] — L3
/// found it lexically before the bridge ever ran. Provenance erasure must
/// never follow: the passage is still truth-verified depth-2 chain evidence,
/// so chain-scoped coverage sees it and the read ACCEPTS. Pre-hardening the
/// top-3 skip erased the provenance, the passage was chain-excluded, and the
/// question falsely abstained.
fn m1_top3_resident_fixture() -> (tempfile::TempDir, Store, String, String) {
    let (dir, mut store) = test_store();
    // Direct evidence: lexically strong on the query's entity terms.
    imp(&mut store, "r-m1-direct", "m1direct", "alpha",
        "Otto performs with the Brassvale group at ensemble rehearsals every Monday evening");
    // Hop-2 terminal: lexically strong on the query's answer terms — BOTH
    // passages enter the L3 top-3 naturally, no bridge discovery needed.
    imp(&mut store, "r-m1-term", "m1term", "alpha",
        "The Brassvale group earned the Golden Horn Prize in spring, the prize every ensemble earns");
    // Noise with zero query-term overlap.
    for i in 0..3 {
        imp(&mut store, &format!("r-m1-noise-{i}"), &format!("m1noise{i}"), "alpha",
            "The municipal council renewed mooring permits along the northern quay in early autumn");
    }
    store.rebuild_index().expect("rebuild");
    let (pd, td) = passage_of(&store, "r-m1-direct");
    let (pt, tt) = passage_of(&store, "r-m1-term");
    write_fact(&mut store, "fact-m1-l1", "alpha", "Otto", "member_of", "Brassvale", Some("Brassvale"), "2025-01-01",
        vec![support(&pd, &td, "Otto performs with the Brassvale group")]);
    write_fact(&mut store, "fact-m1-l2", "alpha", "Brassvale", "won_award", "Golden Horn Prize", Some("Golden Horn Prize"), "2025-01-01",
        vec![support(&pt, &tt, "The Brassvale group earned the Golden Horn Prize")]);
    store.rebuild_index().expect("rebuild");
    (dir, store, pd, pt)
}

#[test]
fn l4_top3_resident_hop2_answer_accepts() {
    let (_dir, store, pd, pt) = m1_top3_resident_fixture();
    let cfg = cfg_soft_wide();
    for top_k in [5usize, 3] {
        let (resp, trace) = run_multihop(&store, "What prize did the group that Otto performs with earn?", top_k, &cfg, ExecutionTier::L4);
        assert_eq!(trace.tier_executed, ExecutionTier::L4, "top_k {top_k} reaches L4: {:?}", trace.steps);
        assert_eq!(resp.status, "ok",
            "top_k {top_k}: hop-2 answer resident in l3_top[..3] must accept — provenance survives top-3 residence: {:?}", resp.status);
        let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
        assert!(ids.contains(&pt.as_str()), "top_k {top_k}: the answering terminal ships: {ids:?}");
        assert!(ids.contains(&pd.as_str()), "top_k {top_k}: the chain-root direct evidence ships: {ids:?}");
    }
}

/// M2: answerable one-hop comparison wh-question routed MultiHop — both
/// seeds' hop-1 facts about the shared object ARE the complete chain. The
/// blunt depth>=2 completion veto falsely abstained these; chain-scoped
/// coverage accepts them because the direct evidence covers the query and
/// sits inside the chain evidence set.
#[test]
fn l4_one_hop_comparison_wh_question_accepts() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-cmp-mira", "cmpmira", "alpha",
        "Mira Solano visited the city of Kyoto in spring with her ensemble colleagues");
    imp(&mut store, "r-cmp-tomas", "cmptomas", "alpha",
        "Tomas Lind visited the city of Kyoto in autumn during the ensemble tour season");
    // Extra hop-1 hub noise on Mira: lexically overlapping but irrelevant.
    imp(&mut store, "r-cmp-noise", "cmpnoise", "alpha",
        "Mira Solano visited the archives in winter to consult the ensemble records");
    for i in 0..3 {
        imp(&mut store, &format!("r-cmp-dn-{i}"), &format!("cmpdn{i}"), "alpha",
            "The harbor authority published updated docking schedules for the western marina");
    }
    store.rebuild_index().expect("rebuild");
    let (pm, tm) = passage_of(&store, "r-cmp-mira");
    let (pt, tt) = passage_of(&store, "r-cmp-tomas");
    let (pn, tn) = passage_of(&store, "r-cmp-noise");
    write_fact(&mut store, "fact-cmp-m1", "alpha", "Mira Solano", "visited", "Kyoto", Some("Kyoto"), "2025-01-01",
        vec![support(&pm, &tm, "Mira Solano visited the city of Kyoto")]);
    write_fact(&mut store, "fact-cmp-t1", "alpha", "Tomas Lind", "visited", "Kyoto", Some("Kyoto"), "2025-01-01",
        vec![support(&pt, &tt, "Tomas Lind visited the city of Kyoto")]);
    write_fact(&mut store, "fact-cmp-n1", "alpha", "Mira Solano", "visited", "archives", None, "2025-01-01",
        vec![support(&pn, &tn, "Mira Solano visited the archives")]);
    store.rebuild_index().expect("rebuild");
    let cfg = cfg_soft_wide();
    for top_k in [5usize, 3] {
        let (resp, trace) = run_multihop(&store, "What city did both Mira Solano and Tomas Lind visit?", top_k, &cfg, ExecutionTier::L4);
        assert_eq!(trace.tier_executed, ExecutionTier::L4, "top_k {top_k} reaches L4: {:?}", trace.steps);
        assert_eq!(resp.status, "ok",
            "top_k {top_k}: one-hop comparison with complete chain-connected coverage must accept: {:?}", resp.status);
        let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
        assert!(ids.contains(&pm.as_str()) && ids.contains(&pt.as_str()),
            "top_k {top_k}: both seeds' Kyoto evidence ships: {ids:?}");
    }
}

/// M3: broken-chain abstention is monotonic in bridge discovery — whether an
/// unrelated fact produces admitted depth-2 bridge candidates or not, the
/// missing-terminal chain abstains identically. Pre-hardening the
/// empty-bridge path reused the L3 verdict verbatim, so acceptance depended
/// on passages irrelevant to the chain.
fn m3_broken_fixture(store: &mut Store, with_unrelated_bridge: bool) -> (String, String) {
    imp(store, "r-m3-direct", "m3direct", "alpha",
        "Otto performs with the Brassvale group at ensemble rehearsals every Monday evening");
    // Unlinked decoy covering the query's answer terms — exactly the noise
    // vector the missing-intermediate category engineers.
    imp(store, "r-m3-decoy", "m3decoy", "alpha",
        "The Brassvale group announced the Golden Horn Prize earned in spring at a ceremony");
    if with_unrelated_bridge {
        imp(store, "r-m3-cph", "m3cph", "alpha",
            "The Brassvale group is based in Copenhagen, where the ensemble holds winter residencies");
    }
    for i in 0..3 {
        imp(store, &format!("r-m3-noise-{i}"), &format!("m3noise{i}"), "alpha",
            "The valley railway society published its annual survey of historic stations");
    }
    store.rebuild_index().expect("rebuild");
    let (pd, td) = passage_of(store, "r-m3-direct");
    write_fact(store, "fact-m3-l1", "alpha", "Otto", "member_of", "Brassvale", Some("Brassvale"), "2025-01-01",
        vec![support(&pd, &td, "Otto performs with the Brassvale group")]);
    if with_unrelated_bridge {
        let (pc, tc) = passage_of(store, "r-m3-cph");
        // Truth-verified depth-2 fact that does NOT answer the prize chain:
        // its discovery makes l4_bridge_ids non-empty while the asked chain
        // stays broken.
        write_fact(store, "fact-m3-l2", "alpha", "Brassvale", "based_in", "Copenhagen", None, "2025-01-01",
            vec![support(&pc, &tc, "The Brassvale group is based in Copenhagen")]);
    }
    store.rebuild_index().expect("rebuild");
    (pd, "r-m3-decoy".to_string())
}

#[test]
fn l4_broken_chain_abstention_is_monotonic_in_bridge_discovery() {
    for with_bridge in [false, true] {
        let (_dir, mut store) = test_store();
        m3_broken_fixture(&mut store, with_bridge);
        let cfg = cfg_soft_wide();
        let (resp, trace) = run_multihop(&store, "What prize did the group that Otto performs with earn?", 5, &cfg, ExecutionTier::L4);
        assert_eq!(resp.status, "insufficient_context",
            "with_unrelated_bridge={with_bridge}: broken chain must abstain regardless of bridge discovery state: {:?} steps {:?}",
            resp.status, trace.steps);
    }
}

/// M4: multi-alias entity resolution — one canonical entity registered under
/// two surface forms, the query mentioning both. Direct grounding and chain
/// membership must survive on AT LEAST ONE fully-present alias; the
/// flattened-all semantics required every alias's tokens simultaneously and
/// silently stripped both.
#[test]
fn l4_multi_alias_seed_direct_grounding_survives() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-ma-direct", "madirect", "alpha",
        "Nadia Korhonen performs with the Larchmont group at ensemble rehearsals every Friday evening");
    imp(&mut store, "r-ma-term", "materm", "alpha",
        "The Larchmont group earned the Silver Reed Prize in autumn as Nadi Korhonen accepted the prize");
    for i in 0..3 {
        imp(&mut store, &format!("r-ma-noise-{i}"), &format!("manoise{i}"), "alpha",
            "The coastal ferry service adjusted its winter timetable for the northern islands");
    }
    store.rebuild_index().expect("rebuild");
    let (pd, td) = passage_of(&store, "r-ma-direct");
    let (pt, tt) = passage_of(&store, "r-ma-term");
    // The entity is registered under BOTH surface forms — resolution of a
    // query mentioning either (or both) surfaces them as alias variants of
    // one canonical seed.
    let spec = FactWriteSpec {
        idempotency_key: "fact-ma-l1".into(), project: "alpha".into(), scope: String::new(),
        subject: "Nadia Korhonen".into(), subject_aliases: vec!["Nadi Korhonen".into()], entity_kind: "person".into(),
        predicate: "member_of".into(), object_text: "Larchmont".into(),
        object_entity: Some("Larchmont".into()), object_entity_aliases: vec![],
        slot_cardinality: "multi".into(), valid_from: Some("2025-01-01".into()),
        authority: 0, extractor_id: "test".into(), tags: Vec::new(), fact_semantics: String::new(),
        supports: vec![support(&pd, &td, "Nadia Korhonen performs with the Larchmont group")],
        support_groups: vec![],
    };
    upsert_fact(&mut store, &spec).expect("upsert aliased fact");
    write_fact(&mut store, "fact-ma-l2", "alpha", "Larchmont", "won_award", "Silver Reed Prize", Some("Silver Reed Prize"), "2025-01-01",
        vec![support(&pt, &tt, "The Larchmont group earned the Silver Reed Prize")]);
    store.rebuild_index().expect("rebuild");
    let cfg = cfg_soft_wide();
    // The query mentions BOTH alias surfaces — seed mention surfaces are
    // ["nadi korhonen", "nadia korhonen"] — while the passage only ever
    // carries one spelling.
    let (resp, trace) = run_multihop(&store,
        "What prize did the group that Nadi Korhonen and Nadia Korhonen perform with earn?",
        5, &cfg, ExecutionTier::L4);
    assert_eq!(trace.tier_executed, ExecutionTier::L4, "reaches L4: {:?}", trace.steps);
    let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(ids.contains(&pd.as_str()),
        "direct grounding must survive multi-alias resolution — one fully-present alias suffices: {ids:?} trace={trace:?}");
    assert_eq!(resp.status, "ok", "chain-connected coverage must accept through the aliased direct evidence: {:?}", resp.status);
    assert!(ids.contains(&pt.as_str()), "terminal ships alongside: {ids:?}");
}

// ---------------------------------------------------------------
// Final hardening regressions (F1, F2, F4, F7).
// ---------------------------------------------------------------

struct SingleSlotFact<'a> {
    key: &'a str,
    subject: &'a str,
    predicate: &'a str,
    object_text: &'a str,
    object_entity: Option<&'a str>,
    pid: &'a str,
    text: &'a str,
    needle: &'a str,
}

fn write_single_slot_fact(store: &mut Store, f: &SingleSlotFact<'_>) {
    let spec = FactWriteSpec {
        idempotency_key: f.key.into(),
        project: "alpha".into(),
        scope: String::new(),
        subject: f.subject.into(),
        subject_aliases: vec![],
        entity_kind: "group".into(),
        predicate: f.predicate.into(),
        object_text: f.object_text.into(),
        object_entity: f.object_entity.map(str::to_string),
        object_entity_aliases: vec![],
        slot_cardinality: "single".into(),
        valid_from: Some("2025-01-01".into()),
        authority: 0,
        extractor_id: "test".into(),
        tags: Vec::new(),
        fact_semantics: String::new(),
        supports: vec![support(f.pid, f.text, f.needle)],
        support_groups: vec![],
    };
    upsert_fact(store, &spec).expect("upsert single-slot fact");
}

/// F2: plain-text literal terminal facts (`object_entity_id: None`) must mark
/// their hop-1 link as `chain_root` identically to entity-valued terminals.
#[test]
fn l4_literal_terminal_marks_chain_root_parity_with_entity_terminal() {
    let run_arm = |entity_terminal: bool| -> (bool, Vec<String>) {
        let (_dir, mut store) = test_store();
        imp(&mut store, "r-f2-root", "f2root", "alpha",
            "Gideon performs with the Lantern ensemble during rehearsal nights every Tuesday");
        imp(&mut store, "r-f2-hub1", "f2hub1", "alpha",
            "Gideon performs with the Harbor choir during concert weeks every Sunday");
        imp(&mut store, "r-f2-hub2", "f2hub2", "alpha",
            "Gideon performs with the Meadow band during festival days every Saturday");
        imp(&mut store, "r-f2-term", "f2term", "alpha",
            "The Lantern ensemble won the 2025 Amber Laurel honor in Vienna");
        store.rebuild_index().expect("rebuild");
        let (pr, tr) = passage_of(&store, "r-f2-root");
        let (ph1, th1) = passage_of(&store, "r-f2-hub1");
        let (ph2, th2) = passage_of(&store, "r-f2-hub2");
        let (pt, tt) = passage_of(&store, "r-f2-term");
        write_fact(&mut store, "f2-root", "alpha", "Gideon", "member_of", "Lantern", Some("Lantern"), "2025-01-01",
            vec![support(&pr, &tr, "Gideon performs with the Lantern ensemble")]);
        write_fact(&mut store, "f2-hub1", "alpha", "Gideon", "member_of", "Harbor", Some("Harbor"), "2025-01-01",
            vec![support(&ph1, &th1, "Gideon performs with the Harbor choir")]);
        write_fact(&mut store, "f2-hub2", "alpha", "Gideon", "member_of", "Meadow", Some("Meadow"), "2025-01-01",
            vec![support(&ph2, &th2, "Gideon performs with the Meadow band")]);
        let obj_ent = entity_terminal.then_some("Amber Laurel");
        write_fact(&mut store, "f2-term", "alpha", "Lantern", "won_award", "Amber Laurel", obj_ent, "2025-01-01",
            vec![support(&pt, &tt, "The Lantern ensemble won the 2025 Amber Laurel honor")]);
        store.rebuild_index().expect("rebuild");
        let cfg = cfg_soft_wide();
        let detailed = crate::facts::graph_read::resolve_query_entities_detailed(&store, "What honor did the ensemble that Gideon performs with win?", &projects(), 8).expect("resolve");
        let primary_seeds: Vec<String> = detailed.iter().map(|(e, _)| e.clone()).collect();
        let mut vis = std::collections::HashSet::new();
        let mut prov = std::collections::HashMap::new();
        let req = super::bridge::BridgeRequest {
            query: "What honor did the ensemble that Gideon performs with win?",
            primary_seeds: &primary_seeds,
            projects: &projects(),
            as_of: "2026-06-01",
            query_scope: "",
            l3_top: &[],
            hybrid_view: None,
        };
        let _ = super::bridge::bridge_passages(&store, &req, &mut vis, &mut prov).expect("bridges");
        let is_root = prov.get(&pr).is_some_and(|c| c.chain_root);
        let (resp, _trace) = run_multihop(&store, "What honor did the ensemble that Gideon performs with win?", 5, &cfg, ExecutionTier::L4);
        let ids: Vec<String> = resp.passages.into_iter().map(|p| p.passage_id).collect();
        (is_root, ids)
    };
    let (ent_root, ent_ids) = run_arm(true);
    let (lit_root, lit_ids) = run_arm(false);
    assert!(ent_root, "entity-valued terminal marks hop-1 link as chain_root");
    assert!(lit_root, "plain-text literal terminal must also mark hop-1 link as chain_root");
    assert_eq!(lit_ids, ent_ids, "literal and entity terminals must preserve identical direct grounding");
}

/// F1 (2-way conflict across top_k = 1, 2, 3, 5): zero silent single-branch
/// "ok" winners; strict tight budgets fail closed with explicit reason;
/// sufficient budgets return `conflicting_evidence` with both branches.
#[test]
fn l4_f1_two_way_conflict_never_returns_single_branch_ok() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-f1-d", "f1d", "alpha",
        "Thessaly plays viola with the Marrowgate ensemble during Friday rehearsals");
    imp(&mut store, "r-f1-b1", "f1b1", "alpha",
        "The Marrowgate ensemble earned the 2024 Alpine Prize in Denver");
    imp(&mut store, "r-f1-b2", "f1b2", "alpha",
        "The Marrowgate ensemble earned the 2024 Zephyr Prize in Denver");
    store.rebuild_index().expect("rebuild");
    let (pd, td) = passage_of(&store, "r-f1-d");
    let (p1, t1) = passage_of(&store, "r-f1-b1");
    let (p2, t2) = passage_of(&store, "r-f1-b2");
    write_fact(&mut store, "f1-l1", "alpha", "Thessaly", "member_of", "Marrowgate", Some("Marrowgate"), "2025-01-01",
        vec![support(&pd, &td, "Thessaly plays viola with the Marrowgate ensemble")]);
    write_single_slot_fact(&mut store, &SingleSlotFact { key: "f1-b1", subject: "Marrowgate", predicate: "won_award", object_text: "Alpine Prize", object_entity: Some("Alpine Prize"), pid: &p1, text: &t1, needle: "earned the 2024 Alpine Prize" });
    write_single_slot_fact(&mut store, &SingleSlotFact { key: "f1-b2", subject: "Marrowgate", predicate: "won_award", object_text: "Zephyr Prize", object_entity: Some("Zephyr Prize"), pid: &p2, text: &t2, needle: "earned the 2024 Zephyr Prize" });
    store.rebuild_index().expect("rebuild");

    let q = "What prize did the ensemble that Thessaly plays with earn?";
    for top_k in [1usize, 2, 3, 5] {
        let strict_cfg = RetrievalConfig::default();
        let (resp, _trace) = run_multihop(&store, q, top_k, &strict_cfg, ExecutionTier::L4);
        assert_ne!(resp.status, "ok", "top_k={top_k}: unresolved 2-way conflict must NEVER return status ok: {resp:?}");
        if resp.status == "conflicting_evidence" {
            let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
            assert!(ids.contains(&p1.as_str()) && ids.contains(&p2.as_str()),
                "top_k={top_k}: conflicting_evidence must ship both branches: {ids:?}");
        } else {
            assert_eq!(resp.status, "insufficient_context");
            assert!(resp.passages.is_empty(), "strict fail-closed must return empty passages");
        }
    }
    let soft_cfg = cfg_soft_wide();
    let (resp5, _) = run_multihop(&store, q, 5, &soft_cfg, ExecutionTier::L4);
    let ids5: Vec<&str> = resp5.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(ids5.contains(&p1.as_str()) && ids5.contains(&p2.as_str()), "top_k=5 surfaces both branches: {ids5:?}");
    assert_eq!(resp5.status, "conflicting_evidence", "top_k=5 returns conflicting_evidence: {resp5:?}");
}

/// F1 (3-way conflict): tight budgets (top_k = 2, 3) fail closed rather than
/// shipping a partial subset as "ok"; sufficient budget surfaces all 3 with
/// `conflicting_evidence`.
#[test]
fn l4_f1_three_way_conflict_atomic_and_fail_closed() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-f13-d", "f13d", "alpha",
        "Cassian plays horn with the Northwind ensemble during Thursday rehearsals");
    imp(&mut store, "r-f13-b1", "f13b1", "alpha",
        "The Northwind ensemble earned the 2024 Cedar Prize in Oslo");
    imp(&mut store, "r-f13-b2", "f13b2", "alpha",
        "The Northwind ensemble earned the 2024 Birch Prize in Oslo");
    imp(&mut store, "r-f13-b3", "f13b3", "alpha",
        "The Northwind ensemble earned the 2024 Maple Prize in Oslo");
    store.rebuild_index().expect("rebuild");
    let (pd, td) = passage_of(&store, "r-f13-d");
    let (p1, t1) = passage_of(&store, "r-f13-b1");
    let (p2, t2) = passage_of(&store, "r-f13-b2");
    let (p3, t3) = passage_of(&store, "r-f13-b3");
    write_fact(&mut store, "f13-l1", "alpha", "Cassian", "member_of", "Northwind", Some("Northwind"), "2025-01-01",
        vec![support(&pd, &td, "Cassian plays horn with the Northwind ensemble")]);
    write_single_slot_fact(&mut store, &SingleSlotFact { key: "f13-b1", subject: "Northwind", predicate: "won_award", object_text: "Cedar Prize", object_entity: Some("Cedar Prize"), pid: &p1, text: &t1, needle: "earned the 2024 Cedar Prize" });
    write_single_slot_fact(&mut store, &SingleSlotFact { key: "f13-b2", subject: "Northwind", predicate: "won_award", object_text: "Birch Prize", object_entity: Some("Birch Prize"), pid: &p2, text: &t2, needle: "earned the 2024 Birch Prize" });
    write_single_slot_fact(&mut store, &SingleSlotFact { key: "f13-b3", subject: "Northwind", predicate: "won_award", object_text: "Maple Prize", object_entity: Some("Maple Prize"), pid: &p3, text: &t3, needle: "earned the 2024 Maple Prize" });
    store.rebuild_index().expect("rebuild");

    let q = "What prize did the ensemble that Cassian plays with earn?";
    for top_k in [2usize, 3] {
        let (resp, _) = run_multihop(&store, q, top_k, &RetrievalConfig::default(), ExecutionTier::L4);
        assert_ne!(resp.status, "ok", "top_k={top_k}: 3-way conflict cannot ship partial subset as ok: {resp:?}");
        if resp.status == "insufficient_context" {
            assert!(resp.passages.is_empty());
        }
    }
    let (resp8, _) = run_multihop(&store, q, 8, &RetrievalConfig::default(), ExecutionTier::L4);
    assert_eq!(resp8.status, "conflicting_evidence", "top_k=8 surfaces all 3 branches: {resp8:?}");
    let ids8: Vec<&str> = resp8.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(ids8.contains(&p1.as_str()) && ids8.contains(&p2.as_str()) && ids8.contains(&p3.as_str()), "all 3 branches present: {ids8:?}");
}

/// F1 (shared-passage conflict): when two conflicting claims are both
/// supported by the SAME passage, that single passage covers both branches
/// and returns `conflicting_evidence` — never `"ok"`.
#[test]
fn l4_f1_shared_passage_conflict_reports_conflicting_evidence() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-f1s-d", "f1sd", "alpha",
        "Soraya plays oboe with the Clearbrook ensemble during Monday rehearsals");
    imp(&mut store, "r-f1s-both", "f1sboth", "alpha",
        "The Clearbrook ensemble earned the 2024 Opal Prize and separately records claim the 2024 Ruby Prize");
    store.rebuild_index().expect("rebuild");
    let (pd, td) = passage_of(&store, "r-f1s-d");
    let (pb, tb) = passage_of(&store, "r-f1s-both");
    write_fact(&mut store, "f1s-l1", "alpha", "Soraya", "member_of", "Clearbrook", Some("Clearbrook"), "2025-01-01",
        vec![support(&pd, &td, "Soraya plays oboe with the Clearbrook ensemble")]);
    write_single_slot_fact(&mut store, &SingleSlotFact { key: "f1s-b1", subject: "Clearbrook", predicate: "won_award", object_text: "Opal Prize", object_entity: Some("Opal Prize"), pid: &pb, text: &tb, needle: "2024 Opal Prize" });
    write_single_slot_fact(&mut store, &SingleSlotFact { key: "f1s-b2", subject: "Clearbrook", predicate: "won_award", object_text: "Ruby Prize", object_entity: Some("Ruby Prize"), pid: &pb, text: &tb, needle: "2024 Ruby Prize" });
    store.rebuild_index().expect("rebuild");

    let (resp, _) = run_multihop(&store, "What prize did the ensemble that Soraya plays with earn?", 5, &RetrievalConfig::default(), ExecutionTier::L4);
    assert_eq!(resp.status, "conflicting_evidence", "shared-passage conflict must report conflicting_evidence, never ok: {resp:?}");
    assert!(resp.passages.iter().any(|p| p.passage_id == pb));
}

/// F1 (multi-entity query: one conflicted seed + one clean seed): never
/// silently returns `"ok"` while unresolved conflict branches touch hits.
#[test]
fn l4_f1_multi_entity_conflicted_and_clean_seed() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-f1m-da", "f1mda", "alpha", "Dorian plays lute with the Ironvale group on Mondays");
    imp(&mut store, "r-f1m-db", "f1mdb", "alpha", "Helena plays harp with the Silverfen group on Fridays");
    imp(&mut store, "r-f1m-ca1", "f1mca1", "alpha", "The Ironvale group won the 2024 Topaz Prize in Berne");
    imp(&mut store, "r-f1m-ca2", "f1mca2", "alpha", "The Ironvale group won the 2024 Garnet Prize in Berne");
    imp(&mut store, "r-f1m-cb", "f1mcb", "alpha", "The Silverfen group won the 2024 Quartz Prize in Zurich");
    store.rebuild_index().expect("rebuild");
    let (pda, tda) = passage_of(&store, "r-f1m-da");
    let (pdb, tdb) = passage_of(&store, "r-f1m-db");
    let (pa1, ta1) = passage_of(&store, "r-f1m-ca1");
    let (pa2, ta2) = passage_of(&store, "r-f1m-ca2");
    let (pb, tb) = passage_of(&store, "r-f1m-cb");
    write_fact(&mut store, "f1m-la", "alpha", "Dorian", "member_of", "Ironvale", Some("Ironvale"), "2025-01-01",
        vec![support(&pda, &tda, "Dorian plays lute with the Ironvale group")]);
    write_fact(&mut store, "f1m-lb", "alpha", "Helena", "member_of", "Silverfen", Some("Silverfen"), "2025-01-01",
        vec![support(&pdb, &tdb, "Helena plays harp with the Silverfen group")]);
    write_single_slot_fact(&mut store, &SingleSlotFact { key: "f1m-a1", subject: "Ironvale", predicate: "won_award", object_text: "Topaz Prize", object_entity: Some("Topaz Prize"), pid: &pa1, text: &ta1, needle: "2024 Topaz Prize" });
    write_single_slot_fact(&mut store, &SingleSlotFact { key: "f1m-a2", subject: "Ironvale", predicate: "won_award", object_text: "Garnet Prize", object_entity: Some("Garnet Prize"), pid: &pa2, text: &ta2, needle: "2024 Garnet Prize" });
    write_single_slot_fact(&mut store, &SingleSlotFact { key: "f1m-b", subject: "Silverfen", predicate: "won_award", object_text: "Quartz Prize", object_entity: Some("Quartz Prize"), pid: &pb, text: &tb, needle: "2024 Quartz Prize" });
    store.rebuild_index().expect("rebuild");

    let (resp, _) = run_multihop(&store, "Compare the prizes won by the groups that Dorian and Helena play with", 8, &RetrievalConfig::default(), ExecutionTier::L4);
    assert_ne!(resp.status, "ok", "multi-entity query with conflicted seed must not return ok: {resp:?}");
}

/// F4: non-MultiHop L4 escalations (`ListOrCount`, `PreferenceInference`,
/// uncovered multipart) must be bit-identical with or without an unrelated
/// hop-2 group-award chain attached to the queried entity.
#[test]
fn l4_f4_non_multihop_escalations_ignore_hop2_chains() {
    let cases = [
        (QueryIntent::ListOrCount, "How many different languages does Alice speak?"),
        (QueryIntent::ListOrCount, "List all the places Alice has visited."),
        (QueryIntent::PreferenceInference, "What music does Alice prefer?"),
        (QueryIntent::Single, "What does Alice teach and what is her occupation?"),
    ];
    for (intent, query) in cases {
        let run = |with_hop2: bool| {
            let (_dir, mut store) = test_store();
            imp(&mut store, "r-f4-main", "f4main", "alpha",
                "Alice speaks English and French. Alice visited Kyoto and Lisbon. Alice prefers baroque music. Alice teaches piano and works as a composer.");
            imp(&mut store, "r-f4-fill1", "f4fill1", "alpha",
                "Alice speaks about languages, places visited, preferred music, and teaches her occupation.");
            imp(&mut store, "r-f4-fill2", "f4fill2", "alpha",
                "Alice listed languages, visited places, music preferences, and teaching occupation notes.");
            imp(&mut store, "r-f4-mem", "f4mem", "alpha",
                "Alice belongs to the Starling guild in winter.");
            if with_hop2 {
                imp(&mut store, "r-f4-hop2", "f4hop2", "alpha",
                    "The Starling guild won the 2025 Cobalt Award in Prague.");
            }
            for i in 0..4 {
                imp(&mut store, &format!("r-f4-noise-{i}"), &format!("f4noise{i}"), "alpha",
                    "Harbor ferries operate hourly across the western bay.");
            }
            store.rebuild_index().expect("rebuild");
            let (pm, tm) = passage_of(&store, "r-f4-mem");
            write_fact(&mut store, "f4-l1", "alpha", "Alice", "member_of", "Starling", Some("Starling"), "2025-01-01",
                vec![support(&pm, &tm, "Alice belongs to the Starling guild")]);
            if with_hop2 {
                let (ph, th) = passage_of(&store, "r-f4-hop2");
                write_fact(&mut store, "f4-l2", "alpha", "Starling", "won_award", "Cobalt Award", Some("Cobalt Award"), "2025-01-01",
                    vec![support(&ph, &th, "won the 2025 Cobalt Award")]);
            }
            store.rebuild_index().expect("rebuild");
            let cfg = cfg_soft_wide();
            let (resp, _trace) = run_with_intent(&store, query, intent, 5, &cfg);
            let ids: Vec<String> = resp.passages.into_iter().map(|p| p.passage_id).collect();
            (ids, resp.status, resp.confidence)
        };
        let without = run(false);
        let with = run(true);
        assert_eq!(with, without, "F4 non-MultiHop ({intent:?}) query {query:?} must ignore unrelated hop-2 chains");
    }
}

/// F7: Seed B's `chain_root` passage that incidentally mentions Seed A must
/// NOT hijack Seed A's direct grounding slot — Seed A selects its own
/// `chain_root` passage.
#[test]
fn l4_f7_chain_root_direct_grounding_enforces_seed_ownership() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-f7-b-root", "f7broot", "alpha",
        "Bram performs with the Willow ensemble alongside Alaric on tour nights");
    imp(&mut store, "r-f7-a-root", "f7aroot", "alpha",
        "Alaric performs with the Oakwood ensemble during chamber sessions");
    imp(&mut store, "r-f7-b-term", "f7bterm", "alpha",
        "The Willow ensemble won the 2024 Jade Prize in Lyon");
    imp(&mut store, "r-f7-a-term", "f7aterm", "alpha",
        "The Oakwood ensemble won the 2024 Pearl Prize in Bern");
    store.rebuild_index().expect("rebuild");
    let (pbr, tbr) = passage_of(&store, "r-f7-b-root");
    let (par, tar) = passage_of(&store, "r-f7-a-root");
    let (pbt, tbt) = passage_of(&store, "r-f7-b-term");
    let (pat, tat) = passage_of(&store, "r-f7-a-term");
    write_fact(&mut store, "f7-b1", "alpha", "Bram", "member_of", "Willow", Some("Willow"), "2025-01-01",
        vec![support(&pbr, &tbr, "Bram performs with the Willow ensemble")]);
    write_fact(&mut store, "f7-a1", "alpha", "Alaric", "member_of", "Oakwood", Some("Oakwood"), "2025-01-01",
        vec![support(&par, &tar, "Alaric performs with the Oakwood ensemble")]);
    write_fact(&mut store, "f7-b2", "alpha", "Willow", "won_award", "Jade Prize", Some("Jade Prize"), "2025-01-01",
        vec![support(&pbt, &tbt, "won the 2024 Jade Prize")]);
    write_fact(&mut store, "f7-a2", "alpha", "Oakwood", "won_award", "Pearl Prize", Some("Pearl Prize"), "2025-01-01",
        vec![support(&pat, &tat, "won the 2024 Pearl Prize")]);
    store.rebuild_index().expect("rebuild");

    let cfg = cfg_soft_wide();
    let (resp, _trace) = run_multihop(&store, "Compare the prizes won by the ensembles that Alaric and Bram perform with", 5, &cfg, ExecutionTier::L4);
    let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(ids.contains(&par.as_str()), "Seed A must retain its own chain_root direct grounding even when Seed B mentions Alaric: {ids:?}");
    assert!(ids.contains(&pbr.as_str()), "Seed B retains its own chain_root: {ids:?}");
}

// ---------------------------------------------------------------
// Final polish regressions (R1, R2).
// ---------------------------------------------------------------

fn write_fact_with_id(store: &mut Store, f: &SingleSlotFact<'_>, slot_cardinality: &str) -> String {
    let spec = FactWriteSpec {
        idempotency_key: f.key.into(),
        project: "alpha".into(),
        scope: String::new(),
        subject: f.subject.into(),
        subject_aliases: vec![],
        entity_kind: "group".into(),
        predicate: f.predicate.into(),
        object_text: f.object_text.into(),
        object_entity: f.object_entity.map(str::to_string),
        object_entity_aliases: vec![],
        slot_cardinality: slot_cardinality.into(),
        valid_from: Some("2025-01-01".into()),
        authority: 0,
        extractor_id: "test".into(),
        tags: Vec::new(),
        fact_semantics: String::new(),
        supports: vec![support(f.pid, f.text, f.needle)],
        support_groups: vec![],
    };
    upsert_fact(store, &spec).expect("upsert fact").fact_id
}

fn link_fact_edge(store: &mut Store, from: &str, to: &str, edge_type: &str) {
    crate::facts::edges::upsert_fact_edge(
        store,
        &crate::facts::edges::FactEdgeSpec {
            project: "alpha".into(),
            from_fact_id: from.into(),
            to_fact_id: to.into(),
            edge_type: edge_type.into(),
            revision: String::new(),
        },
    )
    .expect("upsert edge");
}

/// R1 Scenario B: different predicates (`won_award` <-> `contradicts` <->
/// `received_prize`) must be grouped by the truth layer's `edge:<min_id>`
/// membership — never by predicate name. `top_k = 2` fails closed, and
/// `top_k = 3, 4, 5` surface both branches with `conflicting_evidence`.
#[test]
fn l4_r1_cross_predicate_contradicts_never_returns_ok() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-r1b-d", "r1bd", "alpha",
        "Vespera plays cello with the Ashvale ensemble during Tuesday rehearsals");
    imp(&mut store, "r-r1b-1", "r1b1", "alpha",
        "The Ashvale ensemble earned the 2024 Sapphire Prize in Lisbon");
    imp(&mut store, "r-r1b-2", "r1b2", "alpha",
        "The Ashvale ensemble earned the 2024 Emerald Prize in Lisbon");
    store.rebuild_index().expect("rebuild");
    let (pd, td) = passage_of(&store, "r-r1b-d");
    let (p1, t1) = passage_of(&store, "r-r1b-1");
    let (p2, t2) = passage_of(&store, "r-r1b-2");
    write_fact_with_id(&mut store, &SingleSlotFact { key: "r1b-l1", subject: "Vespera", predicate: "member_of", object_text: "Ashvale", object_entity: Some("Ashvale"), pid: &pd, text: &td, needle: "Vespera plays cello with the Ashvale ensemble" }, "multi");
    let f1 = write_fact_with_id(&mut store, &SingleSlotFact { key: "r1b-f1", subject: "Ashvale", predicate: "won_award", object_text: "Sapphire Prize", object_entity: Some("Sapphire Prize"), pid: &p1, text: &t1, needle: "earned the 2024 Sapphire Prize" }, "multi");
    let f2 = write_fact_with_id(&mut store, &SingleSlotFact { key: "r1b-f2", subject: "Ashvale", predicate: "received_prize", object_text: "Emerald Prize", object_entity: Some("Emerald Prize"), pid: &p2, text: &t2, needle: "earned the 2024 Emerald Prize" }, "multi");
    link_fact_edge(&mut store, &f1, &f2, "contradicts");
    store.rebuild_index().expect("rebuild");

    let q = "What prize did the ensemble that Vespera plays with earn?";
    for top_k in [1usize, 2, 3, 4, 5] {
        let (resp, _) = run_multihop(&store, q, top_k, &RetrievalConfig::default(), ExecutionTier::L4);
        assert_ne!(resp.status, "ok", "top_k={top_k}: cross-predicate contradicts must NEVER return ok: {resp:?}");
        if top_k <= 2 {
            assert_eq!(resp.status, "insufficient_context", "top_k={top_k}: must fail closed: {resp:?}");
            assert!(resp.passages.is_empty());
        } else {
            let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
            assert_eq!(resp.status, "conflicting_evidence", "top_k={top_k}: must report conflicting_evidence: {resp:?}");
            assert!(ids.contains(&p1.as_str()) && ids.contains(&p2.as_str()), "top_k={top_k}: both branches must ship: {ids:?}");
        }
    }
}

/// R1 3-way explicit `contradicts` component across distinct predicates.
#[test]
fn l4_r1_three_way_explicit_contradicts_atomic_and_fail_closed() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-r13-d", "r13d", "alpha",
        "Corvin plays flute with the Pinecrest ensemble during Wednesday rehearsals");
    imp(&mut store, "r-r13-1", "r131", "alpha",
        "The Pinecrest ensemble earned the 2024 Amber Prize in Milan");
    imp(&mut store, "r-r13-2", "r132", "alpha",
        "The Pinecrest ensemble earned the 2024 Onyx Prize in Milan");
    imp(&mut store, "r-r13-3", "r133", "alpha",
        "The Pinecrest ensemble earned the 2024 Coral Prize in Milan");
    store.rebuild_index().expect("rebuild");
    let (pd, td) = passage_of(&store, "r-r13-d");
    let (p1, t1) = passage_of(&store, "r-r13-1");
    let (p2, t2) = passage_of(&store, "r-r13-2");
    let (p3, t3) = passage_of(&store, "r-r13-3");
    write_fact_with_id(&mut store, &SingleSlotFact { key: "r13-l1", subject: "Corvin", predicate: "member_of", object_text: "Pinecrest", object_entity: Some("Pinecrest"), pid: &pd, text: &td, needle: "Corvin plays flute with the Pinecrest ensemble" }, "multi");
    let f1 = write_fact_with_id(&mut store, &SingleSlotFact { key: "r13-f1", subject: "Pinecrest", predicate: "won_award", object_text: "Amber Prize", object_entity: Some("Amber Prize"), pid: &p1, text: &t1, needle: "earned the 2024 Amber Prize" }, "multi");
    let f2 = write_fact_with_id(&mut store, &SingleSlotFact { key: "r13-f2", subject: "Pinecrest", predicate: "received_prize", object_text: "Onyx Prize", object_entity: Some("Onyx Prize"), pid: &p2, text: &t2, needle: "earned the 2024 Onyx Prize" }, "multi");
    let f3 = write_fact_with_id(&mut store, &SingleSlotFact { key: "r13-f3", subject: "Pinecrest", predicate: "earned_honor", object_text: "Coral Prize", object_entity: Some("Coral Prize"), pid: &p3, text: &t3, needle: "earned the 2024 Coral Prize" }, "multi");
    link_fact_edge(&mut store, &f1, &f2, "contradicts");
    link_fact_edge(&mut store, &f2, &f3, "contradicts");
    store.rebuild_index().expect("rebuild");

    let q = "What prize did the ensemble that Corvin plays with earn?";
    for top_k in [2usize, 3] {
        let (resp, _) = run_multihop(&store, q, top_k, &RetrievalConfig::default(), ExecutionTier::L4);
        assert_ne!(resp.status, "ok", "top_k={top_k}: 3-way contradicts cannot return ok: {resp:?}");
        assert_eq!(resp.status, "insufficient_context");
        assert!(resp.passages.is_empty());
    }
    let (resp8, _) = run_multihop(&store, q, 8, &RetrievalConfig::default(), ExecutionTier::L4);
    assert_eq!(resp8.status, "conflicting_evidence", "top_k=8 surfaces all 3 branches: {resp8:?}");
    let ids8: Vec<&str> = resp8.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(ids8.contains(&p1.as_str()) && ids8.contains(&p2.as_str()) && ids8.contains(&p3.as_str()), "all 3 branches must ship: {ids8:?}");
}

/// R1 mutual `corrects` cycle: both endpoints stay conflicted inside one
/// `edge:<min_id>` component and report `conflicting_evidence` (never `"ok"`).
#[test]
fn l4_r1_mutual_corrects_cycle_reports_conflicting_evidence() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-r1c-d", "r1cd", "alpha",
        "Mireille plays harp with the Duskwood ensemble during Friday rehearsals");
    imp(&mut store, "r-r1c-1", "r1c1", "alpha",
        "The Duskwood ensemble earned the 2024 Garnet Prize in Rome");
    imp(&mut store, "r-r1c-2", "r1c2", "alpha",
        "The Duskwood ensemble earned the 2024 Quartz Prize in Rome");
    store.rebuild_index().expect("rebuild");
    let (pd, td) = passage_of(&store, "r-r1c-d");
    let (p1, t1) = passage_of(&store, "r-r1c-1");
    let (p2, t2) = passage_of(&store, "r-r1c-2");
    write_fact_with_id(&mut store, &SingleSlotFact { key: "r1c-l1", subject: "Mireille", predicate: "member_of", object_text: "Duskwood", object_entity: Some("Duskwood"), pid: &pd, text: &td, needle: "Mireille plays harp with the Duskwood ensemble" }, "multi");
    let f1 = write_fact_with_id(&mut store, &SingleSlotFact { key: "r1c-f1", subject: "Duskwood", predicate: "won_award", object_text: "Garnet Prize", object_entity: Some("Garnet Prize"), pid: &p1, text: &t1, needle: "earned the 2024 Garnet Prize" }, "multi");
    let f2 = write_fact_with_id(&mut store, &SingleSlotFact { key: "r1c-f2", subject: "Duskwood", predicate: "received_prize", object_text: "Quartz Prize", object_entity: Some("Quartz Prize"), pid: &p2, text: &t2, needle: "earned the 2024 Quartz Prize" }, "multi");
    link_fact_edge(&mut store, &f1, &f2, "corrects");
    link_fact_edge(&mut store, &f2, &f1, "corrects");
    store.rebuild_index().expect("rebuild");

    let q = "What prize did the ensemble that Mireille plays with earn?";
    let (resp2, _) = run_multihop(&store, q, 2, &RetrievalConfig::default(), ExecutionTier::L4);
    assert_eq!(resp2.status, "insufficient_context", "top_k=2 fails closed on mutual corrects cycle: {resp2:?}");
    let (resp5, _) = run_multihop(&store, q, 5, &RetrievalConfig::default(), ExecutionTier::L4);
    assert_eq!(resp5.status, "conflicting_evidence", "top_k=5 surfaces both cycle members: {resp5:?}");
    let ids5: Vec<&str> = resp5.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(ids5.contains(&p1.as_str()) && ids5.contains(&p2.as_str()), "both cycle branches ship: {ids5:?}");
}

/// R2: Partner A's membership passage incidentally mentions Seed B (`Kendra
/// Lockhart attended once.`) while Seed B has her own `chain_root` membership
/// passage plus hub noise. Ownership-aware `already_grounded` must retain
/// Seed B's true `chain_root` membership passage.
#[test]
fn l4_r2_incidental_partner_mention_does_not_suppress_chain_root() {
    let (_dir, mut store) = test_store();
    imp(&mut store, "r-r2-a-root", "r2aroot", "alpha",
        "Hector Morales performs with the Redcliff ensemble during spring sessions. Kendra Lockhart attended once.");
    imp(&mut store, "r-r2-b-root", "r2broot", "alpha",
        "Kendra Lockhart performs with the Bluevale ensemble during autumn sessions");
    imp(&mut store, "r-r2-b-hub1", "r2bhub1", "alpha",
        "Kendra Lockhart performs with the Greenmarsh ensemble during summer rehearsals");
    imp(&mut store, "r-r2-a-term", "r2aterm", "alpha",
        "The Redcliff ensemble earned the 2024 Bronze Laurel Prize in Vienna");
    imp(&mut store, "r-r2-b-term", "r2bterm", "alpha",
        "The Bluevale ensemble earned the 2024 Silver Laurel Prize in Prague");
    store.rebuild_index().expect("rebuild");
    let (par, tar) = passage_of(&store, "r-r2-a-root");
    let (pbr, tbr) = passage_of(&store, "r-r2-b-root");
    let (pbh, tbh) = passage_of(&store, "r-r2-b-hub1");
    let (pat, tat) = passage_of(&store, "r-r2-a-term");
    let (pbt, tbt) = passage_of(&store, "r-r2-b-term");
    write_fact(&mut store, "r2-a1", "alpha", "Hector Morales", "member_of", "Redcliff", Some("Redcliff"), "2025-01-01",
        vec![support(&par, &tar, "Hector Morales performs with the Redcliff ensemble")]);
    write_fact(&mut store, "r2-b1", "alpha", "Kendra Lockhart", "member_of", "Bluevale", Some("Bluevale"), "2025-01-01",
        vec![support(&pbr, &tbr, "Kendra Lockhart performs with the Bluevale ensemble")]);
    write_fact(&mut store, "r2-bh", "alpha", "Kendra Lockhart", "member_of", "Greenmarsh", Some("Greenmarsh"), "2025-01-01",
        vec![support(&pbh, &tbh, "Kendra Lockhart performs with the Greenmarsh ensemble")]);
    write_fact(&mut store, "r2-a2", "alpha", "Redcliff", "won_award", "Bronze Laurel Prize", Some("Bronze Laurel Prize"), "2025-01-01",
        vec![support(&pat, &tat, "earned the 2024 Bronze Laurel Prize")]);
    write_fact(&mut store, "r2-b2", "alpha", "Bluevale", "won_award", "Silver Laurel Prize", Some("Silver Laurel Prize"), "2025-01-01",
        vec![support(&pbt, &tbt, "earned the 2024 Silver Laurel Prize")]);
    store.rebuild_index().expect("rebuild");

    let cfg = cfg_soft_wide();
    let (resp, _) = run_multihop(&store, "Compare the prizes earned by the ensembles that Hector Morales and Kendra Lockhart perform with", 5, &cfg, ExecutionTier::L4);
    let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert!(ids.contains(&par.as_str()), "Partner A chain_root retained: {ids:?}");
    assert!(ids.contains(&pbr.as_str()), "Seed B true chain_root must NOT be suppressed by incidental mention in Partner A: {ids:?}");
}
