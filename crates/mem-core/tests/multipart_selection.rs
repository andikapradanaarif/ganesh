//! Structural multi-part and long-window selection regressions. This file is
//! a separate test process because the backend override registry is global.

use mem_core::search::tokenize::stemmed_tokens;
use mem_core::search::{evaluate_view, CandidateRow, CorpusView, RetrievalConfig};
use std::sync::{Arc, OnceLock};

struct ScenarioReranker;
impl mem_core::models::Reranker for ScenarioReranker {
    fn score_batch(&self, question: &str, passages: &[String]) -> Option<Vec<f32>> {
        Some(passages.iter().map(|p| {
            if question.starts_with("When was Alpha approved") {
                if p.contains("Beta finished") { 1.0 } else { 10.0 }
            } else if question == "needle answer" {
                if p.split_whitespace().count() > 300 {
                    0.0 // front-only truncation misses the answer in the long passage
                } else if p.contains("needle answer") && p.contains("front distractor") {
                    10.0
                } else if p.contains("needle answer") {
                    20.0 // the selected late window
                } else {
                    0.0
                }
            } else {
                0.0
            }
        }).collect())
    }
    fn identity(&self) -> String { "multipart-scenario-reranker".into() }
}

fn install() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        mem_core::models::install_reranker(Arc::new(ScenarioReranker));
    });
}

fn cand(pid: &str, rev: &str, text: &str) -> CandidateRow {
    CandidateRow {
        passage_id: pid.into(),
        score: 0.0,
        index_text: stemmed_tokens(text).join(" "),
        article_id: format!("a-{pid}"),
        revision: rev.into(),
        section: String::new(),
        text: text.into(),
        title: format!("article {pid}"),
        dense_rank: None,
        occurred_at: "2026-01-02".into(),
        source_type: "test".into(),
        author: "test".into(),
        claim_key: String::new(),
        authority: 0,
        ancestors: Default::default(),
        lexically_matched: true,
        bm_rank: usize::MAX,
        scope: String::new(),
        effective_from: String::new(),
        effective_until: String::new(),
    }
}

fn view(candidates: Vec<CandidateRow>) -> CorpusView {
    let mut df = std::collections::HashMap::new();
    for c in &candidates {
        for t in c.index_text.split_whitespace().collect::<std::collections::BTreeSet<_>>() {
            *df.entry(t.to_string()).or_insert(0) += 1;
        }
    }
    CorpusView { npass: candidates.len(), candidates, sources: vec![], df, plan: mem_core::search::plan::QueryPlan::narrow(), funnel: None }
}

fn cfg(top_k: usize) -> RetrievalConfig {
    RetrievalConfig {
        top_k,
        min_idf_union_coverage: 0.0,
        min_union_coverage: 0.0,
        min_top_coverage: 0.0,
        candidate_limit: 32,
        quantity_binding: false,
        transition_check: false,
        proposition_check: false,
        context_chain: false,
        action_check: false,
        include_abstained_passages: true,
        expanded_pool_floor: 64,
        capture_funnel: false,
    }
}

#[test]
fn multipart_selection_reserves_evidence_for_both_clauses() {
    install();
    let mut candidates = Vec::new();
    for i in 1..=5 {
        candidates.push(cand(
            &format!("alpha{i}#p1"),
            &format!("alpha{i}"),
            &format!("Alpha was approved on January {i}. Alpha approval discussion number {i}."),
        ));
    }
    candidates.push(cand("beta#p1", "beta", "Beta finished on March 4. The Beta finish was recorded."));
    let v = view(candidates);
    for top_k in [2, 3] {
        let (resp, debug) = evaluate_view(
            &v,
            "When was Alpha approved, and when did Beta finish?",
            "public",
            &cfg(top_k),
        );
        let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
        assert!(ids.iter().any(|id| id.starts_with("alpha")), "top_k={top_k} lost clause A: {ids:?}");
        assert!(ids.iter().any(|id| id.starts_with("beta")), "top_k={top_k} lost clause B: {ids:?}; selected={:?}", debug.selected);
    }
}

#[test]
fn ordinary_single_clause_selection_keeps_cross_encoder_order() {
    install();
    let candidates = vec![
        cand("first#p1", "first", "Alpha approval happened on January 1."),
        cand("second#p1", "second", "Alpha approval happened on January 2."),
    ];
    let v = view(candidates);
    let (resp, _) = evaluate_view(&v, "When was Alpha approved?", "public", &cfg(2));
    let ids: Vec<&str> = resp.passages.iter().map(|p| p.passage_id.as_str()).collect();
    assert_eq!(ids, vec!["first#p1", "second#p1"], "single-clause queries must not be structurally rerouted");
}

#[test]
fn late_window_promotes_long_answer_without_rewriting_identity_or_citation() {
    install();
    let filler = "neutral filler ".repeat(520);
    let long_text = format!("{filler} needle answer appears in the final window");
    assert!(long_text.split_whitespace().count() > 500);
    let long = cand("long#p1", "longrev", &long_text);
    let short = cand("short#p1", "shortrev", "front distractor needle answer is immediately visible");
    let expected_citation = mem_core::citation::token_for("long#p1");
    let v = view(vec![short, long]);
    let (resp, _) = evaluate_view(&v, "needle answer", "public", &cfg(1));
    assert_eq!(resp.passages.len(), 1);
    let hit = &resp.passages[0];
    assert_eq!(hit.passage_id, "long#p1");
    assert_eq!(hit.revision, "longrev");
    assert_eq!(hit.citation, expected_citation);
    assert_eq!(hit.text, long_text, "response must carry the full verbatim passage, never the scoring window");
}
