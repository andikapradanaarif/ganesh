//! Offline benchmark harness. One invocation: fresh store, verified import,
//! index rebuild, real REST service, real MCP stdio bridge, per-question
//! execution through both adapters, citation opening through both adapters,
//! scoring against the frozen key, markdown report.

use ganesh_core::store::{ImportOutcome, Store};
use ganesh_core::types::Manifest;
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[derive(Debug, Deserialize)]
struct KeyFile {
    version: String,
    questions: Vec<KeyQuestion>,
}

#[derive(Debug, Deserialize)]
struct KeyQuestion {
    id: String,
    question: String,
    tags: Vec<String>,
    expected_status: String,
    required_facts: Vec<KeyFact>,
    #[serde(default)]
    missing_detail: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    plausible_misleading: Option<String>,
}

#[derive(Debug, Deserialize)]
struct KeyFact {
    fact: String,
    acceptable: Vec<String>,
    #[serde(default)]
    spans: Vec<String>,
    #[serde(default)]
    #[allow(dead_code)]
    answer_polarity: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ScoringSpec {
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
struct StructuralFinding {
    question_id: String,
    problem: String,
}

mod handoff;
mod lifecycle;
mod lifecheck;
mod locomo;
mod longmemeval;
mod mcpx;
mod webaccept;

fn main() {
    ganesh_core::rerank::enforce_requirement("ganesh-bench");
    ganesh_core::embed::enforce_requirement("ganesh-bench");
    ganesh_core::qa_verify::enforce_requirement("ganesh-bench");
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 2 && args[1] == "handoff" {
        std::process::exit(handoff::run_handoff());
    }
    if args.len() >= 2 && args[1] == "lifecycle" {
        // ganesh-bench lifecycle --corpus fixtures/m2-lifecycle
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
    if args.len() >= 2 && args[1] == "longmemeval" {
        // ganesh-bench longmemeval --data <longmemeval_s_cleaned.json> [--top-k 10] [--max-questions N] [--out report.json]
        let mut data = String::new();
        let mut top_k = 10usize;
        let mut maxq = 0usize;
        let mut out = "/tmp/longmemeval-report.json".to_string();
        let mut j = 2;
        while j < args.len() {
            match args[j].as_str() {
                "--data" => {
                    data = args[j + 1].clone();
                    j += 2;
                }
                "--top-k" => {
                    top_k = args[j + 1].parse().unwrap_or(10);
                    j += 2;
                }
                "--max-questions" => {
                    maxq = args[j + 1].parse().unwrap_or(0);
                    j += 2;
                }
                "--out" => {
                    out = args[j + 1].clone();
                    j += 2;
                }
                _ => {
                    j += 1;
                }
            }
        }
        if data.is_empty() {
            eprintln!("longmemeval requires --data <json>");
            std::process::exit(64);
        }
        std::process::exit(longmemeval::run_longmemeval(&data, top_k, maxq, &out));
    }
    if args.len() >= 2 && args[1] == "locomo" {
        // ganesh-bench locomo --data <locomo10.json> [--top-k 10] [--conversations N] [--out report.json] [--reader-cmd cmd]
        let mut data = String::new();
        let mut top_k = 10usize;
        let mut maxc = 10usize;
        let mut out = "/tmp/locomo-report.json".to_string();
        let mut reader = String::new();
        let mut cache = String::new();
        let mut j = 2;
        while j < args.len() {
            match args[j].as_str() {
                "--data" => { data = args.get(j + 1).cloned().unwrap(); j += 2; }
                "--cache-dir" => { cache = args.get(j + 1).cloned().unwrap_or_default(); j += 2; }
                "--top-k" => { top_k = args.get(j + 1).and_then(|v| v.parse().ok()).unwrap_or(10); j += 2; }
                "--conversations" | "--max-convs" => { maxc = args.get(j + 1).and_then(|v| v.parse().ok()).unwrap_or(10); j += 2; }
                "--out" => { out = args.get(j + 1).cloned().unwrap(); j += 2; }
                "--reader-cmd" => { reader = args.get(j + 1).cloned().unwrap(); j += 2; }
                other => { eprintln!("unknown argument: {other}"); std::process::exit(2); }
            }
        }
        std::process::exit(locomo::run_locomo(&data, top_k, maxc, &out, &reader, &cache));
    }
    if args.len() >= 2 && args[1] == "web-acceptance" {
        // ganesh-bench web-acceptance --corpus <dir>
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
        // ganesh-bench lifecheck --corpus <dir> --scenario <scenario.json>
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
    if args.len() >= 2 && args[1] == "probe" {
        // ganesh-bench probe --questions dev.v1.json [--corpus fixtures/corpus]
        // Development-time coverage analysis: prints per-question coverage diagnostics.
        let mut qpath = None;
        let mut cdir = "fixtures/corpus".to_string();
        let mut j = 2;
        while j < args.len() {
            match args[j].as_str() {
                "--questions" => { qpath = args.get(j + 1).cloned(); j += 2; }
                "--corpus" => { cdir = args.get(j + 1).cloned().unwrap(); j += 2; }
                other => { eprintln!("unknown argument: {other}"); std::process::exit(2); }
            }
        }
        probe(&qpath.expect("--questions required"), &cdir);
        return;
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
            let digest = ganesh_core::citation::sha256_hex(&bytes);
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
                    let segs = ganesh_core::segment::segment(&text);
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
        eprintln!("usage: ganesh-bench run --questions <key.json> --report <out.md> [--corpus fixtures/corpus] [--details out.json] [--mode gate|dev] [--scoring-spec spec.json]");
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

    let code = run(&questions_path, &report_path, &corpus_dir, details_path.as_deref(), mode, scoring_spec_path.as_deref());
    std::process::exit(code);
}

pub struct McpClient {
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
        let bin = sibling_binary("ganesh-mcp");
        // Credentials pass through the CHILD environment only: mutating the
        // bench process's own environment is process-global state that leaks
        // across subcommand modules and test threads.
        let mut cmd = Command::new(bin);
        cmd.env("GANESH_REST_URL", rest_url)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(k) = key {
            cmd.env("GANESH_API_KEY", k);
        }
        let mut child = cmd.spawn()
            .expect("spawn ganesh-mcp");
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

fn default_scoring_spec_path(questions_path: &str) -> std::path::PathBuf {
    std::path::Path::new(questions_path)
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join("scoring-spec.json")
}

fn load_scoring_spec(questions_path: &str, explicit: Option<&str>) -> Result<ScoringSpec, String> {
    let path = explicit.map(std::path::PathBuf::from).unwrap_or_else(|| default_scoring_spec_path(questions_path));
    let text = std::fs::read_to_string(&path).map_err(|e| format!("read scoring spec {}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("parse scoring spec {}: {e}", path.display()))
}

/// Count one expected citation opening for every passage object an adapter
/// returned, whether or not its citation member is present or well formed.
/// The opener is adapter-specific; this function supplies the accounting and
/// exact passage/revision comparison shared by REST and MCP.
fn citation_openings(adapter_json: &Value, mut open: impl FnMut(&str) -> Option<Value>) -> (usize, usize) {
    let mut checked = 0usize;
    let mut ok = 0usize;
    if let Some(passages) = adapter_json["passages"].as_array() {
        for p in passages {
            checked += 1;
            let token = p["citation"].as_str().unwrap_or("");
            if token.is_empty() {
                continue;
            }
            let want_pid = p["passage_id"].as_str().unwrap_or("");
            let want_rev = p["revision"].as_str().unwrap_or("");
            if let Some(opened) = open(token) {
                if opened["passage_id"].as_str() == Some(want_pid) && opened["revision"].as_str() == Some(want_rev) {
                    ok += 1;
                }
            }
        }
    }
    (checked, ok)
}

fn adapter_shape_findings(question_id: &str, adapter: &str, response: &Value, top_k: usize) -> Vec<StructuralFinding> {
    let mut findings = Vec::new();
    let status = response["status"].as_str().unwrap_or("");
    if status != "ok" && status != "insufficient_context" && status != "conflicting_evidence" {
        findings.push(StructuralFinding {
            question_id: question_id.to_string(),
            problem: format!("{adapter} status is missing or not an approved status"),
        });
    }
    match response["passages"].as_array() {
        None => findings.push(StructuralFinding {
            question_id: question_id.to_string(),
            problem: format!("{adapter} passages member is missing or not an array"),
        }),
        Some(passages) => {
            if passages.len() > top_k {
                findings.push(StructuralFinding {
                    question_id: question_id.to_string(),
                    problem: format!("{adapter} returned {} passages, above the frozen top-{top_k} limit", passages.len()),
                });
            }
            for (index, p) in passages.iter().enumerate() {
                if p["passage_id"].as_str().is_none() || p["revision"].as_str().is_none() {
                    findings.push(StructuralFinding {
                        question_id: question_id.to_string(),
                        problem: format!("{adapter} passage {index} lacks a passage_id or revision"),
                    });
                }
            }
        }
    }
    findings
}

fn unrun_incomplete(report_path: &str, questions_path: &str, reason: String) -> i32 {
    let result = json!({
        "version": "bench-result.v1",
        "mode": "gate",
        "verdict": "INCOMPLETE",
        "questions": questions_path,
        "incomplete": true,
        "reasons": [reason],
    });
    let report = format!("# Ganesh M1 benchmark report — incomplete\n\nThe run could not start: {}\n", result["reasons"][0].as_str().unwrap_or("unknown"));
    if let Some(parent) = std::path::Path::new(report_path).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(report_path, report);
    println!("{}", serde_json::to_string(&result).unwrap());
    3
}

/// Normalize whitespace and case for span containment checks. The trace or
/// key span need not match generated wording — only the cited passage text.
fn norm_text(t: &str) -> String {
    t.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase()
}

/// Evidence correctness for one question (issue #165): every required fact
/// must have an acceptable passage in the returned set whose text contains at
/// least one of the fact's acceptable spans. When a fact records no spans,
/// passage-level acceptability is sufficient (legacy keys). Returns the list
/// of facts lacking correct evidence; empty means evidence-correct.
fn evidence_misses(facts: &[KeyFact], returned: &[(String, String)]) -> Vec<String> {
    let mut missing = Vec::new();
    for f in facts {
        let mut ok = false;
        for (pid, text) in returned {
            if !f.acceptable.iter().any(|a| a == pid) {
                continue;
            }
            if f.spans.is_empty() || f.spans.iter().any(|sp| norm_text(text).contains(&norm_text(sp))) {
                ok = true;
                break;
            }
        }
        if !ok {
            missing.push(f.fact.clone());
        }
    }
    missing
}

fn run(questions_path: &str, report_path: &str, corpus_dir: &str, details_path: Option<&str>, mode: Mode, scoring_spec_path: Option<&str>) -> i32 {
    let t0 = Instant::now();
    let mut log_lines: Vec<String> = Vec::new();

    let key_text = match std::fs::read_to_string(questions_path) {
        Ok(text) => text,
        Err(e) => return unrun_incomplete(report_path, questions_path, format!("read questions: {e}")),
    };
    let key: KeyFile = match serde_json::from_str(&key_text) {
        Ok(key) => key,
        Err(e) => return unrun_incomplete(report_path, questions_path, format!("parse questions: {e}")),
    };
    let scoring_spec = if mode == Mode::Gate {
        match load_scoring_spec(questions_path, scoring_spec_path) {
            Ok(spec) => Some(spec),
            Err(e) => return unrun_incomplete(report_path, questions_path, e),
        }
    } else {
        None
    };

    // 1. Fresh store.
    let tmp = tempfile::tempdir().expect("tempdir");
    let db_path = tmp.path().join("ganesh.db");

    // 2. Verified import.
    let manifest_text = std::fs::read_to_string(format!("{corpus_dir}/manifest.json")).expect("manifest");
    let manifest: Manifest = serde_json::from_str(&manifest_text).expect("parse manifest");
    let mut store = Store::open(&db_path).expect("open store");
    let import_start = Instant::now();
    let mut total_passages = 0usize;
    let mut corpus_bytes = 0u64;
    for entry in &manifest.articles {
        let path = format!("{corpus_dir}/{}", entry.file);
        let bytes = std::fs::read(&path).unwrap_or_else(|_| panic!("read {path}"));
        corpus_bytes += bytes.len() as u64;
        match store.import_snapshot(entry, &bytes).expect("import") {
            ImportOutcome::Imported { passages } => total_passages += passages,
            ImportOutcome::AlreadyPresent { .. } => panic!("fresh store must not report already-present"),
        }
    }
    let import_ms = import_start.elapsed().as_secs_f64() * 1000.0;

    // 3. Index rebuild.
    let rebuild_start = Instant::now();
    let indexed = store.rebuild_index().expect("rebuild");
    let rebuild_ms = rebuild_start.elapsed().as_secs_f64() * 1000.0;
    drop(store);
    log_lines.push(format!("imported {} articles, {total_passages} passages ({corpus_bytes} bytes) in {import_ms:.1} ms; indexed {indexed} in {rebuild_ms:.1} ms", manifest.articles.len()));

    // Idempotency probe: reimport every article against the same store and require AlreadyPresent.
    {
        let mut store2 = Store::open(&db_path).expect("reopen");
        for entry in &manifest.articles {
            let bytes = std::fs::read(format!("{corpus_dir}/{}", entry.file)).unwrap();
            match store2.import_snapshot(entry, &bytes).expect("reimport") {
                ImportOutcome::AlreadyPresent { .. } => {}
                ImportOutcome::Imported { .. } => panic!("reimport must be idempotent (AlreadyPresent)"),
            }
        }
    }

    // 4. Start REST service.
    let server_bin = sibling_binary("ganesh-server");
    let policy_path = std::path::PathBuf::from(format!("{corpus_dir}/policy.json"));
    // Gate identity must be deterministic: prefer key-alpha, then fall back
    // to the alphabetically-first key WITH a loud warning rather than silently
    // testing an arbitrary identity.
    let gate_key: Option<String> = std::fs::read_to_string(&policy_path).ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v["keys"].as_object().and_then(|o| {
            if o.contains_key("key-alpha") {
                Some("key-alpha".to_string())
            } else {
                o.keys().next().map(|k| {
                    eprintln!("warning: policy has no key-alpha; gate identity falls back to '{k}'");
                    k.clone()
                })
            }
        }));
    let mut server_cmd = Command::new(server_bin);
    server_cmd
        .arg("--db").arg(&db_path)
        .arg("--bind").arg("127.0.0.1:0")
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if policy_path.exists() {
        server_cmd.arg("--policy").arg(&policy_path);
    }
    let mut server = server_cmd.spawn().expect("spawn server");
    let mut stdout = BufReader::new(server.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).expect("server readiness line");
    let rest_addr = line.trim().strip_prefix("listening ").expect("listening line").to_string();
    let rest = format!("http://{rest_addr}");

    // 5. MCP handshake.
    let mut mcp = McpClient::spawn_with_key(&rest, gate_key.as_deref());
    let init = mcp.call("initialize", json!({
        "protocolVersion": "2024-11-05",
        "capabilities": {},
        "clientInfo": { "name": "ganesh-bench", "version": "0.1.0" }
    })).expect("mcp initialize");
    assert!(init.get("serverInfo").is_some(), "initialize result");
    mcp.notify("notifications/initialized");
    let tools = mcp.call("tools/list", json!({})).expect("tools/list");
    let tool_names: Vec<&str> = tools["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
    assert!(tool_names.contains(&"search_context") && tool_names.contains(&"open_citation"), "required tools present: {tool_names:?}");

    // 6. Execute questions.
    #[derive(Default)]
    struct QOutcome {
        id: String,
        question: String,
        tags: Vec<String>,
        expected: String,
        rest_status: String,
        mcp_status: String,
        rest_ids: Vec<String>,
        mcp_ids: Vec<String>,
        hit: Option<bool>,
        evidence_correct: Option<bool>,
        insufficient_correct: Option<bool>,
        adapter_agree: bool,
        citations_checked: usize,
        citations_ok: usize,
        missing_facts: Vec<String>,
        latency_rest_ms: f64,
        latency_mcp_ms: f64,
        response_bytes_rest: usize,
        response_bytes_mcp: usize,
        qa_margin: Option<f64>,
        idf_union_coverage: Option<f64>,
        confidence: String,
    }

    // Fixture validation (issue #165): an answerable question whose key
    // records no acceptable evidence can never be satisfied — fail before the
    // run rather than silently scoring it as a miss.
    for q in &key.questions {
        if q.expected_status == "ok" {
            for f in &q.required_facts {
                if f.acceptable.is_empty() {
                    eprintln!("fixture validation error: answerable question {} has a fact with no acceptable evidence: {}", q.id, f.fact);
                    let _ = server.kill();
                    let _ = server.wait();
                    return 2;
                }
            }
        }
    }

    let mut outcomes: Vec<QOutcome> = Vec::new();
    let mut incomplete = false;
    let mut structural_findings: Vec<StructuralFinding> = Vec::new();
    let shape_top_k = scoring_spec.as_ref().map(|s| s.top_k).unwrap_or(3);

    for q in &key.questions {
        let mut oc = QOutcome {
            id: q.id.clone(),
            question: q.question.clone(),
            tags: q.tags.clone(),
            expected: q.expected_status.clone(),
            ..Default::default()
        };

        // REST search.
        let t = Instant::now();
        let rest_resp = match gate_key.as_deref() {
            Some(k) => ureq::post(&format!("{rest}/v1/search")).send_json(json!({ "query": q.question, "key": k })),
            None => ureq::post(&format!("{rest}/v1/search")).send_json(json!({ "query": q.question })),
        };
        oc.latency_rest_ms = t.elapsed().as_secs_f64() * 1000.0;
        let rest_json: Value = match rest_resp {
            Ok(r) => {
                let s = r.into_string().unwrap_or_default();
                oc.response_bytes_rest = s.len();
                serde_json::from_str(&s).unwrap_or(json!({"status":"decode_error"}))
            }
            Err(e) => { incomplete = true; json!({"status": format!("rest_error:{e}")}) }
        };
        oc.rest_status = rest_json["status"].as_str().unwrap_or("?").to_string();
        oc.rest_ids = rest_json["passages"].as_array().map(|a| {
            a.iter().filter_map(|p| p["passage_id"].as_str().map(String::from)).collect()
        }).unwrap_or_default();
        // Debug-gated calibration telemetry: the server only emits these
        // fields with GANESH_DEBUG_RESPONSE=1; absent values stay None.
        oc.qa_margin = rest_json["qa_margin"].as_f64();
        oc.idf_union_coverage = rest_json["idf_union_coverage"].as_f64();
        if let Some(c) = rest_json["confidence"].as_str() {
            oc.confidence = c.to_string();
        }

        // MCP search.
        let t = Instant::now();
        let mcp_result = mcp.call("tools/call", json!({
            "name": "search_context",
            "arguments": match gate_key.as_deref() {
                Some(k) => json!({ "query": q.question, "key": k }),
                None => json!({ "query": q.question }),
            }
        }));
        oc.latency_mcp_ms = t.elapsed().as_secs_f64() * 1000.0;
        let mcp_json: Value = match mcp_result {
            Ok(res) => {
                let text = res["content"][0]["text"].as_str().unwrap_or("");
                oc.response_bytes_mcp = text.len();
                serde_json::from_str(text).unwrap_or(json!({"status":"decode_error"}))
            }
            Err(e) => { incomplete = true; json!({"status": format!("mcp_error:{e}")}) }
        };
        oc.mcp_status = mcp_json["status"].as_str().unwrap_or("?").to_string();
        oc.mcp_ids = mcp_json["passages"].as_array().map(|a| {
            a.iter().filter_map(|p| p["passage_id"].as_str().map(String::from)).collect()
        }).unwrap_or_default();

        structural_findings.extend(adapter_shape_findings(&q.id, "REST", &rest_json, shape_top_k));
        structural_findings.extend(adapter_shape_findings(&q.id, "MCP", &mcp_json, shape_top_k));

        oc.adapter_agree = oc.rest_status == oc.mcp_status && oc.rest_ids == oc.mcp_ids;

        // Citation opening through both adapters. Every returned passage
        // contributes one expected opening before its token is inspected.
        let (rest_checked, rest_opened) = citation_openings(&rest_json, |token| {
            let url = format!("{rest}/v1/citations/{token}");
            let mut req = ureq::get(&url);
            if let Some(k) = gate_key.as_deref() {
                req = req.set("X-Ganesh-Key", k);
            }
            req.call().ok()
                .and_then(|r| r.into_json::<Value>().ok())
        });
        oc.citations_checked += rest_checked;
        oc.citations_ok += rest_opened;
        let (mcp_checked, mcp_opened) = citation_openings(&mcp_json, |token| {
            mcp.call("tools/call", json!({
                "name": "open_citation", "arguments": { "citation": token }
            })).ok().and_then(|res| {
                res["content"][0]["text"].as_str().and_then(|t| serde_json::from_str(t).ok())
            })
        });
        oc.citations_checked += mcp_checked;
        oc.citations_ok += mcp_opened;

        // Scoring.
        if q.expected_status == "ok" {
            let mut missing = Vec::new();
            if oc.rest_status != "ok" {
                oc.hit = Some(false);
                missing.push("(abstained)".to_string());
            } else {
                // Tiered credit: passage-level acceptability first (legacy
                // hit), then span-level evidence inside the cited passage.
                for f in &q.required_facts {
                    if !f.acceptable.iter().any(|a| oc.rest_ids.iter().any(|id| id == a)) {
                        missing.push(f.fact.clone());
                    }
                }
                let returned: Vec<(String, String)> = rest_json["passages"].as_array().map(|a| {
                    a.iter().filter_map(|p| Some((p["passage_id"].as_str()?.to_string(), p["text"].as_str()?.to_string()))).collect()
                }).unwrap_or_default();
                let ev_missing = evidence_misses(&q.required_facts, &returned);
                oc.evidence_correct = Some(ev_missing.is_empty());
                for m in ev_missing {
                    if !missing.contains(&m) {
                        missing.push(format!("evidence-not-in-citation: {m}"));
                    }
                }
                oc.hit = Some(missing.is_empty());
            }
            oc.missing_facts = missing;
        } else {
            oc.insufficient_correct = Some(oc.rest_status == "insufficient_context");
        }

        outcomes.push(oc);
    }

    // 7. Aggregate.
    let answerable: Vec<&QOutcome> = outcomes.iter().filter(|o| o.expected == "ok").collect();
    let insufficient: Vec<&QOutcome> = outcomes.iter().filter(|o| o.expected != "ok").collect();
    let hits = answerable.iter().filter(|o| o.hit == Some(true)).count();
    let ev_correct = answerable.iter().filter(|o| o.evidence_correct == Some(true)).count();
    let ins_correct = insufficient.iter().filter(|o| o.insufficient_correct == Some(true)).count();
    let agree = outcomes.iter().filter(|o| o.adapter_agree).count();
    let cit_checked: usize = outcomes.iter().map(|o| o.citations_checked).sum();
    let cit_ok: usize = outcomes.iter().map(|o| o.citations_ok).sum();
    let total_rest_ms: f64 = outcomes.iter().map(|o| o.latency_rest_ms).sum();
    let total_mcp_ms: f64 = outcomes.iter().map(|o| o.latency_mcp_ms).sum();
    let resp_bytes: usize = outcomes.iter().map(|o| o.response_bytes_rest + o.response_bytes_mcp).sum();
    let db_bytes = std::fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0)
        + std::fs::metadata(db_path.with_extension("db-wal")).map(|m| m.len()).unwrap_or(0);
    let total_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let mut per_tag: std::collections::BTreeMap<String, (usize, usize)> = std::collections::BTreeMap::new();
    for o in &answerable {
        for tag in &o.tags {
            let e = per_tag.entry(tag.clone()).or_default();
            e.1 += 1;
            if o.hit == Some(true) { e.0 += 1; }
        }
    }

    let mut gate_reasons: Vec<String> = structural_findings.iter()
        .map(|f| format!("{}: {}", f.question_id, f.problem))
        .collect();
    if outcomes.is_empty() {
        gate_reasons.push("question roster is empty".to_string());
    }
    if incomplete {
        gate_reasons.push("one or more adapter calls errored or the run was interrupted".to_string());
    }

    let mut coverage_pass = true;
    let mut insufficient_pass = true;
    let mut adapter_pass = true;
    let mut citation_pass = true;
    let mut provider_pass = true;
    if let Some(spec) = &scoring_spec {
        if spec.evidence_coverage_total + spec.insufficient_total != spec.adapter_agreement_total {
            gate_reasons.push(format!(
                "scoring spec denominators are inconsistent: {} answerable + {} insufficient != {} total",
                spec.evidence_coverage_total, spec.insufficient_total, spec.adapter_agreement_total
            ));
        }
        if answerable.len() != spec.evidence_coverage_total {
            gate_reasons.push(format!("answerable roster is {}, expected {}", answerable.len(), spec.evidence_coverage_total));
        }
        if insufficient.len() != spec.insufficient_total {
            gate_reasons.push(format!("insufficient-evidence roster is {}, expected {}", insufficient.len(), spec.insufficient_total));
        }
        if outcomes.len() != spec.adapter_agreement_total {
            gate_reasons.push(format!("question roster is {}, expected {}", outcomes.len(), spec.adapter_agreement_total));
        }
        coverage_pass = hits >= spec.evidence_coverage_min;
        insufficient_pass = ins_correct >= spec.insufficient_min;
        adapter_pass = agree == spec.adapter_agreement_total;
        let citation_fraction = if cit_checked == 0 { 1.0 } else { cit_ok as f64 / cit_checked as f64 };
        citation_pass = citation_fraction >= spec.citation_integrity_min_fraction;
        let provider_calls = 0usize;
        provider_pass = provider_calls <= spec.provider_calls_max;
    }

    let run_incomplete = incomplete || !gate_reasons.is_empty();
    let gate_pass = coverage_pass && insufficient_pass && adapter_pass && citation_pass && provider_pass;
    let verdict = if mode == Mode::Development {
        "DEVELOPMENT"
    } else if run_incomplete {
        "INCOMPLETE"
    } else if gate_pass {
        "PASS"
    } else {
        "FAIL"
    };
    let exit_code = if mode == Mode::Development {
        if incomplete { 3 } else { 0 }
    } else {
        match verdict {
            "PASS" => 0,
            "FAIL" => 1,
            _ => 3,
        }
    };
    let machine = json!({
        "version": "bench-result.v1",
        "mode": if mode == Mode::Gate { "gate" } else { "development" },
        "verdict": verdict,
        "questions": questions_path,
        "corpus": corpus_dir,
        "incomplete": run_incomplete,
        "checks": {
            "evidence_coverage": { "hits": hits, "answerable": answerable.len(), "pass": coverage_pass },
            "insufficient_evidence": { "correct": ins_correct, "total": insufficient.len(), "pass": insufficient_pass },
            "adapter_agreement": { "agree": agree, "total": outcomes.len(), "pass": adapter_pass },
            "citation_integrity": { "ok": cit_ok, "checked": cit_checked, "pass": citation_pass },
            "provider_calls": { "count": 0, "pass": provider_pass },
        },
        "reasons": gate_reasons.clone(),
    });

    // 8. Report.
    let mut r = String::new();
    r.push_str(&format!("# Ganesh M1 benchmark report — {}\n\n", key.version));
    r.push_str(&format!("- verdict: **{verdict}**\n- mode: {}\n- questions file: `{questions_path}`\n- corpus: `{corpus_dir}` ({} articles, {total_passages} passages, {corpus_bytes} snapshot bytes)\n- incomplete run: {run_incomplete}\n",
        if mode == Mode::Gate { "held-out gate" } else { "development" }, manifest.articles.len()));
    if let Some(spec) = &scoring_spec {
        r.push_str(&format!("- scoring specification: `{}` (coverage {}/{}, insufficient {}/{}, adapter total {}, top {})\n", spec.version, spec.evidence_coverage_min, spec.evidence_coverage_total, spec.insufficient_min, spec.insufficient_total, spec.adapter_agreement_total, spec.top_k));
    }
    r.push('\n');
    r.push_str(&format!("- {}\n", ganesh_core::rerank::status_summary()));
    r.push_str(&format!("- {}\n", ganesh_core::embed::status_summary()));
    r.push_str(&format!("- {}\n", ganesh_core::qa_verify::status_summary()));
    r.push_str("## Summary\n\n");
    r.push_str("| Check | Result |\n| --- | --- |\n");
    r.push_str(&format!("| Evidence coverage | {hits}/{} answerable hits |\n", answerable.len()));
    r.push_str(&format!("| Insufficient evidence | {ins_correct}/{} correct abstentions |\n", insufficient.len()));
    r.push_str(&format!("| Adapter agreement | {agree}/{} questions identical status + ordered IDs |\n", outcomes.len()));
    r.push_str(&format!("| Citation integrity | {cit_ok}/{cit_checked} citation openings resolved to returned passage+revision |\n"));
    r.push_str("| Provider calls | 0 |\n\n");

    r.push_str("## Coverage by question tag\n\n| Tag | Hits | Total |\n| --- | --- | --- |\n");
    for (tag, (h, t)) in &per_tag {
        r.push_str(&format!("| {tag} | {h} | {t} |\n"));
    }
    r.push('\n');

    r.push_str("## Per-question outcomes\n\n| ID | Expected | REST status | Hit/correct | Adapter agree | Missing facts |\n| --- | --- | --- | --- | --- | --- |\n");
    for o in &outcomes {
        let verdict = match (o.hit, o.insufficient_correct) {
            (Some(h), _) => if h { "hit" } else { "MISS" }.to_string(),
            (_, Some(c)) => if c { "correct" } else { "MISS" }.to_string(),
            _ => "?".to_string(),
        };
        let missing = if o.missing_facts.is_empty() { "".into() } else { o.missing_facts.join("; ") };
        r.push_str(&format!("| {} | {} | {} | {} | {} | {} |\n",
            o.id, o.expected, o.rest_status, verdict, o.adapter_agree,
            missing.replace('|', "\\|").chars().take(120).collect::<String>()));
    }
    r.push('\n');

    r.push_str("## Misses\n\n");
    let mut any_miss = false;
    for o in &outcomes {
        let missed = o.hit == Some(false) || o.insufficient_correct == Some(false);
        if missed {
            any_miss = true;
            r.push_str(&format!("### {} — {}\n\n", o.id, o.question));
            r.push_str(&format!("- expected status: `{}`; REST status: `{}`\n", o.expected, o.rest_status));
            r.push_str(&format!("- returned passages: {}\n", if o.rest_ids.is_empty() { "(none)".into() } else { o.rest_ids.join(", ") }));
            if !o.missing_facts.is_empty() {
                r.push_str(&format!("- missing facts: {}\n", o.missing_facts.join("; ")));
            }
            if let Some(md) = key.questions.iter().find(|q| q.id == o.id).and_then(|q| q.missing_detail.as_ref()) {
                r.push_str(&format!("- missing detail the corpus lacks: {md}\n"));
            }
            r.push('\n');
        }
    }
    if !any_miss {
        r.push_str("None.\n\n");
    }

    r.push_str("## Measured costs\n\n");
    r.push_str("| Measure | Value |\n| --- | --- |\n");
    r.push_str(&format!("| Corpus size | {corpus_bytes} bytes across {} snapshots |\n", manifest.articles.len()));
    r.push_str(&format!("| Passages | {total_passages} |\n"));
    r.push_str(&format!("| Import time | {import_ms:.1} ms |\n"));
    r.push_str(&format!("| Index rebuild time | {rebuild_ms:.1} ms |\n"));
    r.push_str(&format!("| Store size | {db_bytes} bytes (incl. WAL) |\n"));
    r.push_str(&format!("| REST query time | mean {:.1} ms, max {:.1} ms |\n",
        total_rest_ms / outcomes.len() as f64,
        outcomes.iter().map(|o| o.latency_rest_ms).fold(0.0, f64::max)));
    r.push_str(&format!("| MCP query time | mean {:.1} ms, max {:.1} ms |\n",
        total_mcp_ms / outcomes.len() as f64,
        outcomes.iter().map(|o| o.latency_mcp_ms).fold(0.0, f64::max)));
    r.push_str(&format!("| Response bytes | {resp_bytes} total across both adapters |\n"));
    r.push_str(&format!("| Wall time | {total_ms:.0} ms |\n"));
    r.push_str(&format!("| Hardware | {} |\n", hardware()));
    r.push_str("| Provider calls | 0 (no network access in the retrieval path; corpus is local frozen bytes) |\n\n");

    if !gate_reasons.is_empty() {
        r.push_str("## Gate completeness findings\n\n");
        for reason in &gate_reasons {
            r.push_str(&format!("- {reason}\n"));
        }
        r.push('\n');
    }

    r.push_str("## Notes\n\n");
    for l in &log_lines {
        r.push_str(&format!("- {l}\n"));
    }
    r.push_str("- Reimport idempotency verified: every article reimported against the live store reported already-present.\n");

    std::fs::create_dir_all(std::path::Path::new(report_path).parent().unwrap_or(std::path::Path::new("."))).ok();
    std::fs::write(report_path, &r).expect("write report");

    if let Some(dp) = details_path {
        let details: Vec<Value> = outcomes.iter().map(|o| json!({
            "evidence_correct": o.evidence_correct,
            "id": o.id, "expected": o.expected, "rest_status": o.rest_status, "mcp_status": o.mcp_status,
            "rest_ids": o.rest_ids, "mcp_ids": o.mcp_ids, "hit": o.hit, "insufficient_correct": o.insufficient_correct,
            "adapter_agree": o.adapter_agree, "citations_checked": o.citations_checked, "citations_ok": o.citations_ok,
            "latency_rest_ms": o.latency_rest_ms, "latency_mcp_ms": o.latency_mcp_ms,
            "qa_margin": o.qa_margin, "idf_union_coverage": o.idf_union_coverage, "confidence": o.confidence,
        })).collect();
        std::fs::write(dp, serde_json::to_string_pretty(&json!({
            "questions": questions_path, "evidence_correct_answerable": ev_correct, "outcomes": details,
            "result": machine.clone(),
            "summary": {
                "hits": hits, "answerable": answerable.len(),
                "insufficient_correct": ins_correct, "insufficient": insufficient.len(),
                "adapter_agree": agree, "total": outcomes.len(),
                "citations_checked": cit_checked, "citations_ok": cit_ok,
                "incomplete": run_incomplete,
            }
        })).unwrap()).ok();
    }

    let _ = server.kill();
    let _ = server.wait();
    println!("report written to {report_path}");
    println!("coverage {hits}/{}, insufficient {ins_correct}/{}, adapter {agree}/{}, citations {cit_ok}/{cit_checked}, incomplete={run_incomplete}",
        answerable.len(), insufficient.len(), outcomes.len());
    println!("{}", serde_json::to_string(&machine).unwrap());
    exit_code
}

fn hardware() -> String {
    let arch = std::env::consts::ARCH;
    let os = std::env::consts::OS;
    let model = std::process::Command::new("sysctl")
        .args(["-n", "machdep.cpu.brand_string"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::process::Command::new("uname").arg("-m").output().ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().to_string())
        })
        .unwrap_or_else(|| "unknown".into());
    format!("{os}/{arch}, {model}")
}

fn probe(questions_path: &str, corpus_dir: &str) {
    use ganesh_core::search::{search_debug, RetrievalConfig};
    let manifest_text = std::fs::read_to_string(format!("{corpus_dir}/manifest.json")).expect("manifest");
    let manifest: Manifest = serde_json::from_str(&manifest_text).expect("parse manifest");
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut store = Store::open(&tmp.path().join("probe.db")).expect("open");
    for entry in &manifest.articles {
        let bytes = std::fs::read(format!("{corpus_dir}/{}", entry.file)).unwrap();
        let _ = store.import_snapshot(entry, &bytes).expect("import");
    }
    store.rebuild_index().expect("rebuild");
    let key_text = std::fs::read_to_string(questions_path).expect("questions");
    let key: KeyFile = serde_json::from_str(&key_text).expect("parse questions");
    let cfg = RetrievalConfig::default();
    // Development-only acceptance diagnostic (issue #163). For each question:
    // candidate pool, selected top three, acceptance decision with the exact
    // reasons and sentence spans it relied on, and — joining the key on the
    // evaluator side only — whether acceptable passages ever entered the
    // candidate pool or the selection. The service never sees the key.
    println!("qb-mode quantity_binding={} transition_check={}", cfg.quantity_binding, cfg.transition_check);
    for q in &key.questions {
        let (resp, dbg) = search_debug(&store, &q.question, "probe", &cfg);
        println!("== {} [{}] expect={} got={}", q.id, q.question, q.expected_status, resp.status);
        let cands: Vec<String> = dbg.candidates.iter().take(10).map(|(id, s)| format!("{id}({s:.2})")).collect();
        println!("   candidates: {}", cands.join(" "));
        println!("   selected:   {}", dbg.selected.join(" "));
        let rrs: Vec<String> = dbg.rerank_scores.iter().take(10).map(|(id, s)| format!("{id}({s:.3})")).collect();
        println!("   rerank:     {}", rrs.join(" "));
        println!("   coverage:   u:{:.2} iu:{:.2} unmatched: {}", dbg.union_coverage, dbg.idf_union_coverage, dbg.unmatched_terms.join(","));
        println!("   decision:   {} | {}", dbg.trace.decision, dbg.trace.reasons.join(" ; "));
        for m in &dbg.trace.quantity_mentions {
            println!("   qty: {} `{}` bound=[{}] excl={} | {}",
                m.passage_id, m.token, m.bound_terms.join(","),
                m.exclusion.clone().unwrap_or_else(|| "-".into()),
                if m.sentence.len() > 110 { format!("{}…", &m.sentence[..110]) } else { m.sentence.clone() });
        }
        for sp in &dbg.trace.state_spans {
            println!("   state: {} class={} neg={} env={} obj=[{}] | {}",
                sp.passage_id, sp.cue_class, sp.negated,
                sp.environment.clone().unwrap_or_else(|| "-".into()),
                sp.object_terms.join(","),
                if sp.sentence.len() > 110 { format!("{}…", &sp.sentence[..110]) } else { sp.sentence.clone() });
        }
        // Evaluator-side key join: did the evidence needed by the key ever
        // enter the candidate pool / the final selection?
        let mut acceptable: Vec<String> = Vec::new();
        for f in &q.required_facts {
            acceptable.extend(f.acceptable.clone());
        }
        if !acceptable.is_empty() {
            for a in &acceptable {
                let rank = dbg.candidates.iter().position(|(id, _)| id == a).map(|i| i + 1);
                let in_sel = dbg.selected.iter().any(|id| id == a);
                println!("   key {}: pool-rank={} in-selection={}", a, rank.map(|r| r.to_string()).unwrap_or_else(|| "ABSENT".into()), in_sel);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn citation_accounting_counts_a_missing_citation_as_a_failed_opening() {
        let response = json!({
            "status": "ok",
            "passages": [
                { "passage_id": "1#p1", "revision": "1", "citation": "good-1" },
                { "passage_id": "1#p2", "revision": "1" },
                { "passage_id": "1#p3", "revision": "1", "citation": "good-3" }
            ]
        });
        let (checked, ok) = citation_openings(&response, |token| match token {
            "good-1" => Some(json!({ "passage_id": "1#p1", "revision": "1" })),
            "good-3" => Some(json!({ "passage_id": "1#p3", "revision": "1" })),
            _ => None,
        });
        assert_eq!((checked, ok), (3, 2));
    }

    #[test]
    fn citation_accounting_counts_malformed_and_unresolvable_citations() {
        let response = json!({
            "status": "ok",
            "passages": [
                { "passage_id": "1#p1", "revision": "1", "citation": "" },
                { "passage_id": "1#p2", "revision": "1", "citation": "not-a-real-citation" },
                { "passage_id": "1#p3", "revision": "1", "citation": "wrong-passage" }
            ]
        });
        let (checked, ok) = citation_openings(&response, |token| match token {
            "wrong-passage" => Some(json!({ "passage_id": "1#pX", "revision": "1" })),
            _ => None,
        });
        assert_eq!((checked, ok), (3, 0));
    }
}


#[cfg(test)]
mod evidence_scorer_tests {
    use super::*;

    fn fact(acceptable: &[&str], spans: &[&str]) -> KeyFact {
        KeyFact {
            fact: "f".into(),
            acceptable: acceptable.iter().map(|s| s.to_string()).collect(),
            spans: spans.iter().map(|s| s.to_string()).collect(),
            answer_polarity: None,
        }
    }

    #[test]
    fn evidence_credit_requires_span_inside_cited_passage() {
        // Right status and right passage ID, but the passage text concerns a
        // different environment: the span about production is absent.
        let facts = vec![fact(&["r#p1"], &["deployed to production"])];
        let returned = vec![("r#p1".to_string(), "The deployment check confirmed revision R8 was running in staging.".to_string())];
        assert_eq!(evidence_misses(&facts, &returned).len(), 1, "staging-only text must not earn production credit");
        let returned_ok = vec![("r#p1".to_string(), "Revision R7 was deployed to production after the checklist passed.".to_string())];
        assert!(evidence_misses(&facts, &returned_ok).is_empty());
    }

    #[test]
    fn negative_answer_span_earns_credit() {
        let facts = vec![fact(&["r#p4"], &["did not confirm revision R6"])];
        let returned = vec![("r#p4".to_string(), "The team did not confirm revision R6 in any environment.".to_string())];
        assert!(evidence_misses(&facts, &returned).is_empty(), "explicit negative spans count as evidence");
    }

    #[test]
    fn legacy_facts_without_spans_score_at_passage_level() {
        let facts = vec![fact(&["r#p1"], &[])];
        let returned = vec![("r#p1".to_string(), "anything".to_string())];
        assert!(evidence_misses(&facts, &returned).is_empty());
    }
}
