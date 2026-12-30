//! K4 (J3) — wide cascade-backfill inversion guard, deterministic end-to-end
//! through a scripted reranker backend. This integration test is its own
//! process so the process-wide override cannot pollute anything else.
//!
//! Why a mock: with the real cross-encoder, dense recall semantically pools
//! every topically-adjacent passage, so a bridge passage can never be
//! isolated to the graph channel — the clamp path is unreachable end-to-end.
//! The mock reproduces the exact production cascade composition instead:
//! the first `wide_precise_rerank_n` rows of a wide batch carry genuine
//! logits and the tail is synthetic decreasing floor, while small batches
//! (the <= 6 L4 bridge rescoring) are always all-genuine — exactly what
//! `merge_late_window_scores_cap` produces in production.

use std::sync::Arc;

use mem_core::citation::sha256_hex;
use mem_core::search::adaptive::search_adaptive;
use mem_core::search::RetrievalConfig;
use mem_core::store::Store;
use mem_core::types::{ExecutionTier, ManifestEntry};

/// Scripted cross-encoder: content-keyed genuine logits plus the production
/// wide-cascade floor composition. Rows beyond the precise window of a wide
/// batch receive synthetic decreasing floor values strictly below every
/// genuine logit — the exact shape the memo envelope capture consumes.
struct CascadeMockReranker;

impl mem_core::models::Reranker for CascadeMockReranker {
    fn score_batch(&self, _query: &str, passages: &[String]) -> Option<Vec<f32>> {
        // Mirrors wide_precise_rerank_n() (crate-private): the frozen
        // default 12, overridable through the same env var.
        let precise_n = std::env::var("MEM_WIDE_PRECISE_RERANK_N").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(12);
        let genuine_min = 4.0f32;
        let mut out = Vec::with_capacity(passages.len());
        for (pos, text) in passages.iter().enumerate() {
            let genuine = if text.contains("STRONGBRIDGE") {
                9.0
            } else if text.contains("WEAKBRIDGE") {
                // Weak but positive: a real logit far below the direct head
                // yet far above the floor — exactly the inversion shape.
                1.0
            } else {
                5.0
            };
            if pos >= precise_n {
                // Synthetic floor: strictly decreasing in batch order,
                // strictly below every genuine logit — mirroring production.
                out.push(genuine_min - 1.0 - (pos - precise_n + 1) as f32 * 1e-3);
            } else {
                out.push(genuine);
            }
        }
        Some(out)
    }
    fn identity(&self) -> String {
        "cascade-mock-v1".to_string()
    }

    /// The mock scripts the exact production cascade composition, so its
    /// execution metadata must declare it just as faithfully: rows inside
    /// the precise window are genuine logits, everything beyond it is the
    /// synthetic floor — and the window certificate exists exactly when
    /// rows were actually floored, never inferred from batch shape alone.
    fn score_batch_traced(&self, query: &str, passages: &[String]) -> Option<mem_core::models::RerankExecution> {
        let scores = self.score_batch(query, passages)?;
        let precise_n = std::env::var("MEM_WIDE_PRECISE_RERANK_N").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(12);
        let score_n = passages.len().min(precise_n);
        Some(mem_core::models::RerankExecution {
            scores,
            fast_pairs: 0,
            precise_pairs: score_n,
            backfill_rows: passages.len() - score_n,
            wide_precise_window: (score_n < passages.len()).then_some(precise_n),
        })
    }
}

/// Dense-disabled embedder: installed strictly AFTER the final rebuild so
/// dense recall can never short-circuit graph bridge isolation when real
/// ONNX weights are present on the machine, while import/rebuild keep
/// genuine embeddings even under MEM_REQUIRE_EMBEDDER=1.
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

fn support_json(passage_id: &str, text: &str, needle: &str) -> mem_core::facts::FactSupportInput {
    let start = text.find(needle).expect("needle in passage");
    mem_core::facts::FactSupportInput {
        passage_id: passage_id.into(),
        span_start: start,
        span_end: start + needle.len(),
        span_digest: mem_core::facts::sha256_span_prefix(&text.as_bytes()[start..start + needle.len()]),
    }
}

struct FactSpec<'a> {
    key: &'a str, subject: &'a str, predicate: &'a str, object: &'a str,
    object_entity: Option<&'a str>, pid: &'a str, text: &'a str, needle: &'a str,
}

fn write_fact(store: &mut Store, f: FactSpec<'_>) {
    let (key, subject, predicate, object, object_entity, pid, text, needle) =
        (f.key, f.subject, f.predicate, f.object, f.object_entity, f.pid, f.text, f.needle);
    let spec = mem_core::facts::FactWriteSpec {
        idempotency_key: key.into(), project: "alpha".into(), scope: String::new(),
        subject: subject.into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: predicate.into(), object_text: object.into(),
        object_entity: object_entity.map(str::to_string), object_entity_aliases: vec![],
        slot_cardinality: "multi".into(), valid_from: Some("2025-01-01".into()),
        authority: 0, extractor_id: "test".into(), tags: Vec::new(), fact_semantics: String::new(),
        supports: vec![support_json(pid, text, needle)],
        support_groups: vec![],
    };
    mem_core::facts::write::upsert_fact(store, &spec).expect("write fact");
}

#[test]
fn wide_cascade_weak_bridge_clamped_strong_bridge_enters_head() {
    mem_core::models::install_reranker(Arc::new(CascadeMockReranker));
    assert!(mem_core::rerank::available(), "mock reranker active");

    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("clamp.db")).unwrap();
    // Sixteen direct rows: single shared query term, so every one pools
    // lexically and the wide cascade engages (pool > precise window 12).
    // Lexically VARIED direct rows: near-duplicate suppression must not
    // collapse them, or distinct rows float up by default rather than by
    // score — every row still carries the shared query term "common".
    let frames = [
        "Common minutes recorded by the harbor guild during the spring assembly.",
        "Common procedural notes archived after the winter festival closed.",
        "A common thread in the ledger describes ordinary warehouse inventory.",
        "Common ground rules posted beside the ferry terminal notice board.",
        "The common reading room catalogues newspapers from every coastal town.",
        "Common rehearsal attendance sheets filed by the hall caretaker.",
        "An update on common seating arrangements inside the civic auditorium.",
        "Common budget lines reviewed during the quarterly committee session.",
        "The library keeps common reference volumes on the upper mezzanine.",
        "Common maintenance requests logged for the riverside promenade.",
        "A common ornithology survey counting herons along the northern marsh.",
        "Common pottery techniques demonstrated at the weekend craft market.",
        "The common orchard cooperative published its annual harvest summary.",
        "Common chess openings analyzed in the club newsletter this month.",
        "A common astronomy lecture series hosted by the observatory staff.",
        "Common hiking routes redrawn after the hillside trail erosion.",
    ];
    for (i, frame) in frames.iter().enumerate() {
        imp(&mut store, &format!("r-direct-{i:02}"), &format!("direct-{i:02}"), frame);
    }
    // The pivot passage: multi-term query relevance AND the membership fact
    // grounding — it must crack the L3 top-3 so Harbor Quartet joins the
    // bridge seed expansion.
    imp(&mut store, "r-member", "member", "Alice shares common ground with the ensemble. Alice plays cello with the Harbor Quartet every week.");
    // Bridge passages: ZERO query tokens — with no dense scan active the
    // fact graph is their ONLY path into the pool.
    imp(&mut store, "r-weak", "weakbridge", "WEAKBRIDGE The Harbor Quartet occasionally rehearses in mild drizzle near the valley.");
    imp(&mut store, "r-strong", "strongbridge", "STRONGBRIDGE The Harbor Quartet won the 2025 Pacific Chamber Prize at the finals in Portland.");
    store.rebuild_index().expect("rebuild");

    let pid_of = |store: &Store, rev: &str| -> (String, String) {
        let rows = mem_core::store::revision_passages(store, rev);
        let (pid, _section, text) = rows.into_iter().next().expect("passage");
        (pid, text)
    };
    let (pm, tm) = pid_of(&store, "r-member");
    let (pw, tw) = pid_of(&store, "r-weak");
    let (ps, ts) = pid_of(&store, "r-strong");
    write_fact(&mut store, FactSpec { key: "f-member", subject: "Alice", predicate: "member_of", object: "Harbor Quartet", object_entity: Some("Harbor Quartet"), pid: &pm, text: &tm, needle: "Alice plays cello with the Harbor Quartet" });
    write_fact(&mut store, FactSpec { key: "f-strong", subject: "Harbor Quartet", predicate: "won_award", object: "Pacific Chamber Prize", object_entity: Some("Pacific Chamber Prize"), pid: &ps, text: &ts, needle: "won the 2025 Pacific Chamber Prize" });
    write_fact(&mut store, FactSpec { key: "f-weak", subject: "Harbor Quartet", predicate: "noted_weather", object: "mild drizzle", object_entity: None, pid: &pw, text: &tw, needle: "mild drizzle near the valley" });
    store.rebuild_index().expect("rebuild");
    // F12: dense recall must not short-circuit graph bridge isolation — the
    // bridge passages carry zero query tokens, so with real ONNX weights a
    // dense scan could pool them independent of the fact graph and the test
    // would stop proving what it claims to prove. Installed strictly after
    // the final rebuild so embeddings still write cleanly.
    mem_core::models::install_embedder(Arc::new(NoDenseEmbedder));

    let cfg = RetrievalConfig { include_abstained_passages: true, ..Default::default() };
    let projects = vec!["alpha".to_string(), "public".to_string()];
    // Structurally MultiHop ("in common") — the semantic classifier never
    // overrides a structural non-Single classification, so the ladder
    // deterministically reaches L4.
    let (resp, trace) = search_adaptive(&store, "What do Alice and the ensemble share in common?", &projects, "2026-06-01", 14, "", &cfg, ExecutionTier::L4).expect("search");

    assert_eq!(trace.tier_executed, ExecutionTier::L4, "multi-hop reaches L4: {:?}", trace.steps);
    assert!(trace.l4_candidates_found >= 1, "graph discovery genuinely delivers bridge passages — otherwise the test is vacuous: {trace:?}");

    let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
    let strong_pos = ids.iter().position(|p| *p == ps);
    let weak_pos = ids.iter().position(|p| *p == pw);

    // Strong bridge (real logit 9.0 >= min_precise 5.0): keeps its genuine
    // score and legitimately enters the head of the ranking.
    assert!(strong_pos.is_some(), "the genuinely strong bridge survives selection: {ids:?}");
    assert!(strong_pos.unwrap() <= 2, "the strong bridge enters the top slots: {ids:?}");

    // Weak bridge (real logit 1.0 < min_precise): clamped strictly below the
    // backfill tail — it must never outrank ANY direct candidate, including
    // the synthetic-floor rows the original cascade itself floored.
    if let Some(w) = weak_pos {
        let worst_direct = ids
            .iter()
            .enumerate()
            .filter(|(_, p)| p.starts_with("r-direct"))
            .map(|(i, _)| i)
            .max();
        if let Some(d) = worst_direct {
            assert!(w > d, "the weak bridge never outranks even the worst direct candidate: weak at {w}, worst direct at {d}: {ids:?}");
        }
    }
    // And it certainly never survives selection over direct evidence.
    assert_eq!(
        resp.passages.iter().filter(|p| p.passage_id == pw).count(),
        0,
        "the weak bridge never evicts direct RRF candidates from the final selection: {ids:?}"
    );

    // C1 — the same fixture driven with funnel capture: the memoized wide
    // second round (small infer batch of genuinely new bridge passages) must
    // STILL carry the precise-window certificate, because the backfill rows
    // it joins were floored by the first cascade round whose envelope the
    // memo carries. A narrow read proves nothing here; this is exactly the
    // production L4 shape the certificate exists for. Same store, sequential
    // read — the process-wide NoDenseEmbedder makes parallel fixture
    // rebuilds impossible, so this continuation lives in the same test.
    let capture_cfg = RetrievalConfig { top_k: 6, capture_funnel: true, include_abstained_passages: true, ..Default::default() };
    let out = mem_core::search::adaptive::search_adaptive_with_debug(
        &store,
        "What do Alice and the ensemble share in common?",
        &projects,
        "2026-06-01",
        6,
        "",
        &capture_cfg,
        ExecutionTier::L4,
    )
    .expect("capture search")
    .expect("terminating debug present");
    let (_resp2, trace2, debug2) = out;
    assert_eq!(trace2.tier_executed, ExecutionTier::L4, "multi-hop reaches L4: {:?}", trace2.steps);
    assert!(trace2.l4_candidates_found >= 1, "bridge passages genuinely discovered — otherwise the memoized second round never happens: {trace2:?}");
    let funnel = debug2.funnel.expect("capture funnel present");
    assert!(funnel.rerank_ran, "the memoized second round still reranks");
    assert!(
        !funnel.l4_bridge_ids.is_empty(),
        "genuinely new bridge passages form the small memoized infer batch: {:?}",
        funnel.l4_bridge_ids
    );
    let precise_default = std::env::var("MEM_WIDE_PRECISE_RERANK_N").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(12);
    assert_eq!(
        funnel.wide_precise_window,
        Some(precise_default),
        "the cascade envelope from the first wide round certifies the window even though the second round's infer batch is small and memoized"
    );
}
