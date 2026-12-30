//! Offline benchmark harness. One invocation: fresh store, verified import,
//! index rebuild, real REST service, real MCP stdio bridge, per-question
//! execution through both adapters, citation opening through both adapters,
//! scoring against the frozen key, markdown report.

use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

#[derive(Debug, Deserialize)]
pub(crate) struct KeyFile {
    version: String,
    questions: Vec<KeyQuestion>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct KeyQuestion {
    id: String,
    question: String,
    tags: Vec<String>,
    expected_status: String,
    required_facts: Vec<KeyFact>,
    #[serde(default)]
    missing_detail: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct KeyFact {
    fact: String,
    acceptable: Vec<String>,
    #[serde(default)]
    spans: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ScoringSpec {
    version: String,
    evidence_coverage_min: usize,
    evidence_coverage_total: usize,
    insufficient_min: usize,
    insufficient_total: usize,
    adapter_agreement_total: usize,
    citation_integrity_min_fraction: f64,
    top_k: usize,
    provider_calls_max: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Gate,
    Development,
}

#[derive(Debug)]
pub(crate) struct StructuralFinding {
    question_id: String,
    problem: String,
}

mod agenteval;
mod benchutil;
mod checkpoint;
mod handoff;
mod lifecycle;
mod lifecheck;
mod locomo;
mod longmemeval;
mod mcpx;
mod memorylifecycle;
mod modelbench;
mod modelprobe;
mod multihop_probe;
mod stale;
mod verification;
mod verify_models;
mod mode2;
mod mode2consolidate;
mod mode2eval;
mod webaccept;
mod probe;
mod profile;
mod run;
mod scale;
mod factscale;


fn main() {
    let args: Vec<String> = std::env::args().collect();
    // fact-scale MUST dispatch before any requirement enforcement or cascade
    // installation: those paths populate the model OnceLocks, and fact-scale
    // certifies pure SQL/graph scaling with neural inference genuinely
    // disabled. Redirecting the env vars afterwards would be too late — the
    // models would already be loaded.
    if args.len() >= 2 && args[1] == "fact-scale" {
        std::process::exit(factscale::cli(&args[2..]));
    }
    mem_core::rerank::enforce_requirement("mem-bench");
    mem_core::embed::enforce_requirement("mem-bench");
    mem_core::qa_verify::enforce_requirement("mem-bench");
    // Opt-in cascade reranker (issue #228), same contract as the server.
    mem_core::cascade::install_from_env();
    if args.len() >= 2 && args[1] == "handoff" {
        std::process::exit(handoff::run_handoff());
    }
    if args.len() >= 2 && args[1] == "lifecycle" {
        // mem-bench lifecycle --corpus fixtures/m2-lifecycle
        // M2 lifecycle replay gate (roadmap section 7): drives a live server
        // through all five lifecycle scenarios over REST and MCP.
        let mut cdir = "fixtures/m2-lifecycle".to_string();
        let mut j = 2;
        while j < args.len() {
            match args[j].as_str() {
                "--corpus" => { cdir = args.get(j + 1).cloned().unwrap(); j += 2; }
                other => { eprintln!("unknown argument: {other}"); std::process::exit(2); }
            }
        }
        std::process::exit(lifecycle::run_lifecycle(&cdir));
    }
    if args.len() >= 2 && args[1] == "model-probe" {
        // mem-bench model-probe — zero-network zero-LLM calibration probe of
        // the configured embedder/reranker (honors MEM_EMBEDDER_MODEL_DIR /
        // MEM_RERANKER_MODEL_DIR), emitting model-probe.v1 JSON on stdout.
        std::process::exit(modelprobe::run_model_probe());
    }
    if args.len() >= 2 && args[1] == "model-bench" {
        // mem-bench model-bench [--warmup N] [--reps N] [--out path.json] —
        // rigorous controlled latency/RSS benchmark of the configured models
        // on deterministic synthetic workloads (model-bench.v1 JSON).
        let mut options = modelbench::BenchOptions { warmup: 10, reps: 50, out: None, only: None };
        let mut j = 2;
        while j < args.len() {
            match args[j].as_str() {
                "--warmup" => {
                    let Some(v) = args.get(j + 1) else { eprintln!("--warmup requires a value"); std::process::exit(2); };
                    let Ok(n) = v.parse::<usize>() else { eprintln!("--warmup must be a non-negative integer"); std::process::exit(2); };
                    options.warmup = n;
                    j += 2;
                }
                "--reps" => {
                    let Some(v) = args.get(j + 1) else { eprintln!("--reps requires a value"); std::process::exit(2); };
                    let Ok(n) = v.parse::<usize>() else { eprintln!("--reps must be a positive integer"); std::process::exit(2); };
                    options.reps = n;
                    j += 2;
                }
                "--out" => {
                    let Some(v) = args.get(j + 1) else { eprintln!("--out requires a value"); std::process::exit(2); };
                    options.out = Some(v.clone());
                    j += 2;
                }
                "--only" => {
                    let Some(v) = args.get(j + 1) else { eprintln!("--only requires a value"); std::process::exit(2); };
                    if !matches!(v.as_str(), "embed" | "rerank" | "qa") { eprintln!("--only must be embed|rerank|qa"); std::process::exit(2); }
                    options.only = Some(v.clone());
                    j += 2;
                }
                other => { eprintln!("unknown model-bench argument: {other}"); std::process::exit(2); }
            }
        }
        std::process::exit(modelbench::run_model_bench(&options));
    }
    if args.len() >= 2 && args[1] == "multihop-probe" {
        // mem-bench multihop-probe [--out report.json] — zero-LLM L4
        // multi-hop bridging diagnostic over real mem-server + mem-mcp.
        let mut out: Option<String> = None;
        let mut j = 2;
        while j < args.len() {
            match args[j].as_str() {
                "--out" => { out = args.get(j + 1).cloned(); j += 2; }
                other => { eprintln!("unknown multihop-probe argument: {other}"); std::process::exit(2); }
            }
        }
        std::process::exit(multihop_probe::run_multihop_probe(out.as_deref()));
    }
    if args.len() >= 2 && args[1] == "stale" {
        let mut out: Option<String> = None;
        let mut i = 2;
        while i < args.len() {
            match args[i].as_str() {
                "--out" if i + 1 < args.len() => { out = Some(args[i + 1].clone()); i += 2; }
                other => { eprintln!("unknown stale argument: {other}"); std::process::exit(2); }
            }
        }
        std::process::exit(stale::run_stale(out.as_deref()));
    }
    if args.len() >= 2 && args[1] == "memory-lifecycle" {
        let mut out: Option<String> = None;
        let mut j = 2;
        while j < args.len() {
            match args[j].as_str() {
                "--out" => { out = args.get(j + 1).cloned(); j += 2; }
                other => { eprintln!("unknown memory-lifecycle argument: {other}"); std::process::exit(2); }
            }
        }
        std::process::exit(memorylifecycle::run_memory_lifecycle(out.as_deref()));
    }
    if args.len() >= 2 && args[1] == "scale" {
        // mem-bench scale --passages N --queries Q --writes W
        // 50k-passage speed & scale proof (issue #228): incremental write,
        // eligibility, recall, cold/warm search latency and peak RSS.
        let mut passages = 50000usize;
        let mut queries = 20usize;
        let mut writes = 50usize;
        let mut j = 2;
        while j < args.len() {
            match args[j].as_str() {
                "--passages" => { passages = args.get(j + 1).and_then(|v| v.parse().ok()).unwrap_or(50000); j += 2; }
                "--queries" => { queries = args.get(j + 1).and_then(|v| v.parse().ok()).unwrap_or(20); j += 2; }
                "--writes" => { writes = args.get(j + 1).and_then(|v| v.parse().ok()).unwrap_or(50); j += 2; }
                // Accepted for interface symmetry with other subcommands; the
                // run already honors model availability and MEM_REQUIRE_*.
                "--with-models" => { j += 1; }
                other => { eprintln!("unknown argument: {other}"); std::process::exit(2); }
            }
        }
        std::process::exit(scale::run_scale(passages, queries, writes));
    }
    if args.len() >= 2 && args[1] == "agent-eval" {
        // mem-bench agent-eval [--fixture fixtures/m3-agent-eval-v2/scenarios.json] [--out report.json] (--mock-agent | --agent-cmd cmd | --agent-url url --agent-model name [--agent-api-key-env ENV])
        let mut fixture = "fixtures/m3-agent-eval-v2/scenarios.json".to_string();
        let mut out = "/tmp/agent-eval-report.json".to_string();
        let mut acfg = agenteval::AgentConfig::default();
        let mut j = 2;
        while j < args.len() {
            match args[j].as_str() {
                "--fixture" => { fixture = args.get(j + 1).cloned().unwrap_or_else(|| { eprintln!("--fixture requires a value"); std::process::exit(2); }); j += 2; }
                "--out" => { out = args.get(j + 1).cloned().unwrap_or_else(|| { eprintln!("--out requires a value"); std::process::exit(2); }); j += 2; }
                "--mock-agent" => { acfg.mock = true; j += 1; }
                "--agent-cmd" => { acfg.cmd = args.get(j + 1).cloned().unwrap_or_else(|| { eprintln!("--agent-cmd requires a value"); std::process::exit(2); }); j += 2; }
                "--agent-url" => { acfg.url = args.get(j + 1).cloned().unwrap_or_else(|| { eprintln!("--agent-url requires a value"); std::process::exit(2); }); j += 2; }
                "--agent-model" => { acfg.model = args.get(j + 1).cloned().unwrap_or_else(|| { eprintln!("--agent-model requires a value"); std::process::exit(2); }); j += 2; }
                "--agent-api-key-env" => { acfg.api_key_env = args.get(j + 1).cloned().unwrap_or_else(|| { eprintln!("--agent-api-key-env requires a value"); std::process::exit(2); }); j += 2; }
                "--session-header" => { acfg.session_header = args.get(j + 1).cloned().unwrap_or_else(|| { eprintln!("--session-header requires a value"); std::process::exit(2); }); j += 2; }
                "--agent-api-key" => { eprintln!("--agent-api-key is forbidden: use --agent-api-key-env"); std::process::exit(2); }
                other => { eprintln!("unknown argument: {other}"); std::process::exit(2); }
            }
        }
        std::process::exit(agenteval::run_agent_eval(&fixture, &out, &acfg));
    }
    if args.len() >= 2 && args[1] == "profile-retrieval" {
        let mut mode = String::new();
        let mut data = String::new();
        let mut cache = String::new();
        let mut out = ".local/retrieval-profile.json".to_string();
        let mut maxq = 0usize;
        let mut soft = true;
        let mut facts = true;
        let mut j = 2;
        while j < args.len() {
            match args[j].as_str() {
                "--mode" => { mode = args.get(j + 1).cloned().unwrap_or_default(); j += 2; }
                "--data" => { data = args.get(j + 1).cloned().unwrap_or_default(); j += 2; }
                "--cache-dir" => { cache = args.get(j + 1).cloned().unwrap_or_default(); j += 2; }
                "--out" => { out = args.get(j + 1).cloned().unwrap_or_default(); j += 2; }
                "--max-queries" => { maxq = args.get(j + 1).and_then(|v| v.parse().ok()).unwrap_or(0); j += 2; }
                "--no-soft" => { soft = false; j += 1; }
                "--no-facts" => { facts = false; j += 1; }
                other => { eprintln!("unknown argument: {other}"); std::process::exit(2); }
            }
        }
        if !matches!(mode.as_str(), "locomo" | "longmemeval") || data.is_empty() || cache.is_empty() {
            eprintln!("profile-retrieval requires --mode locomo|longmemeval --data <json> --cache-dir <dir>");
            std::process::exit(2);
        }
        std::process::exit(profile::run_profile(&mode, &data, &cache, &out, maxq, soft, facts));
    }
    if args.len() >= 2 && args[1] == "longmemeval" {
        // mem-bench longmemeval --data <longmemeval_s_cleaned.json> [--top-k 10] [--max-questions N] [--out report.json] [Mode-2 flags]
        let mut data = String::new();
        let mut top_k = 10usize;
        let mut maxq = 0usize;
        let mut out = "/tmp/longmemeval-report.json".to_string();
        let mut cache = String::new();
        let mut m2cfg = mode2::Mode2Config::default();
        let mut j = 2;
        while j < args.len() {
            match args[j].as_str() {
                "--data" => {
                    data = match args.get(j + 1) { Some(v) => v.clone(), None => { eprintln!("--data requires a value"); std::process::exit(2); } };
                    j += 2;
                }
                "--cache-dir" => {
                    cache = match args.get(j + 1) { Some(v) => v.clone(), None => { eprintln!("--cache-dir requires a value"); std::process::exit(2); } };
                    j += 2;
                }
                "--top-k" => {
                    top_k = match args.get(j + 1).and_then(|v| v.parse().ok()) { Some(v) => v, None => { eprintln!("--top-k requires a numeric value"); std::process::exit(2); } };
                    j += 2;
                }
                "--max-questions" => {
                    maxq = match args.get(j + 1).and_then(|v| v.parse().ok()) { Some(v) => v, None => { eprintln!("--max-questions requires a numeric value"); std::process::exit(2); } };
                    j += 2;
                }
                "--out" => {
                    out = match args.get(j + 1) { Some(v) => v.clone(), None => { eprintln!("--out requires a value"); std::process::exit(2); } };
                    j += 2;
                }
                other => {
                    match mode2::parse_flag(&mut m2cfg, &args, j) {
                        Ok(Some(n)) => j += n,
                        Ok(None) => { eprintln!("unknown argument: {other}"); std::process::exit(2); }
                        Err(e) => { eprintln!("{e}"); std::process::exit(2); }
                    }
                }
            }
        }
        if data.is_empty() {
            eprintln!("longmemeval requires --data <json>");
            std::process::exit(64);
        }
        let m2 = match mode2::validate_config(&m2cfg, &cache) {
            Ok(v) => v,
            Err(e) => { eprintln!("{e}"); std::process::exit(2); }
        };
        std::process::exit(longmemeval::run_longmemeval(&data, top_k, maxq, &out, &cache, &m2));
    }
    if args.len() >= 2 && args[1] == "locomo" {
        // mem-bench locomo --data <locomo10.json> [--top-k 10] [--conversations N] [--out report.json] [Mode-2 flags]
        let mut data = String::new();
        let mut top_k = 10usize;
        let mut maxc = 10usize;
        let mut out = "/tmp/locomo-report.json".to_string();
        let mut cache = String::new();
        let mut m2cfg = mode2::Mode2Config::default();
        let mut j = 2;
        while j < args.len() {
            match args[j].as_str() {
                "--data" => { data = args.get(j + 1).cloned().unwrap(); j += 2; }
                "--cache-dir" => { cache = args.get(j + 1).cloned().unwrap_or_default(); j += 2; }
                "--top-k" => { top_k = args.get(j + 1).and_then(|v| v.parse().ok()).unwrap_or(10); j += 2; }
                "--conversations" | "--max-convs" => { maxc = args.get(j + 1).and_then(|v| v.parse().ok()).unwrap_or(10); j += 2; }
                "--out" => { out = args.get(j + 1).cloned().unwrap(); j += 2; }
                other => {
                    match mode2::parse_flag(&mut m2cfg, &args, j) {
                        Ok(Some(n)) => j += n,
                        Ok(None) => { eprintln!("unknown argument: {other}"); std::process::exit(2); }
                        Err(e) => { eprintln!("{e}"); std::process::exit(2); }
                    }
                }
            }
        }
        let m2 = match mode2::validate_config(&m2cfg, &cache) {
            Ok(v) => v,
            Err(e) => { eprintln!("{e}"); std::process::exit(2); }
        };
        std::process::exit(locomo::run_locomo(&data, top_k, maxc, &out, &cache, &m2));
    }
    if args.len() >= 2 && args[1] == "web-acceptance" {
        // mem-bench web-acceptance --corpus <dir>
        let mut cdir = "fixtures/m2-lifecycle".to_string();
        let mut j = 2;
        while j < args.len() {
            match args[j].as_str() {
                "--corpus" => { cdir = args.get(j + 1).cloned().unwrap(); j += 2; }
                other => { eprintln!("unknown argument: {other}"); std::process::exit(2); }
            }
        }
        std::process::exit(webaccept::run_web_acceptance(&cdir));
    }
    if args.len() >= 2 && args[1] == "lifecheck" {
        // mem-bench lifecheck --corpus <dir> --scenario <scenario.json>
        let mut cdir = String::new();
        let mut scen = String::new();
        let mut j = 2;
        while j < args.len() {
            match args[j].as_str() {
                "--corpus" => { cdir = args.get(j + 1).cloned().unwrap(); j += 2; }
                "--scenario" => { scen = args.get(j + 1).cloned().unwrap(); j += 2; }
                other => { eprintln!("unknown argument: {other}"); std::process::exit(2); }
            }
        }
        std::process::exit(lifecheck::run_scenario(&cdir, &scen));
    }
    let mut questions_path = None;
    let mut report_path = None;
    let mut corpus_dir = "fixtures/corpus".to_string();
    let mut details_path = None;
    let mut i;
    if args.len() >= 2 && args[1] == "verify-models" {
        std::process::exit(verify_models::run_verify_models(&args[2..]));
    }

    if args.len() >= 2 && args[1] == "probe" {
        // mem-bench probe --questions dev.v1.json [--corpus fixtures/corpus]
        // Development-time coverage analysis: prints per-question coverage diagnostics.
        let mut qpath = None;
        let mut cdir = "fixtures/corpus".to_string();
        let mut opts = probe::ProbeOptions::default();
        let mut j = 2;
        let value = |j: usize, flag: &str| -> String {
            args.get(j + 1).cloned().unwrap_or_else(|| {
                eprintln!("missing value for {flag}");
                std::process::exit(2);
            })
        };
        while j < args.len() {
            match args[j].as_str() {
                "--questions" => { qpath = Some(value(j, "--questions")); j += 2; }
                "--corpus" => { cdir = value(j, "--corpus"); j += 2; }
                "--json" => { opts.json_out = Some(value(j, "--json")); j += 2; }
                "--top-k" => {
                    opts.top_k = value(j, "--top-k").parse().unwrap_or_else(|_| {
                        eprintln!("invalid --top-k value");
                        std::process::exit(2);
                    });
                    j += 2;
                }
                "--soft" => { opts.soft = true; j += 1; }
                "--adaptive" => { opts.adaptive = true; j += 1; }
                "--max-tier" => {
                    let v = value(j, "--max-tier");
                    opts.max_tier = match v.as_str() {
                        "L0" => mem_core::types::ExecutionTier::L0,
                        "L1" => mem_core::types::ExecutionTier::L1,
                        "L2" => mem_core::types::ExecutionTier::L2,
                        "L3" => mem_core::types::ExecutionTier::L3,
                        "L4" => mem_core::types::ExecutionTier::L4,
                        _ => { eprintln!("invalid --max-tier value: {v}"); std::process::exit(2); }
                    };
                    j += 2;
                }
                "--as-of" => { opts.as_of = Some(value(j, "--as-of")); j += 2; }
                other => { eprintln!("unknown argument: {other}"); std::process::exit(2); }
            }
        }
        let Some(qpath) = qpath else {
            eprintln!("--questions required");
            std::process::exit(2);
        };
        std::process::exit(probe::probe_with_options(&qpath, &cdir, &opts));
    }
    if args.len() >= 2 && args[1] == "preflight" {
        // Pre-freeze validation (issue #173): uses the production importer and
        // segmenter; never ranks results or runs a candidate.
        let mut qf = String::new(); let mut corpus = String::new();
        let mut i = 2;
        while i < args.len() {
            match args[i].as_str() {
                "--questions" => { qf = args.get(i+1).cloned().unwrap_or_default(); i += 2; }
                "--corpus" => { corpus = args.get(i+1).cloned().unwrap_or_default(); i += 2; }
                _ => { i += 1; }
            }
        }
        let key: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&qf).expect("read key")).expect("parse key");
        let mani_text = std::fs::read_to_string(format!("{corpus}/manifest.json")).expect("read manifest");
        let mani: serde_json::Value = serde_json::from_str(&mani_text).expect("parse manifest");
        let mut problems: Vec<String> = Vec::new();
        let mut warnings: Vec<String> = Vec::new();
        // 1. digest verification + passage resolution + span presence
        for a in mani["articles"].as_array().unwrap() {
            let path = format!("{}/{}", corpus, a["file"].as_str().unwrap());
            let bytes = std::fs::read(&path).expect("read snapshot");
            let digest = mem_core::citation::sha256_hex(&bytes);
            if digest != a["sha256"].as_str().unwrap() { problems.push(format!("digest mismatch {}", a["article_id"])); }
        }
        let mut texts: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        for a in mani["articles"].as_array().unwrap() {
            let path = format!("{}/{}", corpus, a["file"].as_str().unwrap());
            texts.insert(a["article_id"].as_str().unwrap().to_string(), std::fs::read_to_string(&path).unwrap_or_default());
        }
        let mut passage_use: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
        for q in key["questions"].as_array().unwrap() {
            let qid = q["id"].as_str().unwrap();
            let answerable = q["expected_status"] == "ok";
            let mut has_evidence = false;
            for f in q["required_facts"].as_array().unwrap() {
                for acc in f["acceptable"].as_array().cloned().unwrap_or_default() {
                    let acc = acc.as_str().unwrap().to_string();
                    let (art, rest) = acc.split_once("-a1#p").unwrap_or((&acc, "0"));
                    let seq: u32 = rest.parse().unwrap_or(0);
                    let text = texts.get(art).cloned().unwrap_or_default();
                    let segs = mem_core::segment::segment(&text);
                    match segs.iter().find(|p| p.seq == seq) {
                        None => problems.push(format!("{qid}: unresolved locator {acc}")),
                        Some(p) => {
                            passage_use.entry(acc.clone()).or_default().push(qid.to_string());
                            for span in f["spans"].as_array().cloned().unwrap_or_default() {
                                let sp = span.as_str().unwrap().to_lowercase();
                                if !p.text.to_lowercase().contains(&sp) {
                                    problems.push(format!("{qid}: span absent in {acc}: {sp}"));
                                } else {
                                    has_evidence = true;
                                    // 4. sufficiency heuristic: when/how-many questions
                                    // need a digit or number-word in the span
                                    let qt = q["question"].as_str().unwrap().to_lowercase();
                                    if (qt.starts_with("when") || qt.starts_with("how many") || qt.contains(" date"))
                                        && !sp.chars().any(|c| c.is_ascii_digit())
                                        && !["one","two","three","four","five","six","seven","eight","nine","ten"].iter().any(|w| sp.contains(w)) {
                                        warnings.push(format!("{qid}: span lacks any date/count token though question asks for one: {sp}"));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if answerable && !has_evidence { problems.push(format!("{qid}: answerable case without usable evidence")); }
        }
        // 2. family overlap with earlier manifests
        for prior in ["fixtures/corpus/manifest.json", "fixtures/corpus-v2/manifest.json"] {
            if let Ok(pm) = std::fs::read_to_string(prior) {
                let pm: serde_json::Value = serde_json::from_str(&pm).unwrap_or(serde_json::json!({}));
                for a in mani["articles"].as_array().unwrap() {
                    for pa in pm["articles"].as_array().cloned().unwrap_or_default() {
                        if a["url"] == pa["url"] || a["title"] == pa["title"] {
                            problems.push(format!("FAMILY OVERLAP: {} ({}) already in {}", a["article_id"], a["title"], prior));
                        }
                    }
                }
            }
        }
        // 3. duplicate-fact warnings: same passage keyed by 2+ questions
        for (acc, qs) in &passage_use {
            if qs.len() > 1 { warnings.push(format!("possible duplicate fact: {} keyed by {}", acc, qs.join(","))); }
        }
        for w in &warnings { println!("WARNING: {w}"); }
        for p in &problems { println!("PROBLEM: {p}"); }
        if problems.is_empty() { println!("preflight PASS ({} warnings)", warnings.len()); std::process::exit(0); }
        println!("preflight FAIL: {} problems, {} warnings", problems.len(), warnings.len());
        std::process::exit(1);
    }
    if args.len() < 2 || args[1] != "run" {
        eprintln!("usage: mem-bench run --questions <key.json> --report <out.md> [--corpus fixtures/corpus] [--details out.json] [--mode gate|dev] [--scoring-spec spec.json]");
        std::process::exit(2);
    }
    i = 2;
    let mut mode = Mode::Gate;
    let mut scoring_spec_path = None;
    while i < args.len() {
        match args[i].as_str() {
            "--questions" => { questions_path = args.get(i + 1).cloned(); i += 2; }
            "--report" => { report_path = args.get(i + 1).cloned(); i += 2; }
            "--corpus" => { corpus_dir = args.get(i + 1).cloned().unwrap(); i += 2; }
            "--details" => { details_path = args.get(i + 1).cloned(); i += 2; }
            "--scoring-spec" => { scoring_spec_path = args.get(i + 1).cloned(); i += 2; }
            "--mode" => {
                let value = args.get(i + 1).map(String::as_str).unwrap_or("");
                mode = match value {
                    "gate" => Mode::Gate,
                    "dev" | "development" => Mode::Development,
                    _ => { eprintln!("--mode must be gate or dev"); std::process::exit(2); }
                };
                i += 2;
            }
            other => { eprintln!("unknown argument: {other}"); std::process::exit(2); }
        }
    }
    let questions_path = questions_path.expect("--questions required");
    let report_path = report_path.expect("--report required");

    let code = run::run(&questions_path, &report_path, &corpus_dir, details_path.as_deref(), mode, scoring_spec_path.as_deref());
    std::process::exit(code);
}

pub(crate) struct McpClient {
    child: Child,
    stdin: ChildStdin,
    rx: mpsc::Receiver<String>,
    next_id: u64,
}

impl McpClient {

    pub fn spawn_with_key(rest_url: &str, key: Option<&str>) -> McpClient {
        Self::spawn(rest_url, key)
    }
    fn spawn(rest_url: &str, key: Option<&str>) -> McpClient {
        let bin = sibling_binary(mem_brand::MCP_BIN);
        // Credentials pass through the CHILD environment only: mutating the
        // bench process's own environment is process-global state that leaks
        // across subcommand modules and test threads.
        let mut cmd = Command::new(bin);
        cmd.env("MEM_REST_URL", rest_url)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(k) = key {
            cmd.env("MEM_API_KEY", k);
        }
        let mut child = cmd.spawn()
            .expect("spawn mem-mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout: ChildStdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                match line {
                    Ok(l) => {
                        if tx.send(l).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        McpClient { child, stdin, rx, next_id: 0 }
    }

    pub fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(self.stdin, "{}", serde_json::to_string(&msg).unwrap()).map_err(|e| e.to_string())?;
        self.stdin.flush().map_err(|e| e.to_string())?;
        loop {
            let line = self
                .rx
                .recv_timeout(Duration::from_secs(30))
                .map_err(|_| "mcp timeout".to_string())?;
            let v: Value = serde_json::from_str(&line).map_err(|e| format!("mcp decode: {e}"))?;
            if v.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(err) = v.get("error") {
                    return Err(format!("mcp error: {err}"));
                }
                return Ok(v.get("result").cloned().unwrap_or(Value::Null));
            }
        }
    }

    fn notify(&mut self, method: &str) {
        let msg = json!({ "jsonrpc": "2.0", "method": method });
        let _ = writeln!(self.stdin, "{}", serde_json::to_string(&msg).unwrap());
        let _ = self.stdin.flush();
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}


fn sibling_binary(name: &str) -> std::path::PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    let candidate = dir.join(name);
    if candidate.exists() {
        return candidate;
    }
    // Fall back to cargo target layout differences (release vs debug).
    let alt = dir.parent().map(|p| p.join(name));
    if let Some(a) = alt {
        if a.exists() {
            return a;
        }
    }
    candidate
}
