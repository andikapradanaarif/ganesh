//! The `probe` subcommand: per-question diagnostics against a live store,
//! extracted from main.rs under the A+ modularity standard — pure move.

use crate::KeyFile;
use mem_core::profiling::{self, ProfileSnapshot};
use mem_core::store::Store;
use mem_core::types::{ExecutionTier, ExecutionTrace, Manifest};
use serde_json::{json, Value};

pub(crate) struct ProbeOptions {
    pub json_out: Option<String>,
    pub top_k: usize,
    pub soft: bool,
    pub adaptive: bool,
    pub max_tier: ExecutionTier,
    pub as_of: Option<String>,
}

impl Default for ProbeOptions {
    fn default() -> Self {
        ProbeOptions {
            json_out: None,
            top_k: 3,
            soft: false,
            adaptive: false,
            max_tier: ExecutionTier::L4,
            as_of: None,
        }
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() { format!("{prefix}…") } else { prefix }
}

fn add_profile(total: &mut ProfileSnapshot, s: &ProfileSnapshot) {
    total.fetch_fts_dense_ms += s.fetch_fts_dense_ms;
    total.rerank_base_ms += s.rerank_base_ms;
    total.rerank_late_window_ms += s.rerank_late_window_ms;
    total.rerank_batches += s.rerank_batches;
    total.rerank_candidates += s.rerank_candidates;
    total.rerank_long_passages += s.rerank_long_passages;
    total.rerank_late_windows += s.rerank_late_windows;
    total.qa_verify_ms += s.qa_verify_ms;
    total.qa_verifier_calls += s.qa_verifier_calls;
    total.facts_embed_ms += s.facts_embed_ms;
    total.facts_rerank_ms += s.facts_rerank_ms;
    total.facts_rerank_candidates += s.facts_rerank_candidates;
    total.embed_query_ms += s.embed_query_ms;
    total.embed_query_calls += s.embed_query_calls;
    total.embed_doc_ms += s.embed_doc_ms;
    total.embed_doc_batches += s.embed_doc_batches;
    total.embed_doc_texts += s.embed_doc_texts;
    total.eligibility_ms += s.eligibility_ms;
    total.lexical_bm25_ms += s.lexical_bm25_ms;
    total.dense_scan_ms += s.dense_scan_ms;
    total.fusion_ms += s.fusion_ms;
    total.graph_expand_ms += s.graph_expand_ms;
    total.selection_ms += s.selection_ms;
    total.acceptance_ms += s.acceptance_ms;
    total.rerank_scored_pairs += s.rerank_scored_pairs;
    total.qa_windows_scored += s.qa_windows_scored;
}

fn avg_profile(total: &ProfileSnapshot, n: usize) -> ProfileSnapshot {
    let mut out = *total;
    if n == 0 {
        return out;
    }
    let d = n as f64;
    out.fetch_fts_dense_ms /= d;
    out.rerank_base_ms /= d;
    out.rerank_late_window_ms /= d;
    out.qa_verify_ms /= d;
    out.facts_embed_ms /= d;
    out.facts_rerank_ms /= d;
    out.embed_query_ms /= d;
    out.embed_doc_ms /= d;
    out.eligibility_ms /= d;
    out.lexical_bm25_ms /= d;
    out.dense_scan_ms /= d;
    out.fusion_ms /= d;
    out.graph_expand_ms /= d;
    out.selection_ms /= d;
    out.acceptance_ms /= d;
    out
}

fn funnel_counts(funnel: Option<&mem_core::search::RetrievalFunnel>) -> Value {
    match funnel {
        Some(f) => json!({
            "eligible_revisions": f.eligible_revisions,
            "eligible_passages": f.eligible_passages,
            "lexical": f.lexical_ids.len(),
            "dense": f.dense_ids.len(),
            "hop2": f.hop2_ids.len(),
            "graph_expanded": f.graph_expanded_ids.len(),
            "l1_targeted": f.l1_targeted_ids.len(),
            "l4_bridge": f.l4_bridge_ids.len(),
            "fused_pre_truncate": f.fused_pre_truncate_ids.len(),
            "pool": f.pool_ids.len(),
            "subject_filtered": f.subject_filtered_ids.len(),
            "reranked": f.reranked_ids.len(),
            "rerank_ran": f.rerank_ran,
            "wide_precise_window": f.wide_precise_window,
            "selected": f.selected_ids.len(),
            "delivered": f.delivered_ids.len(),
        }),
        None => Value::Null,
    }
}

fn print_stdout_diagnostics(q: &crate::KeyQuestion, resp: &mem_core::types::SearchResponse, dbg: &mem_core::search::SearchDebug) {
    println!("== {} [{}] expect={} got={}", q.id, q.question, q.expected_status, resp.status);
    println!("   intent:     {:?} weights s:{:.2} l:{:.2} m:{:.2} t:{:.2} c:{:.2} p:{:.2} semantic={}",
        dbg.intent,
        dbg.intent_weights.single,
        dbg.intent_weights.list_or_count,
        dbg.intent_weights.multi_hop,
        dbg.intent_weights.temporal,
        dbg.intent_weights.current_state,
        dbg.intent_weights.preference_inference,
        dbg.intent_weights.semantic_used);
    let cands: Vec<String> = dbg.candidates.iter().take(10).map(|(id, s)| format!("{id}({s:.2})")).collect();
    println!("   candidates: {}", cands.join(" "));
    println!("   selected:   {}", dbg.selected.join(" "));
    let rrs: Vec<String> = dbg.rerank_scores.iter().take(10).map(|(id, s)| format!("{id}({s:.3})")).collect();
    println!("   rerank:     {}", rrs.join(" "));
    println!("   coverage:   u:{:.2} iu:{:.2} unmatched: {}", dbg.union_coverage, dbg.idf_union_coverage, dbg.unmatched_terms.join(","));
    println!("   decision:   {} | {}", dbg.trace.decision, dbg.trace.reasons.join(" ; "));
    for m in &dbg.trace.quantity_mentions {
        println!("   qty: {} `{}` bound=[{}] excl={} | {}",
            m.passage_id, m.token, m.bound_terms.join(","),
            m.exclusion.clone().unwrap_or_else(|| "-".into()),
            truncate_chars(&m.sentence, 110));
    }
    for sp in &dbg.trace.state_spans {
        println!("   state: {} class={} neg={} env={} obj=[{}] | {}",
            sp.passage_id, sp.cue_class, sp.negated,
            sp.environment.clone().unwrap_or_else(|| "-".into()),
            sp.object_terms.join(","),
            truncate_chars(&sp.sentence, 110));
    }
    let mut acceptable: Vec<String> = Vec::new();
    for f in &q.required_facts {
        acceptable.extend(f.acceptable.clone());
    }
    if !acceptable.is_empty() {
        for a in &acceptable {
            let rank = dbg.candidates.iter().position(|(id, _)| id == a).map(|i| i + 1);
            let in_sel = dbg.selected.iter().any(|id| id == a);
            println!("   key {}: pool-rank={} in-selection={}", a, rank.map(|r| r.to_string()).unwrap_or_else(|| "ABSENT".into()), in_sel);
        }
    }
}

pub(crate) fn probe_with_options(questions_path: &str, corpus_dir: &str, options: &ProbeOptions) -> i32 {
    use mem_core::search::{attribute_passage, best_fact_drop_stage, search_debug_full, RetrievalConfig, DropStage};
    let manifest_text = std::fs::read_to_string(format!("{corpus_dir}/manifest.json")).expect("manifest");
    let manifest: Manifest = serde_json::from_str(&manifest_text).expect("parse manifest");
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut store = Store::open(&tmp.path().join("probe.db")).expect("open");
    for entry in &manifest.articles {
        let bytes = std::fs::read(format!("{corpus_dir}/{}", entry.file)).unwrap();
        let _ = store.import_snapshot(entry, &bytes).expect("import");
    }
    store.rebuild_index().expect("rebuild");
    let key_text = std::fs::read_to_string(questions_path).expect("questions");
    let key: KeyFile = serde_json::from_str(&key_text).expect("parse questions");
    let top_k = options.top_k.clamp(1, 24);
    let cfg = RetrievalConfig {
        top_k,
        include_abstained_passages: options.soft,
        capture_funnel: true,
        ..RetrievalConfig::default()
    };
    let as_of = options.as_of.clone().unwrap_or_else(mem_core::types::now_iso);
    let projects = vec!["public".to_string()];
    profiling::set_enabled(true);
    println!("qb-mode quantity_binding={} transition_check={}", cfg.quantity_binding, cfg.transition_check);

    let mut question_rows = Vec::new();
    let mut total_profile = ProfileSnapshot::default();
    let mut drop_histogram: std::collections::BTreeMap<&'static str, usize> = [
        ("delivered", 0),
        ("dropped_at_acceptance", 0),
        ("dropped_at_selection", 0),
        ("dropped_at_rerank", 0),
        ("dropped_at_subject_filter", 0),
        ("dropped_at_fusion", 0),
        ("missed_recall", 0),
        ("ineligible_or_absent", 0),
    ].into_iter().collect();
    let stage_names = [
        "delivered",
        "dropped_at_acceptance",
        "dropped_at_selection",
        "dropped_at_rerank",
        "dropped_at_subject_filter",
        "dropped_at_fusion",
        "missed_recall",
        "ineligible_or_absent",
    ];
    let stage_key = |stage: DropStage| match stage {
        DropStage::Delivered => "delivered",
        DropStage::DroppedAtAcceptance => "dropped_at_acceptance",
        DropStage::DroppedAtSelection => "dropped_at_selection",
        DropStage::DroppedAtRerank => "dropped_at_rerank",
        DropStage::DroppedAtSubjectFilter => "dropped_at_subject_filter",
        DropStage::DroppedAtFusion => "dropped_at_fusion",
        DropStage::MissedRecall => "missed_recall",
        DropStage::IneligibleOrAbsent => "ineligible_or_absent",
    };
    let mut recall_counts = std::collections::BTreeMap::from([
        ("recall_at_lexical", 0usize),
        ("recall_at_dense", 0usize),
        ("recall_at_fused_pre_truncate", 0usize),
        ("recall_at_pool", 0usize),
        ("recall_at_subject_filtered", 0usize),
        ("recall_at_rerank_top_k", 0usize),
        ("recall_at_selected", 0usize),
        ("recall_at_delivered", 0usize),
    ]);
    let mut total_facts = 0usize;
    let mut answerable = 0usize;
    let mut unanswerable = 0usize;

    for q in &key.questions {
        if q.expected_status == "ok" { answerable += 1; } else { unanswerable += 1; }
        profiling::reset();
        let (resp, dbg, execution): (mem_core::types::SearchResponse, mem_core::search::SearchDebug, Option<ExecutionTrace>) = if options.adaptive {
            let out = mem_core::search::adaptive::search_adaptive_with_debug(
                &store,
                &q.question,
                &projects,
                &as_of,
                top_k,
                "",
                &cfg,
                options.max_tier,
            ).expect("adaptive probe store read").expect("adaptive probe result");
            (out.0, out.2, Some(out.1))
        } else {
            let (resp, dbg) = search_debug_full(&store, &q.question, &projects, &as_of, top_k, "", &cfg).expect("probe store read");
            (resp, dbg, None)
        };
        let snap = profiling::snapshot();
        add_profile(&mut total_profile, &snap);
        print_stdout_diagnostics(q, &resp, &dbg);

        let funnel = dbg.funnel.clone().unwrap_or_default();
        let mut fact_rows = Vec::new();
        for fact in &q.required_facts {
            total_facts += 1;
            let mut passage_rows = Vec::new();
            let mut stages = Vec::new();
            let mut any_lexical = false;
            let mut any_dense = false;
            let mut any_fused = false;
            let mut any_pool = false;
            let mut any_subject = false;
            let mut any_rerank_top = false;
            let mut any_selected = false;
            let mut any_delivered = false;
            for acceptable in &fact.acceptable {
                let eligible = mem_core::store::passage_eligible_in_store(&store, acceptable, &projects, &as_of, "").expect("evaluator-side eligibility check");
                let attr = attribute_passage(acceptable, &funnel, top_k, eligible);
                any_lexical |= attr.lexical_rank.is_some();
                any_dense |= attr.dense_rank.is_some();
                any_fused |= attr.fused_rank.is_some();
                any_pool |= attr.pool_rank.is_some();
                any_subject |= funnel.subject_filtered_ids.iter().any(|id| id == acceptable);
                any_rerank_top |= attr.rerank_rank.is_some_and(|r| r <= top_k);
                any_selected |= attr.selected_rank.is_some();
                any_delivered |= attr.delivered_rank.is_some();
                stages.push(attr.drop_stage);
                passage_rows.push(json!(attr));
            }
            let fact_stage = best_fact_drop_stage(stages);
            *drop_histogram.get_mut(stage_key(fact_stage)).expect("histogram key") += 1;
            for (present, key) in [
                (any_lexical, "recall_at_lexical"),
                (any_dense, "recall_at_dense"),
                (any_fused, "recall_at_fused_pre_truncate"),
                (any_pool, "recall_at_pool"),
                (any_subject, "recall_at_subject_filtered"),
                (any_rerank_top, "recall_at_rerank_top_k"),
                (any_selected, "recall_at_selected"),
                (any_delivered, "recall_at_delivered"),
            ] {
                if present {
                    *recall_counts.get_mut(key).expect("recall key") += 1;
                }
            }
            fact_rows.push(json!({
                "fact": fact.fact,
                "drop_stage": fact_stage,
                "passages": passage_rows,
            }));
        }
        question_rows.push(json!({
            "id": q.id,
            "question": q.question,
            "status": resp.status,
            "expected_status": q.expected_status,
            "intent": format!("{:?}", dbg.intent),
            "execution": execution,
            "funnel_stage_counts": funnel_counts(Some(&funnel)),
            "profile": snap,
            "facts": fact_rows,
        }));
    }

    if let Some(out_path) = &options.json_out {
        let denom = total_facts.max(1) as f64;
        let mut recall_json = serde_json::Map::new();
        for (name, count) in &recall_counts {
            recall_json.insert(name.to_string(), json!({"count": count, "rate": *count as f64 / denom}));
        }
        let mut histogram_json = serde_json::Map::new();
        for name in stage_names {
            histogram_json.insert(name.to_string(), json!(drop_histogram.get(name).copied().unwrap_or(0)));
        }
        let avg = avg_profile(&total_profile, key.questions.len());
        let report = json!({
            "version": "probe-funnel.v1",
            "metadata": {
                "mode": if options.adaptive { "adaptive" } else { "legacy" },
                "top_k": top_k,
                "soft": options.soft,
                "as_of": as_of,
                "max_tier": options.adaptive.then(|| options.max_tier.as_str()),
                "embedder_status": mem_core::embed::status_summary(),
                "reranker_status": mem_core::rerank::status_summary(),
                "qa_verifier_status": mem_core::qa_verify::status_summary(),
            },
            "summary": {
                "questions": key.questions.len(),
                "answerable": answerable,
                "unanswerable": unanswerable,
                "total_required_facts": total_facts,
                "recall": Value::Object(recall_json),
                "drop_stage_histogram": Value::Object(histogram_json),
                "stage_timing": {
                    "total": total_profile,
                    "per_query_average": avg,
                },
                "peak_rss_kib": mem_core::profiling::peak_rss_kib(),
            },
            "questions": question_rows,
        });
        if let Some(parent) = std::path::Path::new(out_path).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).expect("create probe report directory");
            }
        }
        std::fs::write(out_path, serde_json::to_string_pretty(&report).expect("serialize probe report")).expect("write probe report");
    }
    0
}

#[cfg(test)]
mod tests {
    #[test]
    fn unicode_truncation_never_splits_a_character() {
        let s = "é".repeat(120);
        let out = super::truncate_chars(&s, 110);
        assert_eq!(out.chars().count(), 111);
        assert!(out.ends_with('…'));
        let mixed = format!("{}Japanese sentences stay valid", "a".repeat(109));
        let _ = super::truncate_chars(&mixed, 110);
    }
}
