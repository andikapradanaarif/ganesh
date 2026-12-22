//! LongMemEval-S Mode-1 (offline retrieval) benchmark. Each question ships
//! its own haystack of chat sessions; every haystack is ingested into a fresh
//! store and queried over the live REST surface with zero provider calls,
//! mirroring locomo.rs. Recall is measured at session granularity: a hit
//! means a passage from any answer session appears within the top-k results.
//! `_abs` questions (whose answer session is deliberately absent) score on
//! abstention instead.

use crate::benchutil;
use crate::mode2::{self, Mode2Runtime};
use crate::mode2consolidate;
use mem_core::store::Store;
use mem_core::types::ManifestEntry;
use serde_json::{json, Value};
use std::time::Instant;


fn rss_kb(pid: u32) -> u64 {
    std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn answer_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(|x| x.as_str().map(str::to_string).unwrap_or_else(|| x.to_string().trim_matches('"').to_string())).collect::<Vec<_>>().join("; "),
        other => other.to_string().trim_matches('"').to_string(),
    }
}

/// LongMemEval dates look like `2023/05/20 (Sat) 02:21` — normalize the date
/// part to ISO so occurred_at anchoring and temporal reasoning stay exact.
fn normalize_date(s: &str) -> String {
    let date_part = s.split_whitespace().next().unwrap_or("");
    let parts: Vec<&str> = date_part.split('/').collect();
    if parts.len() == 3 {
        format!("{:0>4}-{:0>2}-{:0>2}", parts[0], parts[1], parts[2])
    } else {
        date_part.to_string()
    }
}

/// Deterministic stratified sample: largest-remainder type allocation,
/// then linearly spaced question-id selection within each type.
fn stratified_sample(data: &[Value], target: usize) -> Vec<usize> {
    let mut by_type: std::collections::BTreeMap<String, Vec<usize>> = std::collections::BTreeMap::new();
    for (i, q) in data.iter().enumerate() {
        by_type.entry(q["question_type"].as_str().unwrap_or("?").to_string()).or_default().push(i);
    }
    for idxs in by_type.values_mut() {
        idxs.sort_by_key(|&i| data[i]["question_id"].as_str().unwrap_or("").to_string());
    }
    let total = data.len();
    if target >= total { return (0..total).collect(); }
    // Largest-remainder allocation: exact proportional shares rounded down,
    // then remaining budget assigned by descending fractional remainder.
    // This never exceeds the caller's LLM cost cap.
    let mut alloc: Vec<(f64,String,usize,usize)> = by_type.iter().map(|(ty,idxs)| {
        let exact=idxs.len() as f64*target as f64/total as f64;
        (exact,ty.clone(),idxs.len(),exact.floor() as usize)
    }).collect();
    alloc.sort_by(|a,b| b.0.fract().partial_cmp(&a.0.fract()).unwrap().then_with(|| a.1.cmp(&b.1)));
    let used:usize=alloc.iter().map(|x| x.3.min(x.2)).sum();
    for x in alloc.iter_mut().take(target.saturating_sub(used)) { x.3+=1; }
    let shares:std::collections::BTreeMap<String,usize>=alloc.into_iter().map(|x|(x.1,x.3.min(x.2))).collect();
    let mut picked: Vec<usize> = Vec::new();
    for (ty,idxs) in &by_type {
        let share=shares[ty].min(idxs.len());
        for k in 0..share {
            let pos=if share==1{0}else{k*(idxs.len()-1)/(share-1)};
            picked.push(idxs[pos]);
        }
    }
    picked.sort_unstable();
    picked.dedup();
    // Deterministic fill pass: rounding and per-type minima can otherwise
    // undershoot max_questions substantially. Stable question-id order makes
    // the fill reproducible while preserving type diversity from round one.
    let mut all: Vec<(String, String, usize)> = data.iter().enumerate()
        .map(|(i,q)| (q["question_type"].as_str().unwrap_or("").into(), q["question_id"].as_str().unwrap_or("").into(), i))
        .collect();
    all.sort();
    for (_,_,i) in all {
        if picked.len() >= target { break; }
        if !picked.contains(&i) { picked.push(i); }
    }
    picked.sort_unstable();
    picked
}

fn ingestion_cache_digest(question: &Value) -> u64 {
    // FNV-1a over the canonical question row plus every input that changes
    // ingestion. Question-row identity (rather than whole-dataset bytes) lets
    // disjoint benchmark shards populate one shared cache safely. This is
    // cache identity, not a security digest.
    let mut h = 0xcbf29ce484222325u64;
    let mut mix = |bytes: &[u8]| {
        for b in bytes { h ^= *b as u64; h = h.wrapping_mul(0x100000001b3); }
    };
    mix(b"lme-ingest-v3\0");
    mix(&serde_json::to_vec(question).unwrap_or_default());
    for var in ["LME_WIN_WORDS", "EMBEDDER_MODEL_DIR", "RERANKER_MODEL_DIR", "QA_VERIFIER_MODEL_DIR", "RERANK_CASCADE_TOP_N"] {
        mix(var.as_bytes());
        mix(mem_brand::env_var(var).unwrap_or_default().as_bytes());
    }
    // Manifest- and cascade-aware bundle material, shared with the QA
    // checkpoint provenance: in-place mem_model.json edits, custom weights,
    // config/tokenizer changes, and the optional fast cascade stage all
    // invalidate ingestion caches exactly like retrieval checkpoints. The
    // material is question-invariant and model files never change mid-run in
    // any supported workflow, so the ~100 MB of weights hashing is computed
    // once per process rather than once per question.
    static MODEL_MATERIAL: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    let material = MODEL_MATERIAL.get_or_init(|| {
        let mut material = Vec::new();
        for (var, rel) in [("EMBEDDER_MODEL_DIR", "fixtures/embedder-model"), ("RERANKER_MODEL_DIR", "fixtures/reranker-model"), ("QA_VERIFIER_MODEL_DIR", "fixtures/qa-verifier-model")] {
            let dir = mem_brand::env_var(var).unwrap_or_else(|_| rel.into());
            crate::checkpoint::model_dir_material(&mut material, &dir);
        }
        if let Ok(fast_dir) = mem_brand::env_var("RERANK_FAST_MODEL_DIR") {
            if !fast_dir.is_empty() {
                crate::checkpoint::model_dir_material(&mut material, &fast_dir);
            }
        }
        material
    });
    mix(material);
    h
}

fn sqlite_sidecar(path: &std::path::Path, suffix: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(format!("{}{suffix}", path.display()))
}

fn remove_sqlite_sidecars(path: &std::path::Path) {
    for suffix in ["-wal", "-shm", "-journal"] {
        std::fs::remove_file(sqlite_sidecar(path, suffix)).ok();
    }
}

fn sqlite_tmp_path(path: &std::path::Path, label: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let base = path.file_name().map(|s| s.to_string_lossy()).unwrap_or_else(|| "db".into());
    let name = format!("{base}.{label}-{nanos}.tmp");
    path.with_file_name(name)
}

fn validate_sqlite_cache(path: &std::path::Path, expected_revisions: usize) -> Result<mem_core::store::SnapshotStats, String> {
    let stats = Store::validate_snapshot(path).map_err(|e| format!("invalid sqlite cache {}: {e}", path.display()))?;
    if stats.revisions != expected_revisions {
        return Err(format!("invalid sqlite cache {}: revisions={} expected={}", path.display(), stats.revisions, expected_revisions));
    }
    Ok(stats)
}

fn save_sqlite_cache(src: &std::path::Path, dst: &std::path::Path, expected_revisions: usize) -> Result<(), String> {
    let tmp = sqlite_tmp_path(dst, "save");
    std::fs::remove_file(&tmp).ok();
    let result = (|| {
        Store::snapshot_database(src, &tmp).map_err(|e| format!("sqlite snapshot {} -> {}: {e}", src.display(), tmp.display()))?;
        validate_sqlite_cache(&tmp, expected_revisions)?;
        std::fs::rename(&tmp, dst).map_err(|e| format!("atomic cache publish {} -> {}: {e}", tmp.display(), dst.display()))?;
        remove_sqlite_sidecars(dst);
        Ok(())
    })();
    if result.is_err() {
        std::fs::remove_file(&tmp).ok();
    }
    result
}

fn restore_sqlite_cache(src: &std::path::Path, dst: &std::path::Path, expected_revisions: usize) -> Result<bool, String> {
    if !src.exists() {
        return Ok(false);
    }
    validate_sqlite_cache(src, expected_revisions)?;
    let tmp = sqlite_tmp_path(dst, "restore");
    std::fs::remove_file(&tmp).ok();
    let result = (|| {
        Store::snapshot_database(src, &tmp).map_err(|e| format!("sqlite snapshot {} -> {}: {e}", src.display(), tmp.display()))?;
        validate_sqlite_cache(&tmp, expected_revisions)?;
        std::fs::rename(&tmp, dst).map_err(|e| format!("atomic cache restore {} -> {}: {e}", tmp.display(), dst.display()))?;
        remove_sqlite_sidecars(dst);
        Ok(true)
    })();
    if result.is_err() {
        std::fs::remove_file(&tmp).ok();
    }
    result
}

// ---------------------------------------------------------------------------
// Batched concurrent-eval and per-question checkpoint infrastructure
// ---------------------------------------------------------------------------

/// Everything one question contributes to the run-wide aggregates. Kept
/// self-contained so a question is a checkpointable unit and folding order
/// stays strictly selection order regardless of eval scheduling.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct QDelta {
    acct: mode2::ProviderAccounting,
    arm_a: mode2::ArmStats,
    arm_b: mode2::ArmStats,
    arm_facts_only: mode2::ArmStats,
    arm_strict: mode2::ArmStats,
    arm_full: mode2::ArmStats,
    lat: Vec<f64>,
    profile_lat: Vec<f64>,
    fact_lat: Vec<f64>,
    consolidated_passage_lat: Vec<f64>,
    bundle_lat: Vec<f64>,
    qtype: String,
    is_abs: bool,
    valid_response: bool,
    abs_correct_hit: bool,
    recall_counted: bool,
    hits: [bool; 3],
    uncertain: bool,
    qrow: Value,
    cites_checked: usize,
    cites_ok: usize,
    unique_opens: usize,
    attempted: usize,
    scored: usize,
    retrieval_errors: usize,
    failed: bool,
    profiles_gated_in: u64,
    profiles_gated_out: u64,
    profile_compaction: benchutil::ProfileCompactionTotals,
    consolidation_rows: Vec<Value>,
    consolidated_cache_hit: bool,
    ingest_ms: f64,
    peak_rss_kb: u64,
    tier_counts: std::collections::HashMap<String, usize>,
    pass1_tier_counts: std::collections::HashMap<String, usize>,
    consolidated_tier_counts: std::collections::HashMap<String, usize>,
    l4_candidates_total: usize,
    l4_passages_selected_total: usize,
}

impl QDelta {
    fn instrument_errors(&self) -> usize {
        self.retrieval_errors
            + self.arm_a.instrument_errors
            + self.arm_b.instrument_errors
            + self.arm_facts_only.instrument_errors
            + self.arm_strict.instrument_errors
            + self.arm_full.instrument_errors
    }
}

/// Immutable per-question inputs for the remote evaluation stages, collected
/// during strictly sequential local retrieval in stage A.
struct LmeWork {
    question: String,
    gold: String,
    eval_cat: String,
    is_abs: bool,
    qdate: String,
    route_session: Option<String>,
    resp: Value,
    reader_resp: Value,
    brief1: Value,
    brief1_error: Option<String>,
    valid_response: bool,
    reader_valid: bool,
    strict_verif_valid: bool,
    consolidation_text: String,
    has_pass2: bool,
    consolidation_error: Option<String>,
    resp2: Value,
    resp2_valid: bool,
    facts_valid: bool,
    profile_valid: bool,
    facts_resp: Option<Value>,
    attachment: Option<(Vec<Value>, Value)>,
    brief2: Value,
    brief2_error: Option<String>,
}

#[derive(Default)]
struct LmeEvals {
    verbatim: Option<mode2::Mode2QuestionOutcome>,
    strict: Option<mode2::Mode2QuestionOutcome>,
    full: Option<(mode2::Mode2QuestionOutcome, bool)>,
    cons: Option<(mode2::Mode2QuestionOutcome, Option<mode2::Mode2QuestionOutcome>)>,
}

fn eval_lme_item(m2: &Mode2Runtime, w: &LmeWork, acct: &mut mode2::ProviderAccounting) -> LmeEvals {
    let mut out = LmeEvals::default();
    if m2.reader.is_none() {
        return out;
    }
    let session = w.route_session.as_deref();
    out.verbatim = Some(if !w.reader_valid {
        mode2::instrumentation_outcome("search instrumentation error: no valid soft retrieval response".to_string())
    } else if let Some(err) = &w.brief1_error {
        mode2::instrumentation_outcome(format!("brief instrumentation error: {err}"))
    } else {
        mode2::evaluate_question(
            m2,
            mode2::Mode2QuestionInput { question: &w.question, gold_answer: &w.gold, is_adversarial: w.is_abs, category: &w.eval_cat, as_of: &w.qdate, session_id: session },
            &w.reader_resp,
            &w.brief1,
            acct,
        )
    });
    if m2.strict_control {
        out.strict = Some(if !w.valid_response || !w.strict_verif_valid {
            mode2::instrumentation_outcome("search instrumentation error: no valid strict retrieval response".to_string())
        } else if let Some(err) = &w.brief1_error {
            mode2::instrumentation_outcome(format!("brief instrumentation error: {err}"))
        } else {
            mode2::evaluate_question(
                m2,
                mode2::Mode2QuestionInput { question: &w.question, gold_answer: &w.gold, is_adversarial: w.is_abs, category: &w.eval_cat, as_of: &w.qdate, session_id: session },
                &w.resp,
                &w.brief1,
                acct,
            )
        });
    }
    if m2.full_context_control {
        let mut transcript = w.consolidation_text.clone();
        let mut truncated = false;
        if transcript.split_whitespace().count() > m2.full_context_max_words {
            transcript = transcript.split_whitespace().take(m2.full_context_max_words).collect::<Vec<_>>().join(" ");
            truncated = true;
        }
        let full_out = mode2::evaluate_full_context(
            m2,
            mode2::Mode2QuestionInput { question: &w.question, gold_answer: &w.gold, is_adversarial: w.is_abs, category: &w.eval_cat, as_of: &w.qdate, session_id: session },
            &transcript,
            truncated,
            acct,
        );
        out.full = Some((full_out, truncated));
    }
    if w.has_pass2 {
        out.cons = Some(mode2::evaluate_consolidated_arms(m2.consolidate_profile == "facts", w.profile_valid, w.attachment.is_some(), acct, |with_profile, acct| {
            if !w.resp2_valid {
                mode2::instrumentation_outcome("search instrumentation error: no valid consolidated retrieval response".to_string())
            } else if !w.facts_valid {
                mode2::instrumentation_outcome("facts search instrumentation error: no valid facts response".to_string())
            } else if with_profile && !w.profile_valid {
                mode2::instrumentation_outcome("entity profile instrumentation error: invalid response or citation".to_string())
            } else if let Some(err) = &w.brief2_error {
                mode2::instrumentation_outcome(format!("consolidated brief instrumentation error: {err}"))
            } else {
                mode2::evaluate_question_dual(
                    m2,
                    mode2::Mode2QuestionInput { question: &w.question, gold_answer: &w.gold, is_adversarial: w.is_abs, category: &w.eval_cat, as_of: &w.qdate, session_id: session },
                    &w.resp2,
                    &w.brief2,
                    w.facts_resp.as_ref(),
                    if with_profile { w.attachment.as_ref().map(|(p, s)| (p.as_slice(), s)) } else { None },
                    acct,
                )
            }
        }));
    }
    out
}

struct LmeCtx<'a> {
    data: &'a [Value],
    selection: &'a [usize],
    m2: &'a Mode2Runtime,
    top_k: usize,
    cache_dir: &'a str,
    tmp_dir: &'a std::path::Path,
    mode2_active: bool,
}

/// Stage A for one question: ingestion, strictly sequential local retrieval,
/// citation auditing and consolidation — every local mem-server interaction,
/// all uncontended. Returns the partial delta (remote-eval arms still empty)
/// plus the immutable work item for the parallel eval stage.
fn stage_a_question(ctx: &LmeCtx<'_>, qi: usize) -> Result<(QDelta, LmeWork), ()> {
    let m2 = ctx.m2;
    let top_k = ctx.top_k;
    let cache_dir = ctx.cache_dir;
    let tmp = ctx.tmp_dir;
    let mode2_active = ctx.mode2_active;
    let di = ctx.selection[qi];
    let q = &ctx.data[di];
    let qid = q["question_id"].as_str().unwrap_or("q");
    let route_session = m2.session_header.as_ref().map(|_| format!("mem-lme-{}", mode2::session_component(qid)));
    let qtype = q["question_type"].as_str().unwrap_or("?");
    let is_abs = qid.ends_with("_abs");
    let question = q["question"].as_str().unwrap_or("");
    let sessions = q["haystack_sessions"].as_array().cloned().unwrap_or_default();
    let sess_ids: Vec<String> = q["haystack_session_ids"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default();
    let dates: Vec<String> = q["haystack_dates"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default();
    let answers: Vec<String> = q["answer_session_ids"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default();

    let snap_dir = tmp.join(format!("snaps-{qi}"));
    std::fs::create_dir_all(&snap_dir).unwrap();
    let facts_dir = tmp.join(format!("facts-{qi}"));
    std::fs::create_dir_all(&facts_dir).unwrap();
    let mut entries: Vec<ManifestEntry> = Vec::new();
    let mut d = QDelta::default();
    let unique_opens = std::cell::Cell::new(0usize);
    let mut consolidation_text = String::new();
    let mut min_date = String::new();
    let mut max_date = String::new();
    let mut seen_entries: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut dedup_n = 0usize;
    for (si, sess) in sessions.iter().enumerate() {
        let sid = sess_ids.get(si).cloned().unwrap_or_else(|| format!("s{si}"));
        let date = normalize_date(dates.get(si).map(String::as_str).unwrap_or(""));
        let mut text = format!("Chat session {sid} on {date}\n\n");
        if min_date.is_empty() || date < min_date { min_date = date.clone(); }
        if max_date.is_empty() || date > max_date { max_date = date.clone(); }
        let turns: Vec<&Value> = sess.as_array().map(|a| a.iter().collect()).unwrap_or_default();
        consolidation_text.push_str(&format!("Chat session {sid} on {date}\n"));
        for t in &turns {
            let role = t["role"].as_str().unwrap_or("user");
            let body = t["content"].as_str().unwrap_or("");
            let anchored = mem_core::temporal::anchor_relative_dates(body, &date).replace('\n', " ");
            consolidation_text.push_str(&format!("[{sid}] [{date}] {role}: {anchored}\n"));
        }
        consolidation_text.push('\n');
        // Word-budgeted overlapping windows (replacing blind 6-turn stride-3):
        // assistant turns in this corpus run 180-250 words while user turns
        // are 2-30, so fixed 6-turn windows ballooned past 600 words — deep
        // inside embedder/reranker truncation, which starved exactly the
        // assistant-heavy evidence. Units are turn-aligned; a single turn
        // longer than the budget splits into overlapping word chunks that
        // keep their [sid] [date] role headers with a continuation marker.
        // MEM_LME_WIN_WORDS=0 selects the legacy 6-turn stride-3
        // chunking so the two ingestion modes can A/B on identical data.
        let budget: usize = mem_brand::env_var("LME_WIN_WORDS").ok().and_then(|v| v.parse().ok()).unwrap_or(200);
        if budget == 0 {
            let win = 6usize;
            let stride = 3usize;
            let mut start = 0usize;
            while start < turns.len().max(1) {
                let end = (start + win).min(turns.len());
                if end == 0 {
                    break;
                }
                text.push_str(&format!("(session {sid}, {date})\n"));
                for t in &turns[start..end] {
                    let role = t["role"].as_str().unwrap_or("user");
                    let body = t["content"].as_str().unwrap_or("");
                    let anchored = mem_core::temporal::anchor_relative_dates(body, &date);
                    let single = anchored.replace('\n', " ");
                    text.push_str(&format!("[{sid}] [{date}] {role}: {single}\n"));
                }
                text.push('\n');
                if end == turns.len() {
                    break;
                }
                start += stride;
            }
        } else {
        let overlap: usize = 50;
        let mut units: Vec<String> = Vec::new();
        for t in &turns {
            let role = t["role"].as_str().unwrap_or("user");
            let body = t["content"].as_str().unwrap_or("");
            let anchored = mem_core::temporal::anchor_relative_dates(body, &date);
            let single = anchored.replace('\n', " ");
            let words: Vec<&str> = single.split_whitespace().collect();
            let hdr = format!("[{sid}] [{date}] {role}: ");
            let hdr_words = hdr.split_whitespace().count() + 2;
            if words.len() + hdr_words <= budget {
                units.push(format!("{hdr}{single}"));
            } else {
                // Long turn: split into overlapping word-budgeted chunks.
                let chunk = budget.saturating_sub(hdr_words).max(40);
                let step = chunk.saturating_sub(overlap).max(1);
                let mut wstart = 0usize;
                let mut part = 0usize;
                while wstart < words.len() {
                    let wend = (wstart + chunk).min(words.len());
                    let seg = words[wstart..wend].join(" ");
                    let marker = if part == 0 { String::new() } else { format!(" (cont. {})", part + 1) };
                    units.push(format!("{hdr}{seg}{marker}"));
                    if wend == words.len() {
                        break;
                    }
                    wstart += step;
                    part += 1;
                }
            }
        }
        // Greedily pack units into budget-bounded windows, carrying the
        // trailing short unit forward so cross-unit context survives the
        // boundary (the overlap role stride-3 played for turns).
        let mut windows: Vec<Vec<String>> = Vec::new();
        let mut cur: Vec<String> = Vec::new();
        let mut cur_words = 0usize;
        for u in units {
            let uw = u.split_whitespace().count();
            if cur_words + uw > budget && !cur.is_empty() {
                windows.push(std::mem::take(&mut cur));
                cur_words = 0;
            }
            cur_words += uw;
            cur.push(u);
        }
        if !cur.is_empty() {
            windows.push(cur);
        }
        for w in &windows {
            text.push_str(&format!("(session {sid}, {date})\n"));
            for line in w {
                text.push_str(line);
                text.push('\n');
            }
            text.push('\n');
        }
        }
        let _fname = format!("{sid}.txt");
        let bytes = text.as_bytes().to_vec();
        // The dataset legitimately repeats sessions within one haystack:
        // identical re-imports are redundant (the store rejects them as
        // digest conflicts). Exact duplicates are skipped; a same-id
        // session with different content is dataset ambiguity and gets a
        // deduplicated id so ingestion can proceed.
        let sha = mem_core::citation::sha256_hex(&bytes);
        match seen_entries.get(sid.as_str()) {
            Some(prev) if *prev == sha => continue,
            Some(_) => {
                dedup_n += 1;
            }
            None => {}
        }
        let eff_sid = if seen_entries.contains_key(sid.as_str()) {
            format!("{sid}-r{dedup_n}")
        } else {
            sid.clone()
        };
        seen_entries.insert(sid.clone(), sha.clone());
        let revision = format!("{eff_sid}-a1");
        let fact_passages: Vec<Value> = mem_core::segment::segment(&text)
            .iter()
            .map(|p| json!({"passage_id": format!("{revision}#p{}", p.seq), "text": p.text}))
            .collect();
        std::fs::write(
            facts_dir.join(format!("{eff_sid}.json")),
            json!({"session_id": eff_sid, "occurred_at": date, "passages": fact_passages}).to_string(),
        ).unwrap();
        let fname = format!("{eff_sid}.txt");
        std::fs::write(snap_dir.join(&fname), &bytes).unwrap();
        entries.push(ManifestEntry {
            article_id: eff_sid.clone(),
            title: format!("session {sid}"),
            pageid: 0,
            revision: format!("{eff_sid}-a1"),
            revision_url: String::new(),
            publisher: "longmemeval".to_string(),
            url: String::new(),
            license: "benchmark fixture".to_string(),
            license_url: String::new(),
            permission: "benchmark fixture".to_string(),
            retrieved: String::new(),
            bytes: bytes.len() as u64,
            sha256: mem_core::citation::sha256_hex(&bytes),
            file: fname.clone(),
            family: "longmemeval".to_string(),
            effective_from: None,
            effective_until: None,
            occurred_at: Some(date),
            author: "user & assistant".to_string(),
            source_type: "conversation".to_string(),
            project: qid.to_string(),
            scope: String::new(),
            authority: 0,
            supersedes: None,
            supersede_mode: String::new(),
            claim_key: String::new(),
            audience: String::new(),
            supports: vec![],
        });
    }

    let t0 = Instant::now();
    let db_path = tmp.join(format!("q{qi}.db"));
    let policy_path = tmp.join(format!("q{qi}-policy.json"));
    std::fs::write(
        &policy_path,
        json!({"keys": {"owner-key": {"installation": "bench-owner", "projects": [qid], "owner": true}, "agent-key": {"installation": "bench-agent", "projects": [qid]}}}).to_string(),
    )
    .unwrap();
    let cache_key = format!("{}-{:016x}", qid.replace(['/', '\\'], "_"), ingestion_cache_digest(q));
    let ingest_cache_path = if cache_dir.is_empty() { None } else { Some(std::path::PathBuf::from(cache_dir).join(format!("{cache_key}.db"))) };
    let cached = match &ingest_cache_path {
        Some(p) => match restore_sqlite_cache(p, &db_path, entries.len()) {
            Ok(hit) => hit,
            Err(e) => {
                eprintln!("longmemeval ingest cache restore failed for {qid}: {e}");
                false
            }
        },
        None => false,
    };
    if !cached {
        let mut store = Store::open(&db_path).expect("open");
        for entry in &entries {
            let bytes = std::fs::read(snap_dir.join(&entry.file)).unwrap();
            store.import_snapshot(entry, &bytes).expect("import");
        }
        store.rebuild_index().expect("rebuild");
        drop(store);
        if let Some(p) = &ingest_cache_path {
            std::fs::create_dir_all(cache_dir).ok();
            if let Err(e) = save_sqlite_cache(&db_path, p, entries.len()) {
                eprintln!("longmemeval ingest cache save failed for {qid}: {e}");
            }
        }
    }
    let consolidation_path = tmp.join(format!("consolidation-{qi}.txt"));
    std::fs::write(&consolidation_path, &consolidation_text).unwrap();
    d.ingest_ms += t0.elapsed().as_secs_f64() * 1000.0;

    let transport_id = match &m2.consolidator {
        Some(crate::mode2::Transport::Command(cmd)) => format!("cmd:{cmd}"),
        Some(crate::mode2::Transport::OpenAi { url, model, .. }) => format!("openai:{url}:{model}"),
        None => "none".to_string(),
    };
    let cache_material = format!("{}|{}|{cache_key}|{}|{}|{}", benchutil::CONSOLIDATED_CACHE_WRITE_VERSION, benchutil::FACTS_EXTRACTOR_PROMPT_VERSION, m2.consolidate_profile, transport_id, m2.consolidate_reasoning_effort.as_deref().unwrap_or("default"));
    let chash = mem_core::citation::sha256_hex(cache_material.as_bytes());
    let ckey = format!("{}.facts-{}.db", cache_key, &chash[..16]);
    let consolidated_cache = if cache_dir.is_empty() || m2.consolidate_profile != "facts" { None } else { Some(std::path::PathBuf::from(cache_dir).join(&ckey)) };
    let mut preconsolidated = false;
    if let Some(p) = &consolidated_cache {
        match restore_sqlite_cache(p, &db_path, entries.len()) {
            Ok(hit) => { preconsolidated = hit; if hit { d.consolidated_cache_hit = true; } }
            Err(e) => {
                eprintln!("longmemeval consolidated cache restore failed for {qid}: {e}");
                d.consolidation_rows.push(json!({"question_id": qid, "cache": "consolidated-restore-failed", "error": e}));
            }
        }
    }

    if !preconsolidated && mem_brand::env_var("REQUIRE_CONSOLIDATED_CACHE").as_deref() == Ok("1") {
        eprintln!("required consolidated cache missing for {qid}");
        return Err(());
    }
    let mut server = benchutil::spawn_server(&db_path, &policy_path);
    let mut citations = benchutil::CitationCache::new(&server.rest, "owner-key", &unique_opens);

    let qdate = normalize_date(q["question_date"].as_str().unwrap_or(""));
    let t = Instant::now();
    d.attempted = 1;
    // H13: retrieval-only runs with an explicit --search-mode adaptive
    // genuinely execute adaptive retrieval as the Mode-1 measurement; the
    // strict legacy default stays bit-identical.
    let retrieval_only_adaptive = m2.reader.is_none() && m2.search_adaptive;
    // S4: identical effective width in both retrieval-only arms — see
    // locomo.rs. Legacy stays bit-identical; adaptive answers the same
    // width request.
    let mode1_k = benchutil::mode1_effective_top_k(top_k);
    let resp = if retrieval_only_adaptive {
        benchutil::search_soft_m2(&server.rest, "owner-key", question, mode1_k, Some(&qdate), false, true, m2.max_tier.as_deref())
    } else {
        benchutil::HTTP.post(&format!("{}/v1/search", server.rest))
            .send_json(json!({"query": question, "key": "owner-key", "top_k": mode1_k, "as_of": qdate}))
            .ok()
            .and_then(|r| r.into_json::<Value>().ok())
            .unwrap_or(json!({"status": "error"}))
    };
    d.lat.push(t.elapsed().as_secs_f64() * 1000.0);

    // Keep the measured Mode-1 retrieval strict; the reader arm alone
    // opts into soft abstention through a separate request.
    let reader_resp = if m2.reader.is_some() {
        benchutil::search_soft_m2(&server.rest, "owner-key", question, mem_core::search::plan::planned_top_k(question, top_k.max(14)), Some(&qdate), true, m2.search_adaptive, m2.max_tier.as_deref())
    } else {
        resp.clone()
    };
    if let Some(exec) = reader_resp.get("execution") {
        let tier = exec["tier_executed"].as_str().unwrap_or("?");
        *d.tier_counts.entry(tier.to_string()).or_insert(0) += 1;
        *d.pass1_tier_counts.entry(tier.to_string()).or_insert(0) += 1;
        d.l4_candidates_total += exec["l4_candidates_found"].as_u64().unwrap_or(0) as usize;
        d.l4_passages_selected_total += exec["l4_passages_selected"].as_u64().unwrap_or(0) as usize;
    }

    let status = resp["status"].as_str().unwrap_or("error");
    let valid_response = matches!(status, "ok" | "insufficient_context" | "conflicting_evidence");
    if valid_response {
        d.scored = 1;
    } else {
        d.retrieval_errors = 1;
        d.failed = true;
    }
    let confidence = resp["confidence"].as_str().unwrap_or("");
    if confidence == "uncertain" {
        d.uncertain = true;
    }

    let mut strict_verif = benchutil::EvidenceVerification::default();
    if mode2_active {
        strict_verif = benchutil::verify_citations(&mut citations, &resp);
        d.cites_checked += strict_verif.references_checked;
        d.cites_ok += strict_verif.references_verified;
    } else {
        let (c, o) = benchutil::verify_first_citation_mode1(&server.rest, "owner-key", &resp);
        unique_opens.set(unique_opens.get() + c);
        d.cites_checked += c;
        d.cites_ok += o;
    }

    let texts: Vec<String> = resp["passages"]
        .as_array()
        .map(|a| a.iter().filter_map(|p| p["text"].as_str().map(String::from)).collect())
        .unwrap_or_default();

    // Session-granularity recall mirrors the strict contract: the session id
    // is embedded in every ingested turn line as `[<sid>]`, so a hit is
    // textual presence in the returned passage.
    let mut hits = [false, false, false];
    let recall_counted = valid_response && !is_abs;
    if recall_counted {
        for (k, n) in [("r3", 3usize), ("r5", 5usize), ("r10", 10usize)] {
            let hit = answers.iter().any(|ans| texts.iter().take(n).any(|t| t.contains(&format!("[{ans}]"))));
            let idx = match k { "r3" => 0, "r5" => 1, _ => 2 };
            hits[idx] = hit;
        }
    }
    d.qtype = qtype.to_string();
    d.is_abs = is_abs;
    d.valid_response = valid_response;
    d.abs_correct_hit = valid_response && is_abs && (status == "insufficient_context" || confidence == "uncertain");
    d.recall_counted = recall_counted;
    d.hits = hits;

    // ---- Pass-1 local inputs: brief fetch and soft-payload citation audit
    // stay sequential inside stage A.
    let mut brief1 = Value::Null;
    let mut brief1_error: Option<String> = None;
    let mut reader_valid = false;
    if m2.reader.is_some() {
        let (brief, brief_error) = match benchutil::brief(&server.rest, "owner-key", qid, Some(&qdate)) {
            Ok(b) => {
                let verif = benchutil::verify_brief_citations(&mut citations, &b);
                d.cites_checked += verif.references_checked;
                d.cites_ok += verif.references_verified;
                let err = (!verif.is_valid()).then(|| format!("brief citation integrity failure: {verif:?}"));
                (b, err)
            }
            Err(e) => {
                eprintln!("longmemeval brief failed for {qid}: {e}");
                (Value::Null, Some(e))
            }
        };
        brief1 = brief;
        brief1_error = brief_error;
        // The soft reader payload is verified through the same citation
        // cache as the strict response: overlapping passages cost zero
        // extra opens, while any broken citation in the payload the
        // reader actually saw becomes an instrumentation error.
        let reader_verif = benchutil::verify_citations(&mut citations, &reader_resp);
        d.cites_checked += reader_verif.references_checked;
        d.cites_ok += reader_verif.references_verified;
        let reader_status = reader_resp["status"].as_str().unwrap_or("error");
        reader_valid = benchutil::retrieval_valid(reader_status, &reader_verif);
    }

    // ---- Consolidation: sequential write-time work through the real
    // mem-capture binary, exactly as before.
    let mut consolidation_succeeded = false;
    let mut consolidation_error: Option<String> = None;
    let mut resp2 = Value::Null;
    let mut resp2_valid = false;
    let mut facts_resp: Option<Value> = None;
    let mut facts_valid = false;
    let mut profile_valid = false;
    let mut attachment: Option<(Vec<Value>, Value)> = None;
    let mut brief2 = Value::Null;
    let mut brief2_error: Option<String> = None;
    if m2.consolidator.is_some() {
        if preconsolidated {
            d.consolidation_rows.push(json!({"question_id": qid, "cache": "consolidated-hit"}));
            consolidation_succeeded = true;
        } else {
            citations = benchutil::CitationCache::new(&server.rest, "owner-key", &unique_opens);
            match mode2consolidate::consolidate_direct(
                &mode2consolidate::ConsolidationContext {
                    runtime: m2,
                    input_path: &consolidation_path,
                    store_path: &db_path,
                    facts_sessions_dir: Some(&facts_dir),
                    project: qid,
                    rest: &server.rest,
                    writer_key: "agent-key",
                    owner_key: "owner-key",
                    min_date: &min_date,
                    max_date: &max_date,
                    session_id: route_session.as_deref(),
                },
                &mut d.acct,
            ) {
                Ok(v) => { consolidation_succeeded = true; d.consolidation_rows.push(json!({"question_id": qid, "result": v})) },
                Err(e) => {
                    eprintln!("longmemeval consolidation failed for {qid}: {e}");
                    d.consolidation_rows.push(json!({"question_id": qid, "error": e}));
                    d.arm_b.instrument_errors += 1;
                    d.failed = true;
                    consolidation_error = Some(e);
                }
            }
        }
        if m2.reader.is_some() && consolidation_error.is_none() {
            let (brief, brief_error) = match benchutil::brief(&server.rest, "owner-key", qid, Some(&qdate)) {
                Ok(b) => {
                    let verif = benchutil::verify_brief_citations(&mut citations, &b);
                    d.cites_checked += verif.references_checked;
                    d.cites_ok += verif.references_verified;
                    let err = (!verif.is_valid()).then(|| format!("brief citation integrity failure: {verif:?}"));
                    (b, err)
                }
                Err(e) => {
                    eprintln!("longmemeval consolidated brief failed for {qid}: {e}");
                    (Value::Null, Some(e))
                }
            };
            brief2 = brief;
            brief2_error = brief_error;
            // Retrieval-bundle latency is the sum of the endpoint calls
            // only; benchmark-side citation auditing is excluded because
            // each component is timed separately.
            let retr = benchutil::consolidated_retrieval(
                &server.rest, &mut citations, m2.consolidate_profile == "facts", question, top_k, Some(&qdate), &mut d.profile_compaction,
                &m2.profile_packing, m2.profile_token_budget, m2.search_adaptive, m2.max_tier.as_deref(),
            );
            if let Some(exec) = retr.resp["execution"].as_object() {
                if let Some(tier) = exec["tier_executed"].as_str() {
                    *d.tier_counts.entry(tier.to_string()).or_insert(0) += 1;
                    *d.consolidated_tier_counts.entry(tier.to_string()).or_insert(0) += 1;
                    d.l4_candidates_total += exec["l4_candidates_found"].as_u64().unwrap_or(0) as usize;
                    d.l4_passages_selected_total += exec["l4_passages_selected"].as_u64().unwrap_or(0) as usize;
                }
            }
            d.consolidated_passage_lat.push(retr.passage_ms);
            if let Some(ms) = retr.fact_ms { d.fact_lat.push(ms); }
            if let Some(ms) = retr.profile_ms { d.profile_lat.push(ms); }
            d.bundle_lat.push(retr.bundle_ms);
            d.cites_checked += retr.cites_checked;
            d.cites_ok += retr.cites_ok;
            if m2.consolidate_profile == "facts" {
                if retr.profile_gated_in { d.profiles_gated_in += 1; } else { d.profiles_gated_out += 1; }
            }
            resp2 = retr.resp;
            resp2_valid = retr.resp_valid;
            facts_resp = retr.facts_resp;
            facts_valid = retr.facts_valid;
            profile_valid = retr.profile_valid;
            attachment = retr.compacted.as_ref().zip(retr.profile_resp.as_ref())
                .filter(|(result, _)| !result.profiles.is_empty())
                .map(|(result, pr)| (result.profiles.clone(), pr["status"].clone()));
        }
    }

    let gold = answer_text(&q["answer"]);
    let eval_cat = if is_abs { "_abs" } else { qtype };
    let work = LmeWork {
        question: question.to_string(),
        gold,
        eval_cat: eval_cat.to_string(),
        is_abs,
        qdate: qdate.clone(),
        route_session,
        resp: resp.clone(),
        reader_resp,
        brief1,
        brief1_error,
        valid_response,
        reader_valid,
        strict_verif_valid: strict_verif.is_valid(),
        // The full transcript is only needed by the full-context control
        // arm; when that arm is off the work item drops it so batch memory
        // stays bounded by the compact retrieval payloads.
        consolidation_text: if m2.full_context_control { consolidation_text.clone() } else { String::new() },
        has_pass2: m2.consolidator.is_some() && m2.reader.is_some() && consolidation_error.is_none(),
        consolidation_error,
        resp2,
        resp2_valid,
        facts_valid,
        profile_valid,
        facts_resp,
        attachment,
        brief2,
        brief2_error,
    };

    // qrow skeleton: the mode2 object is assembled in stage C.
    let mut qrow = json!({
        "question_id": q["question_id"].as_str().unwrap_or(""),
        "question_type": qtype,
        "status": status,
        "confidence": confidence,
        "r3": hits[0],
        "r5": hits[1],
        "r10": hits[2],
    });
    if !valid_response {
        qrow["instrument_error"] = json!("invalid retrieval response");
    }
    d.qrow = qrow;

    d.peak_rss_kb = d.peak_rss_kb.max(rss_kb(server.child.id()));
    server.child.kill().ok();
    let _ = server.child.wait();
    if consolidation_succeeded && !preconsolidated && !cache_dir.is_empty() {
        std::fs::create_dir_all(cache_dir).ok();
        let cache_path = std::path::PathBuf::from(cache_dir).join(&ckey);
        if let Err(e) = save_sqlite_cache(&db_path, &cache_path, entries.len()) {
            eprintln!("longmemeval consolidated cache save failed for {qid}: {e}");
            d.consolidation_rows.push(json!({"question_id": qid, "cache": "consolidated-save-failed", "error": e}));
        }
    }
    std::fs::remove_dir_all(&snap_dir).ok();
    d.unique_opens = unique_opens.get();
    Ok((d, work))
}

/// One batch: stage A per question (strictly sequential, one mem-server
/// alive at a time), stage B bounded parallel remote eval, stage C
/// deterministic ordered reduction plus checkpoint writes.
fn process_batch(ctx: &LmeCtx<'_>, batch: &[usize], ckpt: &Option<(std::path::PathBuf, String)>) -> Result<Vec<(usize, QDelta)>, ()> {
    let mut items: Vec<(usize, QDelta, LmeWork)> = Vec::new();
    for &qi in batch {
        let (d, w) = stage_a_question(ctx, qi)?;
        items.push((qi, d, w));
    }
    let m2 = ctx.m2;
    if m2.reader.is_none() {
        // No remote evaluation at all: stage B is empty, but stage C still
        // assembles the consolidation error rows exactly as the inline loop
        // did, and checkpoint writes apply unchanged.
        let mut out = Vec::new();
        for (qi, mut d, w) in items {
            let ev = LmeEvals::default();
            finish_question(ctx, &mut d, &w, &ev);
            maybe_write_checkpoint(ctx, ckpt, qi, &d);
            out.push((qi, d));
        }
        return Ok(out);
    }
    let works: Vec<&LmeWork> = items.iter().map(|(_, _, w)| w).collect();
    let eval_closure = |w: &&LmeWork, acct: &mut mode2::ProviderAccounting| eval_lme_item(m2, w, acct);
    let evals = mode2::par_eval(&works, m2.eval_concurrency, &eval_closure);
    let mut out = Vec::new();
    for ((qi, mut d, w), (ev, item_acct)) in items.into_iter().zip(evals) {
        d.acct.merge(&item_acct);
        finish_question(ctx, &mut d, &w, &ev);
        maybe_write_checkpoint(ctx, ckpt, qi, &d);
        out.push((qi, d));
    }
    Ok(out)
}

/// Stage C for one question: arm recording in exact original order and the
/// mode2 row assembly.
fn finish_question(ctx: &LmeCtx<'_>, d: &mut QDelta, w: &LmeWork, ev: &LmeEvals) {
    let m2 = ctx.m2;
    let mut mode2_row = serde_json::Map::new();
    if m2.reader.is_some() {
        let cat = w.eval_cat.as_str();
        if let Some(v) = &ev.verbatim {
            if d.arm_a.record_outcome(cat, w.is_abs, v) {
                d.failed = true;
            }
            mode2_row.insert("verbatim-only".into(), mode2::outcome_json(v));
        }
        if let Some(s) = &ev.strict {
            if d.arm_strict.record_outcome(cat, w.is_abs, s) {
                d.failed = true;
            }
            mode2_row.insert("strict-verbatim".into(), mode2::outcome_json(s));
        }
        if let Some((f, truncated)) = &ev.full {
            if d.arm_full.record_outcome(cat, w.is_abs, f) {
                d.failed = true;
            }
            let mut fj = mode2::outcome_json(f);
            fj["truncated"] = json!(truncated);
            mode2_row.insert("full-context-control".into(), fj);
        }
        if let Some((cons, facts_only)) = &ev.cons {
            if d.arm_b.record_outcome(cat, w.is_abs, cons) {
                d.failed = true;
            }
            mode2_row.insert("consolidated+verbatim".into(), mode2::outcome_json(cons));
            if let Some(fo) = facts_only {
                if d.arm_facts_only.record_outcome(cat, w.is_abs, fo) {
                    d.failed = true;
                }
                mode2_row.insert("verbatim+facts-only".into(), mode2::outcome_json(fo));
            }
        }
    }
    if m2.consolidator.is_some() && !w.has_pass2 {
        if let Some(e) = &w.consolidation_error {
            mode2_row.insert("consolidated+verbatim".into(), json!({"answer": "", "abstained": false, "correct": false, "verdict": "ERROR", "judge_reason": "consolidation instrumentation error", "reader_error": null, "judge_error": e}));
        }
    }
    if ctx.mode2_active {
        d.qrow["mode2"] = Value::Object(mode2_row);
    }
}

fn maybe_write_checkpoint(ctx: &LmeCtx<'_>, ckpt: &Option<(std::path::PathBuf, String)>, qi: usize, d: &QDelta) {
    let Some((dir, fp)) = ckpt else { return };
    let di = ctx.selection[qi];
    let qid = ctx.data[di]["question_id"].as_str().unwrap_or("q");
    if d.instrument_errors() != 0 {
        eprintln!("qa-checkpoint: {qid} carries instrument errors; not checkpointed so a resume retries it");
        return;
    }
    match serde_json::to_value(d) {
        Ok(payload) => crate::checkpoint::write_unit(dir, qid, fp, &payload),
        Err(e) => eprintln!("qa-checkpoint: serialization failed for {qid}: {e}"),
    }
}

pub fn run_longmemeval(data_path: &str, top_k: usize, max_questions: usize, out_path: &str, cache_dir: &str, m2: &Mode2Runtime) -> i32 {
    let raw = std::fs::read_to_string(data_path).expect("read longmemeval data");
    let data: Vec<Value> = serde_json::from_str(&raw).expect("parse longmemeval");
    let selection: Vec<usize> = if max_questions == 0 || max_questions >= data.len() {
        (0..data.len()).collect()
    } else {
        stratified_sample(&data, max_questions)
    };
    println!(
        "longmemeval: {} questions selected of {} (rule: {})",
        selection.len(),
        data.len(),
        if max_questions == 0 || max_questions >= data.len() {
            "full set".to_string()
        } else {
            format!("deterministic largest-remainder stratified sampling, target {max_questions}")
        }
    );

    // F7: unit identities key the per-question checkpoint files — empty or
    // duplicate question ids would collapse distinct questions onto one
    // checkpoint and silently inflate resumed scores. Reject them before ANY
    // work: never proceed, never write or reuse checkpoints.
    {
        let unit_ids: Vec<&str> = selection.iter().map(|&i| data[i]["question_id"].as_str().unwrap_or("")).collect();
        if let Err(e) = crate::checkpoint::validate_unit_ids("longmemeval", &unit_ids) {
            eprintln!("error: {e}");
            return 2;
        }
    }

    let tmp = tempfile::tempdir().expect("tmpdir");
    let mode2_active = m2.reader.is_some() || m2.consolidator.is_some();
    let mut acct = mode2::ProviderAccounting::default();
    let mut arm_a = mode2::ArmStats::default();
    let mut arm_b = mode2::ArmStats::default();
    let mut arm_facts_only = mode2::ArmStats::default();
    let mut arm_strict = mode2::ArmStats::default();
    let mut arm_full = mode2::ArmStats::default();
    let mut consolidation_rows: Vec<Value> = Vec::new();
    let mut type_stats: serde_json::Map<String, Value> = serde_json::Map::new();
    let mut lat_all: Vec<f64> = Vec::new();
    let mut profile_lat_all: Vec<f64> = Vec::new();
    let mut fact_lat_all: Vec<f64> = Vec::new();
    let mut consolidated_passage_lat: Vec<f64> = Vec::new();
    let mut bundle_lat_all: Vec<f64> = Vec::new();
    let mut profiles_gated_in = 0u64;
    let mut profiles_gated_out = 0u64;
    let mut profile_compaction = benchutil::ProfileCompactionTotals::default();
    let mut ingest_total_ms = 0.0f64;
    let mut peak_rss_kb = 0u64;
    let mut unique_opens_total = 0usize;
    let mut cites_checked = 0usize;
    let mut cites_ok = 0usize;
    let mut questions_attempted = 0usize;
    let mut questions_scored = 0usize;
    let mut retrieval_instrument_errors = 0usize;
    let mut failed_questions: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut abs_correct = 0usize;
    let mut abs_total = 0usize;
    let mut uncertain_cnt = 0usize;
    let mut consolidated_cache_hits = 0usize;

    let ckpt = if m2.resume_qa {
        let data_sha = mem_core::citation::sha256_hex(raw.as_bytes());
        let fp = crate::checkpoint::fingerprint("longmemeval", top_k, m2, &data_sha);
        Some((crate::checkpoint::checkpoint_dir(cache_dir, "longmemeval", &fp), fp))
    } else {
        None
    };
    let mut qa_checkpoint_hits = 0usize;

    let ctx = LmeCtx {
        data: &data,
        selection: &selection,
        m2,
        top_k,
        cache_dir,
        tmp_dir: tmp.path(),
        mode2_active,
    };

    // Selected questions are grouped into bounded batches of uncheckpointed
    // work; checkpointed questions fold without any local or remote I/O.
    // Results are keyed by selection position so the final reduction runs in
    // strict original order regardless of batching.
    let batch_size = if m2.reader.is_some() { m2.eval_concurrency.max(1) * 2 } else { 1 };
    let mut results: std::collections::HashMap<usize, QDelta> = std::collections::HashMap::new();
    let mut batch: Vec<usize> = Vec::new();
    let mut processed = 0usize;
    for (qi, &di) in selection.iter().enumerate() {
        let qid = data[di]["question_id"].as_str().unwrap_or("q");
        let mut hit = false;
        if let Some((dir, fp)) = &ckpt {
            if let Some(payload) = crate::checkpoint::read_unit(dir, qid, fp) {
                match serde_json::from_value::<QDelta>(payload) {
                    Ok(d) => {
                        qa_checkpoint_hits += 1;
                        results.insert(qi, d);
                        hit = true;
                        processed += 1;
                        println!("longmemeval: {qid} resumed from qa checkpoint");
                    }
                    Err(e) => eprintln!("qa-checkpoint: payload schema mismatch for {qid} ignored ({e}); recomputing"),
                }
            }
        }
        if hit {
            continue;
        }
        batch.push(qi);
        if batch.len() >= batch_size {
            match process_batch(&ctx, &batch, &ckpt) {
                Ok(done) => {
                    for (bqi, d) in done {
                        results.insert(bqi, d);
                        processed += 1;
                    }
                }
                Err(()) => return 3,
            }
            batch.clear();
            println!("longmemeval: {processed}/{} questions done", selection.len());
        }
    }
    if !batch.is_empty() {
        match process_batch(&ctx, &batch, &ckpt) {
            Ok(done) => {
                for (bqi, d) in done {
                    results.insert(bqi, d);
                    processed += 1;
                }
            }
            Err(()) => return 3,
        }
    }
    println!("longmemeval: {processed}/{} questions done", selection.len());

    // ---- Deterministic ordered reduction: strict selection order.
    let mut qrows: Vec<Value> = Vec::new();
    let mut tier_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut pass1_tier_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut consolidated_tier_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut l4_candidates_total = 0usize;
    let mut l4_passages_selected_total = 0usize;
    for (qi, &di) in selection.iter().enumerate() {
        let d = results.remove(&qi).expect("every selected question produced a delta");
        for (tier, n) in d.tier_counts.iter() {
            *tier_counts.entry(tier.clone()).or_insert(0) += n;
        }
        for (tier, n) in d.pass1_tier_counts.iter() {
            *pass1_tier_counts.entry(tier.clone()).or_insert(0) += n;
        }
        for (tier, n) in d.consolidated_tier_counts.iter() {
            *consolidated_tier_counts.entry(tier.clone()).or_insert(0) += n;
        }
        l4_candidates_total += d.l4_candidates_total;
        l4_passages_selected_total += d.l4_passages_selected_total;
        acct.merge(&d.acct);
        arm_a.merge(&d.arm_a);
        arm_b.merge(&d.arm_b);
        arm_facts_only.merge(&d.arm_facts_only);
        arm_strict.merge(&d.arm_strict);
        arm_full.merge(&d.arm_full);
        consolidation_rows.extend(d.consolidation_rows);
        lat_all.extend(d.lat.iter().cloned());
        profile_lat_all.extend(d.profile_lat.iter().cloned());
        fact_lat_all.extend(d.fact_lat.iter().cloned());
        consolidated_passage_lat.extend(d.consolidated_passage_lat.iter().cloned());
        bundle_lat_all.extend(d.bundle_lat.iter().cloned());
        let e = type_stats.entry(d.qtype.clone()).or_insert(json!({"total":0,"r3":0,"r5":0,"r10":0}));
        if d.valid_response {
            if d.is_abs {
                abs_total += 1;
                if d.abs_correct_hit {
                    abs_correct += 1;
                }
            } else {
                e["total"] = json!(e["total"].as_u64().unwrap_or(0) + 1);
                for (k, idx) in [("r3", 0usize), ("r5", 1usize), ("r10", 2usize)] {
                    if d.hits[idx] {
                        e[k] = json!(e[k].as_u64().unwrap_or(0) + 1);
                    }
                }
            }
        }
        if d.uncertain {
            uncertain_cnt += 1;
        }
        cites_checked += d.cites_checked;
        cites_ok += d.cites_ok;
        unique_opens_total += d.unique_opens;
        questions_attempted += d.attempted;
        questions_scored += d.scored;
        retrieval_instrument_errors += d.retrieval_errors;
        if d.failed {
            failed_questions.insert(data[di]["question_id"].as_str().unwrap_or("q").to_string());
        }
        profiles_gated_in += d.profiles_gated_in;
        profiles_gated_out += d.profiles_gated_out;
        profile_compaction.merge(&d.profile_compaction);
        consolidated_cache_hits += d.consolidated_cache_hit as usize;
        ingest_total_ms += d.ingest_ms;
        peak_rss_kb = peak_rss_kb.max(d.peak_rss_kb);
        qrows.push(d.qrow);
    }
    lat_all.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mean = lat_all.iter().sum::<f64>() / lat_all.len().max(1) as f64;
    let p50 = lat_all.get(lat_all.len() / 2).copied().unwrap_or(0.0);
    let p95 = lat_all.get((lat_all.len() as f64 * 0.95) as usize).copied().unwrap_or(0.0);
    profile_lat_all.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let profile_mean = profile_lat_all.iter().sum::<f64>() / profile_lat_all.len().max(1) as f64;
    let profile_p50 = profile_lat_all.get(profile_lat_all.len() / 2).copied().unwrap_or(0.0);
    let profile_p95 = profile_lat_all.get((profile_lat_all.len() as f64 * 0.95) as usize).copied().unwrap_or(0.0);
    fact_lat_all.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let fact_p50 = fact_lat_all.get(fact_lat_all.len() / 2).copied().unwrap_or(0.0);
    consolidated_passage_lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let consolidated_passage_p50 = consolidated_passage_lat.get(consolidated_passage_lat.len() / 2).copied().unwrap_or(0.0);
    bundle_lat_all.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let bundle_p50 = bundle_lat_all.get(bundle_lat_all.len() / 2).copied().unwrap_or(0.0);
    let bundle_p95 = bundle_lat_all.get((bundle_lat_all.len() as f64 * 0.95) as usize).copied().unwrap_or(0.0);

    let instrument_errors_total = retrieval_instrument_errors + arm_a.instrument_errors + arm_b.instrument_errors + arm_facts_only.instrument_errors + arm_strict.instrument_errors + arm_full.instrument_errors;
    let mut report = json!({
        "mode": if m2.reader.is_some() { "longmemeval-s-mode2-reader-judge" } else if mode2_active { "longmemeval-s-mode2-consolidation-write-only" } else { "longmemeval-s-mode1-offline-retrieval" },
        "top_k": top_k,
        "provider_calls": 0,
        "questions_selected": selection.len(),
        "questions_attempted": questions_attempted,
        "questions_scored": questions_scored,
        "questions_failed_instrumentation": failed_questions.len(),
        "instrument_errors": instrument_errors_total,
        "questions_total": data.len(),
        "rows": qrows,
        "aggregate": {
            "types": type_stats,
            "abstention": {"total": abs_total, "correct": abs_correct},
            "uncertain_count": uncertain_cnt,
            "latency_mean_ms": mean,
            "latency_p50_ms": p50,
            "latency_p95_ms": p95,
            "profile_latency_mean_ms": profile_mean,
            "profile_latency_p50_ms": profile_p50,
            "profile_latency_p95_ms": profile_p95,
            "passage_search_p50_ms": consolidated_passage_p50,
            "fact_search_p50_ms": fact_p50,
            "profile_build_p50_ms": profile_p50,
            "retrieval_bundle_p50_ms": bundle_p50,
            "retrieval_bundle_p95_ms": bundle_p95,
            "profiles_gated_in_queries": profiles_gated_in,
            "profiles_gated_out_queries": profiles_gated_out,
            "ingest_total_ms": ingest_total_ms,
            "peak_rss_mb": peak_rss_kb as f64 / 1024.0,
            "citations_checked": cites_checked,
            "unique_citations_opened": unique_opens_total,
            "citations_ok": cites_ok,
        },
    });
    if m2.search_adaptive {
        report["aggregate"]["search_mode"] = json!("adaptive");
        report["aggregate"]["max_tier"] = json!(m2.max_tier);
        report["aggregate"]["tier_counts"] = json!(tier_counts);
        report["aggregate"]["pass1_tier_counts"] = json!(pass1_tier_counts);
        report["aggregate"]["consolidated_tier_counts"] = json!(consolidated_tier_counts);
        report["aggregate"]["l4_candidates_total"] = json!(l4_candidates_total);
        report["aggregate"]["l4_passages_selected_total"] = json!(l4_passages_selected_total);
    }
    report["aggregate"]["requested_search_mode"] = json!(if m2.search_adaptive { "adaptive" } else { "legacy" });
    report["aggregate"]["executed_search_mode"] = json!(if m2.search_adaptive { "adaptive" } else { "legacy" });
    report["aggregate"]["requested_top_k"] = json!(top_k);
    report["aggregate"]["executed_top_k"] = json!(benchutil::mode1_effective_top_k(top_k));
    if m2.resume_qa {
        report["aggregate"]["qa_checkpoint_hits"] = json!(qa_checkpoint_hits);
    }
    if mode2_active {
        let accounting = acct.benchmark_json();
        for (k, v) in accounting.as_object().unwrap() {
            report[k] = v.clone();
        }
        let arm_json = |arm: &mode2::ArmStats| json!({
            "overall": arm.overall_json(),
            "per_question_type": arm.categories_json(),
            "abs_abstention": arm.adversarial_json(),
            "instrument_errors": arm.instrument_errors,
            "judge_kind": mode2::judge_kind(m2),
        });
        let mut arms = serde_json::Map::new();
        if m2.reader.is_some() { arms.insert("verbatim-only".into(), arm_json(&arm_a)); }
        if m2.reader.is_some() && m2.consolidator.is_some() {
            if m2.consolidate_profile == "facts" {
                arms.insert("verbatim+facts-only".into(), arm_json(&arm_facts_only));
            }
            arms.insert("consolidated+verbatim".into(), arm_json(&arm_b));
        }
        if m2.strict_control { arms.insert("strict-verbatim".into(), arm_json(&arm_strict)); }
        if m2.full_context_control { arms.insert("full-context-control".into(), arm_json(&arm_full)); }
        report["mode2"] = json!({"arms": arms, "consolidation": consolidation_rows, "cache_hits": consolidated_cache_hits, "qa_checkpoint_hits": qa_checkpoint_hits, "transports": mode2::runtime_json(m2)});
    }
    for (k, v) in profile_compaction.json().as_object().unwrap() {
        report["aggregate"][k] = v.clone();
    }
    report["provenance"] = benchutil::artifact_provenance();
    std::fs::write(out_path, serde_json::to_string_pretty(&report).unwrap()).unwrap();
    if mode2_active && m2.reader.is_some() {
        print!("longmemeval mode2: verbatim-only {}/{} correct, {} instrument errors", arm_a.correct, arm_a.total, arm_a.instrument_errors);
        if m2.consolidator.is_some() {
            print!("; consolidated+verbatim {}/{} correct, {} instrument errors", arm_b.correct, arm_b.total, arm_b.instrument_errors);
        }
        println!("; provider_calls={}, citations={cites_ok}/{cites_checked}", acct.reader.calls + acct.judge.calls + acct.consolidator.calls);
    }
    println!("longmemeval report written to {out_path}");
    benchutil::instrumented_exit_code(instrument_errors_total)
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::mode2::{JudgeTransport, Transport};
    use std::os::unix::fs::PermissionsExt;

    fn cache_test_entry(text: &str) -> ManifestEntry {
        serde_json::from_value(json!({
            "article_id": "cache-article",
            "title": "cache article",
            "revision": "cache-r1",
            "bytes": text.len(),
            "sha256": mem_core::citation::sha256_hex(text.as_bytes()),
            "file": "cache.txt",
            "project": "public",
            "occurred_at": "2026-01-01"
        })).unwrap()
    }

    fn populated_cache_db(path: &std::path::Path) {
        let mut store = Store::open(path).unwrap();
        let text = "Alice likes mint tea.";
        store.import_snapshot(&cache_test_entry(text), text.as_bytes()).unwrap();
    }

    #[test]
    fn answer_text_preserves_numeric_string_and_array_gold_answers() {
        assert_eq!(answer_text(&json!(2)), "2");
        assert_eq!(answer_text(&json!(4)), "4");
        assert_eq!(answer_text(&json!(856)), "856");
        assert_eq!(answer_text(&json!("mint tea")), "mint tea");
        assert_eq!(answer_text(&json!(["one", 2, "three"])), "one; 2; three");
        assert!(!answer_text(&json!(2)).is_empty());
    }

    #[test]
    fn sqlite_cache_restore_validates_and_never_clobbers_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.db");
        let cache = dir.path().join("cache.db");
        let restored = dir.path().join("restored.db");
        populated_cache_db(&source);

        std::fs::write(&cache, b"").unwrap();
        save_sqlite_cache(&source, &cache, 1).unwrap();
        assert_eq!(Store::validate_snapshot(&cache).unwrap().revisions, 1);
        assert!(!sqlite_sidecar(&cache, "-wal").exists());
        assert!(!sqlite_sidecar(&cache, "-shm").exists());

        assert!(restore_sqlite_cache(&cache, &restored, 1).unwrap());
        assert_eq!(Store::validate_snapshot(&restored).unwrap().revisions, 1);
        std::fs::write(sqlite_sidecar(&restored, "-wal"), b"stale").unwrap();
        assert!(restore_sqlite_cache(&cache, &restored, 1).unwrap());
        assert!(!sqlite_sidecar(&restored, "-wal").exists());

        std::fs::write(&cache, b"").unwrap();
        assert!(restore_sqlite_cache(&cache, &restored, 1).is_err());
        assert_eq!(Store::validate_snapshot(&restored).unwrap().revisions, 1);
    }

    #[test]
    fn sqlite_cache_rejects_wrong_revision_identity() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.db");
        let cache = dir.path().join("cache.db");
        let restored = dir.path().join("restored.db");
        populated_cache_db(&source);
        save_sqlite_cache(&source, &cache, 1).unwrap();
        assert!(restore_sqlite_cache(&cache, &restored, 2).is_err());
        assert!(!restored.exists());
    }

    #[test]
    fn longmemeval_cli_unknown_flag_exits_two() {
        let bin = crate::benchutil::sibling_binary("mem-bench");
        let out = std::process::Command::new(bin)
            .args(["longmemeval", "--data", "/nonexistent", "--definitely-unknown"])
            .output()
            .expect("spawn bench CLI");
        assert_eq!(out.status.code(), Some(2));
    }

    #[test]
    fn longmemeval_mode2_end_to_end_offline() {
        let dir = tempfile::tempdir().unwrap();
        let fixture = json!([
            {
                "question_id":"q1","question_type":"single-session-user","question":"What drink does the user like?",
                "answer":"mint tea","question_date":"2023/05/08 (Mon) 10:00","haystack_session_ids":["s1"],"haystack_dates":["2023-05-08"],
                "answer_session_ids":["s1"],
                "haystack_sessions":[[{"role":"user","content":"I like mint tea every morning."},{"role":"assistant","content":"Noted."}]]
            },
            {
                "question_id":"q2_abs","question_type":"single-session-user","question":"What is the user's favorite asteroid?",
                "answer":"unanswerable","question_date":"2023/05/08 (Mon) 10:00","haystack_session_ids":["s1"],"haystack_dates":["2023-05-08"],
                "answer_session_ids":[],
                "haystack_sessions":[[{"role":"user","content":"I like mint tea every morning."},{"role":"assistant","content":"Noted."}]]
            }
        ]);
        let data = dir.path().join("lme.json");
        std::fs::write(&data, serde_json::to_string(&fixture).unwrap()).unwrap();
        let reader_path = dir.path().join("reader.py");
        std::fs::write(&reader_path, r#"#!/usr/bin/env python3
import sys,json
d=json.load(sys.stdin)
if 'asteroid' in d['question'].lower(): print(json.dumps({'answer':'INSUFFICIENT_CONTEXT','abstained':True}))
else: print(json.dumps({'answer':'mint tea','abstained':False}))
"#).unwrap();
        std::fs::set_permissions(&reader_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let m1 = Mode2Runtime { reader: None, judge: None, consolidator: None , ..Default::default() };
        let out1 = dir.path().join("m1.json");
        assert_eq!(run_longmemeval(data.to_str().unwrap(), 10, 0, out1.to_str().unwrap(), "", &m1), 0);
        let r1: Value = serde_json::from_str(&std::fs::read_to_string(&out1).unwrap()).unwrap();
        assert_eq!(r1["provider_calls"], json!(0));
        assert_eq!(r1["questions_selected"], json!(2));
        assert_eq!(r1["questions_attempted"], json!(2));
        assert_eq!(r1["questions_scored"], json!(2));
        assert_eq!(r1["questions_failed_instrumentation"], json!(0));
        assert_eq!(r1["instrument_errors"], json!(0));
        let m2rt = Mode2Runtime {
            reader: Some(Transport::Command(reader_path.to_string_lossy().to_string())),
            judge: Some(JudgeTransport::Exact),
            consolidator: None,
            strict_control: true,
            full_context_control: true,
            ..Default::default()
        };
        let out2 = dir.path().join("m2.json");
        assert_eq!(run_longmemeval(data.to_str().unwrap(), 10, 0, out2.to_str().unwrap(), "", &m2rt), 0);
        let r2: Value = serde_json::from_str(&std::fs::read_to_string(&out2).unwrap()).unwrap();
        assert_eq!(r2["provider_calls"]["reader_calls"], json!(6), "soft, strict, and full-context arms each evaluate both questions");
        assert_eq!(r2["provider_calls"]["judge_calls"], json!(0));
        assert_eq!(r2["mode2"]["arms"]["verbatim-only"]["abs_abstention"]["total"], json!(1));
        assert!(r2["mode2"]["arms"]["strict-verbatim"].is_object(), "strict control arm reported");
        assert!(r2["mode2"]["arms"]["full-context-control"].is_object(), "full-context control arm reported");
    }
    // S4: longmemeval retrieval-only Mode 1 records requested/executed width
    // and both search modes execute the identical effective width.
    #[test]
    fn longmemeval_retrieval_only_width_is_equal_across_search_modes() {
        for adaptive in [false, true] {
            for (requested, executed) in [(4usize, 10u64), (40, 24)] {
                let dir = tempfile::tempdir().unwrap();
                let fixture = json!([{
                    "question_id":"q1","question_type":"single-session-user","question":"What tea does the user like?",
                    "answer":"mint tea","question_date":"2023/05/08 (Mon) 10:00","haystack_session_ids":["s1"],"haystack_dates":["2023-05-08"],
                    "answer_session_ids":["s1"],
                    "haystack_sessions":[[{"role":"user","content":"I like mint tea every morning."},{"role":"assistant","content":"Noted."}]]
                }]);
                let data = dir.path().join("lme.json");
                std::fs::write(&data, serde_json::to_string(&fixture).unwrap()).unwrap();
                let m2rt = Mode2Runtime { search_adaptive: adaptive, reader: None, judge: None, consolidator: None, ..Default::default() };
                let out = dir.path().join("report.json");
                let rc = run_longmemeval(data.to_str().unwrap(), requested, 0, out.to_str().unwrap(), "", &m2rt);
                assert!(rc == 0 || rc == 1, "run completes (rc {rc})");
                let report: Value = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).expect("report json");
                let agg = &report["aggregate"];
                assert_eq!(agg["requested_top_k"].as_u64(), Some(requested as u64), "requested width recorded verbatim: {agg}");
                assert_eq!(
                    agg["executed_top_k"].as_u64(), Some(executed),
                    "executed Mode-1 width is requested.max(10) clamped to the server ceiling 24 in the {} arm: {agg}",
                    if adaptive { "adaptive" } else { "legacy" }
                );
            }
        }
    }

    #[test]
    fn longmemeval_consolidation_failure_exits_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        let fixture = json!([{
            "question_id":"q1","question_type":"single-session-user","question":"What drink does the user like?",
            "answer":"mint tea","question_date":"2023/05/08 (Mon) 10:00","haystack_session_ids":["s1"],"haystack_dates":["2023-05-08"],
            "answer_session_ids":["s1"],
            "haystack_sessions":[[{"role":"user","content":"I like mint tea every morning."},{"role":"assistant","content":"Noted."}]]
        }]);
        let data = dir.path().join("lme.json");
        std::fs::write(&data, serde_json::to_string(&fixture).unwrap()).unwrap();
        let failing = dir.path().join("failproc.py");
        std::fs::write(&failing, "#!/usr/bin/env python3\nimport sys\nsys.stdin.read()\nsys.exit(1)\n").unwrap();
        std::fs::set_permissions(&failing, std::fs::Permissions::from_mode(0o755)).unwrap();
        let reader_path = dir.path().join("reader.py");
        std::fs::write(&reader_path, "#!/usr/bin/env python3\nimport sys,json\njson.load(sys.stdin)\nprint(json.dumps({'answer':'mint tea','abstained':False}))\n").unwrap();
        std::fs::set_permissions(&reader_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let runtime = Mode2Runtime {
            reader: Some(Transport::Command(reader_path.to_string_lossy().to_string())),
            judge: Some(JudgeTransport::Exact),
            consolidator: Some(Transport::Command(failing.to_string_lossy().to_string())),
            consolidate_profile: "coding".into(),
            ..Default::default()
        };
        let out = dir.path().join("fail.json");
        assert_eq!(run_longmemeval(data.to_str().unwrap(), 10, 1, out.to_str().unwrap(), "", &runtime), 3, "consolidation failure must exit INCOMPLETE");
    }

    #[test]
    fn stratified_sample_reaches_requested_target_deterministically() {
        let mut data = Vec::new();
        for (ty, n) in [("a", 180usize), ("b", 120), ("c", 80), ("d", 50), ("e", 40), ("f", 30)] {
            for i in 0..n { data.push(json!({"question_type":ty,"question_id":format!("{ty}-{i:03}")})); }
        }
        let picked = stratified_sample(&data, 250);
        assert_eq!(picked.len(), 250);
        assert_eq!(picked, stratified_sample(&data, 250));
        let mut official=Vec::new();
        for (ty,n) in [("knowledge-update",78),("multi-session",133),("single-session-assistant",56),("single-session-preference",30),("single-session-user",70),("temporal-reasoning",133)] {
            for i in 0..n { official.push(json!({"question_type":ty,"question_id":format!("{ty}-{i}")})); }
        }
        for target in [5,10,25,100] { assert_eq!(stratified_sample(&official,target).len(),target); }
    }


    // ------------------------------------------------------------------
    // Concurrency-equivalence and checkpoint-resume tests
    // ------------------------------------------------------------------

    fn lme_exe(dir: &std::path::Path, name: &str, body: &str) -> String {
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p.to_string_lossy().to_string()
    }

    fn lme_fixture(dir: &std::path::Path) -> std::path::PathBuf {
        let mk = |qid: &str, drink: &str, abs: bool| json!({
            "question_id": qid,
            "question_type": "single-session-user",
            "question": if abs { "What is the user's favorite asteroid?" } else { "What drink does the user like?" },
            "answer": if abs { "unanswerable" } else { drink },
            "question_date": "2023/05/08 (Mon) 10:00",
            "haystack_session_ids": [format!("s-{qid}")],
            "haystack_dates": ["2023-05-08"],
            "answer_session_ids": if abs { json!([]) } else { json!([format!("s-{qid}")]) },
            "haystack_sessions": [[{"role":"user","content":format!("I like {drink} every morning.")},{"role":"assistant","content":"Noted."}]]
        });
        let fixture = json!([
            mk("q1", "mint tea", false),
            mk("q2", "ginger tea", false),
            mk("q3_abs", "unanswerable", true),
            mk("q4", "mint tea", false),
        ]);
        let data = dir.join("lme4.json");
        std::fs::write(&data, serde_json::to_string(&fixture).unwrap()).unwrap();
        data
    }

    fn lme_counting_reader(dir: &std::path::Path, log: &std::path::Path) -> String {
        let body = r#"#!/usr/bin/env python3
import sys,json
d=json.load(sys.stdin)
with open('__LOG__','a') as f:
    f.write(json.dumps({'q':d.get('question','')})+'\n')
if 'asteroid' in d['question'].lower(): print(json.dumps({'answer':'INSUFFICIENT_CONTEXT','abstained':True}))
else: print(json.dumps({'answer':'mint tea','abstained':False}))
"#.replace("__LOG__", log.to_str().unwrap());
        lme_exe(dir, "lme_reader.py", &body)
    }

    fn lme_facts_proc(dir: &std::path::Path) -> String {
        lme_exe(dir, "lme_facts_proc.py", r#"#!/usr/bin/env python3
import sys,json
d=json.load(sys.stdin)
out={'facts':[]}
for p in d['passages']:
    if 'mint tea' in p['text']:
        out={'facts':[{
            'subject':'user','subject_aliases':[],'entity_kind':'person',
            'predicate':'likes','object_text':'mint tea','object_entity':None,
            'slot_cardinality':'single','valid_from':d['occurred_at'],
            'passage_id':p['passage_id'],'quote':'mint tea'
        }]}
        break
print(json.dumps(out))
"#)
    }

    fn lme_scrub_timing(v: &mut Value) {
        let keys = [
            "latency_mean_ms","latency_p50_ms","latency_p95_ms",
            "profile_latency_mean_ms","profile_latency_p50_ms","profile_latency_p95_ms",
            "passage_search_p50_ms","fact_search_p50_ms","profile_build_p50_ms",
            "retrieval_bundle_p50_ms","retrieval_bundle_p95_ms",
            "ingest_total_ms","peak_rss_mb",
        ];
        if let Some(agg) = v.get_mut("aggregate").and_then(|a| a.as_object_mut()) {
            for k in keys { agg.insert(k.to_string(), json!(0)); }
        }
        // eval_concurrency is the independent variable of the equivalence
        // test; the report echoes it as provenance, so normalize it away.
        if let Some(t) = v.get_mut("mode2").and_then(|m| m.get_mut("transports")).and_then(|t| t.as_object_mut()) {
            t.insert("eval_concurrency".to_string(), json!(0));
        }
    }

    #[test]
    fn longmemeval_eval_concurrency_equivalence() {
        let dir = tempfile::tempdir().unwrap();
        let data = lme_fixture(dir.path());
        let log = dir.path().join("reader.log");
        let reader = lme_counting_reader(dir.path(), &log);
        let proc = lme_facts_proc(dir.path());
        let cache = dir.path().join("cache");
        let cache_s = cache.to_string_lossy().to_string();
        let mk = |conc: usize| Mode2Runtime {
            reader: Some(Transport::Command(reader.clone())),
            judge: Some(JudgeTransport::Exact),
            consolidator: Some(Transport::Command(proc.clone())),
            consolidate_profile: "facts".into(),
            strict_control: true,
            full_context_control: true,
            eval_concurrency: conc,
            ..Default::default()
        };
        // Warm up ingest+consolidated caches so both compared runs see
        // identical cache-hit behavior.
        let warm = dir.path().join("warm.json");
        assert_eq!(run_longmemeval(data.to_str().unwrap(), 10, 0, warm.to_str().unwrap(), &cache_s, &mk(1)), 0);
        let out1 = dir.path().join("c1.json");
        assert_eq!(run_longmemeval(data.to_str().unwrap(), 10, 0, out1.to_str().unwrap(), &cache_s, &mk(1)), 0);
        let out4 = dir.path().join("c4.json");
        assert_eq!(run_longmemeval(data.to_str().unwrap(), 10, 0, out4.to_str().unwrap(), &cache_s, &mk(4)), 0);
        let mut r1: Value = serde_json::from_str(&std::fs::read_to_string(&out1).unwrap()).unwrap();
        let mut r4: Value = serde_json::from_str(&std::fs::read_to_string(&out4).unwrap()).unwrap();
        lme_scrub_timing(&mut r1);
        lme_scrub_timing(&mut r4);
        assert_eq!(r1, r4, "eval_concurrency 1 vs 4 must produce identical reports modulo wall-clock timing");
        assert_eq!(r1["rows"].as_array().unwrap().len(), 4);
        assert_eq!(r1["mode2"]["arms"]["verbatim-only"]["overall"]["total"], json!(4));
        assert_eq!(r1["instrument_errors"], json!(0));
    }

    #[test]
    fn longmemeval_checkpoint_resume_equivalence() {
        let dir = tempfile::tempdir().unwrap();
        let data = lme_fixture(dir.path());
        let log = dir.path().join("reader.log");
        let reader = lme_counting_reader(dir.path(), &log);
        let proc = lme_facts_proc(dir.path());
        let cache = dir.path().join("cache");
        let cache_s = cache.to_string_lossy().to_string();
        let mk = || Mode2Runtime {
            reader: Some(Transport::Command(reader.clone())),
            judge: Some(JudgeTransport::Exact),
            consolidator: Some(Transport::Command(proc.clone())),
            consolidate_profile: "facts".into(),
            strict_control: true,
            full_context_control: true,
            eval_concurrency: 4,
            resume_qa: true,
            ..Default::default()
        };
        // Warm up ingest+consolidated caches (without checkpointing) so the
        // baseline and every resume see identical consolidation cache-hit
        // behavior.
        let mut warm_rt = mk();
        warm_rt.resume_qa = false;
        let warm = dir.path().join("warm.json");
        assert_eq!(run_longmemeval(data.to_str().unwrap(), 10, 0, warm.to_str().unwrap(), &cache_s, &warm_rt), 0);

        // Baseline run populates per-question checkpoints.
        let out_base = dir.path().join("base.json");
        assert_eq!(run_longmemeval(data.to_str().unwrap(), 10, 0, out_base.to_str().unwrap(), &cache_s, &mk()), 0);
        let base: Value = serde_json::from_str(&std::fs::read_to_string(&out_base).unwrap()).unwrap();
        assert_eq!(base["mode2"]["qa_checkpoint_hits"], json!(0));
        assert_eq!(base["instrument_errors"], json!(0));
        let ckdir = cache.join("qa-checkpoints");
        let fp_dirs: Vec<_> = std::fs::read_dir(&ckdir).unwrap().map(|e| e.unwrap().path()).collect();
        assert_eq!(fp_dirs.len(), 1);
        let mut units: Vec<String> = std::fs::read_dir(&fp_dirs[0]).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        units.sort();
        assert_eq!(units.len(), 4, "all four questions checkpointed: {units:?}");

        // Full resume: zero provider calls, replay-exact report.
        std::fs::write(&log, "").unwrap();
        let out_res = dir.path().join("resumed.json");
        assert_eq!(run_longmemeval(data.to_str().unwrap(), 10, 0, out_res.to_str().unwrap(), &cache_s, &mk()), 0);
        let resumed: Value = serde_json::from_str(&std::fs::read_to_string(&out_res).unwrap()).unwrap();
        assert_eq!(resumed["mode2"]["qa_checkpoint_hits"], json!(4));
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 0, "checkpointed questions make zero provider calls");
        let mut a = base.clone();
        let mut b = resumed.clone();
        a["mode2"]["qa_checkpoint_hits"] = json!(4);
        b["mode2"]["qa_checkpoint_hits"] = json!(4);
        a["aggregate"]["qa_checkpoint_hits"] = json!(4);
        b["aggregate"]["qa_checkpoint_hits"] = json!(4);
        assert_eq!(a, b, "full-resume report replays bit-exactly");

        // Partial resume: delete q3_abs + q4 checkpoints; those two recompute.
        for u in ["q3_abs", "q4"] {
            std::fs::remove_file(crate::checkpoint::unit_path(&fp_dirs[0], u)).unwrap();
        }
        std::fs::write(&log, "").unwrap();
        let out_part = dir.path().join("partial.json");
        assert_eq!(run_longmemeval(data.to_str().unwrap(), 10, 0, out_part.to_str().unwrap(), &cache_s, &mk()), 0);
        let partial: Value = serde_json::from_str(&std::fs::read_to_string(&out_part).unwrap()).unwrap();
        assert_eq!(partial["mode2"]["qa_checkpoint_hits"], json!(2));
        let partial_log = std::fs::read_to_string(&log).unwrap();
        let partial_calls = partial_log.lines().count();
        assert!(partial_calls > 0, "uncheckpointed questions recompute");
        let mut x = base.clone();
        let mut y = partial.clone();
        lme_scrub_timing(&mut x);
        lme_scrub_timing(&mut y);
        x["mode2"]["qa_checkpoint_hits"] = json!(2);
        y["mode2"]["qa_checkpoint_hits"] = json!(2);
        x["aggregate"]["qa_checkpoint_hits"] = json!(2);
        y["aggregate"]["qa_checkpoint_hits"] = json!(2);
        assert_eq!(x, y, "partial resume matches uninterrupted baseline modulo live wall-clock timing");

        // Fingerprint invalidation: different top_k -> zero reuse.
        let out_alt = dir.path().join("alt.json");
        assert_eq!(run_longmemeval(data.to_str().unwrap(), 5, 0, out_alt.to_str().unwrap(), &cache_s, &mk()), 0);
        let alt_r: Value = serde_json::from_str(&std::fs::read_to_string(&out_alt).unwrap()).unwrap();
        assert_eq!(alt_r["mode2"]["qa_checkpoint_hits"], json!(0), "top_k change invalidates all checkpoints");
    }

    #[test]
    fn longmemeval_checkpoint_fingerprint_tracks_command_script_bytes() {
        // F6 exact repro: the checkpoint fingerprint must cover the CONTENTS
        // of command-transport scripts, not just the command string. Editing
        // reader.py in place must invalidate every checkpoint even though
        // the --reader-cmd string is byte-identical.
        let dir = tempfile::tempdir().unwrap();
        // Single-question fixture scoring 1/1 when the reader answers right.
        let fixture = json!([{
            "question_id": "q-f6",
            "question_type": "single-session-user",
            "question": "What drink does the user like?",
            "answer": "mint tea",
            "question_date": "2023/05/08 (Mon) 10:00",
            "haystack_session_ids": ["s-f6"],
            "haystack_dates": ["2023-05-08"],
            "answer_session_ids": ["s-f6"],
            "haystack_sessions": [[{"role":"user","content":"I like mint tea every morning."},{"role":"assistant","content":"Noted."}]]
        }]);
        let data = dir.path().join("lme-f6.json");
        std::fs::write(&data, serde_json::to_string(&fixture).unwrap()).unwrap();
        let reader_body = |answer: &str| format!(r#"#!/usr/bin/env python3
import sys,json
d=json.load(sys.stdin)
print(json.dumps({{'answer':'{answer}','abstained':False}}))
"#);
        let reader = lme_exe(dir.path(), "f6_reader.py", &reader_body("mint tea"));
        let proc = lme_facts_proc(dir.path());
        let cache = dir.path().join("cache");
        let cache_s = cache.to_string_lossy().to_string();
        let mk = || Mode2Runtime {
            reader: Some(Transport::Command(reader.clone())),
            judge: Some(JudgeTransport::Exact),
            consolidator: Some(Transport::Command(proc.clone())),
            consolidate_profile: "facts".into(),
            strict_control: true,
            full_context_control: true,
            resume_qa: true,
            ..Default::default()
        };
        let out1 = dir.path().join("f6-run1.json");
        assert_eq!(run_longmemeval(data.to_str().unwrap(), 10, 0, out1.to_str().unwrap(), &cache_s, &mk()), 0);
        let r1: Value = serde_json::from_str(&std::fs::read_to_string(&out1).unwrap()).unwrap();
        let arm = &r1["mode2"]["arms"]["verbatim-only"]["overall"];
        assert_eq!((arm["correct"].as_u64().unwrap(), arm["total"].as_u64().unwrap()), (1, 1), "first run scores 1/1: {arm}");
        assert_eq!(r1["mode2"]["qa_checkpoint_hits"], json!(0), "first run populates checkpoints");

        // Edit reader.py IN PLACE — identical command string, different bytes.
        std::fs::write(dir.path().join("f6_reader.py"), reader_body("coffee")).unwrap();
        let out2 = dir.path().join("f6-run2.json");
        assert_eq!(run_longmemeval(data.to_str().unwrap(), 10, 0, out2.to_str().unwrap(), &cache_s, &mk()), 0);
        let r2: Value = serde_json::from_str(&std::fs::read_to_string(&out2).unwrap()).unwrap();
        assert_eq!(r2["mode2"]["qa_checkpoint_hits"], json!(0), "edited script must invalidate every checkpoint — zero resume hits");
        let arm2 = &r2["mode2"]["arms"]["verbatim-only"]["overall"];
        assert_eq!((arm2["correct"].as_u64().unwrap(), arm2["total"].as_u64().unwrap()), (0, 1), "recomputed run scores 0/1 with the edited reader: {arm2}");
    }

    #[test]
    fn longmemeval_duplicate_question_ids_are_rejected_exit2() {
        // F7: two distinct questions sharing one question_id would collide on
        // the same checkpoint file — the second's scored work credited to the
        // first's checkpoint. Hard exit 2 before any work, never inflate.
        let dir = tempfile::tempdir().unwrap();
        let mk = |drink: &str| json!({
            "question_id": "q-dup",
            "question_type": "single-session-user",
            "question": "What drink does the user like?",
            "answer": drink,
            "question_date": "2023/05/08 (Mon) 10:00",
            "haystack_session_ids": ["s-dup"],
            "haystack_dates": ["2023-05-08"],
            "answer_session_ids": ["s-dup"],
            "haystack_sessions": [[{"role":"user","content":format!("I like {drink} every morning.")},{"role":"assistant","content":"Noted."}]]
        });
        let data = dir.path().join("lme-dup.json");
        std::fs::write(&data, serde_json::to_string(&json!([mk("mint tea"), mk("ginger tea")])).unwrap()).unwrap();
        let reader = lme_exe(dir.path(), "dup_reader.py", "#!/usr/bin/env python3
import sys,json
json.load(sys.stdin)
print(json.dumps({'answer':'x','abstained':False}))
");
        let cache = dir.path().join("cache");
        let rt = Mode2Runtime {
            reader: Some(Transport::Command(reader)),
            judge: Some(JudgeTransport::Exact),
            resume_qa: true,
            ..Default::default()
        };
        let out = dir.path().join("dup-out.json");
        assert_eq!(run_longmemeval(data.to_str().unwrap(), 10, 0, out.to_str().unwrap(), cache.to_str().unwrap(), &rt), 2, "duplicate question ids must exit 2");
    }

    #[test]
    fn longmemeval_missing_question_id_is_rejected_exit2() {
        // F7 polish: a row with a missing/null/non-string question_id must
        // not silently validate as a synthetic id — it is an empty identity
        // and a hard exit-2 data bug before any checkpoint work.
        let dir = tempfile::tempdir().unwrap();
        let mut q = json!({
            "question_type": "single-session-user",
            "question": "What drink does the user like?",
            "answer": "mint tea",
            "question_date": "2023/05/08 (Mon) 10:00",
            "haystack_session_ids": ["s-noid"],
            "haystack_dates": ["2023-05-08"],
            "answer_session_ids": ["s-noid"],
            "haystack_sessions": [[{"role":"user","content":"I like mint tea."},{"role":"assistant","content":"Noted."}]]
        });
        assert!(q.get("question_id").is_none(), "fixture deliberately omits question_id");
        let data = dir.path().join("lme-noid.json");
        std::fs::write(&data, serde_json::to_string(&json!([q])).unwrap()).unwrap();
        let reader = lme_exe(dir.path(), "noid_reader.py", "#!/usr/bin/env python3
import sys,json
json.load(sys.stdin)
print(json.dumps({'answer':'x','abstained':False}))
");
        let cache = dir.path().join("cache");
        let rt = Mode2Runtime {
            reader: Some(Transport::Command(reader)),
            judge: Some(JudgeTransport::Exact),
            resume_qa: true,
            ..Default::default()
        };
        let out = dir.path().join("noid-out.json");
        assert_eq!(run_longmemeval(data.to_str().unwrap(), 10, 0, out.to_str().unwrap(), cache.to_str().unwrap(), &rt), 2, "missing question_id must exit 2");
        // Null and non-string ids are the same empty-identity data bug.
        for bad in [json!(null), json!(42)] {
            q["question_id"] = bad;
            std::fs::write(&data, serde_json::to_string(&json!([q.clone()])).unwrap()).unwrap();
            assert_eq!(run_longmemeval(data.to_str().unwrap(), 10, 0, out.to_str().unwrap(), cache.to_str().unwrap(), &rt), 2, "null/non-string question_id must exit 2");
        }
    }

    #[test]
    fn checkpoint_unit_paths_never_collide_on_punctuation() {
        // F7 path hardening: sanitization maps punctuation to underscores,
        // so without the digest suffix "q/1" and "q:1" would share one file.
        let dir = std::path::Path::new("/tmp");
        let a = crate::checkpoint::unit_path(dir, "q/1");
        let b = crate::checkpoint::unit_path(dir, "q:1");
        assert_ne!(a, b, "punctuation-distinct ids must map to disjoint checkpoint files");
        let same = crate::checkpoint::unit_path(dir, "q/1");
        assert_eq!(a, same, "mapping is deterministic");
    }

    #[test]
    fn validate_unit_ids_rejects_empty_and_duplicate() {
        assert!(crate::checkpoint::validate_unit_ids("t", &["a", "b", "c"]).is_ok());
        let err = crate::checkpoint::validate_unit_ids("t", &["a", "", "c"]).unwrap_err();
        assert!(err.contains("empty"), "empty id named: {err}");
        let err = crate::checkpoint::validate_unit_ids("t", &["a", "  ", "c"]).unwrap_err();
        assert!(err.contains("empty"), "whitespace-only id named: {err}");
        let err = crate::checkpoint::validate_unit_ids("t", &["a", "b", "a"]).unwrap_err();
        assert!(err.contains("duplicated") && err.contains("\"a\""), "duplicate named with positions: {err}");
    }

    #[test]
    fn longmemeval_checkpoint_skips_errored_units_and_retries_them() {
        let dir = tempfile::tempdir().unwrap();
        let data = lme_fixture(dir.path());
        let log = dir.path().join("reader.log");
        // Reader fails (exit 1) whenever the payload references q2's ginger
        // tea, making q2 an errored unit that must never be checkpointed.
        let body = r#"#!/usr/bin/env python3
import sys,json
d=json.load(sys.stdin)
with open('__LOG__','a') as f:
    f.write(json.dumps({'q':d.get('question','')})+'\n')
if 'ginger' in json.dumps(d):
    sys.exit(1)
if 'asteroid' in d['question'].lower(): print(json.dumps({'answer':'INSUFFICIENT_CONTEXT','abstained':True}))
else: print(json.dumps({'answer':'mint tea','abstained':False}))
"#.replace("__LOG__", log.to_str().unwrap());
        let reader = lme_exe(dir.path(), "lme_flaky_reader.py", &body);
        let proc = lme_facts_proc(dir.path());
        let cache = dir.path().join("cache");
        let cache_s = cache.to_string_lossy().to_string();
        let mk = || Mode2Runtime {
            reader: Some(Transport::Command(reader.clone())),
            judge: Some(JudgeTransport::Exact),
            consolidator: Some(Transport::Command(proc.clone())),
            consolidate_profile: "facts".into(),
            eval_concurrency: 2,
            resume_qa: true,
            ..Default::default()
        };
        let mut warm_rt = mk();
        warm_rt.resume_qa = false;
        let warm = dir.path().join("warm.json");
        let _ = run_longmemeval(data.to_str().unwrap(), 10, 0, warm.to_str().unwrap(), &cache_s, &warm_rt);

        let out1 = dir.path().join("run1.json");
        let rc = run_longmemeval(data.to_str().unwrap(), 10, 0, out1.to_str().unwrap(), &cache_s, &mk());
        assert_eq!(rc, 3, "instrument errors surface as INCOMPLETE exit");
        let r1: Value = serde_json::from_str(&std::fs::read_to_string(&out1).unwrap()).unwrap();
        assert!(r1["instrument_errors"].as_u64().unwrap() > 0);
        let ckdir = cache.join("qa-checkpoints");
        let fp_dirs: Vec<_> = std::fs::read_dir(&ckdir).unwrap().map(|e| e.unwrap().path()).collect();
        assert_eq!(fp_dirs.len(), 1);
        let mut units: Vec<String> = std::fs::read_dir(&fp_dirs[0]).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        units.sort();
        let expected: Vec<String> = ["q1", "q3_abs", "q4"].iter().map(|q| crate::checkpoint::unit_path(std::path::Path::new(""), q).file_name().unwrap().to_string_lossy().to_string()).collect();
        assert_eq!(units, expected, "only clean questions are checkpointed: {units:?}");

        // Resume: the three clean questions replay, q2 recomputes (and fails
        // again — the reader is still flaky — but the retry must be visible).
        std::fs::write(&log, "").unwrap();
        let out2 = dir.path().join("run2.json");
        let _ = run_longmemeval(data.to_str().unwrap(), 10, 0, out2.to_str().unwrap(), &cache_s, &mk());
        let r2: Value = serde_json::from_str(&std::fs::read_to_string(&out2).unwrap()).unwrap();
        assert_eq!(r2["mode2"]["qa_checkpoint_hits"], json!(3));
        let retried = std::fs::read_to_string(&log).unwrap().lines().count();
        assert!(retried > 0, "errored question is retried on resume");
        assert!((2..=4).contains(&retried), "q2's 2-4 arm evals retried (payload reuse decides), got {retried}");
    }

}