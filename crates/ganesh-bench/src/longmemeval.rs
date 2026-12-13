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
use ganesh_core::store::Store;
use ganesh_core::types::ManifestEntry;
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
    mix(b"lme-ingest-v2\0");
    mix(&serde_json::to_vec(question).unwrap_or_default());
    for var in ["GANESH_LME_WIN_WORDS", "GANESH_EMBEDDER_MODEL_DIR", "GANESH_RERANKER_MODEL_DIR", "GANESH_QA_VERIFIER_MODEL_DIR"] {
        mix(var.as_bytes());
        mix(std::env::var(var).unwrap_or_default().as_bytes());
    }
    for (var, rel) in [("GANESH_EMBEDDER_MODEL_DIR", "fixtures/embedder-model"), ("GANESH_RERANKER_MODEL_DIR", "fixtures/reranker-model"), ("GANESH_QA_VERIFIER_MODEL_DIR", "fixtures/qa-verifier-model")] {
        let dir = std::env::var(var).unwrap_or_else(|_| rel.into());
        for file in ["model-int8.onnx", "tokenizer.json"] {
            let path = std::path::Path::new(&dir).join(file);
            mix(file.as_bytes());
            mix(&std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0).to_le_bytes());
        }
    }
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

fn validate_sqlite_cache(path: &std::path::Path, expected_revisions: usize) -> Result<ganesh_core::store::SnapshotStats, String> {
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
    let unique_opens = std::cell::Cell::new(0);
    let mut cites_checked = 0usize;
    let mut cites_ok = 0usize;
    let mut questions_attempted = 0usize;
    let mut questions_scored = 0usize;
    let mut retrieval_instrument_errors = 0usize;
    let mut failed_questions: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut abs_correct = 0usize;
    let mut abs_total = 0usize;
    let mut uncertain_cnt = 0usize;

    let mut qrows: Vec<Value> = Vec::new();
    let mut consolidated_cache_hits = 0usize;
    for (qi, &di) in selection.iter().enumerate() {
        let q = &data[di];
        let qid = q["question_id"].as_str().unwrap_or("q");
        let route_session = m2.session_header.as_ref().map(|_| format!("ganesh-lme-{}", mode2::session_component(qid)));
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

        // Ingest the haystack: one article per session, overlapping 6-turn
        // stride-3 windows, relative dates anchored to the session date.
        let snap_dir = tmp.path().join(format!("snaps-{qi}"));
        std::fs::create_dir_all(&snap_dir).unwrap();
        let facts_dir = tmp.path().join(format!("facts-{qi}"));
        std::fs::create_dir_all(&facts_dir).unwrap();
        let mut entries: Vec<ManifestEntry> = Vec::new();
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
                let anchored = ganesh_core::temporal::anchor_relative_dates(body, &date).replace('\n', " ");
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
            // GANESH_LME_WIN_WORDS=0 selects the legacy 6-turn stride-3
            // chunking so the two ingestion modes can A/B on identical data.
            let budget: usize = std::env::var("GANESH_LME_WIN_WORDS").ok().and_then(|v| v.parse().ok()).unwrap_or(200);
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
                        let anchored = ganesh_core::temporal::anchor_relative_dates(body, &date);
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
                let anchored = ganesh_core::temporal::anchor_relative_dates(body, &date);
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
            let sha = ganesh_core::citation::sha256_hex(&bytes);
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
            let fact_passages: Vec<Value> = ganesh_core::segment::segment(&text)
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
                sha256: ganesh_core::citation::sha256_hex(&bytes),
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
        let db_path = tmp.path().join(format!("q{qi}.db"));
        let policy_path = tmp.path().join(format!("q{qi}-policy.json"));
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
        let consolidation_path = tmp.path().join(format!("consolidation-{qi}.txt"));
        std::fs::write(&consolidation_path, &consolidation_text).unwrap();
        ingest_total_ms += t0.elapsed().as_secs_f64() * 1000.0;

        let transport_id = match &m2.consolidator {
            Some(crate::mode2::Transport::Command(cmd)) => format!("cmd:{cmd}"),
            Some(crate::mode2::Transport::OpenAi { url, model, .. }) => format!("openai:{url}:{model}"),
            None => "none".to_string(),
        };
        let cache_material = format!("{}|{}|{cache_key}|{}|{}|{}", benchutil::CONSOLIDATED_CACHE_WRITE_VERSION, benchutil::FACTS_EXTRACTOR_PROMPT_VERSION, m2.consolidate_profile, transport_id, m2.consolidate_reasoning_effort.as_deref().unwrap_or("default"));
        let chash = ganesh_core::citation::sha256_hex(cache_material.as_bytes());
        let ckey = format!("{}.facts-{}.db", cache_key, &chash[..16]);
        let consolidated_cache = if cache_dir.is_empty() || m2.consolidate_profile != "facts" { None } else { Some(std::path::PathBuf::from(cache_dir).join(&ckey)) };
        let mut preconsolidated = false;
        if let Some(p) = &consolidated_cache {
            match restore_sqlite_cache(p, &db_path, entries.len()) {
                Ok(hit) => { preconsolidated = hit; if hit { consolidated_cache_hits += 1; } }
                Err(e) => {
                    eprintln!("longmemeval consolidated cache restore failed for {qid}: {e}");
                    consolidation_rows.push(json!({"question_id": qid, "cache": "consolidated-restore-failed", "error": e}));
                }
            }
        }
        if !preconsolidated && std::env::var("GANESH_REQUIRE_CONSOLIDATED_CACHE").as_deref() == Ok("1") {
            eprintln!("required consolidated cache missing for {qid}");
            return 3;
        }
        let mut server = benchutil::spawn_server(&db_path, &policy_path);
        let mut citations = benchutil::CitationCache::new(&server.rest, "owner-key", &unique_opens);

        let qdate = normalize_date(q["question_date"].as_str().unwrap_or(""));
        let t = Instant::now();
        questions_attempted += 1;
        let resp = benchutil::HTTP.post(&format!("{}/v1/search", server.rest))
            .send_json(json!({"query": question, "key": "owner-key", "top_k": top_k.max(10), "as_of": qdate}))
            .ok()
            .and_then(|r| r.into_json::<Value>().ok())
            .unwrap_or(json!({"status": "error"}));
        lat_all.push(t.elapsed().as_secs_f64() * 1000.0);

        // Keep the measured Mode-1 retrieval strict; the reader arm alone
        // opts into soft abstention through a separate request.
        let reader_resp = if m2.reader.is_some() {
            benchutil::search_soft(&server.rest, "owner-key", question, ganesh_core::search::plan::planned_top_k(question, top_k.max(14)), Some(&qdate), true)
        } else {
            resp.clone()
        };

        let status = resp["status"].as_str().unwrap_or("error");
        let valid_response = matches!(status, "ok" | "insufficient_context" | "conflicting_evidence");
        if valid_response {
            questions_scored += 1;
        } else {
            retrieval_instrument_errors += 1;
            failed_questions.insert(qid.to_string());
        }
        let confidence = resp["confidence"].as_str().unwrap_or("");
        if confidence == "uncertain" {
            uncertain_cnt += 1;
        }

        let mut strict_verif = benchutil::EvidenceVerification::default();
        if mode2_active {
            strict_verif = benchutil::verify_citations(&mut citations, &resp);
            cites_checked += strict_verif.references_checked;
            cites_ok += strict_verif.references_verified;
        } else {
            let (c, o) = benchutil::verify_first_citation_mode1(&server.rest, "owner-key", &resp);
            unique_opens.set(unique_opens.get() + c);
            cites_checked += c;
            cites_ok += o;
        }

        let texts: Vec<String> = resp["passages"]
            .as_array()
            .map(|a| a.iter().filter_map(|p| p["text"].as_str().map(String::from)).collect())
            .unwrap_or_default();
        let _hit_articles: Vec<String> = resp["passages"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|p| {
                        p["passage_id"]
                            .as_str()
                            .unwrap_or("")
                            .split('#')
                            .next()
                            .unwrap_or("")
                            .to_string()
                    })
                    .collect()
            })
            .unwrap_or_default();

        let e = type_stats.entry(qtype.to_string()).or_insert(json!({"total":0,"r3":0,"r5":0,"r10":0}));
        let mut row_hit = json!({"r3": false, "r5": false, "r10": false});
        if !valid_response {
            // Invalid retrieval instrumentation never enters recall or
            // abstention denominators; the row below records the failure explicitly.
        } else if is_abs {
            abs_total += 1;
            if status == "insufficient_context" || confidence == "uncertain" {
                abs_correct += 1;
            }
        } else {
            e["total"] = json!(e["total"].as_u64().unwrap_or(0) + 1);
            for (k, n) in [("r3", 3usize), ("r5", 5usize), ("r10", 10usize)] {
                // Session-granularity recall mirrors locomo.rs: the session id
                // is embedded in every ingested turn line as `[<sid>]`, so a
                // hit is textual presence in the returned passage — robust to
                // article/revision id ornamentation in passage ids.
                let hit = answers.iter().any(|ans| texts.iter().take(n).any(|t| t.contains(&format!("[{ans}]"))));
                if hit {
                    e[k] = json!(e[k].as_u64().unwrap_or(0) + 1);
                    row_hit[k] = json!(true);
                }
            }
        }

        let mut mode2_row = serde_json::Map::new();
        if m2.reader.is_some() {
            let (brief, brief_error) = match benchutil::brief(&server.rest, "owner-key", qid, Some(&qdate)) {
                Ok(b) => {
                    let verif = benchutil::verify_brief_citations(&mut citations, &b);
                    cites_checked += verif.references_checked;
                    cites_ok += verif.references_verified;
                    let err = (!verif.is_valid()).then(|| format!("brief citation integrity failure: {verif:?}"));
                    (b, err)
                }
                Err(e) => {
                    eprintln!("longmemeval brief failed for {qid}: {e}");
                    (Value::Null, Some(e))
                }
            };
            let gold = answer_text(&q["answer"]);
            let eval_cat = if is_abs { "_abs" } else { qtype };
            // The soft reader payload is verified through the same citation
            // cache as the strict response: overlapping passages cost zero
            // extra opens, while any broken citation in the payload the
            // reader actually saw becomes an instrumentation error.
            let reader_verif = if m2.reader.is_some() {
                let v = benchutil::verify_citations(&mut citations, &reader_resp);
                cites_checked += v.references_checked;
                cites_ok += v.references_verified;
                v
            } else {
                strict_verif
            };
            let reader_status = reader_resp["status"].as_str().unwrap_or("error");
            let reader_valid = benchutil::retrieval_valid(reader_status, &reader_verif);
            let out = if !reader_valid {
                mode2::instrumentation_outcome("search instrumentation error: no valid soft retrieval response".to_string())
            } else if let Some(err) = &brief_error {
                mode2::instrumentation_outcome(format!("brief instrumentation error: {err}"))
            } else {
                mode2::evaluate_question(
                    m2,
                    mode2::Mode2QuestionInput { question, gold_answer: &gold, is_adversarial: is_abs, category: eval_cat, as_of: &qdate, session_id: route_session.as_deref() },
                    &reader_resp,
                    &brief,
                    &mut acct,
                )
            };
            if arm_a.record_outcome(eval_cat, is_abs, &out) {
                failed_questions.insert(qid.to_string());
            }
            mode2_row.insert("verbatim-only".into(), mode2::outcome_json(&out));
            if m2.strict_control {
                let strict_out = if !valid_response || !strict_verif.is_valid() {
                    mode2::instrumentation_outcome("search instrumentation error: no valid strict retrieval response".to_string())
                } else if let Some(err) = &brief_error {
                    mode2::instrumentation_outcome(format!("brief instrumentation error: {err}"))
                } else {
                    mode2::evaluate_question(
                        m2,
                        mode2::Mode2QuestionInput { question, gold_answer: &gold, is_adversarial: is_abs, category: eval_cat, as_of: &qdate, session_id: route_session.as_deref() },
                        &resp,
                        &brief,
                        &mut acct,
                    )
                };
                if arm_strict.record_outcome(eval_cat, is_abs, &strict_out) { failed_questions.insert(qid.to_string()); }
                mode2_row.insert("strict-verbatim".into(), mode2::outcome_json(&strict_out));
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
                    mode2::Mode2QuestionInput { question, gold_answer: &gold, is_adversarial: is_abs, category: eval_cat, as_of: &qdate, session_id: route_session.as_deref() },
                    &transcript,
                    truncated,
                    &mut acct,
                );
                if arm_full.record_outcome(eval_cat, is_abs, &full_out) { failed_questions.insert(qid.to_string()); }
                let mut fj = mode2::outcome_json(&full_out);
                fj["truncated"] = json!(truncated);
                mode2_row.insert("full-context-control".into(), fj);
            }
        }
        let mut consolidation_succeeded = false;
        if m2.consolidator.is_some() {
            let mut consolidation_error: Option<String> = None;
            if preconsolidated {
                consolidation_rows.push(json!({"question_id": qid, "cache": "consolidated-hit"}));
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
                &mut acct,
            ) {
                Ok(v) => { consolidation_succeeded = true; consolidation_rows.push(json!({"question_id": qid, "result": v})) },
                Err(e) => {
                    eprintln!("longmemeval consolidation failed for {qid}: {e}");
                    consolidation_rows.push(json!({"question_id": qid, "error": e}));
                    arm_b.instrument_errors += 1;
                    failed_questions.insert(qid.to_string());
                    consolidation_error = Some(e);
                }
            }
            }
            if m2.reader.is_some() && consolidation_error.is_none() {
                let (brief, brief_error) = match benchutil::brief(&server.rest, "owner-key", qid, Some(&qdate)) {
                    Ok(b) => {
                        let verif = benchutil::verify_brief_citations(&mut citations, &b);
                        cites_checked += verif.references_checked;
                        cites_ok += verif.references_verified;
                        let err = (!verif.is_valid()).then(|| format!("brief citation integrity failure: {verif:?}"));
                        (b, err)
                    }
                    Err(e) => {
                        eprintln!("longmemeval consolidated brief failed for {qid}: {e}");
                        (Value::Null, Some(e))
                    }
                };
                // Retrieval-bundle latency is the sum of the endpoint calls
                // only; benchmark-side citation auditing is excluded because
                // each component is timed separately.
                let mut bundle_ms = 0.0f64;
                let tp2 = std::time::Instant::now();
                let resp2 = benchutil::search_soft(&server.rest, "owner-key", question, ganesh_core::search::plan::planned_top_k(question, top_k.max(14)), Some(&qdate), true);
                let passage_ms = tp2.elapsed().as_secs_f64() * 1000.0;
                consolidated_passage_lat.push(passage_ms);
                bundle_ms += passage_ms;
                let resp2_verif = benchutil::verify_citations(&mut citations, &resp2);
                cites_checked += resp2_verif.references_checked;
                cites_ok += resp2_verif.references_verified;
                let gold = answer_text(&q["answer"]);
                let resp2_status = resp2["status"].as_str().unwrap_or("error");
                let resp2_valid = benchutil::retrieval_valid(resp2_status, &resp2_verif);
                let mut fact_verif = benchutil::EvidenceVerification::default();
                let facts_resp = if m2.consolidate_profile == "facts" {
                    let tf = std::time::Instant::now();
                    let fr = benchutil::facts_search(&server.rest, "owner-key", question, ganesh_core::search::plan::planned_top_k(question, top_k.max(14)), Some(&qdate));
                    let fact_ms = tf.elapsed().as_secs_f64() * 1000.0;
                    fact_lat_all.push(fact_ms);
                    bundle_ms += fact_ms;
                    fact_verif = benchutil::verify_fact_citations(&mut citations, &fr);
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
                    let tp = std::time::Instant::now();
                    let pr = benchutil::facts_profile(&server.rest, "owner-key", question, Some(&qdate), 80);
                    let profile_ms = tp.elapsed().as_secs_f64() * 1000.0;
                    profile_lat_all.push(profile_ms);
                    bundle_ms += profile_ms;
                    let pv = benchutil::verify_profile_citations(&mut citations, &pr);
                    cites_checked += pv.references_checked;
                    cites_ok += pv.references_verified;
                    let valid = matches!(pr["status"].as_str().unwrap_or("error"), "ok"|"insufficient_context") && pv.is_valid();
                    (Some(pr), valid)
                } else { (None, true) };
                bundle_lat_all.push(bundle_ms);
                // Compaction runs exactly ONCE per question against the same
                // facts array the reader sees; the compacted vector is reused
                // verbatim for instrumentation and both reader payloads.
                let compacted_profiles = profile_resp.as_ref().map(|pr| {
                    benchutil::compact_entity_profiles(pr, benchutil::PROFILE_COMPACTION_BUDGET, facts_resp.as_ref())
                });
                if let (Some(pr), Some(compacted)) = (profile_resp.as_ref(), compacted_profiles.as_ref()) {
                    profile_compaction.record_compacted(&mut citations, pr, compacted);
                }
                let profile_attachment = compacted_profiles.as_ref().zip(profile_resp.as_ref())
                    .filter(|(result, _)| !result.profiles.is_empty())
                    .map(|(result, pr)| (result.profiles.as_slice(), &pr["status"]));
                let (resp2, bc, bo) = benchutil::bridge_fact_citations(&mut citations, &resp2, facts_resp.as_ref());
                cites_checked += bc;
                cites_ok += bo;
                let (out, facts_only) = mode2::evaluate_consolidated_arms(
                    m2.consolidate_profile == "facts", profile_valid, profile_attachment.is_some(), &mut acct,
                    |with_profile, acct| {
                        if !resp2_valid {
                            mode2::instrumentation_outcome("search instrumentation error: no valid consolidated retrieval response".to_string())
                        } else if !facts_valid {
                            mode2::instrumentation_outcome("facts search instrumentation error: no valid facts response".to_string())
                        } else if with_profile && !profile_valid {
                            mode2::instrumentation_outcome("entity profile instrumentation error: invalid response or citation".to_string())
                        } else if let Some(err) = &brief_error {
                            mode2::instrumentation_outcome(format!("consolidated brief instrumentation error: {err}"))
                        } else {
                            mode2::evaluate_question_dual(
                                m2,
                                mode2::Mode2QuestionInput { question, gold_answer: &gold, is_adversarial: is_abs, category: if is_abs { "_abs" } else { qtype }, as_of: &qdate, session_id: route_session.as_deref() },
                                &resp2,
                                &brief,
                                facts_resp.as_ref(),
                                if with_profile { profile_attachment } else { None },
                                acct,
                            )
                        }
                    },
                );
                if arm_b.record_outcome(if is_abs { "_abs" } else { qtype }, is_abs, &out) {
                    failed_questions.insert(qid.to_string());
                }
                mode2_row.insert("consolidated+verbatim".into(), mode2::outcome_json(&out));
                if let Some(facts_only_out) = facts_only {
                    if arm_facts_only.record_outcome(if is_abs { "_abs" } else { qtype }, is_abs, &facts_only_out) {
                        failed_questions.insert(qid.to_string());
                    }
                    mode2_row.insert("verbatim+facts-only".into(), mode2::outcome_json(&facts_only_out));
                }
            } else if let Some(e) = consolidation_error {
                mode2_row.insert("consolidated+verbatim".into(), json!({"answer": "", "abstained": false, "correct": false, "verdict": "ERROR", "judge_reason": "consolidation instrumentation error", "reader_error": null, "judge_error": e}));
            }
        }
        let mut qrow = json!({
            "question_id": q["question_id"].as_str().unwrap_or(""),
            "question_type": qtype,
            "status": status,
            "confidence": confidence,
            "r3": row_hit["r3"].as_bool().unwrap_or(false),
            "r5": row_hit["r5"].as_bool().unwrap_or(false),
            "r10": row_hit["r10"].as_bool().unwrap_or(false),
        });
        if !valid_response {
            qrow["instrument_error"] = json!("invalid retrieval response");
        }
        if mode2_active {
            qrow["mode2"] = Value::Object(mode2_row);
        }
        qrows.push(qrow);
        peak_rss_kb = peak_rss_kb.max(rss_kb(server.child.id()));
        server.child.kill().ok();
        let _ = server.child.wait();
        if consolidation_succeeded && !preconsolidated && !cache_dir.is_empty() {
            std::fs::create_dir_all(cache_dir).ok();
            let cache_path = std::path::PathBuf::from(cache_dir).join(&ckey);
            if let Err(e) = save_sqlite_cache(&db_path, &cache_path, entries.len()) {
                eprintln!("longmemeval consolidated cache save failed for {qid}: {e}");
                consolidation_rows.push(json!({"question_id": qid, "cache": "consolidated-save-failed", "error": e}));
            }
        }
        std::fs::remove_dir_all(&snap_dir).ok();

        if (qi + 1) % 10 == 0 || qi + 1 == selection.len() {
            println!("longmemeval: {}/{} questions done", qi + 1, selection.len());
        }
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
            "unique_citations_opened": unique_opens.get(),
            "citations_ok": cites_ok,
        },
    });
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
        report["mode2"] = json!({"arms": arms, "consolidation": consolidation_rows, "cache_hits": consolidated_cache_hits, "transports": mode2::runtime_json(m2)});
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
            "sha256": ganesh_core::citation::sha256_hex(text.as_bytes()),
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
        let bin = crate::benchutil::sibling_binary("ganesh-bench");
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

}
