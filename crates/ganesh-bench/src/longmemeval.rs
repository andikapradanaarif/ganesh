//! LongMemEval-S Mode-1 (offline retrieval) benchmark. Each question ships
//! its own haystack of chat sessions; every haystack is ingested into a fresh
//! store and queried over the live REST surface with zero provider calls,
//! mirroring locomo.rs. Recall is measured at session granularity: a hit
//! means a passage from any answer session appears within the top-k results.
//! `_abs` questions (whose answer session is deliberately absent) score on
//! abstention instead.

use ganesh_core::store::Store;
use ganesh_core::types::ManifestEntry;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::Instant;

fn sibling_binary(name: &str) -> std::path::PathBuf {
    let exe = std::env::current_exe().unwrap();
    exe.parent().unwrap().join(name)
}

struct Server {
    child: Child,
    rest: String,
}

fn spawn_server(db: &std::path::Path, policy: &std::path::Path) -> Server {
    let mut child = Command::new(sibling_binary("ganesh-server"))
        .arg("--db").arg(db)
        .arg("--bind").arg("127.0.0.1:0")
        .arg("--policy").arg(policy)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn server");
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).expect("server readiness line");
    let addr = line.trim().strip_prefix("listening ").expect("listening line").to_string();
    Server { child, rest: format!("http://{addr}") }
}

fn rss_kb(pid: u32) -> u64 {
    std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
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

/// Deterministic stratified sample: sort each question type's ids, then take
/// every `stride`-th so every category is represented proportionally.
fn stratified_sample(data: &[Value], target: usize) -> Vec<usize> {
    let mut by_type: std::collections::BTreeMap<String, Vec<usize>> = std::collections::BTreeMap::new();
    for (i, q) in data.iter().enumerate() {
        by_type
            .entry(q["question_type"].as_str().unwrap_or("?").to_string())
            .or_default()
            .push(i);
    }
    for idxs in by_type.values_mut() {
        idxs.sort_by_key(|&i| data[i]["question_id"].as_str().unwrap_or("").to_string());
    }
    let total = data.len();
    let mut picked: Vec<usize> = Vec::new();
    if target >= total {
        picked = (0..total).collect();
    } else {
        for idxs in by_type.values() {
            let share = ((idxs.len() as f64 / total as f64) * target as f64).round().max(1.0) as usize;
            let stride = (idxs.len() as f64 / share as f64).ceil().max(1.0) as usize;
            for (j, &i) in idxs.iter().enumerate() {
                if picked.len() >= target {
                    break;
                }
                if j % stride == 0 && picked.iter().filter(|&&p| idxs.contains(&p)).count() < share {
                    picked.push(i);
                }
            }
        }
    }
    picked.sort_unstable();
    picked
}

pub fn run_longmemeval(data_path: &str, top_k: usize, max_questions: usize, out_path: &str) -> i32 {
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
            format!("deterministic stratified by question_type, sorted ids, stride sampling, target {max_questions}")
        }
    );

    let tmp = tempfile::tempdir().expect("tmpdir");
    let mut type_stats: serde_json::Map<String, Value> = serde_json::Map::new();
    let mut lat_all: Vec<f64> = Vec::new();
    let mut ingest_total_ms = 0.0f64;
    let mut peak_rss_kb = 0u64;
    let mut cites_checked = 0usize;
    let mut cites_ok = 0usize;
    let mut abs_correct = 0usize;
    let mut abs_total = 0usize;
    let mut uncertain_cnt = 0usize;

    let mut qrows: Vec<Value> = Vec::new();
    for (qi, &di) in selection.iter().enumerate() {
        let q = &data[di];
        let qid = q["question_id"].as_str().unwrap_or("q");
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
        let mut entries: Vec<ManifestEntry> = Vec::new();
        let mut seen_entries: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        let mut dedup_n = 0usize;
        for (si, sess) in sessions.iter().enumerate() {
            let sid = sess_ids.get(si).cloned().unwrap_or_else(|| format!("s{si}"));
            let date = normalize_date(dates.get(si).map(String::as_str).unwrap_or(""));
            let mut text = format!("Chat session {sid} on {date}\n\n");
            let turns: Vec<&Value> = sess.as_array().map(|a| a.iter().collect()).unwrap_or_default();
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
                    let chunk = (budget - hdr_words).max(40);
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
            json!({"keys": {"owner-key": {"installation": "bench", "projects": [qid], "owner": true}}}).to_string(),
        )
        .unwrap();
        {
            let mut store = Store::open(&db_path).expect("open");
            for entry in &entries {
                let bytes = std::fs::read(snap_dir.join(&entry.file)).unwrap();
                store.import_snapshot(entry, &bytes).expect("import");
            }
            store.rebuild_index().expect("rebuild");
        }
        ingest_total_ms += t0.elapsed().as_secs_f64() * 1000.0;

        let mut server = spawn_server(&db_path, &policy_path);

        let t = Instant::now();
        let resp = ureq::post(&format!("{}/v1/search", server.rest))
            .send_json(json!({"query": question, "key": "owner-key", "top_k": top_k.max(10)}))
            .ok()
            .and_then(|r| r.into_json::<Value>().ok())
            .unwrap_or(json!({"status": "error"}));
        lat_all.push(t.elapsed().as_secs_f64() * 1000.0);

        let status = resp["status"].as_str().unwrap_or("?");
        let confidence = resp["confidence"].as_str().unwrap_or("");
        if confidence == "uncertain" {
            uncertain_cnt += 1;
        }

        if let Some(tok) = resp["passages"].as_array().and_then(|a| a.first()).and_then(|p| p["citation"].as_str()) {
            cites_checked += 1;
            if ureq::get(&format!("{}/v1/citations/{tok}", server.rest))
                .set("X-Ganesh-Key", "owner-key")
                .call()
                .is_ok()
            {
                cites_ok += 1;
            }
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
        if is_abs {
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
                let hit = answers.iter().any(|ans| texts.iter().take(n).any(|t| t.contains(ans.as_str())));
                if hit {
                    e[k] = json!(e[k].as_u64().unwrap_or(0) + 1);
                    row_hit[k] = json!(true);
                }
            }
        }

        qrows.push(json!({
            "question_id": q["question_id"].as_str().unwrap_or(""),
            "question_type": qtype,
            "status": status,
            "confidence": confidence,
            "r3": row_hit["r3"].as_bool().unwrap_or(false),
            "r5": row_hit["r5"].as_bool().unwrap_or(false),
            "r10": row_hit["r10"].as_bool().unwrap_or(false),
        }));
        peak_rss_kb = peak_rss_kb.max(rss_kb(server.child.id()));
        server.child.kill().ok();
        server.child.wait().ok();
        std::fs::remove_dir_all(&snap_dir).ok();

        if (qi + 1) % 10 == 0 || qi + 1 == selection.len() {
            println!("longmemeval: {}/{} questions done", qi + 1, selection.len());
        }
    }

    lat_all.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mean = lat_all.iter().sum::<f64>() / lat_all.len().max(1) as f64;
    let p50 = lat_all.get(lat_all.len() / 2).copied().unwrap_or(0.0);
    let p95 = lat_all.get((lat_all.len() as f64 * 0.95) as usize).copied().unwrap_or(0.0);

    let report = json!({
        "mode": "longmemeval-s-mode1-offline-retrieval",
        "top_k": top_k,
        "provider_calls": 0,
        "questions_selected": selection.len(),
        "questions_total": data.len(),
        "rows": qrows,
        "aggregate": {
            "types": type_stats,
            "abstention": {"total": abs_total, "correct": abs_correct},
            "uncertain_count": uncertain_cnt,
            "latency_mean_ms": mean,
            "latency_p50_ms": p50,
            "latency_p95_ms": p95,
            "ingest_total_ms": ingest_total_ms,
            "peak_rss_mb": peak_rss_kb as f64 / 1024.0,
            "citations_checked": cites_checked,
            "citations_ok": cites_ok,
        },
    });
    std::fs::write(out_path, serde_json::to_string_pretty(&report).unwrap()).unwrap();
    println!("longmemeval report written to {out_path}");
    0
}
