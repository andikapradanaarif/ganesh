//! F2 regression — L4 bridge discovery vs admission attribution. End-to-end
//! adaptive read with MORE than eight graph-discovered bridge passages: the
//! funnel must report the full discovery set in `l4_discovered_ids`, exactly
//! eight admitted bridges in `l4_bridge_ids`, and every discovered-but-cut
//! bridge must classify as `DroppedAtBridgeAdmission` — never `MissedRecall`.
//! Separate process: the backend overrides are process-global.

use std::sync::Arc;

use mem_core::citation::sha256_hex;
use mem_core::search::adaptive::search_adaptive_with_debug;
use mem_core::search::{classify_drop_stage, DropStage, RetrievalConfig};
use mem_core::store::Store;
use mem_core::types::{ExecutionTier, ManifestEntry};

/// Content-scoring mock: bridges carry zero query tokens, so nothing
/// graph-independent ever pools them — the fact graph is their only path.
struct TermReranker;
impl mem_core::models::Reranker for TermReranker {
    fn score_batch(&self, query: &str, passages: &[String]) -> Option<Vec<f32>> {
        let terms: Vec<&str> = query.split_whitespace().collect();
        Some(
            passages
                .iter()
                .map(|p| {
                    let hits = terms.iter().filter(|t| p.to_lowercase().contains(&t.to_lowercase())).count();
                    hits as f32 * 2.0 - (p.len() % 7) as f32 * 0.01
                })
                .collect(),
        )
    }
    fn identity(&self) -> String {
        "term-reranker-bridge-test".to_string()
    }
}

/// Dense-disabled embedder installed strictly after the final rebuild, so
/// dense recall can never short-circuit graph bridge isolation.
struct NoDenseEmbedder;
impl mem_core::models::Embedder for NoDenseEmbedder {
    fn dim(&self) -> usize {
        0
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

fn write_bridge_fact(store: &mut Store, key: &str, object: &str, pid: &str, text: &str, needle: &str) {
    let start = text.find(needle).expect("needle in passage");
    let spec = mem_core::facts::FactWriteSpec {
        idempotency_key: key.into(), project: "alpha".into(), scope: String::new(),
        subject: "Harbor Quartet".into(), subject_aliases: vec![], entity_kind: "group".into(),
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

fn write_member_fact(store: &mut Store, pid: &str, text: &str, needle: &str) {
    let start = text.find(needle).expect("needle in passage");
    let spec = mem_core::facts::FactWriteSpec {
        idempotency_key: "f-member".into(), project: "alpha".into(), scope: String::new(),
        subject: "Alice".into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: "member_of".into(), object_text: "Harbor Quartet".into(),
        object_entity: Some("Harbor Quartet".into()), object_entity_aliases: vec![],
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
fn discovered_but_unadmitted_bridges_classify_as_bridge_admission_drops() {
    mem_core::models::install_reranker(Arc::new(TermReranker));

    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("admission.db")).unwrap();
    // Direct rows share the query term so the lexical pool is non-empty and
    // the ladder evaluates real tiers.
    let frames = [
        "Common minutes recorded by the harbor guild during the spring assembly.",
        "Common procedural notes archived after the winter festival closed.",
        "A common thread in the ledger describes ordinary warehouse inventory.",
        "Common ground rules posted beside the ferry terminal notice board.",
    ];
    for (i, frame) in frames.iter().enumerate() {
        imp(&mut store, &format!("r-direct-{i:02}"), &format!("direct-{i:02}"), frame);
    }
    // The pivot: multi-term relevance plus the membership fact grounding —
    // it must crack the L3 top-3 so Harbor Quartet joins the bridge seeds.
    imp(&mut store, "r-member", "member", "Alice shares common ground with the ensemble. Alice plays cello with the Harbor Quartet every week.");
    // TEN bridge passages with zero query tokens — with dense disabled the
    // fact graph is their only path into consideration, and ten comfortably
    // exceeds the PR 1D entity-balanced admission cap of eight.
    let bridges = [
        "The Harbor Quartet keeps its sheet music in a cedar cabinet.",
        "The Harbor Quartet tunes carefully before every evening session.",
        "The Harbor Quartet traveled northward for the autumn residency.",
        "The Harbor Quartet stores spare strings in the green cloth case.",
        "The Harbor Quartet rehearses quartets by composer zephyrine altmann.",
        "The Harbor Quartet replaces its cello endpin every few seasons.",
        "The Harbor Quartet catalogs recordings in the basement archive.",
        "The Harbor Quartet orders resin blocks from a viennese supplier.",
        "The Harbor Quartet repaints its rehearsal studio each summer.",
        "The Harbor Quartet insures the antique viola through a specialist.",
    ];
    for (i, text) in bridges.iter().enumerate() {
        imp(&mut store, &format!("r-bridge-{i:02}"), &format!("bridge-{i:02}"), text);
    }
    store.rebuild_index().expect("rebuild");

    let pid_text = |store: &Store, rev: &str| -> (String, String) {
        let rows = mem_core::store::revision_passages(store, rev);
        let (pid, _section, text) = rows.into_iter().next().expect("passage");
        (pid, text)
    };
    let (pm, tm) = pid_text(&store, "r-member");
    write_member_fact(&mut store, &pm, &tm, "Alice plays cello with the Harbor Quartet");
    let needles = [
        "sheet music in a cedar cabinet",
        "tunes carefully before every evening session",
        "traveled northward for the autumn residency",
        "spare strings in the green cloth case",
        "quartets by composer zephyrine altmann",
        "cello endpin every few seasons",
        "recordings in the basement archive",
        "resin blocks from a viennese supplier",
        "repaints its rehearsal studio each summer",
        "antique viola through a specialist",
    ];
    for (i, needle) in needles.iter().enumerate() {
        let (pid, text) = pid_text(&store, &format!("r-bridge-{i:02}"));
        write_bridge_fact(&mut store, &format!("f-bridge-{i:02}"), &format!("detail {i:02}"), &pid, &text, needle);
    }
    store.rebuild_index().expect("rebuild");

    // The fact-free mirror store for the zero-bridge control (F10) is built
    // HERE — before the dense-disabling override install — because its
    // rebuild must not pay failing override inference. Identical passages,
    // zero facts: the entity graph simply does not exist for discovery.
    let dir_zero = tempfile::tempdir().unwrap();
    let mut store_zero = Store::open(&dir_zero.path().join("nofacts.db")).unwrap();
    for (i, frame) in frames.iter().enumerate() {
        imp(&mut store_zero, &format!("r-direct-{i:02}"), &format!("direct-{i:02}"), frame);
    }
    imp(&mut store_zero, "r-member", "member", "Alice shares common ground with the ensemble. Alice plays cello with the Harbor Quartet every week.");
    // NO bridge passages and zero facts: every discovery channel — the fact
    // graph, the entity×uncovered-term FTS cross-session scan and the
    // multi-entity overlap — comes back empty because nothing connectable
    // exists beyond the already-pooled passages.
    store_zero.rebuild_index().expect("mirror rebuild");

    mem_core::models::install_embedder(Arc::new(NoDenseEmbedder));

    let cfg = RetrievalConfig { top_k: 6, capture_funnel: true, include_abstained_passages: true, ..Default::default() };
    let projects = vec!["alpha".to_string(), "public".to_string()];
    let out = search_adaptive_with_debug(
        &store,
        "What do Alice and the ensemble share in common?",
        &projects,
        "2026-06-01",
        6,
        "",
        &cfg,
        ExecutionTier::L4,
    )
    .expect("search")
    .expect("terminating debug present");
    let (_resp, trace, debug) = out;
    assert_eq!(trace.tier_executed, ExecutionTier::L4, "multi-hop reaches L4: {:?}", trace.steps);
    let funnel = debug.funnel.expect("capture funnel present");

    // Discovery vs admission: the funnel separates them cleanly.
    assert!(
        funnel.l4_discovery_ran,
        "the typed discovery flag reports the L4 pass genuinely executed"
    );
    assert!(
        funnel.l4_discovered_ids.len() > 6,
        "ten scripted bridges must exceed the admission cap in discovery — got {} discovered: {:?}",
        funnel.l4_discovered_ids.len(),
        funnel.l4_discovered_ids
    );
    assert_eq!(
        funnel.l4_bridge_ids.len(),
        8,
        "admission caps at exactly eight bridges (the PR 1D entity-balanced cap): {:?}",
        funnel.l4_bridge_ids
    );
    assert!(
        funnel.l4_bridge_ids.iter().all(|b| funnel.l4_discovered_ids.contains(b)),
        "the admitted set is always a subset of discovery"
    );

    // Every discovered-but-unadmitted bridge classifies as a bridge-admission
    // drop — structurally never a recall miss.
    let unadmitted: Vec<&String> = funnel
        .l4_discovered_ids
        .iter()
        .filter(|b| !funnel.l4_bridge_ids.contains(b))
        .collect();
    assert!(!unadmitted.is_empty(), "discovery beyond the cap produces unadmitted bridges");
    for pid in &unadmitted {
        let stage = classify_drop_stage(pid, &funnel, 6, true);
        assert_eq!(
            stage,
            DropStage::DroppedAtBridgeAdmission,
            "unadmitted bridge {pid} must never be mislabeled a recall miss"
        );
    }
    // Admitted bridges never report the admission drop themselves.
    for pid in &funnel.l4_bridge_ids {
        let stage = classify_drop_stage(pid, &funnel, 6, true);
        assert_ne!(stage, DropStage::DroppedAtBridgeAdmission, "admitted bridge {pid} is not an admission drop");
        assert_ne!(stage, DropStage::MissedRecall, "admitted bridge {pid} certainly never missed recall");
    }

    // Zero-bridge control (F10): the SAME L4-reaching query shape against a
    // mirror store holding identical passages but ZERO facts — discovery
    // genuinely executes and finds nothing, because no entity graph exists.
    // The typed flag must still report `ran`: without this distinction
    // "no bridges exist" is indistinguishable from "L4 never ran", inflating
    // every conditional recall denominator. (A zero-candidate query cannot
    // serve here: the ladder honestly terminates at L3 when no candidates
    // exist at all — reaching L4 requires real lexical structure.)
    let out_zero = search_adaptive_with_debug(
        &store_zero,
        "What do Alice and the ensemble share in common?",
        &projects,
        "2026-06-01",
        6,
        "",
        &cfg,
        ExecutionTier::L4,
    )
    .expect("zero-bridge search")
    .expect("zero-bridge terminating debug present");
    let (_resp_zero, trace_zero, debug_zero) = out_zero;
    assert_eq!(
        trace_zero.tier_executed,
        ExecutionTier::L4,
        "the mirror query climbs the whole ladder exactly like the fact-backed one: {:?}",
        trace_zero.steps
    );
    let funnel_zero = debug_zero.funnel.expect("zero-bridge funnel present");
    assert!(
        funnel_zero.l4_discovery_ran,
        "L4 discovery genuinely executed even with zero entity overlap — the flag is the truth, not the result count"
    );
    assert!(
        funnel_zero.l4_discovered_ids.is_empty(),
        "no fact entities overlap the query, so discovery finds nothing: {:?}",
        funnel_zero.l4_discovered_ids
    );
    assert!(
        funnel_zero.l4_bridge_ids.is_empty(),
        "and therefore nothing is admitted either"
    );
}
