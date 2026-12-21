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

pub fn run_model_probe() -> i32 {
    let embedder_status = mem_core::embed::status_summary();
    let reranker_status = mem_core::rerank::status_summary();
    eprintln!("{embedder_status}");
    eprintln!("{reranker_status}");
    if !mem_core::embed::available() {
        let out = json!({
            "version": "model-probe.v1",
            "status": "embedder_unavailable",
            "embedder_status": embedder_status,
            "reranker_status": reranker_status,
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

    // ---- Probe 2: intent-prototype separation margins ----
    let exemplars = mem_core::search::plan::intent_exemplars();
    let mut texts = Vec::with_capacity(30);
    for family in exemplars {
        texts.extend(family.iter().map(|s| s.to_string()));
    }
    let embedded = mem_core::embed::embed_query_batch(&texts);
    let mut intent_json = json!({"available": false});
    let mut measured_min_separation = f64::NAN;
    let mut measured_max_margin = f64::NAN;
    if let Some(vectors) = embedded {
        if vectors.len() == 30 {
            let mut centroids: Vec<Vec<f32>> = Vec::new();
            for family_idx in 0..6 {
                let group: Vec<Vec<f32>> = vectors[family_idx * 5..family_idx * 5 + 5].to_vec();
                if let Some(c) = mean_normalized(&group) {
                    centroids.push(c);
                }
            }
            if centroids.len() == 6 {
                let names = ["single", "list_or_count", "multi_hop", "temporal", "current_state", "preference_inference"];
                let single = &centroids[0];
                let mut margins = Vec::new();
                let mut separations = Vec::new();
                let mut per_family = Vec::new();
                for (idx, name) in names.iter().enumerate().skip(1) {
                    let sim = mem_core::embed::dot(&centroids[idx], single) as f64;
                    // Runner-up among non-single families for separation.
                    let mut runner = f64::NEG_INFINITY;
                    for (j, c) in centroids.iter().enumerate().skip(1) {
                        if j != idx {
                            runner = runner.max(mem_core::embed::dot(&centroids[idx], c) as f64);
                        }
                    }
                    let margin = sim - mem_core::embed::dot(single, single) as f64;
                    let separation = sim - runner;
                    margins.push(margin);
                    separations.push(separation);
                    per_family.push(json!({
                        "intent": name,
                        "centroid_cosine_to_self": sim,
                        "margin_vs_single_family_mean": margin,
                        "min_separation_vs_other_non_single": separation,
                    }));
                }
                measured_min_separation = separations.iter().cloned().fold(f64::INFINITY, f64::min);
                measured_max_margin = margins.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
                intent_json = json!({
                    "available": true,
                    "families": per_family,
                    "min_separation": measured_min_separation,
                });
            }
        }
    }

    // ---- Probe 3: CPU latency — single query and a 16-text batch ----
    let probe_query = "What is the calibration probe measuring today?".to_string();
    // warm-up
    let _ = mem_core::embed::embed_query(&probe_query);
    let t0 = Instant::now();
    let reps = 5;
    for _ in 0..reps {
        let _ = mem_core::embed::embed_query(&probe_query);
    }
    let single_ms = t0.elapsed().as_secs_f64() * 1000.0 / reps as f64;
    let batch_texts: Vec<String> = (0..16).map(|i| format!("Synthetic calibration document number {i} about neutral everyday topics.")).collect();
    let _ = mem_core::embed::embed_batch(&batch_texts);
    let t1 = Instant::now();
    let _ = mem_core::embed::embed_batch(&batch_texts);
    let batch16_ms = t1.elapsed().as_secs_f64() * 1000.0;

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
    let suggested_margin_scale = if measured_min_separation.is_finite() && measured_min_separation > 0.0 {
        // Scale so that half the measured minimum separation maps to a
        // mid-range routing weight — a starting point, not a guarantee.
        (measured_min_separation / 2.0).max(0.005)
    } else {
        0.05
    };

    let dim = mem_core::embed::model_dim();
    let hash = mem_core::embed::model_hash();
    let out: Value = json!({
        "version": "model-probe.v1",
        "status": "ok",
        "embedder_status": embedder_status,
        "reranker_status": reranker_status,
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
        "measured_max_intent_margin_vs_single": measured_max_margin,
        "latency": {
            "single_query_ms": single_ms,
            "batch16_ms": batch16_ms,
        },
        "suggested_calibration": {
            "profile_dense_floor_strict": (suggested_strict * 1000.0).round() / 1000.0,
            "profile_dense_floor_broad": (suggested_broad * 1000.0).round() / 1000.0,
            "intent_margin_scale": (suggested_margin_scale * 1000.0).round() / 1000.0,
            "note": "starting point from the synthetic probe — validate with the offline A/B workflow (v6-core, v4, LoCoMo-2 dev-slice) before trusting retrieval quality",
        },
    });
    println!("{}", serde_json::to_string_pretty(&out).unwrap());
    0
}

#[cfg(test)]
mod tests {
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
            .output()
            .expect("probe runs");
        assert_eq!(out.status.code(), Some(0), "probe exits 0: {}", String::from_utf8_lossy(&out.stderr));
        let stdout = String::from_utf8(out.stdout).expect("utf8");
        let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON on stdout");
        assert_eq!(parsed["version"].as_str(), Some("model-probe.v1"), "schema version marker present");
        assert_eq!(parsed["status"].as_str(), Some("ok"), "the probe genuinely measured the fixture models, not the unavailable fallback");
        assert_eq!(parsed["embedder"]["dim"].as_u64(), Some(384), "bge-small baseline width");
        assert!(
            parsed["positive_paraphrase_cosines"]["min"].as_f64().unwrap_or(0.0) > 0.5,
            "positive paraphrase cosines actually measured"
        );
    }
}
