use crate::types::{PassageHit, SearchResponse};
use super::SearchDebug;

pub(crate) fn finish_response(query: &str, hits: Vec<PassageHit>, conflicted: bool, debug: &SearchDebug, as_of: &str) -> SearchResponse {
    let margin = if debug.rerank_scores.len() >= 2 {
        Some((debug.rerank_scores[0].1 - debug.rerank_scores[1].1) as f64)
    } else {
        None
    };
    let qa_margin = debug.trace.qa_margin.unwrap_or(0.0) as f64;
    // Confidence calibration levers (dev-tuned): a supported claim needs both
    // strong coverage and a clear extraction margin; anything weaker is
    // honestly uncertain rather than confidently wrong.
    let supported_margin: f64 = mem_brand::env_var("SUPPORTED_MARGIN")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| crate::qa_verify::active_calibration().supported_margin);
    let supported_coverage: f64 = mem_brand::env_var("SUPPORTED_COVERAGE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.9);
    let confidence = if debug.idf_union_coverage >= supported_coverage && qa_margin >= supported_margin {
        "supported"
    } else {
        "uncertain"
    };

    let qa_margin_dbg = debug.trace.qa_margin.unwrap_or(f32::NEG_INFINITY);
    let idf_dbg = debug.idf_union_coverage;
    let dbg_on = mem_brand::env_var("DEBUG_RESPONSE").ok().as_deref() == Some("1");
    SearchResponse {
        status: if conflicted { "conflicting_evidence".to_string() } else { "ok".to_string() },
        query: query.to_string(),
        passages: hits,
        confidence: confidence.to_string(),
        top_margin: margin,
        effective_time: as_of.to_string(),
        qa_margin: if dbg_on && qa_margin_dbg.is_finite() { Some(qa_margin_dbg as f64) } else { None },
        idf_union_coverage: if dbg_on { Some(idf_dbg) } else { None },
        abstention_reasons: vec![],
        execution: None,
        completeness: None,
        qa_passages: if dbg_on && !debug.trace.qa_verdicts.is_empty() {
            Some(debug.trace.qa_verdicts.iter().map(|(pid, m, n, bs, span)| serde_json::json!({
                "passage_id": pid, "margin": m, "null_score": n, "span_score": bs, "span": span,
            })).collect())
        } else { None },
    }

}
