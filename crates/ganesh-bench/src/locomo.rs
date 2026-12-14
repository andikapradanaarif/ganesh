//! LoCoMo benchmark track (M2 phase 2, roadmap section 7): offline, zero-LLM
//! retrieval/abstention evaluation of Ganesh against the published LoCoMo
//! conversational-memory dataset. Every session is ingested with first-class
//! M2 metadata (occurred_at=session date, source_type=conversation, speakers
//! preserved per turn); questions are evaluated against a live ganesh-server
//! over REST with configurable top_k. Mode-1 remains zero-provider retrieval;
//! explicit Mode-2 flags add reader/judge scoring and optional write-time
//! consolidation through the shared mode2 module.

use crate::benchutil;
use crate::mode2::{self, Mode2Runtime};
use crate::mode2consolidate;
use ganesh_core::store::Store;
use ganesh_core::types::ManifestEntry;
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
fn normalize_date(s: &str) -> String {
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
    let digest = ganesh_core::citation::sha256_hex(
        format!("locomo-ingest-v3-blips|{win_words_env}|{}|", ganesh_core::embed::model_hash()).as_bytes()
    );
    let mut bytes = digest.into_bytes();
    bytes.extend_from_slice(&canonical);
    ganesh_core::citation::sha256_hex(&bytes)[..16].to_string()
}

// fixtures/benchmarks/locomo10.json: cat1 = multi-hop (n=282, 276
// multi-evidence), cat2 = temporal (n=321), cat3 = open-domain (n=96),
// cat4 = single-hop (n=841), cat5 = adversarial (n=446).
pub fn run_locomo(data_path: &str, top_k: usize, max_convs: usize, out_path: &str, cache_dir: &str, m2: &Mode2Runtime) -> i32 {
    let raw = std::fs::read_to_string(data_path).expect("read locomo data");
    let convs: Vec<Value> = serde_json::from_str(&raw).expect("parse locomo");
    let win_words_env: usize = std::env::var("GANESH_LOCO_WIN_WORDS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let tmp = tempfile::tempdir().expect("tmpdir");
    let snap_dir = tmp.path().join("snapshots");
    std::fs::create_dir_all(&snap_dir).unwrap();

    let mode2_active = m2.reader.is_some() || m2.consolidator.is_some();
    let mut acct = mode2::ProviderAccounting::default();
    let mut arm_a = mode2::ArmStats::default();
    let mut arm_b = mode2::ArmStats::default();
    let mut arm_facts_only = mode2::ArmStats::default();
    let mut arm_strict = mode2::ArmStats::default();
    let mut arm_full = mode2::ArmStats::default();
    let mut consolidation_rows: Vec<Value> = Vec::new();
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
    let mut cat_stats: serde_json::Map<String, Value> = serde_json::Map::new();
    let mut global_lat: Vec<f64> = Vec::new();
    let mut global_fact_lat: Vec<f64> = Vec::new();
    let mut global_profile_lat: Vec<f64> = Vec::new();
    let mut global_bundle_lat: Vec<f64> = Vec::new();
    let mut profiles_gated_in = 0u64;
    let mut profiles_gated_out = 0u64;
    let mut profile_compaction = benchutil::ProfileCompactionTotals::default();
    let mut consolidated_cache_hits = 0usize;
    let mut ingest_total_ms = 0.0f64;
    let mut store_bytes_total = 0u64;
    let mut peak_rss_kb = 0u64;
    let unique_opens = std::cell::Cell::new(0);
    let mut cites_checked = 0usize;
    let mut cites_ok = 0usize;
    let mut qa_total = 0usize;
    let qa_selected: usize = convs
        .iter()
        .take(max_convs)
        .map(|conv| conv["qa"].as_array().map(|qa| qa.len()).unwrap_or(0))
        .sum();
    let mut qa_attempted = 0usize;
    let mut retrieval_instrument_errors = 0usize;
    let mut failed_questions: std::collections::HashSet<(usize, usize)> = std::collections::HashSet::new();

    for (ci, conv) in convs.iter().enumerate() {
        if ci >= max_convs {
            break;
        }
        let facts_dir = tmp.path().join(format!("facts-sessions-{ci}"));
        std::fs::create_dir_all(&facts_dir).unwrap();
        let c = &conv["conversation"];
        let sample_id = conv["sample_id"].as_str().unwrap_or("conv");
        let route_session = m2.session_header.as_ref().map(|_| format!("ganesh-locomo-{}", mode2::session_component(sample_id)));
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
                let anchored = ganesh_core::temporal::anchor_relative_dates(&body, &date);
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
            // GANESH_LOCO_WIN_WORDS>0 selects word-budgeted overlapping windows
            // (same design as the LongMemEval ingestion) so the two chunking
            // strategies A/B on identical data. Default 0 keeps the measured
            // 6-turn stride-3 chunking: locomo turns are short (p50 22, max 80
            // words) so 6-turn windows already sit inside the truncation
            // budget — unlike LongMemEval's 200-word assistant turns.
            let win_words: usize = std::env::var("GANESH_LOCO_WIN_WORDS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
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
                        let anchored = ganesh_core::temporal::anchor_relative_dates(&body, &date);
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
                    let anchored = ganesh_core::temporal::anchor_relative_dates(&body, &date);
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
            let fact_passages: Vec<Value> = ganesh_core::segment::segment(&text)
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
                sha256: ganesh_core::citation::sha256_hex(&bytes),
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

        let consolidation_path = tmp.path().join(format!("consolidation-{ci}.txt"));
        std::fs::write(&consolidation_path, &consolidation_text).unwrap();

        // Ingest + index (timed).
        let t0 = Instant::now();
        let db_path = tmp.path().join(format!("{sample_id}-{ingest_key}.db"));
        let policy_path = tmp.path().join(format!("{sample_id}-policy.json"));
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
        ingest_total_ms += t0.elapsed().as_secs_f64() * 1000.0;
        store_bytes_total += std::fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);

        let transport_id = match &m2.consolidator {
            Some(crate::mode2::Transport::Command(cmd)) => format!("cmd:{cmd}"),
            Some(crate::mode2::Transport::OpenAi { url, model, .. }) => format!("openai:{url}:{model}"),
            None => "none".to_string(),
        };
        let cache_material = format!("{}|{}|{sample_id}-{ingest_key}|{}|{}|{}", benchutil::CONSOLIDATED_CACHE_WRITE_VERSION, benchutil::FACTS_EXTRACTOR_PROMPT_VERSION, m2.consolidate_profile, transport_id, m2.consolidate_reasoning_effort.as_deref().unwrap_or("default"));
        let chash = ganesh_core::citation::sha256_hex(cache_material.as_bytes());
        let ckey = format!("{sample_id}-{ingest_key}.facts-{}.db", &chash[..16]);
        let consolidated_cache = if cache_dir.is_empty() || m2.consolidate_profile != "facts" { None } else { Some(std::path::PathBuf::from(cache_dir).join(&ckey)) };
        let mut preconsolidated = false;
        if let Some(p) = &consolidated_cache {
            match restore_sqlite_cache(p, &db_path, entries.len()) {
                Ok(hit) => { preconsolidated = hit; if hit { consolidated_cache_hits += 1; } }
                Err(e) => {
                    eprintln!("locomo consolidated cache restore failed for {sample_id}: {e}");
                    consolidation_rows.push(json!({"sample_id": sample_id, "cache": "consolidated-restore-failed", "error": e}));
                }
            }
        }

        if !preconsolidated && std::env::var("GANESH_REQUIRE_CONSOLIDATED_CACHE").as_deref() == Ok("1") {
            eprintln!("required consolidated cache missing for {sample_id}");
            return 3;
        }
        let mut server = benchutil::spawn_server(&db_path, &policy_path);
        let mut question_caches: Vec<_> = conv["qa"].as_array().unwrap().iter().map(|_| benchutil::CitationCache::new(&server.rest, "owner-key", &unique_opens)).collect();
        let (brief_a, brief_a_error) = if m2.reader.is_some() {
            match benchutil::brief(&server.rest, "owner-key", sample_id, Some(&max_date)) {
                Ok(b) => {
                    let verif = benchutil::verify_brief_citations(&mut benchutil::CitationCache::new(&server.rest, "owner-key", &unique_opens), &b);
                    cites_checked += verif.references_checked;
                    cites_ok += verif.references_verified;
                    let err = (!verif.is_valid()).then(|| format!("brief citation integrity failure: {verif:?}"));
                    (b, err)
                }
                Err(e) => {
                    eprintln!("locomo brief failed for {sample_id}: {e}");
                    (Value::Null, Some(e))
                }
            }
        } else { (Value::Null, None) };
        let mut conv_lat: Vec<f64> = Vec::new();
        let mut conv_fact_lat: Vec<f64> = Vec::new();
        let mut conv_profile_lat: Vec<f64> = Vec::new();
        let mut conv_bundle_lat: Vec<f64> = Vec::new();
        let mut conv_hits: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        let mut conv_totals: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        let mut abstain_correct = 0usize;
        let mut abstain_total = 0usize;
        let mut strict_insufficient = 0usize;
        let mut uncertain_only = 0usize;
        let mut confident_leak = 0usize;
        let mut qa_rows: Vec<Value> = Vec::new();
        let mut uncertain_cnt = 0usize;

        for (qi, qa) in conv["qa"].as_array().unwrap().iter().enumerate() {
            let cat = qa["category"].to_string();
            let question = qa["question"].as_str().unwrap_or("");
            let evidence: Vec<String> = qa["evidence"]
                .as_array()
                .map(|a| a.iter().filter_map(|e| e.as_str().map(String::from)).collect())
                .unwrap_or_default();

            let t = Instant::now();
            let resp = benchutil::HTTP.post(&format!("{}/v1/search", server.rest))
                .send_json(json!({"query": question, "key": "owner-key", "top_k": top_k.max(10), "as_of": max_date}))
                .ok()
                .and_then(|r| r.into_json::<Value>().ok())
                .unwrap_or(json!({"status": "error"}));
            let lat = t.elapsed().as_secs_f64() * 1000.0;
            conv_lat.push(lat);
            qa_attempted += 1;

            let status = resp["status"].as_str().unwrap_or("error");
            let valid_response = matches!(status, "ok" | "insufficient_context" | "conflicting_evidence");
            if valid_response {
                qa_total += 1;
            } else {
                retrieval_instrument_errors += 1;
                failed_questions.insert((ci, qi));
            }
            let confidence = resp["confidence"].as_str().unwrap_or("");
            if confidence == "uncertain" {
                uncertain_cnt += 1;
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
                cites_checked += strict_verif.references_checked;
                cites_ok += strict_verif.references_verified;
            } else {
                let (c, o) = benchutil::verify_first_citation_mode1(&server.rest, "owner-key", &resp);
                unique_opens.set(unique_opens.get() + c);
                cites_checked += c;
                cites_ok += o;
            }

            // Mode-1 recall/latency above deliberately remains the strict
            // default retrieval contract. Mode-2 reader evaluation is the
            // explicit opt-in consumer of soft abstention, so issue a second
            // soft search only when a reader is active rather than changing
            // the Mode-1 measurement.
            let reader_resp = if m2.reader.is_some() {
                benchutil::search_soft(&server.rest, "owner-key", question, ganesh_core::search::plan::planned_top_k(question, top_k.max(14)), Some(&max_date), true)
            } else {
                resp.clone()
            };

            if cat == "5" && valid_response {
                abstain_total += 1;
                if status == "insufficient_context" {
                    abstain_correct += 1;
                    strict_insufficient += 1;
                } else if confidence == "uncertain" {
                    abstain_correct += 1;
                    uncertain_only += 1;
                } else {
                    confident_leak += 1;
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
                let label = cat_label(&qa["category"]);
                let adversarial = label == "cat5";
                let gold = gold_answer(&qa["answer"]);
                // The soft reader payload is verified through the same
                // per-question cache as the strict response, so overlapping
                // passages cost zero extra opens — but any broken citation in
                // the payload the reader actually saw is an instrumentation
                // error, never silently valid evidence.
                let reader_verif = if m2.reader.is_some() {
                    let v = benchutil::verify_citations(&mut question_caches[qi], &reader_resp);
                    cites_checked += v.references_checked;
                    cites_ok += v.references_verified;
                    v
                } else {
                    strict_verif
                };
                let reader_status = reader_resp["status"].as_str().unwrap_or("error");
                let reader_valid = benchutil::retrieval_valid(reader_status, &reader_verif);
                let out = if !valid_response {
                    mode2::instrumentation_outcome("search instrumentation error: no valid retrieval response".to_string())
                } else if !reader_valid {
                    mode2::instrumentation_outcome("search instrumentation error: no valid soft retrieval response".to_string())
                } else if let Some(err) = &brief_a_error {
                    mode2::instrumentation_outcome(format!("brief instrumentation error: {err}"))
                } else {
                    mode2::evaluate_question(
                        m2,
                        mode2::Mode2QuestionInput {
                            question,
                            gold_answer: &gold,
                            is_adversarial: adversarial,
                            category: &label,
                            as_of: &max_date,
                            session_id: route_session.as_deref(),
                        },
                        &reader_resp,
                        &brief_a,
                        &mut acct,
                    )
                };
                if arm_a.record_outcome(&label, adversarial, &out) {
                    failed_questions.insert((ci, qi));
                }
                let mut mode2_row = json!({"verbatim-only": mode2::outcome_json(&out)});
                if m2.strict_control {
                    let strict_out = if !valid_response || !strict_verif.is_valid() {
                        mode2::instrumentation_outcome("search instrumentation error: no valid strict retrieval response".to_string())
                    } else if let Some(err) = &brief_a_error {
                        mode2::instrumentation_outcome(format!("brief instrumentation error: {err}"))
                    } else {
                        mode2::evaluate_question(m2, mode2::Mode2QuestionInput { question, gold_answer: &gold, is_adversarial: adversarial, category: &label, as_of: &max_date, session_id: route_session.as_deref() }, &resp, &brief_a, &mut acct)
                    };
                    if arm_strict.record_outcome(&label, adversarial, &strict_out) { failed_questions.insert((ci, qi)); }
                    mode2_row["strict-verbatim"] = mode2::outcome_json(&strict_out);
                }
                if m2.full_context_control {
                    let mut transcript = consolidation_text.clone();
                    let mut truncated = false;
                    if transcript.split_whitespace().count() > m2.full_context_max_words {
                        transcript = transcript.split_whitespace().take(m2.full_context_max_words).collect::<Vec<_>>().join(" ");
                        truncated = true;
                    }
                    let full_out = mode2::evaluate_full_context(
                        m2,
                        mode2::Mode2QuestionInput { question, gold_answer: &gold, is_adversarial: adversarial, category: &label, as_of: &max_date, session_id: route_session.as_deref() },
                        &transcript,
                        truncated,
                        &mut acct,
                    );
                    if arm_full.record_outcome(&label, adversarial, &full_out) { failed_questions.insert((ci, qi)); }
                    let mut fj = mode2::outcome_json(&full_out);
                    fj["truncated"] = json!(truncated);
                    mode2_row["full-context-control"] = fj;
                }
                row["mode2"] = mode2_row;
            }
            if !valid_response {
                row["instrument_error"] = json!("invalid retrieval response");
            }
            qa_rows.push(row);
            if valid_response {
                *conv_totals.entry(cat.clone()).or_default() += 1;
                if r10 {
                    *conv_hits.entry(format!("{cat}|r10")).or_default() += 1;
                }
                if r5 {
                    *conv_hits.entry(format!("{cat}|r5")).or_default() += 1;
                }
                if r3 {
                    *conv_hits.entry(format!("{cat}|r3")).or_default() += 1;
                }
            }
        }

        let mut consolidation_succeeded = preconsolidated;
        if preconsolidated {
            consolidation_rows.push(json!({"sample_id": sample_id, "cache": "consolidated-hit"}));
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
                    &mut acct,
                ) {
                    Ok(v) => {
                        consolidation_succeeded = true;
                        consolidation_rows.push(json!({"sample_id": sample_id, "result": v}));
                    }
                    Err(e) => {
                        eprintln!("locomo consolidation failed for {sample_id}: {e}");
                        consolidation_rows.push(json!({"sample_id": sample_id, "error": e}));
                        return 3;
                    }
                }
            }
        }

        if m2.reader.is_some() && m2.consolidator.is_some() {
            let (brief_b, brief_b_error) = match benchutil::brief(&server.rest, "owner-key", sample_id, Some(&max_date)) {
                Ok(b) => {
                    let verif = benchutil::verify_brief_citations(&mut benchutil::CitationCache::new(&server.rest, "owner-key", &unique_opens), &b);
                    cites_checked += verif.references_checked;
                    cites_ok += verif.references_verified;
                    let err = (!verif.is_valid()).then(|| format!("brief citation integrity failure: {verif:?}"));
                    (b, err)
                }
                Err(e) => {
                    eprintln!("locomo consolidated brief failed for {sample_id}: {e}");
                    (Value::Null, Some(e))
                }
            };
            for (qi, qa) in conv["qa"].as_array().unwrap().iter().enumerate() {
                let question = qa["question"].as_str().unwrap_or("");
                // Retrieval-bundle latency is the sum of the three endpoint
                // calls only; benchmark-side citation auditing is excluded by
                // construction because each component is timed separately.
                let mut bundle_ms = 0.0f64;
                let t = Instant::now();
                let resp = benchutil::search_soft(&server.rest, "owner-key", question, ganesh_core::search::plan::planned_top_k(question, top_k.max(14)), Some(&max_date), true);
                let passage_ms = t.elapsed().as_secs_f64() * 1000.0;
                conv_lat.push(passage_ms);
                bundle_ms += passage_ms;
                let resp_verif = benchutil::verify_citations(&mut question_caches[qi], &resp);
                cites_checked += resp_verif.references_checked;
                cites_ok += resp_verif.references_verified;
                let label = cat_label(&qa["category"]);
                let adversarial = label == "cat5";
                let gold = gold_answer(&qa["answer"]);
                let resp_status = resp["status"].as_str().unwrap_or("error");
                let resp_valid = benchutil::retrieval_valid(resp_status, &resp_verif);
                let mut fact_verif = benchutil::EvidenceVerification::default();
                let facts_resp = if m2.consolidate_profile == "facts" {
                    let tf = Instant::now();
                    let fr = benchutil::facts_search(&server.rest, "owner-key", question, ganesh_core::search::plan::planned_top_k(question, top_k.max(14)), Some(&max_date));
                    let fact_ms = tf.elapsed().as_secs_f64() * 1000.0;
                    conv_fact_lat.push(fact_ms);
                    bundle_ms += fact_ms;
                    fact_verif = benchutil::verify_fact_citations(&mut question_caches[qi], &fr);
                    cites_checked += fact_verif.references_checked;
                    cites_ok += fact_verif.references_verified;
                    Some(fr)
                } else { None };
                let facts_valid = facts_resp.as_ref().map(|fr| benchutil::retrieval_valid(fr["status"].as_str().unwrap_or("error"), &fact_verif)).unwrap_or(true);
                // Profile attachment is intent-gated: aggregate questions
                // (list/count, comparison, preference, current state) gain a
                // cross-session supplement, while narrow single/temporal
                // lookups skip the endpoint entirely so profiles cannot
                // dilute one concrete passage detail.
                let profile_gated_in = m2.consolidate_profile == "facts" && ganesh_core::search::plan::should_attach_entity_profile(question);
                if m2.consolidate_profile == "facts" {
                    if profile_gated_in { profiles_gated_in += 1; } else { profiles_gated_out += 1; }
                }
                let (profile_resp, profile_valid) = if profile_gated_in {
                    let tp = Instant::now();
                    let pr = benchutil::facts_profile(&server.rest, "owner-key", question, Some(&max_date), 80);
                    let profile_ms = tp.elapsed().as_secs_f64() * 1000.0;
                    conv_profile_lat.push(profile_ms);
                    bundle_ms += profile_ms;
                    let pv = benchutil::verify_profile_citations(&mut question_caches[qi], &pr);
                    cites_checked += pv.references_checked;
                    cites_ok += pv.references_verified;
                    let valid = matches!(pr["status"].as_str().unwrap_or("error"), "ok"|"insufficient_context") && pv.is_valid();
                    (Some(pr), valid)
                } else { (None, true) };
                conv_bundle_lat.push(bundle_ms);
                // Compaction runs exactly ONCE per question against the same
                // facts array the reader sees; the compacted vector is reused
                // verbatim for instrumentation and both reader payloads.
                let compacted_profiles = profile_resp.as_ref().map(|pr| {
                    benchutil::compact_entity_profiles(pr, benchutil::PROFILE_COMPACTION_BUDGET, facts_resp.as_ref())
                });
                if let (Some(pr), Some(compacted)) = (profile_resp.as_ref(), compacted_profiles.as_ref()) {
                    profile_compaction.record_compacted(&mut question_caches[qi], pr, compacted);
                }
                let profile_attachment = compacted_profiles.as_ref().zip(profile_resp.as_ref())
                    .filter(|(result, _)| !result.profiles.is_empty())
                    .map(|(result, pr)| (result.profiles.as_slice(), &pr["status"]));
                let (resp, bc, bo) = benchutil::bridge_fact_citations(&mut question_caches[qi], &resp, facts_resp.as_ref());
                cites_checked += bc;
                cites_ok += bo;
                let (out, facts_only) = mode2::evaluate_consolidated_arms(
                    m2.consolidate_profile == "facts", profile_valid, profile_attachment.is_some(), &mut acct,
                    |with_profile, acct| {
                        if !resp_valid {
                            mode2::instrumentation_outcome("search instrumentation error: no valid consolidated retrieval response".to_string())
                        } else if !facts_valid {
                            mode2::instrumentation_outcome("facts search instrumentation error: no valid facts response".to_string())
                        } else if with_profile && !profile_valid {
                            mode2::instrumentation_outcome("entity profile instrumentation error: invalid response or citation".to_string())
                        } else if let Some(err) = &brief_b_error {
                            mode2::instrumentation_outcome(format!("consolidated brief instrumentation error: {err}"))
                        } else {
                            mode2::evaluate_question_dual(
                                m2,
                                mode2::Mode2QuestionInput {
                                    question,
                                    gold_answer: &gold,
                                    is_adversarial: adversarial,
                                    category: &label,
                                    as_of: &max_date,
                                    session_id: route_session.as_deref(),
                                },
                                &resp,
                                &brief_b,
                                facts_resp.as_ref(),
                                if with_profile { profile_attachment } else { None },
                                acct,
                            )
                        }
                    },
                );
                if arm_b.record_outcome(&label, adversarial, &out) {
                    failed_questions.insert((ci, qi));
                }
                qa_rows[qi]["mode2"]["consolidated+verbatim"] = mode2::outcome_json(&out);
                if let Some(facts_only_out) = facts_only {
                    if arm_facts_only.record_outcome(&label, adversarial, &facts_only_out) {
                        failed_questions.insert((ci, qi));
                    }
                    qa_rows[qi]["mode2"]["verbatim+facts-only"] = mode2::outcome_json(&facts_only_out);
                }
            }
        }

        peak_rss_kb = peak_rss_kb.max(benchutil::rss_kb(server.child.id()));
        server.child.kill().ok();
        server.child.wait().ok();
        if consolidation_succeeded && !preconsolidated {
            if let Some(cache_path) = &consolidated_cache {
                std::fs::create_dir_all(cache_dir).ok();
                if let Err(e) = save_sqlite_cache(&db_path, cache_path, entries.len()) {
                    eprintln!("locomo consolidated cache save failed for {sample_id}: {e}");
                    consolidation_rows.push(json!({"sample_id": sample_id, "cache": "consolidated-save-failed", "error": e}));
                }
            }
        }

        global_lat.extend(conv_lat.iter().cloned());
        global_fact_lat.extend(conv_fact_lat.iter().cloned());
        global_profile_lat.extend(conv_profile_lat.iter().cloned());
        global_bundle_lat.extend(conv_bundle_lat.iter().cloned());
        for (cat, tot) in &conv_totals {
            let e = cat_stats.entry(cat.clone()).or_insert(json!({"total":0,"r3":0,"r5":0,"r10":0}));
            e["total"] = json!(e["total"].as_u64().unwrap_or(0) + *tot as u64);
            for k in ["r3", "r5", "r10"] {
                e[k] = json!(e[k].as_u64().unwrap_or(0) + conv_hits.get(&format!("{cat}|{k}")).copied().unwrap_or(0) as u64);
            }
        }
        let entry = cat_stats.entry("__abstention__".to_string()).or_insert(json!({"total":0,"correct":0,"uncertain":0,"strict_insufficient":0,"uncertain_only":0,"confident_leak":0}));
        entry["total"] = json!(entry["total"].as_u64().unwrap_or(0) + abstain_total as u64);
        entry["correct"] = json!(entry["correct"].as_u64().unwrap_or(0) + abstain_correct as u64);
        entry["uncertain"] = json!(entry["uncertain"].as_u64().unwrap_or(0) + uncertain_cnt as u64);
        entry["strict_insufficient"] = json!(entry["strict_insufficient"].as_u64().unwrap_or(0) + strict_insufficient as u64);
        entry["uncertain_only"] = json!(entry["uncertain_only"].as_u64().unwrap_or(0) + uncertain_only as u64);
        entry["confident_leak"] = json!(entry["confident_leak"].as_u64().unwrap_or(0) + confident_leak as u64);

        report["conversations"].as_array_mut().unwrap().push(json!({
            "sample_id": sample_id,
            "sessions": entries.len(),
            "qa": conv_totals.values().sum::<usize>(),
            "mean_latency_ms": conv_lat.iter().sum::<f64>() / conv_lat.len().max(1) as f64,
            "qa_rows": qa_rows,
        }));
        println!("conv {sample_id}: {} sessions, {} qa done", entries.len(), conv_totals.values().sum::<usize>());
    }

    global_lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mean = global_lat.iter().sum::<f64>() / global_lat.len().max(1) as f64;
    let p50 = global_lat.get(global_lat.len() / 2).copied().unwrap_or(0.0);
    let p95 = global_lat.get((global_lat.len() as f64 * 0.95) as usize).copied().unwrap_or(0.0);
    global_profile_lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let profile_mean = global_profile_lat.iter().sum::<f64>() / global_profile_lat.len().max(1) as f64;
    let profile_p50 = global_profile_lat.get(global_profile_lat.len() / 2).copied().unwrap_or(0.0);
    let profile_p95 = global_profile_lat.get((global_profile_lat.len() as f64 * 0.95) as usize).copied().unwrap_or(0.0);
    global_fact_lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let fact_p50 = global_fact_lat.get(global_fact_lat.len() / 2).copied().unwrap_or(0.0);
    global_bundle_lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let bundle_p50 = global_bundle_lat.get(global_bundle_lat.len() / 2).copied().unwrap_or(0.0);
    let bundle_p95 = global_bundle_lat.get((global_bundle_lat.len() as f64 * 0.95) as usize).copied().unwrap_or(0.0);
    let instrument_errors_total = retrieval_instrument_errors + arm_a.instrument_errors + arm_b.instrument_errors + arm_facts_only.instrument_errors + arm_strict.instrument_errors + arm_full.instrument_errors;
    report["aggregate"] = json!({
        "categories": cat_stats,
        "qa_total": qa_total,
        "questions_selected": qa_selected,
        "questions_attempted": qa_attempted,
        "questions_scored": qa_total,
        "questions_failed_instrumentation": failed_questions.len(),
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
        "profiles_gated_in_queries": profiles_gated_in,
        "profiles_gated_out_queries": profiles_gated_out,
        "ingest_total_ms": ingest_total_ms,
        "store_bytes_total": store_bytes_total,
        "peak_rss_mb": peak_rss_kb as f64 / 1024.0,
        "citations_checked": cites_checked,
        "unique_citations_opened": unique_opens.get(),
        "citations_ok": cites_ok,
    });
    for (k, v) in profile_compaction.json().as_object().unwrap() {
        report["aggregate"][k] = v.clone();
    }
    if mode2_active {
        let accounting = acct.benchmark_json();
        for (k, v) in accounting.as_object().unwrap() {
            report[k] = v.clone();
        }
        let mut arms = serde_json::Map::new();
        if m2.reader.is_some() {
            arms.insert("verbatim-only".into(), { let mut v=locomo_arm_json(&arm_a); v["judge_kind"]=json!(mode2::judge_kind(m2)); v });
        }
        if m2.reader.is_some() && m2.consolidator.is_some() {
            if m2.consolidate_profile == "facts" {
                arms.insert("verbatim+facts-only".into(), { let mut v=locomo_arm_json(&arm_facts_only); v["judge_kind"]=json!(mode2::judge_kind(m2)); v });
            }
            arms.insert("consolidated+verbatim".into(), { let mut v=locomo_arm_json(&arm_b); v["judge_kind"]=json!(mode2::judge_kind(m2)); v });
        }
        if m2.strict_control {
            arms.insert("strict-verbatim".into(), { let mut v=locomo_arm_json(&arm_strict); v["judge_kind"]=json!(mode2::judge_kind(m2)); v });
        }
        if m2.full_context_control {
            arms.insert("full-context-control".into(), { let mut v=locomo_arm_json(&arm_full); v["judge_kind"]=json!(mode2::judge_kind(m2)); v });
        }
        report["mode2"] = json!({
            "arms": arms,
            "consolidation": consolidation_rows,
            "cache_hits": consolidated_cache_hits,
            "transports": mode2::runtime_json(m2),
            "notes": "verbatim-only is measured before consolidation writes; consolidated+verbatim is the same questions re-run after PR-2B direct consolidation. Cat-5 is always reported separately so 4-category paper comparisons cannot hide adversarial hallucinations.",
        });
    }
    report["provenance"] = benchutil::artifact_provenance();
    std::fs::write(out_path, serde_json::to_string_pretty(&report).unwrap()).unwrap();
    if mode2_active && m2.reader.is_some() {
        let nonadv_a = arm_a.total - arm_a.adversarial_total;
        let correct_nonadv_a = arm_a.correct - arm_a.adversarial_correct;
        print!("locomo mode2: verbatim-only 4cat {correct_nonadv_a}/{nonadv_a}, 5cat {}/{}, {} instrument errors", arm_a.correct, arm_a.total, arm_a.instrument_errors);
        if m2.consolidator.is_some() {
            let nonadv_b = arm_b.total - arm_b.adversarial_total;
            let correct_nonadv_b = arm_b.correct - arm_b.adversarial_correct;
            print!("; consolidated+verbatim 4cat {correct_nonadv_b}/{nonadv_b}, 5cat {}/{}, {} instrument errors", arm_b.correct, arm_b.total, arm_b.instrument_errors);
        }
        println!("; provider_calls={}, citations={cites_ok}/{cites_checked}", acct.reader.calls + acct.judge.calls + acct.consolidator.calls);
    }
    println!("locomo report written to {out_path}");
    benchutil::instrumented_exit_code(instrument_errors_total)
}


#[cfg(test)]
#[path = "locomotests.rs"]
mod tests;
