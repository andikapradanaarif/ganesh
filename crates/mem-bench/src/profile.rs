//! Zero-provider retrieval latency profiler for cached Mode-2 benchmark stores.
//! It replays benchmark questions directly against snapshots of cached SQLite
//! databases and reports stage-level timings collected by mem-core's
//! observational profiling hooks. No reader, judge, or consolidator calls are
//! made.

use mem_core::profiling::{self, ProfileSnapshot};
use mem_core::search::RetrievalConfig;
use mem_core::store::Store;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Debug)]
struct QueryRow {
    id: String,
    question: String,
    as_of: String,
}

#[derive(Debug)]
struct Workload {
    label: String,
    db: PathBuf,
    project: String,
    queries: Vec<QueryRow>,
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() { return 0.0; }
    sorted.get(((sorted.len() - 1) as f64 * p).round() as usize).copied().unwrap_or(0.0)
}

fn stat(vals: &[f64]) -> Value {
    let mut s = vals.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    json!({
        "mean": if s.is_empty() { 0.0 } else { s.iter().sum::<f64>() / s.len() as f64 },
        "p50": percentile(&s, 0.50),
        "p95": percentile(&s, 0.95),
    })
}

fn lme_date(s: &str) -> String {
    let first = s.split_whitespace().next().unwrap_or("");
    let parts: Vec<&str> = first.split('/').collect();
    if parts.len() == 3 { format!("{:0>4}-{:0>2}-{:0>2}", parts[0], parts[1], parts[2]) } else { first.to_string() }
}

fn loco_date(s: &str) -> String {
    let months = [("january","01"),("february","02"),("march","03"),("april","04"),("may","05"),("june","06"),("july","07"),("august","08"),("september","09"),("october","10"),("november","11"),("december","12")];
    let lower = s.to_lowercase();
    let toks: Vec<&str> = lower.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    let (mut day, mut mon, mut yr) = ("", "", "");
    for (i, t) in toks.iter().enumerate() {
        for (name, num) in months {
            if *t == name {
                mon = num;
                if i > 0 && toks[i - 1].chars().all(|c| c.is_ascii_digit()) { day = toks[i - 1]; }
                if i + 1 < toks.len() && toks[i + 1].len() == 4 { yr = toks[i + 1]; }
            }
        }
    }
    if !day.is_empty() && !mon.is_empty() && !yr.is_empty() { format!("{yr}-{mon}-{:0>2}", day) } else { s.to_string() }
}

fn cache_files(cache_dir: &str) -> Vec<(String, PathBuf)> {
    std::fs::read_dir(cache_dir).ok().into_iter().flatten().filter_map(|e| {
        let p = e.ok()?.path();
        let n = p.file_name()?.to_string_lossy().to_string();
        (p.extension().is_some_and(|x| x == "db")).then_some((n, p))
    }).collect()
}

fn pick_cache(files: &[(String, PathBuf)], prefix: &str) -> Option<PathBuf> {
    let mut matches: Vec<&(String, PathBuf)> = files.iter().filter(|(n, _)| n.starts_with(&format!("{prefix}-"))).collect();
    matches.sort_by_key(|(n, _)| (if n.contains(".facts-") { 0 } else { 1 }, n.as_str()));
    matches.first().map(|(_, p)| (*p).clone())
}

fn spaced_indices(len: usize, n: usize) -> Vec<usize> {
    if n == 0 || len == 0 { return Vec::new(); }
    if n >= len { return (0..len).collect(); }
    let mut out: Vec<usize> = (0..n).map(|i| if n == 1 { 0 } else { i * (len - 1) / (n - 1) }).collect();
    out.sort_unstable();
    out.dedup();
    for i in 0..len {
        if out.len() >= n { break; }
        if !out.contains(&i) { out.push(i); }
    }
    out.sort_unstable();
    out
}

fn workloads(mode: &str, data_path: &str, cache_dir: &str, max_queries: usize) -> Vec<Workload> {
    let files = cache_files(cache_dir);
    let raw = std::fs::read_to_string(data_path).expect("read profile data");
    let data: Vec<Value> = serde_json::from_str(&raw).expect("parse profile data");
    let mut out = Vec::new();
    if mode == "longmemeval" {
        for q in &data {
            let qid = q["question_id"].as_str().unwrap_or("");
            let Some(db) = pick_cache(&files, qid) else { continue };
            out.push(Workload {
                label: qid.to_string(),
                db,
                project: qid.to_string(),
                queries: vec![QueryRow {
                    id: qid.to_string(),
                    question: q["question"].as_str().unwrap_or("").to_string(),
                    as_of: lme_date(q["question_date"].as_str().unwrap_or("")),
                }],
            });
        }
    } else {
        let mut convs = Vec::new();
        for conv in &data {
            let sid = conv["sample_id"].as_str().unwrap_or("");
            let Some(db) = pick_cache(&files, sid) else { continue };
            let c = &conv["conversation"];
            let mut max_date = String::new();
            for (k, v) in c.as_object().unwrap() {
                if k.ends_with("_date_time") {
                    let d = loco_date(v.as_str().unwrap_or(""));
                    if max_date.is_empty() || d > max_date { max_date = d; }
                }
            }
            let qa = conv["qa"].as_array().cloned().unwrap_or_default();
            convs.push((sid.to_string(), db, max_date, qa));
        }
        let matched = convs.len();
        for (ci, (sid, db, max_date, qa)) in convs.into_iter().enumerate() {
            let quota = if max_queries == 0 {
                qa.len()
            } else {
                max_queries / matched + usize::from(ci < max_queries % matched)
            };
            let idxs = spaced_indices(qa.len(), quota);
            let queries = idxs.into_iter().map(|qi| QueryRow {
                id: format!("{sid}-q{qi}"),
                question: qa[qi]["question"].as_str().unwrap_or("").to_string(),
                as_of: max_date.clone(),
            }).collect();
            out.push(Workload { label: sid.to_string(), db, project: sid, queries });
        }
    }
    if max_queries > 0 && mode == "longmemeval" { out.truncate(max_queries); }
    out
}

fn snap_json(s: &ProfileSnapshot) -> Value {
    json!({
        "fetch_fts_dense_ms": s.fetch_fts_dense_ms,
        "rerank_base_ms": s.rerank_base_ms,
        "rerank_late_window_ms": s.rerank_late_window_ms,
        "rerank_batches": s.rerank_batches,
        "rerank_candidates": s.rerank_candidates,
        "rerank_long_passages": s.rerank_long_passages,
        "rerank_late_windows": s.rerank_late_windows,
        "qa_verify_ms": s.qa_verify_ms,
        "qa_verifier_calls": s.qa_verifier_calls,
        "facts_embed_ms": s.facts_embed_ms,
        "facts_rerank_ms": s.facts_rerank_ms,
        "facts_rerank_candidates": s.facts_rerank_candidates,
        "embed_query_ms": s.embed_query_ms,
        "embed_query_calls": s.embed_query_calls,
        "embed_doc_ms": s.embed_doc_ms,
        "embed_doc_batches": s.embed_doc_batches,
        "embed_doc_texts": s.embed_doc_texts,
        "eligibility_ms": s.eligibility_ms,
        "lexical_bm25_ms": s.lexical_bm25_ms,
        "dense_scan_ms": s.dense_scan_ms,
        "fusion_ms": s.fusion_ms,
        "graph_expand_ms": s.graph_expand_ms,
        "selection_ms": s.selection_ms,
        "acceptance_ms": s.acceptance_ms,
        "rerank_scored_pairs": s.rerank_scored_pairs,
        "rerank_fast_pairs": s.rerank_fast_pairs,
        "rerank_precise_pairs": s.rerank_precise_pairs,
        "rerank_late_window_pairs": s.rerank_late_window_pairs,
        "rerank_backfill_rows": s.rerank_backfill_rows,
        "qa_windows_scored": s.qa_windows_scored,
    })
}

fn copy_db(src: &Path, dst: &Path) {
    Store::snapshot_database(src, dst).expect("snapshot cached db for profiling");
}

fn profile_passage(store: &Store, projects: &[String], row: &QueryRow, top_k: usize, soft: bool) -> (f64, f64, f64, f64, usize, ProfileSnapshot) {
    profiling::reset();
    let cfg = RetrievalConfig { include_abstained_passages: soft, ..RetrievalConfig::default() };
    let te = Instant::now();
    let qvec = mem_core::embed::embed_query(&row.question);
    let embed_ms = te.elapsed().as_secs_f64() * 1000.0;
    let total_start = Instant::now();
    let tf = Instant::now();
    let (view, cfg2) = mem_core::search::fetch_phase(store, &row.question, qvec.as_deref(), projects, &row.as_of, top_k, "", &cfg).expect("profile fetch");
    let fetch_ms = tf.elapsed().as_secs_f64() * 1000.0;
    let candidates = view.as_ref().map(|v| v.candidates.len()).unwrap_or(0);
    let tev = Instant::now();
    if let Some(v) = &view { let _ = mem_core::search::evaluate_phase(v, &row.question, &row.as_of, &cfg2); }
    let eval_ms = tev.elapsed().as_secs_f64() * 1000.0;
    let total_ms = embed_ms + total_start.elapsed().as_secs_f64() * 1000.0;
    (total_ms, embed_ms, fetch_ms, eval_ms, candidates, profiling::snapshot())
}

fn profile_facts(store: &Store, projects: &[String], row: &QueryRow, top_k: usize) -> (f64, ProfileSnapshot) {
    profiling::reset();
    let t = Instant::now();
    let _ = mem_core::facts::search_facts(store, projects, &row.question, &row.as_of, "", false, top_k).expect("profile facts");
    (t.elapsed().as_secs_f64() * 1000.0, profiling::snapshot())
}

pub fn run_profile(mode: &str, data_path: &str, cache_dir: &str, out_path: &str, max_queries: usize, include_soft: bool, include_facts: bool) -> i32 {
    profiling::set_enabled(true);
    let wl = workloads(mode, data_path, cache_dir, max_queries);
    if wl.is_empty() {
        eprintln!("profile-retrieval: no cached databases matched mode={mode} cache_dir={cache_dir}");
        return 2;
    }
    let tmp = tempfile::tempdir().expect("profile tmpdir");
    let mut rows = Vec::new();
    for (wi, w) in wl.iter().enumerate() {
        let db = tmp.path().join(format!("w{wi}.db"));
        copy_db(&w.db, &db);
        let store = Store::open(&db).expect("open profile db");
        let projects = vec![w.project.clone()];
        for row in &w.queries {
            if rows.is_empty() {
                let _ = profile_passage(&store, &projects, row, 10, false);
                profiling::reset();
            }
            let strict = profile_passage(&store, &projects, row, 10, false);
            rows.push(json!({"op":"strict","workload":w.label,"question_id":row.id,"question":row.question,"total_ms":strict.0,"embed_query_ms":strict.1,"fetch_total_ms":strict.2,"evaluate_ms":strict.3,"candidate_count":strict.4,"profile":snap_json(&strict.5)}));
            if include_soft {
                let tk = mem_core::search::plan::planned_top_k(&row.question, 14);
                let soft = profile_passage(&store, &projects, row, tk, true);
                rows.push(json!({"op":"soft","workload":w.label,"question_id":row.id,"question":row.question,"top_k":tk,"total_ms":soft.0,"embed_query_ms":soft.1,"fetch_total_ms":soft.2,"evaluate_ms":soft.3,"candidate_count":soft.4,"profile":snap_json(&soft.5)}));
            }
            if include_facts {
                let tk = mem_core::search::plan::planned_top_k(&row.question, 14);
                let facts = profile_facts(&store, &projects, row, tk);
                rows.push(json!({"op":"facts","workload":w.label,"question_id":row.id,"question":row.question,"top_k":tk,"total_ms":facts.0,"profile":snap_json(&facts.1)}));
            }
        }
    }

    let mut aggregates = serde_json::Map::new();
    for op in ["strict", "soft", "facts"] {
        let op_rows: Vec<&Value> = rows.iter().filter(|r| r["op"] == op).collect();
        if op_rows.is_empty() { continue; }
        let nums = |key: &str| -> Vec<f64> {
            op_rows.iter().filter_map(|r| {
                if key.starts_with("profile/") { r.pointer(&format!("/{}", key)).and_then(Value::as_f64) } else { r[key].as_f64() }
            }).collect()
        };
        let count = |key: &str| -> f64 { nums(key).iter().sum() };
        aggregates.insert(op.to_string(), json!({
            "n": op_rows.len(),
            "total_ms": stat(&nums("total_ms")),
            "embed_query_ms": stat(&nums("embed_query_ms")),
            "fetch_total_ms": stat(&nums("fetch_total_ms")),
            "fetch_fts_dense_ms": stat(&nums("profile/fetch_fts_dense_ms")),
            "evaluate_ms": stat(&nums("evaluate_ms")),
            "rerank_base_ms": stat(&nums("profile/rerank_base_ms")),
            "rerank_late_window_ms": stat(&nums("profile/rerank_late_window_ms")),
            "qa_verify_ms": stat(&nums("profile/qa_verify_ms")),
            "facts_embed_ms": stat(&nums("profile/facts_embed_ms")),
            "facts_search_ms": stat(&nums("total_ms")),
            "facts_rerank_ms": stat(&nums("profile/facts_rerank_ms")),
            "candidate_count_mean": count("candidate_count") / op_rows.len() as f64,
            "rerank_candidates_total": count("profile/rerank_candidates"),
            "rerank_long_passages_total": count("profile/rerank_long_passages"),
            "rerank_late_windows_total": count("profile/rerank_late_windows"),
            "qa_verifier_calls_total": count("profile/qa_verifier_calls"),
            "facts_rerank_candidates_total": count("profile/facts_rerank_candidates"),
            "embed_query_calls_total": count("profile/embed_query_calls"),
            "embed_doc_batches_total": count("profile/embed_doc_batches"),
            "embed_doc_texts_total": count("profile/embed_doc_texts"),
            "rerank_scored_pairs_total": count("profile/rerank_scored_pairs"),
            "qa_windows_scored_total": count("profile/qa_windows_scored"),
            "eligibility_ms": stat(&nums("profile/eligibility_ms")),
            "lexical_bm25_ms": stat(&nums("profile/lexical_bm25_ms")),
            "dense_scan_ms": stat(&nums("profile/dense_scan_ms")),
            "fusion_ms": stat(&nums("profile/fusion_ms")),
            "graph_expand_ms": stat(&nums("profile/graph_expand_ms")),
            "selection_ms": stat(&nums("profile/selection_ms")),
            "acceptance_ms": stat(&nums("profile/acceptance_ms")),
        }));
    }
    let report = json!({"kind":"mem-retrieval-profile.v1","mode":mode,"data":data_path,"cache_dir":cache_dir,"workloads":wl.len(),"operations":rows.len(),"aggregates":aggregates,"rows":rows});
    if let Some(parent) = std::path::Path::new(out_path).parent() { std::fs::create_dir_all(parent).ok(); }
    std::fs::write(out_path, serde_json::to_string_pretty(&report).unwrap()).expect("write profile report");
    println!("profile-retrieval report written to {out_path}");
    0
}
