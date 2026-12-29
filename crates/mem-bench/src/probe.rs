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
    total.rerank_fast_pairs += s.rerank_fast_pairs;
    total.rerank_precise_pairs += s.rerank_precise_pairs;
    total.rerank_late_window_pairs += s.rerank_late_window_pairs;
    total.rerank_backfill_rows += s.rerank_backfill_rows;
    total.qa_windows_scored += s.qa_windows_scored;
}

/// Per-query averages are floating point — integer division of counters
/// silently floors sub-query work to zero, hiding honest sub-unit cost.
fn avg_profile_json(total: &ProfileSnapshot, n: usize) -> Value {
    let d = (n.max(1)) as f64;
    json!({
        "fetch_fts_dense_ms": total.fetch_fts_dense_ms / d,
        "rerank_base_ms": total.rerank_base_ms / d,
        "rerank_late_window_ms": total.rerank_late_window_ms / d,
        "rerank_batches": total.rerank_batches as f64 / d,
        "rerank_candidates": total.rerank_candidates as f64 / d,
        "rerank_long_passages": total.rerank_long_passages as f64 / d,
        "rerank_late_windows": total.rerank_late_windows as f64 / d,
        "rerank_scored_pairs": total.rerank_scored_pairs as f64 / d,
        "rerank_fast_pairs": total.rerank_fast_pairs as f64 / d,
        "rerank_precise_pairs": total.rerank_precise_pairs as f64 / d,
        "rerank_late_window_pairs": total.rerank_late_window_pairs as f64 / d,
        "rerank_backfill_rows": total.rerank_backfill_rows as f64 / d,
        "qa_verify_ms": total.qa_verify_ms / d,
        "qa_verifier_calls": total.qa_verifier_calls as f64 / d,
        "qa_windows_scored": total.qa_windows_scored as f64 / d,
        "facts_embed_ms": total.facts_embed_ms / d,
        "facts_rerank_ms": total.facts_rerank_ms / d,
        "facts_rerank_candidates": total.facts_rerank_candidates as f64 / d,
        "embed_query_ms": total.embed_query_ms / d,
        "embed_query_calls": total.embed_query_calls as f64 / d,
        "embed_doc_ms": total.embed_doc_ms / d,
        "embed_doc_batches": total.embed_doc_batches as f64 / d,
        "embed_doc_texts": total.embed_doc_texts as f64 / d,
        "eligibility_ms": total.eligibility_ms / d,
        "lexical_bm25_ms": total.lexical_bm25_ms / d,
        "dense_scan_ms": total.dense_scan_ms / d,
        "fusion_ms": total.fusion_ms / d,
        "graph_expand_ms": total.graph_expand_ms / d,
        "selection_ms": total.selection_ms / d,
        "acceptance_ms": total.acceptance_ms / d,
    })
}

/// Conditional stage recall: `rate` uses the overall fact denominator for
/// cross-stage comparability, while `rate_when_ran` isolates the stage's own
/// execution denominator — and is null (not 0.0) when the stage never ran
/// for any query, because 0.0 would impersonate a genuine total miss on a
/// stage that genuinely executed.
fn conditional_recall_entry(count: usize, applicable: usize, denom: f64) -> Value {
    json!({
        "count": count,
        "applicable": applicable,
        "rate": count as f64 / denom,
        "rate_when_ran": if applicable > 0 { Some(count as f64 / applicable as f64) } else { None },
    })
}

/// Profiling is process-global; a probe that forgets to reset it silently
/// inflates every later measurement in the same process. The guard resets
/// on any exit path, including early returns.
struct ProfilingGuard;

impl Drop for ProfilingGuard {
    fn drop(&mut self) {
        profiling::set_enabled(false);
    }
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
            "l4_discovery_ran": f.l4_discovery_ran,
            "l4_discovered": f.l4_discovered_ids.len(),
            "l4_bridge": f.l4_bridge_ids.len(),
            "fused_pre_truncate": f.fused_pre_truncate_ids.len(),
            "pool": f.pool_ids.len(),
            "subject_filtered": f.subject_filtered_ids.len(),
            "reranked": f.reranked_ids.len(),
            "rerank_ran": f.rerank_ran,
            "dense_ran": f.dense_ran,
            "dense_execution": f.dense_execution,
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

/// Recall accounting shared between the probe loop and its regression
/// tests: applicability denominators derive strictly from the funnel's
/// typed execution flags — never from the presence or absence of results.
pub(crate) struct RecallTotals {
    pub counts: std::collections::BTreeMap<&'static str, usize>,
    pub dense_applicable: usize,
    pub rerank_applicable: usize,
    pub l4_applicable: usize,
}

impl RecallTotals {
    fn new() -> Self {
        RecallTotals {
            counts: [
                "recall_at_lexical",
                "recall_at_dense",
                "recall_at_l4_discovered",
                "recall_at_l4_admitted",
                "recall_at_fused_pre_truncate",
                "recall_at_pool",
                "recall_at_subject_filtered",
                "recall_at_rerank_top_k",
                "recall_at_selected",
                "recall_at_delivered",
            ].into_iter().map(|k| (k, 0usize)).collect(),
            dense_applicable: 0,
            rerank_applicable: 0,
            l4_applicable: 0,
        }
    }

    /// Conditional denominators: a stage's facts count only when that stage
    /// genuinely executed for their query. For L4 the typed discovery flag
    /// is the truth — a round that ran and found zero bridges still ran.
    fn observe_query(&mut self, funnel: &mem_core::search::RetrievalFunnel, fact_count: usize) {
        if funnel.dense_ran {
            self.dense_applicable += fact_count;
        }
        if funnel.rerank_ran {
            self.rerank_applicable += fact_count;
        }
        if funnel.l4_discovery_ran {
            self.l4_applicable += fact_count;
        }
    }

    fn observe_fact_flags(&mut self, flags: &[(&'static str, bool)]) {
        for (key, present) in flags {
            if *present {
                *self.counts.get_mut(key).expect("recall key") += 1;
            }
        }
    }
}

pub(crate) struct FactAccount {
    pub stage: mem_core::search::DropStage,
    pub flags: Vec<(&'static str, bool)>,
    pub passage_rows: Vec<Value>,
}

/// Per-fact funnel attribution across every acceptable passage: the exact
/// presence flags the recall histogram consumes, plus the best-surviving
/// drop stage. Extracted so the conditional-recall regression tests drive
/// the production accounting code rather than a copy of it.
pub(crate) fn account_fact(
    acceptables: &[String],
    funnel: &mem_core::search::RetrievalFunnel,
    top_k: usize,
    eligible: &dyn Fn(&str) -> bool,
) -> FactAccount {
    use mem_core::search::attribute_passage;
    let mut any_lexical = false;
    let mut any_dense = false;
    let mut any_l4_discovered = false;
    let mut any_l4_admitted = false;
    let mut any_fused = false;
    let mut any_pool = false;
    let mut any_subject = false;
    let mut any_rerank_top = false;
    let mut any_selected = false;
    let mut any_delivered = false;
    let mut stages = Vec::new();
    let mut passage_rows = Vec::new();
    for acceptable in acceptables {
        let attr = attribute_passage(acceptable, funnel, top_k, eligible(acceptable));
        any_lexical |= attr.lexical_rank.is_some();
        any_dense |= attr.dense_rank.is_some();
        any_l4_discovered |= attr.in_l4_discovered;
        any_l4_admitted |= attr.in_l4_bridge;
        any_fused |= attr.fused_rank.is_some();
        any_pool |= attr.pool_rank.is_some();
        any_subject |= funnel.subject_filtered_ids.iter().any(|id| id == acceptable);
        any_rerank_top |= attr.rerank_rank.is_some_and(|r| r <= top_k);
        any_selected |= attr.selected_rank.is_some();
        any_delivered |= attr.delivered_rank.is_some();
        stages.push(attr.drop_stage);
        passage_rows.push(json!(attr));
    }
    let stage = mem_core::search::best_fact_drop_stage(stages);
    FactAccount {
        stage,
        flags: vec![
            ("recall_at_lexical", any_lexical),
            ("recall_at_dense", any_dense),
            ("recall_at_l4_discovered", any_l4_discovered),
            ("recall_at_l4_admitted", any_l4_admitted),
            ("recall_at_fused_pre_truncate", any_fused),
            ("recall_at_pool", any_pool),
            ("recall_at_subject_filtered", any_subject),
            ("recall_at_rerank_top_k", any_rerank_top),
            ("recall_at_selected", any_selected),
            ("recall_at_delivered", any_delivered),
        ],
        passage_rows,
    }
}

pub(crate) fn probe_with_options(questions_path: &str, corpus_dir: &str, options: &ProbeOptions) -> i32 {
    use mem_core::search::{search_debug_full, RetrievalConfig, DropStage};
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
    let _profiling_guard = ProfilingGuard;
    println!("qb-mode quantity_binding={} transition_check={}", cfg.quantity_binding, cfg.transition_check);

    // Evaluator-side eligibility is computed once for the whole key instead
    // of recomputing the full temporal analysis per acceptable passage —
    // the scan is per-corpus state, not per-passage state.
    let mut all_acceptable: Vec<String> = Vec::new();
    for q in &key.questions {
        for fact in &q.required_facts {
            for a in &fact.acceptable {
                if !all_acceptable.contains(a) {
                    all_acceptable.push(a.clone());
                }
            }
        }
    }
    let eligibility_map = mem_core::store::passages_eligibility_in_store(&store, &all_acceptable, &projects, &as_of, "").expect("evaluator-side eligibility scan");

    let mut question_rows = Vec::new();
    let mut total_profile = ProfileSnapshot::default();
    let mut drop_histogram: std::collections::BTreeMap<&'static str, usize> = [
        ("delivered", 0),
        ("dropped_at_acceptance", 0),
        ("dropped_at_selection", 0),
        ("dropped_at_rerank", 0),
        ("dropped_at_subject_filter", 0),
        ("dropped_at_fusion", 0),
        ("dropped_at_bridge_admission", 0),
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
        "dropped_at_bridge_admission",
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
        DropStage::DroppedAtBridgeAdmission => "dropped_at_bridge_admission",
        DropStage::MissedRecall => "missed_recall",
        DropStage::IneligibleOrAbsent => "ineligible_or_absent",
    };
    let mut totals = RecallTotals::new();
    let mut total_facts = 0usize;
    let mut answerable = 0usize;
    let mut unanswerable = 0usize;
    // Stage applicability: facts only count toward a conditional stage's
    // denominator when that stage genuinely ran for their query, so an
    // adaptive L0/L1 early exit or a skipped dense scan can never look
    // like a reranker/dense drop.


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
        totals.observe_query(&funnel, q.required_facts.len());
        let mut fact_rows = Vec::new();
        for fact in &q.required_facts {
            total_facts += 1;
            let eligibility = |pid: &str| eligibility_map.get(pid).copied().unwrap_or(false);
            let account = account_fact(&fact.acceptable, &funnel, top_k, &eligibility);
            *drop_histogram.get_mut(stage_key(account.stage)).expect("histogram key") += 1;
            totals.observe_fact_flags(&account.flags);
            fact_rows.push(json!({
                "fact": fact.fact,
                "drop_stage": account.stage,
                "passages": account.passage_rows,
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
        for (name, count) in &totals.counts {
            let entry = match *name {
                "recall_at_dense" => conditional_recall_entry(*count, totals.dense_applicable, denom),
                "recall_at_rerank_top_k" => conditional_recall_entry(*count, totals.rerank_applicable, denom),
                "recall_at_l4_discovered" | "recall_at_l4_admitted" => conditional_recall_entry(*count, totals.l4_applicable, denom),
                _ => json!({"count": count, "rate": *count as f64 / denom}),
            };
            recall_json.insert(name.to_string(), entry);
        }
        let mut histogram_json = serde_json::Map::new();
        for name in stage_names {
            histogram_json.insert(name.to_string(), json!(drop_histogram.get(name).copied().unwrap_or(0)));
        }
        let avg = avg_profile_json(&total_profile, key.questions.len());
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
    /// Integer counters must average as floating point: two queries with two
    /// total calls mean 1.0 per query, and odd divisions must not floor.
    #[test]
    fn per_query_average_is_float_division() {
        let total = mem_core::profiling::ProfileSnapshot {
            embed_query_calls: 2,
            rerank_scored_pairs: 5,
            qa_windows_scored: 3,
            embed_doc_batches: 1,
            ..mem_core::profiling::ProfileSnapshot::default()
        };
        let avg = super::avg_profile_json(&total, 2);
        assert_eq!(avg["embed_query_calls"].as_f64(), Some(1.0), "2 calls / 2 queries = 1.0 exactly, not the integer total");
        assert_eq!(avg["rerank_scored_pairs"].as_f64(), Some(2.5), "5 pairs / 2 queries = 2.5, never floored to 2");
        assert_eq!(avg["qa_windows_scored"].as_f64(), Some(1.5));
        assert_eq!(avg["embed_doc_batches"].as_f64(), Some(0.5));
        // Zero questions must not divide by zero.
        let zero = super::avg_profile_json(&total, 0);
        assert!(zero["embed_query_calls"].as_f64().unwrap().is_finite());
    }

    /// Zero-applicable conditional recall must emit null rate_when_ran —
    /// never 0.0, which would impersonate a genuine miss.
    #[test]
    fn conditional_recall_null_when_never_applicable() {
        let entry = super::conditional_recall_entry(0, 0, 4.0);
        assert!(entry["rate_when_ran"].is_null(), "never-ran stage has no meaningful rate: {entry}");
        assert_eq!(entry["applicable"].as_u64(), Some(0));
        assert_eq!(entry["rate"].as_f64(), Some(0.0), "overall rate still uses the shared denominator");
        let ran = super::conditional_recall_entry(1, 2, 4.0);
        assert_eq!(ran["rate_when_ran"].as_f64(), Some(0.5));
    }

    /// Profiling is process-global: the guard must reset enablement even
    /// when the protected scope exits early, so a probe run can never leak
    /// enabled profiling into whatever runs next in the same process.
    #[test]
    fn profiling_guard_resets_enablement_on_drop() {
        mem_core::profiling::set_enabled(false);
        {
            mem_core::profiling::set_enabled(true);
            let _guard = super::ProfilingGuard;
            assert!(mem_core::profiling::enabled());
        }
        assert!(!mem_core::profiling::enabled(), "guard drop resets profiling even on scope exit");
    }

    /// F10: two queries both reach L4 — one discovers a bridge carrying
    /// its fact, the other executes discovery and finds nothing. Because
    /// applicability derives from `l4_discovery_ran` rather than the
    /// discovery set being non-empty, the denominator is 2 and
    /// rate_when_ran is 0.5 — NOT the inflated 1.0 the old
    /// non-empty-discovered heuristic produced.
    #[test]
    fn l4_applicability_counts_zero_bridge_rounds_via_production_accounting() {
        use mem_core::search::RetrievalFunnel;

        let funnel_with_bridge = RetrievalFunnel {
            l4_discovery_ran: true,
            l4_discovered_ids: vec!["bridge-passage".to_string()],
            l4_bridge_ids: vec!["bridge-passage".to_string()],
            ..Default::default()
        };

        // discovery genuinely executed and found nothing — empty sets.
        let funnel_zero_bridges = RetrievalFunnel {
            l4_discovery_ran: true,
            ..Default::default()
        };

        let eligible = |_pid: &str| true;
        let mut totals = super::RecallTotals::new();
        // Query A: one fact, acceptable passage discovered at L4.
        totals.observe_query(&funnel_with_bridge, 1);
        let account_a = super::account_fact(&["bridge-passage".to_string()], &funnel_with_bridge, 3, &eligible);
        assert!(account_a.flags.iter().any(|(k, present)| *k == "recall_at_l4_discovered" && *present));
        totals.observe_fact_flags(&account_a.flags);
        // Query B: one fact whose acceptable passage is nowhere — L4 ran,
        // found zero bridges, so the fact is an honest miss IN the denominator.
        totals.observe_query(&funnel_zero_bridges, 1);
        let account_b = super::account_fact(&["unretrieved-passage".to_string()], &funnel_zero_bridges, 3, &eligible);
        assert!(!account_b.flags.iter().any(|(k, present)| *k == "recall_at_l4_discovered" && *present));
        totals.observe_fact_flags(&account_b.flags);

        assert_eq!(totals.l4_applicable, 2, "both facts applicable: both L4 rounds genuinely ran");
        let discovered = totals.counts["recall_at_l4_discovered"];
        assert_eq!(discovered, 1);
        let entry = super::conditional_recall_entry(discovered, totals.l4_applicable, 2.0);
        assert_eq!(entry["applicable"].as_u64(), Some(2));
        assert!((entry["rate_when_ran"].as_f64().unwrap() - 0.5).abs() < 1e-9, "0.5 not the inflated 1.0: {entry}");
        assert!((entry["rate"].as_f64().unwrap() - 0.5).abs() < 1e-9);

        // Control: had the zero-bridge round NOT been typed as ran (the old
        // mis-measurement), applicability collapses to 1 and the rate lies at 1.0.
        let funnel_not_run = RetrievalFunnel::default();
        let mut totals_old = super::RecallTotals::new();
        totals_old.observe_query(&funnel_with_bridge, 1);
        totals_old.observe_fact_flags(&account_a.flags);
        totals_old.observe_query(&funnel_not_run, 1);
        assert_eq!(totals_old.l4_applicable, 1);
        let entry_old = super::conditional_recall_entry(1, totals_old.l4_applicable, 2.0);
        assert!((entry_old["rate_when_ran"].as_f64().unwrap() - 1.0).abs() < 1e-9);
    }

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
