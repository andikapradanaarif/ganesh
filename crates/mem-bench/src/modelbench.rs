//! Controlled offline model latency & memory benchmark (`mem-bench model-bench`).
//!
//! `model-probe` stays the lightweight smoke/calibration harness; this
//! subcommand is the rigorous model-selection measurement arm required by the
//! PR #263 F8 benchmark standard: deterministic domain-neutral synthetic
//! workloads per model role, warmup + individually timed repetitions, exact
//! percentile statistics, per-workload execution-truth inference counters and
//! loud failure on ANY inference defect — zero silent failure, zero network,
//! zero LLM calls.

use serde_json::{json, Value};
use std::time::Instant;

/// Percentile statistics for one measured workload. Nearest-rank percentiles
/// over individually timed repetitions — never averaged batch timings, which
/// would hide tail latency.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Stats {
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub mean_ms: f64,
    pub min_ms: f64,
    pub max_ms: f64,
    pub samples: usize,
}

fn nearest_rank(sorted: &[f64], pct: f64) -> f64 {
    // Nearest-rank method: rank = ceil(p/100 * n), clamped to [1, n].
    let n = sorted.len();
    let rank = ((pct / 100.0) * n as f64).ceil().max(1.0).min(n as f64) as usize;
    sorted[rank - 1]
}

/// Exact percentile statistics, rejecting zero-sample and non-finite input
/// loudly — a benchmark that cannot measure must never emit plausible junk.
pub(crate) fn percentile_stats(samples: &[f64]) -> Result<Stats, String> {
    if samples.is_empty() {
        return Err("zero timed samples — measurement never happened".to_string());
    }
    if samples.iter().any(|s| !s.is_finite() || *s < 0.0) {
        return Err("non-finite or negative timing sample — clock or measurement is broken".to_string());
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let mean = sorted.iter().sum::<f64>() / sorted.len() as f64;
    Ok(Stats {
        p50_ms: nearest_rank(&sorted, 50.0),
        p95_ms: nearest_rank(&sorted, 95.0),
        p99_ms: nearest_rank(&sorted, 99.0),
        mean_ms: mean,
        min_ms: sorted[0],
        max_ms: sorted[sorted.len() - 1],
        samples: sorted.len(),
    })
}

/// Domain-neutral deterministic vocabulary. Phonetic-alphabet-style tokens:
/// zero semantic priors, zero overlap with any fixture content, stable across
/// machines and runs.
const VOCAB: &[&str] = &[
    "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel",
    "india", "juliet", "kilo", "lima", "mike", "november", "oscar", "papa",
    "quebec", "romeo", "sierra", "tango", "uniform", "victor", "whiskey", "xray",
    "yankee", "zulu", "amber", "cobalt", "coral", "crimson", "dune", "ember",
    "flint", "garnet", "harbor", "ivory", "jasper", "lagoon", "meadow", "onyx",
];

/// Deterministic pseudo-random word stream (splitmix-style LCG, fixed seed
/// per call) — reproducible across platforms because it never depends on
/// system randomness or hash iteration order.
fn synth_words(seed: u64, words: usize) -> Vec<String> {
    let mut state = seed.wrapping_mul(0x9E3779B97F4A7C15).wrapping_add(0xD1B54A32D192ED03);
    let mut out = Vec::with_capacity(words);
    for _ in 0..words {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let idx = ((state >> 33) as usize) % VOCAB.len();
        out.push(VOCAB[idx].to_string());
    }
    out
}

/// Deterministic synthetic passage of exactly `words` whitespace-separated
/// tokens. When `plant` is set, the planted query token replaces the word at
/// the given position — used to guarantee late-window rescoring and QA
/// multi-window behavior on long passages is genuine rather than accidental.
pub(crate) fn synth_text(seed: u64, words: usize, plant: Option<(usize, &str)>) -> String {
    let mut stream = synth_words(seed, words);
    if let Some((pos, token)) = plant {
        if pos < stream.len() {
            stream[pos] = token.to_string();
        }
    }
    stream.join(" ")
}

/// Measured operation: warmup iterations (validated, untimed) followed by
/// `reps` individually timed iterations. EVERY call — warmup or timed — is
/// validated with the same strictness; any failure aborts the whole benchmark
/// loudly because a partially measured workload is a lie.
fn measure<F>(warmup: usize, reps: usize, mut op: F) -> Result<(Vec<f64>, mem_core::profiling::ProfileSnapshot, mem_core::profiling::ProfileSnapshot), String>
where
    F: FnMut() -> Result<(), String>,
{
    for _ in 0..warmup {
        op()?;
    }
    // Counter attribution covers ONLY the timed repetitions: reset+snapshot
    // AFTER warmup so warmup inference never inflates a workload's counters.
    mem_core::profiling::reset();
    let before = mem_core::profiling::snapshot();
    let mut samples = Vec::with_capacity(reps);
    for _ in 0..reps {
        let t0 = Instant::now();
        op()?;
        samples.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    let after = mem_core::profiling::snapshot();
    Ok((samples, before, after))
}

fn stats_json(stats: &Stats) -> Value {
    json!({
        "p50_ms": stats.p50_ms,
        "p95_ms": stats.p95_ms,
        "p99_ms": stats.p99_ms,
        "mean_ms": stats.mean_ms,
        "min_ms": stats.min_ms,
        "max_ms": stats.max_ms,
        "samples": stats.samples,
    })
}

/// Inference-counter delta of one workload, attributed exactly once.
fn counter_delta(before: &mem_core::profiling::ProfileSnapshot, after: &mem_core::profiling::ProfileSnapshot) -> Value {
    json!({
        "rerank_fast_pairs": after.rerank_fast_pairs - before.rerank_fast_pairs,
        "rerank_precise_pairs": after.rerank_precise_pairs - before.rerank_precise_pairs,
        "rerank_scored_pairs": after.rerank_scored_pairs - before.rerank_scored_pairs,
        "rerank_late_window_pairs": after.rerank_late_window_pairs - before.rerank_late_window_pairs,
        "rerank_backfill_rows": after.rerank_backfill_rows - before.rerank_backfill_rows,
        "qa_windows_scored": after.qa_windows_scored - before.qa_windows_scored,
        "embed_query_calls": after.embed_query_calls - before.embed_query_calls,
        "embed_doc_texts": after.embed_doc_texts - before.embed_doc_texts,
    })
}

pub(crate) struct BenchOptions {
    pub warmup: usize,
    pub reps: usize,
    pub out: Option<String>,
    /// Optional role filter (`embed`, `rerank`, `qa`) — measures only one
    /// role's workloads. Used when the other roles are bit-identical to an
    /// already-measured configuration, so redundant machine time never
    /// fabricates independent evidence: the report records the filter.
    pub only: Option<String>,
}

/// Pure outcome mapping, unit-tested: any inference failure, missing
/// requested roles, zero executed workloads, or a workload-count shortfall
/// is a loud failure — never a silent ok.
fn bench_outcome(failed: bool, no_workloads: bool, incomplete_roles: bool, count_shortfall: bool) -> (&'static str, bool) {
    if failed {
        ("failed", true)
    } else if incomplete_roles {
        ("incomplete_roles", true)
    } else if no_workloads {
        ("no_workloads_executed", true)
    } else if count_shortfall {
        ("incomplete_workloads", true)
    } else {
        ("ok", false)
    }
}

/// Exact workload catalog cardinality per role filter — unit-tested.
fn expected_workload_count(only: Option<&str>) -> usize {
    let mut n = 0;
    let want_embed = only.is_none_or(|o| o == "embed");
    let want_rerank = only.is_none_or(|o| o == "rerank");
    let want_qa = only.is_none_or(|o| o == "qa");
    if want_embed {
        n += 7; // 1 single query + 3 widths x 2 lengths
    }
    if want_rerank {
        n += 24; // 5 widths x 3 lengths narrow + 3 wide widths x 3 lengths
    }
    if want_qa {
        n += 4; // 2 lengths x (single + top3)
    }
    n
}

struct ProfilingGuard;

impl Drop for ProfilingGuard {
    fn drop(&mut self) {
        mem_core::profiling::set_enabled(false);
    }
}


/// CLI entry point for `mem-bench model-bench` — parses arguments and runs
/// the benchmark. main() dispatches here BEFORE any global requirement
/// enforcement or cascade installation so `--only` role isolation is total:
/// excluded roles are never enforced, never loaded, never even probed.
pub fn cli(args: &[String]) -> i32 {
    let mut options = BenchOptions { warmup: 10, reps: 50, out: None, only: None };
    let mut j = 0;
    while j < args.len() {
        match args[j].as_str() {
            "--warmup" => {
                let Some(v) = args.get(j + 1) else { eprintln!("--warmup requires a value"); return 2; };
                let Ok(n) = v.parse::<usize>() else { eprintln!("--warmup must be a non-negative integer"); return 2; };
                options.warmup = n;
                j += 2;
            }
            "--reps" => {
                let Some(v) = args.get(j + 1) else { eprintln!("--reps requires a value"); return 2; };
                let Ok(n) = v.parse::<usize>() else { eprintln!("--reps must be a positive integer"); return 2; };
                options.reps = n;
                j += 2;
            }
            "--out" => {
                let Some(v) = args.get(j + 1) else { eprintln!("--out requires a value"); return 2; };
                options.out = Some(v.clone());
                j += 2;
            }
            "--only" => {
                let Some(v) = args.get(j + 1) else { eprintln!("--only requires a value"); return 2; };
                if !matches!(v.as_str(), "embed" | "rerank" | "qa") { eprintln!("--only must be embed|rerank|qa"); return 2; }
                options.only = Some(v.clone());
                j += 2;
            }
            other => { eprintln!("unknown model-bench argument: {other}"); return 2; }
        }
    }
    run_model_bench(&options)
}

pub fn run_model_bench(options: &BenchOptions) -> i32 {
    if options.reps == 0 {
        eprintln!("model-bench: --reps must be positive — zero repetitions cannot measure anything");
        return 2;
    }
    // True role isolation: resolve the filter BEFORE touching any role so a
    // filtered-out role's ONNX session is never even initialized (model
    // loading is lazy behind OnceLock — the first status/availability call
    // is what loads it).
    let want_embed = options.only.as_deref().is_none_or(|o| o == "embed");
    let want_rerank = options.only.as_deref().is_none_or(|o| o == "rerank");
    let want_qa = options.only.as_deref().is_none_or(|o| o == "qa");
    // Per-role requirement enforcement and cascade installation: model-bench
    // dispatches BEFORE the global enforcement in main() precisely so these
    // touch ONLY the selected roles — under --only qa, embedder/reranker
    // enforcement never runs and the cascade reranker is never installed,
    // so excluded roles cannot load weights, mutate RSS, or fail the run.
    if want_embed {
        mem_core::embed::enforce_requirement("mem-bench");
    }
    if want_rerank {
        mem_core::rerank::enforce_requirement("mem-bench");
        mem_core::cascade::install_from_env();
    }
    if want_qa {
        mem_core::qa_verify::enforce_requirement("mem-bench");
    }
    const SKIP: &str = "skipped (filtered by --only)";
    let embedder_status = if want_embed { mem_core::embed::status_summary() } else { SKIP.to_string() };
    let reranker_status = if want_rerank { mem_core::rerank::status_summary() } else { SKIP.to_string() };
    let qa_verifier_status = if want_qa { mem_core::qa_verify::status_summary() } else { SKIP.to_string() };
    eprintln!("{embedder_status}");
    eprintln!("{reranker_status}");
    eprintln!("{qa_verifier_status}");
    mem_core::profiling::set_enabled(true);
    let _profiling_guard = ProfilingGuard;

    let mut workloads: Vec<Value> = Vec::new();
    let mut failed = false;
    let mut bench = |name: &str, op: &mut dyn FnMut() -> Result<(), String>| {
        match measure(options.warmup, options.reps, &mut *op) {
            Ok((samples, before, after)) => {
                match percentile_stats(&samples) {
                    Ok(stats) => {
                        workloads.push(json!({
                            "workload": name,
                            "stats": stats_json(&stats),
                            "counters": counter_delta(&before, &after),
                        }));
                    }
                    Err(e) => {
                        eprintln!("model-bench: {name}: statistics failed loudly: {e}");
                        failed = true;
                    }
                }
            }
            Err(e) => {
                eprintln!("model-bench: {name}: inference failed loudly: {e}");
                failed = true;
            }
        }
    };

    // ================= Embedder workloads =================
    if want_embed && mem_core::embed::available() {
        let query = synth_text(11, 12, None);
        // Single query latency.
        let mut op = || {
            mem_core::embed::embed_query(&query)
                .filter(|v| mem_core::embed::is_valid_unit_vector(v))
                .map(|_| ())
                .ok_or_else(|| "embed_query failed or produced an invalid unit vector".to_string())
        };
        bench("embed_query_single", &mut op);

        // Document batches: widths x lengths.
        for width in [1usize, 16, 32] {
            for (label, words) in [("short", 30usize), ("long", 300usize)] {
                let docs: Vec<String> = (0..width).map(|i| synth_text(100 + i as u64, words, None)).collect();
                let expected = width;
                let name = format!("embed_doc_batch_w{width}_{label}");
                let mut op = || {
                    match mem_core::embed::embed_batch(&docs) {
                        Some(v) if v.len() == expected && v.iter().all(|e| mem_core::embed::is_valid_unit_vector(e)) => Ok(()),
                        Some(v) => Err(format!("embed_batch cardinality or validity failure — got {} vectors", v.len())),
                        None => Err("embed_batch returned None".to_string()),
                    }
                };
                bench(&name, &mut op);
            }
        }
    }

    // ================= Reranker workloads =================
    if want_rerank && mem_core::rerank::available() {
        let question = "which alpha did the victor receive".to_string();
        for width in [1usize, 8, 16, 32, 64] {
            for (label, words) in [("short", 40usize), ("medium", 180usize), ("long", 420usize)] {
                // Long passages plant the query token deep (position 300+) so
                // late-window rescoring genuinely engages — measuring the
                // front-window-only path for long text would misreport the
                // production workload shape.
                let passages: Vec<String> = (0..width)
                    .map(|i| {
                        if words > 300 {
                            synth_text(1000 + i as u64, words, Some((310, "victor")))
                        } else {
                            synth_text(1000 + i as u64, words, None)
                        }
                    })
                    .collect();
                let expected = width;
                // Narrow/strict path: the exact production strict-read call.
                let name = format!("rerank_score_batch_w{width}_{label}");
                let mut op = || {
                    match mem_core::rerank::score_batch(&question, &passages) {
                        Some(scores) if scores.len() == expected && scores.iter().all(|s| s.is_finite()) => Ok(()),
                        Some(scores) => Err(format!("score_batch cardinality/finiteness failure — got {} scores", scores.len())),
                        None => Err("score_batch returned None".to_string()),
                    }
                };
                bench(&name, &mut op);
                // Wide path for widths >= 16: the production wide-read arm.
                if width >= 16 {
                    let name_w = format!("rerank_score_batch_wide_w{width}_{label}");
                    let mut opw = || {
                        match mem_core::rerank::score_batch_wide(&question, &passages) {
                            Some(scores) if scores.len() == expected && scores.iter().all(|s| s.is_finite()) => Ok(()),
                            Some(scores) => Err(format!("score_batch_wide cardinality/finiteness failure — got {} scores", scores.len())),
                            None => Err("score_batch_wide returned None".to_string()),
                        }
                    };
                    bench(&name_w, &mut opw);
                }
            }
        }
    }

    // ================= QA verifier workloads =================
    if want_qa && mem_core::qa_verify::available() {
        let question = "which alpha did the victor receive".to_string();
        for (label, words) in [("short", 40usize), ("long", 420usize)] {
            // QA long passages plant the answer term deep so multi-window
            // scoring genuinely engages.
            let passage = if words > 300 {
                synth_text(5000, words, Some((320, "victor")))
            } else {
                synth_text(5000, words, Some((20, "victor")))
            };
            let name = format!("qa_verify_single_{label}");
            let mut op = || {
                mem_core::qa_verify::verify_pair(&question, &passage)
                    .filter(|v| v.margin.is_finite())
                    .map(|_| ())
                    .ok_or_else(|| "verify_pair failed or produced a non-finite margin".to_string())
            };
            bench(&name, &mut op);

            // Sequential top-3 verification: the production strict-read shape.
            let passages3: Vec<String> = (0..3)
                .map(|i| {
                    if words > 300 {
                        synth_text(5100 + i as u64, words, Some((320, "victor")))
                    } else {
                        synth_text(5100 + i as u64, words, Some((20, "victor")))
                    }
                })
                .collect();
            let name3 = format!("qa_verify_top3_{label}");
            let mut op3 = || {
                for p in &passages3 {
                    match mem_core::qa_verify::verify_pair(&question, p) {
                        Some(v) if v.margin.is_finite() => {}
                        Some(_) => return Err("verify_pair produced a non-finite margin".to_string()),
                        None => return Err("verify_pair returned None".to_string()),
                    }
                }
                Ok(())
            };
            bench(&name3, &mut op3);
        }
    }
    // ---- Runtime/machine metadata: identity, configuration, memory ----
    // Role/workload completeness enforcement: a requested role whose model
    // is unavailable — or any shortfall against the exact workload catalog —
    // is a loud failure, never a partial "ok". Catalog: embed = 1 query +
    // 3 widths x 2 lengths = 7; rerank = 5 widths x 3 lengths narrow (15) +
    // widths 16/32/64 x 3 lengths wide (9) = 24; qa = 2 lengths x
    // single+top3 = 4; all = 35.
    let expected_workloads = expected_workload_count(options.only.as_deref());
    let mut missing_roles: Vec<&str> = Vec::new();
    if want_embed && !mem_core::embed::available() {
        missing_roles.push("embed");
    }
    if want_rerank && !mem_core::rerank::available() {
        missing_roles.push("rerank");
    }
    if want_qa && !mem_core::qa_verify::available() {
        missing_roles.push("qa");
    }
    let dim = if want_embed { mem_core::embed::model_dim() } else { 0 };
    // Projected RAM for the active embedding dimension at corpus scale: raw
    // FP32 vectors and the SQ8-quantized layout planned for the M5 vector
    // layer — the dimension tradeoff is a first-class promotion input.
    let projected = |vectors: u64| {
        let fp32_bytes = vectors * dim as u64 * 4;
        let sq8_bytes = vectors * dim as u64; // 1 byte per dimension plus negligible overhead
        json!({
            "vectors": vectors,
            "dim": dim,
            "fp32_mib": fp32_bytes as f64 / 1_048_576.0,
            "sq8_mib": sq8_bytes as f64 / 1_048_576.0,
        })
    };
    let no_workloads = workloads.is_empty();
    let incomplete_roles = !missing_roles.is_empty();
    let count_shortfall = !incomplete_roles && workloads.len() != expected_workloads;
    let (status, failure_exit) = bench_outcome(failed, no_workloads, incomplete_roles, count_shortfall);
    let role_meta = |want: bool, hash: fn() -> String, params: fn() -> Value| -> Value {
        if want {
            json!({
                "model_hash": hash(),
                "manifest_params": params(),
            })
        } else {
            json!({
                "model_hash": Value::Null,
                "manifest_params": Value::Null,
                "status": "skipped (filtered by --only)",
            })
        }
    };
    let mut embedder_meta = role_meta(want_embed, mem_core::embed::model_hash, mem_core::embed::active_manifest_params);
    if want_embed {
        embedder_meta["dim"] = json!(dim);
    } else {
        embedder_meta["dim"] = Value::Null;
    }
    let out = json!({
        "version": "model-bench.v1",
        "status": status,
        "config": {
            "warmup": options.warmup,
            "reps": options.reps,
            "only": options.only,
        },
        "completeness": {
            "requested_roles": match options.only.as_deref() {
                None => vec!["embed", "rerank", "qa"],
                Some(o) => vec![o],
            },
            "missing_roles": missing_roles,
            "expected_workloads": expected_workloads,
            "executed_workloads": workloads.len(),
        },
        "models": {
            "embedder_status": embedder_status,
            "reranker_status": reranker_status,
            "qa_verifier_status": qa_verifier_status,
            "embedder": embedder_meta,
            "reranker": role_meta(want_rerank, mem_core::rerank::model_hash, mem_core::rerank::active_manifest_params),
            "qa_verifier": role_meta(want_qa, mem_core::qa_verify::model_hash, mem_core::qa_verify::active_manifest_params),
        },
        "runtime": {
            "ort_threads": mem_brand::env_var("ORT_THREADS").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(6),
            "wide_workers": mem_brand::env_var("RERANK_WIDE_WORKERS").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(8).clamp(1, 8),
            "wide_precise_n": mem_brand::env_var("WIDE_PRECISE_RERANK_N").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(12).max(1),
        },
        "memory_projection": if want_embed {
            json!({
                "at_100k_vectors": projected(100_000),
                "at_1m_vectors": projected(1_000_000),
            })
        } else {
            Value::Null
        },
        "workloads": workloads,
        "process": {
            "peak_rss_kib": mem_core::profiling::peak_rss_kib(),
        },
    });
    let text = serde_json::to_string_pretty(&out).expect("serialize model-bench");
    println!("{text}");
    if let Some(path) = &options.out {
        if let Err(e) = std::fs::write(path, format!("{text}\n")) {
            eprintln!("model-bench: cannot write {path}: {e}");
            return 1;
        }
    }
    if failure_exit {
        return 1;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_workloads_is_a_failure_never_ok() {
        assert_eq!(bench_outcome(false, true, false, false), ("no_workloads_executed", true));
        assert_eq!(bench_outcome(true, true, false, false), ("failed", true));
        assert_eq!(bench_outcome(true, false, false, false), ("failed", true));
        assert_eq!(bench_outcome(false, false, false, false), ("ok", false));
    }

    #[test]
    fn missing_requested_role_is_incomplete_never_ok() {
        assert_eq!(bench_outcome(false, false, true, false), ("incomplete_roles", true));
        // Missing roles take precedence over an empty workload list —
        // the operator-facing cause is the missing role, not the emptiness.
        assert_eq!(bench_outcome(false, true, true, false), ("incomplete_roles", true));
        assert_eq!(bench_outcome(false, false, false, true), ("incomplete_workloads", true));
    }

    #[test]
    fn workload_catalog_cardinality_per_role_filter() {
        assert_eq!(expected_workload_count(None), 35);
        assert_eq!(expected_workload_count(Some("embed")), 7);
        assert_eq!(expected_workload_count(Some("rerank")), 24);
        assert_eq!(expected_workload_count(Some("qa")), 4);
    }

    #[test]
    fn warmup_iterations_are_excluded_from_counter_deltas() {
        // The profiling counters are process-global but only mutate when
        // enabled; measure() must reset+snapshot AFTER the warmup loop so
        // counter deltas cover exactly the timed repetitions. Proof: an op
        // that records one qa-window per call yields a delta of exactly
        // `reps`, never warmup+reps.
        mem_core::profiling::set_enabled(true);
        let op = || {
            mem_core::profiling::record_qa_window_scored();
            Ok(())
        };
        let (samples, before, after) = measure(3, 2, op).expect("measure");
        assert_eq!(samples.len(), 2);
        let delta = after.qa_windows_scored - before.qa_windows_scored;
        assert_eq!(delta, 2, "warmup increments must be excluded from the counter delta, got {delta}");
        mem_core::profiling::set_enabled(false);
        mem_core::profiling::reset();
    }

    #[test]
    fn percentile_stats_nearest_rank_math() {
        // 100 ordered samples 1..=100: nearest-rank p50 = 50, p95 = 95, p99 = 99.
        let samples: Vec<f64> = (1..=100).map(|i| i as f64).collect();
        let stats = percentile_stats(&samples).expect("stats");
        assert_eq!(stats.p50_ms, 50.0);
        assert_eq!(stats.p95_ms, 95.0);
        assert_eq!(stats.p99_ms, 99.0);
        assert_eq!(stats.min_ms, 1.0);
        assert_eq!(stats.max_ms, 100.0);
        assert!((stats.mean_ms - 50.5).abs() < 1e-9);
        assert_eq!(stats.samples, 100);
    }

    #[test]
    fn percentile_stats_small_sample_clamps() {
        // 3 samples: p95/p99 clamp to the maximum rather than interpolating
        // phantom tail values.
        let stats = percentile_stats(&[10.0, 30.0, 20.0]).expect("stats");
        assert_eq!(stats.p50_ms, 20.0);
        assert_eq!(stats.p95_ms, 30.0);
        assert_eq!(stats.p99_ms, 30.0);
        assert_eq!(stats.min_ms, 10.0);
        assert_eq!(stats.max_ms, 30.0);
        assert!((stats.mean_ms - 20.0).abs() < 1e-9);
    }

    #[test]
    fn percentile_stats_rejects_zero_samples() {
        let err = percentile_stats(&[]).expect_err("zero samples must fail loudly");
        assert!(err.contains("zero"), "{err}");
    }

    #[test]
    fn percentile_stats_rejects_non_finite() {
        assert!(percentile_stats(&[1.0, f64::NAN, 2.0]).is_err(), "NaN must fail loudly");
        assert!(percentile_stats(&[1.0, f64::INFINITY]).is_err(), "infinity must fail loudly");
        assert!(percentile_stats(&[-1.0, 2.0]).is_err(), "negative timing is impossible — must fail loudly");
    }

    #[test]
    fn synthetic_inputs_are_deterministic_and_exact_length() {
        let a = synth_text(42, 300, None);
        let b = synth_text(42, 300, None);
        assert_eq!(a, b, "same seed — byte-identical text across runs");
        assert_eq!(a.split_whitespace().count(), 300, "exact word count");
        let c = synth_text(43, 300, None);
        assert_ne!(a, c, "different seeds diversify");
        // Distinct batch elements must not collapse into identical rows.
        let batch: Vec<String> = (0..4).map(|i| synth_text(100 + i, 30, None)).collect();
        for i in 0..4 {
            for j in i + 1..4 {
                assert_ne!(batch[i], batch[j], "batch rows {i}/{j} must differ");
            }
        }
    }

    #[test]
    fn planted_token_lands_exactly() {
        let text = synth_text(7, 420, Some((310, "victor")));
        let words: Vec<&str> = text.split_whitespace().collect();
        assert_eq!(words.len(), 420);
        assert_eq!(words[310], "victor", "the late-window trigger is exactly where the workload needs it");
    }
}
