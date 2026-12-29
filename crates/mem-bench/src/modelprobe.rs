//! Offline zero-LLM model probe & calibration harness (`mem-bench model-probe`).
//!
//! Measures the active embedder's geometry on a fixed synthetic, domain-neutral
//! probe set — paraphrase-positive pairs with zero keyword overlap versus
//! same-entity unrelated trivia pairs, plus the six intent-prototype
//! separation margins and CPU latency — and emits a `model-probe.v1` JSON
//! summary with suggested mem_model.json calibration values. Zero network,
//! zero LLM calls, deterministic input set.

use serde_json::{json, Value};
use std::time::Instant;

/// Paraphrase-positive pairs: the fact text restates the answer with NO
/// content-word overlap beyond the shared subject entity — exactly the
/// retrieval situation the strict dense floor exists to admit.
const POSITIVE_PAIRS: &[(&str, &str)] = &[
    ("Where does Alice live?", "Alice resides in the French capital."),
    ("What does Alice do for work?", "Alice is employed as a pastry chef."),
    ("Which instrument does Alice play?", "Alice performs on the violin."),
    ("What is Alice's favorite drink?", "Alice adores mint tea in the morning."),
    ("Where did Alice study?", "Alice attended university in Heidelberg."),
    ("What kind of art does Alice enjoy?", "Alice is fond of impressionist painting."),
];

/// Same-entity unrelated trivia: shares the subject token but carries zero
/// relevance to the query — the distribution the floor must reject.
const TRIVIA_PAIRS: &[(&str, &str)] = &[
    ("Where does Alice live?", "Alice went camping in the mountains last weekend."),
    ("What does Alice do for work?", "Alice renewed the spreadsheet software license."),
    ("Which instrument does Alice play?", "Alice visited the dentist on Tuesday."),
    ("What is Alice's favorite drink?", "Alice bought a birthday gift for her sister."),
    ("Where did Alice study?", "Alice keeps a small herb garden on the balcony."),
    ("What kind of art does Alice enjoy?", "Alice assembled the new bookshelf in an hour."),
];

fn mean_normalized(vectors: &[Vec<f32>]) -> Option<Vec<f32>> {
    let dim = vectors.first()?.len();
    if dim == 0 || vectors.iter().any(|v| v.len() != dim) {
        return None;
    }
    let mut out = vec![0.0f32; dim];
    for v in vectors {
        for (o, x) in out.iter_mut().zip(v.iter()) {
            *o += *x / vectors.len() as f32;
        }
    }
    let norm = out.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm <= f32::EPSILON {
        return None;
    }
    for x in &mut out {
        *x /= norm;
    }
    Some(out)
}

fn cosines(pairs: &[(&str, &str)], queries: &[Vec<f32>], docs: &[Vec<f32>], qi: &[usize], di: &[usize]) -> Vec<f64> {
    let mut out = Vec::new();
    for (k, _) in pairs.iter().enumerate() {
        let q = &queries[qi[k]];
        let d = &docs[di[k]];
        out.push(mem_core::embed::dot(q, d) as f64);
    }
    out
}


/// Leave-one-out intent-prototype evaluation, mirroring plan.rs semantics:
/// production compares a QUERY vector against full-family centroids, so the
/// honest probe scores each exemplar against its own family with itself
/// removed (including it would inflate self-similarity), against the single
/// centroid, and against the runner-up non-single family centroid.
struct LooFamilyMetrics {
    mean_self_cosine: f64,
    mean_margin_vs_single: f64,
    mean_separation_vs_runner_up: f64,
    top1_accuracy: f64,
}

struct LooProbe {
    families: Vec<LooFamilyMetrics>,
    overall_accuracy: f64,
    median_positive_margin: Option<f64>,
    min_positive_separation: Option<f64>,
}

fn loo_intent_probe(families: &[Vec<Vec<f32>>]) -> Option<LooProbe> {
    if families.len() < 2 || families.iter().any(|f| f.len() < 2) {
        return None;
    }
    let centroids: Vec<Vec<f32>> = families.iter().map(|f| mean_normalized(f)).collect::<Option<Vec<_>>>()?;
    let mut per_family = Vec::new();
    let mut margins_all = Vec::new();
    let mut separations_all = Vec::new();
    let mut correct = 0usize;
    let mut total = 0usize;
    for (idx, family) in families.iter().enumerate().skip(1) {
        let mut self_sims = Vec::new();
        let mut margins = Vec::new();
        let mut seps = Vec::new();
        let mut hits = 0usize;
        for (k, q) in family.iter().enumerate() {
            let rest: Vec<Vec<f32>> = family.iter().enumerate().filter(|(j, _)| *j != k).map(|(_, v)| v.clone()).collect();
            let own_loo = mean_normalized(&rest)?;
            let self_sim = mem_core::embed::dot(q, &own_loo) as f64;
            let single_sim = mem_core::embed::dot(q, &centroids[0]) as f64;
            let mut runner_up = f64::NEG_INFINITY;
            for (j, c) in centroids.iter().enumerate().skip(1) {
                if j != idx {
                    runner_up = runner_up.max(mem_core::embed::dot(q, c) as f64);
                }
            }
            let margin = self_sim - single_sim;
            let separation = self_sim - runner_up;
            if self_sim > single_sim && self_sim > runner_up {
                hits += 1;
            }
            self_sims.push(self_sim);
            margins.push(margin);
            seps.push(separation);
            margins_all.push(margin);
            separations_all.push(separation);
        }
        correct += hits;
        total += family.len();
        let mean = |xs: &[f64]| xs.iter().sum::<f64>() / xs.len() as f64;
        per_family.push(LooFamilyMetrics {
            mean_self_cosine: mean(&self_sims),
            mean_margin_vs_single: mean(&margins),
            mean_separation_vs_runner_up: mean(&seps),
            top1_accuracy: hits as f64 / family.len() as f64,
        });
    }
    let mut positive_margins: Vec<f64> = margins_all.iter().cloned().filter(|m| *m > 0.0).collect();
    positive_margins.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median_positive_margin = if positive_margins.is_empty() {
        None
    } else {
        let mid = positive_margins.len() / 2;
        Some(if positive_margins.len() % 2 == 1 {
            positive_margins[mid]
        } else {
            (positive_margins[mid - 1] + positive_margins[mid]) / 2.0
        })
    };
    let min_positive_separation = separations_all.iter().cloned().filter(|s| *s > 0.0).fold(None, |acc, s| Some(acc.map_or(s, |a: f64| a.min(s))));
    Some(LooProbe {
        families: per_family,
        overall_accuracy: if total == 0 { 0.0 } else { correct as f64 / total as f64 },
        median_positive_margin,
        min_positive_separation,
    })
}


/// Min/mean/max summary plus the separation-band verdict shared by the
/// reranker and QA verifier probes. Kept pure for deterministic unit tests:
/// any non-finite input is a hard error because a NaN or infinite logit
/// means the model artifact is broken, not merely weak.
pub(crate) struct SeparationSummary {
    pub pos_min: f64,
    pub pos_mean: f64,
    pub pos_max: f64,
    pub neg_min: f64,
    pub neg_mean: f64,
    pub neg_max: f64,
    pub positive_minus_negative_gap: f64,
    pub clean_separation: bool,
}

pub(crate) fn summarize_separation(positive: &[f64], negative: &[f64]) -> Result<SeparationSummary, String> {
    if positive.is_empty() || negative.is_empty() {
        return Err("empty positive or negative sample".to_string());
    }
    for v in positive.iter().chain(negative.iter()) {
        if !v.is_finite() {
            return Err(format!("non-finite value {v}"));
        }
    }
    let stats = |xs: &[f64]| {
        let min = xs.iter().cloned().fold(f64::INFINITY, f64::min);
        let max = xs.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        let mean = xs.iter().sum::<f64>() / xs.len() as f64;
        (min, mean, max)
    };
    let (pos_min, pos_mean, pos_max) = stats(positive);
    let (neg_min, neg_mean, neg_max) = stats(negative);
    let gap = pos_min - neg_max;
    Ok(SeparationSummary {
        pos_min,
        pos_mean,
        pos_max,
        neg_min,
        neg_mean,
        neg_max,
        positive_minus_negative_gap: gap,
        clean_separation: gap > 0.0,
    })
}

/// Cross-encoder probe: the same six positive/trivia pairs used for the
/// embedder geometry — they already share the subject entity Alice, which is
/// exactly the hard-negative distribution a reranker must reject.
/// Every timed/warm-up inference call in this probe is validated, never
/// discarded: a latency number measured over a failing or degenerate batch
/// is not evidence of anything. Cardinality is exact, every value must be
/// finite, and embeddings must be unit-valid — a violation fails the probe
/// loudly instead of publishing a meaningless millisecond figure.
fn checked_score_batch(q: &str, passages: &[String]) -> Result<Vec<f32>, String> {
    let scores = mem_core::rerank::score_batch(q, passages)
        .ok_or_else(|| "reranker scoring returned None during latency probe".to_string())?;
    if scores.len() != passages.len() {
        return Err(format!("reranker returned {} scores for {} passages during latency probe", scores.len(), passages.len()));
    }
    if scores.iter().any(|v| !v.is_finite()) {
        return Err("reranker returned non-finite scores during latency probe".to_string());
    }
    Ok(scores)
}

fn checked_verify_pair(q: &str, passage: &str) -> Result<mem_core::qa_verify::QaVerdict, String> {
    let verdict = mem_core::qa_verify::verify_pair(q, passage)
        .ok_or_else(|| "QA verifier returned None during latency probe".to_string())?;
    if !verdict.margin.is_finite() || !verdict.null_score.is_finite() || !verdict.best_span_score.is_finite() {
        return Err("QA verifier returned non-finite scores during latency probe".to_string());
    }
    Ok(verdict)
}

fn checked_embed_query(q: &str) -> Result<Vec<f32>, String> {
    let vector = mem_core::embed::embed_query(q)
        .ok_or_else(|| "embedder query embedding returned None during latency probe".to_string())?;
    if !mem_core::embed::is_valid_unit_vector(&vector) {
        return Err("embedder returned a non-unit or non-finite query vector during latency probe".to_string());
    }
    Ok(vector)
}

fn checked_embed_batch(texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
    let vectors = mem_core::embed::embed_batch(texts)
        .ok_or_else(|| "embedder batch embedding returned None during latency probe".to_string())?;
    if vectors.len() != texts.len() {
        return Err(format!("embedder returned {} vectors for {} texts during latency probe", vectors.len(), texts.len()));
    }
    if vectors.iter().any(|v| !mem_core::embed::is_valid_unit_vector(v)) {
        return Err("embedder returned non-unit or non-finite batch vectors during latency probe".to_string());
    }
    Ok(vectors)
}

fn probe_reranker() -> Result<Value, String> {
    if !mem_core::rerank::available() {
        return Ok(json!({"available": false}));
    }
    let mut pos_logits = Vec::new();
    let mut neg_logits = Vec::new();
    for (i, (q, pos_passage)) in POSITIVE_PAIRS.iter().enumerate() {
        let neg_passage = TRIVIA_PAIRS[i].1;
        let candidates = vec![pos_passage.to_string(), neg_passage.to_string()];
        let scores = mem_core::rerank::score_batch(q, &candidates).ok_or_else(|| "reranker scoring returned None".to_string())?;
        if scores.len() != 2 {
            return Err(format!("reranker returned {} scores for 2 candidates", scores.len()));
        }
        pos_logits.push(scores[0] as f64);
        neg_logits.push(scores[1] as f64);
    }
    let summary = summarize_separation(&pos_logits, &neg_logits)?;
    // CPU latency after warm-up: one pair, then a 16-passage batch.
    let warm_q = POSITIVE_PAIRS[0].0;
    let warm_p = vec![POSITIVE_PAIRS[0].1.to_string()];
    checked_score_batch(warm_q, &warm_p)?;
    let t0 = Instant::now();
    let reps = 5;
    for _ in 0..reps {
        checked_score_batch(warm_q, &warm_p)?;
    }
    let single_pair_ms = t0.elapsed().as_secs_f64() * 1000.0 / reps as f64;
    let batch: Vec<String> = (0..16).map(|i| format!("Synthetic reranker calibration passage number {i} about neutral everyday topics.")).collect();
    checked_score_batch(warm_q, &batch)?;
    let t1 = Instant::now();
    checked_score_batch(warm_q, &batch)?;
    let batch16_ms = t1.elapsed().as_secs_f64() * 1000.0;
    // Identity and parameters come from the loaded instance's immutable
    // load-time state — re-reading the directory here would report post-load
    // file edits that the running model never saw.
    Ok(json!({
        "available": true,
        "bundle_hash": mem_core::rerank::model_hash(),
        "manifest": mem_core::rerank::active_manifest_params(),
        "positive_logits": { "values": pos_logits, "min": summary.pos_min, "mean": summary.pos_mean, "max": summary.pos_max },
        "hard_negative_logits": { "values": neg_logits, "min": summary.neg_min, "mean": summary.neg_mean, "max": summary.neg_max },
        "separation_band": {
            "positive_minus_negative_gap": summary.positive_minus_negative_gap,
            "clean_separation": summary.clean_separation,
        },
        "latency": { "single_pair_ms": single_pair_ms, "batch16_ms": batch16_ms },
    }))
}

/// Answerable extractive pairs: the passage states the answer verbatim, so a
/// healthy SQuAD verifier returns a positive margin and a non-empty span.
const QA_ANSWERABLE: &[(&str, &str)] = &[
    ("Where does Alice live?", "Alice lives in Paris, the French capital."),
    ("What does Alice do for work?", "Alice works as a pastry chef in a small bakery."),
    ("Which instrument does Alice play?", "Alice plays the violin in a string quartet."),
    ("What is Alice's favorite drink?", "Alice's favorite drink is mint tea."),
    ("Where did Alice study?", "Alice studied at the university in Heidelberg."),
];

/// Unanswerable pairs sharing the subject entity: the passage is about Alice
/// but carries zero answer content, so the margin should collapse below the
/// answerable distribution.
const QA_UNANSWERABLE: &[(&str, &str)] = &[
    ("Where does Alice live?", "Alice went camping in the mountains last weekend."),
    ("What does Alice do for work?", "Alice renewed the spreadsheet software license."),
    ("Which instrument does Alice play?", "Alice visited the dentist on Tuesday."),
    ("What is Alice's favorite drink?", "Alice bought a birthday gift for her sister."),
    ("Where did Alice study?", "Alice keeps a small herb garden on the balcony."),
];

fn probe_qa_verifier() -> Result<Value, String> {
    if !mem_core::qa_verify::available() {
        return Ok(json!({"available": false}));
    }
    let mut answerable_margins = Vec::new();
    let mut unanswerable_margins = Vec::new();
    let mut non_empty_spans = 0usize;
    for (q, passage) in QA_ANSWERABLE {
        let verdict = mem_core::qa_verify::verify_pair(q, passage).ok_or_else(|| "QA verifier returned None".to_string())?;
        answerable_margins.push(verdict.margin as f64);
        if !verdict.span.trim().is_empty() {
            non_empty_spans += 1;
        }
    }
    for (q, passage) in QA_UNANSWERABLE {
        let verdict = mem_core::qa_verify::verify_pair(q, passage).ok_or_else(|| "QA verifier returned None".to_string())?;
        unanswerable_margins.push(verdict.margin as f64);
    }
    let summary = summarize_separation(&answerable_margins, &unanswerable_margins)?;
    // CPU latency after warm-up: one pair, then the production top-3 shape.
    let (wq, wp) = QA_ANSWERABLE[0];
    checked_verify_pair(wq, wp)?;
    let t0 = Instant::now();
    let reps = 5;
    for _ in 0..reps {
        checked_verify_pair(wq, wp)?;
    }
    let single_pair_ms = t0.elapsed().as_secs_f64() * 1000.0 / reps as f64;
    let top3: Vec<(&str, &str)> = QA_ANSWERABLE.iter().take(3).cloned().collect();
    for (q, p) in &top3 {
        checked_verify_pair(q, p)?;
    }
    let t1 = Instant::now();
    for (q, p) in &top3 {
        checked_verify_pair(q, p)?;
    }
    let top3_ms = t1.elapsed().as_secs_f64() * 1000.0;
    let calibration = mem_core::qa_verify::active_calibration();
    // Same immutable load-time sourcing as the reranker section.
    Ok(json!({
        "available": true,
        "bundle_hash": mem_core::qa_verify::model_hash(),
        "manifest": mem_core::qa_verify::active_manifest_params(),
        "calibration": {
            "unanswerable_threshold": calibration.unanswerable_threshold,
            "supported_margin": calibration.supported_margin,
            "early_exit_margin": calibration.early_exit_margin,
        },
        "answerable_margins": { "values": answerable_margins, "min": summary.pos_min, "mean": summary.pos_mean, "max": summary.pos_max },
        "unanswerable_margins": { "values": unanswerable_margins, "min": summary.neg_min, "mean": summary.neg_mean, "max": summary.neg_max },
        "separation_band": {
            "answerable_minus_unanswerable_gap": summary.positive_minus_negative_gap,
            "clean_separation": summary.clean_separation,
        },
        "answerable_non_empty_spans": non_empty_spans,
        "answerable_pair_count": QA_ANSWERABLE.len(),
        "latency": { "single_pair_ms": single_pair_ms, "top3_ms": top3_ms },
    }))
}

pub fn run_model_probe() -> i32 {
    let embedder_status = mem_core::embed::status_summary();
    let reranker_status = mem_core::rerank::status_summary();
    let qa_verifier_status = mem_core::qa_verify::status_summary();
    eprintln!("{embedder_status}");
    eprintln!("{reranker_status}");
    eprintln!("{qa_verifier_status}");
    // Reranker and QA probes are independent of the embedder: an operator
    // swapping only the cross-encoder still gets certified numbers for it.
    let reranker_section = match probe_reranker() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("model-probe: reranker probe failed loudly: {e}");
            return 1;
        }
    };
    let qa_section = match probe_qa_verifier() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("model-probe: qa verifier probe failed loudly: {e}");
            return 1;
        }
    };
    if !mem_core::embed::available() {
        let process_section = json!({"peak_rss_kib": mem_core::profiling::peak_rss_kib()});
        let out = json!({
            "version": "model-probe.v1",
            "status": "embedder_unavailable",
            "embedder_status": embedder_status,
            "reranker_status": reranker_status,
            "qa_verifier_status": qa_verifier_status,
            "reranker": reranker_section,
            "qa_verifier": qa_section,
            "process": process_section,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
        return 0;
    }

    // ---- Probe 1: positive paraphrase vs same-entity trivia cosines ----
    // Queries embed in query space, fact-style texts in document space —
    // exactly the asymmetry production applies.
    let queries: Vec<String> = POSITIVE_PAIRS.iter().map(|(q, _)| q.to_string()).collect();
    let pos_docs: Vec<String> = POSITIVE_PAIRS.iter().map(|(_, d)| d.to_string()).collect();
    let triv_docs: Vec<String> = TRIVIA_PAIRS.iter().map(|(_, d)| d.to_string()).collect();
    let mut all_docs = pos_docs.clone();
    all_docs.extend(triv_docs.iter().cloned());
    let Some(qvecs) = mem_core::embed::embed_query_batch(&queries) else {
        eprintln!("model-probe: query embedding failed");
        return 1;
    };
    let Some(dvecs) = mem_core::embed::embed_batch(&all_docs) else {
        eprintln!("model-probe: document embedding failed");
        return 1;
    };
    // Geometry validation: every embedding must be a finite unit vector or
    // the cosines below are meaningless — never emit a calibration report
    // from broken geometry.
    for v in qvecs.iter().chain(dvecs.iter()) {
        if !mem_core::embed::is_valid_unit_vector(v) {
            eprintln!("model-probe: embedding failed unit-vector validation — model or manifest is broken");
            return 1;
        }
    }
    let n = POSITIVE_PAIRS.len();
    let qi: Vec<usize> = (0..n).collect();
    let pi: Vec<usize> = (0..n).collect();
    let ti: Vec<usize> = (n..2 * n).collect();
    let pos_cos = cosines(POSITIVE_PAIRS, &qvecs, &dvecs, &qi, &pi);
    let triv_cos = cosines(TRIVIA_PAIRS, &qvecs, &dvecs, &qi, &ti);
    let pos_min = pos_cos.iter().cloned().fold(f64::INFINITY, f64::min);
    let pos_max = pos_cos.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    let triv_min = triv_cos.iter().cloned().fold(f64::INFINITY, f64::min);
    let triv_max = triv_cos.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    let pos_mean = pos_cos.iter().sum::<f64>() / n as f64;
    let triv_mean = triv_cos.iter().sum::<f64>() / n as f64;
    for c in pos_cos.iter().chain(triv_cos.iter()) {
        if !c.is_finite() || !(-1.001..=1.001).contains(c) {
            eprintln!("model-probe: cosine {c} outside [-1, 1] — geometry is broken, refusing to emit calibration");
            return 1;
        }
    }

    // ---- Probe 2: intent-prototype separation margins ----
    let exemplars = mem_core::search::plan::intent_exemplars();
    let mut texts = Vec::with_capacity(30);
    for family in exemplars {
        texts.extend(family.iter().map(|s| s.to_string()));
    }
    let embedded = mem_core::embed::embed_query_batch(&texts);
    let mut intent_json = json!({"available": false});
    let mut median_positive_margin: Option<f64> = None;
    let mut min_positive_separation: Option<f64> = None;
    if let Some(vectors) = embedded {
        if vectors.len() == 30 {
            let families: Vec<Vec<Vec<f32>>> = (0..6).map(|f| vectors[f * 5..f * 5 + 5].to_vec()).collect();
            if let Some(probe) = loo_intent_probe(&families) {
                let names = ["single", "list_or_count", "multi_hop", "temporal", "current_state", "preference_inference"];
                let per_family: Vec<Value> = probe
                    .families
                    .iter()
                    .enumerate()
                    .map(|(i, m)| {
                        json!({
                            "intent": names[i + 1],
                            "mean_self_cosine": m.mean_self_cosine,
                            "mean_margin_vs_single": m.mean_margin_vs_single,
                            "mean_separation_vs_runner_up": m.mean_separation_vs_runner_up,
                            "top1_accuracy": m.top1_accuracy,
                        })
                    })
                    .collect();
                median_positive_margin = probe.median_positive_margin;
                min_positive_separation = probe.min_positive_separation;
                intent_json = json!({
                    "available": true,
                    "evaluation": "leave-one-out exemplar scoring against family centroids (production plan.rs semantics)",
                    "families": per_family,
                    "overall_accuracy": probe.overall_accuracy,
                    "median_positive_margin": probe.median_positive_margin,
                    "min_positive_separation": probe.min_positive_separation,
                });
            }
        }
    }

    // ---- Probe 3: CPU latency — single query and a 16-text batch ----
    let probe_query = "What is the calibration probe measuring today?".to_string();
    let batch_texts: Vec<String> = (0..16).map(|i| format!("Synthetic calibration document number {i} about neutral everyday topics.")).collect();
    let embedder_latency = || -> Result<(f64, f64), String> {
        // warm-up
        checked_embed_query(&probe_query)?;
        let t0 = Instant::now();
        let reps = 5;
        for _ in 0..reps {
            checked_embed_query(&probe_query)?;
        }
        let single_ms = t0.elapsed().as_secs_f64() * 1000.0 / reps as f64;
        checked_embed_batch(&batch_texts)?;
        let t1 = Instant::now();
        checked_embed_batch(&batch_texts)?;
        let batch16_ms = t1.elapsed().as_secs_f64() * 1000.0;
        Ok((single_ms, batch16_ms))
    };
    let (single_ms, batch16_ms) = match embedder_latency() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("model-probe: embedder latency probe failed loudly: {e}");
            return 1;
        }
    };

    // ---- Suggested calibration ----
    // Strict floor: midway between the strongest trivia and the weakest
    // positive — the same separation-band logic the frozen bge-small
    // thresholds encode — clamped into the legal manifest range. Broad sits
    // 0.05 below strict, mirroring the frozen 0.70/0.65 split.
    let mut suggested_strict = ((triv_max + pos_min) / 2.0).clamp(0.0, 1.0);
    if pos_min.partial_cmp(&triv_max) != Some(std::cmp::Ordering::Greater) {
        // No separation band: fall back to a conservative high floor and
        // say so rather than emit a threshold inside overlapping mass.
        suggested_strict = 0.70;
    }
    let suggested_broad = (suggested_strict - 0.05).max(0.0);
    let separation_band = pos_min.partial_cmp(&triv_max) == Some(std::cmp::Ordering::Greater);
    // Intent routing calibration derives from the leave-one-out margins:
    // the margin scale maps the median positive margin to a mid-range
    // routing weight (0.65), the minimum separation floor guards at half
    // the weakest positive runner-up separation. Both clamp into the legal
    // manifest ranges; absent positive evidence keeps the frozen defaults.
    let suggested_margin_scale = match median_positive_margin {
        Some(median) if median > 0.0 => (median / 0.65).clamp(0.01, 0.25),
        _ => 0.05,
    };
    let suggested_min_separation = match min_positive_separation {
        Some(minsep) if minsep > 0.0 => (minsep / 2.0).clamp(0.005, 0.10),
        _ => 0.01,
    };

    let dim = mem_core::embed::model_dim();
    let hash = mem_core::embed::model_hash();
    // Peak RSS is captured after every probe has executed — reranker, QA
    // verifier, embedder geometry, intent prototypes, and the latency loops
    // — so the certified memory ceiling is never an early-run underestimate.
    let process_section = json!({"peak_rss_kib": mem_core::profiling::peak_rss_kib()});
    let out: Value = json!({
        "version": "model-probe.v1",
        "status": "ok",
        "embedder_status": embedder_status,
        "reranker_status": reranker_status,
        "qa_verifier_status": qa_verifier_status,
        "reranker": reranker_section,
        "qa_verifier": qa_section,
        "process": process_section,
        "embedder": {
            "dim": dim,
            "bundle_hash": hash,
            "manifest": mem_core::embed::active_manifest_params(),
        },
        "positive_paraphrase_cosines": {
            "values": pos_cos,
            "min": pos_min,
            "max": pos_max,
            "mean": pos_mean,
        },
        "same_entity_trivia_cosines": {
            "values": triv_cos,
            "min": triv_min,
            "max": triv_max,
            "mean": triv_mean,
        },
        "separation_band": {
            "positive_minus_trivia_gap": pos_min - triv_max,
            "clean_separation": separation_band,
        },
        "intent_prototypes": intent_json,
        "latency": {
            "single_query_ms": single_ms,
            "batch16_ms": batch16_ms,
        },
        "suggested_calibration": {
            "profile_dense_floor_strict": (suggested_strict * 1000.0).round() / 1000.0,
            "profile_dense_floor_broad": (suggested_broad * 1000.0).round() / 1000.0,
            "intent_margin_scale": (suggested_margin_scale * 1000.0).round() / 1000.0,
            "intent_min_separation": (suggested_min_separation * 1000.0).round() / 1000.0,
            "note": "starting point from the synthetic probe — validate with the offline A/B workflow (v6-core, v4, LoCoMo-2 dev-slice) before trusting retrieval quality",
        },
    });
    println!("{}", serde_json::to_string_pretty(&out).unwrap());
    0
}

#[cfg(test)]
mod tests {
    use super::loo_intent_probe;

    /// Well-separated synthetic families must score strictly positive
    /// leave-one-out margins and perfect accuracy — a permanent sign/label
    /// regression catch for the probe math (the pre-fix centroid-to-self
    /// formulation produced negative margins on healthy models).
    #[test]
    fn loo_intent_probe_positive_on_well_separated_families() {
        // Six orthogonal-ish family directions in 12 dimensions; each
        // exemplar is its family direction plus a small unique orthogonal
        // jitter, L2-normalized — tightly clustered families, wide apart.
        let dim = 12;
        let mut families: Vec<Vec<Vec<f32>>> = Vec::new();
        for f in 0..6 {
            let mut family = Vec::new();
            for e in 0..5 {
                let mut v = vec![0.0f32; dim];
                v[f] = 1.0;
                v[6 + e] = 0.05; // small exemplar-specific jitter, shared across families
                v[(f + e) % 6] += 0.02;
                let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
                for x in v.iter_mut() {
                    *x /= norm;
                }
                family.push(v);
            }
            families.push(family);
        }
        let probe = loo_intent_probe(&families).expect("well-formed families probe");
        assert_eq!(probe.families.len(), 5, "five non-single families");
        for (i, fam) in probe.families.iter().enumerate() {
            assert!(
                fam.mean_margin_vs_single > 0.0,
                "family {i} mean margin vs single strictly positive: {}",
                fam.mean_margin_vs_single
            );
            assert!(
                fam.mean_separation_vs_runner_up > 0.0,
                "family {i} mean separation vs runner-up strictly positive: {}",
                fam.mean_separation_vs_runner_up
            );
            assert_eq!(fam.top1_accuracy, 1.0, "family {i} perfect leave-one-out accuracy");
        }
        assert_eq!(probe.overall_accuracy, 1.0);
        assert!(probe.median_positive_margin.unwrap_or(0.0) > 0.0);
        assert!(probe.min_positive_separation.unwrap_or(0.0) > 0.0);
    }

    /// Degenerate inputs fail cleanly rather than fabricate metrics.
    #[test]
    fn loo_intent_probe_rejects_malformed_families() {
        assert!(loo_intent_probe(&[]).is_none());
        assert!(loo_intent_probe(&[vec![vec![1.0, 0.0]]]).is_none(), "single family has no non-single probe");
        let singleton = vec![vec![vec![1.0, 0.0], vec![0.0, 1.0]], vec![vec![1.0, 1.0]]];
        assert!(loo_intent_probe(&singleton).is_none(), "one-exemplar family cannot leave one out");
    }

    /// Spec test 7: the probe CLI exits 0 and emits valid model-probe.v1
    /// JSON against the real fixture models. Skips cleanly when the weights
    /// or the sibling binary are absent (model-less CI / disabled paths).
    #[test]
    fn model_probe_cli_emits_valid_json() {
        let weights = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/embedder-model/model-int8.onnx");
        if mem_brand::env_var("EMBEDDER_MODEL_DIR").is_ok() || !std::path::Path::new(weights).exists() {
            eprintln!("explicit model dir configured or weights absent — skipping probe CLI test");
            return;
        }
        // The binary target is target/<profile>/mem-bench. Test executables
        // may live in a nested build-dir layout (deps/, build/<pkg>/<hash>/out),
        // so candidate discovery is workspace-rooted with both profiles plus
        // the exe-sibling fallback the harness uses for mem-server/mem-mcp.
        let exe = std::env::current_exe().expect("current exe");
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
        let mut candidates = vec![
            format!("{root}/target/release/mem-bench"),
            format!("{root}/target/debug/mem-bench"),
        ];
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("mem-bench").to_string_lossy().to_string());
            if let Some(p) = dir.parent() {
                candidates.push(p.join("mem-bench").to_string_lossy().to_string());
            }
        }
        let bin = candidates.into_iter().map(std::path::PathBuf::from).find(|p| p.exists());
        let Some(bin) = bin else {
            eprintln!("mem-bench sibling binary absent — skipping");
            return;
        };
        // Model paths are resolved relative to the process CWD; unit tests
        // run with the crate root as CWD, so the subprocess needs absolute
        // fixture dirs or the embedder silently degrades to unavailable.
        let fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");
        let out = std::process::Command::new(bin)
            .arg("model-probe")
            .env("MEM_EMBEDDER_MODEL_DIR", format!("{fixtures}/embedder-model"))
            .env("MEM_RERANKER_MODEL_DIR", format!("{fixtures}/reranker-model"))
            .env("MEM_QA_VERIFIER_MODEL_DIR", format!("{fixtures}/qa-verifier-model"))
            .output()
            .expect("probe runs");
        assert_eq!(out.status.code(), Some(0), "probe exits 0: {}", String::from_utf8_lossy(&out.stderr));
        let stdout = String::from_utf8(out.stdout).expect("utf8");
        let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON on stdout");
        assert_eq!(parsed["version"].as_str(), Some("model-probe.v1"), "schema version marker present");
        assert_eq!(parsed["reranker"]["available"].as_bool(), Some(true), "reranker probed with certified weights");
        assert_eq!(parsed["qa_verifier"]["available"].as_bool(), Some(true), "QA verifier probed with certified weights");
        assert!(parsed["process"]["peak_rss_kib"].as_u64().unwrap_or(0) > 0, "peak RSS captured positively");
        assert_eq!(parsed["status"].as_str(), Some("ok"), "the probe genuinely measured the fixture models, not the unavailable fallback");
        assert_eq!(parsed["embedder"]["dim"].as_u64(), Some(384), "bge-small baseline width");
        assert!(
            parsed["positive_paraphrase_cosines"]["min"].as_f64().unwrap_or(0.0) > 0.5,
            "positive paraphrase cosines actually measured"
        );
    }
    /// Separation summaries reject non-finite inputs loudly — the probe must
    /// never emit calibration numbers from a broken artifact.
    #[test]
    fn separation_summary_rejects_non_finite() {
        assert!(super::summarize_separation(&[f64::NAN], &[0.0]).is_err());
        assert!(super::summarize_separation(&[0.0], &[f64::INFINITY]).is_err());
        assert!(super::summarize_separation(&[], &[0.0]).is_err());
        assert!(super::summarize_separation(&[0.0], &[]).is_err());
    }

    /// Well-separated positive/negative samples produce a strictly positive
    /// gap and a clean separation verdict; overlapping distributions do not.
    #[test]
    fn separation_summary_math() {
        let s = super::summarize_separation(&[4.0, 5.0, 6.0], &[0.0, 1.0, 2.0]).expect("finite samples");
        assert!((s.pos_min - 4.0).abs() < 1e-9);
        assert!((s.pos_max - 6.0).abs() < 1e-9);
        assert!((s.neg_max - 2.0).abs() < 1e-9);
        assert!((s.positive_minus_negative_gap - 2.0).abs() < 1e-9);
        assert!(s.clean_separation);
        let overlap = super::summarize_separation(&[1.0, 2.0], &[1.5, 3.0]).expect("finite samples");
        assert!(!overlap.clean_separation);
        assert!(overlap.positive_minus_negative_gap < 0.0);
    }

}