//! LoCoMo benchmark track (M2 phase 2, roadmap section 7): offline, zero-LLM
//! retrieval/abstention evaluation of the memory pipeline against the published LoCoMo
//! conversational-memory dataset. Every session is ingested with first-class
//! M2 metadata (occurred_at=session date, source_type=conversation, speakers
//! preserved per turn); questions are evaluated against a live mem-server
//! over REST with configurable top_k. Mode-1 remains zero-provider retrieval;
//! explicit Mode-2 flags add reader/judge scoring and optional write-time
//! consolidation through the shared mode2 module.

use crate::benchutil;
use crate::mode2::{self, Mode2Runtime};
use crate::mode2consolidate;
use mem_core::store::Store;
use mem_core::types::ManifestEntry;
use serde_json::{json, Value};
use std::time::Instant;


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
    path.with_file_name(format!("{base}.{label}-{nanos}.tmp"))
}

fn validate_sqlite_cache(path: &std::path::Path, expected_revisions: usize) -> Result<(), String> {
    let stats = Store::validate_snapshot(path).map_err(|e| format!("invalid sqlite cache {}: {e}", path.display()))?;
    if stats.revisions != expected_revisions {
        return Err(format!("invalid sqlite cache {}: revisions={} expected={}", path.display(), stats.revisions, expected_revisions));
    }
    Ok(())
}

fn save_sqlite_cache(src: &std::path::Path, dst: &std::path::Path, expected_revisions: usize) -> Result<(), String> {
    let tmp = sqlite_tmp_path(dst, "save");
    std::fs::remove_file(&tmp).ok();
    let result = (|| {
        Store::snapshot_database(src, &tmp).map_err(|e| format!("sqlite snapshot: {e}"))?;
        validate_sqlite_cache(&tmp, expected_revisions)?;
        std::fs::rename(&tmp, dst).map_err(|e| format!("atomic cache publish: {e}"))?;
        remove_sqlite_sidecars(dst);
        Ok(())
    })();
    if result.is_err() { std::fs::remove_file(&tmp).ok(); }
    result
}

fn restore_sqlite_cache(src: &std::path::Path, dst: &std::path::Path, expected_revisions: usize) -> Result<bool, String> {
    if !src.exists() { return Ok(false); }
    validate_sqlite_cache(src, expected_revisions)?;
    let tmp = sqlite_tmp_path(dst, "restore");
    std::fs::remove_file(&tmp).ok();
    let result = (|| {
        Store::snapshot_database(src, &tmp).map_err(|e| format!("sqlite snapshot: {e}"))?;
        validate_sqlite_cache(&tmp, expected_revisions)?;
        std::fs::rename(&tmp, dst).map_err(|e| format!("atomic cache restore: {e}"))?;
        remove_sqlite_sidecars(dst);
        Ok(true)
    })();
    if result.is_err() { std::fs::remove_file(&tmp).ok(); }
    result
}

/// "1:56 pm on 8 May, 2023" -> "2023-05-08"
pub(crate) fn normalize_date(s: &str) -> String {
    let months = [("january", "01"), ("february", "02"), ("march", "03"), ("april", "04"), ("may", "05"), ("june", "06"), ("july", "07"), ("august", "08"), ("september", "09"), ("october", "10"), ("november", "11"), ("december", "12")];
    let low = s.to_lowercase();
    let toks: Vec<&str> = low.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    let mut day = "";
    let mut mon = "";
    let mut yr = "";
    for (i, t) in toks.iter().enumerate() {
        for (name, num) in months {
            if *t == name {
                mon = num;
                if i > 0 && toks[i - 1].chars().all(|c| c.is_ascii_digit()) {
                    day = toks[i - 1];
                }
                if i + 1 < toks.len() && toks[i + 1].len() == 4 {
                    yr = toks[i + 1];
                }
            }
        }
    }
    if !day.is_empty() && !mon.is_empty() && !yr.is_empty() {
        format!("{yr}-{mon}-{:0>2}", day)
    } else {
        s.to_string()
    }
}

fn turn_text_with_blip(turn: &Value) -> String {
    let body = turn["text"].as_str().unwrap_or("");
    let caption = turn["blip_caption"].as_str().unwrap_or("").trim();
    if caption.is_empty() {
        body.to_string()
    } else {
        format!("{body} [Image: {caption}]")
    }
}

fn gold_answer(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(|x| x.as_str().map(str::to_string).unwrap_or_else(|| x.to_string().trim_matches('"').to_string())).collect::<Vec<_>>().join("; "),
        other => other.to_string().trim_matches('"').to_string(),
    }
}

fn cat_label(v: &Value) -> String {
    format!("cat{}", v.to_string().trim_matches('"'))
}

fn locomo_arm_json(arm: &mode2::ArmStats) -> Value {
    let mut nonadv_correct = 0usize;
    let mut nonadv_total = 0usize;
    for (cat, (c, t)) in &arm.per_category {
        if cat != "cat5" {
            nonadv_correct += *c;
            nonadv_total += *t;
        }
    }
    json!({
        "overall_4cat_non_adversarial": {
            "correct": nonadv_correct,
            "total": nonadv_total,
            "accuracy": mode2::ArmStats::accuracy(nonadv_correct, nonadv_total),
            "published_full_corpus_n": 1540,
        },
        "overall_5cat_full": {
            "correct": arm.correct,
            "total": arm.total,
            "accuracy": mode2::ArmStats::accuracy(arm.correct, arm.total),
            "published_full_corpus_n": 1986,
        },
        "cat5_adversarial_accuracy": mode2::ArmStats::accuracy(arm.adversarial_correct, arm.adversarial_total),
        "cat5_hallucination_rate": mode2::ArmStats::accuracy(arm.adversarial_wrong, arm.adversarial_total),
        "cat5": arm.adversarial_json(),
        "instrument_errors": arm.instrument_errors,
        "per_category": arm.categories_json(),
    })
}

// Official LoCoMo category mapping, verified directly against

fn locomo_ingest_key(conv: &Value, win_words_env: usize) -> String {
    // Cache identity is per conversation, not per whole dataset file. This
    // lets disjoint benchmark shards populate one shared cache while still
    // invalidating on conversation/windowing/model changes.
    let canonical = serde_json::to_vec(conv).unwrap_or_default();
    let digest = mem_core::citation::sha256_hex(
        format!("locomo-ingest-v3-blips|{win_words_env}|{}|", mem_core::embed::model_hash()).as_bytes()
    );
    let mut bytes = digest.into_bytes();
    bytes.extend_from_slice(&canonical);
    mem_core::citation::sha256_hex(&bytes)[..16].to_string()
}

// fixtures/benchmarks/locomo10.json: cat1 = multi-hop (n=282, 276
// multi-evidence), cat2 = temporal (n=321), cat3 = open-domain (n=96),
// cat4 = single-hop (n=841), cat5 = adversarial (n=446).

// ---------------------------------------------------------------------------
// Concurrent-eval and checkpoint infrastructure
// ---------------------------------------------------------------------------

/// Everything one conversation contributes to the run-wide aggregates. Kept
/// separate from the globals so that (a) a conversation is a self-contained
/// checkpointable unit and (b) folding order stays strictly conversation
/// order regardless of how evaluation was scheduled inside it.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct ConvDelta {
    acct: mode2::ProviderAccounting,
    arm_a: mode2::ArmStats,
    arm_b: mode2::ArmStats,
    arm_facts_only: mode2::ArmStats,
    arm_strict: mode2::ArmStats,
    arm_full: mode2::ArmStats,
    conv_lat: Vec<f64>,
    // M4-B adaptive execution telemetry: tier distribution and L4 bridging
    // counters, populated only when the run uses --search-mode adaptive.
    // H14: arms accounted separately — pass-1 initial retrieval and pass-2
    // consolidated retrieval never blend invisibly into one number.
    tier_counts: std::collections::HashMap<String, usize>,
    pass1_tier_counts: std::collections::HashMap<String, usize>,
    consolidated_tier_counts: std::collections::HashMap<String, usize>,
    l4_candidates_total: usize,
    l4_passages_selected_total: usize,
    conv_fact_lat: Vec<f64>,
    conv_profile_lat: Vec<f64>,
    conv_bundle_lat: Vec<f64>,
    conv_totals: std::collections::HashMap<String, usize>,
    conv_hits: std::collections::HashMap<String, usize>,
    abstain_correct: usize,
    abstain_total: usize,
    strict_insufficient: usize,
    uncertain_only: usize,
    confident_leak: usize,
    uncertain_cnt: usize,
    qa_rows: Vec<Value>,
    cites_checked: usize,
    cites_ok: usize,
    unique_opens: usize,
    qa_attempted: usize,
    qa_total: usize,
    retrieval_instrument_errors: usize,
    failed_qis: Vec<usize>,
    profiles_gated_in: u64,
    profiles_gated_out: u64,
    profile_compaction: benchutil::ProfileCompactionTotals,
    consolidation_rows: Vec<Value>,
    consolidated_cache_hit: bool,
    ingest_ms: f64,
    store_bytes: u64,
    peak_rss_kb: u64,
    sessions: usize,
}

impl ConvDelta {
    fn instrument_errors(&self) -> usize {
        self.retrieval_instrument_errors
            + self.arm_a.instrument_errors
            + self.arm_b.instrument_errors
            + self.arm_facts_only.instrument_errors
            + self.arm_strict.instrument_errors
            + self.arm_full.instrument_errors
    }
}

#[derive(Default)]
struct Globals {
    tier_counts: std::collections::HashMap<String, usize>,
    pass1_tier_counts: std::collections::HashMap<String, usize>,
    consolidated_tier_counts: std::collections::HashMap<String, usize>,
    l4_candidates_total: usize,
    l4_passages_selected_total: usize,
    acct: mode2::ProviderAccounting,
    arm_a: mode2::ArmStats,
    arm_b: mode2::ArmStats,
    arm_facts_only: mode2::ArmStats,
    arm_strict: mode2::ArmStats,
    arm_full: mode2::ArmStats,
    consolidation_rows: Vec<Value>,
    cat_stats: serde_json::Map<String, Value>,
    global_lat: Vec<f64>,
    global_fact_lat: Vec<f64>,
    global_profile_lat: Vec<f64>,
    global_bundle_lat: Vec<f64>,
    profiles_gated_in: u64,
    profiles_gated_out: u64,
    profile_compaction: benchutil::ProfileCompactionTotals,
    consolidated_cache_hits: usize,
    ingest_total_ms: f64,
    store_bytes_total: u64,
    peak_rss_kb: u64,
    unique_opens: usize,
    cites_checked: usize,
    cites_ok: usize,
    qa_total: usize,
    qa_attempted: usize,
    retrieval_instrument_errors: usize,
    failed_questions: std::collections::HashSet<(usize, usize)>,
}

fn fold_conv(g: &mut Globals, ci: usize, d: ConvDelta) {
    for (tier, n) in d.tier_counts.iter() {
        *g.tier_counts.entry(tier.clone()).or_insert(0) += n;
    }
    for (tier, n) in d.pass1_tier_counts.iter() {
        *g.pass1_tier_counts.entry(tier.clone()).or_insert(0) += n;
    }
    for (tier, n) in d.consolidated_tier_counts.iter() {
        *g.consolidated_tier_counts.entry(tier.clone()).or_insert(0) += n;
    }
    g.l4_candidates_total += d.l4_candidates_total;
    g.l4_passages_selected_total += d.l4_passages_selected_total;
    g.acct.merge(&d.acct);
    g.arm_a.merge(&d.arm_a);
    g.arm_b.merge(&d.arm_b);
    g.arm_facts_only.merge(&d.arm_facts_only);
    g.arm_strict.merge(&d.arm_strict);
    g.arm_full.merge(&d.arm_full);
    g.consolidation_rows.extend(d.consolidation_rows);
    g.global_lat.extend(d.conv_lat.iter().cloned());
    g.global_fact_lat.extend(d.conv_fact_lat.iter().cloned());
    g.global_profile_lat.extend(d.conv_profile_lat.iter().cloned());
    g.global_bundle_lat.extend(d.conv_bundle_lat.iter().cloned());
    for (cat, tot) in &d.conv_totals {
        let e = g.cat_stats.entry(cat.clone()).or_insert(json!({"total":0,"r3":0,"r5":0,"r10":0}));
        e["total"] = json!(e["total"].as_u64().unwrap_or(0) + *tot as u64);
        for k in ["r3", "r5", "r10"] {
            e[k] = json!(e[k].as_u64().unwrap_or(0) + d.conv_hits.get(&format!("{cat}|{k}")).copied().unwrap_or(0) as u64);
        }
    }
    let entry = g.cat_stats.entry("__abstention__".to_string()).or_insert(json!({"total":0,"correct":0,"uncertain":0,"strict_insufficient":0,"uncertain_only":0,"confident_leak":0}));
    entry["total"] = json!(entry["total"].as_u64().unwrap_or(0) + d.abstain_total as u64);
    entry["correct"] = json!(entry["correct"].as_u64().unwrap_or(0) + d.abstain_correct as u64);
    entry["uncertain"] = json!(entry["uncertain"].as_u64().unwrap_or(0) + d.uncertain_cnt as u64);
    entry["strict_insufficient"] = json!(entry["strict_insufficient"].as_u64().unwrap_or(0) + d.strict_insufficient as u64);
    entry["uncertain_only"] = json!(entry["uncertain_only"].as_u64().unwrap_or(0) + d.uncertain_only as u64);
    entry["confident_leak"] = json!(entry["confident_leak"].as_u64().unwrap_or(0) + d.confident_leak as u64);
    g.profiles_gated_in += d.profiles_gated_in;
    g.profiles_gated_out += d.profiles_gated_out;
    g.profile_compaction.merge(&d.profile_compaction);
    g.consolidated_cache_hits += d.consolidated_cache_hit as usize;
    g.ingest_total_ms += d.ingest_ms;
    g.store_bytes_total += d.store_bytes;
    g.peak_rss_kb = g.peak_rss_kb.max(d.peak_rss_kb);
    g.unique_opens += d.unique_opens;
    g.cites_checked += d.cites_checked;
    g.cites_ok += d.cites_ok;
    g.qa_total += d.qa_total;
    g.qa_attempted += d.qa_attempted;
    g.retrieval_instrument_errors += d.retrieval_instrument_errors;
    for qi in d.failed_qis {
        g.failed_questions.insert((ci, qi));
    }
}

/// Immutable per-question inputs for the remote pass-1 evaluation, produced
/// entirely by strictly sequential local retrieval in stage A.
struct P1Work {
    question: String,
    gold: String,
    label: String,
    adversarial: bool,
    resp: Value,
    reader_resp: Value,
    valid_response: bool,
    reader_valid: bool,
    strict_verif_valid: bool,
}

#[allow(clippy::too_many_arguments)]
fn eval_p1_item(
    m2: &Mode2Runtime,
    work: &P1Work,
    brief_a: &Value,
    brief_a_error: &Option<String>,
    consolidation_text: &str,
    max_date: &str,
    route_session: Option<&str>,
    acct: &mut mode2::ProviderAccounting,
) -> (mode2::Mode2QuestionOutcome, Option<mode2::Mode2QuestionOutcome>, Option<(mode2::Mode2QuestionOutcome, bool)>) {
    let verbatim = if !work.valid_response {
        mode2::instrumentation_outcome("search instrumentation error: no valid retrieval response".to_string())
    } else if !work.reader_valid {
        mode2::instrumentation_outcome("search instrumentation error: no valid soft retrieval response".to_string())
    } else if let Some(err) = brief_a_error {
        mode2::instrumentation_outcome(format!("brief instrumentation error: {err}"))
    } else {
        mode2::evaluate_question(
            m2,
            mode2::Mode2QuestionInput { question: &work.question, gold_answer: &work.gold, is_adversarial: work.adversarial, category: &work.label, as_of: max_date, session_id: route_session },
            &work.reader_resp,
            brief_a,
            acct,
        )
    };
    let strict = if m2.strict_control {
        Some(if !work.valid_response || !work.strict_verif_valid {
            mode2::instrumentation_outcome("search instrumentation error: no valid strict retrieval response".to_string())
        } else if let Some(err) = brief_a_error {
            mode2::instrumentation_outcome(format!("brief instrumentation error: {err}"))
        } else {
            mode2::evaluate_question(
                m2,
                mode2::Mode2QuestionInput { question: &work.question, gold_answer: &work.gold, is_adversarial: work.adversarial, category: &work.label, as_of: max_date, session_id: route_session },
                &work.resp,
                brief_a,
                acct,
            )
        })
    } else {
        None
    };
    let full = if m2.full_context_control {
        let mut transcript = consolidation_text.to_string();
        let mut truncated = false;
        if transcript.split_whitespace().count() > m2.full_context_max_words {
            transcript = transcript.split_whitespace().take(m2.full_context_max_words).collect::<Vec<_>>().join(" ");
            truncated = true;
        }
        let out = mode2::evaluate_full_context(
            m2,
            mode2::Mode2QuestionInput { question: &work.question, gold_answer: &work.gold, is_adversarial: work.adversarial, category: &work.label, as_of: max_date, session_id: route_session },
            &transcript,
            truncated,
            acct,
        );
        Some((out, truncated))
    } else {
        None
    };
    (verbatim, strict, full)
}

/// Immutable per-question inputs for the remote pass-2 (post-consolidation)
/// evaluation.
struct P2Work {
    question: String,
    gold: String,
    label: String,
    adversarial: bool,
    resp: Value,
    resp_valid: bool,
    facts_valid: bool,
    profile_valid: bool,
    facts_resp: Option<Value>,
    attachment: Option<(Vec<Value>, Value)>,
}

fn eval_p2_item(
    m2: &Mode2Runtime,
    work: &P2Work,
    brief_b: &Value,
    brief_b_error: &Option<String>,
    max_date: &str,
    route_session: Option<&str>,
    acct: &mut mode2::ProviderAccounting,
) -> (mode2::Mode2QuestionOutcome, Option<mode2::Mode2QuestionOutcome>) {
    mode2::evaluate_consolidated_arms(m2.consolidate_profile == "facts", work.profile_valid, work.attachment.is_some(), acct, |with_profile, acct| {
        if !work.resp_valid {
            mode2::instrumentation_outcome("search instrumentation error: no valid consolidated retrieval response".to_string())
        } else if !work.facts_valid {
            mode2::instrumentation_outcome("facts search instrumentation error: no valid facts response".to_string())
        } else if with_profile && !work.profile_valid {
            mode2::instrumentation_outcome("entity profile instrumentation error: invalid response or citation".to_string())
        } else if let Some(err) = brief_b_error {
            mode2::instrumentation_outcome(format!("consolidated brief instrumentation error: {err}"))
        } else {
            mode2::evaluate_question_dual(
                m2,
                mode2::Mode2QuestionInput { question: &work.question, gold_answer: &work.gold, is_adversarial: work.adversarial, category: &work.label, as_of: max_date, session_id: route_session },
                &work.resp,
                brief_b,
                work.facts_resp.as_ref(),
                if with_profile { work.attachment.as_ref().map(|(p, s)| (p.as_slice(), s)) } else { None },
                acct,
            )
        }
    })
}

struct ConvInput<'a> {
    conv: &'a Value,
    ci: usize,
    m2: &'a Mode2Runtime,
    top_k: usize,
    cache_dir: &'a str,
    tmp_dir: &'a std::path::Path,
    snap_dir: &'a std::path::Path,
    mode2_active: bool,
    win_words_env: usize,
}

/// Process one conversation end to end: ingestion, strictly sequential local
/// retrieval (latency measurements stay uncontended by construction), bounded
/// parallel remote evaluation, consolidation, and cache saving. Returns the
/// self-contained per-conversation delta; Err(()) is the fatal consolidation
/// failure the caller surfaces as exit 3 exactly as before.
fn process_conversation(inp: &ConvInput<'_>) -> Result<ConvDelta, ()> {
    let conv = inp.conv;
    let ci = inp.ci;
    let m2 = inp.m2;
    let top_k = inp.top_k;
    let cache_dir = inp.cache_dir;
    let tmp_dir = inp.tmp_dir;
    let snap_dir = inp.snap_dir;
    let mode2_active = inp.mode2_active;
    let win_words_env = inp.win_words_env;
    let mut d = ConvDelta::default();
    let unique_opens = std::cell::Cell::new(0usize);
    let facts_dir = tmp_dir.join(format!("facts-sessions-{ci}"));
    std::fs::create_dir_all(&facts_dir).unwrap();
    let c = &conv["conversation"];
    let sample_id = conv["sample_id"].as_str().unwrap_or("conv");
    let route_session = m2.session_header.as_ref().map(|_| format!("mem-locomo-{}", mode2::session_component(sample_id)));
    let ingest_key = locomo_ingest_key(conv, win_words_env);
    let spk_a = c["speaker_a"].as_str().unwrap_or("");
    let spk_b = c["speaker_b"].as_str().unwrap_or("");

    // Build snapshot files: one per session, each turn a timestamped,
    // dia-id-tagged speaker line so evidence dia_ids are verbatim-visible.
    let mut entries: Vec<ManifestEntry> = Vec::new();
    let mut consolidation_text = String::new();
    let mut min_date = String::new();
    let mut max_date = String::new();
    let sess_keys: Vec<String> = c
        .as_object()
        .unwrap()
        .keys()
        .filter(|k| k.starts_with("session_") && !k.ends_with("_date_time") && c[k].is_array())
        .cloned()
        .collect();
    let mut sess_keys = sess_keys;
    sess_keys.sort_by_key(|k| k.trim_start_matches("session_").parse::<usize>().unwrap_or(0));
    for sk in &sess_keys {
        let date_raw = c[format!("{sk}_date_time")].as_str().unwrap_or("");
        let date = normalize_date(date_raw);
        if min_date.is_empty() || date < min_date { min_date = date.clone(); }
        if max_date.is_empty() || date > max_date { max_date = date.clone(); }
        let turns = c[sk].as_array().unwrap();
        consolidation_text.push_str(&format!("Conversation {sample_id} {sk} between {spk_a} and {spk_b} on {date}\n"));
        for t in turns {
            let dia = t["dia_id"].as_str().unwrap_or("");
            let speaker = t["speaker"].as_str().unwrap_or("");
            let body = turn_text_with_blip(t);
            let anchored = mem_core::temporal::anchor_relative_dates(&body, &date);
            consolidation_text.push_str(&format!("[{dia}] [{date}] {speaker}: {anchored}\n"));
        }
        consolidation_text.push('\n');
        // Chunk each session into compact 4-turn windows separated by
        // blank lines so the segmenter produces clean ~100-150 word
        // passages instead of one giant single-newline blob; every turn
        // keeps its [dia_id] [date] speaker prefix so evidence recall
        // against the ground-truth dia ids stays exact.
        // Overlapping turn windows (6 turns, stride 3): every window
        // carries a compact session header plus [dia_id] [date] speaker
        // prefixes, so pronouns and Q/A exchanges crossing turn 4->5
        // boundaries retain context. Relative-date expressions inside each
        // turn are anchored inline to the session date.
        let mut text = format!("Conversation {sample_id} {sk} between {spk_a} and {spk_b} on {date}\n\n");
        // MEM_LOCO_WIN_WORDS>0 selects word-budgeted overlapping windows
        // (same design as the LongMemEval ingestion) so the two chunking
        // strategies A/B on identical data. Default 0 keeps the measured
        // 6-turn stride-3 chunking: locomo turns are short (p50 22, max 80
        // words) so 6-turn windows already sit inside the truncation
        // budget — unlike LongMemEval's 200-word assistant turns.
        let win_words: usize = mem_brand::env_var("LOCO_WIN_WORDS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
        if win_words == 0 {
            let win = 6usize;
            let stride = 3usize;
            let mut start = 0usize;
            while start < turns.len() {
                let end = (start + win).min(turns.len());
                text.push_str(&format!("({spk_a} and {spk_b}, {date})\n"));
                for t in &turns[start..end] {
                    let dia = t["dia_id"].as_str().unwrap_or("");
                    let speaker = t["speaker"].as_str().unwrap_or("");
                    let body = turn_text_with_blip(t);
                    let anchored = mem_core::temporal::anchor_relative_dates(&body, &date);
                    text.push_str(&format!("[{dia}] [{date}] {speaker}: {anchored}\n"));
                }
                text.push('\n');
                if end == turns.len() {
                    break;
                }
                start += stride;
            }
        } else {
            let budget = win_words;
            let overlap = 50usize;
            let mut units: Vec<String> = Vec::new();
            for t in turns {
                let dia = t["dia_id"].as_str().unwrap_or("");
                let speaker = t["speaker"].as_str().unwrap_or("");
                let body = turn_text_with_blip(t);
                let anchored = mem_core::temporal::anchor_relative_dates(&body, &date);
                let hdr = format!("[{dia}] [{date}] {speaker}: ");
                let words: Vec<&str> = anchored.split_whitespace().collect();
                let hdr_words = hdr.split_whitespace().count() + 2;
                if words.len() + hdr_words <= budget {
                    units.push(format!("{hdr}{anchored}"));
                } else {
                    let chunk = budget.saturating_sub(hdr_words).max(40);
                    let step = chunk.saturating_sub(overlap).max(1);
                    let mut wstart = 0usize;
                    while wstart < words.len() {
                        let wend = (wstart + chunk).min(words.len());
                        let seg = words[wstart..wend].join(" ");
                        units.push(format!("{hdr}{seg}"));
                        if wend == words.len() {
                            break;
                        }
                        wstart += step;
                    }
                }
            }
            let mut cur: Vec<String> = Vec::new();
            let mut cur_words = 0usize;
            let mut windows: Vec<Vec<String>> = Vec::new();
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
                text.push_str(&format!("({spk_a} and {spk_b}, {date})\n"));
                for line in w {
                    text.push_str(line);
                    text.push('\n');
                }
                text.push('\n');
            }
        }
        let revision = format!("{sample_id}-{sk}-a1");
        let fact_passages: Vec<Value> = mem_core::segment::segment(&text)
            .iter()
            .map(|p| json!({"passage_id": format!("{revision}#p{}", p.seq), "text": p.text}))
            .collect();
        std::fs::write(
            facts_dir.join(format!("{sample_id}-{sk}.json")),
            json!({"session_id": format!("{sample_id}-{sk}"), "occurred_at": date, "passages": fact_passages}).to_string(),
        ).unwrap();
        let file = format!("snapshots/{sample_id}-{sk}.txt");
        let bytes = text.as_bytes().to_vec();
        std::fs::write(snap_dir.join(format!("{sample_id}-{sk}.txt")), &bytes).unwrap();
        entries.push(ManifestEntry {
            article_id: format!("{sample_id}-{sk}"),
            title: format!("{sample_id} {sk}"),
            pageid: 0,
            revision: format!("{sample_id}-{sk}-a1"),
            revision_url: String::new(),
            publisher: "locomo".to_string(),
            url: String::new(),
            license: "CC-BY-NC".to_string(),
            license_url: String::new(),
            permission: "benchmark fixture".to_string(),
            retrieved: String::new(),
            bytes: bytes.len() as u64,
            sha256: mem_core::citation::sha256_hex(&bytes),
            file: file.clone(),
            family: "locomo".to_string(),
            effective_from: None,
            effective_until: None,
            occurred_at: Some(date),
            author: format!("{spk_a} & {spk_b}"),
            source_type: "conversation".to_string(),
            project: sample_id.to_string(),
            scope: String::new(),
            authority: 0,
            supersedes: None,
            supersede_mode: String::new(),
            claim_key: String::new(),
            audience: String::new(),
            supports: vec![],
        });
    }

    let consolidation_path = tmp_dir.join(format!("consolidation-{ci}.txt"));
    std::fs::write(&consolidation_path, &consolidation_text).unwrap();

    // Ingest + index (timed).
    let t0 = Instant::now();
    let db_path = tmp_dir.join(format!("{sample_id}-{ingest_key}.db"));
    let policy_path = tmp_dir.join(format!("{sample_id}-policy.json"));
    std::fs::write(
        &policy_path,
        json!({"keys": {"owner-key": {"installation": "bench-owner", "projects": [sample_id], "owner": true}, "agent-key": {"installation": "bench-agent", "projects": [sample_id]}}}).to_string(),
    )
    .unwrap();
    // Dev-iteration cache: ingestion depends only on the dataset, windowing
    // and embedder, none of which change during decision-boundary
    // calibration — reuse a previously ingested store when present.
    // Invalidate manually by deleting the cache dir.
    let ingest_cache = if cache_dir.is_empty() {
        None
    } else {
        Some(std::path::PathBuf::from(cache_dir).join(format!("{sample_id}-{ingest_key}.db")))
    };
    let cached = ingest_cache.as_ref().is_some_and(|p| match restore_sqlite_cache(p, &db_path, entries.len()) {
        Ok(hit) => hit,
        Err(e) => {
            eprintln!("locomo ingest cache restore failed for {sample_id}: {e}");
            false
        }
    });
    if !cached {
        let mut store = Store::open(&db_path).expect("open");
        for entry in &entries {
            let bytes = std::fs::read(snap_dir.join(entry.file.trim_start_matches("snapshots/"))).unwrap();
            store.import_snapshot(entry, &bytes).expect("import");
        }
        store.rebuild_index().expect("rebuild");
        drop(store);
        if let Some(p) = &ingest_cache {
            std::fs::create_dir_all(cache_dir).ok();
            if let Err(e) = save_sqlite_cache(&db_path, p, entries.len()) {
                eprintln!("locomo ingest cache save failed for {sample_id}: {e}");
            }
        }
    } else {
        println!("conv {sample_id}: using cached ingest");
    }
    d.ingest_ms += t0.elapsed().as_secs_f64() * 1000.0;
    d.store_bytes += std::fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);

    let transport_id = match &m2.consolidator {
        Some(crate::mode2::Transport::Command(cmd)) => format!("cmd:{cmd}"),
        Some(crate::mode2::Transport::OpenAi { url, model, .. }) => format!("openai:{url}:{model}"),
        None => "none".to_string(),
    };
    let cache_material = format!("{}|{}|{sample_id}-{ingest_key}|{}|{}|{}", benchutil::CONSOLIDATED_CACHE_WRITE_VERSION, benchutil::FACTS_EXTRACTOR_PROMPT_VERSION, m2.consolidate_profile, transport_id, m2.consolidate_reasoning_effort.as_deref().unwrap_or("default"));
    let chash = mem_core::citation::sha256_hex(cache_material.as_bytes());
    let ckey = format!("{sample_id}-{ingest_key}.facts-{}.db", &chash[..16]);
    let consolidated_cache = if cache_dir.is_empty() || m2.consolidate_profile != "facts" { None } else { Some(std::path::PathBuf::from(cache_dir).join(&ckey)) };
    let mut preconsolidated = false;
    if let Some(p) = &consolidated_cache {
        match restore_sqlite_cache(p, &db_path, entries.len()) {
            Ok(hit) => { preconsolidated = hit; if hit { d.consolidated_cache_hit = true; } }
            Err(e) => {
                eprintln!("locomo consolidated cache restore failed for {sample_id}: {e}");
                d.consolidation_rows.push(json!({"sample_id": sample_id, "cache": "consolidated-restore-failed", "error": e}));
            }
        }
    }

    if !preconsolidated && mem_brand::env_var("REQUIRE_CONSOLIDATED_CACHE").as_deref() == Ok("1") {
        eprintln!("required consolidated cache missing for {sample_id}");
        return Err(());
    }
    let mut server = benchutil::spawn_server(&db_path, &policy_path);
    let mut question_caches: Vec<_> = conv["qa"].as_array().unwrap().iter().map(|_| benchutil::CitationCache::new(&server.rest, "owner-key", &unique_opens)).collect();
    let (brief_a, brief_a_error) = if m2.reader.is_some() {
        match benchutil::brief(&server.rest, "owner-key", sample_id, Some(&max_date)) {
            Ok(b) => {
                let verif = benchutil::verify_brief_citations(&mut benchutil::CitationCache::new(&server.rest, "owner-key", &unique_opens), &b);
                d.cites_checked += verif.references_checked;
                d.cites_ok += verif.references_verified;
                let err = (!verif.is_valid()).then(|| format!("brief citation integrity failure: {verif:?}"));
                (b, err)
            }
            Err(e) => {
                eprintln!("locomo brief failed for {sample_id}: {e}");
                (Value::Null, Some(e))
            }
        }
    } else { (Value::Null, None) };


    // ---- Pass 1, stage A: strictly sequential local retrieval, citation
    // auditing and recall/latency measurement. Nothing in this loop may run
    // concurrently: the latency numbers are a benchmark output.
    let mut pending_rows: Vec<Value> = Vec::new();
    let mut p1_works: Vec<P1Work> = Vec::new();
    for (qi, qa) in conv["qa"].as_array().unwrap().iter().enumerate() {
        let cat = qa["category"].to_string();
        let question = qa["question"].as_str().unwrap_or("");
        let evidence: Vec<String> = qa["evidence"]
            .as_array()
            .map(|a| a.iter().filter_map(|e| e.as_str().map(String::from)).collect())
            .unwrap_or_default();

        let t = Instant::now();
        // H13: retrieval-only runs with an explicit --search-mode adaptive
        // genuinely execute adaptive retrieval as the Mode-1 measurement —
        // never a legacy measurement masquerading under an adaptive label.
        // The strict default (legacy or reader-present Mode 1) is untouched.
        let retrieval_only_adaptive = m2.reader.is_none() && m2.search_adaptive;
        // S4: retrieval-only Mode 1 measures both arms at the exact same
        // effective width — legacy stays bit-identical to historical runs,
        // and adaptive answers the identical width request (its internal
        // expanded-recall pool widening is unaffected). Without this the
        // adaptive arm silently enjoyed a wider response budget.
        let mode1_k = benchutil::mode1_effective_top_k(top_k);
        let resp = if retrieval_only_adaptive {
            benchutil::search_soft_m2(&server.rest, "owner-key", question, mode1_k, Some(&max_date), false, true, m2.max_tier.as_deref())
        } else {
            benchutil::HTTP.post(&format!("{}/v1/search", server.rest))
                .send_json(json!({"query": question, "key": "owner-key", "top_k": mode1_k, "as_of": max_date}))
                .ok()
                .and_then(|r| r.into_json::<Value>().ok())
                .unwrap_or(json!({"status": "error"}))
        };
        let lat = t.elapsed().as_secs_f64() * 1000.0;
        d.conv_lat.push(lat);
        d.qa_attempted += 1;

        let status = resp["status"].as_str().unwrap_or("error");
        let valid_response = matches!(status, "ok" | "insufficient_context" | "conflicting_evidence");
        if valid_response {
            d.qa_total += 1;
        } else {
            d.retrieval_instrument_errors += 1;
            d.failed_qis.push(qi);
        }
        let confidence = resp["confidence"].as_str().unwrap_or("");
        if confidence == "uncertain" {
            d.uncertain_cnt += 1;
        }
        let texts: Vec<String> = resp["passages"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|p| p["text"].as_str().unwrap_or("").to_string())
                    .collect()
            })
            .unwrap_or_default();

        let mut strict_verif = benchutil::EvidenceVerification::default();
        if mode2_active {
            strict_verif = benchutil::verify_citations(&mut question_caches[qi], &resp);
            d.cites_checked += strict_verif.references_checked;
            d.cites_ok += strict_verif.references_verified;
        } else {
            let (c, o) = benchutil::verify_first_citation_mode1(&server.rest, "owner-key", &resp);
            unique_opens.set(unique_opens.get() + c);
            d.cites_checked += c;
            d.cites_ok += o;
        }

        // Mode-1 recall/latency above deliberately remains the strict
        // default retrieval contract. Mode-2 reader evaluation is the
        // explicit opt-in consumer of soft abstention, so issue a second
        // soft search only when a reader is active rather than changing
        // the Mode-1 measurement.
        let reader_resp = if m2.reader.is_some() {
            benchutil::search_soft_m2(&server.rest, "owner-key", question, mem_core::search::plan::planned_top_k(question, top_k.max(14)), Some(&max_date), true, m2.search_adaptive, m2.max_tier.as_deref())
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
        // Retrieval-only adaptive mode: the tier execution lives on the
        // Mode-1 response itself (reader_resp is its clone), so the same
        // counting above already covers it — no double counting because
        // reader_resp IS resp in that arm.

        if cat == "5" && valid_response {
            d.abstain_total += 1;
            if status == "insufficient_context" {
                d.abstain_correct += 1;
                d.strict_insufficient += 1;
            } else if confidence == "uncertain" {
                d.abstain_correct += 1;
                d.uncertain_only += 1;
            } else {
                d.confident_leak += 1;
            }
        }

        // Recall@k: every evidence dia_id must appear within the top-k passages.
        let r3 = evidence.iter().all(|e| texts.iter().take(3).any(|t| t.contains(&format!("[{e}]"))));
        let r5 = evidence.iter().all(|e| texts.iter().take(5).any(|t| t.contains(&format!("[{e}]"))));
        let r10 = evidence.iter().all(|e| texts.iter().take(10).any(|t| t.contains(&format!("[{e}]"))));
        let mut row = json!({
            "question": question,
            "category": cat.trim_matches('"'),
            "status": status,
            "confidence": confidence,
            "qa_margin": resp["qa_margin"].clone(),
            "idf_union_coverage": resp["idf_union_coverage"].clone(),
            "qa_passages": resp["qa_passages"].clone(),
            "evidence": evidence,
            "r10": r10,
        });

        if m2.reader.is_some() {
            // The soft reader payload is verified through the same
            // per-question cache as the strict response, so overlapping
            // passages cost zero extra opens — but any broken citation in
            // the payload the reader actually saw is an instrumentation
            // error, never silently valid evidence. Citation auditing is
            // local server I/O and stays inside this sequential stage.
            let reader_verif = benchutil::verify_citations(&mut question_caches[qi], &reader_resp);
            d.cites_checked += reader_verif.references_checked;
            d.cites_ok += reader_verif.references_verified;
            let reader_status = reader_resp["status"].as_str().unwrap_or("error");
            let reader_valid = benchutil::retrieval_valid(reader_status, &reader_verif);
            p1_works.push(P1Work {
                question: question.to_string(),
                gold: gold_answer(&qa["answer"]),
                label: cat_label(&qa["category"]),
                adversarial: cat_label(&qa["category"]) == "cat5",
                resp: resp.clone(),
                reader_resp,
                valid_response,
                reader_valid,
                strict_verif_valid: strict_verif.is_valid(),
            });
        }
        if !valid_response {
            row["instrument_error"] = json!("invalid retrieval response");
        }
        pending_rows.push(row);
        if valid_response {
            *d.conv_totals.entry(cat.clone()).or_default() += 1;
            if r10 {
                *d.conv_hits.entry(format!("{cat}|r10")).or_default() += 1;
            }
            if r5 {
                *d.conv_hits.entry(format!("{cat}|r5")).or_default() += 1;
            }
            if r3 {
                *d.conv_hits.entry(format!("{cat}|r3")).or_default() += 1;
            }
        }
    }

    // ---- Pass 1, stage B + C: bounded parallel remote reader/judge
    // evaluation, then a deterministic ordered reduction in strict question
    // order. Output is invariant in `eval_concurrency` by construction.
    if m2.reader.is_some() {
        let max_date_ref: &str = &max_date;
        let consolidation_ref: &str = &consolidation_text;
        let session_ref = route_session.as_deref();
        let eval_closure = |w: &P1Work, acct: &mut mode2::ProviderAccounting| {
            eval_p1_item(m2, w, &brief_a, &brief_a_error, consolidation_ref, max_date_ref, session_ref, acct)
        };
        let evals = mode2::par_eval(&p1_works, m2.eval_concurrency, &eval_closure);
        for (qi, ((verbatim, strict, full), item_acct)) in evals.into_iter().enumerate() {
            d.acct.merge(&item_acct);
            let w = &p1_works[qi];
            if d.arm_a.record_outcome(&w.label, w.adversarial, &verbatim) {
                d.failed_qis.push(qi);
            }
            let mut mode2_row = json!({"verbatim-only": mode2::outcome_json(&verbatim)});
            if let Some(strict_out) = strict {
                if d.arm_strict.record_outcome(&w.label, w.adversarial, &strict_out) {
                    d.failed_qis.push(qi);
                }
                mode2_row["strict-verbatim"] = mode2::outcome_json(&strict_out);
            }
            if let Some((full_out, truncated)) = full {
                if d.arm_full.record_outcome(&w.label, w.adversarial, &full_out) {
                    d.failed_qis.push(qi);
                }
                let mut fj = mode2::outcome_json(&full_out);
                fj["truncated"] = json!(truncated);
                mode2_row["full-context-control"] = fj;
            }
            pending_rows[qi]["mode2"] = mode2_row;
        }
    }
    d.qa_rows = pending_rows;
    let mut consolidation_succeeded = preconsolidated;
    if preconsolidated {
        d.consolidation_rows.push(json!({"sample_id": sample_id, "cache": "consolidated-hit"}));
    }
    if let Some(_cons) = &m2.consolidator {
        if !preconsolidated {
            for cache in &mut question_caches { *cache = benchutil::CitationCache::new(&server.rest, "owner-key", &unique_opens); }
            match mode2consolidate::consolidate_direct(
                &mode2consolidate::ConsolidationContext {
                    runtime: m2,
                    input_path: &consolidation_path,
                    store_path: &db_path,
                    facts_sessions_dir: Some(&facts_dir),
                    project: sample_id,
                    rest: &server.rest,
                    writer_key: "agent-key",
                    owner_key: "owner-key",
                    min_date: &min_date,
                    max_date: &max_date,
                    session_id: route_session.as_deref(),
                },
                &mut d.acct,
            ) {
                Ok(v) => {
                    consolidation_succeeded = true;
                    d.consolidation_rows.push(json!({"sample_id": sample_id, "result": v}));
                }
                Err(e) => {
                    eprintln!("locomo consolidation failed for {sample_id}: {e}");
                    d.consolidation_rows.push(json!({"sample_id": sample_id, "error": e}));
                    return Err(());
                }
            }
        }
    }


    if m2.reader.is_some() && m2.consolidator.is_some() {
        let (brief_b, brief_b_error) = match benchutil::brief(&server.rest, "owner-key", sample_id, Some(&max_date)) {
            Ok(b) => {
                let verif = benchutil::verify_brief_citations(&mut benchutil::CitationCache::new(&server.rest, "owner-key", &unique_opens), &b);
                d.cites_checked += verif.references_checked;
                d.cites_ok += verif.references_verified;
                let err = (!verif.is_valid()).then(|| format!("brief citation integrity failure: {verif:?}"));
                (b, err)
            }
            Err(e) => {
                eprintln!("locomo consolidated brief failed for {sample_id}: {e}");
                (Value::Null, Some(e))
            }
        };
        // ---- Pass 2, stage A: strictly sequential consolidated retrieval.
        let mut p2_works: Vec<P2Work> = Vec::new();
        for (qi, qa) in conv["qa"].as_array().unwrap().iter().enumerate() {
            let question = qa["question"].as_str().unwrap_or("");
            // Retrieval-bundle latency is the sum of the three endpoint
            // calls only; benchmark-side citation auditing is excluded by
            // construction because each component is timed separately.
            let retr = benchutil::consolidated_retrieval(
                &server.rest, &mut question_caches[qi], m2.consolidate_profile == "facts", question, top_k, Some(&max_date), &mut d.profile_compaction,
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
            let bundle_ms = retr.bundle_ms;
            d.conv_lat.push(retr.passage_ms);
            if let Some(ms) = retr.fact_ms { d.conv_fact_lat.push(ms); }
            if let Some(ms) = retr.profile_ms { d.conv_profile_lat.push(ms); }
            d.conv_bundle_lat.push(bundle_ms);
            d.cites_checked += retr.cites_checked;
            d.cites_ok += retr.cites_ok;
            if m2.consolidate_profile == "facts" {
                if retr.profile_gated_in { d.profiles_gated_in += 1; } else { d.profiles_gated_out += 1; }
            }
            let label = cat_label(&qa["category"]);
            let attachment = retr.compacted.as_ref().zip(retr.profile_resp.as_ref())
                .filter(|(result, _)| !result.profiles.is_empty())
                .map(|(result, pr)| (result.profiles.clone(), pr["status"].clone()));
            p2_works.push(P2Work {
                question: question.to_string(),
                gold: gold_answer(&qa["answer"]),
                adversarial: label == "cat5",
                label,
                resp: retr.resp,
                resp_valid: retr.resp_valid,
                facts_valid: retr.facts_valid,
                profile_valid: retr.profile_valid,
                facts_resp: retr.facts_resp,
                attachment,
            });
        }
        // ---- Pass 2, stage B + C: parallel remote eval, ordered reduction.
        let max_date_ref: &str = &max_date;
        let session_ref = route_session.as_deref();
        let eval_closure = |w: &P2Work, acct: &mut mode2::ProviderAccounting| {
            eval_p2_item(m2, w, &brief_b, &brief_b_error, max_date_ref, session_ref, acct)
        };
        let evals = mode2::par_eval(&p2_works, m2.eval_concurrency, &eval_closure);
        for (qi, ((out, facts_only), item_acct)) in evals.into_iter().enumerate() {
            d.acct.merge(&item_acct);
            let w = &p2_works[qi];
            if d.arm_b.record_outcome(&w.label, w.adversarial, &out) {
                d.failed_qis.push(qi);
            }
            d.qa_rows[qi]["mode2"]["consolidated+verbatim"] = mode2::outcome_json(&out);
            if let Some(facts_only_out) = facts_only {
                if d.arm_facts_only.record_outcome(&w.label, w.adversarial, &facts_only_out) {
                    d.failed_qis.push(qi);
                }
                d.qa_rows[qi]["mode2"]["verbatim+facts-only"] = mode2::outcome_json(&facts_only_out);
            }
        }
    }
    d.peak_rss_kb = d.peak_rss_kb.max(benchutil::rss_kb(server.child.id()));
    server.child.kill().ok();
    server.child.wait().ok();
    if consolidation_succeeded && !preconsolidated {
        if let Some(cache_path) = &consolidated_cache {
            std::fs::create_dir_all(cache_dir).ok();
            if let Err(e) = save_sqlite_cache(&db_path, cache_path, entries.len()) {
                eprintln!("locomo consolidated cache save failed for {sample_id}: {e}");
                d.consolidation_rows.push(json!({"sample_id": sample_id, "cache": "consolidated-save-failed", "error": e}));
            }
        }
    }


    d.unique_opens = unique_opens.get();
    d.sessions = entries.len();
    Ok(d)
}

// fixtures/benchmarks/locomo10.json: cat1 = multi-hop (n=282, 276
// multi-evidence), cat2 = temporal (n=321), cat3 = open-domain (n=96),
// cat4 = single-hop (n=841), cat5 = adversarial (n=446).
pub fn run_locomo(data_path: &str, top_k: usize, max_convs: usize, out_path: &str, cache_dir: &str, m2: &Mode2Runtime) -> i32 {
    let raw = std::fs::read_to_string(data_path).expect("read locomo data");
    let convs: Vec<Value> = serde_json::from_str(&raw).expect("parse locomo");
    // F7: unit identities key the per-conversation checkpoint files — empty
    // or duplicate sample ids would collapse distinct conversations onto one
    // checkpoint and silently inflate resumed scores. Reject them before ANY
    // work: never proceed, never write or reuse checkpoints.
    {
        let unit_ids: Vec<&str> = convs.iter().take(max_convs).map(|conv| conv["sample_id"].as_str().unwrap_or("")).collect();
        if let Err(e) = crate::checkpoint::validate_unit_ids("locomo", &unit_ids) {
            eprintln!("error: {e}");
            return 2;
        }
    }
    let win_words_env: usize = mem_brand::env_var("LOCO_WIN_WORDS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let tmp = tempfile::tempdir().expect("tmpdir");
    let snap_dir = tmp.path().join("snapshots");
    std::fs::create_dir_all(&snap_dir).unwrap();

    let mode2_active = m2.reader.is_some() || m2.consolidator.is_some();
    let mut g = Globals::default();
    let mut report = if mode2_active {
        json!({
            "mode": if m2.consolidator.is_some() && m2.reader.is_some() { "locomo-mode2a+2b-reader-judge" } else if m2.reader.is_some() { "locomo-mode2a-verbatim-reader-judge" } else { "locomo-mode2-consolidation-write-only" },
            "top_k": top_k,
            "reader_hook": Value::Null,
            "conversations": [],
        })
    } else {
        json!({
            "mode": "locomo-mode1-offline-retrieval",
            "top_k": top_k,
            "reader_hook": Value::Null,
            "conversations": [],
            "provider_calls": 0,
        })
    };
    let qa_selected: usize = convs
        .iter()
        .take(max_convs)
        .map(|conv| conv["qa"].as_array().map(|qa| qa.len()).unwrap_or(0))
        .sum();

    // Provenance-keyed QA checkpointing is strictly opt-in. The fingerprint
    // covers binary digests, git state, model weights, retrieval env, the
    // full Mode-2 runtime config, top_k and the dataset bytes, so stale
    // cross-config reuse is impossible by construction.
    let ckpt = if m2.resume_qa {
        let data_sha = mem_core::citation::sha256_hex(raw.as_bytes());
        let fp = crate::checkpoint::fingerprint("locomo", top_k, m2, &data_sha);
        Some((crate::checkpoint::checkpoint_dir(cache_dir, "locomo", &fp), fp))
    } else {
        None
    };
    let mut qa_checkpoint_hits = 0usize;

    for (ci, conv) in convs.iter().enumerate() {
        if ci >= max_convs {
            break;
        }
        let sample_id = conv["sample_id"].as_str().unwrap_or("conv");
        let mut resumed: Option<ConvDelta> = None;
        if let Some((dir, fp)) = &ckpt {
            if let Some(payload) = crate::checkpoint::read_unit(dir, sample_id, fp) {
                match serde_json::from_value::<ConvDelta>(payload) {
                    Ok(dcv) => {
                        qa_checkpoint_hits += 1;
                        resumed = Some(dcv);
                    }
                    Err(e) => eprintln!("qa-checkpoint: payload schema mismatch for {sample_id} ignored ({e}); recomputing"),
                }
            }
        }
        let mut d = match resumed {
            Some(dcv) => {
                println!("conv {sample_id}: resumed from qa checkpoint");
                dcv
            }
            None => {
                let inp = ConvInput {
                    conv,
                    ci,
                    m2,
                    top_k,
                    cache_dir,
                    tmp_dir: tmp.path(),
                    snap_dir: &snap_dir,
                    mode2_active,
                    win_words_env,
                };
                let dcv = match process_conversation(&inp) {
                    Ok(dcv) => dcv,
                    Err(()) => return 3,
                };
                if let Some((dir, fp)) = &ckpt {
                    if dcv.instrument_errors() == 0 {
                        match serde_json::to_value(&dcv) {
                            Ok(payload) => crate::checkpoint::write_unit(dir, sample_id, fp, &payload),
                            Err(e) => eprintln!("qa-checkpoint: serialization failed for {sample_id}: {e}"),
                        }
                    } else {
                        eprintln!("qa-checkpoint: {sample_id} carries instrument errors; not checkpointed so a resume retries it");
                    }
                }
                dcv
            }
        };
        let qa_rows = std::mem::take(&mut d.qa_rows);
        let sessions = d.sessions;
        let qa_count = d.conv_totals.values().sum::<usize>();
        let mean_lat = d.conv_lat.iter().sum::<f64>() / d.conv_lat.len().max(1) as f64;
        report["conversations"].as_array_mut().unwrap().push(json!({
            "sample_id": sample_id,
            "sessions": sessions,
            "qa": qa_count,
            "mean_latency_ms": mean_lat,
            "qa_rows": qa_rows,
        }));
        println!("conv {sample_id}: {sessions} sessions, {qa_count} qa done");
        fold_conv(&mut g, ci, d);
    }

    g.global_lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mean = g.global_lat.iter().sum::<f64>() / g.global_lat.len().max(1) as f64;
    let p50 = g.global_lat.get(g.global_lat.len() / 2).copied().unwrap_or(0.0);
    let p95 = g.global_lat.get((g.global_lat.len() as f64 * 0.95) as usize).copied().unwrap_or(0.0);
    g.global_profile_lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let profile_mean = g.global_profile_lat.iter().sum::<f64>() / g.global_profile_lat.len().max(1) as f64;
    let profile_p50 = g.global_profile_lat.get(g.global_profile_lat.len() / 2).copied().unwrap_or(0.0);
    let profile_p95 = g.global_profile_lat.get((g.global_profile_lat.len() as f64 * 0.95) as usize).copied().unwrap_or(0.0);
    g.global_fact_lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let fact_p50 = g.global_fact_lat.get(g.global_fact_lat.len() / 2).copied().unwrap_or(0.0);
    g.global_bundle_lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let bundle_p50 = g.global_bundle_lat.get(g.global_bundle_lat.len() / 2).copied().unwrap_or(0.0);
    let bundle_p95 = g.global_bundle_lat.get((g.global_bundle_lat.len() as f64 * 0.95) as usize).copied().unwrap_or(0.0);
    let instrument_errors_total = g.retrieval_instrument_errors + g.arm_a.instrument_errors + g.arm_b.instrument_errors + g.arm_facts_only.instrument_errors + g.arm_strict.instrument_errors + g.arm_full.instrument_errors;
    report["aggregate"] = json!({
        "categories": g.cat_stats,
        "qa_total": g.qa_total,
        "questions_selected": qa_selected,
        "questions_attempted": g.qa_attempted,
        "questions_scored": g.qa_total,
        "questions_failed_instrumentation": g.failed_questions.len(),
        "instrument_errors": instrument_errors_total,
        "latency_mean_ms": mean,
        "latency_p50_ms": p50,
        "latency_p95_ms": p95,
        "profile_latency_mean_ms": profile_mean,
        "profile_latency_p50_ms": profile_p50,
        "profile_latency_p95_ms": profile_p95,
        "passage_search_p50_ms": p50,
        "fact_search_p50_ms": fact_p50,
        "profile_build_p50_ms": profile_p50,
        "retrieval_bundle_p50_ms": bundle_p50,
        "retrieval_bundle_p95_ms": bundle_p95,
        "profiles_gated_in_queries": g.profiles_gated_in,
        "profiles_gated_out_queries": g.profiles_gated_out,
        "ingest_total_ms": g.ingest_total_ms,
        "store_bytes_total": g.store_bytes_total,
        "peak_rss_mb": g.peak_rss_kb as f64 / 1024.0,
        "citations_checked": g.cites_checked,
        "unique_citations_opened": g.unique_opens,
        "citations_ok": g.cites_ok,
    });
    if m2.search_adaptive {
        report["aggregate"]["search_mode"] = json!("adaptive");
        report["aggregate"]["max_tier"] = json!(m2.max_tier);
        report["aggregate"]["tier_counts"] = json!(g.tier_counts);
        report["aggregate"]["pass1_tier_counts"] = json!(g.pass1_tier_counts);
        report["aggregate"]["consolidated_tier_counts"] = json!(g.consolidated_tier_counts);
        report["aggregate"]["l4_candidates_total"] = json!(g.l4_candidates_total);
        report["aggregate"]["l4_passages_selected_total"] = json!(g.l4_passages_selected_total);
    }
    // H13/H14: the report always states what was requested and what truly
    // executed — a retrieval-only legacy run can never carry an adaptive
    // label, and an adaptive claim is backed by genuine adaptive execution.
    report["aggregate"]["requested_search_mode"] = json!(if m2.search_adaptive { "adaptive" } else { "legacy" });
    report["aggregate"]["executed_search_mode"] = json!(if m2.search_adaptive { "adaptive" } else { "legacy" });
    // S4: Mode-1 retrieval width transparency — both arms execute the same
    // effective width so recall comparisons are width-honest.
    report["aggregate"]["requested_top_k"] = json!(top_k);
    report["aggregate"]["executed_top_k"] = json!(benchutil::mode1_effective_top_k(top_k));
    if m2.resume_qa {
        report["aggregate"]["qa_checkpoint_hits"] = json!(qa_checkpoint_hits);
    }
    for (k, v) in g.profile_compaction.json().as_object().unwrap() {
        report["aggregate"][k] = v.clone();
    }
    if mode2_active {
        let accounting = g.acct.benchmark_json();
        for (k, v) in accounting.as_object().unwrap() {
            report[k] = v.clone();
        }
        let mut arms = serde_json::Map::new();
        if m2.reader.is_some() {
            arms.insert("verbatim-only".into(), { let mut v=locomo_arm_json(&g.arm_a); v["judge_kind"]=json!(mode2::judge_kind(m2)); v });
        }
        if m2.reader.is_some() && m2.consolidator.is_some() {
            if m2.consolidate_profile == "facts" {
                arms.insert("verbatim+facts-only".into(), { let mut v=locomo_arm_json(&g.arm_facts_only); v["judge_kind"]=json!(mode2::judge_kind(m2)); v });
            }
            arms.insert("consolidated+verbatim".into(), { let mut v=locomo_arm_json(&g.arm_b); v["judge_kind"]=json!(mode2::judge_kind(m2)); v });
        }
        if m2.strict_control {
            arms.insert("strict-verbatim".into(), { let mut v=locomo_arm_json(&g.arm_strict); v["judge_kind"]=json!(mode2::judge_kind(m2)); v });
        }
        if m2.full_context_control {
            arms.insert("full-context-control".into(), { let mut v=locomo_arm_json(&g.arm_full); v["judge_kind"]=json!(mode2::judge_kind(m2)); v });
        }
        report["mode2"] = json!({
            "arms": arms,
            "consolidation": g.consolidation_rows,
            "cache_hits": g.consolidated_cache_hits,
            "qa_checkpoint_hits": qa_checkpoint_hits,
            "transports": mode2::runtime_json(m2),
            "notes": "verbatim-only is measured before consolidation writes; consolidated+verbatim is the same questions re-run after PR-2B direct consolidation. Cat-5 is always reported separately so 4-category paper comparisons cannot hide adversarial hallucinations.",
        });
    }
    report["provenance"] = benchutil::artifact_provenance();
    std::fs::write(out_path, serde_json::to_string_pretty(&report).unwrap()).unwrap();
    if mode2_active && m2.reader.is_some() {
        let nonadv_a = g.arm_a.total - g.arm_a.adversarial_total;
        let correct_nonadv_a = g.arm_a.correct - g.arm_a.adversarial_correct;
        print!("locomo mode2: verbatim-only 4cat {correct_nonadv_a}/{nonadv_a}, 5cat {}/{}, {} instrument errors", g.arm_a.correct, g.arm_a.total, g.arm_a.instrument_errors);
        if m2.consolidator.is_some() {
            let nonadv_b = g.arm_b.total - g.arm_b.adversarial_total;
            let correct_nonadv_b = g.arm_b.correct - g.arm_b.adversarial_correct;
            print!("; consolidated+verbatim 4cat {correct_nonadv_b}/{nonadv_b}, 5cat {}/{}, {} instrument errors", g.arm_b.correct, g.arm_b.total, g.arm_b.instrument_errors);
        }
        println!("; provider_calls={}, citations={}/{}", g.acct.reader.calls + g.acct.judge.calls + g.acct.consolidator.calls, g.cites_ok, g.cites_checked);
    }
    println!("locomo report written to {out_path}");
    benchutil::instrumented_exit_code(instrument_errors_total)
}


#[cfg(test)]
#[path = "locomotests.rs"]
mod tests;
