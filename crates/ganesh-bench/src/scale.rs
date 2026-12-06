//! Scale and latency benchmark (issue #228): proves the speed workstreams at
//! 50k passages with exact measured numbers — incremental write latency,
//! eligibility computation, hybrid recall, end-to-end search cold vs
//! cache-warm, and peak RSS.
//!
//! The synthetic store is deterministic (fixed-seed xorshift, fixed vocab):
//! multi-project revisions with realistic word-salad text, supersession
//! chains, revocations and tier-2 records, so the measured query shapes
//! exercise the real eligibility/support/dense paths rather than a trivial
//! single-project scan.

use ganesh_core::store::{eligible_revisions, revoke, Store};
use ganesh_core::tier2::{self, EvidenceSpec};
use ganesh_core::types::ManifestEntry;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Deterministic PRNG — no external deps, stable across platforms and runs.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn pick<'a>(&mut self, items: &'a [&'a str]) -> &'a str {
        items[(self.next() % items.len() as u64) as usize]
    }
}

const VOCAB: &[&str] = &[
    "deploy", "rollback", "cache", "latency", "migration", "schema", "wedding", "venue", "budget",
    "invoice", "vendor", "contract", "renewal", "kubernetes", "postgres", "redis", "backup",
    "restore", "incident", "postmortem", "oncall", "alert", "threshold", "dashboard", "metric",
    "hiking", "trail", "campsite", "reservation", "permit", "piano", "lesson", "practice",
    "recital", "chord", "recipe", "sourdough", "hydration", "proofing", "starter", "flour",
    "meeting", "agenda", "minutes", "action", "deadline", "quarterly", "review", "hiring",
    "interview", "candidate", "offer", "onboarding", "laptop", "keyboard", "monitor", "warranty",
];

const PROJECTS: &[&str] = &["work-infra", "work-people", "personal-life", "home-projects", "public"];

fn synth_text(rng: &mut Rng, seed_len: usize) -> String {
    let mut words = Vec::with_capacity(seed_len);
    for _ in 0..seed_len {
        words.push(rng.pick(VOCAB));
    }
    // Capitalize first words so the salient-entity extractor has realistic
    // proper-noun material to work with.
    let mut out = String::new();
    for (i, w) in words.iter().enumerate() {
        if i % 7 == 0 {
            out.push_str(&format!("{}{}", w[..1].to_uppercase(), &w[1..]));
        } else {
            out.push_str(w);
        }
        out.push(' ');
        if i % 11 == 10 {
            out.push_str(&format!("in 20{:02} ", 10 + rng.next() % 15));
        }
    }
    out.trim().to_string()
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn summarize_ms(label: &str, samples: &mut [f64], out: &mut Value) {
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let p50 = percentile(samples, 0.50);
    let p95 = percentile(samples, 0.95);
    println!("  {label}: p50 {p50:.2} ms, p95 {p95:.2} ms (n={})", samples.len());
    out[label] = json!({"p50_ms": p50, "p95_ms": p95, "n": samples.len()});
}

/// Peak-RSS sampler: `ps` snapshots in a background thread, max wins. Not a
/// hardware counter — a bounded approximation that is honest about what it
/// measures (sampled peak, not instantaneous peak). Samples the bench process
/// AND any registered child pids separately (PR #229 review): the end-to-end
/// search phase runs in a ganesh-server child owning its own inference
/// sessions and caches, so bench-only RSS is not the system's footprint.
/// Returns (bench_peak_mb, children_peak_mb) — independent per-process peaks;
/// their sum is an upper bound since the peaks need not coincide.
fn sample_rss_peak(
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    children: std::sync::Arc<std::sync::Mutex<Vec<u32>>>,
) -> std::thread::JoinHandle<(f64, f64)> {
    let pid = std::process::id();
    std::thread::spawn(move || {
        let rss_of = |p: u32| -> f64 {
            Command::new("ps").args(["-o", "rss=", "-p", &p.to_string()]).output().ok()
                .and_then(|out| String::from_utf8(out.stdout).ok())
                .and_then(|text| text.trim().parse::<f64>().ok())
                .unwrap_or(0.0) / 1024.0
        };
        let (mut bench_peak, mut child_peak) = (0f64, 0f64);
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            bench_peak = bench_peak.max(rss_of(pid));
            let extra: Vec<u32> = children.lock().map(|g| g.clone()).unwrap_or_default();
            for c in extra {
                child_peak = child_peak.max(rss_of(c));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        (bench_peak, child_peak)
    })
}

struct Server {
    child: Child,
    rest: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn sibling_binary(name: &str) -> std::path::PathBuf {
    let exe = std::env::current_exe().unwrap();
    exe.parent().unwrap().join(name)
}

/// Tier-2 field-cap-safe synthetic text: the 400-byte per-field validation
/// cap rejects 50-word synth text (measured: up to ~440 bytes), which is how
/// the pre-fix bench silently lost its checkpoint writes. Truncate to a
/// conservative byte budget with headroom for multibyte-safe char boundaries.
fn cap_field(s: &str) -> String {
    s.chars().take(300).collect()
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

fn entry_for(rev: &str, article: &str, project: &str, text: &str, supersedes: Option<String>) -> ManifestEntry {
    let bytes = text.as_bytes();
    serde_json::from_value(json!({
        "article_id": article,
        "title": format!("Scale article {article}"),
        "revision": rev,
        "bytes": bytes.len(),
        "sha256": ganesh_core::citation::sha256_hex(bytes),
        "file": format!("{rev}.txt"),
        "project": project,
        "author": "scale-bench",
        "source_type": "wiki",
        "occurred_at": "2025-06-15",
        "supersedes": supersedes,
        "supersede_mode": if supersedes.is_some() { "full" } else { "" },
    })).expect("manifest entry")
}

pub fn run_scale(passages: usize, queries: usize, writes: usize) -> i32 {
    let mut report = json!({"kind": "bench-scale.v1", "passages_target": passages});
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let child_pids = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let rss_handle = sample_rss_peak(stop.clone(), child_pids.clone());
    let tmp = tempfile::tempdir().expect("tmpdir");
    let db_path = tmp.path().join("scale.db");

    // ---- build the synthetic store ----------------------------------------
    // ~8 passages per revision keeps the passage count honest while bounding
    // import count; multi-project spread exercises cross-project eligibility.
    let per_rev = 8usize;
    let n_revisions = passages.div_ceil(per_rev);
    let build_start = Instant::now();
    let mut rng = Rng(0x9E3779B97F4A7C15);
    let mut total_passages = 0usize;
    {
        let mut store = Store::open(&db_path).expect("open store");
        let mut chain_state: std::collections::HashMap<usize, (String, usize)> = std::collections::HashMap::new();
        for i in 0..n_revisions {
            let project = PROJECTS[i % PROJECTS.len()];
            let rev = format!("scale-r{i}");
            let article = format!("scale-a{}", i % 200);
            // Chain structure (PR #229 review): depth-1 chains cannot measure
            // chain-walk cost — eligibility walks each hop independently, so
            // total work is proportional to the SUM of chain depths. Seven
            // independent chains of depth up to 6 exercise the deep-chain
            // worst case without degenerating the visible-corpus composition.
            let supersedes = if i % 25 == 24 && i >= 25 {
                let key = i % 7;
                let prior = chain_state.get(&key).cloned();
                match prior {
                    Some((prev, depth)) if depth < 6 => {
                        chain_state.insert(key, (rev.clone(), depth + 1));
                        Some(prev)
                    }
                    _ => {
                        chain_state.insert(key, (rev.clone(), 1));
                        None
                    }
                }
            } else {
                None
            };
            let mut body = String::new();
            for _ in 0..per_rev {
                body.push_str(&synth_text(&mut rng, 90));
                body.push_str("\n\n");
            }
            let entry = entry_for(&rev, &article, project, &body, supersedes);
            store.import_snapshot(&entry, body.as_bytes()).expect("import");
            total_passages += per_rev;
        }
        // Revocations: ~1% of revisions revoked in their home project, so
        // revocation filtering is exercised at scale.
        for i in (0..n_revisions).step_by(100) {
            let project = PROJECTS[i % PROJECTS.len()];
            revoke(&store, &format!("scale-r{i}"), project).expect("revoke");
        }
        // Tier-2 records: a realistic sprinkle of evidence writes through the
        // production write path, including the incremental indexing they now
        // carry.
        let owned: Vec<String> = PROJECTS.iter().map(|s| s.to_string()).collect();
        let mut evidence_revs: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
        for i in 0..20 {
            let project = PROJECTS[i % PROJECTS.len()];
            let spec = EvidenceSpec {
                event_id: format!("scale-ev-{i}"),
                article_id: format!("ev-{project}-{i}"),
                title: format!("Evidence {project}"),
                project: project.to_string(),
                scope: String::new(),
                source_type: "capture".to_string(),
                occurred_at: "2025-06-16".to_string(),
                text: synth_text(&mut rng, 60),
                supersedes: None,
                supersede_mode: String::new(),
                claim_key: String::new(),
            };
            let receipt = tier2::write_evidence(&mut store, &spec, "scale-bench", &owned, &owned).expect("evidence write must land: silent rejection would corrupt measurements");
            evidence_revs.entry(project.to_string()).or_default().push(receipt.revision);
        }
        // Tier-2 checkpoints and lessons: unverified status needs no support
        // grounding, keeping the synthetic builder simple while still mixing
        // tier-2 metadata rows into the eligibility and recall measurements.
        for i in 0..10 {
            let project = PROJECTS[i % PROJECTS.len()];
            // Half observed+supported (PR #229 review): unsupported unverified
            // records skip the recursive home-grounding validation path —
            // supported writes exercise it at scale. Supports reference the
            // evidence revisions written above, satisfying write-time
            // grounding in the home-project context.
            let (vstatus, supports): (&str, Vec<String>) = if i % 2 == 0 {
                ("observed", evidence_revs.get(project).cloned().unwrap_or_default().into_iter().take(1).collect())
            } else {
                ("unverified", vec![])
            };
            let cp: tier2::CheckpointSpec = serde_json::from_value(json!({
                "event_id": format!("scale-cp-{i}"),
                "project": project,
                "objective": format!("scale checkpoint objective {i}"),
                "completed_work": cap_field(&synth_text(&mut rng, 50)),
                "verification_status": vstatus,
                "supports": supports,
            }))
            .expect("checkpoint spec");
            tier2::write_checkpoint(&mut store, &cp, "scale-bench", &owned, &owned).expect("checkpoint write must land");
            let ls: tier2::LessonSpec = serde_json::from_value(json!({
                "event_id": format!("scale-ls-{i}"),
                "project": project,
                "category": "task",
                "use_when": "Use when scale-bench regression measurements are needed",
                "check_locally": "yes",
                "scope": "scale-bench",
                "what_was_tried": cap_field(&synth_text(&mut rng, 25)),
                "outcome": cap_field(&synth_text(&mut rng, 15)),
                "verification_status": "unverified",
            }))
            .expect("lesson spec");
            tier2::write_lesson(&mut store, &ls, "scale-bench", &owned, &owned).expect("lesson write must land");
        }
        println!("  store built: {total_passages} passages across {n_revisions} revisions in {:.1?}", build_start.elapsed());
        report["build"] = json!({"passages": total_passages, "revisions": n_revisions, "seconds": build_start.elapsed().as_secs_f64()});
    }

    // ---- write latency at scale --------------------------------------------
    let mut write_samples: Vec<f64> = Vec::new();
    {
        let mut store = Store::open(&db_path).expect("open store");
        let owned: Vec<String> = PROJECTS.iter().map(|s| s.to_string()).collect();
        for i in 0..writes {
            let project = PROJECTS[i % PROJECTS.len()];
            let spec = EvidenceSpec {
                event_id: format!("scale-write-{i}"),
                article_id: format!("ev-{project}"),
                title: format!("Evidence {project}"),
                project: project.to_string(),
                scope: String::new(),
                source_type: "capture".to_string(),
                occurred_at: "2025-06-17".to_string(),
                text: synth_text(&mut rng, 60),
                supersedes: None,
                supersede_mode: String::new(),
                claim_key: String::new(),
            };
            let t = Instant::now();
            let r = tier2::write_evidence(&mut store, &spec, "scale-bench", &owned, &owned).expect("write");
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(r.status, "accepted", "measured write must be accepted");
            write_samples.push(ms);
        }
    }
    println!("incremental single-write latency at {total_passages} passages:");
    summarize_ms("write_ms", &mut write_samples, &mut report);

    // ---- eligibility computation latency ------------------------------------
    let mut elig_samples: Vec<f64> = Vec::new();
    {
        let store = Store::open(&db_path).expect("open store");
        let projects: Vec<String> = vec!["public".to_string(), "work-infra".to_string(), "personal-life".to_string()];
        for _ in 0..queries.max(5) {
            let t = Instant::now();
            let set = eligible_revisions(&store, &projects, "2025-06-18", "").expect("scale eligibility read");
            elig_samples.push(t.elapsed().as_secs_f64() * 1000.0);
            assert!(!set.is_empty(), "eligibility must admit visible revisions");
        }
    }
    println!("eligibility computation latency:");
    summarize_ms("eligibility_ms", &mut elig_samples, &mut report);

    // ---- hybrid recall latency ----------------------------------------------
    let mut recall_samples: Vec<f64> = Vec::new();
    let mut query_strings: Vec<String> = Vec::new();
    {
        let store = Store::open(&db_path).expect("open store");
        let projects: Vec<String> = vec!["public".to_string(), "work-infra".to_string(), "personal-life".to_string()];
        let cfg = ganesh_core::search::RetrievalConfig::default();
        let mut qrng = Rng(0xDEADBEEFCAFE);
        for _ in 0..queries {
            let q = format!("{} {} {}", qrng.pick(VOCAB), qrng.pick(VOCAB), qrng.pick(VOCAB));
            query_strings.push(q.clone());
            let qvec = ganesh_core::embed::embed_query(&q);
            let t = Instant::now();
            let view = ganesh_core::search::fetch_phase(&store, &q, qvec.as_deref(), &projects, "2025-06-18", 3, "", &cfg);
            recall_samples.push(t.elapsed().as_secs_f64() * 1000.0);
            drop(view);
        }
    }
    println!("hybrid recall (BM25 + cached dense) latency:");
    summarize_ms("recall_ms", &mut recall_samples, &mut report);

    // ---- end-to-end search: cold vs cache-warm -------------------------------
    let policy_path = tmp.path().join("policy.json");
    {
        let keys: serde_json::Map<String, Value> = PROJECTS
            .iter()
            .map(|p| {
                (
                    format!("key-{p}"),
                    json!({"installation": format!("inst-{p}"), "projects": [p], "owner": true}),
                )
            })
            .collect();
        std::fs::write(&policy_path, serde_json::to_string_pretty(&json!({"keys": keys})).unwrap()).expect("policy");
    }
    let server = spawn_server(&db_path, &policy_path);
    if let Ok(mut g) = child_pids.lock() {
        g.push(server.child.id());
    }
    let mut cold_samples: Vec<f64> = Vec::new();
    let mut warm_samples: Vec<f64> = Vec::new();
    let mut cache_hits_seen = false;
    for q in &query_strings {
        // Explicit as_of: the cache key includes the read horizon, and the
        // whole point is comparing identical repeated reads.
        let body = json!({"query": q, "key": "key-work-infra", "as_of": "2025-06-18", "top_k": 3});
        let t = Instant::now();
        let cold = ureq::post(&format!("{}/v1/search", server.rest)).send_json(body.clone());
        cold_samples.push(t.elapsed().as_secs_f64() * 1000.0);
        let t = Instant::now();
        let warm = ureq::post(&format!("{}/v1/search", server.rest)).send_json(body);
        warm_samples.push(t.elapsed().as_secs_f64() * 1000.0);
        match (cold, warm) {
            (Ok(c), Ok(w)) => {
                let cj = c.into_json::<Value>().unwrap_or(json!({}));
                let wj = w.into_json::<Value>().unwrap_or(json!({}));
                if cj != wj {
                    eprintln!("MISMATCH: warm response differs from cold — cache correctness failure");
                    return 1;
                }
            }
            _ => {
                eprintln!("search request failed during scale bench");
                return 1;
            }
        }
    }
    // Verify the cache actually served the warm reads.
    if let Ok(health) = ureq::get(&format!("{}/v1/health", server.rest)).call() {
        let hj = health.into_json::<Value>().unwrap_or(json!({}));
        let hits = hj.pointer("/search_cache/hits").and_then(Value::as_u64).unwrap_or(0);
        cache_hits_seen = hits >= queries as u64;
        report["cache_hits"] = json!(hits);
    }
    println!("end-to-end search latency (cold):");
    summarize_ms("search_cold_ms", &mut cold_samples, &mut report);
    println!("end-to-end search latency (cache-warm):");
    summarize_ms("search_warm_ms", &mut warm_samples, &mut report);
    if !cache_hits_seen {
        eprintln!("WARNING: warm reads did not register as cache hits — check the query cache");
        report["cache_verified"] = json!(false);
    } else {
        println!("  cache-warm reads verified as cache hits via /v1/health");
        report["cache_verified"] = json!(true);
    }
    drop(server);

    // ---- peak RSS -------------------------------------------------------------
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let (bench_peak, server_peak) = rss_handle.join().unwrap_or((0.0, 0.0));
    println!("peak RSS (sampled): bench {bench_peak:.0} MB, server {server_peak:.0} MB, combined upper bound {:.0} MB", bench_peak + server_peak);
    report["peak_rss_bench_mb"] = json!(bench_peak);
    report["peak_rss_server_mb"] = json!(server_peak);
    // Upper bound: independent per-process peaks need not coincide in time.
    report["peak_rss_mb"] = json!(bench_peak + server_peak);
    report["with_models"] = json!(ganesh_core::embed::available());

    println!("\nscale bench JSON:");
    println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
    let out_path = std::env::var("GANESH_SCALE_OUT").unwrap_or_else(|_| "/tmp/ganesh-scale.json".to_string());
    if let Ok(mut f) = std::fs::File::create(&out_path) {
        let _ = writeln!(f, "{}", serde_json::to_string_pretty(&report).unwrap_or_default());
        println!("written to {out_path}");
    }
    0
}
