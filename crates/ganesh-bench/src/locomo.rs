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
// fixtures/benchmarks/locomo10.json: cat1 = multi-hop (n=282, 276
// multi-evidence), cat2 = temporal (n=321), cat3 = open-domain (n=96),
// cat4 = single-hop (n=841), cat5 = adversarial (n=446).
pub fn run_locomo(data_path: &str, top_k: usize, max_convs: usize, out_path: &str, cache_dir: &str, m2: &Mode2Runtime) -> i32 {
    let raw = std::fs::read_to_string(data_path).expect("read locomo data");
    let convs: Vec<Value> = serde_json::from_str(&raw).expect("parse locomo");
    let win_words_env: usize = std::env::var("GANESH_LOCO_WIN_WORDS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let ingest_digest = ganesh_core::citation::sha256_hex(
        format!("locomo-ingest-v2-blips|{win_words_env}|{}|{raw}", ganesh_core::embed::model_hash()).as_bytes()
    );
    let ingest_key = &ingest_digest[..16];
    let tmp = tempfile::tempdir().expect("tmpdir");
    let snap_dir = tmp.path().join("snapshots");
    std::fs::create_dir_all(&snap_dir).unwrap();
    let facts_dir = tmp.path().join("facts-sessions");
    std::fs::create_dir_all(&facts_dir).unwrap();

    let mode2_active = m2.reader.is_some() || m2.consolidator.is_some();
    let mut acct = mode2::ProviderAccounting::default();
    let mut arm_a = mode2::ArmStats::default();
    let mut arm_b = mode2::ArmStats::default();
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
    let mut ingest_total_ms = 0.0f64;
    let mut store_bytes_total = 0u64;
    let mut peak_rss_kb = 0u64;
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
        let c = &conv["conversation"];
        let sample_id = conv["sample_id"].as_str().unwrap_or("conv");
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
        let cached = if cache_dir.is_empty() {
            None
        } else {
            let p = std::path::PathBuf::from(cache_dir).join(format!("{sample_id}-{ingest_key}.db"));
            if p.exists() {
                std::fs::copy(&p, &db_path).expect("copy cached db");
                Some(p)
            } else {
                None
            }
        };
        if cached.is_none() {
            let mut store = Store::open(&db_path).expect("open");
            for entry in &entries {
                let bytes = std::fs::read(snap_dir.join(entry.file.trim_start_matches("snapshots/"))).unwrap();
                store.import_snapshot(entry, &bytes).expect("import");
            }
            store.rebuild_index().expect("rebuild");
            drop(store);
            if !cache_dir.is_empty() {
                std::fs::create_dir_all(cache_dir).ok();
                std::fs::copy(&db_path, std::path::PathBuf::from(cache_dir).join(format!("{sample_id}-{ingest_key}.db"))).ok();
            }
        } else {
            println!("conv {sample_id}: using cached ingest");
        }
        ingest_total_ms += t0.elapsed().as_secs_f64() * 1000.0;
        store_bytes_total += std::fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);

        let mut server = benchutil::spawn_server(&db_path, &policy_path);
        let (brief_a, brief_a_error) = if m2.reader.is_some() {
            match benchutil::brief(&server.rest, "owner-key", sample_id, Some(&max_date)) {
                Ok(b) => {
                    let (bc, bo) = benchutil::verify_brief_citations(&server.rest, "owner-key", &b);
                    cites_checked += bc;
                    cites_ok += bo;
                    (b, None)
                }
                Err(e) => {
                    eprintln!("locomo brief failed for {sample_id}: {e}");
                    (Value::Null, Some(e))
                }
            }
        } else { (Value::Null, None) };
        let mut conv_lat: Vec<f64> = Vec::new();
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
            let resp = ureq::post(&format!("{}/v1/search", server.rest))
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

            if mode2_active {
                let (c, o) = benchutil::verify_citations(&server.rest, "owner-key", &resp);
                cites_checked += c;
                cites_ok += o;
            } else {
                let (c, o) = benchutil::verify_first_citation_mode1(&server.rest, "owner-key", &resp);
                cites_checked += c;
                cites_ok += o;
            }

            // Mode-1 recall/latency above deliberately remains the strict
            // default retrieval contract. Mode-2 reader evaluation is the
            // explicit opt-in consumer of soft abstention, so issue a second
            // soft search only when a reader is active rather than changing
            // the Mode-1 measurement.
            let reader_resp = if m2.reader.is_some() {
                benchutil::search_soft(&server.rest, "owner-key", question, top_k.max(10), Some(&max_date), true)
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
                let reader_status = reader_resp["status"].as_str().unwrap_or("error");
                let reader_valid = matches!(reader_status, "ok" | "insufficient_context" | "conflicting_evidence");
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
                    let strict_out = if !valid_response {
                        mode2::instrumentation_outcome("search instrumentation error: no valid strict retrieval response".to_string())
                    } else {
                        mode2::evaluate_question(m2, mode2::Mode2QuestionInput { question, gold_answer: &gold, is_adversarial: adversarial, category: &label, as_of: &max_date }, &resp, &brief_a, &mut acct)
                    };
                    if arm_strict.record_outcome(&label, adversarial, &strict_out) { failed_questions.insert((ci, qi)); }
                    mode2_row["strict-verbatim"] = mode2::outcome_json(&strict_out);
                }
                if m2.full_context_control {
                    let mut transcript = consolidation_text.clone();
                    let mut truncated = false;
                    if transcript.split_whitespace().count() > 24000 {
                        transcript = transcript.split_whitespace().take(24000).collect::<Vec<_>>().join(" ");
                        truncated = true;
                    }
                    let control_resp = json!({"status":"ok","confidence":"full-context-control","passages":[{"rank":1,"passage_id":"full-context","revision":"full-context","section":"","occurred_at":max_date,"citation":"","text":transcript}]});
                    let full_out = mode2::evaluate_question(m2, mode2::Mode2QuestionInput { question, gold_answer: &gold, is_adversarial: adversarial, category: &label, as_of: &max_date }, &control_resp, &json!(null), &mut acct);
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

        if let Some(_cons) = &m2.consolidator {
            match mode2consolidate::consolidate_direct(
                &mode2consolidate::ConsolidationContext {
                    runtime: m2,
                    input_path: &consolidation_path,
                    facts_sessions_dir: Some(&facts_dir),
                    project: sample_id,
                    rest: &server.rest,
                    writer_key: "agent-key",
                    owner_key: "owner-key",
                    min_date: &min_date,
                    max_date: &max_date,
                },
                &mut acct,
            ) {
                Ok(v) => consolidation_rows.push(json!({"sample_id": sample_id, "result": v})),
                Err(e) => {
                    eprintln!("locomo consolidation failed for {sample_id}: {e}");
                    return 1;
                }
            }
        }

        if m2.reader.is_some() && m2.consolidator.is_some() {
            let (brief_b, brief_b_error) = match benchutil::brief(&server.rest, "owner-key", sample_id, Some(&max_date)) {
                Ok(b) => {
                    let (bc, bo) = benchutil::verify_brief_citations(&server.rest, "owner-key", &b);
                    cites_checked += bc;
                    cites_ok += bo;
                    (b, None)
                }
                Err(e) => {
                    eprintln!("locomo consolidated brief failed for {sample_id}: {e}");
                    (Value::Null, Some(e))
                }
            };
            for (qi, qa) in conv["qa"].as_array().unwrap().iter().enumerate() {
                let question = qa["question"].as_str().unwrap_or("");
                let t = Instant::now();
                let resp = benchutil::search_soft(&server.rest, "owner-key", question, top_k.max(10), Some(&max_date), true);
                conv_lat.push(t.elapsed().as_secs_f64() * 1000.0);
                let (c, o) = benchutil::verify_citations(&server.rest, "owner-key", &resp);
                cites_checked += c;
                cites_ok += o;
                let label = cat_label(&qa["category"]);
                let adversarial = label == "cat5";
                let gold = gold_answer(&qa["answer"]);
                let resp_status = resp["status"].as_str().unwrap_or("error");
                let resp_valid = matches!(resp_status, "ok" | "insufficient_context" | "conflicting_evidence");
                let facts_resp = if m2.consolidate_profile == "facts" {
                    let fr = benchutil::facts_search(&server.rest, "owner-key", question, top_k.max(10), Some(&max_date));
                    let (fc, fo) = benchutil::verify_fact_citations(&server.rest, "owner-key", &fr);
                    cites_checked += fc;
                    cites_ok += fo;
                    Some(fr)
                } else { None };
                let facts_valid = facts_resp.as_ref().map(|fr| matches!(fr["status"].as_str().unwrap_or("error"), "ok"|"insufficient_context"|"conflicting_evidence")).unwrap_or(true);
                let out = if !resp_valid {
                    mode2::instrumentation_outcome("search instrumentation error: no valid consolidated retrieval response".to_string())
                } else if !facts_valid {
                    mode2::instrumentation_outcome("facts search instrumentation error: no valid facts response".to_string())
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
                        },
                        &resp,
                        &brief_b,
                        facts_resp.as_ref(),
                        &mut acct,
                    )
                };
                if arm_b.record_outcome(&label, adversarial, &out) {
                    failed_questions.insert((ci, qi));
                }
                qa_rows[qi]["mode2"]["consolidated+verbatim"] = mode2::outcome_json(&out);
            }
        }

        peak_rss_kb = peak_rss_kb.max(benchutil::rss_kb(server.child.id()));
        server.child.kill().ok();
        server.child.wait().ok();

        global_lat.extend(conv_lat.iter().cloned());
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
    let instrument_errors_total = retrieval_instrument_errors + arm_a.instrument_errors + arm_b.instrument_errors;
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
        "ingest_total_ms": ingest_total_ms,
        "store_bytes_total": store_bytes_total,
        "peak_rss_mb": peak_rss_kb as f64 / 1024.0,
        "citations_checked": cites_checked,
        "citations_ok": cites_ok,
    });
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
            "transports": mode2::runtime_json(m2),
            "notes": "verbatim-only is measured before consolidation writes; consolidated+verbatim is the same questions re-run after PR-2B direct consolidation. Cat-5 is always reported separately so 4-category paper comparisons cannot hide adversarial hallucinations.",
        });
    }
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
mod tests {
    use super::*;
    use crate::mode2::{JudgeTransport, Transport};
    use std::os::unix::fs::PermissionsExt;

    fn write_exe(dir: &std::path::Path, name: &str, body: &str) -> String {
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p.to_string_lossy().to_string()
    }

    #[test]
    fn blip_caption_is_preserved_verbatim_in_turn_text() {
        let turn = json!({"text":"Look at this.", "blip_caption":"a red kite over the beach"});
        let body = turn_text_with_blip(&turn);
        assert_eq!(body, "Look at this. [Image: a red kite over the beach]");
        let transcript = format!("Conversation test session_1 on 2023-05-08\n\n[D1] [2023-05-08] Alice: {body}\n");
        let passages = ganesh_core::segment::segment(&transcript);
        assert!(passages.iter().any(|p| p.text.contains("[Image: a red kite over the beach]")));
        let plain = json!({"text":"No image."});
        assert_eq!(turn_text_with_blip(&plain), "No image.");
    }

    #[test]
    fn locomo_mode2_honest_four_cat_and_five_cat_aggregation() {
        let mut arm = mode2::ArmStats::default();
        arm.record("cat1", false, true);
        arm.record("cat4", false, false);
        arm.record("cat5", true, true);
        let v = locomo_arm_json(&arm);
        assert_eq!(v["overall_4cat_non_adversarial"]["correct"], json!(1));
        assert_eq!(v["overall_4cat_non_adversarial"]["total"], json!(2));
        assert_eq!(v["overall_5cat_full"]["correct"], json!(2));
        assert_eq!(v["overall_5cat_full"]["total"], json!(3));
        assert_eq!(v["cat5_adversarial_accuracy"], json!(1.0));
        assert_eq!(v["cat5_hallucination_rate"], json!(0.0));
    }

    #[test]
    fn locomo_mode2_end_to_end_offline() {
        let dir = tempfile::tempdir().unwrap();
        let fixture = json!([{
            "sample_id":"convtest",
            "conversation":{
                "speaker_a":"Alice","speaker_b":"Bob",
                "session_1_date_time":"1:56 pm on 8 May, 2023",
                "session_1":[
                    {"speaker":"Alice","text":"I bought a red bicycle on May 8.","dia_id":"D1"},
                    {"speaker":"Bob","text":"That sounds useful for commuting.","dia_id":"D2"}
                ]
            },
            "qa":[
                {"question":"What color bicycle did Alice buy?","category":1,"evidence":["D1"],"answer":"red"},
                {"question":"What alien spacecraft did Alice buy?","category":5,"evidence":[],"answer":"no alien spacecraft"}
            ]
        }]);
        let data = dir.path().join("loco.json");
        std::fs::write(&data, serde_json::to_string(&fixture).unwrap()).unwrap();
        let reader = write_exe(dir.path(), "reader.py", r#"#!/usr/bin/env python3
import sys,json
d=json.load(sys.stdin)
assert d['passages'] == [] or 'occurred_at' in d['passages'][0]
if 'alien' in d['question'].lower(): print(json.dumps({'answer':'INSUFFICIENT_CONTEXT','abstained':True}))
else: print(json.dumps({'answer':'red bicycle','abstained':False}))
"#);
        let judge = write_exe(dir.path(), "judge.py", r#"#!/usr/bin/env python3
import sys,json
d=json.load(sys.stdin)
p=d['prediction'].lower(); g=d['gold_answer'].lower()
ok=('insufficient' in p) if d['is_adversarial'] else (g.split()[0] in p)
print(json.dumps({'verdict':'CORRECT' if ok else 'WRONG','reason':'mock'}))
"#);
        let proc = write_exe(dir.path(), "proc.py", r#"#!/usr/bin/env python3
import sys,json
sys.stdin.read()
print(json.dumps({
 'evidence':[{'title':'bicycle transcript excerpt','text':'Alice: I bought a red bicycle on May 8.','scope':'','occurred_at':'2023-05-08'}],
 'checkpoints':[],
 'lessons':[{'category':'task','scope':'convtest','use_when':'Use when asked what Alice bought','check_locally':'check the bicycle transcript','what_was_tried':'answering without memory','outcome':'Alice bought a red bicycle','verification_status':'observed','audience':[],'occurred_at':'2023-05-08','supports_evidence_indices':[0]}]
}))
"#);
        let m1 = Mode2Runtime { reader: None, judge: None, consolidator: None , ..Default::default() };
        let out1 = dir.path().join("m1.json");
        assert_eq!(run_locomo(data.to_str().unwrap(), 10, 1, out1.to_str().unwrap(), "", &m1), 0);
        let r1: Value = serde_json::from_str(&std::fs::read_to_string(&out1).unwrap()).unwrap();
        assert_eq!(r1["provider_calls"], json!(0));
        assert_eq!(r1["aggregate"]["questions_selected"], json!(2));
        assert_eq!(r1["aggregate"]["questions_attempted"], json!(2));
        assert_eq!(r1["aggregate"]["questions_scored"], json!(2));
        assert_eq!(r1["aggregate"]["questions_failed_instrumentation"], json!(0));
        assert_eq!(r1["aggregate"]["instrument_errors"], json!(0));

        let runtime = Mode2Runtime {
            reader: Some(Transport::Command(reader.clone())),
            judge: Some(JudgeTransport::Command(judge.clone())),
            consolidator: None,
            ..Default::default()
        };
        let out2 = dir.path().join("m2a.json");
        assert_eq!(run_locomo(data.to_str().unwrap(), 10, 1, out2.to_str().unwrap(), "", &runtime), 0);
        let r2: Value = serde_json::from_str(&std::fs::read_to_string(&out2).unwrap()).unwrap();
        assert_eq!(r2["provider_calls"]["reader_calls"], json!(2));
        assert_eq!(r2["provider_calls"]["judge_calls"], json!(2));
        assert!(r2["mode2"]["arms"]["verbatim-only"]["overall_4cat_non_adversarial"]["total"].as_u64().unwrap() == 1);
        assert!(r2["aggregate"]["citations_ok"].as_u64().unwrap() <= r2["aggregate"]["citations_checked"].as_u64().unwrap());

        let runtime_b = Mode2Runtime {
            reader: Some(Transport::Command(reader)),
            judge: Some(JudgeTransport::Command(judge)),
            consolidator: Some(Transport::Command(proc)),
            consolidate_profile: "coding".into(),
            ..Default::default()
        };
        let out3 = dir.path().join("m2b.json");
        assert_eq!(run_locomo(data.to_str().unwrap(), 10, 1, out3.to_str().unwrap(), "", &runtime_b), 0);
        let r3: Value = serde_json::from_str(&std::fs::read_to_string(&out3).unwrap()).unwrap();
        assert_eq!(r3["provider_calls"]["consolidator_calls"], json!(1));
        assert!(r3["mode2"]["arms"]["consolidated+verbatim"]["overall_5cat_full"]["total"].as_u64().unwrap() == 2);
        assert!(r3["mode2"]["consolidation"][0]["result"]["verification"]["chronology_ok"].as_bool().unwrap());
    }
}
