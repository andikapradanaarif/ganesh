//! Deterministic wide-mode recency tie-breaker regression. Separate process:
//! the reranker override registry is process-global.

use mem_core::search::plan::{IntentWeights, QueryIntent, QueryPlan};
use mem_core::search::tokenize::stemmed_tokens;
use mem_core::search::{evaluate_view, CandidateRow, CorpusView, RetrievalConfig};
use std::sync::Arc;

struct TieReranker;
impl mem_core::models::Reranker for TieReranker {
    fn score_batch(&self, _query: &str, passages: &[String]) -> Option<Vec<f32>> {
        Some(vec![4.0; passages.len()])
    }
    fn identity(&self) -> String { "tie-reranker".into() }
}

fn cand(pid: &str, occurred_at: &str, text: &str) -> CandidateRow {
    CandidateRow {
        passage_id: pid.into(),
        score: 0.0,
        index_text: stemmed_tokens(text).join(" "),
        article_id: "a".into(),
        revision: pid.trim_end_matches("#p1").into(),
        section: String::new(),
        text: text.into(),
        title: "personal memory".into(),
        dense_rank: None,
        occurred_at: occurred_at.into(),
        source_type: "chat".into(),
        author: "owner".into(),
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

#[test]
fn current_state_recency_breaks_wide_cross_encoder_ties_without_touching_topk3() {
    mem_core::models::install_reranker(Arc::new(TieReranker));
    let candidates = vec![
        cand("old#p1", "2024-01-05", "I live in the old city."),
        cand("new#p1", "2025-06-10", "I live in the new city."),
    ];
    let mut df = std::collections::HashMap::new();
    for c in &candidates {
        for tok in c.index_text.split_whitespace() {
            *df.entry(tok.to_string()).or_insert(0) += 1;
        }
    }
    let weights = IntentWeights { current_state: 1.0, ..IntentWeights::default() };
    let view = CorpusView {
        candidates,
        sources: vec![],
        df,
        npass: 2,
        plan: QueryPlan { intent: QueryIntent::CurrentState, expanded_recall: false, intent_weights: weights },
        funnel: None,
    };
    let cfg = RetrievalConfig {
        top_k: 2,
        include_abstained_passages: true,
        min_idf_union_coverage: 0.0,
        ..RetrievalConfig::default()
    };
    let (narrow, _) = evaluate_view(&view, "Where do I live now?", "public", &cfg);
    assert_eq!(narrow.passages[0].passage_id, "old#p1", "top_k <= 3 must remain exactly cross-encoder/fusion ordered");

    let wide_cfg = RetrievalConfig { top_k: 10, ..cfg };
    let (wide, _) = evaluate_view(&view, "Where do I live now?", "public", &wide_cfg);
    assert_eq!(wide.passages[0].passage_id, "new#p1", "wide current-state reads use the bounded recency tie-breaker");
}
